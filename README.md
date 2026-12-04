# Nova — local coding-agent harness

Rust owns task state, scheduling, permissions, verification and Git
integration. Python proposes plans and coding actions through versioned JSONL.
The CLI and native macOS dashboard talk to an authenticated loopback daemon.

The offline runtime and opt-in live coder are implemented. Local macOS tests pass;
Windows and hosted release gates require CI evidence before release. See
[PROGRESS.md](PROGRESS.md) for actual checks and limitations.

## Build and demonstrate

Requires Git, uv, Python >=3.12 and the pinned Rust toolchain. Initial dependency
installation uses package registries; tests and demos make no live provider calls.

```sh
uv sync --locked --project intelligence
cargo build --locked --workspace
uv run --locked --offline --project intelligence python scripts/offline_demo.py --tasks 3
```

The demo creates a disposable repo, starts the daemon, registers a trusted project,
submits/approves a plan, executes real workers and brokered writes, verifies exact
output, and checks task/integration SHAs. The mock coder writes synthetic fixture
files, not general code. Your original checkout stays unchanged.

```sh
uv run --locked --offline --project intelligence python scripts/offline_demo.py --tasks 100
uv run --locked --offline --project intelligence python scripts/offline_demo.py --tasks 1 --fault
uv run --locked --offline --project intelligence python scripts/offline_demo.py --tasks 1 --cancel
```

## Chat

Connect a provider once (`nova providers`), then work with the agent in any repository:

```sh
cd my-project
nova chat                      # interactive session in this repository
nova chat --continue           # resume the latest session here (or --resume <id>)
nova -p "why does test_x fail?"                  # one headless answer
nova -p "fix the lint errors" --permission-mode acceptEdits --output-format json
```

The agent reads, searches and runs read-only commands (`ls`, `git status`, `grep`, ...)
on its own. Edits and other commands are applied to your checkout after you answer
`y` (once), `a` (always this session) or `n`. `--permission-mode acceptEdits` allows
edits without asking, `plan` makes the session read-only, and the deny/allow rules in
`.nova/settings.json` always apply. Headless runs never prompt: anything that would
need approval is refused unless the mode or a rule allows it.

Replies stream in as the model writes them (Anthropic and OpenAI). While the agent
works, a status line shows what it is doing: the in-progress todo (with `2/5 tasks`)
or the running tool, plus elapsed time. Todo lists render as a ☐/◼/☒ checklist, and each
tool call is printed as it runs with its result below it.

**Teams.** Each session runs as a team. Built in: `dev` (software development: it reproduces bugs with a failing test first,
must pass a test, build or check run after changing code unless it says plainly the change
is unverified, and must have a reviewer check any change to three or more code files;
reviewers run on another connected provider's model when there is one; large work runs
as a team loop: an architect designs and splits it into task cards that own separate
files, implementers build each wave in parallel, then review, merge and commit) and
`research` (answers from several web sources; it starts parallel searcher subagents for
bigger questions and a critic for contested ones, and every citation must quote a page
it fetched: Nova checks each quote against the page and sends the answer back when one
does not match). Also built in: `explain` (teaching at your level: it checks your profile's learning
section, asks one calibration question when needed, explains in layers from intuition to
detail, ends with check questions and "go deeper" directions, and proposes updates to
what you know, which you approve; facts it looks up on the web are cited and checked
like research). Outside a repository, new sessions default to `explain`.
And `career` (resume review and job matching): add your resume with
`nova profile add-resume cv.pdf`, then paste a posting or give its URL. The agent saves a
structured resume and job analysis, and Nova rejects any bullet or requirement that is
not in the source text. Nova computes the match score itself (must-haves 70%,
nice-to-haves 20%, keywords 10%) from evidence that must point at real resume bullets,
runs deterministic ATS checks, and rejects rewritten bullets that add a number, tool,
employer or other name the resume does not contain. It can search for openings without
putting your personal details in queries, and never applies for you.
Research needs WebFetch approvals and, for searching, `nova search set
brave`. `/export` saves the last answer as Markdown. The first message of a new interactive session picks
the team by keyword and says which it chose; `--team NAME` or `/team NAME` choose
directly, and `/team` lists them. Headless runs use `--team` or `dev`. A team is a
folder, `.nova/teams/<name>/` in a project or `~/.nova/teams/<name>/`, with a `team.md`
(frontmatter `name`, `description`, `use_case`, `tools`, `profile`, `checker`, `tier`,
`keywords`, then the team's instructions) and optional `agents/*.md`
roles that only that team can start, which may also use WebFetch and WebSearch. Every
team can also start the shared built-in roles: `architect`, `implementer`,
`test-writer`, `security-reviewer`, `searcher`, `critic` and `experimenter` (a team role
of the same name replaces one), and the lead's instructions list every agent it can
start. When a message asks for several agents or parallel work, the session switches to
coordinator mode: the lead loses Edit and Write, may read only five files itself before it
starts a subagent, and is reminded during its turn after five tool calls without one, so
the work goes to parallel subagents. When the session folder is not a repository and the
message names a repository folder inside it, Nova tells the lead to work there. Project
teams override personal ones, which override built-ins. `checker: tests` makes Nova check, when the agent
finishes, that a test, build or check command passed after its last edit; if not, the
agent is sent back (twice at most) and an answer that still fails is marked
`⚠ Unverified`.

**Subagents.** The agent can hand self-contained work to subagents with the Task tool:
`explore` (fast, read-only search), `reviewer`, `debugger`, `general`, or a type from
`.nova/agents` / `.claude/agents`. Each starts with a fresh context, runs at its type's
model tier, and has its own allowance (200 tool calls, 64k output tokens, 30 minutes);
only its final report returns. Up to 32 run in parallel, for every team. In a git
repository, parallel subagents that edit each get their own worktree of your checkout
(uncommitted and untracked files included; your index and branch are untouched). When
the batch ends Nova applies each one's changes to your checkout in turn; a change that
conflicts with an earlier one is not applied and is kept on a branch
`nova/<session>/<agent>` for you to merge, and the lead is told. A Task can name a
`directory` inside the session folder, such as a repository the agent just created there,
so parallel editors get worktrees of that repository. Otherwise, outside a git repository
parallel subagents are read-only, and the lead is told why. `general` and `debugger` can
also search and read the web. Lower `max_parallel_agents` (1-32, in `/settings` →
Parallel agents) if your provider rate-limits parallel requests. A subagent's approvals are asked in your terminal,
prefixed with its name (`[general#1] Run ...?`), and "always" answers apply to the whole
session. Subagents in chat cannot start their own subagents.

**Agent dashboard.** While agents work, `nova chat` switches to a full-screen dashboard:
a header with running/done/failed counts, a progress bar (agents finished, or the lead's
todo list), output tokens and estimated spend; a live grid of the lead and every
subagent with its tier, what it is doing now (the tool it runs, or the text it is
writing as it streams), turns, tools, output tokens and time; and the selected agent's
detail: its brief, context-window gauge, worktree and merge result, and a log of what it
said and every tool call with its result. Keys: ↑/↓ or j/k select, Enter zooms the
detail, `t` hides what agents said, `f` shows failures only, Esc returns to the lead,
Ctrl-C interrupts. Approvals open as a modal naming the agent that asks. When the
message is done the dashboard closes and the lead's tool calls, its answer and a table
of the subagents stay in your scrollback; `/agents` shows that table again. `--plain`
(or `NOVA_PLAIN=1`) keeps the line-by-line view.

**Documents.** Read also opens PDF and DOCX files (up to 20 MB, 200 PDF pages) as
extracted text, so the agent can work with resumes, papers and specifications. PDF
pages are marked `--- page N ---`; DOCX headings, list items and table rows are kept.
Extraction is local; scanned PDFs without a text layer are reported, not OCRed. These
files cannot be edited. WebFetch reads PDF links the same way.

**Web pages.** The agent can read a page with WebFetch when it knows the URL. Nova
fetches it (http/https only, no private or local addresses, at most 5 redirects, 2 MB),
turns HTML into text, and marks it as untrusted web content. Each new site asks first:
`y` allows that URL, `a` allows the domain for the session. No mode auto-allows it;
headless runs need a rule such as `{"permissions":{"allow":["WebFetch(domain:docs.rs)"]}}`.
Plan mode can read the web with a rule or approval. Fetched pages are kept with the
session under `sessions/<id>/web/`.

**Web search.** Run `nova search set brave` once to save a
[Brave Search API](https://brave.com/search/api/) key in your OS vault (or set
`NOVA_BRAVE_API_KEY`). Chat then offers a WebSearch tool. Nova sends the query itself,
refuses queries that contain a secret, and asks before the first search (`a` allows
searching for the session). Headless runs need `{"permissions":{"allow":["WebSearch"]}}`.
`nova search status` and `nova search remove` show or forget the setup.
Without any search key, `nova search set browser [--engine duckduckgo|brave|google]`
makes WebSearch open the engine's results page in Ego Lite and read it as text
(DuckDuckGo's plain HTML page by default). It needs Ego Lite installed; Nova still sees
and screens every query, and approving the search covers opening that results page.
Each searcher subagent uses its own Ego Lite task space, so parallel searches don't
collide.
Alternatively `nova search set native` uses Anthropic's own web search (no extra key,
about $0.01 per search, counted in the session's estimated spend). The provider writes and runs
those queries, so Nova cannot screen them. It is offered only with Anthropic models and
only to teams that never read your profile (dev, research). Explain and career keep
using the Brave backend when that is set up.

**Your profile.** Teams that need to know you (career, explain) read a local profile
in Nova's data directory: `about.md` (who you are; frontmatter `private:` lists names
or employers that must never appear in a web search), `learning.md` (what you already
know) and your resume (`nova profile add-resume cv.pdf`). `nova profile show`,
`nova profile forget [section]` and `nova profile path` manage it. Agents can propose
changes to about and learning, and every change asks first. Web searches that contain
your profile's private terms, email addresses or phone numbers are refused.

**Browser.** If [Ego Lite](https://github.com/citrolabs/ego-lite) is installed (its
`ego-browser` command on `PATH`, or `NOVA_EGO_BROWSER=/path/to/ego-browser`), chat
gets a Browser tool. The agent can open pages, read them as text snapshots, click,
type, scroll and take screenshots, in an isolated Ego Lite task space per session.
Nova sends Ego Lite only fixed, escaped actions, never model-written JavaScript.
Opening a new site always asks first: `y` allows that site for the current page,
and `a` allows the domain for the session. No permission mode auto-allows the
browser, because it can carry your logins. Headless runs need a rule such as
`{"permissions":{"allow":["Browser(domain:docs.rs)"]}}`. Plan mode disables it.

In a session: `/help`, `/clear`, `/compact`, `/cost`, `/model [ID]`, `/mode [MODE]`,
`/resume`, `/init`, `/permissions`, `/todos`, `/exit`. `!cmd` runs a shell command,
`# note` saves a note to project memory, and Shift+Tab cycles permission modes.
Ctrl-C interrupts the running turn, and Ctrl-D exits.

**Claude Code configuration.** Chat also reads `.claude/settings.json`,
`.claude/settings.local.json`, `~/.claude/settings.json`, `CLAUDE.md` (with `@imports`
inside the project), `CLAUDE.local.md`, `.claude/agents`, `.claude/commands` and
`.claude/skills`. `.nova` files win when both exist, and what Nova cannot use is shown
as a warning. A project's hooks, allow rules and permission mode apply only after you
trust that folder, and any change to them asks again; its deny and ask rules always
apply. Set `NOVA_IGNORE_CLAUDE_CONFIG=1` to skip all of this. Background task runs
read only `.nova` settings.
`--model <registry id>` picks a model; the default is the main tier. In chat, `/model`
(or `/models`) opens a picker listing every model of every connected provider, grouped
by provider with ready models first; type to filter, Tab shows image/audio models too.
Enter switches to a ready model and asks whether to keep it for this session only or
also make it the team's default. Enter on a model marked "needs setup" (one Nova has no
catalog entry for, such as many DeepSeek or local models) opens a form for its context
window, output limit, prices and tool-calling support, saves it, and selects it.
`nova models pick` does the same outside chat and sets the default for every team or
one of them.
`--output-format stream-json` prints one JSON event per line. Agent events (`"subtype":"agent"`: spawned,
running, turn, said, tool, tool_done, usage, finished, merged) report the lead and each
subagent.

## Operate

Install the single Nova executable, then start it:

```sh
cargo install --path apps/cli --bin nova --locked
nova
```

`nova` starts the service in the background or connects if it is already running.
`nova start` does the same thing. `nova settings` (or `/settings` in chat) opens an
interactive menu for the permission mode, allow/ask/deny rules, code review, default
model, web search, worker Python and folder trust. `nova stop` safely stops an idle service; active
runs must finish or be paused/cancelled first. `nova --help` lists the commands.
Use `nova ui` to open the small floating island panel after installing the desktop
bundle; see [desktop setup](docs/DESKTOP.md). It opens as a compact Nova logo/status
pill near the top-center island, with expandable controls and guided project/task-plan
forms, provider setup, model routes, progress, approvals, costs and evidence.
No agents or paid provider calls start automatically. No separate daemon binary
is needed to use the installed Nova command.

Default state on macOS is `~/Library/Application Support/Nova`; elsewhere it is
`Nova` beneath LOCALAPPDATA or HOME. Use `nova --daemon-dir PATH` for another
directory, including an existing legacy AIHarness directory. Nothing is migrated
or deleted automatically. The `harness` binary remains a compatibility alias.

Register with `nova init /absolute/repo --name Demo --trust-local` only when you
authorize unsandboxed execution of that repository's code. Omitting the flag creates
an untrusted project that cannot execute. Projects can be added with uncommitted
changes; desktop execution uses a committed snapshot in separate worktrees and
leaves your unfinished files untouched. CLI users can select `--committed-snapshot`;
normal execution still requires a clean checkout. Worktrees are not OS sandboxes.

See [operator workflows](docs/OPERATIONS.md), [configuration](docs/CONFIGURATION.md),
[trust boundary](docs/TRUST_BOUNDARY.md), and [control API](docs/CONTROL_API.md).
Connect providers once, then choose models for each use case:

```sh
nova providers add openai
nova providers add anthropic
nova models list
nova routes set coding openai/gpt-6.1-sol
nova routes set review anthropic/claude-sonnet-5-5
nova routes list
```

Setup prompts for each API key privately, stores it in your OS credential vault,
and discovers models available to your account. Use IDs printed by `models list`.
OpenAI-compatible services (including OpenRouter and local servers) use
`nova providers add NAME --kind compatible --base-url URL`; `openrouter` is also a
preset. See [provider setup](docs/PROVIDERS.md) for metadata and routing details.
Live coding requires `--live`; the daemon uses saved provider settings. Spend is
estimated from model prices and reported per call and per run, but never stops an agent:
there are no task, run, daily or per-message spend caps.
Never put credentials in plans or config files.
Paid-provider smoke testing has not been performed as part of this build.

## Develop

```sh
cargo test --locked --offline --workspace
cargo fmt --all --check
cargo clippy --locked --offline --workspace --all-targets -- -D warnings
uv run --locked --offline --project intelligence pytest -q
```

`scripts/check.sh` and `scripts/check.ps1` run lint, formatting and strict typing.
CI also runs full tests and load/crash/cancel demos on Windows/macOS/Linux.
`apps/{cli,daemon}` are control surfaces; `crates/harness-core` holds contracts,
`harness-store` owns SQLite, and `harness-runtime` owns execution/brokers/Git.
`intelligence` contains the Python planner, coder and provider adapters. Shared
schemas and cross-language fixtures live in `schemas` and `tests/fixtures`.

No push, deployment, release publication or tag is automatic.
For native candidate packaging and installation smoke tests, see
[release checklist](docs/RELEASE_CHECKLIST.md).
