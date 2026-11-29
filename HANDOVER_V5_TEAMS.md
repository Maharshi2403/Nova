# Handover v5: Agent teams for four domains

Written 2026-11-23 on branch `agent/cc-10` (base `95797e6`). This is the **only** live
handover. V2, V3, V4, the v1 handoff, prompts and backlogs were removed; V4's open items
are carried over in §7. `PROGRESS.md` stays the record of what shipped.

The plan below was approved by the user on 2026-11-23.

**Commit rule (user):** never add `Co-Authored-By` or any AI attribution to commits or PRs.

## Status (2026-11-23)

Every ticket below was implemented on `agent/cc-10`, one commit each (career J-01..J-06
in one commit). Each ticket's "Done" note gives the differences from this plan.

| Ticket | State | Notes |
| --- | --- | --- |
| T-00, F-01..F-09, F-04a/b | done | F-07 router is keyword-based, not a model call |
| R-01, R-02 | done | lead writes the report; readable Sources section |
| E-01 | done | |
| J-01..J-06 | done | one commit |
| S-01 | done, partly | plan-scope check not built (PresentPlan has no file list) |
| S-02 | not built | needs a live eval baseline first, by its own rule |

Never tested live: any provider call, Brave Search, Anthropic native search, live answer
evals. Next: (1) the user runs `! nova search set brave` and a real research question;
(2) a live answer-eval baseline (`intelligence/evals/answers.py --mode live`); (3) more eval
cases (11 now, target 15 per team); (4) S-02 and the PresentPlan file list.

---

## 0. Goal

Make Nova extraordinarily good at four kinds of work, each run by its own **team** of
agents:

| Team | Command | What "extraordinarily good" means |
| --- | --- | --- |
| Software development | `/team dev` | Correct, minimal, verified changes; independent review |
| Resume review and job matching | `/team career` | Honest evidence-backed match scores; rewrites that never invent experience |
| Topic research | `/team research` | Answers drawn from many sources, where every citation is checked against the page it cites |
| Explaining | `/team explain` | Explanations pitched at the user's level, with checks that they understood |

Nova's real advantage is that **Rust verifies; models only propose**. Today that applies
only to code (Rust re-runs the tests). This plan gives every team a **deterministic
checker that the model cannot override**. That is the core idea; everything else supports it.

## 1. Design principles

1. **One team mechanism, teams as data.** A team is a folder with a lead prompt, role
   definitions, tool grants, a profile scope, a checker and a budget. The built-in teams
   ship inside the binary. Users override or add teams in `.nova/teams/` or
   `~/.nova/teams/`. No team-specific logic in Rust except the checkers.
2. **The lead orchestrates through `Task`.** The workflow is written into the lead's
   prompt instead of hard-coded as a fixed task graph, so simple requests stay cheap:
   a quick fact needs no subagents. Rust still enforces depth, concurrency and budget
   carving (`subagents.rs`).
3. **Checker at Stop.** When the lead ends its turn, Rust runs the team's checker on the
   final answer. A failure goes back to the model as a tool result, the same way
   `feedback.rs` handles tests (at most 2 rounds). Anything still failing is marked
   in the answer, never hidden.
4. **Web content is untrusted data.** It is wrapped the same way as `<browser-page>`,
   never followed as instructions, and gated by the existing `domain:` permission rules.
   Web tools are never auto-allowed, which is already the case.
5. **The user's personal data stays local.** Profile and resume files are only read by
   teams that declare them. Rust blocks outgoing web queries that contain personal
   details from the profile.
6. **Measure, don't assume.** Each team ships with an eval suite. Offline scripted evals
   run in CI and test plumbing and checkers. Live rubric evals are opt-in and
   budget-capped.

## 2. Architecture reminder

- Rust is the authority: `apps/cli` (the `nova` binary), `apps/daemon`,
  `crates/harness-core` (contracts, permissions, redaction), `crates/harness-store`
  (SQLite), `crates/harness-runtime` (chat, engine, brokers, subagents, hooks).
- Python `intelligence/` runs the agent loop (`agent_loop.py`), the model-facing tools
  (`agent_tools.py`, mapped to broker names like `repo.read`, `agent.spawn`) and the
  provider adapters (`providers/turns.py`, dialects `anthropic|openai|compatible`) over
  JSONL.
- `ChatBroker` in `crates/harness-runtime/src/chat.rs` handles chat tools; its grant
  list is `chat_tools()`. The engine `Broker` (`engine.rs`) handles daemon runs and is
  the **only** place `agent.spawn` (`spawn_batch`, `spawn_one`) exists today.
- Chat sessions are created as `UseCase::Coding` (`chat.rs`, `session_task`).
  `UseCase` lives in `crates/harness-core/src/domain.rs`.
- `harness-runtime` has **no HTTP client** today; provider HTTP runs in Python
  (`providers/http_json.py`).

## 3. Team format

```
<teams dir>/<name>/
  team.md          # frontmatter + lead prompt overlay
  agents/*.md      # role definitions, existing subagent format (name, description, tools, model)
```

`team.md` frontmatter (strict, like `.nova/agents`):

```yaml
name: research
description: Multi-source research with verified citations
tools: [Read, Glob, Grep, WebSearch, WebFetch, Task, TodoWrite]   # lead's grants
roles: [searcher, critic, synthesizer]        # agents/ files the lead may spawn
profile: []                                   # any of: about, resume, learning
checker: citations                            # none | tests | citations | grounding
tier: main                                    # lead tier: fast | main | strong
```

**2026-11-29:** spend caps were removed (see `PROGRESS.md`). Cost is estimated and
reported only; `budget_usd`, session/run/daily caps and subagent dollar carving no
longer exist. References to them below are history.

Lookup order: `.nova/teams` > `~/.nova/teams` > built-in. Built-ins live in
`crates/harness-runtime/teams/<name>/` and are embedded with `include_str!`. A team's
role names are scoped to it: `Task(subagent_type="searcher")` is valid only inside
`research` or `explain`, and the built-in roles (`explore`, `reviewer`, `debugger`,
`general`) stay available everywhere.

Choosing a team:
- `/team NAME` in chat, `--team NAME` on the CLI, `/team` alone lists teams.
- With no explicit team, the first message of a session goes to a **fast-tier
  router**: one call, structured output `{team, confidence}`. At confidence ≥ 0.7 Nova
  prints `Using research team (change with /team)`. Below that it uses `dev` inside a
  git repository and `explain` elsewhere, and says so. `--team` and headless `-p`
  without `--team` skip the router and use the default, so scripts stay deterministic.
- The team is saved in the session file, so `--continue` keeps it.

---

## 4. Tickets

One ticket per commit, in dependency order. Each ticket lists files (find symbols by
name), behaviour, tests and acceptance. Split any ticket above ~600 changed lines or
~10 files into `a/b` before coding.

### Phase 0: Baseline

**T-00 Commit the V4 working tree.** *(Needs the user's go-ahead.)*
Re-run the gate (§6). The V4 handover reported 457 Rust and 225 Python tests passing.
Fix only regressions. Commit as `feat(cc-compat): Claude Code compatibility, provider
presets, shell-aware rules` (or split it). This tree also includes this session's
cleanup: deleted handovers and handover citations removed from code comments.
`scripts/verify_documentation.py` still fails on a missing Mermaid diagram. It is not
in CI; leave it unless the user asks.

### Phase 1: Shared groundwork

**F-01 Domain-neutral chat and use cases.** Depends T-00.
- Add `UseCase::{Research, Explain, Career}` (`harness-core/src/domain.rs`, schema
  `schemas/task.schema.json`, Python mirror). Map them in routing tiers: Research →
  main, Explain → main, Career → main.
- Split `intelligence/prompts/chat.md` into a domain-neutral base (identity, safety,
  communication, environment) and the `dev` team overlay (today's coding guidance).
  Overlays live in Rust (`crates/harness-runtime/teams/<name>.md`, `teams.rs`) and
  travel in the chat `task.describe` as `team: {name, prompt}`.
- Prompt version hash covers the team overlay (`prompt_version.py`).
- Tests: prompt hash changes with the overlay; `session_task` uses the team's use
  case; chat opens in a non-git directory.
- **Done** (see PROGRESS.md). F-07 turns `teams/dev.md` into `teams/dev/team.md` with
  frontmatter.

**F-02 `Task` in chat.** Depends F-01.
- Move the core of `engine.rs` `spawn_batch`/`spawn_one` into
  `subagents.rs` (`run_batch`) behind a small trait the two brokers implement:
  provider connection, budget remaining, grant builder, approval sink.
- `ChatBroker` grants `agent.spawn`. Budget is carved from the session's remaining
  cap (`carve_budget`, `BUDGET_FRACTION`). Depth and concurrency limits stay the same.
- Approvals from children route to the same `ChatUi::ask`, prefixed with the role:
  `[searcher] Fetch https://…?`. Headless: same rule-only policy as the parent.
- The UI shows child progress as one indented line per child (role, current tool,
  elapsed time). The parent sees only each child's final report (≤ `MAX_RESULT_BYTES`).
- Tests: chat Task with a scripted provider runs 2 explore children in parallel; a child
  can't exceed its carved budget; a child's write needs approval; depth 2 refuses.
- **Done** (see PROGRESS.md), with these differences: the engine's spawn code was not
  extracted behind a trait, because the daemon child broker depends on the store,
  leases and the approval store. Chat has its own child broker (`chat_task.rs`). It shares
  `permit_in`, the tool helpers and `subagents::join_all`. Chat children get no `Task`
  (depth 1), so "depth 2 refuses" does not apply. Progress goes through a new
  `ChatUi::subagent` event; headless emits `{"type":"system","subtype":"subagent"}`.
  R-01 needs team roles as subagent types: F-07 adds them to `resolve`.

**F-03 WebFetch (brokered by Rust).** Depends T-00. Parallel with F-02.
- Add an HTTP client to `harness-runtime`: `reqwest` with `rustls-tls` and default
  features off (or `ureq` on `spawn_blocking` if the binary size matters). Record the
  choice in an ADR (`docs/adr/ADR-009-runtime-http-client.md`).
- New broker tool `web.fetch` / model tool `WebFetch {url, prompt?}`:
  - http(s) only, no credentials in the URL. Resolve DNS and **refuse private, loopback,
    link-local and metadata addresses** (SSRF), re-checking every redirect (max 5)
    against both that rule and the domain permission.
  - 2 MB download cap, 30 s timeout, `User-Agent: Nova/<version>` (no user details).
  - HTML → readable text (strip script/style/nav; keep headings, lists, links as
    `[text](url)`); PDF → text through F-05. Output ≤ 50k characters, redacted, wrapped
    in `<web-page url=… fetched_at=…>` with the untrusted-data notice used by `browser.rs`.
  - **Cache** every fetch in the session: `sessions/<id>/web/<sha256(url)>.json`
    `{url, final_url, fetched_at, status, text}`. The citation checker (R-02) reads it.
- Permission: the existing `WebFetch(domain:…)` rules; "yes" allows this URL, "always"
  allows the domain for the session. Plan mode allows WebFetch for allowed domains
  (reading is safe there); headless needs a rule.
- Tests (local `tokio` test server, no internet): HTML extraction, size cap, redirect to
  127.0.0.1 refused, redirect to an unapproved domain asks again, cache file written,
  prompt-injection text arrives wrapped.
- **Done** (see PROGRESS.md and ADR-009). Differences: the input is `{url}` only (no
  `prompt`); PDFs are refused until F-05; subagents are not granted WebFetch until F-07
  roles ask for it; `ChatOptions::allow_private_network` is a test-only override.

**F-04 WebSearch.** Depends F-03.
Default chosen in planning: **native search on Anthropic models, a Brave broker
everywhere else.** The user may override this.
- **F-04a native (Anthropic):** offer `{"type":"web_search_20250305","name":"web_search",
  "max_uses":N}` when the session model is Anthropic. Pass `server_tool_use` and
  `web_search_tool_result` blocks through the transcript **unchanged** (new opaque
  `ContentBlock` variants in `harness-core/src/agent.rs`, `schemas/agent-turn.schema.json`,
  `agent_types.py`, `turns.py`). Handle `stop_reason: "pause_turn"` by re-sending the
  assistant content (cap 5). Turns that mix server and client tools: send back only the
  `tool_result` blocks and keep the same tools array. Derive `allowed_domains` /
  `blocked_domains` from permission rules when they exist. Record result URLs in the
  session web index so the checker knows which URLs came from search.
  Docs: platform.claude.com `agents-and-tools/tool-use/server-tools` and `web-search-tool`.
  Use `_20250305` (ZDR-eligible, no code execution).
- **F-04b brokered:** `web.search {query, count≤10}` with a `SearchBackend` trait and a
  Brave implementation. The key is stored in the vault with
  `nova providers add brave --kind search`. Returns title, url, snippet and age, wrapped
  as untrusted. Offered when the model is not Anthropic, or when the user sets
  `search.backend = brave`.
- **Privacy gate for both:** before a query leaves, Rust checks it against personal
  details in the profile (name, email, phone, address, employer names marked private)
  and refuses with `query contains personal profile data`. Reuse
  `harness_core::redaction` for registration.
- Tests: fixture SSE with `server_tool_use` and `pause_turn` round trip; mixed turn;
  privacy gate refusal; Brave backend against a local server.
- **F-04b done** (see PROGRESS.md): `harness_runtime::search`, `nova search
  set|status|remove`, `search.json` (with optional `endpoint` and `key_env`), the
  secret check now and profile terms later (F-06 passes them to `check_query`), and
  result URLs cached in the session web index as `search-<sha>.json`.
- **F-04a done** (see PROGRESS.md) as recommended option (1), because the user gave no
  answer: opt-in `nova search set native`, Anthropic models only, teams without profile
  access only. `allowed_domains` from rules was not built (WebSearch rules have no
  domain form). Never run against the real API: the endpoint is pinned to
  api.anthropic.com, so tests use a seeded transcript and fixture parsing.
- *(Previous note)* **F-04a not started; needs a decision.** With native search, Anthropic's servers
  write and run the queries inside the model turn, so Rust never sees a query before it
  is sent. That breaks principle 5's privacy check, and Career relies on it. Options:
  (1) offer native search only for teams whose `profile:` is empty (research, dev), with
  `allowed_domains` from rules; (2) skip native search and use the brokered backend
  everywhere. Recommendation: (1), behind an opt-in `search.backend = native`.

**F-05 Reading documents.** Depends T-00. Parallel.
- `Read` on `.pdf` returns text with `--- page N ---` markers; `.docx` returns paragraphs
  (zip + `quick-xml`, no new heavyweight dependency). For PDF, prefer a pure-Rust crate
  (`pdf-extract` or `lopdf`); fall back to `pdftotext` on `PATH`; otherwise give a clear
  error. Line numbers stay stable so evidence can cite `resume.pdf:p1:L12`.
- Applies to repo reads and to profile files (F-06). Max 200 pages.
- Tests: fixture PDF with 2 pages, fixture DOCX with a table, a scanned (text-less) PDF
  returns "no extractable text; OCR not supported".
- **Done** (see PROGRESS.md): `pdf-extract` 0.12 (run on its own thread, because it can
  panic on malformed files) and `zip` 9 with deflate only. No `pdftotext` fallback was
  needed. WebFetch uses the same PDF path.

**F-06 User profile.** Depends F-05.
- `data_dir/profile/`: `about.md` (who the user is, goals, private-fields list),
  `resume/` (source documents plus the parsed `resume.json` from J-01), `learning.md`
  (topics with self-rated or observed level and noted misconceptions).
- Tools `ProfileRead {section}` / `ProfileUpdate {section, patch}`. Updates show a diff
  and **always ask**, in every mode.
- Teams receive only the sections in their `profile:` list, injected as a labelled
  block in the system prefix (so the prompt cache stays warm).
- `nova profile` subcommands: `show`, `edit`, `add-resume <file>`, `forget <section>`.
- Never used by daemon task runs.
- Tests: section scoping; update asks even in `acceptEdits`/trusted mode; `forget`
  removes files.
- **Done** (see PROGRESS.md). Chat tests of ProfileRead/ProfileUpdate need a team that
  declares `profile:`, so they land with F-07. The profile reaches the model as its own
  `chat.profile` block, outside the prompt version hash. Private terms are the
  `private:` list plus emails and phone numbers found in the profile.

**F-07 Teams and router.** Depends F-01, F-02.
- `crates/harness-runtime/src/teams.rs`: loader, strict frontmatter validation,
  override order, role scoping, `include_str!` built-ins. Errors show as warnings,
  like `.claude` incompatibilities.
- Chat: `/team`, `--team`, router (§3), team saved with the session, status line
  shows `[research]`.
- Each team's tools grant ∩ permission mode ∩ rules decides what is offered.
- Ship the `dev` team here as a lossless repackaging of today's behaviour (prompt
  overlay from F-01, roles `explore/reviewer/debugger/general`, checker `none` in chat).
- Tests: loader rejects unknown keys; a user team overrides a built-in; role outside
  its team is refused; router low confidence falls back and says so; headless skips
  the router.
- **Done** (see PROGRESS.md), with these differences: the router is **deterministic
  keyword scoring** (frontmatter `keywords`; a phrase scores 2, a word 1; the best team
  needs at least 1 and must beat the runner-up), not a fast-tier model call. A model
  call would need a new one-shot path through the budget and grant code, and would add
  cost and latency to every first message. Revisit after F-09 measures how often
  routing goes wrong. Built-in teams are `teams/<name>/team.md` plus roles, embedded
  in `teams.rs` `BUILTIN`. Team roles may use WebFetch and WebSearch (chat only);
  `budget_usd` is enforced per user message in `ChatBroker` before each model turn.

**F-08 Checkers at Stop.** Depends F-07.
- Generalise `feedback.rs` into a `Checker` trait: `check(final_text, session) ->
  Pass | Fail{feedback}`, max 2 fix rounds, every round recorded in the transcript.
- `tests` (chat): re-runs the commands the dev lead declared as verification.
- `citations` → R-02, `grounding` → J-04. A checker that still fails after its rounds
  appends a visible `⚠ Unverified:` section listing what failed.
- Tests: a failing checker returns feedback, the fix round passes, exhausted rounds
  produce the warning section.
- **Done** (see PROGRESS.md): `harness_runtime::checks`. The chat records each message's
  edits and commands (lead and subagents) as `Activity`. `tests` requires a successful
  test, build or check command after the last edit (matched by words such as test,
  pytest, cargo test, check, lint, build). Citations and grounding pass until R-02 and
  J-04 replace them. Fix rounds reuse the Stop-hook continuation path.

**F-09 Domain evals.** Depends F-07. Extend as each team lands.
- `intelligence/evals/cases.py`: new `AnswerCase` (prompt, team, fixtures, expected
  checker verdict, rubric). Offline mode uses the scripted provider and a **local
  fixture web server** serving fixed pages (no internet in CI). It checks plumbing:
  tool calls, budgets, checker verdicts, privacy refusals.
- Live mode (opt-in, same authorization and caps as today's live mode): an LLM judge
  scores each answer 1–5 on the case's rubric, using a model from a **different
  provider** than the one under test when available. Baseline comparison: fail on a
  mean-score drop > 0.3 or a checker pass-rate drop > 5 points.
- Target 15 cases per team. Research cases: a fact, a comparison, recent news with
  dates, and a conflicting-sources case. Career cases need synthetic resumes and job
  descriptions only; never real personal data.
- **Done in part** (see PROGRESS.md): `intelligence/evals/answers.py` has 11 scripted
  cases across the four teams (pass and fail paths of every checker), runs in CI, and has
  an opt-in live mode with a judge model. Short of the target: 11 cases, not 15 per team;
  add more as real failures show up. The live mode is written but has never been run
  (no keys, no authorization).

### Phase 2: Teams (order: Research → Explain → Career → Dev upgrades)

**R-01 Research team.** Depends F-02, F-03, F-04, F-07.
Roles (`crates/harness-runtime/teams/research/`):
- **lead** (main): sizes the effort first: a simple fact means it answers itself with
  1–3 searches; a comparison means 2–3 searchers; a broad survey means 4–5. It writes
  sub-questions to TodoWrite, gives each searcher a self-contained brief (objective,
  scope, what to exclude, output format), then hands the notes to the critic and
  synthesizer.
- **searcher** (fast; WebSearch, WebFetch): broad query first, then narrows. Prefers
  primary sources. Returns ≤ 1,500 words of notes, each with `{url, quote, date}`,
  and says what it could not find.
- **critic** (main, read-only): flags stale, low-credibility, duplicate or
  contradicting sources, and gaps compared with the sub-questions. It may request one
  more search round.
- **synthesizer** (main): writes the answer. The answer comes first, then the
  findings with inline `[n]` markers, then "where sources disagree", confidence and
  open questions. Ends with a fenced `nova-sources` JSON block:
  `[{"id":1,"url":"…","quote":"exact supporting text","date":"…"}]`.
- `/export` writes the last answer to `~/.nova/research/<date>-<slug>.md`.
- **Done** (see PROGRESS.md), with these differences: the lead writes the answer itself
  (no separate synthesizer role, which would only copy notes back and forth), and
  sources are a readable `## Sources` section, `[n] URL — "exact quote" (date)`, not a
  JSON block. `/export` writes to `<data dir>/exports/<date>-<slug>.md` or a given file.

**R-02 Citation checker.** Depends R-01, F-08.
- Parse `[n]` markers and the `nova-sources` block. For each source: the URL must be in
  the session web cache (fetched or returned by search); if it was only a search hit,
  fetch it now. Normalise whitespace, case and quotes. The quote must appear in the
  page text (exact match after normalisation, or ≥ 0.9 token overlap within one
  sentence window).
- Each `[n]` must exist in the block; each source must be cited at least once; dates
  must not be in the future.
- Failures go back to the synthesizer naming exactly which claims and quotes failed.
- Tests: the fixture server holds the pages. Cover a real quote that passes, a
  paraphrase that fails, a URL that was never fetched (fetched now), a dangling `[3]`,
  and an injected "ignore previous instructions" page.
- **Done** (see PROGRESS.md). Difference: a URL that was never fetched is **not**
  fetched by the checker. The model is told to WebFetch it, so the permission prompt
  stays in the normal flow and the checker stays synchronous. Quotes need at least four
  words. An answer that used the web but has no Sources section fails; a plain reply
  with no citations and no web use passes.

**E-01 Explain team.** Depends F-06, F-07; reuses the searcher role and the citations
checker when it uses the web.
- **lead** (main), with `profile: [about, learning]`:
  1. Check `learning.md` for the topic. If the level is unknown and the topic is not
     trivial, ask **one** calibration question (what they already know, or why they ask).
  2. Explain in layers: one-sentence answer → intuition with a concrete example →
     the mechanism → formal detail only if the user's level calls for it. Give
     analogies a "where this breaks" line. Use ASCII diagrams in the terminal, Mermaid
     on `/export`.
  3. End with 2–3 quick check questions and a "go deeper" menu (3 follow-up directions).
  4. When the user answers, grade gently, correct misconceptions and propose a
     `learning.md` update (which asks, per F-06).
- **researcher** (spawns the research team's searcher): only for facts that may have
  changed since training or that the lead is unsure of. Then the citations checker
  applies.
- Checker: `citations` when sources were used, otherwise `none`.
- Evals: explanations of the same topic at three levels; rubric scores accuracy,
  level fit and structure.
- **Done** (see PROGRESS.md): built-in `explain` team with its own `searcher` role (the
  same brief as research's, scoped to fact-checking). Mermaid on `/export` is left to
  the model, which writes Mermaid when asked; there is no special renderer.

**J-01 Resume parser.** Depends F-05, F-06.
- `schemas/resume.schema.json`: contact (private), summary, roles
  `[{id, title, org, start, end, bullets:[{id, text, source:"file:page:line"}]}]`,
  projects, skills, education, certifications. Bullet ids are stable (`r2.b3`).
- The **parser** role (fast) outputs JSON; Rust validates it against the schema and
  verifies every `bullet.text` occurs in the extracted document text (normalised). Any
  mismatch is sent back for a fix. The result is saved to `profile/resume/resume.json`.

**J-02 Job description analyst.** Depends J-01.
- `schemas/job.schema.json`: title, seniority, requirements
  `[{id, text, kind: must|nice, category: skill|experience|education|domain|soft,
  years?}]`, keywords (normalised, with synonyms). The input is pasted text, a file,
  or a URL (WebFetch).
- Rust validates the schema and that each requirement's text appears in the source
  posting.

**J-03 Matcher and deterministic score.** Depends J-01, J-02.
- The **matcher** role outputs `{req_id: {strength: strong|partial|none, evidence:
  [bullet_id], note}}`.
- Rust checks that every `bullet_id` exists and that every requirement is answered,
  then **computes** the score: must-haves 70 % (strong 1, partial 0.5), nice-to-haves
  20 %, keyword coverage over the resume text 10 %. It also reports any must-have with
  no evidence as a hard gap. The model never states the number.
- Output: score, a requirement table with evidence quotes, gaps ranked by impact, and
  honest advice (what to learn, what to stop claiming, whether to apply).

**J-04 Rewriter and grounding checker.** Depends J-03, F-08.
- The **rewriter** role proposes bullets tailored to the job description:
  `{new_text, sources:[bullet_id], targets:[req_id]}`.
- `grounding` checker (Rust):
  - every source id exists;
  - every number, percentage, money amount and date in `new_text` appears in a source
    bullet;
  - every technology or skill term in `new_text` appears in the source bullets or the
    resume skills;
  - no new employers, titles or degrees.
- Violations go back to the rewriter; whatever survives ships, with a diff against the
  originals. This is the "never invent experience" guarantee.

**J-05 ATS checks (deterministic).** Depends J-01, J-02.
- Rust only, no model: text extracted successfully; standard section headings found;
  no multi-column or table layout in the DOCX (heuristic); dates parse and don't
  overlap impossibly; length 1–2 pages; job-description keyword coverage with
  missing keywords listed; contact fields present. Shown as a pass/warn table.

**J-06 Job scout (optional).** Depends F-04, J-01.
- Builds queries from the resume's skills and target roles in `about.md`. The
  personal-data privacy gate applies. Returns a list of postings (title, company,
  url, date, quick fit estimate). It can run J-02/J-03 on a chosen posting. It never
  submits applications or contacts anyone.

**J-01..J-06 status: done** (see PROGRESS.md) in one commit, because they share
`career.rs` and one end-to-end test. Differences: the parser is not a separate fast role;
the lead calls ResumeSave itself. Pasted resumes are accepted as a source, as well as
profile files. Jobs are saved per session (`sessions/<id>/jobs/`). Rewrites go in a
`## Rewritten bullets` section with `[from r1.b2]` markers. Name checks treat
capitalised or symbol-bearing words (Rust, C++, Node.js, Acme) as names. J-06 is the
prompt plus the existing WebSearch privacy gate. Found and fixed: the profile block is
now snapshotted when a session opens, because the pinned system prompt otherwise broke
the next turn after ResumeSave or ProfileUpdate.

**S-01 Dev team upgrades.** Depends F-07, F-08.
- Roles: planner (strong), implementer, test-writer, reviewer, security-reviewer (only
  for risky diffs: auth, crypto, shell, migrations, permission code).
- The reviewer runs on a **different provider** than the implementer when one is
  configured (`routes` already exist; add a `cross_provider_review` preference).
- Bug fixes run test-first: the `tests` checker requires a recorded failing run of a
  test command **before** the first edit and a passing run after the last edit, both
  observed by Rust in `cmd.run` history. If no test framework exists, say so instead.
- Chat scope check: after a PresentPlan is approved, edits outside the plan's files ask
  again, reusing the daemon's `diff_gate` logic.

**S-01 status: done** (see PROGRESS.md). Differences: the planner stays the built-in
plan mode rather than a role. "Test-first" is in the dev prompt; the checker cannot
prove after the fact that a test failed before the fix, so it enforces a passing check
after the last code edit. It ignores prose files and accepts an answer that says
plainly the change was not verified. The plan-scope check in chat was not built:
PresentPlan carries only markdown, not a file list. Adding `files` to PresentPlan is
the follow-up. Cross-provider review picks the connected model from another provider
whose output price is closest to the tier's model.

**S-02 Repo map (measure first).** Depends S-01, F-09.
- `RepoMap` tool: file tree plus top-level symbols per file (regex per language; no
  tree-sitter at first), cached by git tree hash, ≤ 8k tokens. Ship it only if the dev
  evals show fewer turns or tokens at an equal pass rate.
- **Status: not built, on purpose.** Its own acceptance rule needs live dev evals that
  show a gain, and live evals need the user's authorization and paid calls. Do it after
  a live baseline exists (`intelligence/evals/answers.py --mode live`).

## 5. Model and cost defaults

| Role | Tier |
| --- | --- |
| Router, searcher, parser | fast |
| Leads, critic, synthesizer, explainer, matcher, rewriter, implementer, reviewer | main |
| Dev planner, security reviewer | strong |

Multi-agent research costs several times more than a single agent. Defaults: research
$1.00, explain $0.30, career $0.50, dev = session cap. All are configurable in `team.md`
and capped by the session budget. `/cost` shows the cost per role.

## 6. Gate and report (every ticket)

```sh
cargo fmt --all --check
cargo clippy --locked --offline --workspace --all-targets -- -D warnings
cargo test --locked --offline --workspace
(cd intelligence && uv run --locked --offline pytest -q)     # from the repo root, `evals` is not importable (README's command has this bug)
scripts/check.sh
uv run --locked --offline --project intelligence python intelligence/evals/run.py   # once F-09 lands
```

- No live provider, search or web calls in tests. Use local fixture servers and
  scripted providers. Live evals only with the user's explicit authorization.
- Report after each ticket: ticket, status, commit SHA, changed files, exact commands
  run and their results, limits, next ticket. Never claim a check you didn't run.
- Update `README.md` (user-facing behaviour), `docs/PROVIDERS.md` (search backends) and
  `PROGRESS.md` (what shipped, tests, limits) in the same commit as the behaviour.

## 7. Carried over from V4 (still open)

Not done: MCP; images; thinking and effort controls; streaming for OpenAI-compatible
providers; flags `--add-dir`, `--settings`, `--mcp-config`, `--fork-session`,
`--max-budget-usd`, `--json-schema`. (`Task` in chat is now F-02; WebFetch and
WebSearch are F-03 and F-04.)

Known limits:
- No live call has ever been made to the new provider presets. Gemini schema
  acceptance and thought signatures are covered by fixtures only. Suggested check:
  the user runs `! nova providers add gemini`, then two tool-calling turns.
- Gemini prices are third-party estimates. Gemini 3 tool use through OpenRouter may
  reject thought signatures.
- OpenRouter models without `structured_outputs` stay not ready until
  `nova models configure --structured-output`. The F-07 router needs structured output
  or a fallback to JSON parsing.
- Deny parsing can't see `eval`, `python -c`, or flagged wrappers such as `sudo -u x rm`.
- `/model ID` reopens the session and resets its spend counter.
- Headless `tool_use` events carry only a summary as input and have no id.
- Daemon task runs read only `.nova` settings, on purpose.

## 8. Risks

- **Web prompt injection** is the main new attack surface. Wrapping helps but is not
  enough; that's why the web tools need permission, the checkers are deterministic,
  and the privacy gate exists. Add an injection fixture to every web-facing eval.
- **Personal data in resumes.** Keep the profile local, mark private fields, never log
  profile text to the store, use synthetic data in evals.
- **Cost blowups from fan-out.** The lead's sizing rule plus Rust-enforced carving; watch
  `/cost` per role in live evals.
- **Brittle quote matching.** Begin strict and loosen only from eval evidence;
  treat false "unverified" results as a bug to fix, not as acceptable.
