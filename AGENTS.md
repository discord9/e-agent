# AGENTS.md

Guidance for coding agents (and humans) working on e-agent.

## What this is

e-agent is a deliberately minimal Rust coding agent: single crate, streaming
OpenAI-compatible Chat Completions plus ChatGPT Codex Responses, and a small
built-in tool set for workspace files, notes, shell/background work, goals,
and history/output receipts, plus conditional `web_search` (`web_fetch` too:
this process fetches the page by default, or DeepSeek's service does when
`[web_search] fetch_provider = "deepseek"`) and main-agent-only `delegate`. It
has a text REPL, a ratatui TUI, a headless HTTP server (`--serve` / `web`) with
a token-authenticated `/api` and a browser web UI, and session persistence over
three backends (SQLite default, JSONL, GreptimeDB). Keep it that way.

## Docs map

`README.md` is the user-facing manual (commands, config keys, API/protocol
paths, defaults, compatibility, limits). This file holds engineering rules,
invariants, and required commands. Do not put internal symbols, source
modules, CSS/DOM, or test names in README; do not copy whole sections here.

## Prime directive: do not over-design

"Over-design" is a matter of taste, so apply these objective rules instead:

1. **Working loop before abstractions.** Never add infrastructure for a
   feature that does not exist yet.
2. **One adapter, no seam.** A trait needs two real implementations to
   justify existing; hypothetical future implementations do not count.
   Currently sanctioned seams: `Model` and `Tool` only.
3. **The deletion test.** Before adding a module, layer, or trait, ask: if
   this were deleted, would its complexity reappear across many callers, or
   simply vanish? If it vanishes, do not add it.
4. **State non-goals.** Every design proposal must list what it deliberately
   does NOT do. Extend the "Non-goals" list in README.md; never silently
   shrink it.
5. **Line budget.** Production code stays small. If a change roughly doubles
   a file, shrink the behavior, not just the formatting.

Historical context: the predecessor project died from protocol crates, event
sourcing, subagent frameworks, and permission systems built before a single
working model→tool→model loop existed. Do not reintroduce these patterns
without an explicit user request.

## Reflection and evidence calibration

Pause and test the task model before acting, and repeat this check whenever a
result or user correction challenges an assumption.

1. **Model the real boundary first.** Identify the actual product, authority,
   reader/caller, and unit of independence before planning. A downstream
   bundle, report, or dashboard is not automatically a content or policy
   boundary.
2. **Explain before consequential action.** When the user's correction changes
   scope, policy, or product behavior, state the inferred rule and intended
   action before launching edits or delegations. Do not make the user infer the
   plan from tool calls.
3. **Treat examples as possible rule failures.** When the user identifies one
   bad instance, first ask whether it disproves a shared assumption or process.
   Do not patch only the named instance until that question is answered.
4. **Match evidence to the claim.** Hashes, counts, coverage, schemas, tests,
   and successful builds prove integrity properties only. They do not prove
   semantic correctness, usability, translation quality, or reader
   comprehension. Never report a stronger conclusion than the evidence earns.
5. **Verify the artifact people actually consume.** Inspect or sample the final
   reader/user-facing output and its real context, not only source rows,
   ledgers, diffs, or intermediate reports. For deliberately ambiguous content,
   check enough before and after context to preserve the intended information
   boundary without under- or over-explaining.
6. **Use scripts for deterministic propagation.** Inventorying, matching,
   first-occurrence lookup, synchronization, and validation belong in a small
   script when the rule is already known. Delegate only genuinely judgmental,
   bounded exceptions; do not ask many agents to independently rediscover one
   deterministic rule.
7. **Do not confuse activity with progress.** More agents, tables, approvals,
   and audit artifacts can amplify a wrong premise. Before expanding work, ask
   what decision the extra process will change.
8. **Do not cancel unrelated work reflexively.** Committing, reporting, or
   receiving a correction does not make compatible background work invalid.
   Cancel only when its goal or assumptions are actually wrong, or when the
   user asks to stop it.
9. **Recalibrate explicitly.** If an assumption is disproved, retract affected
   completion claims, state what evidence remains valid, and narrow the repair
   to the failed dimension. Do not hide the correction behind a larger new
   workflow.
10. **Run a pre-claim check.** Before saying done, approved, complete, safe, or
    quality-assured, ask: what exact evidence supports that adjective, what
    does it not support, and did I personally inspect the relevant result?

## Non-negotiables (current scope)

- Single crate: `src/lib.rs` core + `src/main.rs` thin frontend.
- Streaming `/chat/completions` and ChatGPT Codex `/responses`; the ChatGPT
  subscription Responses wire tries its owned WebSocket (full first request,
  then `previous_response_id` plus only new input on the same connection when
  every non-input property and the exact previous-input+assistant-output prefix
  match), while local history stays complete/append-only and HTTP (including
  fallback) still replays the full transcript. Safe full-HTTP fallback happens
  only before any output (handshake/transport/decode or rejected
  `previous_response_id`); a failure after visible output is terminal with no
  resend, a delta-free overload counts against the existing HTTP retry budget,
  and standard proxy env vars keep the subscription wire on HTTP. API-key
  `responses` is HTTP-only (plain Bearer, no OAuth refresh). Provider
  `cached_tokens` are cache-hit usage metrics, not bandwidth saved. Persisted
  reasoning is display/audit only and is never
  replayed to either provider wire — the sole exception is an explicit
  DeepSeek Chat compatibility profile (`deepseek_compat = true`), which
  replays `reasoning_content` on every historical assistant turn when the
  Chat request carries tools (and, without tools, on thinking-mode tool-call
  assistant turns). The `responses` wire is unchanged.
- Tool errors return to the model as `role:"tool"` messages; they never
  crash the agent loop.
- File tools stay cap-std capability-relative; `bash` is not sandboxed by
  default, but can be wrapped in `bwrap` via `[sandbox] enabled = true`
  (see README "Safety boundaries").
- Errors: anyhow chains displayed with `{:#}`; model-facing tool errors
  stay plain strings.
- API key files must never be committed (they are gitignored).
- Reasoning-model `reasoning_content` is persisted in the session for
  display/audit only and is never echoed back to the API by default
  (OpenAI/Kimi/Codex convention; Anthropic thinking blocks would be a
  wire-level change, not an agent-level one). The ONLY exception is an
  explicit DeepSeek Chat compatibility profile: when `deepseek_compat =
  true`, the Chat request carries non-empty `tools`, EVERY historical
  assistant message echoes its original `reasoning_content` (a missing or
  `None` value is wired as `""`, and a content-less turn keeps
  `content: ""`), independent of the `thinking` flag or whether that turn
  carries `tool_calls`; without tools, only `thinking = true` tool-call
  assistant turns echo it. DeepSeek Chat now thinks by default, so
  `thinking = true` only forces the explicit switch on while
  `reasoning_effort = "none"` is what turns thinking off. This is
  per-profile explicit opt-in, never inferred from provider/model strings,
  and the `responses` wire keeps reasoning display-only.
- In Main, archive full background reports and update the task panel at the
  next runner safe point. Do not inject reports during an active turn, between
  tool calls, or while waiting for a blocking answer. Queued user prompts go
  first. Once idle, start one automatic turn with a single batched summary
  and pointers to the full reports. Subagents keep receiving completions at
  the next model-call boundary or in a new turn when idle.
- No task scheduler, priorities, or worker/concurrency pool.
- MCP support is limited to local stdio servers, tools only. No remote
  HTTP/SSE MCP, MCP OAuth, resources/prompts, notifications, `listChanged`
  refresh, server restart, or concurrent initialization.
- Subagents (`delegate` tool) are independent `SessionRunner` tasks on the
  shared Tokio runtime, always background (no foreground mode; a legacy
  `background` argument is rejected), with isolated Agent state: fresh history and builtin
  tools only (no MCP, no nested `delegate`). The one exception is `fork: true`:
  the child starts from the parent's completed-turn prefix on the parent's
  current model and reconnects the parent's MCP servers in its own workspace
  (the parent root unless the caller passes a different `workspace`, which then
  runs the child's tools/MCP elsewhere), and it still cannot delegate further
  or ask the user questions. Its tool array is the subagent set, not the
  parent's: a same-workspace fork of a main session that exposed
  `generate_image` omits that main-only tool schema (there is no disabled
  placeholder), so neither the tool array nor the provider prefix is promised
  to be byte-identical — a prefix that matches can reuse the parent's prompt
  cache, and that is all. They share the parent's unbounded running-task
  registry so nested background bash stays visible. No
  arbitrary agent-to-agent messaging (only direct live parent/child `send_message`) or worker/concurrency pool. Process-level isolation
  (subagents as subprocesses) is the planned evolution but not implemented.

## Commands

```sh
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
cargo build
```

All four must pass before a change is considered done.

Some tests run real sandboxed `bash` under `bwrap`: Linux acceptance needs a
working `bwrap` (other platforms skip visibly by name); CI probes `bwrap --unshare-all --ro-bind / / true` first.

## Doc invariants moved out of README

- Sandbox same-path grants: `openat2(RESOLVE_NO_SYMLINKS)` + descriptor bind (`--ro-bind-fd`/`--bind-fd`), one bind per destination; aliases fail closed; pinned/alias mounts share one target-depth order.
- Fork `.git` guard lasts the whole session life (resume/own compaction too) for zero-copy and copy-based layouts, from stored session rows, not the compaction-bounded head.
- Zero-copy fork compaction clamps the retained tail to the inherited boundary.
- Streaming Markdown: raw accumulation (`acc.assistantText`) is the source of truth; whole-bubble `renderMarkdown` on a bounded throttle, one DOM rewrite per frame, no incremental parser.
- Session link status is manual only: no startup, add-time, periodic, or retry fetches. Default GET reads last-known memory; only explicit `refresh=1` or POST watch checks GitHub. Watch state is process-local.
- GitHub notifications: one account-level shared incremental read (`GET /notifications?all=true&since=…&per_page=50`) serves `POST /api/github/notifications` and the independent watcher; `since` starts at server startup, successful windows overlap with `(id, updated_at)` dedupe, pagination is on-demand, and failed reads do not advance the window. A visible bell page drives `POST`; the watcher spawns no `gh` while disabled or without a live main session with a normalized PR/issue link, and exits with the server. Agent delivery is primary: match at delivery time against CURRENT live main-session links, send one batched `[自动检测 · 非用户消息]` Notice through the existing background Notice safe point (busy waits, unlinked ignored, nothing created/resumed), deliver an already-read item once per new version, do not deliver the same version twice, and do not mark GitHub read. The bell holds the same increment's latest unread entries only (delivered unread items viewable; red dot only for undelivered+unread, after initial matching, including failed deliveries awaiting retry); no full-history inbox and no restart replay guarantee. The only GitHub write is the user's explicit authenticated「全部已读」`PUT /api/github/notifications`: whole-account mark-read before the cutoff (including undisplayed history); `205` confirmed success vs `202` accepted-not-confirmed (`read_pending`), errors retained, and no local read-state store. Responses include `items[].delivered`, optional `items[].delivery_pending`, and `read_pending`. Delivery carries only validated link metadata + whitelisted reasons — not titles, bodies, or `raw`; CI still requires a canonical same-repo PR URL. Shutdown, thread merges, and external read-state changes are not synchronized in real time.
- History keyset cursor `(event_time, workspace_id, session_id, seq)` + query digest; byte-budgeted pages can carry `next_cursor` with fewer than `limit`.
- Image indices are per-request (1 = last) over the current slice via validated cache hashes; never durable or reusable across turns, no subagent forwarding, decode bounded from header (12000 px/side, 16000000 total). Cache writes come only from explicit image input or a processed result (read_image path original/processed, web upload, extracted frames, diff image), never reference re-attach or a model-supplied path/hash.
- Codex subscription image prep: the original cache entry is never modified/replaced; images fitting Original limits (≤6000 px/side, ≤10000 32px patches) pass byte-for-byte with sniffed/declared MIME, over-limit images are proportionally downscaled (never enlarged) and re-encoded (PNG/JPEG/WebP keep format, GIF/other PNG), and unsupported decode keeps original bytes/MIME; a prepared derivative lives only in a bounded in-memory cache (not persisted, may recompute after eviction), identical request assembly is stable, and references/indexing stay on the original hash/MIME; API-key Responses and Chat Completions send original bytes. Local patch estimate `ceil(w/32)*ceil(h/32)` at prepared dimensions is only a local auto-compaction/retained-boundary budget (provider-reported usage unchanged; no `detail` field, not provider tokenization/billing). The retained-tail image budget is soft (64k local estimate, or window/4 for configured windows below 256k; moves the boundary later only, never cuts a tool batch or drops the current user prompt; a protected over-budget tail still compacts; history/content/references stay untouched).
- Audio: capability is only an explicit Responses-profile `audio = true` (default false; Chat Completions rejects it; never inferred from model/provider names). Manual user WAV/MP3 stays strict (bad/overlong/over-budget user audio fails the model call, never a placeholder); ChatGPT subscription `input_audio` is `type` + `audio_url` only, API-key Responses keeps `format` for user audio, and tool audio never carries `format` on either wire. User audio is budgeted first; historical tool audio claims the remaining request budget newest-first and unsendable clips become visible hash placeholders; non-audio models placeholder-strip tool audio in request copies only (history keeps references).
- Video/media tools: manual video only (MP4/MOV/WebM/MKV, at most 1 per prompt, ≤64 MiB, content-addressed local cache, `{hash, mime}` refs only, no full video on the wire, no native video input); video references are request-local 1-based message-order numbers (not hashes), fixed for a tool batch and never durable or reusable across turns/compaction; `read_video` (requires vision) and `read_audio` (requires audio) follow each session's own model flags for main and subagents and return bounded frames/WAV through the global caches; decoding is Linux-only via fixed `/usr/bin/bwrap`, `/usr/bin/ffmpeg`, `/usr/bin/ffprobe`, `/usr/bin/ldd`, sealed memfd input, unshared bwrap namespaces, and bounded outputs/time/CPU/memory; no voice capture, generic upload, transcription, or general transcoding.

## Session event semantics (main agent == subagent)

Every session — main or subagent — must observe the SAME event-production
contract, and there is exactly one fanout path per session: the runner's
`Shared::emit_agent` (see `src/runner.rs`). `Agent::emit` only invokes the
session's single `event_handler` closure, which the runner installs as
`Shared::emit_agent`; there is no separate observer list on `Agent`. The TUI,
the web SSE layer, and attached subagent views all observe the same events
through `Shared`'s broadcast channel.

- `Shared::emit` appends the event to the session's shared `log` AND
  broadcasts it to every live subscriber. ToolCall / ToolResult /
  AssistantText / Usage / UserPrompt / errors all go through this path.
- A session with no live subscriber still records every event in its `log` —
  the log is the source of truth for late attach / snapshot replay
  (`SessionHandle::attach` atomically clones the log and subscribes).
- The ONLY intentional asymmetry: while a compaction is streaming,
  `emit_agent` sends AssistantDelta / ReasoningDelta to the broadcast
  channel only (`emit_transient`) — they are never appended to the log.
  After the compaction entry is durably committed, the complete projection is
  emitted as a single event, so background compaction never paints partial
  deltas over a session's visible scrollback.
- A failed turn emits its error as an event too; a session must never fail
  silently into an empty log.

## Steering transport: main agent and subagent

Every session supports the same steering operations through its concrete
`SessionHandle` command channel: queue a prompt, request compaction, or cancel
the in-flight turn. Main-agent and subagent frontends use this same transport.
Queued prompts are transient UI state; `UserPrompt` is emitted and persisted
only when the runner consumes the prompt. Do not add a second steering path.

## Images: delegate to the `seer` role

The main model and most subagents run text-only models. When the user
references an image (a path, an attachment, "look at this screenshot") or
asks anything that requires seeing an image, do NOT say you cannot see it
and do NOT pass the image into your own context: delegate to a `seer`
subagent instead.

- Use the `delegate` tool with the absolute `workspace` as the first argument, `role: "seer"`, and a task that names the
  image path (or says the image is attached) and the user's exact question.
- The seer runs on a vision-capable model, calls `read_image` itself, and
  returns a text description you can relay verbatim.
- For follow-up questions about the same image, `resume` the same seer
  session (`resume: "<sub-...>"`) so it keeps its context.
