//! Log miner: e-agent session JSONL → replay corpus (test support).
//!
//! The detectors are measured against real traffic instead of only the
//! synthetic scenarios: this walks a session file, cuts it into turns, and
//! writes one corpus line per turn in the format [`super::replay`] already
//! consumes:
//!
//! ```json
//! {"id": "<session>@<lines>", "label": "unclear", "variant": "none",
//!  "note": "…", "file": "…", "seq_start": 12, "seq_end": 30,
//!  "calls": [{"name": "bash", "args": {"command": "sleep 5"}, "result": "…"}],
//!  "reasoning": ["…"]}
//! ```
//!
//! **Nothing from a real log is labelled.** `label` is always `unclear` and
//! `variant` always `none`, and no `expect` block is written, so the replay
//! reports every turn's detector hits, score curve and final score without
//! scoring it: which reminders are TRUE positives is a human judgement, and
//! this file deliberately does not guess it. The summary counts the turns
//! whose score reached [`super::NOTICE_AT`] and how many reminders the harness
//! would commit.
//!
//! ## What a turn is
//!
//! A turn starts at a `Message::User` entry and runs to the next one. Only a
//! real user prompt starts a turn: `Notice` and `BackgroundCompletion`
//! entries are user-SHAPED in the provider request but persisted as their own
//! variants, so they never split a turn. `Compaction` entries (whose
//! `retained` tail repeats earlier messages) are skipped, so no turn is
//! counted twice.
//!
//! ## What the detectors see
//!
//! The corpus is built to reproduce what [`super::PollWatch`] was actually
//! fed, not what is merely present in the file:
//!
//! - A call's `result` is the committed `Message::Tool` content, matched by
//!   `call_id`, falling back to the oldest call still awaiting a result. It is
//!   never replaced by the arguments: detector B asks whether two calls came
//!   back with the same answer and detector F asks whether three calls failed
//!   the same way, so a substituted "result" would answer the wrong question.
//! - Each call also carries its event reference: `round` (the round of the
//!   turn it ran in) and `args_sha256` (the digest of its canonical
//!   arguments), so an episode can be audited back to the call it came from.
//! - A result too long to record is NOT pasted as a clipped blob: the call is
//!   cited by its digest instead (`"result_sha256"` plus `"result_chars"`, with
//!   `"result": null`). That is faithful — the harness reconstructs a marker
//!   that is longer than [`super::NEAR_RESULT_BYTES`] from the digest, so two
//!   calls with the same full result still compare equal and two different
//!   ones still differ, which is the only thing any detector asks of a long
//!   result.
//! - The result's `is_error` flag rides along as `"error": true` (detector F
//!   only sees failures; a corpus that omits the flag makes F unmeasurable).
//! - A `synthetic` result (interrupted-turn placeholder) is dropped: the live
//!   loop repairs history with it and never observes it.
//! - A result the shipped `get_background_tasks` snapshot guard answered is
//!   dropped for the same reason ([`crate::agent::POLL_GUARD_ERROR`],
//!   [`crate::agent::POLL_GUARD_TERMINATION_NOTICE`], the legacy sentinel).
//! - A call with no result after it (turn aborted) is dropped: `observe` runs
//!   after the result exists, so emitting it with `"result": null` would feed
//!   the harness's argument fallback and invent an answer the tool never
//!   gave. The run prints how many calls were dropped for this reason.
//! - `completion` is set on the first call of the round that follows a
//!   `BackgroundCompletion` entry, which is where the live loop calls
//!   `background_completed()`.
//! - `background_started` cannot be read directly (`ToolOutput` is never
//!   persisted); it is inferred at BATCH level from the
//!   [`crate::agent::BACKGROUND_REMINDER`] notice the loop applies after a
//!   batch that started background work. Only the calls of THAT round are
//!   marked — never the whole turn: an earlier round's `sleep`/poll was not
//!   progress and must keep counting as waiting.
//! - Reasoning is credited only to rounds that issued tool calls — a message
//!   with none ends the turn and the live loop checks that before calling
//!   `reasoning()`, so feeding it would fire on the closing message.
//!
//! ## Known extraction limits (reported on the summary line)
//!
//! The corpus format aligns `reasoning[i]` with `calls[i]`, one message per
//! round. A round that issued N>1 calls therefore repeats its reasoning N
//! times, which can over-count detector E's consecutive-message streak on
//! batched rounds (`batched_rounds` in each episode's note). Turns, calls and
//! results are exact; E's streak length on a batched round is an upper bound.
//! Whether a message had NO reasoning is exact (`""`), because an absent
//! reasoning field and an empty one both reset the streak.
//!
//! ## Opt-in
//!
//! Reading the user's real session store is never part of a normal test run:
//! [`mine_real_sessions_when_opted_in`] is `#[ignore]`d, so `cargo test` only
//! compiles this file (and runs its synthetic fixtures). Run it explicitly over
//! this machine's sessions when you want the measurement — the summary prints
//! to stdout, the corpus goes to `$POLL_MINE_OUT` or
//! `.e-agent/corpus/real.jsonl`:
//!
//! ```sh
//! cargo test --lib poll_score::mine -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::agent::{
    BACKGROUND_REMINDER, Message, POLL_GUARD_ERROR, POLL_GUARD_SENTINEL,
    POLL_GUARD_TERMINATION_NOTICE, SessionEntry,
};

use super::replay;

/// Where the miner writes real-traffic episodes when `$POLL_MINE_OUT` is
/// unset. Untracked scratch: the corpus is a measurement input, not source.
const REAL_CORPUS: &str = ".e-agent/corpus/real.jsonl";

/// Results up to this many CHARACTERS are recorded verbatim. A longer one is
/// cited by its digest instead of being cut: a clipped blob reports something
/// the tool never returned, while the digest keeps result equality exact. The
/// harness rebuilds a marker longer than [`super::NEAR_RESULT_BYTES`] from it,
/// so detector B stays on its exact-digest branch (where it already is for any
/// result this long).
const MAX_RESULT_CHARS: usize = 600;

/// One finished tool call, reduced to what the corpus format carries.
struct MinedCall {
    /// The provider call id, used to pair the call with its result.
    id: String,
    /// The round of its turn the call ran in (1-based), so an episode can be
    /// audited back to the event it came from.
    round: usize,
    name: String,
    args: Value,
    result: Option<String>,
    /// The tool call FAILED (`is_error` on the committed `Message::Tool`).
    /// Detector F only ever sees failures, so the corpus must say which.
    error: bool,
    completion: bool,
    background_started: bool,
    /// The shipped poll guard answered this call. The call is still written:
    /// the replay must model it as one decay + a `None` window slot + an A/B
    /// truncation, exactly like the runner.
    guard_answered: bool,
    /// False when the call is a synthetic placeholder or never got a result;
    /// such a call is not written.
    keep: bool,
}

/// One turn's worth of traffic, plus how much was dropped on the way.
#[derive(Default)]
struct MinedTurn {
    /// 1-based line numbers of the turn's first and last entries.
    seq_start: usize,
    seq_end: usize,
    calls: Vec<MinedCall>,
    /// Index in `calls` where the CURRENT round's batch starts: the
    /// background reminder the loop writes after a batch belongs to that batch
    /// only.
    batch_start: usize,
    /// Aligned with `calls` by index (see the module docs).
    reasoning: Vec<String>,
    rounds: usize,
    /// Rounds that issued more than one call.
    batched_rounds: usize,
    /// `BACKGROUND_REMINDER` batches where at least one call could not be
    /// identified as a launch from its own arguments/result. The episode is
    /// still usable, but its `background_started` flags are an approximation.
    uncertain_background_batches: usize,
    /// Assistant messages that carried reasoning text.
    reasoning_messages: usize,
    completions: usize,
    synthetic: usize,
    guard_answered: usize,
    unanswered: usize,
}

impl MinedTurn {
    /// Drop what the detectors never saw, keeping `reasoning` aligned.
    fn finish(mut self) -> Option<Self> {
        let mut kept = Vec::with_capacity(self.calls.len());
        let mut reasoning = Vec::with_capacity(self.reasoning.len());
        for (index, call) in std::mem::take(&mut self.calls).into_iter().enumerate() {
            // Synthetic and guard-answered calls were already counted when
            // their result arrived; only a call that never got a result at all
            // is unanswered.
            if !call.keep {
                continue;
            }
            if call.result.is_none() {
                self.unanswered += 1;
                continue;
            }
            kept.push(call);
            reasoning.push(std::mem::take(&mut self.reasoning[index]));
        }
        self.calls = kept;
        self.reasoning = reasoning;
        // A turn that ran a tool round is part of the population even when
        // every one of its calls was unobservable; a turn that only chatted
        // ran no round and is not an episode.
        (!self.calls.is_empty() || self.rounds > 0).then_some(self)
    }

    /// The corpus line for this turn. Fields the harness does not know
    /// (`id`, `file`, `seq_start`, `seq_end`, `note`) are ignored by its
    /// `Deserialize` and exist for the audit trail.
    fn to_json(&self, session: &str, file: &str) -> Value {
        let lines = if self.seq_start == self.seq_end {
            self.seq_start.to_string()
        } else {
            format!("{}-{}", self.seq_start, self.seq_end)
        };
        let note = format!(
            "{file}:{lines}; {} round(s), {} batched; {} reasoning message(s); \
             {} completion(s); dropped {} synthetic, {} unanswered call(s); \
             kept {} guard-answered slot(s); {} mixed/uncertain background batch(es)",
            self.rounds,
            self.batched_rounds,
            self.reasoning_messages,
            self.completions,
            self.synthetic,
            self.unanswered,
            self.guard_answered,
            self.uncertain_background_batches,
        );
        let calls: Vec<Value> = self
            .calls
            .iter()
            .map(|call| {
                // The recorded text, never a substitute: `null` when the
                // session holds no result at all, and when the result is too
                // long to record (see the digest reference below).
                let recorded = call.result.as_deref();
                let shown = recorded.filter(|text| text.chars().count() <= MAX_RESULT_CHARS);
                let digest = recorded.filter(|_| shown.is_none()).map(|text| {
                    (
                        crate::agent::image_sha256(text.as_bytes()),
                        text.chars().count(),
                    )
                });
                let mut call_json = json!({
                    "round": call.round,
                    "name": call.name,
                    "args": call.args,
                    // The call's event reference: a notice/audit can name the
                    // arguments without quoting them.
                    "args_sha256": crate::agent::image_sha256(
                        super::canonicalize_arguments(&call.args).as_bytes()
                    ),
                    "result": shown.map_or(Value::Null, |text| Value::String(text.to_owned())),
                    "error": call.error,
                });
                let object = call_json.as_object_mut().expect("json! built an object");
                if call.completion {
                    object.insert("completion".to_owned(), Value::Bool(true));
                }
                if call.background_started {
                    object.insert("background_started".to_owned(), Value::Bool(true));
                }
                if call.guard_answered {
                    object.insert("guard_answered".to_owned(), Value::Bool(true));
                }
                if let Some((sha256, chars)) = digest {
                    // Too long to paste: reference the event by digest and
                    // length instead of a clipped blob.
                    object.insert("result_sha256".to_owned(), Value::String(sha256));
                    object.insert("result_chars".to_owned(), Value::from(chars));
                }
                call_json
            })
            .collect();
        json!({
            "id": format!("{session}@{lines}"),
            "label": "unclear",
            "variant": "none",
            "note": note,
            "file": file,
            "seq_start": self.seq_start,
            "seq_end": self.seq_end,
            "calls": calls,
            "reasoning": self.reasoning,
        })
    }
}

/// Mine one session file's text. `bad` counts lines that are not a
/// `SessionEntry` (a newer/older format, or a torn write); they are skipped
/// instead of aborting the measurement.
fn mine_session(text: &str) -> (Vec<MinedTurn>, usize) {
    let mut turns = Vec::new();
    let mut current: Option<MinedTurn> = None;
    let mut bad = 0;
    // A completion injected between rounds is consumed by the next round's
    // first call: `background_completed()` runs at the model-call boundary.
    let mut pending_completion = false;
    for (index, line) in text.lines().enumerate() {
        let line_no = index + 1;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<SessionEntry>(line) else {
            bad += 1;
            continue;
        };
        match entry {
            SessionEntry::Message {
                message: Message::User { .. },
            } => {
                turns.extend(current.take().and_then(MinedTurn::finish));
                current = Some(MinedTurn {
                    seq_start: line_no,
                    seq_end: line_no,
                    ..MinedTurn::default()
                });
            }
            SessionEntry::Message {
                message: Message::Assistant(assistant),
            } => {
                let Some(turn) = current.as_mut() else {
                    continue;
                };
                turn.seq_end = line_no;
                // A message with no tool calls ends the turn, and the live
                // loop returns before the detectors see its reasoning.
                if assistant.tool_calls.is_empty() {
                    continue;
                }
                turn.rounds += 1;
                if assistant.tool_calls.len() > 1 {
                    turn.batched_rounds += 1;
                }
                // This round's batch starts here: the reminder the loop writes
                // after it belongs to these calls only.
                turn.batch_start = turn.calls.len();
                let round = turn.rounds;
                let reasoning = assistant.reasoning.clone().unwrap_or_default();
                if assistant.reasoning.is_some() {
                    turn.reasoning_messages += 1;
                }
                for (position, call) in assistant.tool_calls.iter().enumerate() {
                    turn.calls.push(MinedCall {
                        id: call.id.clone(),
                        round,
                        name: call.name.clone(),
                        // A malformed argument string is kept verbatim as a
                        // JSON string, so two identical malformed calls still
                        // compare equal, exactly as `PollWatch` compares them.
                        args: serde_json::from_str::<Value>(&call.arguments)
                            .unwrap_or_else(|_| Value::String(call.arguments.clone())),
                        result: None,
                        error: false,
                        completion: position == 0 && std::mem::take(&mut pending_completion),
                        background_started: false,
                        guard_answered: false,
                        keep: true,
                    });
                    turn.reasoning.push(reasoning.clone());
                }
            }
            SessionEntry::Message {
                message:
                    Message::Tool {
                        call_id,
                        content,
                        is_error,
                        synthetic,
                        ..
                    },
            } => {
                let Some(turn) = current.as_mut() else {
                    continue;
                };
                turn.seq_end = line_no;
                let unmatched = |turn: &MinedTurn| {
                    turn.calls
                        .iter()
                        .position(|call| call.result.is_none() && call.keep)
                };
                let by_id = turn
                    .calls
                    .iter()
                    .position(|call| call.result.is_none() && call.id == call_id);
                // A repair may have rewritten the id, so fall back to the
                // oldest call still awaiting a result.
                let Some(call_index) = by_id.or_else(|| unmatched(turn)) else {
                    continue;
                };
                if synthetic {
                    turn.synthetic += 1;
                    turn.calls[call_index].keep = false;
                    continue;
                }
                if is_error && guard_answered(&content) {
                    turn.guard_answered += 1;
                    // Keep it: the guard result is a real committed result
                    // (decay + None slot + A/B truncation), not a dropped call.
                    turn.calls[call_index].guard_answered = true;
                    turn.calls[call_index].error = is_error;
                    turn.calls[call_index].result = Some(content);
                    continue;
                }
                turn.calls[call_index].error = is_error;
                turn.calls[call_index].result = Some(content);
            }
            SessionEntry::Notice { text } => {
                let Some(turn) = current.as_mut() else {
                    continue;
                };
                turn.seq_end = line_no;
                // Batch-level `ToolOutput::background_started`, the only trace
                // the loop leaves: the reminder is applied after a batch that
                // launched background work. Only THAT round's calls are
                // marked — an earlier round's `sleep`/poll was not progress
                // and must keep counting as waiting.
                if text == BACKGROUND_REMINDER {
                    let batch = turn.batch_start.min(turn.calls.len());
                    let mut saw_launch = false;
                    let mut saw_other = false;
                    for call in &mut turn.calls[batch..] {
                        if is_background_launch(call) {
                            call.background_started = true;
                            saw_launch = true;
                        } else {
                            saw_other = true;
                        }
                    }
                    if saw_other || !saw_launch {
                        turn.uncertain_background_batches += 1;
                    }
                }
            }
            SessionEntry::BackgroundCompletion { .. } => {
                pending_completion = true;
                if let Some(turn) = current.as_mut() {
                    turn.seq_end = line_no;
                    turn.completions += 1;
                }
            }
            // Compaction (repeats earlier messages), goals, errors, forks: no
            // tool call and no reasoning of their own.
            _ => {}
        }
    }
    turns.extend(current.take().and_then(MinedTurn::finish));
    (turns, bad)
}

/// A successful, non-detached bash launch: `background: true`, or the strict
/// `started background task <id>:` receipt. Only `bash` can produce that
/// receipt; a read whose text merely CONTAINS the phrase is not a launch. A
/// detached command returns the receipt too, but the live tool reports
/// `background_started = false` for it (`src/tools/bash.rs:273-289`), so it is
/// excluded here as well.
fn is_background_launch(call: &MinedCall) -> bool {
    if call.error || call.name != "bash" {
        return false;
    }
    if call
        .args
        .get("detached")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    let background = call
        .args
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    background || call.result.as_deref().is_some_and(started_task_receipt)
}

/// The bash background receipt, anchored to its exact prefix and numeric id:
/// `started background task 12: label`. Substring matches are deliberately
/// rejected.
fn started_task_receipt(result: &str) -> bool {
    result
        .strip_prefix("started background task ")
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(id, _)| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

/// True when the shipped snapshot guard already answered this result, so the
/// detectors never observed it. Mirrors the live agent's `poll_guard_fired`.
fn guard_answered(content: &str) -> bool {
    content.contains(POLL_GUARD_ERROR)
        || content.contains(POLL_GUARD_TERMINATION_NOTICE)
        || content.ends_with(POLL_GUARD_SENTINEL)
}

/// Every `.jsonl` session file under `root` (sidecars excluded: the JSONL
/// backend keeps `*.background.jsonl` / `*.meta.jsonl` next to each session).
fn session_files(root: &Path) -> Vec<PathBuf> {
    if root.is_file() {
        return vec![root.to_path_buf()];
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            name.ends_with(".jsonl")
                && !name.ends_with(".background.jsonl")
                && !name.ends_with(".meta.jsonl")
        })
        .collect();
    files.sort();
    files
}

/// The session roots to mine: `$POLL_SESSIONS` (colon-separated, files or
/// directories) when set, else `~/.e-agent/sessions` and the workspace's own
/// `.e-agent/sessions`.
fn session_roots() -> Vec<PathBuf> {
    if let Some(roots) = std::env::var_os("POLL_SESSIONS") {
        return std::env::split_paths(&roots).collect();
    }
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".e-agent/sessions"));
    }
    roots.push(PathBuf::from(".e-agent/sessions"));
    roots
}

/// The tally the measurement prints, kept out of the test body so the numbers
/// and the written corpus cannot disagree (hits, final score, threshold).
#[derive(Default)]
struct Tally {
    sessions: usize,
    bad_lines: usize,
    turns: usize,
    turns_with_three_calls: usize,
    turns_with_reasoning: usize,
    calls: usize,
    batched_rounds: usize,
    /// Reminder batches whose launch calls could not all be identified.
    uncertain_background_batches: usize,
    /// Emitted calls that carry a recorded result, and emitted calls that do
    /// not (`"result": null` — never a substitute).
    with_result: usize,
    without_result: usize,
    /// Emitted calls whose result was too long to record: cited by digest.
    elided_results: usize,
    /// Emitted calls the tool reported as errors (`"error": true`).
    error_calls: usize,
    /// Calls dropped because the detectors never observed them, by reason.
    dropped: (usize, usize, usize),
    /// Detector hits per signal across the replayed turns, from the harness.
    hits: std::collections::BTreeMap<&'static str, usize>,
    /// Turns with at least one hit, turns whose FINAL score reached
    /// `NOTICE_AT`, and reminders the harness would commit.
    turns_with_hits: usize,
    over_threshold: usize,
    reminders: usize,
    silent: usize,
    /// Sum of the final scores, for the mean.
    total_score: i64,
}

impl Tally {
    fn print(&self, written: Option<(&Path, usize)>) {
        println!("log miner over real sessions");
        println!(
            "  sessions read: {} ({} unparsable line(s) skipped)",
            self.sessions, self.bad_lines
        );
        println!("  turns: {}", self.turns);
        println!(
            "  turns with >=3 consecutive tool calls: {}",
            self.turns_with_three_calls
        );
        println!(
            "  turns carrying reasoning: {} / {}",
            self.turns_with_reasoning, self.turns
        );
        println!(
            "  kept tool calls: {} ({} batched round(s))",
            self.calls, self.batched_rounds
        );
        println!(
            "  calls with a recorded result: {} ({} without); {} longer than {MAX_RESULT_CHARS} chars, cited by sha256",
            self.with_result, self.without_result, self.elided_results
        );
        println!(
            "  calls that failed (\"error\": true): {}",
            self.error_calls
        );
        println!(
            "  mixed/uncertain background batches: {} (background_started only on identifiable calls)",
            self.uncertain_background_batches
        );
        println!(
            "  dropped calls: {} synthetic, {} unanswered; kept {} guard-answered slot(s)",
            self.dropped.0, self.dropped.2, self.dropped.1
        );
        let hits: Vec<String> = self
            .hits
            .iter()
            .map(|(detector, count)| format!("{detector}={count}"))
            .collect();
        println!(
            "  detector hits: {}",
            if hits.is_empty() {
                "none".to_owned()
            } else {
                hits.join(" ")
            }
        );
        println!(
            "  turns with a hit: {} / {}; turns whose final score reached NOTICE_AT: {}; reminders: {}; silent: {}",
            self.turns_with_hits, self.turns, self.over_threshold, self.reminders, self.silent
        );
        println!(
            "  mean final score: {:.2}",
            if self.turns == 0 {
                0.0
            } else {
                self.total_score as f64 / self.turns as f64
            }
        );
        if let Some((path, bytes)) = written {
            println!("  wrote {} ({bytes} bytes)", path.display());
        }
    }
}

/// Mine the readable sessions, write the corpus, print the measurement.
///
/// This is the "CLI": the summary is a `--nocapture` line, the corpus is a
/// file the replay harness already reads. With no readable session file it
/// skips instead of failing — host isolation is not a test failure — and
/// `POLL_SESSIONS` points it at sessions the default roots miss.
#[test]
#[ignore = "opt-in: reads the user's real session store; run with --ignored"]
fn mine_real_sessions_when_opted_in() {
    let roots = session_roots();
    let files: Vec<PathBuf> = roots.iter().flat_map(|root| session_files(root)).collect();
    if files.is_empty() {
        println!(
            "no readable session file under {roots:?}: log mining skipped (set POLL_SESSIONS)"
        );
        return;
    }
    let out = std::env::var_os("POLL_MINE_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(REAL_CORPUS));
    let mut tally = Tally::default();
    let mut corpus = String::new();
    for file in &files {
        let Ok(text) = std::fs::read_to_string(file) else {
            println!("  unreadable, skipped: {}", file.display());
            continue;
        };
        tally.sessions += 1;
        let session = file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("session");
        let (turns, bad) = mine_session(&text);
        tally.bad_lines += bad;
        for turn in &turns {
            tally.turns += 1;
            tally.calls += turn.calls.len();
            tally.batched_rounds += turn.batched_rounds;
            tally.uncertain_background_batches += turn.uncertain_background_batches;
            for call in &turn.calls {
                match &call.result {
                    Some(text) => {
                        tally.with_result += 1;
                        if text.chars().count() > MAX_RESULT_CHARS {
                            tally.elided_results += 1;
                        }
                    }
                    None => tally.without_result += 1,
                }
                if call.error {
                    tally.error_calls += 1;
                }
            }
            tally.dropped.0 += turn.synthetic;
            tally.dropped.1 += turn.guard_answered;
            tally.dropped.2 += turn.unanswered;
            if turn.calls.len() >= 3 {
                tally.turns_with_three_calls += 1;
            }
            if turn.reasoning_messages > 0 {
                tally.turns_with_reasoning += 1;
            }
            corpus.push_str(
                &turn
                    .to_json(session, &file.display().to_string())
                    .to_string(),
            );
            corpus.push('\n');
        }
    }
    // Count hits, final scores and reminders by replaying the WRITTEN text, so
    // the printed numbers are exactly what the corpus file produces.
    for replayed in replay::replays(&corpus) {
        tally.total_score += i64::from(replayed.final_score);
        if !replayed.hits.is_empty() {
            tally.turns_with_hits += 1;
        }
        for signal in replayed.hits {
            *tally.hits.entry(signal).or_default() += 1;
        }
        if replayed.final_score >= super::NOTICE_AT {
            tally.over_threshold += 1;
        }
        if replayed.reminder {
            tally.reminders += 1;
        } else {
            tally.silent += 1;
        }
    }
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).expect("create corpus directory");
    }
    std::fs::write(&out, &corpus).expect("write corpus");
    tally.print(Some((&out, corpus.len())));
}

#[cfg(test)]
mod extraction_tests {
    use super::*;
    use crate::agent::{AssistantMessage, ToolCall};

    /// A user prompt entry.
    fn prompt(text: &str) -> SessionEntry {
        SessionEntry::Message {
            message: Message::User {
                content: text.to_owned(),
                images: Vec::new(),
                audios: Vec::new(),
                videos: Vec::new(),
            },
        }
    }

    /// An assistant round: its reasoning and its tool calls.
    fn round(reasoning: Option<&str>, calls: &[(&str, &str)]) -> SessionEntry {
        SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: calls
                    .iter()
                    .enumerate()
                    .map(|(index, (name, arguments))| ToolCall {
                        id: format!("call_{index}"),
                        name: (*name).to_owned(),
                        arguments: (*arguments).to_owned(),
                    })
                    .collect(),
                reasoning: reasoning.map(str::to_owned),
            }),
        }
    }

    /// A committed tool result for `call_n` of its round.
    fn result(call: &str, name: &str, content: &str, is_error: bool) -> SessionEntry {
        SessionEntry::Message {
            message: Message::Tool {
                call_id: call.to_owned(),
                name: name.to_owned(),
                content: content.to_owned(),
                images: Vec::new(),
                is_error,
                synthetic: false,
                audios: Vec::new(),
            },
        }
    }

    /// The JSONL text the agent itself would write for these entries, so the
    /// test exercises the real on-disk format, not a hand-rolled imitation.
    fn session_text(entries: &[SessionEntry]) -> String {
        entries
            .iter()
            .map(|entry| serde_json::to_string(entry).expect("serialize entry"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// One realistic session: a control turn plus one turn per detector, one
    /// unobservable turn, and the dropped-call bookkeeping.
    fn fixture() -> String {
        // Sized for the whole fixture: one entry per line of a real session.
        let mut entries = Vec::with_capacity(48);

        // Turn 1 — real work, with the batch-level background reminder the
        // loop applies after a batch that started background work.
        entries.push(prompt("build it"));
        entries.push(round(
            None,
            &[
                ("write_file", r#"{"path":"a.rs","content":"x"}"#),
                ("bash", r#"{"command":"cargo build 2>&1"}"#),
            ],
        ));
        entries.push(result("call_0", "write_file", "wrote a.rs", false));
        entries.push(result("call_1", "bash", "Compiling", false));
        entries.push(SessionEntry::Notice {
            text: BACKGROUND_REMINDER.to_owned(),
        });

        // Turn 2 — detector A: the same poll, byte-identical result, with a
        // background completion injected between the two rounds.
        entries.push(prompt("poll it"));
        entries.push(round(None, &[("get_background_tasks", "{}")]));
        entries.push(result(
            "call_0",
            "get_background_tasks",
            "#1: build (bash)",
            false,
        ));
        entries.push(SessionEntry::BackgroundCompletion {
            archived_only: false,
            id: 1,
            output: "build ok".to_owned(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        });
        entries.push(round(None, &[("get_background_tasks", "{}")]));
        entries.push(result(
            "call_0",
            "get_background_tasks",
            "#1: build (bash)",
            false,
        ));

        // Turn 3 — detector C: two sleeps that differ by their number.
        entries.push(prompt("wait a bit"));
        entries.push(round(None, &[("bash", r#"{"command":"sleep 5"}"#)]));
        entries.push(result("call_0", "bash", "", false));
        entries.push(round(None, &[("bash", r#"{"command":"sleep 10"}"#)]));
        entries.push(result("call_0", "bash", "", false));

        // Turn 4 — detector D: three do-nothing commands.
        entries.push(prompt("look around"));
        entries.push(round(None, &[("bash", r#"{"command":"echo hi"}"#)]));
        entries.push(result("call_0", "bash", "hi", false));
        entries.push(round(None, &[("bash", r#"{"command":"date"}"#)]));
        entries.push(result("call_0", "bash", "Mon Nov 24", false));
        entries.push(round(None, &[("bash", r#"{"command":"pwd"}"#)]));
        entries.push(result("call_0", "bash", "/w", false));

        // Turn 5 — detector B: three calls of the same digit-normalised shape
        // whose terse results echo the counter.
        entries.push(prompt("wait for it"));
        for counter in 1..=3 {
            entries.push(round(
                None,
                &[("bash", &format!(r#"{{"command":"echo wait{counter}"}}"#))],
            ));
            entries.push(result("call_0", "bash", &format!("wait{counter}"), false));
        }

        // Turn 6 — detector E: two consecutive messages narrating a wait,
        // separated by nothing but a poll and a sleep.
        entries.push(prompt("is it done"));
        entries.push(round(
            Some("I'll start it and then wait; waiting is cheap."),
            &[("get_background_tasks", "{}")],
        ));
        entries.push(result(
            "call_0",
            "get_background_tasks",
            "#1: build (bash)",
            false,
        ));
        entries.push(round(
            Some("still waiting. I will wait for the completion."),
            &[("bash", r#"{"command":"sleep 5"}"#)],
        ));
        entries.push(result("call_0", "bash", "", false));

        // Turn 7 — no call the detectors ever observed: a synthetic
        // interrupted placeholder, a guard-answered poll, and an unanswered
        // call.
        entries.push(prompt("try again"));
        entries.push(round(
            None,
            &[
                ("bash", r#"{"command":"sleep 1"}"#),
                ("get_background_tasks", "{}"),
                ("bash", r#"{"command":"ls"}"#),
            ],
        ));
        entries.push(SessionEntry::Message {
            message: Message::Tool {
                call_id: "call_0".to_owned(),
                name: "bash".to_owned(),
                content: "[turn interrupted before a tool result was produced]".to_owned(),
                images: Vec::new(),
                is_error: true,
                synthetic: true,
                audios: Vec::new(),
            },
        });
        entries.push(result(
            "call_1",
            "get_background_tasks",
            POLL_GUARD_ERROR,
            true,
        ));

        session_text(&entries)
    }

    #[test]
    fn mines_the_session_format_into_a_replay_corpus() {
        let text = fixture();
        let (turns, bad) = mine_session(&text);
        assert_eq!(bad, 0, "every fixture line is a SessionEntry");
        assert_eq!(turns.len(), 7, "one episode per turn that ran a tool round");

        // Turn 1: the reminder names no identifiable launch, so no call
        // inherits the flag and the mixed batch is reported as uncertain.
        assert_eq!(turns[0].calls.len(), 2);
        assert!(!turns[0].calls.iter().any(|call| call.background_started));
        assert_eq!(turns[0].uncertain_background_batches, 1);
        assert_eq!(turns[0].reasoning_messages, 0);

        // Turn 2: the completion is consumed by the round after it.
        assert!(!turns[1].calls[0].completion);
        assert!(
            turns[1].calls[1].completion,
            "round 2 follows the completion"
        );
        assert_eq!(turns[1].completions, 1);

        // Turn 7: the guard answer is kept as a real result (decay + None
        // slot + A/B truncation); only the synthetic and unanswered calls are
        // dropped.
        let guarded = &turns[6];
        assert_eq!(guarded.calls.len(), 1, "the guard answer is written");
        assert!(guarded.calls[0].guard_answered);
        assert_eq!(
            (
                guarded.synthetic,
                guarded.guard_answered,
                guarded.unanswered
            ),
            (1, 1, 1)
        );

        // Reasoning is credited only to rounds that ran tools, and stays
        // aligned with `calls`.
        assert_eq!(turns[5].reasoning.len(), turns[5].calls.len());
        assert!(turns[5].reasoning[0].contains("wait"));
        assert!(!turns[0].reasoning.iter().any(|text| !text.is_empty()));

        // Every line is unscored and carries its provenance.
        let corpus: Vec<Value> = turns
            .iter()
            .map(|turn| turn.to_json("fixture", "fixture.jsonl"))
            .collect();
        for episode in &corpus {
            assert_eq!(episode["label"], "unclear");
            assert_eq!(episode["variant"], "none");
            assert_eq!(episode["file"], "fixture.jsonl");
            let start = episode["seq_start"].as_u64().expect("seq_start");
            let end = episode["seq_end"].as_u64().expect("seq_end");
            assert!(start >= 1 && end >= start, "{start}..{end}");
        }
        assert_eq!(
            corpus[6]["calls"][0]["guard_answered"],
            Value::Bool(true),
            "the guard answer keeps its marker in the corpus"
        );

        // The replay this corpus feeds must show one firing per detector on
        // the matching turn, and silence elsewhere.
        let corpus_text: String = corpus
            .iter()
            .map(|episode| format!("{episode}\n"))
            .collect();
        let hits: Vec<Vec<&str>> = replay::replays(&corpus_text)
            .into_iter()
            .map(|replayed| replayed.hits)
            .collect();
        assert_eq!(
            hits,
            vec![
                vec![],
                vec!["A"],
                vec!["C"],
                vec!["D"],
                // `echo waitN` is a no-op too, so B and D both hit here.
                vec!["B", "D"],
                vec!["E"],
                vec![],
            ],
            "detector hits per turn; the score of a single hit stays below NOTICE_AT"
        );
    }

    /// The reminder belongs to the round it follows: an earlier round's wait
    /// made no progress and must keep counting as waiting.
    #[test]
    fn a_background_reminder_marks_only_the_round_it_follows() {
        let entries = vec![
            prompt("build it"),
            // Round 1: a blocking wait — not progress for the detectors.
            round(None, &[("bash", r#"{"command":"sleep 30"}"#)]),
            result("call_0", "bash", "ok", false),
            // Round 2: a background launch; the loop then writes one reminder.
            round(
                None,
                &[("bash", r#"{"command":"cargo build","background":true}"#)],
            ),
            result(
                "call_0",
                "bash",
                "started background task 1: cargo build",
                false,
            ),
            SessionEntry::Notice {
                text: BACKGROUND_REMINDER.to_owned(),
            },
        ];

        let (turns, bad) = mine_session(&session_text(&entries));
        assert_eq!(bad, 0, "every fixture line is a SessionEntry");
        assert_eq!(turns.len(), 1);
        let calls = &turns[0].calls;
        assert_eq!(calls.len(), 2);
        assert!(
            !calls[0].background_started,
            "an earlier round's sleep is still a wait, not progress"
        );
        assert!(
            calls[1].background_started,
            "the launching round is the one the reminder belongs to"
        );
        assert_eq!(
            turns[0].uncertain_background_batches, 0,
            "a single identifiable launch is not uncertain"
        );
        // The event reference: round index per call.
        assert_eq!((calls[0].round, calls[1].round), (1, 2));
    }

    /// A mixed batch marks only the call that itself launched background work;
    /// the read beside it stays a normal observation and the batch is flagged
    /// as uncertain.
    #[test]
    fn a_mixed_background_batch_marks_only_the_launch() {
        let entries = vec![
            prompt("build and read"),
            round(
                None,
                &[
                    ("bash", r#"{"command":"cargo build","background":true}"#),
                    ("read_file", r#"{"path":"a.txt"}"#),
                ],
            ),
            result(
                "call_0",
                "bash",
                "started background task 1: cargo build",
                false,
            ),
            result(
                "call_1",
                "read_file",
                "let note = \"started background task 7: this is source text\";",
                false,
            ),
            SessionEntry::Notice {
                text: BACKGROUND_REMINDER.to_owned(),
            },
        ];

        let (turns, bad) = mine_session(&session_text(&entries));
        assert_eq!(bad, 0, "every fixture line is a SessionEntry");
        assert_eq!(turns.len(), 1);
        let calls = &turns[0].calls;
        assert_eq!(calls.len(), 2);
        assert!(calls[0].background_started, "the launch is identifiable");
        assert!(
            !calls[1].background_started,
            "a read whose TEXT contains the receipt phrase did not launch anything"
        );
        assert_eq!(turns[0].uncertain_background_batches, 1);
    }

    /// Detached and failed bash calls are not launches even when their result
    /// text contains the receipt phrase.
    #[test]
    fn a_detached_or_failed_receipt_is_not_a_launch() {
        let detached = vec![
            prompt("detach it"),
            round(
                None,
                &[(
                    "bash",
                    r#"{"command":"sleep 9","background":true,"detached":true}"#,
                )],
            ),
            result(
                "call_0",
                "bash",
                "started background task 1: sleep 9",
                false,
            ),
            SessionEntry::Notice {
                text: BACKGROUND_REMINDER.to_owned(),
            },
        ];
        let (turns, bad) = mine_session(&session_text(&detached));
        assert_eq!(bad, 0);
        assert!(
            !turns[0].calls[0].background_started,
            "detached is not a launch"
        );
        assert_eq!(turns[0].uncertain_background_batches, 1);

        let failed = vec![
            prompt("fail it"),
            round(None, &[("bash", r#"{"command":"make","background":true}"#)]),
            result(
                "call_0",
                "bash",
                "started background task 2: boot failed",
                true,
            ),
            SessionEntry::Notice {
                text: BACKGROUND_REMINDER.to_owned(),
            },
        ];
        let (turns, bad) = mine_session(&session_text(&failed));
        assert_eq!(bad, 0);
        assert!(
            !turns[0].calls[0].background_started,
            "an error is not a launch"
        );
        assert_eq!(turns[0].uncertain_background_batches, 1);
    }

    /// A result too long to record is cited by digest, never pasted as a
    /// clipped blob; one that fits is recorded verbatim.
    #[test]
    fn a_long_result_is_referenced_by_digest_not_clipped() {
        let long = format!("{}THE-END", "a".repeat(MAX_RESULT_CHARS + 50));
        let entries = vec![
            prompt("read it"),
            round(None, &[("bash", r#"{"command":"cat big.log"}"#)]),
            result("call_0", "bash", &long, false),
            round(None, &[("bash", r#"{"command":"cat small.log"}"#)]),
            result("call_0", "bash", "small", false),
        ];

        let (turns, bad) = mine_session(&session_text(&entries));
        assert_eq!(bad, 0);
        let episode = turns[0].to_json("fixture", "fixture.jsonl");
        let calls = episode["calls"].as_array().expect("calls");
        // The long result: a reference, not an excerpt.
        assert_eq!(calls[0]["result"], Value::Null);
        assert_eq!(
            calls[0]["result_sha256"],
            Value::String(crate::agent::image_sha256(long.as_bytes()))
        );
        assert_eq!(
            calls[0]["result_chars"],
            Value::from(long.chars().count() as u64)
        );
        assert!(
            !calls[0].to_string().contains("aaaa"),
            "no clipped blob: {}",
            calls[0]
        );
        // The short one fits: recorded as it was.
        assert_eq!(calls[1]["result"], Value::String("small".to_owned()));
        assert_eq!(calls[1]["result_sha256"], Value::Null);
        // Both carry their event reference (round + argument digest).
        assert_eq!(calls[0]["round"], Value::from(1));
        assert_eq!(calls[1]["round"], Value::from(2));
        assert_eq!(
            calls[0]["args_sha256"],
            Value::String(crate::agent::image_sha256(
                super::super::canonicalize_arguments(&calls[0]["args"]).as_bytes()
            ))
        );
    }
}
