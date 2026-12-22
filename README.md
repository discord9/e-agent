# e-agent

e-agent is a Rust coding agent with async subagents, goal-driven continuous execution, and terminal
and web UIs. It streams OpenAI-compatible `/chat/completions` or ChatGPT Codex `/responses` requests, runs workspace tools
one at a time, and prints the final answer.

Use it as a one-shot CLI command, an interactive terminal UI (default with no prompt in a terminal),
a line-based REPL (`--repl`), or a local web UI + HTTP API (`e-agent web`). SQLite is the default session backend;
JSONL and GreptimeDB are selectable in `[session]` (see [SQLite session backend](#sqlite-session-backend)). Built-in tools cover workspace files, notes,
shell/background work, and main-session delegation; local stdio MCP servers can add tools.
Background and subagent completions arrive when they finish. Goal continuation is armed only by `/goal continue`
— active goals and restarts never arm it (see [Session goals](#session-goals)).

## Quick start

Install a Rust toolchain with Cargo, configure a provider in [Run](#run), then from this repository checkout
run one of these commands, replacing `/path/to/workspace` with the workspace the agent should use:

```sh
cargo run -- --workspace /path/to/workspace "inspect src/main.rs and explain it" # one prompt
cargo run -- --workspace /path/to/workspace --repl                                # line-based REPL
cargo run -- --workspace /path/to/workspace web                                   # web UI at http://127.0.0.1:8766
```

With no prompt, `cargo run -- --workspace /path/to/workspace` opens the terminal UI when stdout is a terminal.

The toolchain is pinned in `rust-toolchain.toml` (1.99.0); an inherited `RUSTUP_TOOLCHAIN` overrides it, so unset it if the build
picks the wrong compiler.

## Run

Create `$XDG_CONFIG_HOME/e-agent/config.toml` (fallback `~/.config/e-agent/config.toml`):

```toml
default = "kimi/k3"

[providers.kimi]
base_url = "https://api.kimi.com/coding/v1"
api_key_file = "kimi-key"          # or api_key_env = "KIMI_API_KEY"

[models."kimi/k3"]
model = "k3"
reasoning_effort = "high"          # provider-specific pass-through
vision = true                      # default; a text-only model sets false
```

`vision` defaults on: a text-only profile must set `vision = false` or requests carry images — see the [upgrade note](#image-input-multimodal).
`audio` defaults off: a Responses profile must set `audio = true` explicitly to accept audio (Chat Completions never supports audio; `audio = true` there is a config error) — see [Audio input](#audio-input-user-selected-files).

A provider sets at most one of `api_key_file` / `api_key_env`; with neither it is an unauthenticated endpoint
(vLLM, Ollama, llama.cpp) omitting `Authorization`. Provider names come from the prefix before `/`.
`deepseek_compat = true` opts a Chat profile into the DeepSeek Chat wire: with tools, a request replays
every historical assistant turn's persisted `reasoning_content` (missing/`None` as `""`, content-less turn
as `content: ""`), independent of `thinking` and `tool_calls`; without tools, replay is limited to
thinking-mode tool-call turns. DeepSeek thinks by default, so set `reasoning_effort = "none"` to disable
thinking (`thinking = true` only forces it on). Everything else keeps the standard wire where reasoning is
display-only, and the `responses` wire is unchanged.

`api_format` selects `chat_completions` (default when absent) or `responses`. An API-key `responses` provider is HTTP-only: it POSTs to `{base_url}/responses` (trailing slashes trimmed)
with plain `Authorization: Bearer` (omitted when no key), using the same HTTP/SSE event and function-call replay rules as the
ChatGPT wire, and never opens a WebSocket. No Codex-specific header, no ChatGPT login loading/refresh; a 401 is a
rejected API key, not a subscription problem. `--base-url` replaces the provider root for that run. `auth = "chatgpt"`
always speaks `responses` (subscription auth/quota behavior; it cannot set `base_url` or API-key fields); explicit `api_format = "chat_completions"` with it is a config error, and
any other `api_format` value is rejected. Wire only: `api_key_file` / `api_key_env`, `model`, `reasoning_effort`, `vision`, `audio` (Responses profiles only), `context_window` keep their meaning.

The ChatGPT subscription wire first tries the Responses WebSocket at the same endpoint (`wss://`). The first request is full; a follow-up on the same live connection sends `previous_response_id` plus only new input items when every non-input request property and the exact previous-input plus assistant-output prefix match, and otherwise sends a full request. Local history stays complete and append-only, and HTTP (including fallback) still replays the full transcript. A handshake/transport/decode failure or a rejected `previous_response_id` before any output falls back to the full HTTP request in the same attempt; a failure after any visible delta or output item is terminal (no HTTP resend). A delta-free overload counts against the existing whole-request retry budget. With `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY` or lowercase forms set, the subscription wire stays on HTTP rather than bypassing the proxy. Provider `cached_tokens` are prompt-cache usage metrics, not a measure of transport bytes or bandwidth saved.

```toml
[providers.openai]
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
api_format = "responses"          # POST https://api.openai.com/v1/responses

[models."openai/gpt-5"]
model = "gpt-5"
reasoning_effort = "high"
```

| Key | Meaning |
|---|---|
| `default` | profile used when none is given |
| `[providers.<name>].base_url` | API root, e.g. `https://api.openai.com/v1` |
| `...api_key_file` / `api_key_env` | credential source, at most one; omit both when unauthenticated |
| `...api_format` | `chat_completions` (default) or `responses` |
| `[models."<p>/<n>"].model` | wire model name |
| `reasoning_effort` | optional pass-through (`low`/`high`/`max` are common; `none` disables thinking on DeepSeek Chat) |
| `thinking` | force provider thinking mode on where supported (DeepSeek thinks by default) |
| `context_window` | token budget used for compaction |
| `vision` | allow image input (default true; a text-only model sets false) |
| `audio` | native audio input on Responses profiles (default false; requires `api_format = "responses"`; Chat Completions rejects `true`; never inferred from model names) |
| `deepseek_compat` | DeepSeek Chat reasoning-replay and `content: ""` wire contract |
| `[sandbox].enabled` | run bash inside bubblewrap |
| `[sandbox].network` / `workspace_writable` | defaults for that sandbox |
| `[sandbox].writable_paths` / `readable_paths` | extra mounts |
| `[session].backend` | `sqlite` (default), `jsonl`, or `greptime` |
| `[roles]` | role → model profile routing |
| `[bash].timeout_secs`, `[background].timeout_secs` | command timeouts |
| `[github].notifications` | GitHub notifications switch: `POST`/`PUT /api/github/notifications` and the automatic linked-session notices (default true; global-only; server restart required) |

A workspace `.e-agent/config.toml` may add or override models, roles, MCP servers, `[bash]`, and `[background]`; it cannot define
providers, the session backend, or `[github]` (a project `[github]` section is ignored). `--model`, `--base-url`, `--profile` override for one run.

## Safety boundaries

File-tool capabilities constrain only file tools, not a process sandbox. Relative paths use the
workspace; absolute paths need an authorized external root matched by configured logical destination
(canonical source backs the capability; input paths never canonicalized). Reads need a readable
root, writes/edits a writable one; a read-only winner rejects writable operations instead of falling
back to a broader root, while an exact read-only file denies only itself. Directory capabilities
allow in-root symlinks and reject escapes; exact-file capabilities use a durable startup handle so
file tools keep the original inode if the host renames/replaces the pathname (bash resolves per
invocation) — keep configured roots stable for the run. Delegated custom workspaces must be
canonical directories inside the startup workspace or an authorized writable external root;
read-only/exact-file capabilities cannot be rerooted, and alias destinations never extend reroot.
Capabilities do not constrain hardlink inode origins or hardlink aliases to the protected policy
file, do not make read/edit atomic, and do not isolate the agent process.

`bash` runs `/bin/bash -lc` in the workspace, unsandboxed by default: commands reach files outside the workspace,
environment variables and the network. On Unix timed-out commands are killed as a process group; on
non-Unix only the direct child. stdout/stderr are each captured up to 64 KiB, then drained and
marked truncated. Stdin is the null device (`/dev/null`, `NUL` on Windows), never the agent's descriptor, so
stdin gets EOF instead of blocking until timeout. `run_rust` does the same.

Sandboxed `bash` gives each command its own PID namespace (one instance per command). `setsid`/`nohup` change
session/process group, not PID namespace, so `setsid nohup <daemon> &` cannot outlive the instance: when PID 1 exits the
kernel kills every remaining member. Cancellation/timeout kills the bwrap process group and bwrap's
child (PID 1) dies with it; each command gets a fresh namespace. Without `[sandbox] enabled = true` there is no
containment: `setsid nohup <daemon> &` leaves a host process no cancel can reach and `get_background_tasks` never showed.

`web_fetch` (default `fetch_provider = "local"`) does its GET in this process, so it has exactly the same network reach as `bash`; no
public-only filter.

With `[sandbox] enabled = true` — `bubblewrap` (`bwrap`) on Linux/macOS; on Windows a **write-sandbox MVP that is accident prevention,
not isolation**: a restricted primary token plus synthetic capability ACEs, no read/network
restriction, `network = false` rejected before launch. It restricts writes to the workspace (only when `workspace_writable = true`) plus
explicit `writable_paths`; `workspace_writable = false` grants no workspace write ACE, `readable_paths` never grants write; TEMP/TMP, HOME, Cargo/NuGet
and engine caches are not implicitly writable.

Except for stripped credential variables (`EXA_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `DEEPSEEK_API_KEY`, `MOONSHOT_API_KEY`, `KIMI_API_KEY`), parent environment
variables remain visible to the Windows child; this is not read or secret isolation. Locations
already writable through Everyone or the current logon SID (including some public ones) may remain
writable. Only existing canonical directories on fixed local NTFS volumes are accepted: UNC/device
paths, non-directory roots, symlinks/reparse points, NULL DACLs and case-sensitive roots are
rejected. Hard links whose aliases all stay inside the write roots are allowed (cargo with a
narrowed `~/.cargo/registry` root); a hardlink aliasing outside is rejected listing every alias path — align write
roots with what the build shares. Nested symlink/reparse descendants are rejected; concurrent path
replacement races (TOCTOU) remain a risk.

Synthetic capability allow ACEs persist after successful execution; a failure on a later root leaves
earlier ones in place (no whole-DACL rollback; process not started). Inert for ordinary tokens, but
administrators may need to remove them manually. Cancellation, timeout and running-task teardown
terminate only the top-level process, so descendants may keep running with the capability and
writing allowed roots; Job Object process-tree termination is future work. Windows shell execution
with protected Git metadata (`protect_git = true`, used by delegated subagents/fixers) is unsupported and fails
closed before token/ACL changes with guidance; no `.git` ACL carve-out, and a role can opt out with `protect_git = false`
in its role template frontmatter.

On Linux/macOS every `bash` call (main and subagents) is wrapped in `bwrap`: system dirs read-only,
workspace read-write (`workspace_writable = false` makes it read-only), `/tmp` is the host's real `/tmp` bound writable, `/home` a
fresh tmpfs, PID/IPC/UTS unshared, TIOCSTI blocked via `--new-session`. Network is available by default; `network = false`
unshares it. With systemd-resolved, `/run/systemd/resolve` is mounted read-only so DNS via symlinked `/etc/resolv.conf` works. `gpu = true`
(off by default, global-config only) exposes host GPU device nodes and AMD ROCm sysfs subtrees —
larger kernel/driver attack surface, shared GPUs with no per-command isolation. The restriction
constrains the spawned command, not the agent; best-effort (bwrap not setuid, host network shared by
default, parent env vars besides stripped credential names visible).

On Linux/Android, main keeps workspace `.git` writable; subagent/fixer bash binds it read-only (linked
worktree: `.git` pointer + caller-authorized main-worktree metadata/admin paths, writable aliases
rejected). A linked worktree belonging to the caller's own main checkout (caller root is that
checkout; admin `gitdir` back-pointer names this worktree's `.git`) gets that checkout mounted read-only:
the caller root is read-only as a whole (not a Git "checkout" — bare repos in it are visible), with
`.e-agent` replaced by an EMPTY read-only tmpfs (sessions/database, keys, notes, policy `config.toml` hidden; other
worktrees under `<main>/.e-agent/worktrees` hidden too). Worktrees in the root outside the mask are visible read-only;
siblings outside are not (the `/tmp` bind or an explicit grant may reach them). Starting inside the
worktree gives no main-checkout view; file tools never see it. A checkout visible through a base
mount (`/tmp`, `/usr`, `HOME`) fails sandboxed commands closed; a workspace at/above the checkout's `.e-agent` is
rejected; conflicting grants (live `[sandbox]` reload, writable grant at workspace `.git`, destination under
the mask) fail that command closed. The one restore is the ordinary same-path `writable_paths`/`readable_paths` subdirectory
entry inside the workspace, opened without symlink components and bound by descriptor with its mode;
a swapped symlink/missing entry fails closed, an alias with an inside source and outside destination
stays fail-closed, and destinations at/under the masked `.e-agent` stay rejected. No other
repositories/object stores are authorized. Background commands inherit the parent's role.

Sandbox tests run real sandboxed `bash`: Linux acceptance needs a working `bwrap` (missing it fails with
installation guidance; other platforms skip visibly by name), and `rust` CI installs bubblewrap and
probes `bwrap --unshare-all --ro-bind / / true` before `cargo test`.

### Code mode: `run_rust` (experimental)

`[code_mode] enabled = true` in user-level config registers a main-agent-only tool compiling and running one model-supplied
Rust source (edition 2021, std only, ≤ 128 KiB) in a forced bubblewrap sandbox following the
resolved `[sandbox]` policy; a changed policy takes effect after restart.

## Background tasks

The `bash` tool accepts `background: true`. Bash tasks and subagents share one running-task registry with no built-in
concurrency limit (callers own resource use). Background bash keeps workspace cwd, process-group
handling and per-stream 64 KiB limit with a 30-minute timeout. F2 toggles the tasks panel. One-shot
mode reports a still-running task before exit, then best-effort kills its process group. Uninjected
background results are not persisted.

Main-session completions (background bash, adopted foreground command, or `delegate` child) persist and
display immediately: the session store, task panel and transcript replay update at once. In the web chat
such an archived report renders as one collapsed report card per completion — task id, status, label and
length in the summary, the complete output one click away — live and on replay alike. The model does not
see the report during an active turn (not at tool-batch safe points, not while a blocking question is
open, not via queued user input). When a turn ends with nothing queued, one automatic turn commits one
batched summary notice (task id, label, delegate child session id, bounded preview, `read_output` ref to
the full persisted report) and the model reacts once. Queued user prompts keep priority. Cancel pauses the
batch (reports stay archived/readable) until after the user's next normal turn; the notice asserts no test
result or success. Deferral is main-agent only: subagent bash completions enter its next request
immediately, and `detached` tasks produce none; rows written before this behavior (and all subagent rows)
keep the original immediate projection. A completion while `request_user_input` is open shows right after
the answer; the question is not ended early and the report is never lost.

An adopted foreground command is monitored like an explicit background task: five minutes without
output raises one stall notice (runtime, silence duration, full command, output tail) to its owning
session; new output re-arms it. Only session-owned tasks (not main-session tasks) are monitored.

A delegated subagent or one-shot CLI session waits indefinitely for its blocking background tasks
before finalizing; each completion is injected and acknowledged for a follow-up turn. Detached tasks
do not block finalization and may outlive the session.

The durable task table is a live view of this session's tasks, not history (detached excluded). On
restart, leftover rows are reported killed with the process then cleared. Two processes on one
session can cause false killed reports or overwrite records; saving failures can lag records, and a
crash during cleanup can leave a finished task reported killed next start.

## Subagents

The `delegate` tool spawns a subagent with fresh context for a self-contained task whose intermediate steps
would clutter the main context.

Each subagent is an independent background task with empty history, isolated state/event log; the
parent running-task registry stays shared, so nested background bash stays visible and reports to
the parent. It gets the parent's builtins (files, bash, web search when configured) but no MCP tools
and no `delegate` (depth 1); tool rounds unlimited.

`fork: true` starts from the parent's **completed-turn prefix** (in-flight turn excluded; put needs in `task`)
read from the parent session (no copy), runs on the parent's **current** model, inherits system
prompt + MCP tools, and freezes the parent goal. Main-only tools are omitted (set matches only if
parent exposed none). `workspace` defaults to parent root: same tool set reuses the prompt cache; another
`workspace` moves file/bash tools and MCP there (cache not guaranteed). A fork cannot delegate or ask the
user. Its `bash` keeps the delegated-subagent `.git` guard for life — a resumed finished fork, even after
its own compaction, re-installs it, never the resumed role's `protect_git`. `fork` is exclusive with `role`/`resume`;
parent needs a completed turn (mid-turn compaction rejected). Only `fork: true` gives a subagent MCP tools.

Always background (no foreground mode; legacy `background` args rejected). The immediate result includes
background task number and subagent session ID; the report arrives in the main session's batched
completion notice.

Wait warning: a delegated child continuously idle 10 minutes waiting for own background work, with
one own non-detached `bash` task running 15 minutes and silent 10 minutes, puts one notice on the
parent (child/label/session/role, stalled task/command, bounded output tail) at the next model-call
boundary or new turn. *Waiting*, not duration: busy or leaving idle restarts the 10-minute wait;
long-running alone never fires. The task half follows the five-minute bash rule (session-owned,
non-detached, monitor eligible); main-session, other session and detached tasks never trigger. One
notice per silent stretch (new output re-arms; stopping drops it). `fork: true` gets role none; `/btw` never.

`resume: "<session id>"` continues a subagent session in place (transcript as starting context, new turns append). Resume
without `role` inherits the spawn-recorded role, so `[roles]`/role template edits apply; model comes from
current config, not the recorded model; task panel shows role used. Explicit `role` wins. Recorded role
with missing template fails (never defaults); no recorded role keeps default. Unreadable metadata
fails rather than dropping a `read_only` policy; explicit `role` bypasses metadata.

`send_message`: a live parent and one registered child only (parent targets exact child session id; child
targets `parent`). Receipt = queued, not delivered; endpoints/queues are process-local, not durable;
replay never wakes a turn. Cannot target siblings/other main sessions/finished children — continue a
finished child with `delegate` `resume` (role from recorded metadata; workspace defaults to current). Hard
abort/restart or persistence/consumption failure may discard an accepted body; no retry.

TUI: F2 tasks panel, Up/Down, Enter attaches to a live subagent; the view replays its past then
follows text/tool calls/results; footer shows task and running state. Esc detaches (never cancels
main turn) and it keeps running; prompts can be queued and a turn cancelled; bash tasks cannot
attach.

## Compaction

Use `/compact` in the TUI or `--repl` to manually summarize earlier history. The agent summarizes everything
before a bounded tail of the most recent messages and appends a compaction entry (summary plus that
retained tail) to the append-only session log; earlier messages stay persisted and visible in the
TUI. The cut never splits a tool batch; in a fork, parent messages are only ever summarized.
Subsequent model calls use the latest summary plus everything after it. With a configured model
profile's context window, the agent also compacts automatically at 80% usage. For the ChatGPT
subscription vision wire, the decision adds a local estimate of images added since the last provider
input (32 px patches at prepared dimensions) so unseen images can trigger compaction before they are
sent; provider-reported usage is never changed. A retained tail has a soft image budget (64k local
patch estimate, or a quarter of a configured window below 256k; not configurable): exceeding it moves
the tail boundary later only, never cuts a tool batch or drops the current user prompt, and an
over-budget protected tail still compacts. History stays complete and append-only; no content or
image reference is stripped.

## Session goals

`/goal set <text>` records an objective. `/goal` shows the objective/status/revision together with the
live continuation state (armed / waiting for background work / stopped: reason), its remaining balance
and unit. The goal itself is durable; continuation is a separate, live-only driver and never changes the
goal revision.

`/goal continue [BUDGET]` arms continuation for an ACTIVE goal only. An inactive or invalid command is
never silent: queuing is not applying, so the runner answers at its next safe point with a real error.
Accepted budgets are:

- a bare positive integer or `<N>t` — a **net-new token** budget (also `<N>k` / `<N>m` / `<N>b` for
  decimal thousand / million / billion tokens, case-insensitive; overflow, zero and mixed suffixes are
  rejected), e.g. `100000`, `100000t`, `10k`, `500m`, `2b`;
- `<N>r` — an **automatic turn** budget, e.g. `10r`;
- omitted — unlimited.

Arming again **replaces** the budget (never adds to it). `/goal pause`, `/goal clear`, goal completion,
Cancel, provider failure and limit exhaustion stop it and keep the readable stop reason. An ordinary user
prompt or successful compaction never cancels it.

Turn budgets count only the FIRST actual provider request of each new automatic Goal turn: a tool loop
inside that turn, a user/background turn, and a same-turn maintenance resume are free, and the last
allowed turn finishes naturally. Token budgets are charged as **estimated net-new work**, not as an API
bill: at arm/reset existing history is a free baseline; each charged request costs its input growth over
the already-covered baseline plus its output once. Repeated context and previously charged output
re-entering input cost nothing, compaction neither refunds nor re-charges old history (the next request
after a successful compaction establishes the new baseline), and non-Goal requests/user interjections
never move the baseline (their new tokens count when a Goal request first processes them). This is an
aggregate-usage estimate: providers expose no token-level "already seen" flag, so it ignores cache-hit
fields, credits reported `reasoning_tokens` as not replayed context (when a provider omits them, full
output is credited — a documented approximation), and cannot separate tokens inside one aggregate input
count exactly. Missing usage on a charged (capped) request stops continuation fail-closed. Normal API
usage statistics are unchanged.

Continuation never survives a restart: the runner persists only a minimal continuation fact on
arming/stopping (never in model context, never per request, never inherited by a fork); after a restart
the state reads `stopped: interrupted by restart` and nothing is re-executed. State, remaining balance and
stop reason are queryable through the shared session handle (REPL, TUI including attached subagents), the
web `GET /api/sessions/{id}/goal` (`continuation` beside `goal`), SSE `GoalContinuation` frames (payload
is the same object) and the model's `get_goal` tool (`continuation` beside the unchanged snapshot
fields). The web UI goal bar stays one compact line; click it (or focus it and press Enter / Space) to
expand the whole goal — objective, the latest progress, the blocked reason, every success criterion, the
evidence collected so far — and click it again to collapse.

## Session output receipts (`eout1`) and `read_output`

Long tool output is stored once and referenced by an `eout1` receipt; the model pages it with `read_output`
instead of re-reading the transcript.

## History tool

`history` searches/reads past sessions, current entries and tool calls through the session store. Omitted
`scope` = `session`; `workspace` covers one workspace, `global` the whole configured store — one backend never reads
another's data.

`list`/`search` return lightweight hits (`workspace_id`, `session_id`, `seq`, `kind`, bounded `snippet`); `read` takes those three ids and
reads exactly that entry. Only omitted `workspace_id` falls back (current workspace, then store-wide lookup by
session+exact `seq`, reporting ambiguity naming workspaces instead of choosing). A page may hold fewer
hits than `limit` yet carry `next_cursor` (snippets shrink first; cursor opaque) — page until null. On
Greptime/SQLite, `list`/`search` return logical entries: superseded versions of `(workspace, session, seq)` resolve to the
newest, identical payloads at one timestamp fold, divergent ones are an error. "No repeat, no skip"
holds only in a **fixed snapshot**: a write between pages can appear behind the cursor; for a stable
walk re-read from the start.

`read` returns the entry body (completion `output`, message text). A body over 8 KiB that is one persisted
field of the CURRENT session's entry is served head+tail with a `read_output ref=…`; any other long body (other
session, or several fields) returns whole as `text` with a `note`, because refs resolve only against the
running session.

Search times out at 60 seconds on every backend, always with an explicit error, never an empty page.
Greptime and JSONL also cap a 4096-row candidate scan window ("search window exhausted, narrow the
query"); SQLite has no candidate window.

## Web UI / headless server

`e-agent --serve` (alias `e-agent web`) serves the web UI at `/` and a token-authenticated `/api/*` surface for live sessions. It
binds `127.0.0.1:8766`; `--host` and `--port` (or `-p`) override:

```sh
e-agent web                       # http://127.0.0.1:8766
e-agent --serve --port 9000       # http://127.0.0.1:9000
```

Every route needs `Authorization: Bearer <token>` (or `?token=<token>`, the EventSource fallback), except public read-only `GET /api/usage/dashboard`, which ignores
missing/invalid Authorization and accepts no browser token. The token is generated once at first
start — 32 random bytes, base64url, mode 0600 at `$XDG_STATE_HOME/e-agent/server.token` (fallback `~/.local/state/e-agent/server.token`) — reused across restarts;
startup logs print token and path.

The `/api` surface (JSON except SSE):

| Method | Path | Semantics |
|--------|------|-----------|
| GET | `/api/sessions` | list sessions |
| POST | `/api/sessions` | create a session |
| GET | `/api/sessions/{id}/events` | SSE: snapshot, then live events |
| GET | `/api/sessions/{id}/history` | segmented history (head or older) |
| GET | `/api/sessions/{id}/summary` | per-turn summary cache (desktop pet) |
| POST | `/api/sessions/{id}/prompt` | queue a prompt (`{"text","images"?,"audios"?,"videos"?}`; `images` = up to 4 `{mime,data}` pure base64 png/jpeg/webp/gif, ≤10 MiB each and total; `audios` = up to 4 `{mime,data}` pure base64 `audio/wav`/`audio/mpeg`, ≤10 MiB per file and ≤25 MiB total; `videos` = at most 1 `{mime,data}` pure base64 `video/mp4`/`video/quicktime`/`video/webm`/`video/x-matroska`, ≤64 MiB raw; all validated and stored as content-hash references — empty `text` allowed with media); with `call_id`/`answers`, answer the waiting question (media refused) |
| POST | `/api/sessions/{id}/btw` | fork into a persistent subagent |
| GET | `/api/sessions/{id}/fork-candidates` | turn boundaries to fork at |
| POST | `/api/sessions/{id}/fork` | fork at a turn boundary into a `fork-…` session |
| POST | `/api/sessions/{id}/cancel` | release: preempt the in-flight turn without ending the session (with no queued messages, a waiting session returns to idle and stays usable) |
| POST | `/api/sessions/{id}/compact` | request compaction |
| GET | `/api/sessions/{id}/goal` | committed goal snapshot (or `null`) beside live `continuation` `{state, unit, total, remaining, reason}` |
| POST | `/api/sessions/{id}/goal` | `set` / `pause` / `resume` / `clear`, or `continue` with positive `budget` (tokens) or `turns` (mutually exclusive; neither = unlimited) |
| GET | `/api/models` | switchable model profile names |
| GET | `/api/pet/config` | live desktop pet sprite settings |
| GET | `/api/pet/sprite` | configured local sprite-sheet bytes |
| POST | `/api/sessions/{id}/model` | switch the session's model at runtime |
| POST | `/api/sessions/{id}/undo` | undo the most recent file operation |
| PUT | `/api/sessions/{id}/title` | rename a session |
| PUT | `/api/sessions/{id}/pin` | pin a session |
| PUT | `/api/sessions/{id}/archive` | archive a session |
| DELETE | `/api/sessions/{id}` | cancel + remove from the registry |
| GET | `/api/usage/dashboard` | **public** read-only usage JSON (SQLite/Greptime; JSONL returns 503) |
| GET | `/api/provider-quotas` | account balance/quota cards for configured providers (authenticated) |
| GET | `/api/tasks` | running background tasks, all sessions |
| DELETE | `/api/sessions/{id}/tasks/{task_id}` | cancel one background task |
| GET | `/api/sessions/{id}/tasks/{task_id}/output` | full output of a running bash task |
| GET | `/api/sessions/{id}/refs/status` | only `?refresh=1` asks `gh`; default and `cache_only=1` (wins over refresh) return the last observation (state, `blocked`, `state_age_secs`, `watching: "stopped"` + `reason` when stopped) without `gh`; stack entries add `layers` (`{number, state, draft, title, head_ref}`, bottom → top, absent when unread); sidebar `refs[]` never carries them |
| POST | `/api/sessions/{id}/refs/watch` | "check now": wake the live session's PR watcher for one ordinary poll (202 `woken` / `nothing` / `rate-limited`, 409 when there is no watcher) |
| GET | `/api/refs/search?number=29` | ids of this workspace's sessions whose stored link IS PR/issue 29 (`…/pull/29` or `…/issues/29`); `supported: false` on JSONL — the sidebar filter's number union |
| GET/POST | `/api/github/notifications` | GitHub account notifications from the shared incremental read; **on by default**, disabled by global `[github] notifications = false` or the startup env `E_AGENT_GITHUB_NOTIFICATIONS=0` (server restart required); responses include `items[].delivered`, optional `items[].delivery_pending`, and `read_pending`; see [GitHub notifications](#github-notifications) |
| PUT | `/api/github/notifications` | 「全部已读」: explicit authenticated whole-account mark-read (no request body; the server picks the UTC cutoff when the request arrives, including undisplayed history) — the only GitHub write. The authenticated handler returns `200` JSON (`read_pending`, `error`); `205` confirmed / `202` accepted-but-unconfirmed are GitHub's responses, and an unconfirmed write is never auto-resent; same switch; see [GitHub notifications](#github-notifications) |

Answering a waiting question posts `{"text", "call_id"}` for one question, or `{"answers": [{"id", "text"}, …], "call_id"}` for several: a blocking `request_user_input` call may
ask up to 8 questions, each its own card, submitted at once (missing/repeated/invented ids are a
400, the question stays answerable). `answers` and `text`/`prompt` never share a body, and `answers` always requires
`call_id`. `request_user_input` options are suggestions (the human may answer freely); an ACP permission answer must be
exactly one offered id. TUI and `--repl` answer one question at a time (TUI title `(2/3)`, REPL prompt `(1/2)`)
and submit after the last.

### GitHub notifications

`POST /api/github/notifications` reports the notifications of the GitHub account that `gh` is logged in as from the server's shared incremental read described below; the authenticated `PUT` form (no request body) is the user's explicit「全部已读」GitHub write. The same switch enables the automatic linked-session notices (`[自动检测 · 非用户消息]`, an ordinary model turn by default) described below; both are **on by default**. To turn them off in the global config (`$XDG_CONFIG_HOME/e-agent/config.toml`, fallback `~/.config/e-agent/config.toml`):

```toml
[github]
notifications = false   # default true; read at server startup, so restart the server after changing it
```

Omitted or `notifications = true` keeps it enabled. **Priority and restart:** the endpoint is enabled only when global `[github] notifications` is `true` or omitted **and** the startup environment value `E_AGENT_GITHUB_NOTIFICATIONS=0` is absent. `E_AGENT_GITHUB_NOTIFICATIONS=0` still forces it off even when TOML says `true`; any other environment value (including `1`) never overrides the TOML value. Both the global config switch and the environment are read only at server startup — changing either requires a server restart. A workspace `.e-agent/config.toml` cannot enable or override this global-only switch (its `[github]` section is ignored). While disabled it returns `enabled: false` without running `gh`. Polling and Agent delivery are read-only — Agent delivery does not mark GitHub read; the only GitHub-side write is the explicit authenticated「全部已读」`PUT /api/github/notifications` described below. Every client holding the API token can read that `gh` account's notifications, including private-repository activity, and can invoke the whole-account「全部已读」write (one token, no per-user isolation); on a shared service, set `[github] notifications = false` or `E_AGENT_GITHUB_NOTIFICATIONS=0` at startup unless every API client may see and mark those notifications read.

When enabled, the account-level read — a shared `gh api --hostname github.com --include --method GET 'notifications?all=true&since=<startup-time>&per_page=50'` on the existing `gh` login (no shell, 15 s timeout, all reasons and subject kinds) — serves this endpoint and the independent watcher; concurrent requests and the watcher coalesce onto one in-flight fetch. State is server-level and in memory only (no persistence; lost on restart). The `since` window starts at server startup and moves only on a successful fetch: successful windows overlap and `(id, updated_at)` dedupe absorbs the boundary repeats, while a failed fetch keeps the last items and the error summary and does not advance the window. Additional pages are followed only as needed (`Link: rel="next"`), not as a complete-history backfill. `X-Poll-Interval` is honoured with a 60 s floor; `Retry-After`, `X-RateLimit-Reset`, and exponential backoff pause refreshes. Reads do not fetch bodies or individual items. Switching or logging out the `gh` account requires restarting the server to clear the retained in-memory state; until then items and the window belong to the previous account.

**Automatic detection (default on).** While the bell view is visible, that page drives `POST /api/github/notifications` refreshes; the independent server watcher queries GitHub only while at least one live main session has a stored link that normalizes to a GitHub pull request or issue, and makes zero `gh` queries with none (an explicit `POST` may still query). `since` starts at server startup, so the first fetch is not a silent baseline: every unseen `(id, updated_at)` version updated since startup is a delivery candidate. An updated version may deliver again; the same version is not delivered twice, and dedupe uses the raw pair only, never displayed fields, so identically rendered entries stay separate events in original order.

New notifications are matched at delivery time against every live main session's current stored links by normalized `owner/repo` + PR/issue URL (same identity as session links: owner/repo case-folded, `/pulls/` → `/pull/`, `/issues/`); a removed, replaced, or closed session is neither queried nor delivered to. A matched session gets one batched `[自动检测 · 非用户消息]` notice through the same background Notice safe point as per-link notices: an idle session starts an ordinary model turn, a busy turn waits for its next safe point, unlinked notifications never wake/create/resume a session, and removing a link stops delivery. If a session's stored-link read fails, its pending events stay in memory (never persisted or truncated — the 50-item page is a per-fetch bound, not a lifetime cap) and a retry re-reads that session's current links without querying GitHub; a resolved event is not delivered twice. A removed link, exited session, or shutdown discards the retained events. The notice carries only trusted metadata from the validated link — PR/issue type, `owner/repo#number`, the canonical link, a whitelisted reason label, and a UTC update time; titles, bodies, `raw`, and raw reason strings do not reach the model. The per-link `POST /api/sessions/{id}/refs/watch` and `?refresh=1` checks stay manual and separate.

**CI notifications.** A `CheckSuite` notification with `reason: ci_activity` can wake a linked PR session only if `subject.url` itself is a canonical GitHub API or web PR link for the same repository. GitHub does not guarantee such a link. A missing URL, workflow run link, or check suite link leaves the notification in the bell without waking a session. No PR number is inferred from the title and no extra lookup is made.

**Agent priority, bell, and「全部已读」.** Agent delivery takes priority: the same incremental stream feeds the automatic notices and the web bell, and an already-read item is still delivered once per new version when matched to a live session, but read items do not appear in the bell. The bell keeps only the latest unread entries; an unread entry delivered to an Agent remains viewable with `delivered: true`, while only an unread entry that is still undelivered (`delivered: false` after initial matching, including failed first-match deliveries awaiting retry) lights the red dot. There is no complete-history inbox and no restart catch-up guarantee: `since` resets at each server startup, so older notifications (including downtime) are outside the new window and not replayed; the GitHub inbox link remains available for history. `PUT /api/github/notifications` is the only GitHub write and is sent only by the user's explicit authenticated「全部已读」click (no request body): the server takes the UTC cutoff when it receives that click request and asks GitHub to mark the whole account's notifications before it as read, including undisplayed history. The authenticated `GET`, `POST`, and `PUT` handlers return `200` JSON (`error`, `read_pending`); `205` confirmed success and `202` accepted-but-not-yet-confirmed are GitHub's answers to that upstream write. A `205` clears the cached items up to the cutoff at once; a `202` leaves them in place with `read_pending: true` until a later normal read confirms, and an unconfirmed or failed write is never resent automatically (only another explicit click sends it again). This state lives only in the server's in-memory cache, lost on restart: there is no persistent read-state store, and read state lives on GitHub and is refreshed by later reads. Stopping the server, thread merges, and read-state changes made outside this server are not guaranteed to synchronize in real time.

Stopping the server cancels in-progress notification reads; a disconnecting HTTP client only cancels its own request and never the shared fetch.

```json
{"enabled": true,
 "items": [{"id": "…", "repo": "owner/repo", "title": "…", "reason": "…", "kind": "PullRequest",
            "url": "https://github.com/owner/repo/pull/12", "updated_at": "…",
            "delivered": false, "delivery_pending": true,
            "raw": { "id": "…", "repository": {"full_name": "owner/repo"}, "subject": { … }, … }}],
 "read_pending": false,
 "retry_after_secs": 60, "error": null}
```

`items` is the bell's latest-unread view from the same incremental stream (all reasons and kinds preserved; no server-side reason/kind filtering); read items do not appear. `items[].delivered` marks an unread entry already delivered to an Agent (viewable, no red dot); optional `items[].delivery_pending` is true only during initial matching (no red dot yet). A failed attempt awaiting retry is no longer pending for display and counts toward the red dot while unread. `read_pending` is `true` while an accepted「全部已读」write is not yet confirmed by a later read (it is never auto-resent). `retry_after_secs` is when the server may next contact GitHub. `url` is only a constructed `https://github.com/...` PR/issue link; a notification without a validated target falls back to the GitHub inbox `https://github.com/notifications`. `raw` is the complete original object for that one notification item as returned by GitHub — display-only: it is not persisted, not copied into the automatic-delivery queue, and not sent to the model; response headers, credentials, and logs are not included. `error` is a fixed Chinese summary, not raw `gh` output. A visible bell page drives `POST`; the independent watcher polls only while a linked live main session exists.

## Session links

Session links (`link_ref`, `list_refs`, `unlink_ref`) cover PRs, issues, plain URLs and stacks; SQLite/Greptime only, MAIN
SESSION ONLY (subagents get none and never watch).

`ref` accepts a number (`27` or `#27`; no other spelling or kind prefix), `owner/repo/stack/N`, or a full URL. Numbers resolve via the
session's `origin`/`repo` and GitHub decides PR vs issue; if GitHub cannot answer, the add errors storing
NOTHING (pass a URL). URL paths decide: `/pull/N` PR, `/issues/N` issue, `/stack/N` stacked PR, else a plain link. Stack
numbers are their own namespace (`/pulls/N` is 404), so only `owner/repo/stack/N` or `/stack/N` names one. The web editor takes
the same forms; remove by the exact URL `list_refs` returned. GitHub links store the canonical URL (no
fragment, owner/repo case-normalized, `/pulls/` → `/pull/`, `/stacks/` → `/stack/`); another spelling is an idempotent
no-op returning that row. Other URLs store verbatim; old databases normalize once (fragments/case
duplicates collapse). Only GitHub object URLs fold (no cross-forge). Chip label: full `owner/repo#27`, `#27` in
the session's own repo, or `EE#27` with `[ref_abbr]`.

### `[ref_abbr]` — short names for repositories

```toml
[ref_abbr]
EE = "https://github.com/GreptimeTeam/greptimedb-enterprise"
gt = "https://github.com/GreptimeTeam/greptimedb"
```

Key = short name, value = GitHub repo ROOT (`https://github.com/o/r`; bare `owner/repo` and `github.com/owner/repo` normalize). Names: 1-16 chars of
`A-Z a-z 0-9 _ -` (no `#`, `/`, space), one per repo. Global/project tables merge by name like `[models]`; a bad
key/value refuses startup naming the key. Aliases are **display and input only** — stored links stay
canonical, so edits never rewrite a row. `ref` accepts `EE#123` (GitHub decides PR/issue), `EE/issues/45`, `EE/stack/66`;
unknown names error ("unknown ref abbreviation"), never an `owner` guess; `repo` cannot combine with a
name. **Only `link_ref` reads a name**; `unlink_ref` deletes by exact URL and refuses abbreviations
("abbreviations are not accepted"). Chip prints `EE#123` (`EE⧉66` stack); `title`, `label`, `list_refs` and `unlink_ref` keep
`owner/repo#123`. The session's own repo keeps `#27`; the sidebar applies the name by repo alone. Hot-reloaded
both ways; child sessions share the table, though link tools stay main-only.

The chip's dot has two independent axes (a wedge's size is yes/no, not a count):

| Dot colour | `state` — what the link IS |
|-----------|----------------------------|
| green, whole pie | ready: open, merge clean, every check settled and green (or no checks) |
| blue, whole pie | approved, but not green yet (pending checks, `BEHIND`, a merge state GitHub cannot compute) |
| blue, hollow ring | open, in flight |
| grey, whole pie | draft |
| purple, whole pie | merged |
| dark red, whole pie | closed without merging |
| grey, hollow ring | lookup attempted and failed (`unknown`) |
| *(none)* | never observed, or a plain link; nothing looked up |

| Orange right half | `blocked` — what stands in the way |
|-------------------|-------------------------------------|
| present | merge conflict (`DIRTY`), failing check, or changes requested |
| absent | nothing in the way |

Both axes combine; no "needs you" state. Terminal links (merged, closed) never paint orange or give
a reason even if GitHub reports `DIRTY`. Unresolved review comments show a badge (`3`, `3+` at the
500-thread cap); never-read shows none ("not read" is not "none"). A chip click opens the link;
plain links have no dot/status.

Stacks are a group of chips, one per openable thing, e.g. `(⧉ 10811): (● 10803) → (● 10804) → (● 10691)`: a stack chip with one dot for the
WHOLE stack, `:`, then one ordinary PR chip per layer (own dot/state, `/pull/N` link), `->` between layers;
`⧉` (never `#`) prints `⧉ 10811` and shortens like `#27` in the session's own repo. Each missing layer is
linked locally via `POST /api/sessions/{id}/refs` (one call per canonical `/pull/<n>` URL) when the UI reads
stack layers from cache or a manual refresh. Adding these links does not query GitHub. The layer chip has its own `×` (the stack's
`×` drops stack and layers), status row and manual PR check; order is the stack document's
order (bottom → top). A layer's dot is its own link status; the stack's dot/line come from one `gh api repos/{owner}/{repo}/stacks/{N}`
read: all merged → `merged`; all closed unmerged → `closed`; `open: false` → `closed`; else the bottom-most unlanded
layer (`draft`/`open`) decides and is named in the detail row (`底层 #10803 草稿`; state line e.g.
`草稿 · 4 层 · 4 草稿 · 底层 #10803 草稿`). Bad layer data or an open layer with a merge time → `unknown`; no
`ready`/`approved` for stacks; the only stack blocker is `层已关闭`. A stack link is never watched or in sidebar `refs`; its
layers are. Old plain-link stack URLs are repaired on connect.

GitHub status is **manual only**. Opening, restoring or switching sessions and adding URLs do not
query GitHub. Last-known observations and their ages are held in memory only. Resolving an explicitly
entered number can still use `gh` to identify the link. Failed is `unknown` (muted ring);
never observed has no dot. Clicking opens the link; failed offers `重试`, never-observed `查询状态`, header
`↻` refreshes all links without a model turn. `👁` wakes the **watcher** for one ordinary poll now
(not a chip refresh) with transient banner; no watcher (subagent, closed) → 409. Tools report `status`
only from the memory cache (a miss omits it; no `gh` call): failed `"unknown"`, else `open`, `draft`, `ready`, `approved`,
`merged`, `closed`; `blocked` lists blocker words (`["合并冲突"]`, `["检查失败"]`, `["层已关闭"]`, …; absent if clear). Stacks use a `stacks` array
(label `owner/repo⧉10811`) so `prs`/`issues` keep their shape.

### PR/issue watcher

`👁` (`POST /api/sessions/{id}/refs/watch`) checks the live session's linked PRs/issues once.
There is no startup check, interval, or automatic retry. `403`/`429` blocks further checks until
`X-RateLimit-Reset`; a blocked check reports the reset without contacting GitHub.

The following changes can start a turn: checks all-passing/pending → failing, review
changes-requested/approved, merge, close, new comments/reviews. Unchanged state produces nothing;
several changes in one poll coalesce. Merged/closed links are dropped and never polled. The first manual
check after linking or restart establishes the baseline (state and comment watermark); it cannot
report transitions that occurred before that check.

The unresolved review-thread count is the one VALUE notice: announced when it changes (`0 → N`, `N → M`,
`N → 0`, `3 → 3+ → 3`) and never repeated by `👁`. Shapes: `PR owner/repo#27 有 3 条未解决评论`, `PR owner/repo#27 当前无未解决评论`, `PR owner/repo#27 未解决评论已清零` (last only if a count was READ
positive before; unknown→zero is the neutral first). Past the first page prints `3+` as a floor
(never paged); `3+` and `3` are distinct, each stated once. Unreadable counts are never stated ("not read" is not `0`).
`👁` answers a value differing from the
last announced (`当前无未解决评论` included) without waiting, never repeating it.

The notice is durable (dim in the transcript, user-shaped for the model), arms one ordinary model
turn, and needs no gate. The watcher holds no persisted state, shares session lifetime
(teardown/delete, process exit), and never impersonates the human in the notice, a bubble, or `send_message`.

## MCP (local servers)

Optional local stdio MCP servers expose tools with a `<server>_<tool>` prefix, declared alongside model profiles:

```toml
[mcp.engram]
command = ["/path/to/engram", "mcp", "--tools=agent"]
enabled = true        # optional, default true
# cwd = "/other/dir"  # optional, defaults to the workspace root
# env = { KEY = "value" }
```

A project `<workspace>/.e-agent/config.toml` `[mcp]` overlays by name (project server replaces same-named global; other globals
survive). Each entry spawns `command`, so both configs are trusted inputs — only open workspaces you
trust: opening a repo executes its declared commands. Global `[mcp."<name>"] enabled = false` is a kill switch a project file
cannot re-enable. Project servers apply to main and explicit `fork: true` delegates (reconnected in the
child's workspace; failed server skipped); ordinary subagents get no MCP.

Servers connect one at a time at startup; a failed one is skipped with a warning and never aborts.
Server instructions (MCP `initialize`) are prepended as a system message each call but not persisted. Tools
only — no resources, prompts, or notifications. MCP tools sorted by name keep the provider tool
array stable so forked children can reuse the parent's prompt cache.

## Environment

- `OPENAI_API_KEY` — required in environment-variable mode.
- `OPENAI_BASE_URL` — API base URL, default `https://api.openai.com/v1`.
- `OPENAI_MODEL` — model name, default `gpt-4o-mini`.
- `EXA_API_KEY` — optional; non-whitespace enables `web_search` via Exa Context. `provider = "searxng"` needs no env var: its `base_url` is in
  config. See [Web tools](#web-tools).
- `E_AGENT_GITHUB_NOTIFICATIONS=0` — optional; read only at server startup. Forces `POST`/`PUT /api/github/notifications` and the automatic linked-session notices off with zero `gh` processes, even when global `[github] notifications = true`; unset, `1`, or any other value leaves the global `[github] notifications` value in effect (default on). The global config switch and this env value both require a server restart to change. Every API client sees the logged-in `gh` account's notifications, including private repositories, and can invoke whole-account「全部已读」, so set `[github] notifications = false` or `0` on a shared service that must not expose or mark them read. Switching or logging out the `gh` account requires a server restart to clear the old in-memory cache. See [GitHub notifications](#github-notifications).
- `RUST_BACKTRACE=1` — optional; appends a backtrace to `anyhow` chains (full Rust verbosity). Panics always print a
  forced stack regardless.
- `RUST_LOG` — optional `tracing` filter; default `e_agent=info` (e.g. `RUST_LOG=e_agent=debug`). Logs are compact, human-readable, stderr, no
  ANSI.

### Panic reports

A Rust panic prints thread, location and forced stack to stderr without its payload, and writes a
private report to `$XDG_STATE_HOME/e-agent/crash/latest.log` (when unset, `~/.config/e-agent/crash/latest.log`); next startup reports the previous crash and renames it `previous.log`.

The hook also observes Tokio worker and subagent task panics; caught as task errors, they do not by
themselves mean the main TUI exited or the app is fatal. Reports are not guaranteed for `SIGKILL`, OOM,
aborts, segfaults, or a top-level `Err` return. TOML config is optional; when present it supplies
provider credentials/profile values instead of `OPENAI_*` (see [Run](#run)).

## Web tools

`web_search` and `web_fetch` register together once a search source is usable: `EXA_API_KEY`, `[web_search] provider = "searxng"` + `base_url`, or `provider = "deepseek"` + credential.
Empty credential registers nothing. Queries and fetched URLs go to the configured third-party
service (Exa, your SearXNG server, or DeepSeek).

`web_fetch` fetches one URL, follows ≤ 5 redirects, accepts `text/html`, `application/xhtml+xml`, `text/plain`, `text/markdown` up to 2 MiB; decodes by `Content-Type`
charset, `<meta charset>` sniff, else UTF-8 lossy. HTML goes through Mozilla Readability (title + Markdown; no
readable article is an error); plain/markdown pass through; never follows links (not a crawler). The
default local fetch (`fetch_provider = "local"`) GETs in this process and reaches whatever the process reaches — the same
network as `bash`, not only public hosts (see [Safety boundaries](#safety-boundaries)).

`[web_search] fetch_provider` selects the fetch transport:

```toml
[web_search]
provider = "searxng"
base_url = "http://127.0.0.1:8088"
fetch_provider = "deepseek"      # optional: "local" (default) or "deepseek"
api_key_env = "DEEPSEEK_API_KEY" # allowed here only because the fetch needs it
```

`"local"` is default; `"deepseek"` uses DeepSeek's remote `tools/fetch` (their servers fetch; unreachable pages fail) and
needs a credential. Choices are independent (SearXNG search + DeepSeek fetch is valid). `provider` still
rejects `base_url` for `"deepseek"`; `api_key_file`/`api_key_env` are rejected for SearXNG unless `fetch_provider = "deepseek"`.

## Image input (multimodal)

`read_image` and REPL `/image <path>` attach png/jpeg/webp/gif up to 10 MiB; bytes live once in a content-addressed cache
at `$XDG_STATE_HOME/e-agent/images/`. Sessions persist only the reference (never base64); the wire re-reads the file.
The web composer uses the same store through `POST /api/sessions/{id}/prompt`:
`{"text", "images": [{"mime", "data"}]}` with pure base64 `data` (transport only; at most 4 images, ≤10 MiB per image
and in total). The server sniffs the real format/dimensions (12000 px/side, 16,000,000 px), checks that the declared
MIME matches, rejects invalid/oversized/malformed data, ignores any client-supplied hash, and queues only `{hash, mime}`
references; live `UserPrompt` events and history carry the same reference list. Non-empty `images` allow empty `text`;
`call_id`/`answers` submissions never accept images; a non-vision model refuses them explicitly instead of dropping
them. The prompt route's larger body limit is local (image/audio/video budgets): text-only prompt bodies keep the original 2 MiB cap.

### Working on images (crop and downscale)

`read_image` can process before attaching a path or an image already in this request, e.g. `{"path": "shot.png", "crop": {"x": 0, "y": 0, "width": 800, "height": 600}, "max_width": 1024}`. `crop` is a
zero-origin ORIGINAL-pixel rectangle (`x`/`y` ≥ 0, `width`/`height` > 0; outside/overflow rejected, not
clamped). Crop first, then `max_width` shrinks preserving aspect (never enlarges). With either,
decode/process/re-encode as PNG and report original/cropped/result sizes; with neither, the local
attachment keeps the original bytes unchanged (no decode; encoding/hash/metadata survive). Decode is
bounded from the header before allocation (12000 px/side, 16000000 px total) and processed PNG must
fit 10 MiB; the whole image decodes before `crop`, so a crop never rescues an oversized image.
GIF/WebP first-frame only; no EXIF orientation or color-profile conversion. Source never modified, no
temp workspace file: only the global cache is written.

**On the wire.** The local cache always keeps the original bytes unchanged, and history/references
stay on the original `{hash, mime}`. The ChatGPT subscription wire prepares a wire copy per request:
an image within Codex's Original limits (≤6000 px per side and ≤10,000 32×32 patches) is sent
byte-for-byte with its sniffed or declared MIME; an over-limit image is proportionally downscaled
(never enlarged) and re-encoded in its PNG/JPEG/WebP format (GIF/other becomes PNG); when
decoding/conversion is unsupported, the original bytes and MIME are kept. The original cached file is
never modified or replaced; a prepared copy lives only in a bounded in-memory cache (not persisted,
and it may be recomputed after eviction). Identical request assembly prepares identical bytes, and
local image indices still address the original hash even when the subscription wire carries a
prepared copy. API-key `responses` and Chat Completions send the original cached bytes with no such
preparation. A local 32 px patch count of the prepared dimensions is used only for compaction
budgeting (see [Compaction](#compaction)), not provider tokenization or billing, and no `detail`
field is added.

`compare_images` compares pixels (RGBA8 with alpha) and reports changed count, percentage, minimum bounding box
(`x`, `y`, `width`, `height`) and a PNG diff (unchanged `#000000`, changed `#ff0000`). Different sizes report both
dimensions and compare nothing; identical images report `changed 0`, no box, no diff. Both tools are in
ordinary and read-only sets; neither grants write.

### Images already in the request

Both tools also take a 1-based index into images the CURRENT request carries (`image` / `before_image` / `after_image`, e.g.
`{"before_image": 2, "after": "shot.png"}` or `{"image": 1, "crop": {...}}`), selecting the N-th most recent image of this request (1 = LAST; attachments and
image-bearing tool results count). Numbering is a per-request snapshot that changes next turn (new
attachments shift indices; compaction drops images from the request copy while history keeps the
references): never durable; re-derive, never reuse across turns. Each compare side takes path OR index (`before` XOR `before_image`, `after` XOR `after_image`), sides may mix. A reference
resolves only from that request's slice: the tool reads the already-validated 64-char lowercase hex
hash from the global cache and rejects anything else (arbitrary hash, bare name, traversal,
uncached). Only sent images count; missing cached bytes become a text placeholder and occupy no
index. Cached bytes must still hash to that name and fit 10 MiB, so truncated/tampered entries fail.
`read_image` with a path writes this cache (the only write; source untouched), also without `crop`/`max_width`;
without them a reference re-attaches as-is (same hash, no decode/cache write), with them it
decodes/re-encodes like a path. Images are only this turn's request copy: not forwarded to a
subagent — a child sees only its own request's images; re-attach or reference by path there.

Profiles are vision-capable by default, so image parts — including references in session history —
go to the provider. `vision = false` strips image parts from every outgoing request (affected text gains a short
skipped note) while history keeps references, so switching back sends them again. Explicit `/image <path>` on a
non-vision model is refused before commit (error reported, session stays alive); leaving the default
on sends images anyway. On a recognized image rejection the request retries once without images and
continues; if that retry fails too the turn ends with `image-free retry failed`. `generate_image` (main session only, ChatGPT login)
writes a PNG.

**Upgrading from a config that omits `vision`.** Omitting `vision` used to mean
"images are refused"; it now means "vision is on". Every such profile —
including text-only ones — starts sending images (new and already in history).
Keep old behavior with `vision = false` per profile, e.g.
`[models."deepseek/deepseek-chat"] vision = false`.

## Audio input (user-selected files)

Users can attach an audio file to a prompt three ways: the web composer's `＋` attachment button → `音频` menu item (WAV/MP3,
multiple selection) sending `POST /api/sessions/{id}/prompt` with
`{"text", "audios": [{"mime", "data"}]}`, the REPL `/audio <path>` command (attaches to the next
prompt), or any caller of that prompt route. Only `.wav` (`audio/wav`) and `.mp3` (`audio/mpeg`) are
accepted; the bytes live once in a content-addressed cache at `$XDG_STATE_HOME/e-agent/audio/`.
Sessions persist only the reference (`{hash, mime, format}`, never bytes or base64); live
`UserPrompt` events and history carry the same `audios` list, and no audio read-back endpoint is
provided (the UI shows a plain count, never a player).

Limits are local conservative guards (official Responses audio
limits are a 20-minute clip, a 50 MiB inline data URL, and 64 MiB of decoded audio per request):
10 MiB per file and 20 minutes per clip, 25 MiB raw audio and 64 MiB **decoded PCM** per provider
request, and at most 4 audio attachments per prompt (an ordinary prompt may also carry up to 4
images). The decoded budget is computed from the parsed container metadata, never a fixed
24 kHz mono estimate: WAV counts the greater of its stored PCM/float bytes and 16-bit PCM at the
real sample rate/channels, and MP3 counts decoded 16-bit PCM (`samples × channels × 2`) at the frame
sample rate and highest channel count. The 64 MiB figure mirrors the provider's documented decoded
limit as a local pre-flight guard. The server re-validates everything: pure-base64 transport only,
the declared MIME must match the real container header (RIFF/WAVE plain PCM or IEEE float; MPEG
Layer I/II/III frame chain with optional ID3v1/ID3v2 tags), duration, and size; any client-supplied
hash is ignored and only server-computed references are queued. Non-empty `audios` allow an empty
`text`; `call_id`/`answers` submissions never accept audio.

Only a Responses profile with `audio = true` encodes audio: each user message's `audios` become
Responses `input_audio` parts. The ChatGPT subscription wire sends only
`{"type":"input_audio","audio_url":"data:<mime>;base64,..."}` (no `format`), while an API-key
Responses provider keeps `{"format":{"type":"audio/wav"|"audio/mpeg"}}` for user audio (the
container media type, no `sample_rate`); tool audio results are `type` + `audio_url` without
`format` on both wires. The wire reads the cached bytes itself and re-verifies the reference's
hash, MIME, container, duration, and the raw/decoded request budgets; a missing, corrupt,
unsupported, over-20-minute, or over-budget user audio reference makes that model call **fail**
with a readable error naming the reference hash (never audio bytes) — the reference stays in
session history, and the runner records the failure as a visible/persisted `Error`. A
user-submitted clip is never silently degraded to placeholder text or dropped.

**Upgrading from #136.** `audio` defaults to `false` on every profile (never inferred from a model
or provider name), so existing audio users must set `audio = true` explicitly on each Responses
profile; `audio = true` on a Chat Completions profile is a configuration error. User audio is
budgeted first; historical tool audio claims the remaining request budget newest-first, and any
such tool clip that is missing, corrupt, invalid, overlong, or over budget becomes a visible text
placeholder naming its hash and how to re-read it instead of failing the call. On a model without
audio, the request copy replaces tool audio with visible skipped placeholders (hash + MIME) while
persisted history keeps the references, so switching back restores them. Manual WAV/MP3 references
remain strict; only tool-generated audio can degrade to a placeholder.

The Chat Completions wire has no audio support and a request copy that still carries user audio
under an audio-off profile fails before a provider request is sent. A prompt with audio on an
audio-off profile is refused before anything is queued (Web `400` keeps the composer attachment;
the REPL/runner path records a durable `Error` naming the retained attachment hashes and keeps the
prompt held, not consumed). Whether the ChatGPT subscription backend accepts `input_audio` is not
verified here.

A queued audio prompt whose model is switched to a model without audio support before consumption
is not treated as accepted: the runner records one durable `Error` naming the retained attachment
hashes and holds the prompt out of history; switching back to an audio-capable model re-queues it
in FIFO order and commits the original references. Only if the session ends while it is still held
does the prompt go away — the durable error with its hashes remains in the session log.

## Video input and media tools

Users can attach one video clip to a prompt from the web composer's `＋` attachment button → `视频`
menu item or the REPL `/video <path>` command (attaches to the next prompt); callers of the prompt
route can send `{"text", "videos": [{"mime", "data"}]}`. Only MP4 (`video/mp4`), MOV
(`video/quicktime`), WebM (`video/webm`), and MKV (`video/x-matroska`) are accepted, at most 1 clip
per prompt and ≤64 MiB raw; `data` is pure base64 transport only, and the declared MIME must match
the container magic sniffed from the bytes. The server ignores any client-supplied hash, requires a
real video stream with positive dimensions and duration (cover art and audio-only files are not
videos), and stores the bytes once in a content-addressed cache at
`$XDG_STATE_HOME/e-agent/videos/`; sessions persist only `{hash, mime}` references. Live
`UserPrompt` events and history carry the same `videos` list, with no video read-back/download
endpoint, no `<video>` rendering in the web UI, and no inline preview (only a name chip and note).
Non-empty `videos` allow an empty `text`; `call_id`/`answers` submissions never accept video.

No wire has native video input and video bytes never leave the local cache: the provider request
copy only appends a numbered reading hint to each user message that carries videos. Numbers are
1-based in message order across THIS request's video attachments, are not hashes or durable ids,
stay fixed for the whole tool batch, and are recomputed on the next turn and after compaction — an
unread video is never automatically understood. A prompt carrying a video needs a vision-capable
model: Web returns `400` and keeps the composer attachment, while a queued REPL/runner prompt
records a durable `Error` naming the retained attachment hashes and is held until a vision model
is installed. The two media tools are in the ordinary and read-only sets for main sessions and
subagents alike and are gated per session by the current model: `read_video` requires `vision`
(default true), `read_audio` requires `audio = true` (Responses only, default false).

Both tools accept either a capability-checked workspace/authorized-root `path` (a regular file
≤64 MiB, same capability resolution as file reads) or `video: N` for the current request's `N`-th
video reference; arbitrary hashes and unknown arguments are rejected. Source containers accepted
by the media sniffer are MP4/MOV/M4A, WebM/MKV, WAV, MP3, and OGG; playlists, links, and images are
rejected before any decoder runs, and cover art never counts as a video stream. `read_video`
requires a real video stream and attaches up to 4 PNG frames (default 3 sampled evenly, or 1–4
`timestamps` in seconds within the duration) through the global image cache; frames are bounded to ≤1280 px per side
and ≤8 MiB, and `metadata_only: true` reports duration, dimensions, and whether an audio track
exists without extracting frames — it never analyzes audio. `read_audio` requires an audio track
and extracts one mono 16 kHz 16-bit PCM WAV segment of at most 120 seconds (default 120;
`start_secs` defaults to 0; `duration_secs` over 120 is rejected, and the segment is clamped to the
remaining duration). It reports the requested interval, actual decoded duration and known gaps,
stores the segment in the global audio cache, and never attaches frames; `metadata_only: true` probes without decoding. Both tools leave
the source untouched and validate decoder output before returning it.

Media probing/decoding (including manual video validation and tool calls) is Linux-only; on other
platforms it fails closed with a readable error. It requires `/usr/bin/bwrap`, `/usr/bin/ffmpeg`,
`/usr/bin/ffprobe`, and `/usr/bin/ldd` at those fixed paths (no PATH or config override; a missing
binary or unresolved runtime library fails the operation). Each probe/frame/audio decode runs in a
fresh `bwrap` sandbox: all namespaces unshared (including network and PID), cleared environment,
new session, die-with-parent, only the decoder binary and its `ldd`-resolved runtime libraries
mounted read-only plus fresh `/dev` and `/proc`; the input bytes are copied into a sealed memfd
mounted read-only at a fixed path, so the original path, workspace, home, and host `/tmp` are never
mounted. Decoders are restricted to the sniffed demuxer and the `file` protocol (no playlists or
network), ffmpeg runs single-threaded, and each invocation is capped at 15 s wall time, 10 s CPU,
512 MiB address space, 64 MiB file size and 64 open files; at most 4 decoders run
concurrently. Output is further bounded: 256 KiB probe output, 8 MiB PNG frames (≤1280 px per
side), and 120 s of 16 kHz mono 16-bit WAV; decoder stderr is bounded, and timeouts/errors are
returned as tool or prompt errors.

## SQLite session backend

The default backend stores sessions in `<workspace>/.e-agent/sessions.db` (override with `[session] path`, or select `backend = "jsonl"`).

## GreptimeDB session backend (experimental)

`[session] backend = "greptime"` and `conn = "host=… port=… dbname=…"` store sessions in GreptimeDB instead; the server must be running before e-agent starts.
Default features are `greptime` and `sqlite`; the `e-agent-import-jsonl` binary is built only with the `greptime` feature.

## Non-goals

- No daemon, JSONL protocol, subagent/permission/plugin/provider/auth frameworks, parallel tool
  executor, task scheduler, priorities, or concurrency pool.
- No provider/model catalog fetching, config generation, metadata caching, or context-window
  inference; TOML profiles are static local settings.
- `api_format` is one two-value enum with one adapter each, not a protocol framework: no sniffing, protocol
  catalog, third wire, or per-format auth; API-key `responses` is HTTP-only (no OAuth login/token
  refresh, never the subscription WebSocket; 401 reported, not retried).
- Model-call retries have no configuration surface: the exact Responses overload message
  (`Our servers are currently overloaded`) uses the fixed whole-request retry budget only before
  any visible delta streams, while other provider terminal errors surface without retry. The
  subscription WebSocket falls back to full HTTP only before any output; after output a failure is
  terminal and is never resent, and there is no WebSocket-specific proxy or fallback knob.
- `AGENTS.md` loading is workspace-root only: no parent/nested discovery.
- Subagents are runtime tasks, not processes: no agent-to-agent messaging beyond live parent/child
  `send_message`, no delegation past one level.
- A delegate parked on a silent background command gets one parent notice per silent stretch and
  nothing more: no cancel/pause/restart/escalation, no per-role threshold or scheduler/config knob
  (thresholds are constants), never for a `/btw` fork; evidence is continuous waiting plus a silent own
  task.
- Cancellation is a release, not a termination.
- No idle-runner GC, shell-command classifier, or forced turn ending for background waits.
- Background completion delivery has no options (no per-task subscription, priority, unread
  badge/count, inbox table/file, delivery ledger, scheduler or webhook/push). Main-session reports
  are archive/panel material; the model gets one batched notice with `read_output` pointers; restart does not
  re-report old completions (text stays readable). Subagent completions stay immediate; `detached` tasks
  never complete.
- MCP is local stdio servers only: no remote HTTP/SSE, OAuth, resources, prompts, or server restart.
- Session links have no webhooks, dedicated scheduler/process, or persisted watcher state (watcher =
  one session background task waiting for manual checks, rate-limit-aware, drops
  merged/closed). Chip state is an in-memory observation (`unknown` on failure); plain links have no
  status. Unresolved counts have no reminder loop/snooze/mute/repeat/per-link schedule/count history
  — a value is stated once per distinct displayed `(count, floor)` not yet announced.
- No stack watcher, GraphQL `stack`/`stackEntry`, per-layer DESCRIBE read, or sidebar layer expansion: one REST
  read on demand by the chip; sidebar `refs[]` carries no `layers` (its layers are ordinary PR links the
  frontend created).
- GitHub notifications: on by default (the endpoint and automatic linked-session notices) unless disabled in
  global `[github] notifications = false` or by startup `E_AGENT_GITHUB_NOTIFICATIONS=0` (restart required); no
  complete-history inbox and no restart catch-up/replay (each server startup starts a new `since` window), no
  persistent read-state store (no browser-local cutoffs and no server ledger; the cache is memory-only), no
  server persistence (items, dedupe, and pending state are lost on restart), no server-side reason/kind filtering,
  no multi-account selection, no raw `gh` output in responses, and no body/per-item reads. Automatic notices only
  wake existing linked live main sessions: no session creation/resume, no unlinked delivery, and only validated
  link metadata plus whitelisted reasons reach the model. Agent delivery does not mark GitHub read; the only
  GitHub write is the user's explicit「全部已读」`PUT /api/github/notifications` (whole account before the
  server-received click time cutoff, including undisplayed history; local replies stay `200` JSON, with
  GitHub's `205`/`202` giving confirmed vs accepted-with-`read_pending`, errors retained, no auto-resend).
  Failed reads do not advance the incremental window, and pending-retry events are not truncated (the 50-item
  page is a per-fetch bound, not a lifetime cap).
- No cross-forge link canonicalization: only GitHub PR/issue/stack URLs fold; a GitLab/plain URL
  keeps its text, so two spellings are two links.
- No generic "read the parent directory/main checkout" sandbox switch: the read-only view exists
  only for a same-repository linked worktree whose parent caller is rooted at that main checkout
  (caller root read-only, `.e-agent` masked, not a Git checkout — bare repos inside are released too);
  worktrees below `.e-agent` are hidden and outside siblings unreachable via this view (the `/tmp` bind or an
  explicit grant may reach them).
- Streaming Markdown has no incremental parser or per-token re-render: whole-bubble render on a
  bounded throttle, one DOM rewrite per frame, no raw-text tail between frames. Client-side only;
  server/TUI/REPL/tool views unchanged; no per-provider/model variant.
- The web server has no multi-user model: one token, one workspace per process.
- No generic rebinding of a workspace subdirectory under the mask: only the same-path `writable_paths`/`readable_paths` entry
  is restored (descriptor-pinned) — never an alias, child-repointable pathname bind, silent drop, or
  mode downgrade.
- Image references are request-local, not a registry: an index addresses only images in the current
  request copy (1 = last), never session-history/other
  session/model-hash/durable-cross-turn/subagent-forward. Also no perceptual/structural diff,
  per-channel tolerance/threshold knob, change list beyond one bounding box, animated/multi-frame
  comparison, EXIF/color-profile normalization, alpha compositing, automatic diff attachment, or new
  per-workspace storage — the global image cache is the only image store (validated image input and
  processed results write it; reference re-attaches never do), no prepared wire copy is persisted as
  an image entry, and the local patch estimate is not a provider `detail`/token/billing model.
- Web image input has no separate upload endpoint, no base64/bytes in session persistence, no
  client-supplied hash trust, and no image-bearing answers (`call_id`/`answers`).
- Media input is manual or explicit workspace-tool only: no native video input on any wire, no
  full-video upload (video bytes stay in the local cache; only references and extracted frames or
  audio reach a provider), no generic file upload endpoint, no Files API/`file_id` path, no
  Realtime/microphone/camera capture, no model-initiated recording or upload tool, no audio on the
  Chat Completions wire, no audio/video echo/download/playback endpoint or `<audio>`/`<video>`
  rendering in the web UI, no transcription/speech-to-text, and no general transcoding/conversion
  beyond bounded frame extraction and the fixed 16 kHz mono WAV segment. Audio capability is only
  the explicit Responses-only `audio = true` profile flag and is never inferred from a model or
  provider name; there is no verified claim that the ChatGPT subscription backend accepts
  `input_audio`. Old sessions keep loading (a missing `audios` or `videos` field is empty).
- Video references are request-local 1-based message-order numbering, not a durable id or hash: a
  number addresses only the current request's video attachments, is fixed for one tool batch, and
  is never reusable across turns or compaction. No video indexing or understanding happens without
  an explicit `read_video`/`read_audio` call.
- Windows support is narrower than Linux (see [Safety boundaries](#safety-boundaries)).
