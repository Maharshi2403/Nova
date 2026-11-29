# Implementation progress

Latest locally verified implementation: H-061 — Nova single-command startup.
Prior implementation: H-001..H-044 appear in Git history; their original platform
evidence has not been independently audited. Current stage: G5.

## H-045 verification

Local platform: macOS arm64. Commit: the commit containing this record
(`git log --grep='feat(H-045)'`).

- `cd intelligence && uv run --offline --locked pytest -q`: PASS, 78 tests.
- `cd intelligence && UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --offline --locked ruff check .`: PASS.
- `cd intelligence && UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --offline --locked ruff format --check .`: PASS, 25 files.
- `cd intelligence && UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --offline --locked mypy`: PASS, 24 source files.
- `cargo test --workspace --offline`: PASS, including offline mock E2E and usage accounting.
- `cargo fmt --all --check`: PASS.
- `cargo clippy --workspace --all-targets --offline -- -D warnings`: PASS.
- `git diff --check`: PASS.

Initial Python/Rust test runs were blocked by sandbox restrictions on localhost
binding. Both full suites passed after authorized reruns outside the sandbox.
No live provider calls were made. Windows execution and live prompt-cache hits
were not tested; no cross-platform milestone is claimed.

Prompts preserve mandatory acceptance and enforce serialized byte caps before
provider invocation. Snippets remain untrusted data from Rust-authorized retrieval;
this module grants no tools and performs no filesystem reads or persistence.
Planning uses the builder. Coder prompts are available to a future live worker loop;
the existing worker remains mock-only. Byte sizes are not observed token counts.

## H-046 verification

`RetryingProvider` retries only typed transient failures, up to ten configured
attempts (default three), with capped exponential full jitter and one overall
deadline. Cancellation and permanent errors propagate immediately. Every attempt,
including an explicitly configured fallback, requires an async authorization
callback supplied by the Rust-facing caller; no default approval is provided.
This is an opt-in adapter; live execution remains disabled by default.

Commands: `cd intelligence && uv run --offline --locked pytest -q` PASS (82 tests),
`uv run --offline --locked ruff check .` PASS, `uv run --offline --locked mypy`
PASS (26 files); changed files formatted with Ruff; `git diff --check` PASS.
No live calls. Cross-platform CI has not been executed remotely.

## H-047 verification

Added shared project/path locks, conservative case-insensitive directory overlap,
exclusive project operations and RAII cleanup on error/unwind. Invalid scopes fail
closed. Durable leases and broker canonical-path authorization are still required.
`cargo test --offline -p harness-runtime --test locks`: PASS (3 tests).
`cargo clippy --offline -p harness-runtime --all-targets -- -D warnings`: PASS.
`cargo fmt --all` and `git diff --check`: PASS.

## H-048 verification

Added bounded dispatch using the minimum configured/provider/infrastructure
capacity. Priority/readiness, resource locks and durable spend reservations precede
the execution callback. Failures block tasks, release leases and settle usage;
completion still requires the existing verifier/integrator. No process spawns for
blocked dependencies or denied budgets. `cargo test --offline -p harness-runtime
--test pool`: PASS; `cargo clippy --offline -p harness-runtime --all-targets --
-D warnings`: PASS; format and diff checks PASS.

## H-049 verification

Integration instances share one FIFO async mutex per canonical repository, including
across run IDs. Existing worktree identity/cleanliness and task state are checked
before changes. Safe merge retains conflict branches; ancestor detection no longer
depends on bounded Git log output. No force, reset, user checkout changes, or push.
`cargo test --offline -p harness-runtime --test integration`: PASS (4 tests, including
two concurrent instances); runtime all-target Clippy, formatting and diff checks PASS.

## H-050 verification

Startup reconciles expired leases without deleting worktrees or trusting arbitrary
PIDs. Ambiguous attempts are blocked. Crash-after-commit recovery recognizes exact
task/attempt trailers at HEAD, rechecks committed paths and reruns acceptance before
recording the existing SHA. No second commit is created. Tests: runtime `committer`
(3), `diff_gate` (3), `recovery` (1) PASS; workspace all-target Clippy and format PASS.
Recovery intentionally requires inspection of ambiguous/orphan attempts; it does
not kill PIDs that may have been reused or silently replay side effects.

## H-051 verification

Worker pool exposes per-run cancellation signals; pause remains dispatch-only.
Unix workers have separate process groups and timeout/kill uses the command
broker's tree termination path (Windows taskkill /T /F). Stderr cleanup is bounded
even when a descendant holds the pipe. Closed cancellation channels cannot starve
protocol reads. Worker (7), pool (1), supervisor (12) tests PASS; workspace all-target
Clippy and formatting PASS. Windows tree termination requires Windows CI; no Job
Object guarantee is claimed. Uncommitted worktrees are preserved.

## H-052 verification

Authenticated `/v1/events` accepts `wait_seconds=0..25`, with at most 64 concurrent
waiters, 1000 events per response and durable sequence cursors. Disconnect drops
the permit. There is no unbounded per-client event buffer. Daemon API tests PASS
(11), including delayed production, reconnect without duplicates and invalid waits.
Workspace all-target Clippy, formatting and diff checks PASS.

Next: H-053a execution wiring, then H-053b fault/load evidence (see implementation backlog).

## H-053a verification

Connected explicit authenticated execute endpoint/CLI to the bounded pool, real
Python IPC mock coder, brokered path-scoped writes, recorded usage, real verifier,
task commits and serialized integration. Exact acceptance argv must be approved by
the API caller before dispatch. Run completion requires all tasks integrated.
The mock coder writes synthetic fixture content; it does not pretend to solve
arbitrary coding requests. Integration branches do not change the user's checkout.

`cargo test --workspace --offline`: PASS, including new real-worker execution test;
`cargo clippy --offline --workspace --all-targets -- -D warnings`: PASS;
Python pytest PASS (82), Ruff check/format PASS (27 files), mypy PASS (26 files).
Local macOS only, no live API calls. Next: H-053b load and CLI fault evidence.

## H-053b verification

Added `scripts/offline_demo.py`: real CLI/daemon/Python/broker/SQLite/Git execution,
dependency chains, exact content assertions, unique SHA and evidence inspection,
clean original checkout, and forced daemon kill during verification. SQLite reads
in the Python fixture use mode=ro; all runtime writes are Rust-owned. Startup holds
a cross-platform OS file lock and binds before reconciling old-supervisor leases.

- `cargo build --offline --workspace`: PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 100`: PASS, 100
  integrated tasks with unique commits and real verifier evidence.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --fault`: PASS
  (also rerun after adding OS lock), interrupted task blocked without replay.
- Store lease tests (5), runtime recovery (1), daemon server (4): PASS.
- Workspace Clippy/format/diff checks: PASS.

No cross-platform gate sign-off yet; Windows CI still required. A verifier already
running when a daemon is forcibly killed can finish independently; recovery blocks
its task rather than silently repeating it. Next: H-054 path/command hardening.

## H-054 verification

Rejects Windows drive/ADS/backslash paths, device names, control characters,
trailing-dot/space aliases and credential/config directories on every OS. Unicode
NFC is shared by path scopes and locks. Writes use create-new temporary files and
atomic replacement, preserving permissions and avoiding external hardlink inode
mutation. Diff scanning rejects symlink targets before reading them.
Runtime path_security (3), broker_write (7), broker_read (7), diff_gate (3) PASS;
workspace all-target Clippy/format/diff PASS. Existing argv injection tests remain.
Parent-directory TOCTOU cannot be eliminated by string canonicalization; trusted
local mode is not a sandbox. Next: H-055 redaction and bounded logging.

## H-055 verification

Shared diagnostic redaction masks registered runtime credentials, bearer tokens,
API-key/password/secret patterns and caps UTF-8 output at 64 KiB. Worker stderr,
command output, Git failure stderr, API error messages and persisted verifier
artifacts use it; prompt/message fields are removed from artifacts. Daemon tokens
are registered at load. Core redaction tests (2), runtime broker_command (7),
verifier (2), worker (7) PASS; workspace Clippy and format/diff checks PASS.
No normal log includes model prompts. Pattern matching cannot discover every
unknown secret; protected paths and minimal context remain required.
Next: H-056 durable typed approvals.

## H-056 verification

Typed command/destructive/network/push/deploy approvals bind exact argv, canonical
cwd and task attempt. Pending, decided and consumed events are transactional;
approvals are single-use, revision checked, not transferable to changed commands,
and invalidated by terminal tasks/new attempts. Broad prefixes cannot implicitly
approve recognized risky operations. Worker command requests can create durable
requests but cannot decide them. Authenticated API/CLI list and human-decision
commands are implemented; workers receive no API bearer token.
Store approvals (1), runtime approval_policy (1), broker_command (7), engine (1),
daemon API (11) PASS; workspace Clippy/format/diff PASS. Credential-like argv is
rejected rather than persisted. Next: H-057 explicit trust/isolation policy.

## H-057 verification

New/existing projects default to untrusted. Registration avoids Git before explicit
trust; `init --trust-local` records the authenticated local-user decision and checks
a clean Git repository. Engine refuses untrusted execution without a real sandbox.
Added capability/adapter interface and documented that this release ships no hard
isolation backend. Sandbox (2), engine (1), daemon API (11) tests PASS; workspace
Clippy/format/diff PASS. Windows execution is still unverified locally.

Before H-058, finish the newly documented H-043b/c backfill for live worker wiring;
the original adapter alone did not implement live coding through the daemon.

## H-043b verification

Added a structured coder loop over the existing opt-in Responses adapter. Every
attempt (including transient retries) asks the Rust broker for spend authorization;
all tools use JSONL. Prompts retain acceptance and a bounded recent handoff, usage
is emitted per call and unknown output usage stops further calls. Heartbeats run
while awaiting the provider. Tool, output, turn and wall-time limits fail closed.
Provider errors never echo inputs or credentials. Structured-output contract checked
against https://developers.openai.com/api/docs/guides/structured-outputs using the
OpenAI Docs skill. No model IDs/prices are hardcoded.

`cd intelligence && uv run --offline --locked pytest -q`: PASS (84), Ruff check
and format PASS (29 files), mypy PASS (28 files). All provider tests are fake/offline.
Next: H-043c Rust live routing/reservations and explicit CLI opt-in.

## H-043c verification

Explicit `execute --live --model-config` selects registry models by task complexity
and risk, reserves each task's full spend cap under run/daily limits and authorizes
each provider request against its exact model/input/output grant. Coder processes
have no credentials. A separate isolated-import Python adapter process receives
the key only for one bounded request; Rust records its observed usage and prices
it from the configured registry. Failed/uncertain calls remain unknown. A durable
in-flight call marker prevents cancellation/restart from refunding unknown spend.
No actual model IDs/prices are assumed and no live call was performed.

`cargo test --workspace --offline`: PASS (after correcting the expected table
inventory for approvals/trust/provider calls). Runtime live tests (3) include real
IPC with an empty key, proving refusal before network; engine/pool/usage tests pass.
Workspace Clippy/format/diff PASS. Python pytest PASS (84), Ruff PASS (30 files),
mypy PASS (29 files). Next: H-058 cross-platform release checks and regressions.

## H-058 local verification (remote gate pending)

CI now uses locked dependencies, offline runtime tests, Windows/macOS/Linux jobs,
100-task CLI evidence, kill/restart and cancel-during-verification fixtures, and
binary artifacts. No credentials/live-provider enablement exist in CI. Added
hostile-origin denial, atomic run-revision dispatch gate, cancellation while a
broker is pending, cancellation checks before commit/completion, and disabled
repository hooks for internal Git operations.

`cargo test --locked --offline --workspace`, workspace all-target Clippy, formatting,
`cargo build --locked --offline --workspace`: PASS. Current 100-task demo, forced
restart demo and cancellation demo all PASS. Workflow parsed with Ruby YAML.
Windows/macOS hosted CI has NOT been run from this environment; H-058's full gate
and G4..G7 cross-platform sign-off remain pending. H-059/H-060 documentation and
packaging are prepared locally without claiming a release or skipping that gate.

## H-058a workflow-review regressions

Repeated pause/resume audit keys now include the expected run revision. Concurrent
scheduler CAS losers no longer abort unrelated running jobs, dispatch skips tasks
already moved by another scheduler, and each run owns a distinct worktree registry.
Daemon API tests PASS (12, including three control cycles/concurrent ticks), runtime
engine/pool PASS, workspace Clippy/format/diff PASS. Next: H-059 operator docs.

## H-059 verification

Replaced stale scaffold README with working build/demo instructions, operator
workflows, live opt-in/configuration, threat model, troubleshooting, backup/migration
and future-client API contracts. Documented actual limitations: CLI submits typed
plan JSON, foundational YAML resolver is not automatically applied by the daemon,
capacity is two, review/conflict resolution is manual, no shipped hard sandbox,
no automatic push or deployment. Live example is deliberately unavailable until
the operator supplies reviewed account-specific model IDs/prices/capabilities.

Documented three-task quickstart PASS via `uv run --locked --offline --project
intelligence python scripts/offline_demo.py --tasks 3`. CLI/daemon help checked;
local documentation links/example JSON validated; format/diff checks PASS.
Hosted Windows/macOS and paid live smoke remain unverified. Next: H-060 local
packaging and extracted-bundle installation smoke, without release publication.

## H-060 verification — 2026-11-05, macOS arm64

Added stripped/thin-LTO native release builds, pinned Python build requirements,
hash-pinned runtime dependency export, deterministic ZIP packaging with per-file
and archive SHA-256 checksums, build/source metadata, bounded safe extraction,
fresh-wheel installation smoke, and a manual release checklist. CI packages and
smoke-tests each native platform. Generated bundles are ignored under dist/.

Actual final checks:

- `cargo test --locked --offline --workspace`: PASS, 207 tests across 56 test/doc binaries.
- `cargo build --release --locked --offline --workspace`: PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings`: PASS.
- `cargo fmt --all --check`: PASS.
- Python `uv run --offline --locked pytest -q`: PASS, 84 tests; Ruff check/format
  PASS (30 files), strict mypy PASS (29 files).
- Release/demo scripts Ruff formatting and E/F/I/B/W lint: PASS.
- `scripts/offline_demo.py --tasks 100 --bin-dir target/release`: PASS, unique
  commits/integration SHAs, verifier evidence and a clean original checkout.
- `scripts/package_release.py` and `scripts/smoke_bundle.py --archive-dir dist`:
  PASS, actual native binaries, fresh temporary venv, hash-verified dependencies,
  non-editable wheel installation, and real extracted-bundle CLI workflow.
- Repeated packaging of identical inputs: byte-identical SHA-256; content inspected
  for unexpected token/database/Git paths. Workflow YAML and documentation links PASS.

The first fresh-install smoke correctly failed because package metadata was missing
from the cache. A separate optional preparation script installs hash-verified
dependencies in a disposable venv/cache; the installation smoke remains offline.
No assertions/hashes were weakened. No live provider calls, push, tag or publication.
Bundles are rebuilt after this commit to record the final source revision and clean
tracked status. Archive determinism does not claim cross-host binary reproducibility.

## Remaining release evidence

The local implementation backlog is built and committed through H-060, including
the documented live-worker and execution backfills. Full H-058/G4..G7 sign-off still
requires hosted Windows/macOS evidence and a separately authorized budgeted live
smoke. Signing/notarization and release publication are not performed. No shipped
hard sandbox exists; untrusted execution is denied. CLI plans use reviewed JSON;
the foundational YAML resolver is not automatically loaded by the daemon. See the
operator/configuration docs for these explicit product limits.

The three original handoff documents remain unchanged and untracked. Only
ticket-owned implementation, tests, documentation and packaging files were committed.

## H-061 — user-requested Nova CLI usability

Canonical executable is now `nova`; bare `nova` and `nova start` launch the service
in the background or authenticate/connect to the existing instance. The single
binary embeds the existing Rust daemon; no separate daemon executable is required
for installation. `nova stop` is authenticated and refuses to interrupt active
runs. An atomic engine shutdown gate prevents a concurrent run launch. Existing
commands remain, with `harness` as a compatibility alias. Help does not start a
service. Startup never approves a plan, dispatches agents or calls a provider.

Default macOS state is ~/Library/Application Support/Nova (the existing local state
directory). Other platforms use Nova under LOCALAPPDATA/HOME. Existing legacy state
is retained and accessible with --daemon-dir; no automatic migration/deletion.

Verification actually run:

- Full offline Rust workspace: PASS, 212 tests (including new startup/authentication
  regressions and active-run shutdown protection).
- Final follow-up CLI suite: PASS, six unit/integration tests across both command
  names and real detached start/attach/stop/restart on disposable state directories.
- Workspace all-target Clippy with -D warnings, Rust formatting, script lint/format,
  documentation links and git diff --check: PASS.
- Native release build and extracted package smoke: PASS, including standalone
  Nova start/attach/stop before Python installation and the existing real CLI demo.
- Installed a standalone executable at ~/.local/bin/nova; confirmed it resolves
  from a normal login shell. Verified nova --version, nova stop, bare nova and
  repeated nova start. Nova is left running with no agents automatically started.

Original handoff files and unrelated .DS_Store are untouched. No shell-profile edits,
push, tag, paid calls or desktop UI were introduced. Windows detached-service
behavior remains subject to the configured hosted CI checks.

## H-062 — additional provider protocols

Added Anthropic Messages and explicitly configured OpenAI-compatible Chat Completions
adapters, normalized cached/input/output usage, bounded catalog discovery/pagination,
HTTPS/loopback URL checks and disabled redirects/proxies. Anthropic schema constraints
are moved to descriptions for transport and still validated locally against the
original schema. Provider helper selection remains credential-scoped and JSONL-only.
Official OpenAI, Claude and OpenRouter contracts were checked before implementation.
No model-generation calls were made.

Python pytest: PASS (101), Ruff: PASS, strict mypy: PASS (32 files). New offline
fixtures cover both request formats, cache accounting, missing usage, authentication/
transient errors, schema constraints, pagination, unsafe URLs, redirects and size caps.
Next: H-063 saved profiles/native credential setup and model management.
The original three untracked handoff documents are intentionally excluded from
the feature commit and left unchanged.

## H-063 — saved provider setup and catalog

Added atomic locked public provider profiles, macOS Keychain/Windows credential
vault references, hidden terminal key entry and environment references for headless
or unsupported native vault platforms. Added provider add/list/remove and model
list/sync/configure commands, credential-scoped discovery and conservative known
metadata. Unknown model prices/capabilities remain unavailable. No real API calls
or user credentials were used. Native vault interaction needs operator setup;
Windows native execution is not tested on this Mac.

Validation: provider settings tests 2 passed; CLI tests 6 passed (loopback lifecycle
requires sandbox escalation); workspace Clippy with warnings denied passed.
Next H-064 wires saved profiles into live execution and use-case routes.

## H-064 — saved multi-provider execution and task use cases

Task proposals now carry coding/planning/review/debugging/architecture/fast use cases,
with backward-compatible coding defaults. Saved models generate a validated live
registry and deterministic complexity/risk defaults; `nova routes set/list/reset`
adds explicit per-use-case model choices. The CLI generates live config from saved
profiles without an operator-authored JSON model registry. Rust resolves each
provider's credential reference, keeps it out of coder/verifier subprocesses,
and passes only the selected provider connection to its bounded adapter invocation.
Legacy explicit OpenAI/Anthropic env-key configs still work. Provider results retain
saved connection identity for usage and budget accounting. The complete provider
workflow is documented in docs/PROVIDERS.md. No paid calls or credentials were used.

Validation: Python 102 pytest passed with local provider fixtures; Ruff and strict
mypy passed (32 source files); workspace Rust tests, formatting and Clippy pass.
Offline provider CLI route/setup/removal and cross-provider selection tests pass.
Hosted Windows CI and an authorized live paid smoke remain release gates.

## H-065 — virtual environment interpreter path

Release-bundle smoke exposed a real regression: resolving the venv `python`
symlink selected the system interpreter, which could not import harness_ai. Nova
now validates an absolute existing interpreter while preserving the venv entry path.
A Unix symlink regression test and Clippy pass. The full package smoke is rerun
before considering the installation complete.

## H-066 — native dashboard read model

Added transactional bounded project/run inventory with counts and trust status,
and authenticated task verification/commit evidence. SQL remains in the store;
browser-origin rejection is preserved. Multi-provider execution now reports
"configured" instead of incorrectly labelling all live runs OpenAI.
Validation: daemon API 14 tests passed; workspace Clippy passed. New tests cover
paging, totals, auth, hostile origins, invalid limits and missing evidence.
Next H-067: native macOS dashboard and credential-free CLI bridge.

## H-067 — native macOS management interface

Added native SwiftUI project/run/task views, provider key setup, model routing,
guided operator-authored task plans, separate approval/execution review, controls,
usage, activity and verifier/commit evidence. The bounded stdin CLI bridge keeps
bearers and keys out of argv/URLs/UI responses; browser-origin rejection remains.
Desktop setup uses Keychain; no paid generation was performed during development.

User testing found dirty checkouts were rejected at project import. Import now
inspects the Git root without requiring clean files, while execution retains the
clean-tree gate. HTTP validation failures now show their message instead of being
mislabelled malformed HTTP. A regression test verifies dirty files remain intact.

Validation: Swift native compilation passed; native overview/provider/project forms
visually inspected. Desktop bridge tests 2 passed including a complete reviewed,
approved, verified/integrated mock task and key/header-injection rejection. Daemon
API tests 15 passed, Git repository tests 6 passed, workspace Clippy passed.
Next H-068: `nova ui`, durable application packaging/install and final smoke.

## H-068 — desktop distribution and Nova UI launch

Added `nova ui` / `nova ui --print-path`, native bundle discovery and macOS launch,
a vector application icon, locked intelligence runtime in Nova.app, local desktop
ZIP/checksum generation, and user-local installer retaining previous app/CLI builds.
The bundle's CLI can locate its sibling runtime without losing the venv entry path.
The GUI uses the same permanent Nova state as the CLI; closing it does not stop work.
No hosted GUI, paid generation, signing or notarization was performed.

Validation: full Rust workspace tests passed; scoped provider settings 4 passed;
workspace Clippy and Rust formatting passed. Native SwiftUI compilation at macOS
14 minimum and fresh bundled wheel/runtime version checks passed. Vector icon
render and ICNS validation passed. Python packaging script Ruff passed. Final
artifact workflow smoke/install is performed after this source commit.

Operator preview setup was adopted into the permanent user Nova directory after
confirming the main state had zero projects/runs/providers and both services were
idle. The previous empty state was retained as a backup; a compatibility symlink
keeps the preview window connected. No provider key was printed or placed in argv.

H-068 final artifact acceptance: PASS. Extracted desktop ZIP/checksum/path checks,
isolated bundled intelligence import, rejection before approval, three real mock
worker tasks with verifier exit 0 and integration SHAs, and clean fixture checkout
all passed. Nova.app installed at ~/Applications/Nova.app; ~/.local/bin/nova matches
its bundled CLI hash. Native installed overview and guided task-plan sheet inspected;
service connected and the operator's provider connection retained. `nova ui --print-path`
resolves the installed app from a normal login shell. No paid model generation used.

## H-069 — actionable project trust and empty-project cleanup

Added explicit authenticated project trust changes and removal of registration
metadata only for projects with no runs. Trust enable inspects the Git root and
permits unfinished files; execution keeps its separate trust/clean-base checks.
Removal is transactional, preserves repositories on disk, and rejects projects
with runs. Desktop stdin transport supports the corresponding DELETE request.
Validation: daemon API 16 tests passed; workspace Clippy passed. New regression
covers unauthenticated trust denial, explicit enable, dirty-file preservation,
run-preserving removal rejection, and removal of empty registration metadata.
Next H-070: compact island panel, logo and installed UI correction.

## H-070 — compact island panel and Nova logo correction

Replaced the oversized default dashboard with a native floating, dark top-center
panel: 210×44-point collapsed status pill (default), 360×340 expanded Work/Projects/
Models controls. Added a custom Nova N monogram across panel, menu bar, ICNS and
editable SVG. Setup/task sheets are compact and task editing is one column.
One panel per canonical state directory is enforced; repeated launches reveal it.

Execution prerequisites are actionable: untrusted projects offer Enable, unapproved
plans offer Approve, and live execution without ready models states the missing
metadata. The user-authored documentation plan in our QA project was preserved;
a copy was created as a reviewable draft under the real Nova repository, with no
approval/execution or paid calls. The QA registration now contains user history
and was retained instead of deleting that work.

Validation: 227 Rust workspace tests passed; native Swift compilation passed.
Compact preview expanded/collapsed controls visually checked. Final app build,
packaged mock smoke and installed appearance are checked after this commit.

H-070 acceptance: final extracted app archive passed its bundled-runtime and
three-task approved mock workflow with verifier/integration evidence. Installed
panel visually confirmed as a black 210×44-point Nova-logo pill, expanding to the
small Work/Projects/Models panel. No paid generation was initiated. Collapsed
status uses short labels to avoid clipping in the pill.

## H-071 — execution from a pinned committed snapshot

Fixed the repeated dirty-checkout execution blocker without changing user files.
Execution review now visibly defaults to committed snapshot mode; CLI exposes
--committed-snapshot and API defaults false for compatibility. Snapshot mode reads
a committed revision into isolated task/integration worktrees and excludes local
unfinished files. Trust, plan approval, exact verifier argv and model budgets stay
enforced. Source SHA is pinned durably per run, reused on resume and available in
Details; every accepted launch audits its mode/hash. Authenticated preflight errors
are redacted and reported directly rather than replaced with a generic checklist.
Approved-but-not-started work is labelled Ready instead of implying an agent runs.

Validation: full Rust suite 229 passed. Final scoped engine/native transport tests
5 passed, including tracked+untracked dirty files preserved byte-for-byte, worker
view containing committed content, strict-mode rejection, trust/approval rejection,
source pin idempotence, launch audit, verifier success and integrated commits.
Workspace Clippy/format and native Swift compilation passed. No paid model calls.
Final packaged-app dirty-source smoke and installation follow this source commit.

## H-072 — remove invalid pytest default for documentation tasks

Confirmed the saved documentation plan inherited python3 -m pytest -q while the
system interpreter has no pytest. The task editor now starts with empty explicit
acceptance and offers a bundled stdlib-only Documentation check preset. It appends
its artifact requirements to the task description and checks scoped Markdown,
minimum content/sections, Mermaid and architecture/improvement text. It excludes
external/symlink files and bounds input. Existing approved plans remain immutable;
a corrected reviewable draft is prepared after installation, with no paid execution.

Validation: three positive/negative/external-file stdlib tests passed; script CI
format/lint passed; native Swift compilation passed. CI and operator checks now
include the checker tests. Desktop packaging scripts were formatted to their CI
configuration. Final bundled-checker acceptance and install follow this commit.

# Nova handover v2 progress

## H-073 — Land the in-progress working tree

Baseline: `3f4c4ec` plus the uncommitted working tree described in `HANDOVER_V2.md`.
Backup: `/private/tmp/nova-h073-backup/tracked.patch` and its `untracked/` directory.

The working tree was divided into H-073a (failure diagnostics), H-073b
(acceptance-check artifact cleanup), and H-073c (main-agent goal planning and
remaining WIP). The landing also retains pre-existing provider key editing,
Anthropic header and coder turn-limit changes; these were present before H-073.

Verified on macOS (Apple Silicon), 2026-11-06:

- `cargo build --locked --offline --workspace` — PASS.
- `cargo fmt --all --check` — PASS after formatting the pre-existing desktop bridge changes.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS.
- `cargo test --locked --offline -p harness-runtime --test live_e2e` — 4 passed.
- `UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --locked --offline ruff check .` from `intelligence/` — PASS.
- `UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --locked --offline ruff format --check .` from `intelligence/` — PASS.
- `UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --locked --offline mypy src` from `intelligence/` — PASS.
- `uv run --locked --offline --project intelligence pytest -q` — 117 passed.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 100` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --fault` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --cancel` — PASS.
- `intelligence/.venv/bin/python scripts/build_desktop.py` — PASS.

The 100-task, fault and cancel demos needed execution outside the filesystem
sandbox because the sandbox denied the daemon's loopback bind. No paid provider
calls, push, or tags were used.

Known security regression pending H-075: the control API has no bearer
authentication. Until H-075, do not use this build with real provider keys.

## H-074 — Find symbols without ripgrep

Added a deterministic `retrieve_with(..., use_ripgrep: false)` seam and a
bounded pure Rust symbol scan. It checks paths with `PathPolicy`, rejects secret
and escaped paths, reads at most 2 MiB per file, and returns a 41-line window
subject to the existing context byte cap. Tests cover a symbol after line 80,
secret path exclusion, and a match beyond the broker's 1 MiB prefix.

Verified on macOS (Apple Silicon), 2026-11-06:

- `cargo test --locked --offline -p harness-runtime --test context` — 4 passed (new test initially failed to compile before implementation).
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS.
- `cargo build --locked --offline --workspace` — PASS.
- `uv run --offline --locked pytest` from `intelligence/` — 114 passed.
- `UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --locked --offline ruff check .` from `intelligence/` — PASS.
- `UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --locked --offline ruff format --check .` from `intelligence/` — PASS.
- `UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --locked --offline mypy src` from `intelligence/` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 100` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --fault` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --cancel` — PASS.

Python socket tests and the demos required loopback access outside the sandbox.
No paid provider calls, push, or tags were used.

## H-075 — Restore authenticated local control plane

Every `/v1` route now requires a constant-time compared bearer token and a
loopback Host header with the daemon's bound port. The daemon creates 32 random
bytes from the OS RNG, stores them in `daemon.token`, and restricts the data
directory, database, and token permissions on Unix. The CLI reads the token
from the data directory and rejects an impersonating listener during startup.
The desktop continues to use the CLI stdin bridge. The API, trust-boundary,
and ADR documents describe the restored control plane.

Verified on macOS (Apple Silicon), 2026-11-06:

- `cargo test --locked --offline -p harness-daemon` — 18 API and 9 server tests passed before the final bound-port check; `cargo test --locked --offline -p harness-daemon --test server` — 10 server tests passed afterward.
- `cargo test --locked --offline -p harness-cli` — CLI tests passed, including `startup_rejects_impersonating_listener`.
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS.
- `cargo build --locked --offline --workspace` — PASS.
- `uv run --offline --locked pytest` from `intelligence/` — 114 passed.
- `UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --locked --offline ruff check .` from `intelligence/` — PASS.
- `UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --locked --offline ruff format --check .` from `intelligence/` — PASS.
- `UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --locked --offline mypy src` from `intelligence/` — PASS.
- `UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --locked --offline --project intelligence ruff check scripts/smoke_bundle.py` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS against the rebuilt authenticated daemon.
- `intelligence/.venv/bin/python scripts/build_desktop.py` — PASS.

No paid provider calls, push, or tags were used. H-076 remains necessary:
the authenticated execute request still accepts a caller-selected interpreter.

## H-076 — Daemon-owned interpreter and spend ceilings

The execute API now rejects caller-supplied `python` and `model_config` fields.
The daemon resolves its interpreter from saved or bundled settings and derives
live routing and prices from saved provider settings. Optional request run/daily
caps may only lower the saved ceilings. Operators set the interpreter with
`nova config set python PATH` and ceilings with
`nova budget set --run USD --daily USD`. Each change is recorded atomically in
the bounded settings audit history. Provider setup also audits interpreter
changes. The worker environment regression test executes a process and observes
only the selected provider key name among credential-shaped variables.

Verified on macOS (Apple Silicon), 2026-11-06:

- `cargo test --locked --offline -p harness-daemon --test api` — 20 passed; `execute_rejects_caller_interpreter` first failed with 404 before the fix, then passed with 422.
- `cargo test --locked --offline -p harness-cli --test settings` — 2 passed.
- `cargo test --locked --offline -p harness-runtime --test worker` — 8 passed.
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS.
- `cargo build --locked --offline --workspace` — PASS.
- `uv run --offline --locked pytest` from `intelligence/` — 114 passed.
- Python ruff lint/format and mypy in `intelligence/` — PASS.
- `UV_CACHE_DIR=/private/tmp/nova-uv-cache uv run --locked --offline --project intelligence ruff check scripts/offline_demo.py` — PASS after formatting the touched demo.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 100` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --fault` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --cancel` — PASS.
- `intelligence/.venv/bin/python scripts/build_desktop.py` — PASS.

No paid provider calls, push, or tags were used.

## H-077 — Validate planner test commands through approval policy

Plan validation now requires an absolute, discovered runner and passes every
acceptance argv through the approval classifier. Git is no longer a test runner;
push, publish, network, deploy, destructive, and shell command classes are
rejected. Package managers require a named test script, and make requires a
target. These tasks appear in the plan response's `requires_attention` list and
in the desktop approval review. Candidate file scopes reject absolute and
parent paths.

Verified on macOS (Apple Silicon), 2026-11-06:

- `cargo test --locked --offline -p harness-runtime --test orchestrator` — 7 passed, including all six required regressions.
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS.
- `cargo build --locked --offline --workspace` — PASS.
- `uv run --offline --locked pytest` from `intelligence/` — 114 passed.
- Python ruff lint/format and mypy in `intelligence/` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 100` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --fault` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --cancel` — PASS.
- `intelligence/.venv/bin/python scripts/build_desktop.py` — PASS.

No paid provider calls, push, or tags were used.

## H-078 — Separate model turns, tool calls, and heartbeats

The assignment protocol carries an optional `max_model_turns` that defaults to
`max_tool_calls` when absent. Model authorization and completion requests no
longer spend repository tool calls; model completions have their own limit.
Heartbeat and progress frames are excluded from the message count and limited
to one per 500 ms. On its final turn, the coder asks the model to finish and
emits a retryable `turn budget exhausted` failure if it still requests a tool.

Verified on macOS (Apple Silicon), 2026-11-06:

- `cargo test --locked --offline -p harness-runtime --test supervisor` — 17 passed, including heartbeat flood, model turn, and tool budget regressions.
- `uv run --offline --locked pytest -q tests/test_coder.py` — 4 passed, including clean turn exhaustion.
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS.
- `cargo build --locked --offline --workspace` — PASS.
- `uv run --offline --locked pytest` from `intelligence/` — 115 passed.
- Python ruff lint/format and mypy in `intelligence/` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 100` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --fault` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --cancel` — PASS.
- `intelligence/.venv/bin/python scripts/build_desktop.py` — PASS.

No paid provider calls, push, or tags were used.

## H-079 — Always release leases and preserve cancellation state

Pool jobs now attempt failure recording, task transition, lease release, and
usage settlement independently, returning the combined errors. Cancelled jobs
transition to `Cancelled`; the state table permits cancellation from verifying,
reviewing, and integrating. Tests inject a failed failure-event write and
confirm cleanup still runs, and verify that known usage settles on failure.

Verified on macOS (Apple Silicon), 2026-11-06:

- `cargo test --offline -p harness-runtime --test pool` — 4 passed, including all three required regressions.
- `cargo test --locked --offline -p harness-core --test state` — 5 passed.
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS.
- `cargo build --locked --offline --workspace` — PASS.
- `uv run --offline --locked pytest` from `intelligence/` — 115 passed.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 100` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --fault` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --cancel` — PASS.

No paid provider calls, push, or tags were used.

## H-080 — Quarantine failed integration merges

When an integration final check fails (non-zero exit, timeout, failure to start,
or artifact cleanup failure), the merge SHA is pinned at
`refs/harness/quarantine/<run>/<task>` and an `integration.quarantined` event
records the ref, SHA, and redacted reason. The harness-owned integration
worktree is then reset to its pre-merge SHA, so later tasks never branch from
the broken tip. User branches are never touched. Task evidence
(`GET /v1/tasks/{run}/{task}/evidence`) now includes the quarantine record.
The former `integration_failure_retains_branch` assertion was inverted: the
integration branch no longer contains the failed merge.

Verified on macOS (Apple Silicon), 2026-11-06:

- `cargo test --offline -p harness-runtime --test integration` — 6 passed, including `failed_final_check_restores_integration_tip`, `next_task_does_not_inherit_failed_merge`, `quarantine_ref_retains_failed_merge`.
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS.
- `uv run --offline --locked pytest` from `intelligence/` — 115 passed.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --fault` — PASS.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 1 --cancel` — PASS.

No paid provider calls or tags were used.

## H-081 — Finish or explain runs that cannot progress

Implemented on branch `agent/H-081` in `/Users/maharshi/Documents/nova-H-081`.
The drained-pool path now fails runs with blocked/failed tasks and records task
IDs in `run.failed`. Budget and lock denials produce a deduplicated `run.stalled`
reason while keeping the run Running. Run detail exposes nullable `reason`,
which appears in `nova status` and the desktop panel. Paused/cancelled runs are
left alone. Added the already-supported core Running→Failed transition to the
store allowlist. No migration or dependency changes.

Regression tests: `all_blocked_run_fails_with_reason` and
`budget_denied_run_emits_stalled_once` both PASS. Before this change, the first
would observe Running instead of Failed and the second would find zero stall
events. They exercise real store, scheduler and pool dispatch on temporary DBs.

Validation on macOS arm64, 2026-11-07 (commands from this worktree):
- `cargo fmt --all --check` — PASS.
- `CARGO_TARGET_DIR=/Users/maharshi/Documents/Nova/target cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `CARGO_TARGET_DIR=/Users/maharshi/Documents/Nova/target cargo build --locked --offline --workspace` — PASS (release build also PASS).
- `CARGO_TARGET_DIR=/Users/maharshi/Documents/Nova/target cargo test --locked --offline -p harness-runtime --lib --test pool --test integration --test engine` — PASS: 2 unit, 2 engine, 6 integration, 4 pool tests.
- `CARGO_TARGET_DIR=/Users/maharshi/Documents/Nova/target cargo test --locked --offline --workspace` — FAIL: CLI desktop daemon startup tests cannot start service in the restricted sandbox. Full suite stops there.
- From `intelligence/`: `uv run --locked --offline ruff check .`, `uv run --locked --offline ruff format --check .`, `uv run --locked --offline mypy` — PASS (34 typed source files).
- From `intelligence/`: `uv run --locked --offline pytest -q` — 106 passed, 9 failed. All failures are localhost binding PermissionError: operation not permitted.
- `intelligence/.venv/bin/python scripts/offline_demo.py --bin-dir ../Nova/target/debug --tasks 3` — FAIL: daemon exits at startup. The 100-task, fault and cancellation demos also fail at daemon startup using the target symlink.
- `SDKROOT=/Library/Developer/CommandLineTools/SDKs/MacOSX15.4.sdk CLANG_MODULE_CACHE_PATH=/private/tmp/nova-swift-module-cache intelligence/.venv/bin/python scripts/build_desktop.py` — Swift compile PASS; packaging FAIL at iconutil (invalid iconset). Initial invocation before target/release was available also failed its prerequisite check.
- `git diff --check` — PASS.

Logs: `/private/tmp/nova-h081-*.log`. No tests skipped or assertions weakened.
No paid calls, push, or tags. Changes remain uncommitted and unmerged because
the handover requires a passing full gate before commit. Follow-up: rerun the
full gate in an environment permitting loopback sockets and desktop icon tools.

After the user's explicit permission to proceed, retried both full suites:
- `uv run --locked --offline pytest -q` from `intelligence/` — 106 passed,
  9 failed again with localhost bind PermissionError (2026-11-07).
- `CARGO_TARGET_DIR=/Users/maharshi/Documents/Nova/target cargo test --locked --offline --workspace`
  — stopped again at the same two CLI desktop daemon startup failures.
- `git diff --check` — PASS.
User authorization is established; execution restrictions still apply to this
session. No permission escalation path is enabled by the session policy.


Full-access validation, 2026-11-07: the earlier environment blockers are resolved.
From `/Users/maharshi/Documents/nova-H-081`:
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS, 268 tests.
- From `intelligence/`, `uv run --locked --offline ruff check .`,
  `uv run --locked --offline ruff format --check .`,
  `uv run --locked --offline mypy`, `uv run --locked --offline pytest -q`
  — all PASS; 115 Python tests.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3`,
  `--tasks 100`, `--tasks 1 --fault`, `--tasks 1 --cancel` — all PASS.
- `SDKROOT=/Library/Developer/CommandLineTools/SDKs/MacOSX15.4.sdk CLANG_MODULE_CACHE_PATH=/private/tmp/nova-swift-module-cache intelligence/.venv/bin/python scripts/build_desktop.py`
  — PASS, including Swift compilation, icons and desktop packaging.
- `git diff --check` — PASS.
The implementation is ready for its H-081 commit and fast-forward integration.
No paid provider calls, push, or tags.

## H-082 — Detect overlapping glob scopes in path locks

Compare normalized fixed prefixes up to glob metacharacters (`*`, `?`, `[`,
`{`) whenever either scope is a glob. Potential overlap serializes
conservatively; literal directory boundaries retain their existing behavior.
No dependencies or protocol changes. Operations docs describe this behavior.

macOS arm64, 2026-11-07:
- Baseline: H-081 full workspace gate passed (268 tests), including existing locks.
- `CARGO_TARGET_DIR=../Nova/target cargo test --locked --offline -p harness-runtime --test locks`
  before implementation — 4 passed, 2 failed (`glob_and_literal_overlap`,
  `double_star_overlaps_child`), demonstrating the bug.
- `cargo test --locked --offline -p harness-runtime --test locks`
  after implementation — all 6 passed, including `disjoint_globs_parallel`.
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS, 271 tests.
- Python gate from `intelligence/` (unchanged Python): `uv run --locked --offline ruff check .`, `uv run --locked --offline ruff format --check .`, `uv run --locked --offline mypy`, `uv run --locked --offline pytest -q` — PASS, 115 tests.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3`, `--tasks 100`, `--tasks 1 --fault`, `--tasks 1 --cancel` — all PASS.
- `git diff --check` — PASS. No paid calls, push, tags or dependencies added.

## H-085 — Keep workers responsive during brokered model calls

Live coder requests now use a dedicated daemon reader, bounded JSONL buffering,
and correlation-indexed asyncio futures. Model and repository calls await those
futures. Cancellation handles Rust's session-wide cancel envelope, emits a
cancelled failure and exits 0. The worker owns one live assignment and stops its
reader before exit; mock assignment behavior remains compatible. The entire
live assignment, including initial context retrieval, has a deadline. No new
dependencies or protocol/schema changes. Intelligence README updated.

Tests added: `heartbeat_continues_during_slow_model_call`,
`asyncio_timeout_interrupts_model_wait`, `cancel_frame_during_tool_exits_cleanly`.
The first run failed collection because the asynchronous broker did not exist.
Against the original synchronous broker, heartbeat/timeout checks cannot advance
while stdin blocks, and cancellation raises a protocol error instead of exiting
successfully. The cancellation test exercises a real worker subprocess with
Rust's session-wide cancel shape. All three now pass on macOS arm64.

Validation on macOS arm64, 2026-11-07:
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS, 268 tests (H-081 base).
- From `intelligence/`: `uv run --locked --offline ruff check .`, `uv run --locked --offline ruff format --check .`, `uv run --locked --offline mypy`, `uv run --locked --offline pytest -q` — PASS, 118 tests, 36 typed source/test files.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `git diff --check` — PASS. No paid calls, push, tags or dependencies added.

## H-083 — Recover interrupted goal planning atomically

Daemon startup reconciles orphaned Planning runs to Failed with durable
`planning interrupted` evidence, atomically with their state transitions.
Generated plans and `planning.completed` metadata are committed together. The
Planning state check now occurs inside the proposal transaction. Manual plans
retain their existing API and evidence. No migration or schema changes.

Added `restart_fails_orphaned_planning_run`, `plan_and_event_atomic`, and
`concurrent_propose_on_cancelled_run_rejected`. The initial test run failed to
compile because recovery and atomic proposal APIs did not exist. All six plan
store tests pass. The atomicity test injects a SQLite trigger failure while
writing planning.completed and verifies rollback of plan, tasks and run state.
The race test accepts only a successful proposal or a successful cancellation,
never a stored plan on a cancelled run. Operations docs updated.

Validation on macOS arm64, 2026-11-07:
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS (removed an unused import caught by the first clippy run).
- `cargo test --locked --offline --workspace` — PASS, 274 tests.
- Python full gate on main (unchanged Python for this ticket): ruff lint/format, mypy and pytest — PASS, 118 tests.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `git diff --check` — PASS. No paid calls, push, tags or dependencies added.

## H-086 — Anthropic null-safe usage and documented API version

Cache read/creation nulls contribute zero without converting missing input or
output usage to known values. API version remains `2026-10-21`, now centralized
in ANTHROPIC_API_VERSION with a dated official source comment. Verified against
https://platform.claude.com/docs/en/api/versioning on 2026-11-07: the current
version history explicitly lists 2026-10-21. No live provider calls were made.

Added `anthropic_null_cache_fields_parse`, `anthropic_missing_usage_is_unknown`,
and parameterized `anthropic_non_end_turn_stop_reason_mapped`. The initial
null-cache regression failed as expected; null creation tokens raised TypeError
(and null cached usage was not zero). Other cases protect unknown usage and
existing rejection of nonterminal/truncated responses. Provider docs updated.

Validation on macOS arm64, 2026-11-07:
- `uv run --locked --offline --project intelligence pytest -q intelligence/tests/test_multi_provider.py` — before fix: 1 failed, 22 passed; after fix: 23 passed.
- From `intelligence/`: `uv run --locked --offline ruff check .`, `uv run --locked --offline ruff format --check .`, `uv run --locked --offline mypy`, `uv run --locked --offline pytest -q` — all PASS, 124 tests.
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS, 271 tests.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `git diff --check` — PASS. No paid calls, push or tags.

## H-084 — Prevent blind whole-file rewrites of large files

Existing files above the 64 KiB read-output cap require complete line coverage
in the current broker session before a content rewrite. Coverage uses canonical
paths and session-keyed content fingerprints; changed files invalidate previous
coverage. Byte-clipped, scan-truncated or invalid-UTF8 reads do not authorize a
rewrite. Coverage is merged and the tracked path count is capped at 500. New
files and exact old/new replacement edits retain their existing size limits.
No dependencies, protocol or schema changes. Operations docs updated.

Tests: the first run of `cargo test --locked --offline -p harness-runtime --test broker_write`
failed `large_file_blind_rewrite_denied` as expected (9 passed, 1 failed).
After implementation, all 12 write tests and 7 read tests pass, including
`rewrite_after_full_read_allowed`, `new_file_content_allowed`, partial/stale
read coverage and byte-clipped-read denial. Existing traversal, symlink, secret
and write-size adversarial tests remain intact.

Validation on macOS arm64, 2026-11-07:
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS, 276 tests (pre-H-083 base).
- Python full gate on main (unchanged Python for this ticket): ruff lint/format, mypy and pytest — PASS, 124 tests.
- `uv run --locked --offline --project intelligence python scripts/offline_demo.py --tasks 3` — PASS.
- `git diff --check` — PASS. No paid calls, push, tags or dependencies added.

After rebasing onto H-083/H-086, the full Rust gate passed again (279 tests).
The 100-task, fault and cancel offline demos also passed. The earlier H-085
post-merge rustdoc failure was caused by simultaneous worktrees replacing
shared target artifacts; serialized H-083 and H-086 main workspace gates both
passed in full, superseding that artifact failure.

## H-083b — Keep terminal planning status paired with fresh run state

The H-096 workspace gate exposed an existing read-order race in goal_status:
`planning.status` was failed while `run.state` was still the earlier Planning
snapshot. Evidence: `/private/tmp/nova-h096-rust.log` from the failed daemon API
suite before H-083b (19 passed, 1 failed). The endpoint now reloads the run after
reading its planning event; terminal events follow their associated transition.
No schema or protocol changes and no state-machine changes.

The original `goal_without_connected_provider_fails_with_visible_reason` test
passes unchanged. Added `terminal_planning_status_never_has_stale_run_state`,
which repeatedly polls ten isolated goals through failure and checks both
states together. All 21 daemon API tests pass. The new test protects the same
race observed in the existing test; without the reordered read, the first run
snapshot can predate the terminal event. Control API docs updated.

Validation on macOS arm64, 2026-11-07:
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS, 280 tests.
- From `intelligence/`: ruff lint/format, mypy and `uv run --locked --offline pytest -q` — PASS, 124 tests.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `git diff --check` — PASS. No paid calls, push, tags or dependencies added.

## H-087a — Stable prompt ordering and Anthropic cache boundary

H-087 split before implementation: H-087a owns prompt layout/cache boundaries;
H-087b owns cross-language cache token accounting and registry pricing, which
must update Rust contracts/runtime and Python together. H-087 is not complete
until both parts land.

Prompts serialize root sections in fixed order: tools/contract, required task
handoff, snippets, then volatile history. Anthropic converts that stable prefix
into a text block with ephemeral cache_control while preserving the complete
original prompt bytes across the stable and volatile blocks. Generic provider
messages remain compatible. Provider docs updated; no dependencies or schema
changes in this sub-ticket.

Initial focused tests: 2 failed, 34 passed, reproducing volatile history before
the stable prefix and absence of a cache boundary. After implementation,
`stable_prefix_identical_across_turns` and
`anthropic_cache_control_on_stable_block` pass (36 focused tests total).
Full Python gate passes: `uv run --locked --offline ruff check .`,
`uv run --locked --offline ruff format --check .`, `uv run --locked --offline mypy`,
`uv run --locked --offline pytest -q` from intelligence/ — 126 tests, 36 typed files.

Cache control is opt-in and disabled by default in H-087a, so deploying prompt
ordering cannot introduce cache-write charges before Rust accounts for them.
H-087b must wire the option only with cache-aware accounting.

macOS arm64, 2026-11-07:
- `cargo fmt --all --check` — PASS.
- `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `cargo test --locked --offline --workspace` — PASS, 274 tests (pre-H-084 base).
- Final Python gate — PASS, 127 tests, including default-disabled cache control.
- `intelligence/.venv/bin/python scripts/offline_demo.py --tasks 3` — PASS.
- `git diff --check` — PASS. No paid calls, push, tags or dependencies added.

## H-096 — Precise secret detection without blocking type annotations

Known AWS, OpenAI-style, GitHub, Slack, PEM and JWT formats are detected.
Assignments of quoted literals to secret-like names require at least 20
characters and Shannon entropy >= 3.5; typed declarations, env lookups, low
entropy values and angle-bracket placeholders remain allowed. Findings include
only path and line, never the matched value. Existing scope, protected-path,
diff-size and human review checks remain unchanged. Operations docs updated.

Tests added: `secret_detection_table` (over 20 positive/negative cases) and
`finding_never_echoes_secret`. Before implementation: both failed (3 passed,
2 failed); after implementation: all 5 diff gate tests passed. Fixtures use
synthetic strings only. No dependencies or protocol/schema changes.

Final validation on macOS arm64, 2026-11-07, after H-083b and H-087a rebase:
- `CARGO_TARGET_DIR=/private/tmp/nova-h096-target cargo fmt --all --check` — PASS.
- `CARGO_TARGET_DIR=/private/tmp/nova-h096-target cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `CARGO_TARGET_DIR=/private/tmp/nova-h096-target cargo test --locked --offline --workspace` — PASS, 282 tests.
- Python ruff lint/format, mypy, pytest gate — PASS; 127 tests after rebase.
- Offline demo using `/private/tmp/nova-h096-target/debug`: tasks 3, 100, fault and cancel — all PASS.
- `git diff --check` — PASS. No paid calls, push, tags or dependencies added.
Initial gate attempts exposed a missing worktree venv (fixed with uv sync) and
the planning-status race fixed separately as H-083b. Separate target directories
now isolate worktree compiler artifacts from main.

## H-087b — Compatible cache price and token metadata

Added optional cached-input/cache-write prices to the model registry and saved
model metadata, validating finite non-negative values and preserving prices
when constructing the live registry. Existing JSON configurations deserialize
without new fields. Catalog/CLI-created models leave unknown prices absent.
Provider results carry an optional cache_creation_input_tokens count; this is
inside the existing arbitrary tool result, not a new worker envelope field.
Anthropic preserves it independently from total and cached-read input tokens.

Added optional_cache_prices_roundtrip_and_validate and
anthropic_cache_creation_count_preserved. The Python regression failed before
the implementation (1 failed, 25 passed), then all 26 provider tests passed.
The Rust registry regression references missing fields on the baseline; it
covers old-config compatibility, roundtrip preservation and negative prices.
H-087c still needs to apply these prices authoritatively and enable caching.

Validation on macOS arm64, 2026-11-07, isolated build target:
- `CARGO_TARGET_DIR=/private/tmp/nova-h087b-target cargo fmt --all --check` — PASS.
- `CARGO_TARGET_DIR=/private/tmp/nova-h087b-target cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `CARGO_TARGET_DIR=/private/tmp/nova-h087b-target cargo test --locked --offline --workspace` — PASS, 281 tests (pre-H-096 base).
- From `intelligence/`, ruff lint/format, mypy, `uv run --locked --offline pytest -q` — PASS, 128 tests.
- Build plus offline demos using isolated debug binaries: tasks 3 and 100, fault, cancel — all PASS.
- `git diff --check` — PASS. No paid calls, push or tags.

## H-087c — Authoritative cache-aware costs and safe cache enablement

Rust computes cache-aware usage costs using registry prices and validates that
cache buckets do not exceed total input. Model grants reserve the highest
configured input/cache rate, including the write premium. Missing required
cache prices yield unknown cost, never zero. Python mirrors the estimate for
its usage report; Rust remains the sole accounting authority. Anthropic adapter
cache control is enabled only when both cache prices are configured. CLI model
configuration exposes optional cached-input/cache-write prices. Provider docs
updated; no dependency or worker envelope schema changes.

Tests added: cached_tokens_priced_at_cached_rate in Rust and Python,
cache_write_premium_is_reserved_before_call, missing-cache-price and invalid
cache-total regressions. Python pricing test initially failed collection because
estimate_cost did not exist. Rust pricing methods likewise did not exist on the
baseline; the grant test would previously allow a call exceeding its cap at the
cache-write rate. Focused tests pass: 4 registry, 5 live policy, 7 Python
pricing/coder tests. Full Python gate: ruff lint/format, mypy and pytest — PASS,
131 tests. No paid provider calls were used.

Final validation on macOS arm64, 2026-11-07:
- `CARGO_TARGET_DIR=/private/tmp/nova-h087c-target cargo fmt --all --check` — PASS.
- `CARGO_TARGET_DIR=/private/tmp/nova-h087c-target cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `CARGO_TARGET_DIR=/private/tmp/nova-h087c-target cargo test --locked --offline --workspace` — PASS, 285 tests.
- Full Python gate (ruff lint/format, mypy, pytest) — PASS, 131 tests.
- Build and offline demos (isolated target binaries): 3 tasks, 100 tasks, fault and cancel — all PASS.
- `git diff --check` — PASS. No paid calls, push or tags.

## H-088 — Bounded multi-turn coder working memory

The coder retains six bounded action/tool/args/result/summary/notes records,
compacting only older turns into deterministic file read ranges, changed files,
command argv/exit codes and hypotheses. Memory serialization is bounded to a
24 KiB default maximum, reduced for smaller runtime contexts and worst-case
JSON escaping. Record excerpts are bounded before insertion and last-six
records are never re-summarized. Summary collections are capped and omitted
facts counted, prioritizing changed-file retention. The action schema adds an
optional notes field with a strict 2 KiB UTF-8 cap, preserving older outputs.
The prompt builder supports an explicit bounded history allowance without
changing the default 2 KiB limit for other callers. Intelligence README updated.

Required tests memory_retains_changed_files_after_compaction,
memory_block_within_cap and last_k_turns_verbatim initially failed collection
because WorkingMemory did not exist. All now pass, including exact recent
args/results comparison, command exit-code retention, model-facing transcript
coverage and multibyte notes limits. No dependency or worker protocol changes.

Final validation on macOS arm64, 2026-11-07:
- `CARGO_TARGET_DIR=/private/tmp/nova-h088-target cargo fmt --all --check` — PASS.
- `CARGO_TARGET_DIR=/private/tmp/nova-h088-target cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `CARGO_TARGET_DIR=/private/tmp/nova-h088-target cargo test --locked --offline --workspace` — PASS, 285 tests.
- Full Python gate (ruff lint/format, mypy and pytest) — PASS, 137 tests, 39 typed files.
- Build plus isolated-binary offline demo, 3 tasks — PASS.
- `git diff --check` — PASS. No paid calls, push, tags or dependencies added.

## H-089 — Let coders run approved acceptance checks

Per-task broker policy now seeds exact human-approved acceptance argv without
prefix grants. These grants apply only at the canonical worktree root; extra
args or another cwd still require approval. Task timeout sets the broker's
default and maximum command timeout (validated task ceiling 24 hours), while
output caps stay unchanged. The coder prompt requires acceptance checks before
completion and fix/rerun on failure; claimed_tests records only observed exit-0,
non-timeout exact checks at the root, as lossless JSON argv strings. A later
failed rerun removes a previous passing claim. Rust still verifies independently.
Project gate commands will be added with H-097; no project gate profile exists
yet. Operations docs updated. No dependencies or protocol/schema changes.

Baseline was the passing H-088 gate (285 Rust, 137 Python). Initial Rust tests
failed to compile as expected (missing acceptance constructor and task timeout
method), log /private/tmp/nova-h089-red.log. Initial Python test failed on empty
claimed_tests (1 failed, 7 passed). New tests:
- approved_acceptance_argv_runs_without_prompt
- modified_argv_still_requires_approval (also tests alternate cwd)
- command_cannot_raise_task_timeout
- coder_runs_tests_before_completing and failed-check claim exclusion
- engine_seeds_exact_acceptance_commands_for_live_coder: disposable repo and
  scripted loopback provider, captures subsequent model context to verify actual
  stdout/exit code from the Rust command broker and no pending approvals.
Focused results: 10 broker command tests, 1 new engine e2e test, 8 coder tests
PASS. Full Python gate passes: ruff lint/format, mypy and pytest — 139 tests.

Final validation on macOS arm64, 2026-11-07:
- `CARGO_TARGET_DIR=/private/tmp/nova-h089-target cargo fmt --all --check` — PASS.
- `CARGO_TARGET_DIR=/private/tmp/nova-h089-target cargo clippy --locked --offline --workspace --all-targets -- -D warnings` — PASS.
- `CARGO_TARGET_DIR=/private/tmp/nova-h089-target cargo test --locked --offline --workspace` — PASS, 289 tests.
- Python gate: ruff lint/format, mypy, pytest — PASS, 139 tests, 39 typed files.
- Build and isolated offline demos: tasks 3 and 100, fault and cancel — all PASS.
- `git diff --check` — PASS. No paid calls, push, tags or dependencies added.

## CC-00 — Land pending truncation-recovery and operations work

Landed the uncommitted working tree as two commits. Runtime/intelligence:
output-truncation recovery (truncated calls are charged and the coder retries with
smaller edits), 256 KiB coder context, 600 s model-call timeout, 2000-line reads,
larger planned-subtask limits with grants settled to measured cost, and an
average-rate heartbeat bound. Operations: carried approvals across resumed attempts,
settlement of stranded reservations at startup, project archive/removal (migration
0012), stale-service restart and inline `--test-commands` JSON.

Bug found and fixed while adding the CC-00 regression: the coder capped the whole
task's output budget at the model's per-response maximum, so long tasks stopped
after about two large turns regardless of task limits. Each turn is now limited by
the per-response maximum and the task by its own budget.

Tests added: task_cost_cap_binds_before_token_limits (Rust live e2e, scripted
loopback provider; the cost cap stops a never-finishing coder within six calls
despite 1000-call/1M-token limits) and
test_task_output_budget_is_not_capped_by_per_response_maximum (Python; failed on
the old line, 1 failed/15 passed, then 16 passed).

Validation on macOS arm64, 2026-11-07: cargo fmt --check, clippy -D warnings and the
full cargo test workspace PASS; ruff lint/format, mypy and pytest PASS (155 tests).
No paid calls, push, tags or dependencies.

## CC-01 — Agent-turn contract with native tool-call blocks

Added the shared contract for Claude Code-style tool-use conversations:
`harness_core::agent` (Rust), `harness_ai.agent_types` (Python) and
`schemas/agent-turn.schema.json`. Content blocks are text, tool_use and tool_result.
Messages, tool specs, stop reasons, usage, TurnRequest/TurnResult (worker <-> Rust)
and ProviderTurnRequest/ProviderTurnResult (Rust <-> adapter). Both languages apply
identical transcript rules: user first, alternating roles, bounded blocks, unique
tool_use ids, and every tool_use answered exactly by the next user message. Assistant
turns may only call offered tools.

Deviation from HANDOVER_V3 CC-01: turns travel as the brokered tool `model.turn`
inside existing tool_request/tool_response envelopes instead of new envelope kinds.
This is additive, so protocol 1.0 and existing workers are unchanged. Frame cap raised
from 1 MiB to 8 MiB in Rust and Python so Rust can send full transcripts to the
adapter subprocess.

Cross-language fixtures: tests/fixtures/agent (3 valid, 8 invalid). Each invalid
fixture is rejected by Rust and Python themselves, not only by the schema.
Tests: crates/harness-core/tests/agent_contract.rs (6), intelligence/tests/test_agent_types.py (14).
Gate on macOS arm64, 2026-11-07: fmt, clippy -D warnings, cargo test workspace
(313 passed), ruff, mypy, pytest (169 passed). No paid calls or dependencies.

## CC-03 — Native tool-use turns in provider adapters

New `harness_ai.providers.turns`: pure request builders and response parsers for
Anthropic Messages (tools, tool_use/tool_result, `cache_control` on the system
prefix plus a rolling breakpoint on the last block when cache pricing is enabled),
OpenAI Responses (function tools, function_call/function_call_output, store=false)
and OpenAI-compatible chat completions (tools/tool_calls, role "tool" results).
Stop reasons are normalized. A max_tokens stop drops incomplete tool calls so the
transcript never holds an unanswerable call. Malformed tool arguments reach the
agent loop as data (`__invalid_arguments__`) instead of failing the call. Calls to
tools that were not offered are invalid turns. The adapter subprocess serves
`model.turn` with official-endpoint enforcement for native providers. The key
stays in the adapter env and never appears in responses.

Contract tightened: tool names follow the provider rule `^[A-Za-z0-9_-]{1,64}$`
(no dots) in Rust, Python and the schema. New invalid fixture
turn_request_dotted_tool_name.

Split: SSE streaming with an idle timeout moves to CC-03b. Non-streaming calls
keep the 600 s per-call ceiling for now. Reasoning items from OpenAI reasoning
models are not replayed between turns (store=false); revisit in CC-03b.

Tests: intelligence/tests/test_turns.py (10), two serve_provider tests in
test_broker_stdio.py. Gate: ruff, mypy, pytest 182 passed; harness-core contract
tests pass. No network or paid calls.

## CC-02 + CC-04 — Rust-owned transcript and Claude Code-style agent loop

Live tasks now run a tool-use conversation instead of the structured-action coder.

Rust (`live.rs` `LiveBroker::turn`, served as brokered `model.turn`):
- owns the transcript and appends worker content idempotently, keyed by `expect_seq`;
- pins the system prompt and tool list on the first turn;
- validates the full transcript and every assistant turn (only offered tools);
- reserves worst-case spend from the serialized request, settles to measured cost;
- caps requests at 6 MiB and checks context-window fit.

The engine routes `model.turn` through the same provider-call audit as
`model.complete`, the supervisor counts it as a model turn, and live assignments use
role `agent`.

Python:
- `agent_loop.py`: the loop and Nova's own system prompt.
- `agent_tools.py`: Read/Edit/Write/Glob/Grep/Bash/TodoWrite mapped onto the repo.*
  and cmd.run brokers, with numbered Read output.
- Tool mistakes return as is_error results; the loop continues.
- Recovery reminders for max_tokens stops and repeated identical failures.
- A verification nudge when changes are unverified.
- Idempotent transient retries; a final-turn reminder.

Bug fixed (would have hit real runs): commands run by the agent left `__pycache__`
and similar byproducts in the worktree, and the diff gate then blocked the task as
out of scope. The command broker now removes new untracked out-of-scope files and
tool caches after each command; in-scope outputs and pre-existing files are kept.

Second fix: Bash rejected quoted arguments containing `;` because of a naive
substring check. Only bare operators are refused now.

Scope deviation from HANDOVER_V3 CC-02: the transcript is held in memory per
attempt, not yet in SQLite. Crash-resume and `nova chat --resume` need the
persisted store, so persistence is split to CC-02b.

Tests:
- Rust live_turn.rs (5): prefix pinning, idempotent retry after transient failure,
  stale-seq denial, forged tool_result denial, spend-cap reservation.
- broker_command command_artifacts_outside_scope_are_removed.
- live_e2e.rs (8) ported to native tool calls. The scripted model now reads, writes,
  runs checks with Bash and finishes, as a real agent would.
- Python test_agent_loop.py (16).

Gate on macOS arm64, 2026-11-07: fmt, clippy -D warnings, cargo test workspace
(319 passed), ruff, mypy, pytest (198 passed). Offline demos: 3 tasks, 100 tasks,
fault, cancel all PASS. No paid calls, push or dependencies.

## Handover v3 continuation — 2026-11-07

User requested completion of Handover v3. Existing agent/cc was reviewed and
fast-forwarded into main at 36a91a3. Review gate on macOS arm64: 319 Rust tests,
198 Python tests, fmt, clippy, ruff lint/format, mypy, desktop build and offline
demos (3, 100, fault, cancel) passed. No paid provider calls were authorized.

Implementation order starts with CC-05 then CC-10, followed by the dependency
graph in HANDOVER_V3_AGENT_LOOP.md. Larger tickets will use reviewable sub-tickets.
CC-05 is split before implementation: a = read ledger/enforcement; b = exact-edit
extensions and model-facing MultiEdit. Existing CC-01..04 are partial relative to
the full handover: protocol negotiation, durable transcripts, streaming and
parallel reads still need completion. They are not considered fully done.

## CC-05a — read-before-edit ledger

Per-agent-attempt evidence now records SHA-256, mtime and visible read ranges.
Existing-file edits require a prior Read and unchanged bytes/mtime. All overwrites
require complete read coverage, including small files. New files remain writable
without Read. Numbered native Read output caps individual lines at 2000 characters;
clipped lines never authorize a full overwrite. Unchanged native reads use a stub.
Legacy content remains available for v1 consumers. Native Read no longer clips the
broker's already-bounded result a second time after recording read coverage.

Dependency: sha2 0.10.9 was already locked transitively; adding a direct dependency
replaces the old non-cryptographic fingerprint with the handover's SHA-256 contract.
Tests edit_requires_prior_read and edit_rejects_stale_file both failed before the
implementation. Additional tests cover partial/full overwrite, per-agent isolation,
unchanged reads and Unicode long-line truncation. The existing hardlink test now
reads before overwriting; its external-inode protection assertion is unchanged.
Validation on macOS arm64: cargo fmt --all; cargo clippy --locked --offline
--workspace --all-targets -- -D warnings; cargo test --locked --offline --workspace
(325 passed); from intelligence/: uv run --locked --offline ruff check .,
ruff format --check ., mypy, pytest -q (198 passed);
uv run --locked --offline --project intelligence python scripts/offline_demo.py
--tasks 3 (PASS); git diff --check (PASS). Path traversal, symlink and hardlink
protections remain covered. No paid calls. The CC-17 eval harness does not exist
yet, so pre-change eval metrics are unavailable; establish that baseline in CC-17.


## CC-05b — replace-all and atomic MultiEdit

repo.patch now optionally accepts replace_all or a bounded edits[] batch. Edits
are evaluated sequentially in memory; all replacements must succeed before the
single atomic write. Ambiguous errors include occurrence counts. Expansion is
checked before allocation and every intermediate batch result respects 1 MiB.
Successful edits return a numbered snippet. The native MultiEdit description and
schema are offered only with the existing repo.patch grant; Python forwards the
entire batch in one broker call. Existing path and read-ledger checks apply.

replace_all_replaces_every_occurrence and multiedit_is_atomic_on_failure failed
before implementation. New adversarial tests cover traversal/symlinks for both
exact-edit forms. Python tests assert the atomic mapping and unchanged scope state.
The tool-list assertion now includes MultiEdit.

macOS arm64 validation:
- cargo fmt --all --check; cargo clippy --locked --offline --workspace --all-targets -- -D warnings — PASS.
- cargo test --locked --offline --workspace — PASS, 329 tests.
- From intelligence/: uv run --locked --offline ruff check .; ruff format --check .; mypy; pytest -q — PASS, 199 tests.
- uv run --locked --offline --project intelligence python scripts/offline_demo.py --tasks 3 — PASS.
- git diff --check — PASS.
No paid calls or new dependencies. CC-17 baseline metrics remain unavailable until
its harness is implemented; this does not claim the handover-wide eval gate passed.

## CC-02b — persisted agent transcripts

Migration 0013 adds `agents`, append-only `transcript_blocks` and `compactions`
(update/delete triggers abort). `harness_store::agents` provides `ensure_agent`,
`pin_agent_prefix`, `append_blocks` (sequence-checked, idempotent), `load_agent`
(respects compactions) and call reservation/settlement. Content is redacted with
`redact_sensitive` before it is persisted or dispatched; that function keeps task paths
intact and has no diagnostic-log truncation. `LiveBroker::with_transcript_store` restores
the transcript, pinned prefix, call count, reserved spend and used output after a broker
restart. The agent id is derived by Rust from run/task/attempt.
Tests: harness-store tests/agents.rs (append-only ordering, compaction visibility,
redaction), live_turn.rs (restore after restart, spend cap after restore, redaction
before dispatch, assembled_request_respects_grant). Snapshot gate: fmt, clippy, 339 Rust
tests, ruff, mypy, 199 Python tests.

## CC-06 — ripgrep-compatible Grep and mtime-sorted Glob

`repo.glob` accepts an optional worktree `path` and returns newest files first.
`repo.search` supports `files_with_matches` (default), `content` and `count` output
modes, `-A/-B/-C` context, `type` and `glob` filters, `-i`, multiline and `head_limit`
with a truncation note. It runs in-process (`ignore` + regex), respects .gitignore and
has no `rg` dependency. Native Grep/Glob descriptions and inputs follow suit.
Tests: broker_read.rs (glob_sorted_by_mtime, grep_* parity tests),
test_search_tools.py. Snapshot gate: fmt, clippy, 347 Rust tests, ruff, mypy,
203 Python tests.

## CC-07a — parsed Bash commands, persistent cwd, merged output

Split: a = broker semantics; b = model-facing BashOutput/KillShell, shell cleanup on
agent exit and the remaining tests.
`cmd.run` accepts a `command` string. Rust parses it with POSIX shlex (D4). Simple
words run as argv. Operators, globs, variables or substitutions become an explicit
`sh -c` argv, which approval classification treats as a shell command needing a rule
or exact approval (unavailable on non-Unix). A standalone `cd` persists per agent and
cannot leave the worktree. stdout/stderr are merged through one pipe and capped at
30k chars with middle elision. Each command runs in its own process group, which is
killed on timeout or cancellation. The default timeout is 120 s, max min(600 s, task
timeout). Background shells (≤4 per agent) exist in the broker as `cmd.output` and
`cmd.kill`. Python now delegates all parsing to Rust.
Tests: broker_command.rs (simple_command_runs_as_argv, pipeline_requires_rule_or_approval,
cd_persists_within_worktree_only, output_elided_in_middle, git_push_denied_by_default,
curl_denied_by_default), test_agent_loop.py updates. Snapshot gate: fmt, clippy,
353 Rust tests, ruff, mypy, 203 Python tests.

## CC-10 — permission modes and allow/ask/deny rules

`harness_core::permissions`: `PermissionMode` (default, acceptEdits, plan, trusted),
the `Tool(specifier)` rule grammar (path globs for file tools; shlex word-boundary
argv prefixes for `Bash(cmd:*)`), and `PermissionEngine::decide_with_grant`. Precedence:
untrusted project → deny everything; deny rules; plan mode denies mutations; ask
rules; allow rules; approved-plan grants (scoped edits and exact acceptance argv at the
root); read-only tools; risky/shell Bash → ask even in trusted mode; then the mode.
`harness_runtime::permissions::load_settings` layers user, project and local settings
(128 KiB cap; fails closed) and always denies edits to the project settings files.
Every repo/command tool call in the engine is checked after Bash normalization. `ask`
maps to the existing approval store; file-operation approvals bind tool, path and the
SHA-256 of the full input. Migration 0014 adds a revision-checked per-project mode
override with an append-only audit. The daemon exposes GET/POST
`/v1/projects/{id}/permissions` (auth, 409 on stale revision, trusted needs trusted-local).
Tests: core tests/permissions.rs (deny_overrides_allow, local_overrides_project_overrides_user,
bash_prefix_rule_matches_only_word_boundary, edit_glob_rule, plan_mode_denies_mutations,
untrusted_project_cannot_execute_any_mode), daemon mode_change_requires_auth_and_revision,
provider_settings precedence and invalid rules, live_e2e
plan_mode_denial_reaches_model_and_prevents_commit. Snapshot gate: fmt, clippy, 364 Rust
tests, ruff, mypy, 203 Python tests.

## CC-17 — offline agent evals and versioned prompts

`intelligence/evals/` runs 21 reviewed tasks in disposable repositories through the
real CLI, daemon, native agent loop and Rust brokers against a loopback scripted
provider. Cases: bug fix, feature, refactor, multi-file, flaky test, large file edit,
ambiguous request and more. Reports cover verified checks, commit status, diff lines,
turns, tokens, cost, tool-error rate and cache ratio. Scripted token numbers are
labeled as fixture data. `--baseline` fails on a pass-rate drop above 5 points or
token growth above 15%. CI runs the scripted suite after the build.
The agent system prompt moved to `intelligence/prompts/agent.md` (packaged in the
wheel). `prompt_version` hashes the template plus the offered tool definitions, and
the hash is embedded in the pinned system prefix.
Tests: test_evals.py (eval_runner_scripted_mode_deterministic, prompt_version_recorded).
Baseline at this commit: scripted pass_rate 1.0 over 21 cases, mean 4.05 turns.
Snapshot gate: ruff, mypy, 207 Python tests, scripted suite pass.

## CC-07b — background shells for the model

Bash accepts `run_in_background`; it returns a `shell_id` (≤4 concurrent per agent).
New native tools BashOutput (`cmd.output`) and KillShell (`cmd.kill`) poll or stop a
shell. They are offered only when Rust grants those broker tools, which the engine now
does for every task. After the agent exits, the engine calls `shutdown_background`
before verification and the diff gate. This kills each shell's whole process group, so
background processes cannot outlive the agent or touch the tree being verified.
Tests: broker_command.rs background_shell_poll_and_kill (poll, kill, cached final result,
unknown id, exit code, 4-shell cap) and shells_killed_on_agent_exit (shell and its
grandchild both die); test_agent_loop.py mapping and grant-gated offering.
Gate: fmt, clippy, 374 Rust tests, ruff, mypy, 209 Python tests, scripted evals
pass_rate 1.0 (mean turns 4.05, unchanged).

## CC-12 — tiered routing, measured complexity and escalation

`harness_core::routing_tiers`: `ModelTier` (fast/main/strong/plan), `RoutingPolicy`
accepts `fast`/`main`/`strong` as aliases of `low_model`/`medium_model`/`high_model`
(legacy config unchanged), role defaults (explore/compaction/classifier/title → fast,
debugger after 2 fix rounds → strong), a deterministic heuristic score (goal length,
candidate files, LOC, directory spread, keywords, test presence) that can only raise
planner ratings, and `EscalationSignals` (2 failed acceptance checks, 3 consecutive
tool errors, 2 truncated turns, compaction). Coder tiers reproduce the legacy
`route()` exactly when no evidence raises them.
`harness_runtime::routing::measure` scores a task's candidate scope in its worktree.
The engine routes every live task through `LiveConfig::route_task`, observes broker
outcomes itself (worker claims never count) and records each `model.routed`
`{role, tier, model, reason, score}` as a task event. Before a turn, `LiveBroker`
switches to the next tier in the same transcript when a signal is pending; the
worker keeps naming its assigned model. An unaffordable escalation denies the turn
with `blocked: escalation ... unaffordable` before dispatch.
Limits: the fast-tier classifier call for ambiguous scores is not wired yet (the
`ambiguous` flag is computed and recorded only); escalation only switches within the
current provider's credentials; the escalated tier is not persisted across a broker
restart (signals are serializable for a later ticket).
Tests: routing_tiers unit tests (legacy_low_medium_high_maps_to_tiers,
heuristic_scores_large_crosscutting_goal_high, classifier_called_only_when_ambiguous,
plan_cannot_lower_complexity, explore_subagent_uses_fast_tier,
escalates_after_two_failed_fix_rounds, coder_tiers_match_legacy_route), live_turn.rs
(routing_event_emitted_with_reason, escalation_respects_budget), live_e2e asserts a
recorded `model.routed` per task. Gate on macOS arm64: fmt, clippy -D warnings, 377
Rust tests, ruff, mypy, 209 Python tests, scripted evals pass_rate 1.0 (mean turns
4.05, unchanged). No paid calls or new dependencies.

## CC-09 — todo tool, reminders and project memory

TodoWrite is brokered through `todo.write`: Rust validates the full replacement list
(≤50 todos, ≤500 chars per field, known statuses, at most one `in_progress`; missing
`activeForm` falls back to the content), redacts it and records a `todo.updated` task
event that CLI/desktop can stream. A Rust rejection is returned to the model as a tool
error. The loop adds a `<system-reminder>` after 10 tool calls without a TodoWrite on
multi-step work (existing todos, or 20+ calls), carrying the open items. Reminders
only ride on the latest user message.
`harness_runtime::project_memory` loads `~/.nova/NOVA.md`, then `NOVA.md`, `CLAUDE.md`
and `AGENTS.md` from the repository root down to the working directory. Each file is
capped at 40 KB (128 KB total) with a truncation note. Symlinks are ignored, and
content is redacted before use. The engine serves it as `project_memory` in
`task.describe`. The agent appends it to the pinned system prompt under
"# Project memory", so it stays in the cached prefix.
Tests: tests/project_memory.rs (project_memory_loaded_root_to_cwd,
project_memory_ignores_symlinks_and_redacts, single_in_progress_enforced), live_e2e
todo_events_streamed_and_project_memory_in_prefix (the system prefix is byte-identical
across every provider request), test_agent_loop.py
(project memory + reminders_do_not_change_prefix_hash, Rust todo rejection as error).
Gate on macOS arm64: fmt, clippy -D warnings, 381 Rust tests, ruff, mypy, 211 Python
tests, scripted evals pass_rate 1.0 (mean turns 4.05, prompt version unchanged).

## CC-14 — verification feedback in the same transcript (supersedes H-090)

When the agent ends its turn without tool calls, it calls the brokered `task.verify`.
Rust (`harness_runtime::feedback::verify_round`) runs the task's acceptance checks
with the same allowlisted verifier and artifact cleanup as the committer. On failure
it returns the failing argv, exit code and a redacted 8 KB output tail. The loop
appends this feedback as the next user turn of the same transcript.
- Rounds are bounded at `MAX_FIX_ROUNDS` = 3 and counted by Rust per attempt. Each
  failed round is recorded as a `verify.round` task event, alongside the
  `test_results` evidence.
- After the third failure the agent fails with "acceptance checks still failing after
  3 fix rounds" and the task Blocks with that evidence.
- Each failed round feeds the CC-12 escalation ladder. Model-run Bash checks and
  non-zero exits no longer count as fix rounds or tool errors; only broker errors
  count as tool errors.
- The committer still re-runs every check, so a model claim never counts as a pass.
- Stop hooks (CC-11) are not implemented yet; they will run before `task.verify`.
- Workers without the `task.verify` grant keep the previous verification nudge.
Tests: live_e2e failing_check_feeds_back_and_agent_fixes (fixes on round 2, feedback
contains the assertion text and exit code), fix_rounds_bounded_then_blocked_with_evidence
(3 recorded rounds, no fourth turn, no commit), model_claim_never_counts_as_pass;
test_agent_loop.py feedback re-entry and exhausted-round failure.
Gate on macOS arm64: fmt, clippy -D warnings, 384 Rust tests, ruff, mypy, 213 Python
tests, scripted evals pass_rate 1.0 (mean turns 4.05).

## CC-11 — lifecycle hooks executed by the runtime

`harness_core::hooks`: event enum, `HookSpec {matcher, command argv, timeout_seconds}`,
anchored matchers, validation (non-empty argv, valid pattern, timeout 1..=60 s, ≤16
per event) and layer merging. The settings loader reads `hooks` from the user, project
and local files (in that order) and fails closed on invalid hooks.
`harness_runtime::hooks::run` executes each matching hook as argv in the worktree,
with JSON on stdin, the env allowlist, a 60 s cap and 16 KiB of captured output.
- Exit 0 adds stdout (or JSON `additionalContext`) as model context. Exit 2, or JSON
  `decision: block`, blocks with stderr/reason. Other exits and timeouts don't block.
- Hooks run only when the project is trusted.
- Engine wiring: PreToolUse can deny a brokered tool (`hook_blocked: <stderr>`).
  PostToolUse output is attached as `hook_context`, and the agent loop turns it into a
  `<system-reminder>`.
- A blocking Stop hook (run before `task.verify`) returns the agent to work, at most
  3 times. SessionStart output joins the pinned prefix after project memory.
- Every invocation is recorded as a `hook.run` task event with exit code, timing and
  output tails. `run_command_with_stdin` feeds hook input.
- Not wired yet: UserPromptSubmit (CC-16), SubagentStop (CC-13), PreCompact (CC-08).
- A formatter that rewrites a file makes the read ledger report it stale, so the agent
  re-reads before editing again.
Docs: CONFIGURATION.md "Lifecycle hooks".
Tests: tests/hooks.rs (matcher, validation, hooks_disabled_for_untrusted, settings
precedence), live_e2e (pretooluse_exit2_blocks_with_stderr_to_model,
posttooluse_formatter_runs_after_edit, stop_hook_can_force_continue,
hook_timeout_does_not_hang_agent).
Gate on macOS arm64: fmt, clippy -D warnings, 392 Rust tests, ruff, mypy, 213 Python
tests, scripted evals pass_rate 1.0 (mean turns 4.05).

## CC-08 — model-summarised context compaction (D3)

New brokered `model.compact`, implemented by `LiveBroker::compact` with helpers in
`harness_runtime::compaction`:
- Everything before the last 4 assistant turns is rendered as data for the
  summariser. Tool results keep their head and tail; the newest history is kept
  first, within 400 KB.
- The summary is written by the routing policy's fast-tier model on the same
  provider, falling back to the current model. The call has no tools offered, a
  structured summary prompt and a 4096-token output allowance.
- The summary call is reserved, settled and capped like any model turn, counted as a
  model turn by the supervisor, and audited in the engine's provider-call path.
- The replacement user message keeps the task message (with its acceptance commands)
  verbatim. It then adds the summary and a deterministic `<compaction-facts>` block:
  files changed, commands with exit lines and failing-output tails, and the latest
  Rust verification feedback.
- The compaction is persisted through the append-only `compactions` table, so
  restores serve the compacted view. Compaction is a CC-12 escalation signal.
- PreCompact hooks run first and may veto it.
- The agent loop triggers compaction when the last turn's total tokens reach 85% of
  `context_window` (now in the runtime context). It also compacts once and retries
  when Rust refuses an oversized transcript. A refused compaction is non-fatal.
- Provider builders omit an empty `tools` array.
- The handover's facts extractor was `memory.py`. Since Rust owns the transcript,
  facts are extracted in Rust; `memory.py` stays for the legacy coder.
- Manual `/compact` arrives with CC-16.
Tests: live_turn.rs (compaction_preserves_changed_files_and_failing_tests,
compaction_never_drops_acceptance, compacted_request_smaller_than_threshold,
compaction_cost_recorded, compaction_persists_across_broker_restart),
test_agent_loop.py compaction_triggers_at_threshold.
Gate on macOS arm64: fmt, clippy -D warnings, 397 Rust tests, ruff, mypy, 214 Python
tests, scripted evals pass_rate 1.0 (mean turns 4.05).

## CC-13 — brokered subagents via the Task tool

The model-facing `Task` tool (offered when Rust grants `agent.spawn`) starts a
subagent with a fresh transcript. Several Task calls in one response travel as one
`agent.spawn` batch. Rust runs the children concurrently on the parent's task (a
poll-based join, so no extra spawned tasks), each as its own Python worker process
supervised like a task agent.

`harness_runtime::subagents` policy:
- Built-in types: explore/reviewer are read-only (explore on the fast tier),
  debugger/general may write. Project types come from `.nova/agents/*.md`
  frontmatter (name, description, tools, model) and are validated.
- Depth ≤2 and ≤4 concurrent per engine.
- Budget: a quarter of the parent's remaining spend and output per batch, reserved
  up front and settled to the children's measured use, so it is never additive.
- A child never exceeds its parent's tier (`inherit` uses the parent's).
- Children in a parallel batch are read-only. Read-only children run in plan mode,
  with Bash limited to inspection commands or exact acceptance argv, and deny rules
  apply.
- Each child gets its own read ledger, cwd and background shells. Its transcript is
  stored under `<task agent id>/d<depth>-<type>-<n>` with `parent_id` and type.
- Only its final message (≤16 KB) returns. Each child is recorded as an
  `agent.spawned` event with its cost. SubagentStop hooks annotate the report.

Python side: a subagent mode in the agent loop, using a new `prompts/subagent.md`
plus role instructions with its own prompt-version hash. The agent prompt now advises
delegating broad searches to explore.

Fix found by the e2e: Rust now clamps each turn's output allowance to what remains
instead of denying. Children and compaction spend output that the worker's own
accounting cannot see.

Inspection: store `list_run_agents`, daemon `GET /v1/runs/{id}/agents[?agent_id=]`,
and CLI `nova agents list|show`. Docs: CONFIGURATION.md "Subagents".

Limits:
- The parent's own stored reservation does not include children's spend; children
  persist their own rows.
- Child routing reuses the parent's policy; no per-type tier override in config.

Tests: tests/subagents.rs (child_budget_carved_from_parent, depth_limit_enforced,
explore_child_cannot_write_by_grant_or_command, child_result_capped,
custom_agent_frontmatter_loaded, child_cannot_raise_own_budget_or_tier), live_e2e
(explore_child_cannot_write_and_reports_to_parent,
parallel_task_calls_run_concurrently: two children in flight at once), daemon
agents_endpoint_lists_subagents_and_shows_transcripts, test_agent_loop.py (batch
order and validation, subagent mode).
Gate on macOS arm64: fmt, clippy -D warnings, 406 Rust tests, ruff, mypy, 216 Python
tests, scripted evals pass_rate 1.0 (mean turns 4.05). The prompt version changed
(Task tool and the delegation line); evals are unchanged.

## CC-18 — reviewer subagent with change-request rounds (supersedes H-100/H-101)

When `task.verify` passes, the engine's `review_gate` decides whether to review:
the task agent only, per the `review` setting (default `risky`: medium/high risk),
and only if the worktree has changes.
- The reviewer is a read-only `reviewer` subagent, built with the CC-13 constructor
  (`prepare_child`, extracted from `spawn_batch`). Its prompt holds the task, the
  acceptance checks, `git status` and the diff against HEAD (capped at 48 KB).
- Rust chooses its tier: strong for high risk, else main (`review::reviewer_tier`).
- Its budget is a quarter of the task's remaining budget, settled to measured use.
- The verdict is parsed from the last `VERDICT:` line. `request_changes` items go
  back to the coder as `task.verify` feedback in the same transcript, for at most 2
  rounds.
- After that, an unresolved or inconclusive review of a high-risk task returns
  `review_required`. The agent fails with that reason and the task Blocks for a
  human. Lower-risk tasks proceed.
- Every verdict is a `review.verdict` event (round, tier, agent id, cost, report
  tail). Settings gained `review` (`load_all_settings`/`LoadedSettings`).
- H-102 is not affected.
Docs: CONFIGURATION.md "Reviewer stage".
Tests: live_e2e review_request_changes_reenters_coder (feedback reaches round 2 and
the reviewer approves), review_rounds_bounded (3 reviews, 2 change rounds, then
final), high_risk_routes_reviewer_strong_and_requires_human (strong tier,
review_required, no commit); tests/review.rs (verdict parsing, mode precedence).
Gate on macOS arm64: fmt, clippy -D warnings, 411 Rust tests, ruff, mypy, 216 Python
tests, scripted evals pass_rate 1.0 (mean turns 4.05; eval tasks are low risk, so
there is no reviewer spend).

## CC-15a — agentic main planner in plan mode (CC-15 split)

CC-15 was split before coding:
- a: the main agent plans as a tool-use loop.
- b: a single-stream plan continues in the planner's transcript, and the main agent
  receives fan-out results and writes a synthesis.

`orchestrator::plan_goal` now runs `planner::run_planner`. The main agent is the
native agent loop in plan mode, on the project checkout, with:
- Read, Glob and Grep through `RepoReadBroker` (no write broker exists).
- Bash limited to allowlisted read-only argv. It runs with no shell and none of the
  task brokers' artifact cleanup, since this is the user's checkout.
- TodoWrite, compaction, and ExitPlanMode (`plan.exit`).
- The planning-route model and its routing policy (fast tier for compaction).
- A quarter of the run cap. Live grants settle to measured cost, and usage is summed
  for the plan metadata.
ExitPlanMode carries a markdown plan and structured subtasks. Python converts them with
the reviewed `to_proposal` rules; conversion errors return to the model as tool
errors. Rust deserialises the proposal and re-runs `orchestrator::validate`; failures
also go back to the model, which can fix the plan and resubmit. The first valid
submission ends planning. The daemon stores `plan_markdown` with the proposal, and
the existing human plan approval follows. `PlannedGoal` keeps the planner's system
prompt and transcript for CC-15b.
New prompt: `prompts/planner.md` (own prompt-version hash). The planner is nudged up to
twice if it stops without ExitPlanMode, then fails.
Not in this ticket: Task(explore) during planning (the subagent machinery lives in the
task broker), and single-stream continuation or synthesis (CC-15b). The one-shot
`plan.goal` adapter tool remains for compatibility but is no longer called by Rust.
Tests: live_e2e goal_starts_in_plan_mode_read_only_and_exit_plan_mode_creates_approval
(no write tools, Bash write denied, read-only git allowed, invalid runner returned as
an error, nothing written, plan awaiting approval), and
user_goal_is_decomposed_by_main_agent_and_completed_by_subagents (ported to plan
mode: explore, then ExitPlanMode, then a two-task fan-out); test_agent_loop.py
(ExitPlanMode conversion/submission/stop, nudge then failure).
Gate on macOS arm64: fmt, clippy -D warnings, 412 Rust tests, ruff, mypy, 218 Python
tests, scripted evals pass_rate 1.0 (mean turns 4.05).

## CC-15b — single-stream continuation and fan-out synthesis (completes CC-15)

`planner::persist_planning` records the planner's system prompt, tools, transcript and
model as a `planning.transcript` run event. The daemon writes it when a goal plan is
proposed.

Single-stream (a one-task plan, first attempt): the task's `LiveBroker` is seeded with
`continuation_seed(planning transcript)`.
- The final assistant turn's tool calls become text ("I submitted this plan for
  approval with ExitPlanMode: …"), so the seed ends cleanly and needs no tool results.
- The seed is persisted as the agent's first blocks. The worker starts at
  `runtime.transcript_seq`, and the prefix is sent on the first turn rather than at
  seq 0.
- The coder's task message is prefixed with "The user approved your plan… you are
  now in the task worktree".
- The execution prefix and tools (including write tools) are pinned as usual.
- Compaction keeps both the planner's goal message and the coder's task message, with
  acceptance, verbatim.

Fan-out (≥2 tasks): when the run reaches Completed, `planner::synthesize` re-runs every
task's acceptance argv in the integration worktree and records `run.final_checks`.
It then gives the planning model one turn continuing the planning conversation, with
a per-task summary (state, changed paths, last check, final-check results). The text
is recorded as `run.synthesis`. Synthesis is best effort and never fails a completed
run. Its spend is capped at a tenth of the run cap (an in-memory broker, settled to
measured cost).

Tests: live_e2e single_stream_plan_continues_same_transcript (the coder's first request
carries the planner's goal, its Grep exploration and the submitted plan, then the
approved task, with write tools; no synthesis call), and
user_goal_is_decomposed_by_main_agent_and_completed_by_subagents extended for
disjoint_plan_fans_out + main_agent_receives_subtask_summaries_and_synthesizes (2
tasks, final checks pass, synthesis continues the planning transcript); tests/planner.rs
seed conversion.
Gate on macOS arm64: fmt, clippy -D warnings, 414 Rust tests, ruff, mypy, 218 Python
tests, scripted evals pass_rate 1.0 (mean turns 4.05), offline demo --tasks 3 PASS.

## CC-03b — streamed native turns with an idle timeout

New `harness_ai.providers.sse`.
- Anthropic Messages and OpenAI Responses turns are sent with `stream: true`.
- A stream that sends no bytes for 60 s fails as a transient error, which the agent
  loop retries idempotently.
- SSE frames are decoded with CRLF and split-chunk handling; comments and keep-alives
  are ignored.
- Anthropic streams are reassembled: text deltas are joined, and partial tool-input
  JSON is accumulated per content-block index (unparsable input reaches the loop as
  `__invalid_arguments__`). Usage from message_start and message_delta is merged.
- Responses streams use the terminal `response.completed`/`response.incomplete`
  object.
- Stream error events are classified (overloaded/api/rate-limit/server are
  transient). A stream that ends early is transient. A plain-JSON reply to a stream
  request is accepted unchanged.
- The reassembled body goes through the existing parsers, so stop-reason, usage and
  tool validation are identical.
- Compatible chat endpoints are not streamed: not all of them report usage when
  streaming, and Rust needs measured usage.
- The per-call wall clock (≤600 s, enforced by Rust) is unchanged. Live text streaming
  to the CLI/desktop belongs with CC-16.
Tests: test_turns.py partial_tool_json_accumulates, responses stream,
sse_idle_timeout_is_transient, stream error classification, compatible chat stays
non-streaming. Gate: ruff, mypy, 223 Python tests, 414 Rust tests, scripted evals
pass_rate 1.0.

## CC-16 — interactive and headless agent sessions

The user asked for the simplest CLI chat, like other terminal harnesses. Sessions
therefore run in place in the current repository (D5's `--in-place` behaviour as the
chat default, with the user approving each mutation). This needs no session worktree
and no `nova land` (H-115 is still open).

`harness_runtime::chat::ChatSession` holds one Rust-owned conversation for the
session. Each user message runs the native agent loop in a fresh worker that
continues the same transcript; the prefix is identical, so the cache stays warm.
- Model: the routing policy's main tier, or `--model`. The fast tier is used for
  compaction.
- Tools: Read/Glob/Grep/Edit/MultiEdit/Write/Bash/BashOutput/KillShell/TodoWrite and
  compaction.
- Permissions: the PermissionEngine with the user's settings and mode. `ask` becomes a
  terminal prompt (yes/no/always; "always" covers edits, or the same program and
  subcommand for Bash). Read-only inspection commands are allowed without asking, and
  deny rules and plan mode always win. Headless runs refuse anything that needs a
  prompt, with an actionable message.
- The command broker's artifact cleanup is disabled in chat, so nothing is deleted
  from the user's checkout.
- Ctrl-C cancels the turn through the supervisor. `LiveBroker::repair_interrupted`
  closes unanswered tool calls and adds an assistant note. The next message is marked
  "[The user interrupted your previous turn.]".
- Sessions are saved atomically after every turn under `<data-dir>/sessions/`, and
  `--resume`/`--continue` seed a new broker from them.
- New prompt: `prompts/chat.md` (own prompt version).

CLI (`apps/cli/src/chat.rs`):
- `nova chat [--resume ID | -c] [--model] [--permission-mode] [--max-turns]`: a REPL
  with live `● Tool(args)` / `⎿ result` lines, todos and coloured prompts (NO_COLOR
  respected). Slash commands: /help /clear /compact /cost /model /mode /todos /exit.
- `nova -p PROMPT|- [--output-format text|json|stream-json]`: json prints one stable
  result object (type, session_id, result, is_error, error, num_turns, cost_usd,
  output_tokens). stream-json prints tool_use/tool_result/assistant/todos events,
  then the result. Exit status is 1 on error.

Not included:
- daemon SSE/desktop session panel;
- Task subagents inside chat;
- hooks in chat (repo hooks would run code from the repo without a trust step);
- token-level text streaming to the terminal (text appears per model turn).

Tests: tests/chat.rs (headless denial and acceptEdits in-place write, interactive
always-approval with read-only git unprompted and follow-up in one transcript,
interrupt_appends_marker_and_waits, resume_restores_transcript, path-safe ids);
apps/cli/tests/headless.rs (headless_json_schema_stable for json/stream-json/text,
REPL with slash commands and a saved session).
Gate on macOS arm64: fmt, clippy -D warnings, 420 Rust tests, ruff, mypy, 223 Python
tests, scripted evals pass_rate 1.0.

## CC-16b — live reply streaming and task status in chat

Reply text now appears as it is generated, and the chat shows what the agent is
working on, as Claude Code does.
Sources checked:
- Anthropic `content_block_delta` / `text_delta`:
  https://platform.claude.com/docs/build-with-claude/streaming
- OpenAI `response.output_text.delta`:
  https://developers.openai.com/api/reference/resources/responses/streaming-events

Pipeline:
- `sse.request_stream` gained an `on_event` callback, and `text_delta` extracts visible
  text per dialect (tool-input JSON is never shown).
- `provider_turn(on_text=…)` uses them. When Rust sets `NOVA_STREAM_DELTAS=1`, the
  adapter writes each delta as a correlated `progress` frame before the
  `tool_response`.
- Rust `invoke_with_progress` relays those frames (redacted) to a
  `LiveBroker::set_delta_sink` callback. The overall timeout still bounds the call.
- Compatible endpoints are not streamed, so their text still appears per turn.

Terminal UI (`apps/cli/src/chat.rs`):
- A shared `Screen` owns the status line, streamed text and todos.
- The animated status line is `✻ <in-progress todo activeForm> · done/total tasks…
  (Ns · ctrl-c to interrupt)`, falling back to "Thinking", "Running <cmd> (+N
  more)" or "Preparing N tool calls". It only runs on a TTY.
- Streamed text is printed once: the per-turn text isn't repeated.
- Todo updates render as a ☐/◼/☒ "Update Todos" checklist.
- Parallel tool calls are queued and printed as each starts, with its `⎿` result
  directly below. Refused calls are still paired with their result.
- Approval prompts pause the status line.

Fix found while driving the UI under a pseudo-terminal: a very short API key (e.g. a
1-character test key) was registered for exact masking. That rewrote every occurrence
of that text in transcripts and broke turns with "invalid redacted turn". Secrets under
8 bytes are no longer exact-masked; pattern masking still applies.

Not done: the user asked to drive the UI with Ego Lite (citrolabs' agent browser). It
is not installed here; installing it means a third-party app that shares logged-in
browser state, and it drives browser UIs rather than a terminal. Web sources were
fetched with the built-in search, and the terminal UI was verified with `script(1)`
under a pseudo-terminal against a scripted provider.
Tests: Python live_text_deltas_reach_the_callback; Rust
progress_frames_stream_to_the_sink_before_the_response (scripted adapter, redacted
deltas) and short_secrets_do_not_mask_ordinary_text; CLI unit tests for checklist
rendering, task status labels, call/result pairing and no duplicate streamed text.
Gate: fmt, clippy -D warnings, 430 Rust tests, ruff, mypy, 224 Python tests, scripted
evals pass_rate 1.0.

## Chat Browser tool backed by Ego Lite

The user asked that chat use Ego Lite (citrolabs' agent browser) when it needs a
browser. Interface sources: https://github.com/citrolabs/ego-lite,
https://github.com/citrolabs/ego-lite/wiki, https://lite.ego.app/document/en/docs/ego-browser.
Ego Lite runs a JavaScript script on stdin (`ego-browser nodejs`) with helpers such as
useOrCreateTaskSpace, openOrReuseTab, snapshotText, click, fillInput, pressKey,
captureScreenshot and cliLog.

`harness_runtime::browser`:
- Structured actions (open/snapshot/click/type/press/scroll/back/tabs/screenshot/
  close). The model never supplies JavaScript: Rust generates the script with
  JSON-escaped values.
- Only http(s) URLs without embedded credentials. Refs are `@N` or CSS selectors.
- One Task Space per chat session ("nova chat <id8>"), with a minimal environment
  passthrough (no API keys), a 90 s timeout and 30k chars of output.
- Output is redacted and wrapped in `<browser-page>` with an untrusted-data notice.
  The current URL is tracked from the reported `URL:` line.

Permissions:
- New tool `Browser` with `domain:` rules (host and subdomains; `WebFetch` uses them
  too).
- Browser, WebFetch and WebSearch are never auto-allowed by any mode, including
  trusted; they need an allow rule or user approval. Plan mode denies them.

Chat:
- The tool is offered only when `ego-browser` is found (`NOVA_EGO_BROWSER`, PATH,
  common dirs).
- "yes" approves the current site until the page leaves it; "always" approves the
  domain for the session. Headless runs refuse without a rule.
- Task agents and subagents are not granted the browser.

Ego Lite is not installed on this machine, so the integration was tested against a
script that stands in for `ego-browser nodejs`, not the real app.
Tests: tests/browser.rs (URL policy, script injection, never auto-allowed, domain
rules, plan mode), tests/chat.rs (per-site approval flow with recorded Ego Lite
scripts, untrusted wrapping, headless needs a domain rule, tool hidden when not
installed). Gate: fmt, clippy -D warnings, 436 Rust tests, 224 Python tests, scripted
evals pass_rate 1.0.

## Bare `nova` opens chat

Typing `nova` used to start the background service and exit, so no interactive
screen appeared. On a terminal (stdin and stdout are TTYs), bare `nova` now opens
`nova chat` in the current repository. Pipes and scripts keep the old behaviour, and
`nova start` is unchanged; the desktop app and release scripts always pass explicit
commands. Missing-provider errors now say to run `nova providers add <provider>`. An
empty session no longer prints a "saved" line.
The user's `~/.local/bin/nova` (first on PATH) was a stale pre-chat build. It was
replaced with the current release build; the previous binary was kept beside it as
`nova.previous-<timestamp>`.

## Claude Code compatibility and more providers

Safety: Bash deny/ask rules and risky-command detection now look inside compound
commands; "always" on a shell script or risky command covers only that exact command.
Chat: hooks, a per-folder trust prompt, the input box, edit diffs, markdown, plan
approval (PresentPlan), custom commands and skills, `/resume`, `/init`, `/model ID`.
Compatibility: `.claude` settings, hooks, rules, agents and memory; `-p` as a flag, a
positional prompt, top-level `-c`/`-r`, `--allowedTools`, `--disallowedTools`,
`--append-system-prompt`; Claude-shaped headless events (fields added, old ones kept,
except that `tool_use`/`tool_result` events are now `assistant`/`user`).
Providers: presets for Gemini, Groq, DeepSeek, Mistral, xAI, Together, Fireworks,
Cerebras, Ollama and LM Studio; Gemini thought signatures persist in transcripts.
Not done: Task in chat, MCP, WebFetch/WebSearch, images, thinking controls, streaming
for compatible providers. No live provider call was made for any new preset.

## F-01: Domain-neutral chat and team prompt overlays (HANDOVER_V5_TEAMS.md)

- `UseCase` gains `research`, `explain` and `career` (Rust, `schemas/task.schema.json`,
  `plan.py`); `nova routes set` accepts them. The desktop picker is unchanged because
  it also drives daemon task plans.
- `intelligence/prompts/chat.md` is now domain-neutral. Coding guidance moved to the
  built-in `dev` team overlay, `crates/harness-runtime/teams/dev.md`, embedded in the
  binary (`harness_runtime::teams`). Rust sends the team's name and prompt in the chat
  `task.describe`; Python appends `# Team: <name>`, and the prompt version hash covers
  the overlay (hashes without an overlay are unchanged).
- Sessions save their team (older sessions default to `dev`). The session task uses the
  team's use case, and a route saved for that use case now chooses the chat model;
  before, chat always took the main tier of the default policy.
- An unknown team is refused with the available names. Chat in a non-git directory
  is covered by a test (the CLI already fell back to the current directory).
Tests: 4 new in `crates/harness-runtime/tests/chat.rs`, 3 in
`intelligence/tests/test_chat_prompt.py`. Gate: fmt, clippy -D warnings, 461 Rust tests,
228 Python tests, ruff, mypy.

## F-02: Task subagents in chat

- Chat grants `agent.spawn`. `harness_runtime::chat` gains a child broker
  (`chat_task.rs`) that applies the same rules as the daemon's Task tool: built-in or
  custom type (`.nova/agents`, `.claude/agents`), the type's tier capped at the parent's,
  a budget carved from the session's remaining cap (reserved, then settled with actual
  spend), at most 8 per batch and 4 running at once, and no writes for parallel
  children or in plan mode. Chat children cannot spawn.
- Children share the session's permission state and terminal. Approvals are asked
  with the child's label (`[general#1] ...`), "always" applies session-wide, headless
  children follow the same rule-only policy, read-only children may run only read-only
  commands, and project Pre/PostToolUse and SubagentStop hooks run for child tool calls.
  Children run concurrently on the current task and borrow the shared state only
  synchronously.
- Children's models come from the session's routing policy for their tier; a provider's
  connection is read from the vault once per session and cached.
- Shared helpers: `permit_in`, `repo_tool_name`, `shown_input`, `attach_hook_notes`,
  `response_summary`; `subagents::join_all` is now generic and used by the engine too.
- New `ChatUi::subagent` progress event: the terminal shows `↳ explore#1 · Read src/x.rs`;
  headless stream-json emits `{"type":"system","subtype":"subagent","agent","event"}`.
- The dev team prompt says to delegate broad searches to explore.
Tests: 5 new in `crates/harness-runtime/tests/chat.rs` (explore on the fast tier with
spend counted, parallel children read-only with both reports returned, a labelled
approval for a child write, headless child write denied, unknown type lists the
available ones).

## F-03: WebFetch brokered by Rust

- `harness_runtime::web`: http(s) only, no credentials in URLs. Every hop (first URL
  and each redirect, at most 5) asks the permission callback for its domain, then
  resolves DNS and refuses any private, loopback, link-local, CGNAT, multicast or
  documentation address (IPv4-mapped IPv6 included). The request is pinned to the
  checked addresses. 30 s timeout, 2 MB body cap, 50k characters of text. HTML becomes
  text (scripts, styles, nav, footer dropped; headings, list items, `[text](absolute
  url)` links, entities decoded); PDFs are refused until F-05.
- Chat grants `web.fetch` (model tool `WebFetch {url}`). Approval asks `Fetch <url>?`;
  "always" stores `WebFetch(domain:<host>)` for the session (before this, an "always" on
  any tool other than Bash or Browser was stored as "edits"; WebFetch now has its own
  key). Pages render as `<web-page url=… fetched_at=…>` with the untrusted-data notice,
  redacted, and are cached as JSON in `sessions/<id>/web/<sha256(url)>.json`.
- Plan mode now permits WebFetch and WebSearch (they still need a rule or approval);
  Browser stays denied in plan mode.
- New dependencies: reqwest 0.13 (rustls without a bundled provider) and rustls 0.23
  with ring (ADR-009).
Tests: `crates/harness-runtime/tests/web.rs` (9: URL policy, public-address checks,
HTML extraction, a permission asked for every redirect hop, a denied hop never
requested, private addresses refused, redirect loop, size cap, PDF refusal, untrusted
wrapping and redaction, plan-mode permission rules) and 3 chat tests (ask, wrap and
cache; headless needs a domain rule; plan mode with a rule, private address refused
without the test override).

## F-05: Reading PDF and DOCX

- `harness_runtime::documents`: PDF text per page with `--- page N ---` markers (at most
  200 pages, 20 MB files), using `pdf-extract` on its own thread so a malformed file
  becomes an error instead of a panic; encrypted and text-less (scanned) PDFs get clear
  errors. DOCX: `word/document.xml` from the zip (32 MB uncompressed cap), one line per
  paragraph, `#` for Title/HeadingN styles, `- ` for numbered or bulleted paragraphs,
  ` | ` between table cells.
- `repo.read` returns extracted text for `.pdf`/`.docx` with normal line numbers and a
  `document` field; such reads never enter the read-before-edit ledger, so they cannot
  be edited. The Read tool description and output say so.
- WebFetch now reads `application/pdf` responses through the same extractor.
- New dependencies: `pdf-extract` 0.12.1 and `zip` 9.8.2 (deflate only).
Tests: `crates/harness-runtime/tests/documents.rs` (5: page markers from a generated
2-page PDF, scanned and malformed PDFs, DOCX headings/lists/tables and entities,
extension detection, Read through the broker with the size cap).

## F-04b: WebSearch through a brokered backend (Brave)

- `harness_runtime::search`: Brave Search API client (`q`, `count` 1-20, key header,
  `<strong>` and entities stripped from titles and snippets, non-http result URLs
  dropped, 401/403/429 explained). `check_query` refuses empty, over-long or
  secret-bearing queries, and queries containing private profile terms (wired to the
  profile in F-06). Results render as a numbered `<search-results>` block marked
  untrusted, telling the model to WebFetch before relying on a page.
- Setup: `nova search set brave` (hidden prompt, key in the OS vault as `search:brave`,
  `search.json` without secrets), `nova search status`, `nova search remove`. The key
  can come from `search.json`'s `key_env`, then `NOVA_BRAVE_API_KEY`, then the vault.
  The vault is read on the first search, not at session start.
- Chat offers WebSearch only when search is set up. It asks `Search the web for "q"?`;
  "always" covers searching for the session; headless needs a `WebSearch` allow rule;
  plan mode permits it (F-03). Each search's query and results are cached in
  `sessions/<id>/web/search-<sha256(query)>.json`.
- Not done: F-04a native Anthropic search (see the handover for the privacy issue).
Tests: `crates/harness-runtime/tests/search.rs` (5) and 2 chat tests (asks once with
"always", results reach the model and the index; offered only when set up, headless
refused without a rule). No real Brave call was made.

## F-06: Local user profile

- `harness_runtime::profile`: `data_dir/profile/` with `about.md`, `learning.md` and
  `resume/` (PDF, DOCX, Markdown or text sources, plus `resume.json`). Reading a resume
  gives numbered lines per source; adding a source deletes the stale `resume.json`.
  Sections are capped at 40k characters.
- Teams declare `profile` sections (none yet; F-07). When a team has any, chat offers
  ProfileRead and ProfileUpdate for those sections only, and the profile block goes to
  the model as `chat.profile`, outside the prompt version hash. ProfileUpdate shows a
  diff and always asks, in every permission mode; headless runs cannot change it.
- WebSearch's privacy gate now uses the profile's private terms: frontmatter
  `private:` in `about.md`, plus emails and phone numbers found in the profile.
- `nova profile show [section] | add-resume FILE | forget [section] | path`.
Tests: `crates/harness-runtime/tests/profile.rs` (3), a chat test (a search containing
the profile's email is refused before asking), a Python test (the profile is shown but
not hashed).

## F-07: Team packs and the router

- `harness_runtime::teams`: folders with `team.md` (strict frontmatter: name,
  description, use_case, tools, profile, checker, tier, budget_usd, keywords; body =
  prompt overlay) and `agents/*.md` roles. Lookup: `<root>/.nova/teams`, `~/.nova/teams`,
  built-in (`crates/harness-runtime/teams/dev/team.md`). Bad teams and roles are
  warnings, not failures.
- A team's `tools` narrow chat's tools (the model loop's TodoWrite stays). Its roles
  become subagent types only inside that team, ahead of the project's custom types.
  Roles may also use WebFetch and WebSearch (`subagents::parse_role`, broker grants
  `web.fetch`/`web.search`), which the chat child broker now handles with the shared
  permission state and labelled approvals.
- `budget_usd`: Rust records the spend when each user message starts and refuses
  further model turns once the team's budget is used up.
- Router: deterministic keyword scoring (see the handover for why it is not a model
  call). Fallback: dev in a git repository, explain elsewhere when that team exists.
- CLI: global `--team`, `/team` (list) and `/team NAME` (reopen, keeping the
  conversation), the router on the first interactive message, the team in the header.
Tests: `crates/harness-runtime/tests/teams.rs` (3: built-in loads, project overrides,
strict errors as warnings, the router) and 5 chat tests (tools narrowed and profile
shown, a team role fetching with a labelled approval, roles scoped to their team, the
budget stops a message, profile updates ask even when trusted and headless cannot change
them).

## F-08: Checkers at Stop

- `harness_runtime::checks`: `Verdict`, `Activity` (edits and finished commands that
  Rust observed during the message, from the lead and its subagents) and the `tests`
  checker: if files changed, a test, build or check command must have exited 0 after the
  last change; the feedback names the edited files and the last failing check.
- Chat runs the team's checker when the lead finishes. A failure returns as a
  `<system-reminder>` and the lead continues (at most 2 rounds); after that the answer
  gets a visible `⚠ Unverified:` section in the terminal and in the returned text.
  Citations and grounding are placeholders that pass until R-02 and J-04.
- README: teams can declare `checker: tests`.
Tests: `crates/harness-runtime/tests/checks.rs` (2) and 2 chat tests (a fix round that
runs a check passes; exhausted rounds mark the answer unverified).

## R-01: Research team

- Built-in team `research` (`crates/harness-runtime/teams/research/`): tools Read,
  Glob, Grep, TodoWrite, Task, WebFetch, WebSearch; checker `citations`; $1.00 per
  message; router keywords such as research, compare, latest, sources, pros and cons.
  The lead sizes the effort (1-3 searches alone for a fact, 2-3 searchers for a
  comparison, 4-5 for a survey), briefs parallel searchers, asks a critic about
  important or contested findings, prefers primary and dated sources, and answers
  with the answer first, findings with [n] markers, disagreements, confidence, and a
  `## Sources` section of `[n] URL — "exact quote" (date)` lines.
- Roles: `searcher` (fast; WebSearch, WebFetch; notes with exact quotes and a
  "Not found" list) and `critic` (main; WebFetch; staleness, credibility, duplicates,
  contradictions, unsupported quotes, gaps).
- CLI `/export [FILE]` saves the last answer (default `<data dir>/exports/`).

## R-02: Citation checker

- `checks::citations`: parses the Sources section and the [n] markers (Markdown links
  excluded). Every marker must be listed and every source cited. Each source must be a
  page fetched in this session (`ChatSession::fetched_pages` reads the web cache, by
  requested and final URL). Its quote, at least four words, must appear in the page
  text: exactly after normalising case, punctuation and quote marks, or with 90% of
  its words inside one window of the same length. Dates must not be in the future. An
  answer that used the web (new `Activity::Web`) without a Sources section fails. Each
  failure names the source and what to do.
Tests: 3 checker tests (exact quotes pass; every problem named; web use without
sources), the built-in research team and its routing, a chat test where a wrong quote
is sent back and the corrected answer passes, and a CLI test for `/export`.

## E-01: Explain team

- Built-in team `explain` (`crates/harness-runtime/teams/explain/`): profile `about` and
  `learning`, checker `citations` (only bites when the web was used), $0.30 per message,
  router keywords such as explain, what is, how does, teach me, in simple terms. The lead
  calibrates from the learning profile (one question when the level is unknown),
  explains in layers (answer, intuition with an analogy and where it breaks, mechanism,
  formal detail only when wanted), uses ASCII diagrams, ends with check questions and
  "Go deeper" directions, grades answers, and proposes dated ProfileUpdate lines for
  the learning section. Its `searcher` role checks facts that may have changed.
Tests: the built-in team, its routing and the outside-a-repository default; a chat test
where the learning profile reaches the model and an approved update is saved.

## J-01..J-06: Career team (resume review and job matching)

- Built-in team `career`: profile `about` and `resume`, checker `grounding`, $0.50 per
  message, tools including ResumeSave, JobSave, MatchScore and AtsCheck, which only
  teams that list them get. Router keywords: resume, cv, job description, ATS, interview.
- `harness_runtime::career`:
  - `validate_resume`: schema (`schemas/resume.schema.json`), unique ids, and every bullet
    must occur in the profile's resume files or the user's messages.
  - `validate_job`: schema (`schemas/job.schema.json`), categories, and every requirement
    must occur in the posting (a page fetched this session or the user's messages).
  - `score`: evidence must cover every requirement and name existing bullets (strong or
    partial needs one). Rust computes must 70% + nice 20% + keywords 10%, hard gaps, missing
    keywords and the evidence table.
  - `grounding`: each line in `## Rewritten bullets` (`- text [from r1.b2]`) must name
    existing bullets and may not add numbers (2M, 40%, $1.2k) or names (capitalised or
    symbol-bearing words) absent from its sources and the resume.
  - `ats`: text extraction, standard headings, tables or columns, length (pages or
    words), contact details, date ranges that run backwards, job keyword coverage.
- Chat stores parsed resumes in `profile/resume/resume.json` and jobs in
  `sessions/<id>/jobs/`.
- Fix: the profile block is snapshotted when a session opens. The pinned system prompt
  made the next turn fail after ResumeSave or ProfileUpdate changed the profile.
Tests: `crates/harness-runtime/tests/career.rs` (5) and 2 chat tests (the whole flow with
a computed 75/100 and a rejected invented number; career tools stay with the career team).

## S-01: Dev team upgrades

- The dev team now has checker `tests`, and its prompt asks it to reproduce bugs with a
  failing test first, to run the tests after code changes or say plainly that the
  change is unverified, and to use reviewers for non-trivial and security-relevant
  changes.
- New dev roles: `test-writer` (writes and runs tests in the project's style, no
  non-test changes) and `security-reviewer` (strong tier, read-only, VERDICT line).
- `checks::tests` ignores prose files (md, txt, rst, adoc) and passes an answer that says
  plainly that the change was not verified.
- Cross-provider review: `reviewer` and `security-reviewer` subagents in chat run on the
  connected model from another provider whose output price is closest to the tier's
  model, when one exists; the routing reason says so.
- Not done: the plan-scope check (PresentPlan has no file list) and S-02's repo map
  (needs a live eval baseline first). See the handover.
Tests: checker prose and honesty cases, the dev team's roles and checker, a chat test
where the reviewer runs on a second provider.

## F-09: Answer evals for chat teams

- `intelligence/evals/answers.py`: 11 scripted cases (research: quote matches, wrong
  quote sent back, uncited web answer unverified; explain: plain answer, unfetched
  source rejected; career: computed 75/100 score, invented number rejected, ATS; dev:
  checked change, unchecked change unverified, honest unverified answer). Each runs
  `nova -p --team` against a loopback scripted model and page server in disposable
  directories, with a scrubbed environment and its own HOME. The report records pass,
  model requests and checker rounds; `--baseline` fails on a pass-rate drop above 5
  points. CI runs it after the agent evals.
- Live mode: opt-in, with a judge model, rubric scores and a spend limit. Written but
  never run.
- CLI: `NOVA_ALLOW_PRIVATE_NETWORK_FOR_TESTS=1` lets WebFetch reach loopback fixtures
  (test-only).
Result: scripted pass rate 1.0 (11/11). Tests: 3 Python tests of the runner.

## F-04a: Native Anthropic web search (opt-in)

- Contract: new `ContentBlock::ServerTool { block }` (assistant only; `server_tool_use`
  or `web_search_tool_result`) in Rust, Python and `schemas/agent-turn.schema.json`, and
  `TurnUsage.server_tool_requests`. Store migration 0015 allows the `server_tool` kind.
  Compaction renders these blocks.
- Python: a granted `web.search.native` adds a marked `web_search` spec, which the
  Anthropic body sends as `{"type":"web_search_20250305","name":"web_search","max_uses":5}`.
  Chat Completions and Responses drop it and any server blocks. Responses and streams
  keep server blocks whole, `server_tool_use` input is assembled from deltas, and the
  search count is read from usage. The loop resumes `pause_turn` with nothing appended
  (at most 5 times).
- Rust: a turn with nothing appended may continue a paused assistant message that holds
  a server block; the new content joins that message. Stored (daemon) transcripts
  refuse this. Turns offering native search reserve 5 × $0.01; each reported search
  costs $0.01.
- Chat offers it only when `search.json` says `native`, the model's provider is
  Anthropic, the team reads no profile, the team allows WebSearch and no deny rule
  blocks it; otherwise a warning says why. Provider searches count as web use for the
  citation checker and show as `WebSearch(<query> (provider))`.
- `nova search set native`.
Not run against the real API (the Anthropic endpoint is pinned to the official URL).
Tests: contract validation, the seeded continuation, reservation, Python body, parse,
stream and pause_turn tests, chat gating (team profile, non-Anthropic model, deny rule).

## WebSearch through Ego Lite (no API key)

The user asked for Ego Lite to back web search. `nova search set browser [--engine
duckduckgo|brave|google]` writes `search.json` with backend `browser`. WebSearch then
screens the query as before (secrets, profile terms), asks once, and opens the engine's
results page (`https://html.duckduckgo.com/html/?q=...` by default) in a dedicated Ego
Lite task space (`nova search <id8>`). The page snapshot returns as untrusted
`<search-results via="Ego Lite">`. Subagents get their own task space each. It works for
teams without the Browser tool, such as research. When Ego Lite is missing, WebSearch is
off with a warning; `nova search status` says so.
Ego Lite is not installed on this machine, so this ran only against the fake
`ego-browser` stand-in.
Tests: results URLs per engine, a chat test with the research team reading a
DuckDuckGo results page through the stand-in, and the not-installed warning.

## Ego Lite installed; browser search checked against the real app

Ego Lite 0.6.3.17 (Apple Silicon DMG, notarized Developer ID "CITRO LABS PTE.
LIMITED", accepted by Gatekeeper without removing quarantine) was installed to
`/Applications/ego lite.app` at the user's request. Its onboarding installed
`~/.local/bin/ego-browser` and an ego-browser skill under `~/.claude/skills` and
`~/.agents/skills`. The search script Nova generates ran against the real app and read
a real DuckDuckGo results page. Its snapshot is an accessibility tree (225 lines for 10
results), so `search::condense_results` now turns it into numbered title/URL/snippet
results, falling back to the raw page when nothing parses. The real snapshot is kept
as `crates/harness-runtime/tests/fixtures/ddg_snapshot.txt` for the test.
Fix found on the real app: Ego Lite 0.6.3 rejects `completeTaskSpace(name)` ("requires
{ keep: boolean }"), so the Browser tool's `close` action failed. It now sends
`completeTaskSpace(task.name, { keep: false })`, which closed a real task space. Every
other helper the Browser tool calls exists in 0.6.3.17 (checked one by one).

## Spend caps removed (2026-11-29)

The user asked for the budget concept to go: cost was meant for estimation, never for
stopping agents. Nova still prices every model call (worst case up front, settled to
the measured cost), records `usage_records`, and shows spend, but nothing denies or
stops work for cost any more.

Removed: the config `budget:` section, `nova budget set`, `nova execute --run-cap/--daily-cap`,
the execute API's `run_cap_microdollars`/`daily_cap_microdollars`, saved run/daily caps,
`LiveConfig` caps, task `cost_cap_usd` (plan schema, `TaskLimits`, `StartTask`), the
supervisor's reported-cost stop, the live broker's task spend cap and "unaffordable
escalation" stop, team `budget_usd`, subagent/reviewer dollar carving (`carve_budget`),
the pre-dispatch `budget_reservations` table (dropped by migration 0016) and its
settlement, the `budget` dispatch module and `StoreError::BudgetDenied` (now
`DispatchDenied`, kept for the run dispatch gate). The desktop app no longer shows or
edits spend caps.

Kept: output-token, tool-call, model-turn and timeout limits. They bound runaway loops,
not spend; their messages now say "limit" (`turn limit reached`, `output token limit
reached`, `SuperviseError::LimitExceeded`). Subagents still get a quarter of the parent's
remaining output tokens (`OUTPUT_FRACTION`).

Compatibility: older `budget:` config sections, saved caps in `providers.json`, stored
plans with `cost_cap_usd` and team files with `budget_usd` still load; the values are
ignored. The live eval runner lost `--task-cap/--daily-cap` since Nova no longer
enforces them; `answers.py --max-usd` still skips judging over-cost answers.

Tests: `cargo test --workspace` 518 passed; pytest 237 passed; ruff, mypy, clippy and
fmt clean; offline evals and the offline demo (5 tasks, fault, cancel) pass. New tests
cover legacy `cost_cap_usd`/`budget:`/saved caps/`budget_usd` loading, estimated spend
never stopping a coder (`live_e2e::estimated_spend_never_stops_a_coder`), the
supervisor ignoring reported cost, and the API rejecting the removed cap fields.

## Agent dashboard and 32 parallel subagents (2026-11-29)

The user wanted every agent's activity visible on the CLI and up to 32 agents in
parallel for every built-in team, with real parallel coding for the dev team.

- `observe::AgentEvent`: one typed event stream (spawned, running, turn, said, tool,
  tool_done, usage, finished, merged) for the lead and every chat subagent, through new
  `ChatUi::agent_event` and per-agent `agent_delta_sink` hooks. `--output-format
  stream-json` emits them as `{"type":"system","subtype":"agent",...}`.
- `nova chat` dashboard (`apps/cli/src/dashboard.rs`, ratatui 0.29 drawing with
  Nova's own key reader): run header and progress bar, live agent grid, selected-agent
  detail with context gauge, worktree/merge state and log, approval modal naming the
  agent. After each message the lead's calls, answer and an agents table go to
  scrollback; `/agents` repeats the table. `--plain`/`NOVA_PLAIN=1` keep the old view.
- Limits: `MAX_BATCH` and `MAX_CONCURRENT` are 32 (chat and daemon Task). Chat
  children get a fixed allowance (200 tool calls, 64k output tokens, 30 min) instead
  of a share of the lead's output tokens. Labels are unique per session (`explore#7`).
- Parallel writers (`chat_worktrees`): in a git repository top, a batch with more than
  one child gives each writer a detached worktree of a snapshot commit of the checkout
  (taken through a temporary index, so uncommitted and untracked files are included
  and the user's index is untouched). Afterwards each writer's changes are applied to
  the checkout in batch order with `git apply`; one that no longer applies is kept on
  `nova/<session>/<agent>` and the lead is told. Outside git, parallel children stay
  read-only. Ignored files (node_modules, target, .venv) are not in the worktrees, so a
  child's tests there may lack them. The daemon's Task path still runs parallel
  children read-only.
- Prompts: the Task tool description and the dev team now describe parallel writers.

Tests: dashboard rendering with 32 agents, approval modal answered by keys, streamed
text as live activity; worktree snapshot/merge/conflict/cleanup; chat batches of 32,
three parallel writers merged into the checkout with uncommitted work preserved, two
conflicting writers with one kept on a branch; headless stream-json agent events.
A pty smoke run of the real binary showed the dashboard taking over the screen, then
restoring it with the recap. `cargo test --workspace` 529 passed, pytest 237 passed.

## Interactive model picker (2026-11-29)

`/model` and `/models` with no id open a full-screen picker (`apps/cli/src/model_picker.rs`)
over every model of every connected provider: grouped by provider in connection order,
ready models first, live text filter, non-chat models (image, audio, embeddings) behind
Tab, current model marked. Enter on a ready model switches the session and asks whether
to also save it as the route for the team's use case. Enter on a model that needs
metadata opens a form (context window, max output, input/output price, tool calling,
tier); valid values are saved through the same `providers::save_model` path as
`nova models configure` and the model is selected. `nova models pick` runs the picker
outside chat and sets the default for every team or one. Previously `/model` only
printed the current id and `/models` did not exist, so models of a second provider were
invisible in chat; the user's DeepSeek models were connected but had no metadata.
Tests: grouping/order/filter, selection, the setup form saving a ready row, invalid
values explained; a pty run of the real binary picked an unconfigured DeepSeek model,
filled the form and switched the session. `cargo test --workspace` 537 passed.
