# Changelog

All notable changes to e-agent are tracked here. Format based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); this project
does not yet follow semantic versioning strictly.

## [Unreleased]

### Fixed

- **An adopted foreground command gets the five-minute stall warning** — a
  session's foreground `bash` command that overran its residence threshold was
  adopted into the background with no stall monitor, so it could hang in
  silence indefinitely (a read-only `sed` was adopted after 30s and sat for
  three hours) while `background: true` `cargo check` / `clippy` tasks in the
  same session warned at five minutes. Adoption does not change the in-flight
  task, so the foreground path now takes the stall sender from the SAME place
  `start_with_sender` does (`owner_session` plus the calling session's
  completion channel) and the monitor is armed at spawn: five minutes without
  output raises one `Notice` with runtime, silence duration, full command and
  the current output tail, and new output re-arms the cadence. Eligibility is
  unchanged and still one rule — only a task owned by a session is watched, so
  a main-session task (`owner_session = None`) stays unmonitored on BOTH paths,
  and a detached task still has no completion channel and no monitor.

### Added

- **`[ref_abbr]` — short names for the repositories you link often** — a new
  optional config section maps a short name onto a GitHub repository root
  (`EE = "https://github.com/GreptimeTeam/greptimedb-enterprise"`; the bare
  `owner/repo` spelling is normalized). The global table and a project
  `<workspace>/.e-agent/config.toml` table merge **by name** like `[models]`,
  and a bad key (1-16 chars of `A-Z a-z 0-9 _ -`, one name per repository) or a
  value that is not a repository root refuses startup naming the key. The alias
  is display and input only, never storage: `link_ref`'s `ref` accepts
  `EE#123`, `EE/issues/45` and `EE/stack/66` (an unknown name is an error
  naming it, never an `owner` guess), and a chip prints `EE#123` / `EE⧉66`
  (a stack's layer chips carry the same prefix, `EE#63 → EE#64`) while the
  popover, `label`, `list_refs` and `unlink_ref` keep the full
  `owner/repo#123`. Only `link_ref` reads a name: `unlink_ref` deletes by the
  exact URL `list_refs` returned and refuses an abbreviation, because a name can
  be re-pointed between the two calls. The session's own repository keeps its
  bare `#27`, both directions hot-reload, and delegated / `fork: true` / `/btw`
  children are bound to the parent's live table (the link tools themselves stay
  main-session only).
- **`models.toml` writes are serialized and sandbox-protected** — a same-host
  advisory `flock` on `<models.toml>.lock` now spans "compare → rename", and
  "I observed the file absent" is a real base value, so two workspace servers
  can no longer both create or both overwrite the shared global file (the
  second gets a 409). The staged temporary file is created exclusively
  (`O_EXCL`) under a random nonce, and a rollback only reverts a file that
  still holds exactly the bytes that edit wrote. A reload that rejects a
  just-written file reports the disk rollback (and any failure of the follow-up
  runtime reload) in the response instead of hiding it.
  Sandboxed `bash` now protects the GLOBAL `models.toml` independently of
  `protect_git`: every writable view of the global config directory (workspace,
  explicit writable root, writable alias destination, shared `/tmp`) gets a
  read-only over that directory, so a shell cannot create, rewrite or delete
  the file that decides its own model routing. The view list is read from the
  binds the plan ACTUALLY installs (recorded while the argv is built, later
  mounts winning), so a writable alias the fd-pinned policy projection
  re-installs is covered while a deeper read-only mount that already covers the
  directory suppresses the projection entirely — with a fail-closed plan when the
  workspace itself is that directory. The view list is the FINAL one (the
  fd-pinned policy projection restores writable aliases the generic mount loop
  filtered out, and an ancestor-guard tmpfs makes a shadowed destination count
  as invisible), and nothing is created or re-mounted when no installed view
  can actually reach the directory. A writable view of the project `models.toml`
  through an alias source is refused. On a platform without `flock`, editing
  `models.toml` is refused instead of relying on the compare alone. A
  `models.toml` that is itself a dangling symlink is identified by its target,
  so the link name cannot become a write-through hole, and a target whose
  identity cannot be established (a symlink loop) is refused. `models.toml` in the project
  `.e-agent` stays read-only through the existing policy-parent projection, and
  the file tools now also refuse DELETING either file and resolve a symlinked
  capability source before comparing. The hot-reload reader no longer reads
  the disk before taking the state lock: read and publish are sequenced, so a
  watcher read that started before an API write can never publish over the
  newer state.

- **Model profiles move to `models.toml`, with four sources and a web panel** —
  profiles can live in `~/.config/e-agent/models.toml` and
  `<workspace>/.e-agent/models.toml` (`[defaults]` plus
  `[models."<provider>/<model>"]`), layered low → high as global
  `config.toml [models]` < global `models.toml` < project
  `config.toml [models]` < project `models.toml`. Every layer overrides by
  profile NAME as a whole entry (no field borrowing), and a file's
  `[defaults]` fills only the profiles that file defines (`model`, `base_url`,
  `api_key_file`, `api_key_env`, `deepseek_compat` are refused by name). The
  two legacy `config.toml [models]` tables keep working and log a one-time
  startup hint. New API: `GET /api/models/definitions` (winning source per
  profile + both `[defaults]`), `PUT /api/models` (upsert only the submitted
  fields), `DELETE /api/models/{profile}?scope=` (this scope's file only; 404
  when absent, 409 for a `default`/`[roles]`-routed profile, returns
  `effective_source_after`), `PUT /api/model-defaults?scope=`, and
  `GET /api/providers/{name}/models` (strict credentials, no anonymous
  fallback, 15 s / 2 MiB, non-200 passed through). Writes validate the
  candidate config first (409, nothing written) and reload synchronously
  (rollback on rejection); a stale global file is a 409 (read-compare-write, so
  two workspace servers cannot clobber each other). The web "模型" panel edits
  defaults, lists each provider's `/models` ids as checkboxes, labels every
  definition with its source, and keeps the legacy sources read-only
  ("migrate it by hand"). Both files are write-protected for the file tools
  (even before they exist) and read-only inside a sandboxed `bash`; without
  `[sandbox] enabled = true` there is no such promise.

- **GitHub stacked pull requests are linkable, with one chip per layer** —

- **A delegated subagent that runs past 30 minutes reminds its parent once** —
  until now a stuck child was silent: the 5-minute background-bash stall warning
  only ever reaches the session that owns the bash task (the child itself), a
  delegate task registers no monitored bash task, and the end-of-turn
  background reminder is written into the same session. So a fixer that answered
  at 08:53 and then stayed parked for three hours because an adopted background
  `bash` never exits left its parent with nothing to look at. The delegate spawn
  path now arms a one-shot timer at spawn time
  (`DELEGATE_STALL_THRESHOLD` = 30 minutes: one full `cargo` build is a normal
  first tool call, and past 30 minutes no role is doing routine work any more).
  When it fires with the child still running it sends one
  `AgentEvent::Notice` — `subagent <label> (session <sub-id>, role <role>) has
  been running for 30 minutes without finishing; it may be stuck on a
  background task of its own. Check its transcript or cancel it from the task
  panel.` — on the same parent event channel `BackgroundCompleted` already
  uses, so a busy parent sees it at its next model-call boundary and an idle
  parent starts a turn from it. One notice only, never a cadence. Both spawn
  paths arm it — a plain `delegate`/`resume` and `fork: true` (a fork is a
  one-shot task too, and its notice says `role none` because it runs without a
  role); `/btw` forks are interactive and get none, and production tokio keeps
  its default features (paused-clock tests are the only user of the new
  `test-util` dev-dependency). The disarm tracks the CHILD RUNNER, not the
  wrapper's cleanup: it happens the moment `runner_result` returns, before the
  wrapper joins the child's background tasks and writes the terminal task
  projection. A cleanup that crosses the deadline therefore cannot report a
  child that already answered as stuck — the old placement (guard held by the
  whole wrapper future) could, and the cancel test could not see it because it
  only advanced the clock after cleanup had finished. A `#[cfg(test)]` gate
  parks exactly that cleanup so the negative test can advance past the
  threshold while it runs; regression-proven (moving the disarm back after the
  cleanup makes the test fail with "cleanup crossing the deadline must not
  report a finished child as running").
- **GitHub stacked pull requests are linkable, with their layers on the chip** —
  a new link kind `stack`. `link_ref` takes `owner/repo/stack/N` (or a
  `/stack/N` URL) and stores `https://github.com/owner/repo/stack/N`; its number
  is a number space of its own (the `/pulls/N` page for it is a 404), so no
  bare number can name one, and the list answer grows a `stacks` array so `prs`
  and `issues` keep their exact shape. The web strip renders a stack as a GROUP of
  independent chips, one per thing you can open:
  `(⧉ 10811): (● 10803) → (● 10804) → (● 10691) → (● 10810)`. The stack
  itself is one ordinary `.chat-ref-chip.stack` carrying the ordinary single dot
  that describes the whole stack, printed `⧉ 10811` (`⧉` instead of `#`,
  because a stack number is not a PR number; the marker is not part of the
  number, so the chip keeps a space after it). Right behind it comes the plain
  text `:` — outside every chip — then one ordinary PR chip per layer (its OWN
  dot from that layer's `state`, its own `/pull/N` link), with the plain text
  `→` between layers only. A layer chip has no `×` (a layer is not a link you
  added) and never asks for a status of its own: a layer's PR is not in `refs`,
  so `/refs/status` has no entry for it. The 2-second heartbeat repaints a
  changed layer's dot in place (same chip, same dot node — an open popover and
  keyboard focus survive) and only a changed layer SET redraws the group. ONE
  `gh api repos/{owner}/{repo}/stacks/{N}` read backs the whole group: the
  document's `pull_requests` is already in layer order and carries each layer's
  `state`/`draft`/`merged_at`, so nothing fans out per layer. The stack's state
  is never guessed — all merged → `merged`, all closed → `closed`, the stack's
  own `open: false` → `closed`, and otherwise the BOTTOM-most layer that has not
  landed decides (`draft`/`open`), the SAME layer the detail row names, so the
  dot and the line can never disagree — because one REST read has no checks and
  no review decision, so `ready`/`approved` cannot exist here. A layer whose
  `state`, `draft` or `merged_at` cannot be read (a token GitHub does not use, a
  missing boolean, a merge time that is neither `null` nor an RFC 3339
  timestamp — any other non-blank string is not a merge time, an open layer
  carrying one) makes the whole stack `unknown` instead of claiming a merge or a
  close nobody saw. A
  layer closed without being merged is the one blocker this document can show,
  with its own word `层已关闭`. `GET /refs/status` carries a stack's `layers`
  (`[{number, state, draft, title, head_ref}]`, bottom → top — both extra
  fields come from the SAME document, so they cost no read; each layer's chip
  paints its own `state` and its `title` in that chip's popover) everywhere the
  stack is read
  (fresh, cached, `cache_only=1`); the sidebar's `refs[]` list does not, and the
  sidebar keeps treating a stack like any other non-PR/issue link. A stack is
  NOT watched: no tick, no GraphQL, no per-layer PR read — so its add warms the
  chip cache and reserves no watch baseline, and a stack URL that was stored as
  a plain `link` before stacks existed is re-kinded to `stack` by the existing
  connect-time URL normalization (the only re-kind there is).

- **`request_user_input` asks several questions at once, one card each** — a
  blocking call now takes 1..8 questions (async calls still ask exactly one at a
  time, and the parse error says so). The web panel renders one card per
  question, each with its own options and its own input, and one submit button
  at the bottom that stays disabled until every card has an answer: clicking an
  option only fills its card, Enter inside a card jumps to the next unanswered
  one, and nothing is posted until the set is complete. The answer goes out as
  `POST /api/sessions/{id}/prompt` with
  `{"answers": [{"id", "text"}, …], "call_id"}`, a new shape that never mixes
  with the plain `{"text", "call_id"}` one (both together, or `answers` without
  `call_id`, is a 400). `SessionHandle::submit_answers` validates the set under
  the same lock and the same `resolve_answer` rule the single-text path uses: it
  must cover the open request's question ids exactly once each (missing, extra
  and repeated ids are refused with a message naming them, and the request stays
  answerable), so an ACP permission question still rejects any non-option text.
  The runner hands the tool ONE result carrying every `{id, value}`, in the
  asking order, and the TUI and the `--repl` frontend answer such a request one
  question at a time — the TUI's input-box title shows `(2/3)`, the REPL prefixes
  each prompt with `(1/2)` — and submit the batch only after the last answer. A one-question request keeps every byte of its old behaviour:
  `{"text", "call_id"}`, one prompt card, the same tool result and the same
  `[question {call_id}]` notice text. Question ids must now be unique within one
  call (an answer is identified by its id).

### Changed

- **Every stack layer is a real PR link, not a chip drawn from the stack's own
  document** — the web strip used to paint a stack's layers as stand-ins: a
  `data-layer-pr` chip with no entry in `refs`, so the PR watcher could not see
  a layer, its dot was painted once from the stack's answer and never
  refreshed, and a layer you did not care about could not be dropped. The
  frontend now links each layer through the endpoint the `+ 链接` editor
  already uses (`POST /api/sessions/{id}/refs`, canonical URL
  `https://github.com/<owner>/<repo>/pull/<n>`), once per missing layer: a
  layer already in `refs` is never sent twice, a layer you removed with its own
  `×` is never silently re-added, and a stack that lost a layer only adds. The
  layer chip is then drawn from that very `refs` entry — `data-ref-url`, its own
  `×`, its own `/refs/status` row, the ordinary PR popover and the ordinary
  2-second in-place heartbeat (a layer whose state changed repaints that one dot
  on the same node) — it is drawn inside its stack's group only, so one link
  stays one chip, and layers show up in the sidebar's `refs` line like any other
  PR. Nothing changed in the backend: no new endpoint, no new store method, and
  the stack's own dot and line still come from the one REST stack read.
- **A resumed subagent keeps its role** — `delegate(resume: "<id>")` without a
  `role` argument now inherits the role the spawning delegate recorded for that
  session instead of dropping to the default subagent model. The inherited role
  behaves exactly like an explicitly passed one: its template (prompt,
  `read_only`, `protect_git`, compaction reminder) and its `[roles] <role>`
  model are resolved from the CURRENT configuration at spawn time, so editing
  `[roles] fixer` and then resuming an old fixer runs on the new model. The
  session's recorded `SessionMeta.model` is history and is never used. An
  explicit `role` still wins; a session that recorded no role keeps using the
  default subagent model; a recorded role whose template is gone fails the
  resume ("the recorded role `x` no longer exists; pass `role:` explicitly")
  rather than silently falling back. A metadata snapshot that exists but cannot
  be read (damaged sidecar with no usable snapshot) also fails the resume
  instead of reading as "no recorded role" — that mistake would drop a
  `read_only` role's policy and give the child write tools — while a damaged
  history row is still tolerated as long as one snapshot parses, and an
  explicit `role` never reads that metadata. The task panel shows the role
  actually used.
- **The link dot is an 8px pie, not a dot with an orange ring** — `state` is
  now the whole pie (green / blue / grey / purple / dark red), and `blocked` is
  a solid orange `#d97706` block filling the **right half** (`conic-gradient`
  from 12 o'clock, 180deg), so a draft with conflicts is a grey pie whose right
  half is orange. Nothing is painted *outside* the dot any more: the old 1px
  orange `outline` and the 1px ink border are gone, so the pie's edge is the
  state colour itself. The dot is 8px (was 6): chips and sidebar rows grow 2px wider, no line height moves. A hollow pie (`open`,
  `unknown`) is still hollow — now a 1.5px ring of the state colour with the
  inside left blank, while the orange block stays solid. Nothing else moves: the
  chip is still 22px tall, the sidebar `.tree-refs` row is still 14.84px,
  `stale` still only drops `opacity` to `.55`, and a terminal link (merged /
  closed) still paints no orange block.
- **A link's dot has two axes: what it IS, and what stands in the way** — the
  `needs` state token is gone. `state` now only answers the lifecycle question
  (`open`, `draft`, `ready`, `approved`, `merged`, `closed`, `unknown`), and a
  separate `blocked` flag answers whether a merge conflict (`DIRTY`), a failing
  check, or a `CHANGES_REQUESTED` review is in the way. The two are reported
  together, so a combination is shown instead of one token outranking the
  other: a draft with conflicts stays a grey draft dot and gains an orange
  ring, an `open` PR whose review asks for changes keeps the hollow blue dot
  and gains the same ring. The state line leads with its own word now
  (`草稿 · 合并冲突 · …`, `进行中 · 检查失败 · …`)
  instead of a bare reason list, and the tooltips say the same thing. A
  **terminal** link (merged/closed) carries the flag in the data but paints no
  ring and lists no reason (not the UI words, and not the GitHub tokens that
  would restate them — no `merge dirty`, no `✗` rollup): nobody has to act on a
  closed PR. `GET /api/sessions` rows gained the same `blocked` field plus the
  `blockers` words behind it (both absent when there is nothing in the way,
  like every other optional field), so the sidebar row and the chip cannot
  disagree — and the row's tooltip explains its own ring with its own
  observation instead of borrowing a reason from another one. A link whose
  watch stopped clears the ring and the reasons on BOTH surfaces, because
  nobody is refreshing that observation any more. A PR closed while still a
  draft now reads `closed` rather than `draft`: a terminal state wins over the
  `isDraft` flag. The `link_ref`/`list_refs` tools report `status` plus a
  `blocked` word list.

### Added

- **The web goal bar expands into the whole goal** — the bar is still one
  line (`🎯 [status] objective · first two criteria (rev N)`), but clicking it
  (or focusing it and pressing Enter / Space) opens a panel underneath with
  what the agent actually recorded: the objective, the latest `progress`, the
  `blocked_reason` when there is one, **every** `success_criteria` entry,
  **every** `evidence` entry, and a small footer line
  `id · rev N · status`. The panel is a sibling of the bar, so the single-line
  width/position/text never move; it reuses the `.quota-popover` variables
  (`--base3` background, `--base1` border, 12px body / 11px footer) and the
  existing `--status-red` for the blocked reason — no new colours or fonts,
  every goal string rendered as text (never HTML). An `SSE GoalUpdated` frame
  or a `GET /goal` refresh repaints both while the panel stays open, and only
  a cleared goal (`renderGoalBar(null)`, which also fires on session switch)
  collapses it.
- **One advisory score for stalls, not eight notices** — the repeat/roll/poll
  detectors now feed a single per-turn score (A/B add 2, the rest add 1); the
  score decays by one whenever a tool result changes, and one advice notice goes
  out when it reaches 3. A seventh signal catches a call that returns the same
  result three times anywhere in the last twelve calls, so a loop that interleaves
  other work is no longer invisible. Nothing ends a turn: the only terminal path
  remains the unchanged-snapshot guard. An eighth signal counts the same call
  returning five times anywhere in one turn, so a loop that interleaves dozens
  of other calls is not invisible either. Replay of 3,975 real turns (124,832
  calls): 10 reminders from the original detectors, 50 with the twelve-call
  window, 35 with the whole-turn count, 57 with all of them (1.43%).
- **Unresolved review comments are watched — and re-stated every 30 minutes** —
  the PR watcher now reads `reviewThreads` through the GraphQL request it
  already makes for the review decision (no extra request, no new scheduler,
  no persisted state). A change in the count — `0 → 3`, `3 → 5`, `3 → 0`, or an
  unknown count becoming a known one — is one notice
  (`PR owner/repo#27 有 3 条未解决评论`); while the count stays above zero the
  link says it again every thirty minutes, each link on its own clock, so
  nobody has to nag about it by hand. Zero has two wordings: a count that was
  READ as positive and is zero now is `PR owner/repo#27 未解决评论已清零`, while
  an unknown count that reads zero is the neutral
  `PR owner/repo#27 当前无未解决评论` — nobody measured a clearing, so none is
  claimed. `👁` answers with a display value that differs from the last
  value this link announced — `当前无未解决评论` included — instead of waiting
  out that period, and never restates that last announced value, not even after
  the period has run out; an unreadable read in between therefore cannot make a
  stated count look new, and pressing the button twice cannot repeat itself. A count past the
  first page prints as `3+`, and `3+` / `3` are different values, each stated
  once; a count that cannot be read stays `None` — never `0`, so a failed read
  cannot report a pull request as clean. A link added while its threads were
  already open baselines them from the add-time status observation — that same
  FIRST page, never the chip's total across pages — so the add itself is not
  reported as `0 → N`. A poll that fails after the count was read emits nothing
  and consumes nothing: the reminder is only spent when it is actually sent.
- **"Check now" for session links (`👁`)** — the web UI's link header gains a
  third icon cell right after `↻`: it wakes the session's PR/issue **watcher**
  (`POST /api/sessions/{id}/refs/watch`, through the existing steering command
  channel) so it runs one ordinary poll immediately instead of waiting out the
  five-minute cadence — same staging, baselines, notice rules and cursors, so a
  real change is still exactly one notice. `↻` keeps meaning "re-read the chip
  states". The endpoint answers 202 with what the wake did (`woken`,
  `nothing`, `rate-limited` + `until`) and 409 when the session is not live or
  has no watcher; a rate limit is never bypassed (a paused watcher issues no
  request and reports the reset instead). No new config key, no persisted
  state, no extra scheduler.
- **Link chips show failing checks and unresolved comments** — hovering a
  session link now lists the failing check names and the number of unresolved
  review comments; the chip itself carries a small count badge (`3`, or `3+`
  when the count stopped at the 500-thread cap). The count comes from GitHub's
  `reviewThreads`, is cached with the rest of the chip state (60 s), and is
  **absent** — never `0` — when the read failed, because "not read" and "none"
  are different answers.
- **配置热重载 (config hot reload)** — the headless server and the TUI now
  poll the config files (`config.toml` + project `.e-agent/config.toml`)
  and, on a valid change, atomically swap the effective config: edited
  `[models]` / `[providers]` / `[roles]` become available to `/model`
  switches immediately and to newly built sessions; `[mcp]`, `[bash]` and
  `[background]` apply to sessions built after the reload. A reload that
  fails to parse or resolve is rejected and logged, keeping the last good
  config. The `[session]` backend and web-search key changes remain
  restart-only; `[sandbox]` reloads live (see below).
- **`/help <command>` per-command details (TUI + web)** — the TUI's `/help`
  now accepts an optional command name and shows a 2–4 line usage detail
  (`/help fork`); unknown names print a hint pointing back at the list. The
  same details are wired into the web UI's slash-command menu, keeping both
  surfaces in sync (`src/tui.rs` HELP_DETAILS ↔ `src/ui/sessions.js`).
- **Project-level `[tui]` config** — a project-local
  `<workspace>/.e-agent/config.toml` can now set `[tui]` (the submit/newline
  key mapping); the project section replaces the global one wholesale, and
  fields it omits fall back to the built-in defaults, not the global values.
- **TUI submit/newline key mapping (`[tui] submit` / `[tui] newline`)** —
  the TUI's Enter handling is configurable: each field accepts exactly one
  of `enter`, `alt+enter` (`option+enter`), `ctrl+enter`, or `shift+enter`,
  matched literally. `submit` must differ from `newline`; an unsupported key
  string or a `submit == newline` collision is a startup error listing the
  supported keys (no silent fallback).
- **Ctrl-C shutdown deadline (headless server)** — Ctrl-C now starts a
  graceful drain with a hard 2-second cap (`SHUTDOWN_DRAIN_TIMEOUT`): SSE
  streams self-close on the shutdown signal so in-flight requests finish in
  milliseconds, and the process force-exits at the deadline instead of
  waiting on a hung connection; a second Ctrl-C still kills it outright.
- **Session links and the PR/issue watcher** — a session can hold
  pull-request, issue, and plain links (`link_ref`, `unlink_ref`,
  `list_refs`, and the web UI's chips; SQLite/Greptime backends). A linked
  open PR/issue is watched while the session is live: one hidden background
  task revalidates it every five minutes and turns a REAL transition —
  checks going failing, a review decision becoming changes-requested or
  approved, a merge, a close, a new comment or review — into ONE dim notice
  that starts exactly one model turn. What a user can rely on: the add
  itself is never news and the add-time observation is the baseline (a later
  chip refresh cannot move it, so a failure between the add and the first
  poll is still reported); a restart replays nothing from before it; a burst
  of changes in one poll is one message; a merged/closed link is never polled
  again; two URLs that name one pull request (`#27` and
  `#27#discussion_r1`) report one object once; an unlink ends that link's
  baseline, so unlink → close → re-add never announces a close that happened
  while it was unlinked; and a merge or close is delivered even when its
  baseline observation was still in flight. Runs of unchanged polls cost one
  conditional read per resource plus one unconditional GraphQL request per
  pull request (GitHub publishes the aggregate review decision without a
  validator), and produce no turn. Watchers stay MAIN SESSION ONLY: a
  subagent is offered none of the three verbs and never watches anything.

### Changed

- **`[sandbox]` hot reloads (live shell policy)** — a winning `[sandbox]`
  edit reaches the next `bash` / background command of an already-running
  session without a restart; a command already running keeps its policy,
  read-only roles re-derive their narrowing (and fail closed when the policy
  disappears), and `/btw` forks share the parent's policy. The policy is
  re-resolved only when the `[sandbox]` inputs change, and such edits are
  reported `effective` instead of restart-only (a global `[sandbox]` scalar a
  project overlay overrides is `shadowed`). On Linux/bwrap a sandboxed command
  can no longer author the workspace policy file through the paths the plan
  mounts (an absent `.e-agent/` is created agent-side and projected read-only,
  and a writable mount alias whose source contains the policy directory is
  refused); the Windows write sandbox has no such carve-out, so a project
  `[sandbox]` edit is rejected by the reload there and needs a restart.
  File-tool roots and `run_rust`'s forced policy stay startup-fixed (a process
  restart).
- **Links are one session's state** — a link row is keyed by workspace +
  session + URL and needs no `sessions` metadata row, so adding one over the
  HTTP API no longer 404s for an id that has none (an id created by another
  client, a store copied to a new root); the number form still refuses an id
  with no live session, because there is no workspace whose `origin` could be
  read. Unlinking a PR in one session leaves every other session's watch of
  the same PR exactly as it was: the lifetime a watch compares itself against
  is per session now, so one session's unlink cannot silently re-baseline
  another's.
- **Sandbox `/tmp` is the host's real `/tmp` again** — bubblewrap bash no
  longer mounts a private `/tmp` tmpfs, and the delegated-subagent
  read-only `/tmp` remount is gone: inside the sandbox `/tmp` is the host
  `/tmp`, writable for the main agent and subagents alike, so tools that
  expect a shared writable scratch space (cargo, TMPDIR users) run
  directly. `run_rust`'s private scratch `/tmp` binding is unchanged.

### Fixed

- **A bash child can no longer block forever on the agent's stdin** — the
  `bash` tool now spawns children with stdin on `/dev/null` instead of handing
  them the agent's own descriptor (foreground, background, adopted and
  bwrap-sandboxed alike; `run_rust` already did this). A command that reads
  stdin used to wait for input that nobody in e-agent can ever type: the
  reported incident was a read-only `sed …; echo …; sed …` whose unescaped
  backticks let the shell fall through to a stdin-reading command, which
  outlived its 30s foreground threshold as an adopted background task and then
  sat for 3 hours. Now EOF arrives immediately, so such a command exits
  (`cat` → exit 0) instead of hanging; `cargo test`-style children read EOF and
  are unaffected. (`src/tools/bash.rs`.)

- **A fork's `.git` guard survives its own compaction** — resuming a finished
  fork re-installed the guard only when the fork's `ForkedFrom` marker was still
  among the rows resume restores. Resume loads HEAD-ONLY (the model context,
  which opens at the newest compaction), so a fork that had compacted on its own
  had no marker there: it was judged an ordinary session and fell back to the
  resumed `role`'s `protect_git`, so a `protect_git = false` role handed a

- **A fork's `.git` guard survives its own compaction, in both fork layouts** —
  resuming a finished fork re-installed the guard only when the fork's
  `ForkedFrom` marker was still among the rows resume restores. Resume loads
  HEAD-ONLY (the model context, which opens at the newest compaction), so a fork
  that had compacted on its own had no marker there — and the copy-based layout
  older builds wrote (marker AFTER the copied prefix) never had one in the head
  to begin with. Either way the session was judged an ordinary one and fell back
  to the resumed `role`'s `protect_git`, so a `protect_git = false` role handed a
  resumed fork a shell that could rewrite `.git`. Fork identity now comes from
  the session's stored rows (`SessionStore::is_fork_session`) instead of the
  loaded head, so the guard depends neither on where compaction starts nor on
  which fork layout wrote the session. The probe costs one pass over the stored
  rows and never loads the transcript: JSONL streams its raw lines and decodes
  only each row's TOP-LEVEL `type` tag (so it agrees with the real loader —
  `"type": "forked_from"` with any whitespace counts, while the same text nested
  inside a payload or a quoted tool result does not — and a full `Session::load`
  is gone), while SQLite/GreptimeDB judge EVERY distinct marker `seq` (never
  just the first, so a marker overwritten on its own key cannot hide one that
  survived elsewhere) by folding all physical versions of that seq with the load
  path's own winner rule — a superseded marker version cannot make an ordinary
  session look like a fork. It runs once per resume, never per turn.
- **The fork `.git` tests assert real execution, not description text** — in one
  writable sandbox the tests now check the parent's own `bash` really writes
  inside `.git`, a new fork's write is really refused (persisted tool result plus
  the host bytes), a fork that compacted its own history is still refused after a
  resume under an opting-out role, and a session in the old copy-based layout is
  refused the same way. They are named `sandbox_…` and, on Linux, FAIL (with
  installation guidance) when `bwrap` is missing instead of passing on an
  assertion that never ran: **the Linux acceptance environment must provide a
  working `bwrap`**, and the `rust` CI job now installs bubblewrap and runs the
  same capability probe (`bwrap --unshare-all --ro-bind / / true`) as its own
  step, so a broken sandbox fails there instead of panicking inside
  `cargo test`.
- **`history` selector semantics** — a `scope: "session"` call without IDs
  now defaults to the runner-bound session instead of erroring. An omitted
  scope means session, including when IDs are supplied. In session scope,
  omitted IDs default to the current workspace/session; a foreign workspace requires an
  explicit `session_id` and is rejected before any store read. `list`,
  `search`, and `read` all take the scoped path with `workspace_id`/
  `session_id` provenance and (for list/search) `next_cursor`; no-scope
  cursors work and are bound to the resolved selectors. The legacy newest-100
  search window is gone — `limit` (default 20, maximum 100) caps the page,
  never the scan — so matches older than 100 entries are found and paginated.
  Explicit foreign scopes, ID validation, and the existing empty/not-found
  behavior are unchanged.
- **Watcher correctness (session links)** — the watcher now has a single
  observation contract, so a few classes of missed or duplicated notice are
  gone. Lists are read the way GitHub actually orders them (ascending,
  paginated to the end, with an incomplete page treated as a failed read
  instead of a short list), so a comment on page six of a busy PR is found;
  a `304` only ever says "unchanged since the document we already parsed", so
  a check or review that changed while a nested read failed is retried and
  reported exactly once; and a review decision comes from GitHub's own
  aggregate `reviewDecision` (and only from the document that actually
  carries it), never from counting individual votes.
- **Interrupted `session_refs` migration** — the one-time rebuild that made
  the URL the link identity now runs as ONE transaction. Previously a crash
  between its statements could leave every link in the old table while the
  new-key table looked migrated, so those links were never read again; now an
  interruption rolls back and the next start retries the whole rebuild.

## [0.1.1] — 2026-08-04

### Fixed

- **Vision/image handling (session poisoning)** — a `read_image` result on a
  non-vision model no longer commits a synthetic image-bearing user message
  that locked every later model call behind the wire gate (the session
  appeared permanently stuck). The runner now applies model switches queued
  during tool execution before interpreting the result, skips the attachment
  on non-vision models with a visible notice, and rejects explicit `/image`
  prompts loudly without killing the session. Already-poisoned sessions can
  be recovered with `/compact` (or plain resumption): image parts are
  stripped from requests sent to non-vision models only, while persisted
  history and retained tails keep them losslessly (switching back to a
  vision model restores them).
- **Web UI tool rendering** — `edit_file` results render as a git-style
  `-`/`+` diff with line numbers (red old / green new), `read_file` renders
  a line-numbered content view of the read range, `write_file` renders an
  all-added diff; truncation + expand, narrow-screen wrapping, and WCAG AA
  contrast applied (Solarized Light).
- **Windows write sandbox (real-use feedback)**:
  - File-level `DELETE` is now granted through a second inherit-only
    capability ACE, so delete / rename-overwrite / atomic-replace and git
    operations (index/ref updates) work from the restricted token instead of
    failing with `Access is denied` and leaving `.git/index.lock` behind.
    The root itself still never receives `DELETE`; installed ACLs are
    re-read and verified before a process starts.
  - Hard-linked descendants whose every alias stays inside the configured
    write roots are allowed (cargo `link_or_copy` no longer deadlocks first
    install); out-of-bounds aliases fail closed listing every path with
    guidance.
  - First-install ACE installation is serialized process-wide, closing the
    foreground/background race that produced transient `os error 5` write
    failures during the ACL propagation window.
  - Project-local `[sandbox]` path errors now name the offending path and
    the fix (user-level config authorization vs project-local narrowing);
    subset/narrowing semantics unchanged. README + spec document the
    hard-link policy, `~/.cargo/registry` narrowing example, and the TOCTOU
    non-goal.
- **Delegate `workspace` is now required** — the tool schema marks
  `workspace` required and `execute()` errors when it is missing or blank;
  the silent parent-workspace fallback is gone, so a forgotten workspace can
  never run a subagent in the wrong tree.
- **Subagent session titles** — the delegate task-panel label is stamped as
  the subagent session's title at creation (all backends); resumes never
  overwrite it, and the label cap is aligned to the declared 40 chars.
- **CSS regressions** — restored the truncated `katex.min.css` closing
  brace and the missing `.ws-btn` closing brace that nested ~600 lines of
  styles (message bubbles and more) into it.

### Changed

- Version bumped to 0.1.1; the default session backend is now SQLite/turso
  (`<workspace>/.e-agent/sessions.db`), JSONL stays selectable, Greptime
  remains optional. No migration from existing JSONL workspaces (legacy
  files keep working via explicit `backend = "jsonl"`).

[0.1.1]: https://github.com/GreptimeTeam/e-agent/releases/tag/v0.1.1
