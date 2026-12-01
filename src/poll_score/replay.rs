//! Corpus replay harness for the wait-thrash detectors (test support).
//!
//! An episode is one turn's worth of traffic:
//!
//! ```json
//! {"id": "p-counter-echo", "label": "positive", "variant": "B", "note": "…",
//!  "reasoning": ["…per round…"],
//!  "calls": [{"name": "bash", "args": {"command": "echo wait1"}, "result": "wait1"}]}
//! ```
//!
//! Every field is optional and unknown fields are ignored, so a corpus written
//! by someone else still loads. `id` defaults to the episode's position;
//! `label` (`positive` | `negative` | `unclear`) and `variant` (`A`…`G` or
//! `none`) are the human annotation shown in the table, and `expect` is what
//! the score curve and reminder are checked against.
//!
//! The replay walks an episode exactly like the runner's turn loop
//! (`SessionRunner::run`) does: one [`PollWatch::start_turn`] at the top, then
//! per round the injected background completion
//! ([`PollWatch::background_completed`], from `"completion": true` on that
//! call), the round's reasoning ([`PollWatch::reasoning`], aligned with `calls`
//! by index), and the round's finished tool calls ([`PollWatch::note_result`]
//! for the progress decay, then [`PollWatch::observe`], with
//! `"background_started": true` forwarding
//! [`crate::agent::ToolOutput::background_started`]). A guard-answered call
//! (`"guard_answered": true`) is one decay + a `None` window slot + an A/B
//! truncation, never an observe and never dropped. A call without `result`
//! returns its own canonical arguments, so identical calls return identical
//! text and different calls different text — what a poll-like tool does — and a
//! call whose result was too long to record carries `"result_sha256"` instead
//! (see [`digest_result`]).
//!
//! Every row reports the signal HITS (which detector hit on which call, and
//! its points), the cumulative score after each call, the final score, and
//! whether the score crossed [`NOTICE_AT`] and produced a reminder. An episode
//! may carry an `"expect"` block — `{"scores": [...], "reminder": true}` — and
//! is then scored against it; without one it is reported but not scored. That
//! is the "score curve + whether a reminder is sent" expectation: the four
//! canonical cases are `S1`–`S4` in `scenarios.json`, and `p-window-repeat`
//! pins detector G's non-adjacent repeat.
//!
//! Point the loader at a real-log corpus without touching code:
//!
//! ```sh
//! POLL_CORPUS=.e-agent/corpus/episodes.jsonl \
//!   cargo test --lib poll_score::replay -- --nocapture
//! ```
//!
//! Both a JSON array and JSON lines are accepted; unparsable lines are counted
//! and reported, never fatal.

use serde::Deserialize;
use serde_json::Value;

use super::*;

/// The shipped synthetic corpus, compiled in so the replay needs no cwd.
const SCENARIOS: &str = include_str!("scenarios.json");
/// Adversarial probes whose correct answer is a judgement call. Reported by
/// the summary table, never scored: this file is where "is the rule right?"
/// is asked, and it is deliberately allowed to disagree with the detectors.
const PROBES: &str = include_str!("probes.json");

/// One episode of traffic.
#[derive(Debug, Default, Deserialize)]
struct Episode {
    /// Optional short name for the table; defaults to `#<position>`.
    #[serde(default)]
    id: String,
    /// The human ground-truth annotation: `positive` (this IS a wait-thrash
    /// turn) | `negative` (it is not; `negative-but-similar` is accepted) |
    /// `unclear`. Reported, never the verdict: the verdict is `expect`.
    #[serde(default)]
    label: String,
    /// The detector the episode was written for: `A`, `B`, `C`, `D`, `E`,
    /// `F` or `none`. Reported, never the verdict.
    #[serde(default)]
    variant: String,
    /// Human explanation of the shape.
    #[serde(default)]
    note: String,
    /// Finished tool calls, in order.
    #[serde(default)]
    calls: Vec<EpisodeCall>,
    /// Reasoning of the round that issued `calls[i]`, aligned by index.
    #[serde(default)]
    reasoning: Vec<String>,
    /// The expected score curve and reminder, when this episode is scored.
    #[serde(default)]
    expect: Option<Expect>,
}

/// What a scored episode must produce: the cumulative score after every call
/// (aligned with `calls`) and whether the turn sends its one reminder.
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
struct Expect {
    #[serde(default)]
    scores: Vec<i32>,
    #[serde(default)]
    reminder: bool,
}

/// One tool call of an episode.
#[derive(Debug, Default, Deserialize)]
struct EpisodeCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: Value,
    /// The result text; defaults to the call's canonical arguments.
    #[serde(default)]
    result: Option<String>,
    /// The digest of a result too long to record in the corpus (the miner
    /// writes this instead of a clipped excerpt).
    #[serde(default)]
    result_sha256: Option<String>,
    /// A background completion is injected at the model-call boundary right
    /// before this call runs.
    #[serde(default)]
    completion: bool,
    /// [`crate::agent::ToolOutput::background_started`] for this call.
    #[serde(default)]
    background_started: bool,
    /// The call FAILED (a `Result::Err` in the live path). Detector F only sees
    /// failures, so a corpus that wants F must say which calls failed.
    #[serde(default)]
    error: bool,
    /// The shipped poll guard answered this call. It is still a real committed
    /// result: the replay decays the score, pushes a `None` window slot, and
    /// truncates A/B, exactly like the runner's `note_guard_result`.
    #[serde(default)]
    guard_answered: bool,
}

/// One detector hit inside a replayed turn.
#[derive(Clone, Debug)]
struct Hit {
    /// `A`…`G`.
    signal: &'static str,
    /// The call index (reasoning is credited to the call it precedes).
    call: usize,
    /// The points this signal adds.
    points: i32,
    /// The turn's score after this step.
    score: i32,
}

/// What one replayed episode did: the score composition and its outcome.
#[derive(Default)]
struct Replayed {
    /// Detector hits in order, with their points.
    hits: Vec<Hit>,
    /// Cumulative score after each call, aligned with the episode's `calls`.
    scores: Vec<i32>,
    /// The signal that pushed the score over [`NOTICE_AT`], and its call.
    reminder: Option<(&'static str, usize)>,
    /// Reminders the runner would commit (the latch caps this at one).
    reminders: usize,
    /// The score after the last call.
    final_score: i32,
}

impl Replayed {
    /// Record one observe/reasoning step: every hit of that step is read from
    /// the watch (a step can hit two signals), and `notice` is the one the
    /// runner would deliver, if any.
    fn record(&mut self, watch: &PollWatch, call: usize, notice: Option<Notice>) {
        // The decay has already been applied by `note_result`; inside one
        // observe/reasoning step the score only moves by the hits, so the
        // intermediate scores can be reconstructed exactly.
        let mut running = watch.score()
            - watch
                .hits()
                .iter()
                .map(|signal| signal_points(*signal))
                .sum::<i32>();
        for signal in watch.hits() {
            let points = signal_points(*signal);
            running += points;
            self.hits.push(Hit {
                signal: detector_name(*signal),
                call,
                points,
                score: running,
            });
        }
        if let Some(notice) = notice {
            self.reminders += 1;
            self.reminder.get_or_insert((detector_name(notice), call));
        }
    }
}

/// Replay one episode through the detectors, round by round, exactly as the
/// live agent loop drives them.
fn replay(episode: &Episode) -> Replayed {
    let mut watch = PollWatch::default();
    let mut replayed = Replayed::default();
    // A true turn starts the detectors' per-turn counters and the score.
    watch.start_turn();
    for (index, call) in episode.calls.iter().enumerate() {
        // `inject_pending_background` runs at the top of every round.
        if call.completion {
            watch.background_completed();
        }
        // Then the round's reasoning (one assistant message) ...
        if let Some(reasoning) = episode.reasoning.get(index) {
            let notice = watch.reasoning(Some(reasoning));
            replayed.record(&watch, index, notice);
        }
        // ... then its finished tool calls: the result first decays the score
        // (a changed result is progress), then the call is observed.
        let arguments = call.args.to_string();
        let result = match (&call.result, &call.result_sha256) {
            (Some(result), _) => result.clone(),
            (None, Some(sha256)) => digest_result(sha256),
            (None, None) => canonicalize_arguments(&call.args),
        };
        // `bash background: true` always starts a background task in the live
        // path, so the launch flag is inferred when a corpus only records the
        // argument.
        // The success condition gates the WHOLE inference: a corpus flag or an
        // error body containing the launch phrase must not mark a failed call.
        // `detached: true` is successful but reports background_started=false
        // in the live tool, so it is excluded too.
        let detached = call
            .args
            .get("detached")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let started = !call.error
            && !detached
            && (call.background_started
                || (call.name == "bash"
                    && call
                        .args
                        .get("background")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)));
        if call.guard_answered {
            // Guard answer: one decay + a None slot + A/B truncation. It is
            // neither dropped nor fed to observe, matching the runner.
            watch.note_guard_result(&result);
        } else {
            let notice =
                watch.note_tool_result(&call.name, &arguments, &result, started, call.error);
            replayed.record(&watch, index, notice);
        }
        replayed.scores.push(watch.score());
        replayed.final_score = watch.score();
    }
    // Reasoning past the last call is a round that called no tool: the turn
    // ends there, so the counters exist for it but nothing follows.
    for reasoning in episode.reasoning.iter().skip(episode.calls.len()) {
        let notice = watch.reasoning(Some(reasoning));
        replayed.record(&watch, episode.calls.len(), notice);
    }
    replayed
}

/// The points a signal adds to the score.
fn signal_points(signal: Notice) -> i32 {
    match signal {
        Notice::Repeat => REPEAT_POINTS,
        Notice::Shape => SHAPE_POINTS,
        Notice::Sleep => SLEEP_POINTS,
        Notice::Noop => NOOP_POINTS,
        Notice::WaitTalk => WAIT_TALK_POINTS,
        Notice::SameError => SAME_ERROR_POINTS,
        Notice::Window => WINDOW_POINTS,
        Notice::Turn => TURN_POINTS,
    }
}

/// The result stand-in for a call whose text was too long to record: a digest
/// reference, deliberately longer than [`NEAR_RESULT_BYTES`] so detector B
/// keeps comparing digests exactly (its branch for any result this long) and
/// so nothing pretends to be an excerpt of the text. Two calls with the same
/// full result produce the same marker; two different results never do.
fn digest_result(sha256: &str) -> String {
    format!(
        "result text elided from the corpus (sha256 {sha256}); it is identified by this digest, \
         so an identical result compares equal and a different one does not"
    )
}

/// The letters used in the corpus for each detector.
fn detector_name(notice: Notice) -> &'static str {
    match notice {
        Notice::Repeat => "A",
        Notice::Shape => "B",
        Notice::Sleep => "C",
        Notice::Noop => "D",
        Notice::WaitTalk => "E",
        Notice::SameError => "F",
        Notice::Window => "G",
        Notice::Turn => "H",
    }
}

/// The detector a `variant` field names, or `"-"` for `none`/unknown.
fn variant_name(variant: &str) -> &str {
    match variant {
        "A" | "B" | "C" | "D" | "E" | "F" | "G" | "H" => variant,
        _ => "-",
    }
}

/// Per-corpus tallies plus the findings the table cannot show in one row.
#[derive(Default)]
struct Summary {
    /// Episodes carrying an `expect` block: checked against it.
    scored: usize,
    scored_pass: usize,
    /// Episodes without one: reported only.
    unscored: usize,
    /// Detector hits per signal across the corpus, to prove coverage.
    hits_by_signal: std::collections::BTreeMap<&'static str, usize>,
    /// Reminders the corpus produces (one per crossing turn).
    reminders: usize,
    failures: Vec<String>,
    /// Unscored episodes that produced a reminder anyway: `probes.json`'s
    /// findings about the RULES (they may be right or wrong).
    findings: Vec<String>,
}

impl Summary {
    /// Replay one episode, print its row, and tally it.
    fn add(&mut self, position: usize, episode: &Episode) {
        let id = if episode.id.is_empty() {
            format!("#{position}")
        } else {
            episode.id.clone()
        };
        let replayed = replay(episode);
        for hit in &replayed.hits {
            *self.hits_by_signal.entry(hit.signal).or_default() += 1;
        }
        self.reminders += replayed.reminders;
        let hits = if replayed.hits.is_empty() {
            "-".to_owned()
        } else {
            replayed
                .hits
                .iter()
                .map(|hit| format!("{}@{}(+{})", hit.signal, hit.call, hit.points))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let reminder = replayed
            .reminder
            .map(|(signal, call)| format!("{signal}@{call}"))
            .unwrap_or_else(|| "-".to_owned());
        let curve = format!(
            "[{}]",
            replayed
                .scores
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        );
        let over = replayed.final_score >= NOTICE_AT;
        let verdict = match &episode.expect {
            Some(expect) => {
                self.scored += 1;
                let mut problems = Vec::new();
                if replayed.scores != expect.scores {
                    problems.push(format!(
                        "score curve want {:?} got {:?}",
                        expect.scores, replayed.scores
                    ));
                }
                let wanted = usize::from(expect.reminder);
                if replayed.reminders != wanted {
                    problems.push(format!(
                        "reminder want {wanted} got {} ({})",
                        replayed.reminders, reminder
                    ));
                }
                if problems.is_empty() {
                    self.scored_pass += 1;
                    "PASS"
                } else {
                    self.failures
                        .push(format!("{id}: {} ({})", problems.join("; "), episode.note));
                    "FAIL"
                }
            }
            None => {
                self.unscored += 1;
                if replayed.reminders > 0 {
                    self.findings.push(format!(
                        "{id}: unscored episode sent {reminder} (score {}, curve {curve}; {})",
                        replayed.final_score, episode.note
                    ));
                }
                "SKIP"
            }
        };
        println!(
            "{id:<30} {label:<9} {variant:<4} {hits:<22} {curve:<12} {score:<5} over={over:<3} reminder={reminder:<8} {verdict}",
            label = episode.label,
            variant = variant_name(&episode.variant),
            score = replayed.final_score,
        );
        if !replayed.hits.is_empty() {
            let composition = replayed
                .hits
                .iter()
                .map(|hit| format!("{} +{} -> {}", hit.signal, hit.points, hit.score))
                .collect::<Vec<_>>()
                .join("; ");
            println!("  score: {composition}");
        }
    }

    /// The headline counts plus every finding behind the PASS/FAIL column.
    fn finish(&self, source: &str) {
        let hits: Vec<String> = self
            .hits_by_signal
            .iter()
            .map(|(signal, count)| format!("{signal}={count}"))
            .collect();
        println!(
            "\n{source}: scored {}/{}, reminders {}, hits {}, unscored {}, failures {}, unscored findings {}",
            self.scored_pass,
            self.scored,
            self.reminders,
            if hits.is_empty() {
                "none".to_owned()
            } else {
                hits.join(" ")
            },
            self.unscored,
            self.failures.len(),
            self.findings.len(),
        );
        for failure in &self.failures {
            println!("  FAIL {failure}");
        }
        for finding in &self.findings {
            println!("  FINDING {finding}");
        }
    }
}

/// Replay a whole corpus and print the table.
fn report(source: &str, episodes: &[Episode]) -> Summary {
    println!(
        "\n{:<30} {:<9} {:<4} {:<22} {:<12} {:<5} {:<8} {:<17} result",
        "scenario", "label", "var", "hits", "curve", "score", "over", "reminder"
    );
    let calls: usize = episodes.iter().map(|episode| episode.calls.len()).sum();
    let missing = episodes
        .iter()
        .flat_map(|episode| &episode.calls)
        .filter(|call| call.result.is_none() && call.result_sha256.is_none())
        .count();
    if missing > 0 {
        println!(
            "note: {missing} of {calls} call(s) carry neither \"result\" nor \"result_sha256\"; \
             their canonical arguments are fed instead, so detector B's \"same answer\" test cannot \
             be verified from this corpus"
        );
    }
    let mut summary = Summary::default();
    for (position, episode) in episodes.iter().enumerate() {
        summary.add(position, episode);
    }
    summary.finish(source);
    summary
}

/// One replayed turn, reduced to what the log miner tallies.
pub(super) struct ReplaySummary {
    pub hits: Vec<&'static str>,
    pub final_score: i32,
    pub reminder: bool,
}

/// Replay a whole corpus without printing: the log miner reports its tallies
/// from this, so the numbers it prints come from the same driver this harness
/// uses.
pub(super) fn replays(text: &str) -> Vec<ReplaySummary> {
    let (episodes, skipped) = parse_corpus(text);
    assert_eq!(
        skipped, 0,
        "{skipped} unparsable line(s) in the mined corpus"
    );
    episodes
        .iter()
        .map(|episode| {
            let replayed = replay(episode);
            ReplaySummary {
                hits: replayed.hits.iter().map(|hit| hit.signal).collect(),
                final_score: replayed.final_score,
                reminder: replayed.reminders > 0,
            }
        })
        .collect()
}

/// Parse a corpus: a JSON array, or one JSON object per line. Unparsable lines
/// are counted instead of aborting, so a foreign corpus cannot break the run.
fn parse_corpus(text: &str) -> (Vec<Episode>, usize) {
    if let Ok(episodes) = serde_json::from_str::<Vec<Episode>>(text) {
        return (episodes, 0);
    }
    let mut episodes = Vec::new();
    let mut skipped = 0;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Episode>(line) {
            Ok(episode) => episodes.push(episode),
            Err(_) => skipped += 1,
        }
    }
    (episodes, skipped)
}

/// The summary table over BOTH corpus files: `scenarios.json` (scored by its
/// `expect` blocks) and `probes.json` (reported, unscored).
///
/// A scored episode fails when its score curve or its reminder differs from the
/// `expect` block. The four canonical cases `S1`–`S4` pin the contract: below
/// the threshold, crossing it, the once-per-turn latch, and progress decay.
/// Unscored probes never fail the run — they keep the judgement calls visible
/// (`FINDING` lines) instead of quietly fitting the rules.
#[test]
fn scored_scenarios_match_their_score_curves_and_reminders() {
    let mut failures = Vec::new();
    let mut scored = 0;
    let mut hits_by_signal: std::collections::BTreeMap<&'static str, usize> = Default::default();
    for (source, text) in [("scenarios.json", SCENARIOS), ("probes.json", PROBES)] {
        let (episodes, skipped) = parse_corpus(text);
        assert_eq!(skipped, 0, "{source} must parse completely");
        let summary = report(source, &episodes);
        failures.extend(summary.failures);
        scored += summary.scored;
        for (signal, count) in summary.hits_by_signal {
            *hits_by_signal.entry(signal).or_default() += count;
        }
    }
    println!(
        "\nBOTH FILES: {scored} scored scenario(s), {} failure(s)",
        failures.len()
    );

    // The four canonical score cases exist and are scored.
    let (episodes, _) = parse_corpus(SCENARIOS);
    for id in ["S1", "S2", "S3", "S4"] {
        let episode = episodes
            .iter()
            .find(|episode| episode.id == id)
            .unwrap_or_else(|| panic!("{id} is missing from scenarios.json"));
        assert!(episode.expect.is_some(), "{id} must carry an expectation");
    }
    assert!(scored >= 4, "{scored} scored scenario(s)");

    // The corpus still exercises every detector, even when a single hit is
    // deliberately below the notice threshold.
    for signal in ["A", "B", "C", "D", "E", "F"] {
        assert!(
            hits_by_signal.get(signal).copied().unwrap_or(0) > 0,
            "no scenario hits detector {signal}: {hits_by_signal:?}"
        );
    }
    assert!(
        failures.is_empty(),
        "{} scenario(s) failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Point the same replay at another corpus (e.g. real traffic) without
/// touching code:
///
/// ```sh
/// POLL_CORPUS=.e-agent/corpus/episodes.jsonl \
///   cargo test --lib poll_score::replay -- --nocapture
/// ```
///
/// Unset, unreadable, or empty corpora skip instead of failing: this is a
/// debugging entry point, not a gate.
#[test]
fn corpus_from_env_replays_a_file_on_disk() {
    let Some(path) = std::env::var_os("POLL_CORPUS") else {
        println!("POLL_CORPUS is unset: external corpus replay skipped");
        return;
    };
    let path = std::path::PathBuf::from(path);
    let Ok(text) = std::fs::read_to_string(&path) else {
        println!(
            "POLL_CORPUS={} is unreadable: replay skipped",
            path.display()
        );
        return;
    };
    let (episodes, skipped) = parse_corpus(&text);
    println!(
        "replaying {} episode(s) from {} ({skipped} unparsable line(s) skipped)",
        episodes.len(),
        path.display()
    );
    let summary = report(&path.display().to_string(), &episodes);
    assert!(
        summary.failures.is_empty(),
        "{} episode(s) in {} failed:\n{}",
        summary.failures.len(),
        path.display(),
        summary.failures.join("\n")
    );
}

/// The real-traffic corpus the log miner writes
/// (`cargo test --lib poll_score::mine -- --ignored --nocapture`). Untracked scratch, so
/// its presence is machine state, never a checked-in fixture.
const REAL_CORPUS: &str = ".e-agent/corpus/real.jsonl";

/// Replay the mined real-traffic corpus when this machine has one, and skip
/// when it does not: `POLL_CORPUS` overrides the default path (same variable
/// the test above uses), so a corpus elsewhere is one env var away.
///
/// Every episode the miner writes is labelled `unclear` with no `expect`
/// block, so this scores nothing and cannot fail on a judgement call — it
/// prints each real turn's detector hits, score curve and final score (with
/// the file and line range in each row), which is the input to the human
/// audit.
#[test]
fn real_corpus_replays_when_present() {
    let path = std::env::var_os("POLL_CORPUS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(REAL_CORPUS));
    if !path.exists() {
        println!(
            "{} does not exist: real-traffic replay skipped",
            path.display()
        );
        return;
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        println!("{} is unreadable: replay skipped", path.display());
        return;
    };
    let (episodes, skipped) = parse_corpus(&text);
    assert_eq!(
        skipped,
        0,
        "{skipped} unparsable line(s) in {}",
        path.display()
    );
    println!(
        "replaying {} real turn(s) from {} (all `unclear`: no verdicts)",
        episodes.len(),
        path.display()
    );
    let summary = report(&path.display().to_string(), &episodes);
    assert!(
        summary.failures.is_empty(),
        "{} turn(s) in {} failed:\n{}",
        summary.failures.len(),
        path.display(),
        summary.failures.join("\n")
    );
}

/// The real turn detector G exists for: one call repeated with byte-identical
/// results at NON-adjacent positions, interleaved with other calls, so neither
/// A (adjacency) nor B (same-shape run) can see it. The episode must cross
/// `NOTICE_AT` and produce a reminder; G must appear among its hits.
///
/// The corpus is host-side (`POLL_CORPUS` or the documented absolute path),
/// so this skips when it is not mounted — host isolation is not a test
/// failure, the same convention as [`real_corpus_replays_when_present`].
#[test]
fn the_sparse_repeat_real_episode_must_remind_when_present() {
    // The documented host-side path, NOT `POLL_CORPUS`: that variable may
    // point at any corpus, and this test is specific to one episode. Absent
    // file or absent episode skips, so other corpora never fail here.
    let path = std::path::PathBuf::from("/home/discord9/e-agent/exp/corpus/episodes2k.jsonl");
    let Ok(text) = std::fs::read_to_string(&path) else {
        println!(
            "{} is not readable: window-repeat episode replay skipped",
            path.display()
        );
        return;
    };
    let (episodes, skipped) = parse_corpus(&text);
    if skipped > 0 {
        println!(
            "{skipped} unparsable line(s) in {}: window-repeat episode replay skipped",
            path.display()
        );
        return;
    }
    let Some(episode) = episodes
        .iter()
        .find(|episode| episode.id == "sub-20260809-132732-a5am@1")
    else {
        println!(
            "sub-20260809-132732-a5am@1 is missing from {}: window-repeat episode replay skipped",
            path.display()
        );
        return;
    };
    let replayed = replay(episode);
    assert!(
        replayed.hits.iter().any(|hit| hit.signal == "H"),
        "H must see the whole-turn repeats G's 12-call window cannot: hits {:?}, curve {:?}",
        replayed.hits,
        replayed.scores
    );
    // This is the sparse loop H exists for: the same call returns once every
    // few dozen calls. It must cross NOTICE_AT and produce a reminder; that is
    // the host-side acceptance this episode was kept for.
    assert!(
        replayed.reminder.is_some(),
        "the sparse repeats must cross NOTICE_AT: final score {}, hits {:?}",
        replayed.final_score,
        replayed.hits
    );
}

/// A guard-answered call is a real committed result: one decay, a `None`
/// window slot, and an A/B truncation — never dropped (which would let the
/// third read cross) and never a normal observe.
#[test]
fn a_guard_answer_decays_and_occupies_a_slot() {
    let episode: Episode = serde_json::from_value(serde_json::json!({
        "id": "guard",
        "calls": [
            {"name": "read_file", "args": {"path": "a.rs"}, "result": "same"},
            {"name": "read_file", "args": {"path": "a.rs"}, "result": "same"},
            {
                "name": "get_background_tasks",
                "args": {},
                "result": "guard reminder",
                "error": true,
                "guard_answered": true
            },
            {"name": "read_file", "args": {"path": "a.rs"}, "result": "same"}
        ]
    }))
    .expect("guard episode parses");
    let replayed = replay(&episode);
    assert_eq!(
        replayed.scores,
        vec![0, 2, 1, 1],
        "the guard result decays 2 -> 1, then the final read decays to 0 + G"
    );
    assert!(
        replayed.reminder.is_none(),
        "a dropped guard would make the final read the third occurrence and cross"
    );
    assert!(
        !replayed
            .hits
            .iter()
            .any(|hit| hit.call == 3 && hit.signal == "A"),
        "the guard truncated A at the final read: {:?}",
        replayed.hits
    );
}

/// A detached bash launch is successful but reports
/// `background_started=false` in the live tool: the replay must observe it,
/// not treat it as a side effect.
#[test]
fn a_detached_launch_is_observed() {
    let call = serde_json::json!({
        "name": "bash",
        "args": {"command": "sleep 5", "background": true, "detached": true},
        "result": "started background task 1: sleep 5"
    });
    let episode: Episode = serde_json::from_value(serde_json::json!({
        "id": "detached",
        "calls": [call, call, call]
    }))
    .expect("detached episode parses");
    let replayed = replay(&episode);
    assert!(
        replayed.hits.iter().any(|hit| hit.signal == "A"),
        "the detached calls are ordinary observations: {:?}",
        replayed.hits
    );
    assert!(
        replayed.reminder.is_some(),
        "three identical observations cross: {:?}",
        replayed.hits
    );
}

/// The success condition gates the whole inference: a failed call whose error
/// body contains the launch phrase (and an old corpus flag) is not a launch.
/// It must still feed C: two failed `sleep` calls with the mislabel would
/// otherwise stay at A's 2 points and never cross.
#[test]
fn an_error_body_with_the_launch_phrase_is_not_a_launch() {
    let call = serde_json::json!({
        "name": "bash",
        "args": {"command": "sleep 5", "background": true},
        "result": "started background task 1: boot failed",
        "error": true,
        "background_started": true
    });
    let episode: Episode = serde_json::from_value(serde_json::json!({
        "id": "failed-launch",
        "calls": [call, call]
    }))
    .expect("error episode parses");
    let replayed = replay(&episode);
    assert!(
        replayed.hits.iter().any(|hit| hit.signal == "C"),
        "the failed sleep still feeds C: {:?}",
        replayed.hits
    );
    assert!(
        replayed.reminder.is_some(),
        "A (+2) and C (+1) cross: {:?}",
        replayed.hits
    );
}

/// A long result carried as a digest still compares exactly: three calls of one
/// shape with the same digest are detector B's repeat, three different digests
/// are not. The marker is longer than [`NEAR_RESULT_BYTES`], so B answers from
/// the digest itself — never as if a clipped excerpt were the whole text.
#[test]
fn a_digested_result_replays_with_exact_equality() {
    let sha = |bytes: &[u8]| crate::agent::image_sha256(bytes);
    assert_eq!(sha(b"x").len(), 64);
    assert!(
        digest_result(&sha(b"x")).len() > NEAR_RESULT_BYTES,
        "detector B must take the exact-digest branch"
    );
    let episode = |digests: [&str; 3]| -> Episode {
        serde_json::from_value(serde_json::json!({
            "id": "digest",
            "calls": [
                {"name": "bash", "args": {"command": "./probe --id 1"}, "result_sha256": digests[0]},
                {"name": "bash", "args": {"command": "./probe --id 2"}, "result_sha256": digests[1]},
                {"name": "bash", "args": {"command": "./probe --id 3"}, "result_sha256": digests[2]},
            ],
        }))
        .expect("a digest corpus line parses")
    };
    let same = sha(b"the very same long result");
    let repeated = replay(&episode([&same, &same, &same]));
    assert_eq!(
        repeated
            .hits
            .iter()
            .map(|hit| hit.signal)
            .collect::<Vec<_>>(),
        vec!["B"],
        "three calls with an identical full result are one shape hit"
    );
    assert_eq!(repeated.final_score, SHAPE_POINTS);
    assert!(repeated.reminder.is_none(), "one hit stays below NOTICE_AT");
    let other = sha(b"a different long result");
    assert!(
        replay(&episode([&same, &other, &same])).hits.is_empty(),
        "a different result breaks the shape chain"
    );
}
