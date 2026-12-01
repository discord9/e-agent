use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};

use super::*;
use crate::agent::{
    Agent, AgentEvent, AssistantMessage, Message, Model, ModelDeltaKind, POLL_GUARD_ERROR,
    REPEAT_CALL_NOTICE, REPEAT_SHAPE_NOTICE, SAME_ERROR_NOTICE, SessionEntry, Tool, ToolCall,
    ToolOutput, ToolSpec, Usage, WAIT_COMMAND_NOTICE, WAIT_TALK_NOTICE, WINDOW_REPEAT_NOTICE,
};
use crate::runner::{IdlePolicy, SessionRunner};
use crate::session_store::SessionStore;
use tokio::sync::Notify;

/// One `get_background_tasks` snapshot, exactly as the tool renders it.
const SNAPSHOT: &str = "1 background task(s) running:\n#1: build (bash)";
/// The same list after `#1` finished: the poll DID learn something.
const FINISHED: &str = "No background tasks running.";

/// One finished call, no background task started, no failure: the same
/// unified entry the runner uses (decay + observe / None slot).
fn call(watch: &mut PollWatch, tool: &str, arguments: &str, result: &str) -> Option<Notice> {
    watch.note_tool_result(tool, arguments, result, false, false)
}

/// One finished call that FAILED, no background task started.
fn failed(watch: &mut PollWatch, tool: &str, arguments: &str, result: &str) -> Option<Notice> {
    watch.note_tool_result(tool, arguments, result, false, true)
}

/// One `bash` call that launched a background task.
fn bash_launch(watch: &mut PollWatch, command: &str, result: &str) -> Option<Notice> {
    watch.note_tool_result(
        "bash",
        &json!({ "command": command, "background": true }).to_string(),
        result,
        true,
        false,
    )
}

/// One finished `bash` call with this command.
fn bash(watch: &mut PollWatch, command: &str, result: &str) -> Option<Notice> {
    call(
        watch,
        "bash",
        &json!({ "command": command }).to_string(),
        result,
    )
}

/// The required contract, first: below `NOTICE_AT` a hit adds points and the
/// turn stays silent.
#[test]
fn a_single_hit_below_notice_at_sends_no_notice() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        call(&mut watch, "get_background_tasks", "{}", SNAPSHOT),
        None
    );
    assert_eq!(
        call(&mut watch, "get_background_tasks", "{}", SNAPSHOT),
        None
    );
    assert_eq!(watch.score(), REPEAT_POINTS);
    assert!(watch.score() < NOTICE_AT);
}

/// Crossing the threshold sends exactly one notice, and the once-per-turn
/// latch suppresses every later crossing.
#[test]
fn the_threshold_sends_one_notice_and_the_latch_holds() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    // A (+2) then C (+1): the second identical sleep crosses.
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), None);
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), Some(Notice::Sleep));
    assert_eq!(watch.score(), NOTICE_AT);
    // A third signal in the same turn (B's third shape, D's third no-op) adds
    // points but cannot send a second notice.
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), None);
    assert!(watch.score() > NOTICE_AT);
}

/// Progress decay: a result that differs from the previous call's result takes
/// one point off, so the next weak hit no longer reaches the threshold.
#[test]
fn a_changed_result_decays_the_score_below_the_notice_threshold() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    // A (+2), then a changed result decays it to 1.
    assert_eq!(
        call(&mut watch, "get_background_tasks", "{}", SNAPSHOT),
        None
    );
    assert_eq!(
        call(&mut watch, "get_background_tasks", "{}", SNAPSHOT),
        None
    );
    assert_eq!(watch.score(), REPEAT_POINTS);
    assert_eq!(bash(&mut watch, "sleep 5", "ok"), None);
    assert_eq!(watch.score(), REPEAT_POINTS - 1);
    // C's hit adds one more: 2, still below NOTICE_AT, so nothing is sent.
    assert_eq!(bash(&mut watch, "sleep 9", "ok"), None);
    assert_eq!(watch.score(), NOTICE_AT - 1);
}

/// Detector G: the same call three times in the window even when other calls
/// sit between the occurrences — A (adjacent) and B (same-shape run) cannot
/// see this, but the third identical answer still changed nothing.
#[test]
fn g_adds_points_for_a_non_adjacent_window_repeat() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let a = r#"{"path":"a.rs"}"#;
    let b = r#"{"path":"b.rs"}"#;
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert_eq!(call(&mut watch, "read_file", b, "other"), None);
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert_eq!(call(&mut watch, "read_file", b, "other"), None);
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert_eq!(watch.score(), WINDOW_POINTS);
    assert_eq!(watch.hits(), [Notice::Window]);
}

/// G skips a repeated workSPACE write (it is a side effect, not a poll), but a
/// FAILED write changed nothing and therefore still counts.
#[test]
fn g_skips_repeated_writes_unless_the_write_failed() {
    let write = r#"{"path":"a.txt","content":"x"}"#;
    let other = r#"{"path":"b.txt"}"#;
    let mut watch = PollWatch::default();
    watch.start_turn();
    for _ in 0..2 {
        assert_eq!(call(&mut watch, "write_file", write, "wrote 1 byte"), None);
        assert_eq!(call(&mut watch, "read_file", other, "other"), None);
    }
    assert_eq!(call(&mut watch, "write_file", write, "wrote 1 byte"), None);
    assert_eq!(watch.score(), 0, "a successful write never feeds G");
    assert!(watch.hits().is_empty());

    let error = "write failed: permission denied";
    let mut watch = PollWatch::default();
    watch.start_turn();
    for _ in 0..2 {
        assert_eq!(failed(&mut watch, "write_file", write, error), None);
        assert_eq!(call(&mut watch, "read_file", other, "other"), None);
    }
    assert_eq!(failed(&mut watch, "write_file", write, error), None);
    assert_eq!(watch.score(), WINDOW_POINTS);
    assert_eq!(watch.hits(), [Notice::Window]);
}

/// H counts one fingerprint across the WHOLE turn, so a loop whose identical
/// calls are more than 12 calls apart still accumulates; the fifth occurrence
/// starts scoring and the seventh crosses.
#[test]
fn h_counts_a_spaced_repeat_across_the_whole_turn() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let a = r#"{"path":"a.rs"}"#;
    let mut last = None;
    for occurrence in 0..7 {
        last = call(&mut watch, "read_file", a, "same");
        if occurrence < 6 {
            for gap in 0..13 {
                let path = format!(r#"{{"path":"gap{occurrence}_{gap}"}}"#);
                assert_eq!(call(&mut watch, "read_file", &path, "same"), None);
            }
        }
    }
    assert_eq!(watch.score(), NOTICE_AT);
    assert_eq!(last, Some(Notice::Turn));
    assert_eq!(watch.hits(), [Notice::Turn]);
}

/// H never sees a successful side effect (it does not reach observe), but a
/// failed side effect is ordinary evidence and counts.
#[test]
fn h_skips_successful_side_effects_but_counts_failures() {
    let write = r#"{"path":"a.txt","content":"x"}"#;
    let mut watch = PollWatch::default();
    watch.start_turn();
    for _ in 0..5 {
        assert_eq!(call(&mut watch, "write_file", write, "wrote 1 byte"), None);
    }
    assert_eq!(watch.score(), 0);
    assert!(
        !watch.hits().contains(&Notice::Turn),
        "successful writes never feed H: {:?}",
        watch.hits()
    );

    let mut watch = PollWatch::default();
    watch.start_turn();
    let error = "write failed: permission denied";
    for _ in 0..5 {
        let _ = failed(&mut watch, "write_file", write, error);
    }
    assert!(
        watch.hits().contains(&Notice::Turn),
        "failed writes feed H: {:?}",
        watch.hits()
    );
}

/// H's counters are per turn: four occurrences in one turn do not make the
/// fifth occurrence of the NEXT turn a hit.
#[test]
fn start_turn_resets_the_whole_turn_counts() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let a = r#"{"path":"a.rs"}"#;
    for occurrence in 0..4 {
        assert_eq!(call(&mut watch, "read_file", a, "same"), None);
        for gap in 0..13 {
            let path = format!(r#"{{"path":"gap{occurrence}_{gap}"}}"#);
            assert_eq!(call(&mut watch, "read_file", &path, "same"), None);
        }
    }
    assert_eq!(watch.score(), 0);
    assert!(!watch.hits().contains(&Notice::Turn));
    watch.start_turn();
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert!(
        !watch.hits().contains(&Notice::Turn),
        "the count restarted at one: {:?}",
        watch.hits()
    );
}

/// A successful side effect is real work: it resets C/D/E/F's streak state,
/// so failures/wait commands on either side do not add up. The score, window,
/// and latch are untouched.
#[test]
fn a_successful_side_effect_resets_wait_and_failure_streaks() {
    // F: two identical read failures, a successful edit, then one more.
    let mut watch = PollWatch::default();
    watch.start_turn();
    let error = "read failed: No such file or directory (os error 2)";
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"a.rs"}"#, error),
        None
    );
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"b.rs"}"#, error),
        None
    );
    assert_eq!(
        call(
            &mut watch,
            "edit_file",
            r#"{"path":"c.rs","old":"x","new":"y"}"#,
            "edited c.rs"
        ),
        None
    );
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"d.rs"}"#, error),
        None
    );
    assert!(
        !watch.hits().contains(&Notice::SameError),
        "the edit reset F: {:?}",
        watch.hits()
    );

    // D: date, a successful edit, echo, date. Without the reset the third
    // no-op would be D's third hit.
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "date", "20:15"), None);
    assert_eq!(
        call(
            &mut watch,
            "edit_file",
            r#"{"path":"d.rs","old":"x","new":"y"}"#,
            "edited d.rs"
        ),
        None
    );
    assert_eq!(bash(&mut watch, "echo noop", "noop"), None);
    assert_eq!(bash(&mut watch, "date", "20:16"), None);
    assert!(
        !watch.hits().contains(&Notice::Noop),
        "the edit reset D: {:?}",
        watch.hits()
    );
}

/// A hit belongs to the step that produced it: a following successful write
/// must not carry the previous A hit into its own `hits()`.
#[test]
fn a_hit_is_not_attributed_to_a_following_successful_write() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let a = r#"{"path":"a.rs"}"#;
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert!(
        watch.hits().contains(&Notice::Repeat),
        "the second read is A's hit: {:?}",
        watch.hits()
    );
    assert_eq!(
        call(
            &mut watch,
            "write_file",
            r#"{"path":"x.txt","content":"y"}"#,
            "wrote x.txt"
        ),
        None
    );
    assert!(
        watch.hits().is_empty(),
        "the write must not inherit A's hit: {:?}",
        watch.hits()
    );
}

/// A guard answer truncates A/B's adjacency: `read → guard → read` is not a
/// repeat, because the reads are not consecutive.
#[test]
fn a_guard_answer_truncates_a_and_b_chains() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let a = r#"{"path":"a.rs"}"#;
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    watch.note_guard_result("guard reminder");
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert!(
        !watch.hits().contains(&Notice::Repeat),
        "a guard answer broke adjacency: {:?}",
        watch.hits()
    );
}

/// Intercepted reads (`get_goal`) are ordinary evidence, not side effects:
/// three identical snapshots feed A and G.
#[test]
fn intercepted_reads_are_observed() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let snapshot = "No goal is set.";
    assert_eq!(
        watch.note_tool_result("get_goal", "{}", snapshot, false, false),
        None
    );
    assert_eq!(
        watch.note_tool_result("get_goal", "{}", snapshot, false, false),
        None
    );
    assert!(watch.hits().contains(&Notice::Repeat), "{:?}", watch.hits());
    assert_eq!(
        watch.note_tool_result("get_goal", "{}", snapshot, false, false),
        Some(Notice::Window)
    );
    assert_eq!(watch.score(), REPEAT_POINTS + WINDOW_POINTS);
    assert!(watch.hits().contains(&Notice::Window));
}

/// A successful side-effecting call still advances the G window (it occupies
/// a slot but matches nothing): two identical reads, twelve successful
/// writes, then the same read again must NOT be a window repeat.
#[test]
fn g_window_counts_skipped_calls_as_positions() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let a = r#"{"path":"a.rs"}"#;
    // The second identical read is A's hit (below the threshold, so no
    // notice); it puts two copies of the fingerprint into the window.
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert_eq!(watch.score(), REPEAT_POINTS);
    // Twelve successful writes each occupy a window slot (matching nothing).
    // Unique arguments/results keep A out of this part of the fixture.
    for index in 0..12 {
        let arguments = format!(r#"{{"path":"x{index}.txt","content":"y{index}"}}"#);
        let result = format!("wrote x{index}.txt");
        assert_eq!(call(&mut watch, "write_file", &arguments, &result), None);
    }
    // The two old reads have fallen out of the last-twelve window: this is
    // not G's third occurrence.
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert!(
        !watch.hits().contains(&Notice::Window),
        "{:?}",
        watch.hits()
    );
}

/// A guard-answered call also advances the G window (the runner reports it
/// with `note_unobserved_call`): two identical reads, twelve guard answers,
/// then the same read again must NOT be a window repeat.
#[test]
fn g_window_counts_guard_answered_calls_as_positions() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let a = r#"{"path":"a.rs"}"#;
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert_eq!(
        call(&mut watch, "read_file", a, "same"),
        None,
        "A's hit is below the threshold"
    );
    for _ in 0..12 {
        watch.note_unobserved_call();
    }
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert!(
        !watch.hits().contains(&Notice::Window),
        "{:?}",
        watch.hits()
    );
}

/// `invalidate` drops the evidence but NOT the once-per-turn latch: a second
/// crossing after a compaction/model switch sends nothing; `start_turn`
/// unlocks it.
#[test]
fn invalidate_keeps_the_once_per_turn_latch() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let mut notices = 0;
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), None);
    if bash(&mut watch, "sleep 30", "ok") == Some(Notice::Sleep) {
        notices += 1;
    }
    assert_eq!(notices, 1);
    watch.invalidate();
    assert_eq!(watch.score(), 0, "invalidate clears the score");
    // Rebuild the same crossing in the same turn: the latch must hold.
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), None);
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), None);
    assert_eq!(watch.score(), NOTICE_AT, "the crossing still scores");
    assert_eq!(notices, 1, "no second notice after invalidate");
    // A new turn is the only thing that unlocks it. Different arguments keep
    // A's chain (which survives a turn boundary) out of the way.
    watch.start_turn();
    assert_eq!(bash(&mut watch, "sleep 45", "ok"), None);
    if bash(&mut watch, "sleep 45", "ok") == Some(Notice::Sleep) {
        notices += 1;
    }
    assert_eq!(notices, 2);
}

/// Successful side-effecting tools with a fixed receipt (`send_message`) and
/// successful background launches never feed G; a failed call still does.
#[test]
fn g_skips_successful_send_message_and_background_launches() {
    let send = r#"{"target":"parent","message":"hi"}"#;
    let other = r#"{"path":"b.rs"}"#;
    let mut watch = PollWatch::default();
    watch.start_turn();
    for _ in 0..2 {
        assert_eq!(
            call(&mut watch, "send_message", send, "Message delivered."),
            None
        );
        assert_eq!(call(&mut watch, "read_file", other, "other"), None);
    }
    assert_eq!(
        call(&mut watch, "send_message", send, "Message delivered."),
        None
    );
    assert_eq!(watch.score(), 0, "a fixed success receipt is not a G poll");
    assert!(watch.hits().is_empty());

    let mut watch = PollWatch::default();
    watch.start_turn();
    for _ in 0..2 {
        assert_eq!(
            bash_launch(&mut watch, "make", "started background task 1: make"),
            None
        );
        assert_eq!(call(&mut watch, "read_file", other, "other"), None);
    }
    assert_eq!(
        bash_launch(&mut watch, "make", "started background task 1: make"),
        None
    );
    assert_eq!(watch.score(), 0, "a successful launch is not a G poll");
    assert!(watch.hits().is_empty());

    // link_ref / unlink_ref are side effects too; a FAILED one participates.
    let link = r#"{"url":"https://example.test/pr/1"}"#;
    for tool in ["link_ref", "unlink_ref"] {
        let mut watch = PollWatch::default();
        watch.start_turn();
        assert_eq!(call(&mut watch, tool, link, "linked"), None);
        assert_eq!(call(&mut watch, "read_file", other, "other"), None);
        assert_eq!(call(&mut watch, tool, link, "linked"), None);
        assert_eq!(call(&mut watch, "read_file", other, "other"), None);
        assert_eq!(call(&mut watch, tool, link, "linked"), None);
        assert_eq!(watch.score(), 0, "a successful {tool} is not a G poll");
        assert!(watch.hits().is_empty());

        let mut watch = PollWatch::default();
        watch.start_turn();
        let error = "link failed: not found";
        assert_eq!(failed(&mut watch, tool, link, error), None);
        assert_eq!(failed(&mut watch, tool, link, error), None);
        assert!(
            watch.hits().contains(&Notice::Repeat),
            "a failed {tool} participates: {:?}",
            watch.hits()
        );
    }
}

/// Three byte-identical `git status --short` calls are A's repeat, never B's
/// "differ only by an incrementing number".
#[test]
fn b_never_fires_on_three_identical_calls() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let arguments = r#"{"command":"git status --short"}"#;
    assert_eq!(call(&mut watch, "bash", arguments, " M a.rs"), None);
    assert_eq!(call(&mut watch, "bash", arguments, " M a.rs"), None);
    let notice = call(&mut watch, "bash", arguments, " M a.rs");
    assert_eq!(notice, Some(Notice::Window));
    assert!(!watch.hits().contains(&Notice::Shape), "{:?}", watch.hits());
    assert_eq!(watch.score(), REPEAT_POINTS + WINDOW_POINTS);
}

/// G alone can cross: the same two calls alternate, so A never sees an
/// adjacent repeat, but each fingerprint reaches three window occurrences.
/// The two results are identical, so the progress decay never cancels a G
/// point.
#[test]
fn g_alone_can_cross_notice_at() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let a = r#"{"path":"a.rs"}"#;
    let b = r#"{"path":"b.rs"}"#;
    let mut notice = None;
    for index in 0..7 {
        let (path, _) = if index % 2 == 0 { (a, "a") } else { (b, "b") };
        notice = call(&mut watch, "read_file", path, "same");
    }
    assert_eq!(notice, Some(Notice::Window));
    assert_eq!(watch.score(), NOTICE_AT);
    assert_eq!(watch.hits(), [Notice::Window]);
}

/// The window is exactly the current call plus the last WINDOW - 1: an
/// occurrence twelve calls back is outside it and must not be counted.
#[test]
fn g_window_is_the_last_twelve_calls() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let a = r#"{"path":"a.rs"}"#;
    let same = "same";
    // c1 distinct, c2 = A, c3..c11 distinct, c12 = A, c13 distinct, c14 = A.
    // At c14 the last eleven calls (c3..c13) contain A only at c12, so the
    // window count is 2 (c12 + c14). The c2 occurrence is the twelfth call
    // back and is outside the window.
    call(&mut watch, "read_file", r#"{"path":"x"}"#, "x");
    call(&mut watch, "read_file", a, same);
    for index in 3..=11 {
        let path = format!(r#"{{"path":"f{index}"}}"#);
        call(&mut watch, "read_file", &path, &format!("text{index}"));
    }
    call(&mut watch, "read_file", a, same);
    call(&mut watch, "read_file", r#"{"path":"x"}"#, "x");
    call(&mut watch, "read_file", a, same);
    assert_eq!(watch.score(), 0, "two in-window occurrences are not enough");
    assert!(watch.hits().is_empty());
}

/// G and A may hit the same call; each adds its own points exactly once (the
/// window occurrence is not counted twice), and the first crossing names the
/// notice.
#[test]
fn g_and_a_score_one_call_by_their_own_rules() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let a = r#"{"path":"a.rs"}"#;
    let b = r#"{"path":"b.rs"}"#;
    call(&mut watch, "read_file", a, "same");
    call(&mut watch, "read_file", b, "other");
    call(&mut watch, "read_file", a, "same");
    call(&mut watch, "read_file", b, "other");
    // Fifth call: the third window occurrence, below the threshold alone.
    assert_eq!(call(&mut watch, "read_file", a, "same"), None);
    assert_eq!(watch.score(), WINDOW_POINTS);
    // Sixth call: an adjacent repeat (A +2) AND the fourth window occurrence
    // (G +1). The delta is 3, not 4: one G point for this call.
    let before = watch.score();
    assert_eq!(
        call(&mut watch, "read_file", a, "same"),
        Some(Notice::Repeat)
    );
    assert_eq!(watch.score() - before, REPEAT_POINTS + WINDOW_POINTS);
    assert_eq!(watch.score(), 4);
    assert!(watch.hits().contains(&Notice::Repeat));
    assert!(watch.hits().contains(&Notice::Window));
}

/// Every signal's INITIAL point value, each measured on its own fixture.
/// Changing `*_POINTS` or `NOTICE_AT` must update these expectations.
#[test]
fn every_detector_adds_its_initial_points() {
    // A: the second identical call.
    let mut watch = PollWatch::default();
    watch.start_turn();
    call(&mut watch, "get_background_tasks", "{}", SNAPSHOT);
    call(&mut watch, "get_background_tasks", "{}", SNAPSHOT);
    assert_eq!(watch.score(), REPEAT_POINTS);

    // B: the third same-shape call (different arguments, same terse answer).
    // `cat` keeps D out of the fixture: an `echo` would also be a no-op.
    let mut watch = PollWatch::default();
    watch.start_turn();
    bash(&mut watch, "cat log1", "line1");
    bash(&mut watch, "cat log2", "line2");
    bash(&mut watch, "cat log3", "line3");
    assert_eq!(watch.score(), SHAPE_POINTS);

    // C: the second sleep-first command.
    let mut watch = PollWatch::default();
    watch.start_turn();
    bash(&mut watch, "sleep 5", "ok");
    bash(&mut watch, "sleep 10", "ok");
    assert_eq!(watch.score(), SLEEP_POINTS);

    // D: the third do-nothing command.
    let mut watch = PollWatch::default();
    watch.start_turn();
    bash(&mut watch, "date", "20:15");
    bash(&mut watch, "echo hi", "hi");
    bash(&mut watch, "pwd", "/w");
    assert_eq!(watch.score(), NOOP_POINTS);

    // E: the second consecutive wait-talk message after a poll round.
    let mut watch = PollWatch::default();
    watch.start_turn();
    watch.reasoning(Some("Wait. I will wait for the notice."));
    call(&mut watch, "get_background_tasks", "{}", SNAPSHOT);
    watch.reasoning(Some("Wait. I am still waiting for the notice."));
    assert_eq!(watch.score(), WAIT_TALK_POINTS);

    // F: the third identical failure from different arguments.
    let mut watch = PollWatch::default();
    watch.start_turn();
    let error = "read failed: No such file or directory (os error 2)";
    failed(&mut watch, "read_file", r#"{"path":"a"}"#, error);
    failed(&mut watch, "read_file", r#"{"path":"b"}"#, error);
    failed(&mut watch, "read_file", r#"{"path":"c"}"#, error);
    assert_eq!(watch.score(), SAME_ERROR_POINTS);

    // G: the third window occurrence of a non-adjacent call.
    let mut watch = PollWatch::default();
    watch.start_turn();
    let a = r#"{"path":"a.rs"}"#;
    let b = r#"{"path":"b.rs"}"#;
    call(&mut watch, "read_file", a, "same");
    call(&mut watch, "read_file", b, "other");
    call(&mut watch, "read_file", a, "same");
    call(&mut watch, "read_file", b, "other");
    call(&mut watch, "read_file", a, "same");
    assert_eq!(watch.score(), WINDOW_POINTS);
}

/// Detector A's repeat adds its points silently; on the third identical call
/// G adds its own (B never sees identical arguments), and that crossing names
/// the turn's one notice.
#[test]
fn a_repeat_and_g_window_add_points_and_cross_on_the_third_identical_call() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        call(&mut watch, "get_background_tasks", "{}", SNAPSHOT),
        None
    );
    assert_eq!(watch.score(), 0);
    assert_eq!(
        call(&mut watch, "get_background_tasks", "{}", SNAPSHOT),
        None
    );
    assert_eq!(
        watch.score(),
        REPEAT_POINTS,
        "A's hit is below the threshold"
    );
    // A has already hit; B must NOT (the arguments are identical), while G's
    // third window occurrence (+1) crosses.
    assert_eq!(
        call(&mut watch, "get_background_tasks", "{}", SNAPSHOT),
        Some(Notice::Window)
    );
    assert_eq!(watch.score(), REPEAT_POINTS + WINDOW_POINTS);
    // The chains keep counting (A's second repeat, B's fourth shape): no hit.
    assert_eq!(
        call(&mut watch, "get_background_tasks", "{}", SNAPSHOT),
        None
    );
}

/// A different tool or different arguments breaks the chain, and a changed
/// result decays the score: the next chain starts from what is left, and a new
/// turn zeroes the score.
#[test]
fn a_broken_chain_and_a_new_turn_restart_the_score() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    call(&mut watch, "get_background_tasks", "{}", SNAPSHOT);
    assert_eq!(
        call(&mut watch, "get_background_tasks", "{}", SNAPSHOT),
        None
    );
    assert_eq!(watch.score(), REPEAT_POINTS);
    // Different tool and a different result: the chain is broken and the
    // changed result decays the score.
    assert_eq!(
        call(&mut watch, "read_file", r#"{"path":"a.txt"}"#, "hi"),
        None
    );
    assert_eq!(watch.score(), REPEAT_POINTS - 1);
    // Different arguments: no chain either, even for the polling tool.
    assert_eq!(
        call(
            &mut watch,
            "get_background_tasks",
            r#"{"limit":1}"#,
            SNAPSHOT
        ),
        None
    );
    assert_eq!(
        call(
            &mut watch,
            "get_background_tasks",
            r#"{"limit":2}"#,
            SNAPSHOT
        ),
        None
    );
    assert_eq!(watch.score(), 0);
    // A new turn zeroes the score; a fresh shape chain (a read in between)
    // lets the polling tool's new chain reach its own first repeat.
    watch.start_turn();
    assert_eq!(watch.score(), 0);
    assert_eq!(
        call(&mut watch, "read_file", r#"{"path":"b.txt"}"#, "ho"),
        None
    );
    // Different arguments from the previous turn's polls: this new A chain
    // starts from zero window occurrences (G sees no third repeat), so the
    // assertion isolates the A chain's turn-crossing behaviour.
    assert_eq!(
        call(
            &mut watch,
            "get_background_tasks",
            r#"{"limit":3}"#,
            SNAPSHOT
        ),
        None
    );
    assert_eq!(
        call(
            &mut watch,
            "get_background_tasks",
            r#"{"limit":3}"#,
            SNAPSHOT
        ),
        None
    );
    assert_eq!(watch.score(), REPEAT_POINTS);
}

/// Same tool, same arguments, DIFFERENT result (a task finished between the
/// polls) is polling that learns something: no notice, however long it runs.
#[test]
fn a_same_arguments_but_a_changed_task_list_never_arms() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    for result in [SNAPSHOT, FINISHED, SNAPSHOT, FINISHED] {
        assert_eq!(call(&mut watch, "get_background_tasks", "{}", result), None);
    }
}

/// Argument key order is irrelevant to "the same call"; whitespace is too.
#[test]
fn a_reordered_arguments_are_the_same_call() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        call(&mut watch, "echo", r#"{"path":"a","limit":5}"#, "text"),
        None
    );
    assert_eq!(
        call(&mut watch, "echo", r#"{ "limit": 5, "path": "a" }"#, "text"),
        None
    );
    assert_eq!(
        watch.score(),
        REPEAT_POINTS,
        "one signal stays below NOTICE_AT"
    );
}

/// Object key order is irrelevant, array order is not, and the canonical form
/// is compact with unicode passed through.
#[test]
fn canonicalisation_sorts_keys_and_preserves_array_order() {
    let one = json!({"b": {"z": 1, "a": [1, 2]}, "a": "héllo 世界", "c": null});
    let other = json!({"c": null, "a": "héllo 世界", "b": {"a": [1, 2], "z": 1}});
    assert_eq!(canonicalize_arguments(&one), canonicalize_arguments(&other));
    assert_eq!(
        canonicalize_arguments(&one),
        r#"{"a":"héllo 世界","b":{"a":[1,2],"z":1},"c":null}"#
    );
    // Compact: no whitespace is introduced between tokens.
    assert_eq!(
        canonicalize_arguments(&json!({"a": 1, "b": [1, 2]})),
        r#"{"a":1,"b":[1,2]}"#
    );
    // Arrays keep their order: the same elements swapped are different calls.
    assert_ne!(
        canonicalize_arguments(&json!({"a": [1, 2]})),
        canonicalize_arguments(&json!({"a": [2, 1]}))
    );
    // Sorting is recursive, not just at the top level.
    assert_eq!(
        canonicalize_arguments(&json!({"m": {"y": {"b": 1, "a": 2}}})),
        r#"{"m":{"y":{"a":2,"b":1}}}"#
    );
}

/// Detector B: three consecutive calls whose commands differ only by a counter
/// shape as one command, so the third one adds its points. Alone it stays
/// below the notice threshold.
#[test]
fn b_adds_its_points_on_the_third_same_shape_bash_call() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    // `cat` is real work, so D's no-op counter stays out of this fixture.
    assert_eq!(bash(&mut watch, "cat log1", "line1"), None);
    assert_eq!(bash(&mut watch, "cat log2", "line2"), None);
    assert_eq!(bash(&mut watch, "cat log3", "line3"), None);
    assert_eq!(watch.score(), SHAPE_POINTS, "B alone is below NOTICE_AT");
    // The chain keeps counting, so the same shape run gets no second hit.
    assert_eq!(bash(&mut watch, "cat log4", "line4"), None);
}

/// A workspace write between the polls is progress, so the shape chain starts
/// over instead of reaching three.
#[test]
fn b_stays_silent_when_a_write_between_the_polls_made_progress() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "echo wait1", "wait1"), None);
    assert_eq!(
        call(
            &mut watch,
            "write_file",
            &json!({"path": "x.txt", "content": "y"}).to_string(),
            "wrote x.txt"
        ),
        None
    );
    assert_eq!(bash(&mut watch, "echo wait2", "wait2"), None);
    assert_eq!(bash(&mut watch, "echo wait3", "wait3"), None);
}

/// A numeric item selector is not a poll counter: a sweep that reports its own
/// full results keeps coming back with a different answer, so B stays silent.
#[test]
fn b_ignores_a_numeric_sweep_that_reports_full_results() {
    let report = |size: &str, mean: &str, allocs: &str| {
        format!(
            "size={size}\n  iterations: 200\n  mean: {mean}\n  stddev: 0.8ms\n  p50: 12.1ms\n  p99: 14.8ms\n  throughput: 8.1 Mops/s\n  allocations: {allocs}\n  peak memory: 1.2MB\n  status: ok"
        )
    };
    let mut watch = PollWatch::default();
    watch.start_turn();
    for (size, mean, allocs) in [
        ("100", "12.4ms", "3"),
        ("200", "48.2ms", "7"),
        ("300", "130.9ms", "0"),
    ] {
        let command = format!("./bench --size {size}");
        assert_eq!(
            bash(&mut watch, &command, &report(size, mean, allocs)),
            None
        );
    }
}

/// The same shape with the SAME answer still arms B, however long the answer
/// is (the result is part of the shape, not a veto).
#[test]
fn b_fires_when_the_long_results_match_exactly() {
    let report = "size=1\n  iterations: 200\n  mean: 12.4ms\n  stddev: 0.8ms\n  p50: 12.1ms\n  p99: 14.8ms\n  throughput: 8.1 Mops/s\n  allocations: 3\n  peak memory: 1.2MB\n  status: ok";
    assert!(
        report.len() > NEAR_RESULT_BYTES,
        "the exact-match branch needs a long result"
    );
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "./bench --size 1", report), None);
    assert_eq!(bash(&mut watch, "./bench --size 2", report), None);
    assert_eq!(bash(&mut watch, "./bench --size 3", report), None);
    assert_eq!(watch.score(), SHAPE_POINTS);
}

/// Documented limit, kept as a test so it cannot change silently: a result that
/// differs ONLY in its digits is the same answer as far as B can tell — which
/// is exactly what makes `echo wait1/2/3` a repeat. A terse numeric sweep looks
/// identical, so it still arms (see `probes.json` `u-terse-sweep-output`).
#[test]
fn b_treats_terse_digit_only_results_as_the_same_answer() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "./bench --size 100", "12ms"), None);
    assert_eq!(bash(&mut watch, "./bench --size 200", "48ms"), None);
    assert_eq!(bash(&mut watch, "./bench --size 300", "130ms"), None);
    assert_eq!(watch.score(), SHAPE_POINTS);
}

/// File tools are never shape-checked: reading five different files in a row is
/// ordinary work.
#[test]
fn b_never_covers_file_tools_with_different_paths() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    for (path, text) in [("a.txt", "a"), ("b.txt", "b"), ("c.txt", "c")] {
        let arguments = json!({ "path": path }).to_string();
        assert_eq!(call(&mut watch, "read_file", &arguments, text), None);
    }
}

/// Three consecutive `bash` calls with genuinely different commands are three
/// different steps, not a repeat.
#[test]
fn b_stays_silent_for_genuinely_different_commands() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "ls", "a b c"), None);
    assert_eq!(bash(&mut watch, "cat a", "hello"), None);
    assert_eq!(bash(&mut watch, "pwd", "/work"), None);
}

/// A poll that keeps learning something (the task set moves) is legitimate: no
/// detector fires, and the waiting counters reset on every change.
#[test]
fn polls_that_keep_learning_something_never_arm() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    for count in 2..=5 {
        let snapshot = format!("{count} background task(s) running:\n#1: build (bash)");
        assert_eq!(
            call(&mut watch, "get_background_tasks", "{}", &snapshot),
            None
        );
    }
}

/// Detector C: the second `sleep`-first command of a turn adds its point.
#[test]
fn c_adds_its_point_on_the_second_sleep_of_a_turn() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "sleep 30; echo ok", "ok"), None);
    assert_eq!(
        bash(&mut watch, "sleep 30; git log -1 --oneline", "abc1234"),
        None
    );
    assert_eq!(watch.score(), SLEEP_POINTS);
}

/// One short sleep is legitimate pacing.
#[test]
fn c_stays_silent_for_a_single_sleep() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "sleep 5 && curl -s url", "body"), None);
}

/// A sleep that is not the first command is work, not waiting (`make test` in
/// front of it), however often it repeats.
#[test]
fn c_ignores_a_sleep_that_is_not_the_first_command() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    // Two genuinely different real commands, so detector A has nothing to say
    // either: the sleep tail must not make C fire.
    assert_eq!(
        bash(&mut watch, "make test && sleep 1", "tests passed"),
        None
    );
    assert_eq!(bash(&mut watch, "make lint && sleep 1", "lint clean"), None);
}

/// Waiting that produced something is not waiting: an injected completion
/// resets the sleep count.
#[test]
fn c_resets_when_a_background_completion_arrives() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), None);
    watch.background_completed();
    assert_eq!(bash(&mut watch, "sleep 45", "ok"), None);
}

/// Detector D: alternating no-op commands accumulate in ONE counter, so shapes
/// B cannot see still arm on the third call.
#[test]
fn d_fires_on_the_third_no_op_command_with_alternating_shapes() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "date -u +%H:%M:%S", "20:15:01"), None);
    assert_eq!(bash(&mut watch, "echo noop", "noop"), None);
    assert_eq!(bash(&mut watch, "date -u +%H:%M:%S", "20:15:09"), None);
    assert_eq!(watch.score(), NOOP_POINTS);
    assert_eq!(bash(&mut watch, "echo noop", "noop"), None);
}

/// A real command resets the no-op counter.
#[test]
fn d_resets_on_a_real_command() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    // The no-ops differ, so this is D's counter and not detector A's repeat.
    assert_eq!(bash(&mut watch, "echo noop", "noop"), None);
    assert_eq!(bash(&mut watch, "echo noop2", "noop2"), None);
    assert_eq!(bash(&mut watch, "cargo build", "compiled"), None);
    assert_eq!(bash(&mut watch, "echo noop3", "noop3"), None);
}

/// A pipeline runs a real program, so the head word `echo` does not make the
/// command a no-op.
#[test]
fn d_ignores_a_pipeline() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        bash(&mut watch, "echo y | ./scripts/confirm.sh", "confirmed"),
        None
    );
    assert_eq!(
        bash(&mut watch, "echo n | ./scripts/confirm.sh", "cancelled"),
        None
    );
    assert_eq!(
        bash(&mut watch, "echo y | ./scripts/confirm.sh", "confirmed"),
        None
    );
}

/// The live false positive: one `echo` in front of a real command. The head
/// word is `echo`, but the line does work, so D must stay silent.
#[test]
fn d_ignores_a_command_chain() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        bash(&mut watch, "echo start; cat -n a.py", "start\n1 import os"),
        None
    );
    assert_eq!(
        bash(&mut watch, "echo start; cat -n b.py", "start\n1 import sys"),
        None
    );
    assert_eq!(
        bash(&mut watch, "echo start; cat -n c.py", "start\n1 import re"),
        None
    );
}

/// A lone `echo` with a quoted variable is still a no-op: the operators only
/// count outside quotes.
#[test]
fn d_counts_a_bare_echo_with_a_quoted_variable() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        bash(&mut watch, "echo \"HOME=$HOME\"", "HOME=/home/x"),
        None
    );
    assert_eq!(bash(&mut watch, "echo \"PWD=$PWD\"", "PWD=/work"), None);
    assert_eq!(
        bash(&mut watch, "echo \"HOME=$HOME\"", "HOME=/home/x"),
        None
    );
    assert_eq!(watch.score(), NOOP_POINTS);
}

/// A redirect writes a file, so it is not a no-op either.
#[test]
fn d_ignores_a_redirect() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "echo one > notes.txt", "wrote"), None);
    assert_eq!(bash(&mut watch, "echo two > notes.txt", "wrote"), None);
    assert_eq!(bash(&mut watch, "echo three >> notes.txt", "wrote"), None);
    // The operator only counts outside quotes: printing it is still a no-op.
    assert_eq!(bash(&mut watch, "printf 'a > b'", "a > b"), None);
}

/// A workspace write resets the no-op counter too.
#[test]
fn d_resets_when_a_write_file_lands_between_the_no_ops() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "date", "20:15"), None);
    assert_eq!(
        call(
            &mut watch,
            "edit_file",
            &json!({"path": "x.txt"}).to_string(),
            "edited x.txt"
        ),
        None
    );
    assert_eq!(bash(&mut watch, "echo noop", "noop"), None);
    assert_eq!(bash(&mut watch, "date", "20:16"), None);
}

/// Detector E: a second consecutive message whose reasoning repeats the wait
/// stem arms, provided the turn is doing nothing but shell no-ops. A single
/// stray "wait" per message never does.
#[test]
fn e_fires_on_the_second_wait_talk_message() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        watch.reasoning(Some("Wait. I should wait for the completion notice.")),
        None
    );
    // Corroboration: the round that message described did nothing but poll.
    assert_eq!(bash(&mut watch, "echo noop", "noop"), None);
    assert_eq!(
        watch.reasoning(Some("Wait. I will wait for the completion notice again.")),
        None
    );
    assert_eq!(watch.score(), WAIT_TALK_POINTS);
}

/// The interjection sense of "wait" is not waiting for a task: when the turn is
/// doing real work (reading code), E stays silent.
#[test]
fn e_stays_silent_when_the_turn_is_doing_real_work() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        watch.reasoning(Some("Wait, that is the wrong borrow. Wait, it is in a.rs.")),
        None
    );
    assert_eq!(
        call(&mut watch, "read_file", r#"{"path":"a.rs"}"#, "fn a() {}"),
        None
    );
    assert_eq!(
        watch.reasoning(Some(
            "Wait, the call site is wrong. Wait, no, it is the borrow."
        )),
        None
    );
}

/// Waiting talk without a wait-shaped turn is prose: consecutive messages with
/// no poll and no no-op among them never arm E.
#[test]
fn e_stays_silent_without_a_poll_or_noop_round() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    for talk in [
        "Wait. I will wait for the completion notice.",
        "Wait. I am still waiting for the completion notice.",
        "Wait. Waiting is all I can do.",
    ] {
        assert_eq!(watch.reasoning(Some(talk)), None);
    }
}

/// The same reasoning string twice in a row is ONE message that batched rounds
/// projected twice: it neither advances nor breaks the streak.
#[test]
fn e_ignores_a_duplicated_reasoning_string() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let talk = "Wait. I will wait for the completion notice.";
    assert_eq!(watch.reasoning(Some(talk)), None);
    assert_eq!(bash(&mut watch, "echo noop", "noop"), None);
    // The duplicate counts once: still a streak of ONE message.
    assert_eq!(watch.reasoning(Some(talk)), None);
    assert_eq!(bash(&mut watch, "date", "20:15"), None);
    // The next genuinely different wait-narrating message is the second one.
    assert_eq!(
        watch.reasoning(Some("Wait. I am still waiting for it.")),
        None
    );
    assert_eq!(watch.score(), WAIT_TALK_POINTS);
}

/// Two different wait-narrating messages still fire on their own (the dedup is
/// about exact repeats, not about the waiting rule itself).
#[test]
fn e_fires_on_two_different_wait_messages() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        watch.reasoning(Some("Wait. I will wait for the completion notice.")),
        None
    );
    assert_eq!(bash(&mut watch, "echo noop", "noop"), None);
    assert_eq!(
        watch.reasoning(Some("Wait. I am still waiting for it.")),
        None
    );
    assert_eq!(watch.score(), WAIT_TALK_POINTS);
}

/// The messages must be CONSECUTIVE: an ordinary message in between breaks the
/// streak.
#[test]
fn e_needs_consecutive_wait_talk_messages() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        watch.reasoning(Some("Wait. I will wait for the notice.")),
        None
    );
    assert_eq!(bash(&mut watch, "echo noop", "noop"), None);
    assert_eq!(
        watch.reasoning(Some("Now let me look at the borrow check.")),
        None
    );
    assert_eq!(
        watch.reasoning(Some("Wait. I will wait for the notice again.")),
        None
    );
}

#[test]
fn e_ignores_a_single_wait_in_one_message() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(watch.reasoning(Some("Wait.")), None);
    assert_eq!(watch.reasoning(Some("I'll wait.")), None);
    // A message that never mentions waiting at all is not sustained talk.
    assert_eq!(
        watch.reasoning(Some("I will not wait, just check once.")),
        None
    );
}

#[test]
fn e_resets_after_real_work() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        watch.reasoning(Some("Wait. I need to wait for the notice.")),
        None
    );
    // A real command is progress: the waiting habit starts over.
    assert_eq!(bash(&mut watch, "cargo build", "compiled"), None);
    assert_eq!(
        watch.reasoning(Some("Wait. I still need to wait for the notice.")),
        None
    );
}

/// Detector F: the real corpus family — a different path every time, the same
/// failure every time. The third one (in a turn) arms exactly one notice.
#[test]
fn f_fires_on_the_third_same_error_from_different_paths() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let error = "read failed: No such file or directory (os error 2)";
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"~/a.rs"}"#, error),
        None
    );
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"/b.rs"}"#, error),
        None
    );
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"c.rs"}"#, error),
        None
    );
    assert_eq!(watch.score(), SAME_ERROR_POINTS);
    // The chain keeps counting, so the same family gets no second notice.
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"d.rs"}"#, error),
        None
    );
}

/// A success is progress: it clears the failure chain.
#[test]
fn f_stays_silent_when_a_success_interrupts_the_failures() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    let error = "read failed: No such file or directory (os error 2)";
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"a.rs"}"#, error),
        None
    );
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"b.rs"}"#, error),
        None
    );
    assert_eq!(
        call(&mut watch, "read_file", r#"{"path":"c.rs"}"#, "fn c() {}"),
        None
    );
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"d.rs"}"#, error),
        None
    );
}

/// Different failures are different failures: an errno change is not a repeat,
/// and a different tool never accumulates with this one.
#[test]
fn f_keeps_different_errors_and_tools_apart() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"a"}"#, "os error 2"),
        None
    );
    assert_eq!(
        failed(&mut watch, "read_file", r#"{"path":"b"}"#, "os error 3"),
        None
    );
    assert_eq!(
        failed(&mut watch, "bash", r#"{"command":"cat a"}"#, "os error 3"),
        None
    );
    assert_eq!(
        failed(&mut watch, "bash", r#"{"command":"cat b"}"#, "os error 3"),
        None
    );
}

/// A background launch is not a blocking wait: `bash background: true` with a
/// sleep inside never feeds C.
#[test]
fn c_ignores_a_backgrounded_sleep() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(
        bash_launch(
            &mut watch,
            "sleep 60",
            "started background task 1: sleep 60"
        ),
        None
    );
    assert_eq!(
        bash_launch(
            &mut watch,
            "sleep 90",
            "started background task 2: sleep 90"
        ),
        None
    );
    assert_eq!(
        watch.observe("bash", r#"{"command":"sleep 5"}"#, "ok", false, false),
        None
    );
}

/// The wait stem scanner counts `wait`, `waits`, `waiting` and `waited`, and
/// only at a word boundary.
#[test]
fn wait_stems_counts_the_stem_at_word_boundaries() {
    assert_eq!(wait_stems("wait"), 1);
    assert_eq!(wait_stems("Wait. Waiting. It waits, it waited."), 4);
    assert_eq!(wait_stems("await a waiter"), 0);
    assert_eq!(wait_stems("no waiting here"), 1);
}

/// Two signals on one call cross together: the second identical sleep hits A
/// (+2) and C (+1), and the hit that reaches NOTICE_AT names the notice.
#[test]
fn a_repeated_sleep_hits_a_and_c_and_sends_one_notice() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), None);
    assert_eq!(
        bash(&mut watch, "sleep 30", "ok"),
        Some(Notice::Sleep),
        "A and C together cross the threshold"
    );
    assert_eq!(watch.score(), REPEAT_POINTS + SLEEP_POINTS);
    // A third identical sleep keeps counting A and B, but the latch holds.
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), None);
}

/// After the turn's one notice, a later hit still adds its points but can
/// never send a second notice in the same turn.
#[test]
fn the_turn_latch_caps_delivery_at_one_notice() {
    let mut watch = PollWatch::default();
    watch.start_turn();
    // A and C cross on the second identical sleep.
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), None);
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), Some(Notice::Sleep));
    let crossed = watch.score();
    // The third call is a later hit (D is due on the third no-op; B on the
    // third shape): it adds points but the latch holds.
    assert_eq!(bash(&mut watch, "sleep 30", "ok"), None);
    assert!(watch.score() > crossed, "the later hit still scores");
}

/// Every detector maps to the constant text that describes what it observed.
#[test]
fn every_detector_maps_to_its_own_text() {
    assert_eq!(Notice::Repeat.text(), REPEAT_CALL_NOTICE);
    assert_eq!(Notice::Shape.text(), REPEAT_SHAPE_NOTICE);
    assert_eq!(Notice::Sleep.text(), WAIT_COMMAND_NOTICE);
    assert_eq!(Notice::Noop.text(), WAIT_COMMAND_NOTICE);
    assert_eq!(Notice::WaitTalk.text(), WAIT_TALK_NOTICE);
    assert_eq!(Notice::SameError.text(), SAME_ERROR_NOTICE);
    assert_eq!(Notice::Window.text(), WINDOW_REPEAT_NOTICE);
    assert_eq!(Notice::Turn.text(), WINDOW_REPEAT_NOTICE);
    let cited = Notice::Window.cited_text(2, None);
    assert!(cited.starts_with(WINDOW_REPEAT_NOTICE), "{cited}");
    assert!(cited.contains("round 2"), "{cited}");
}

/// The texts stay short, ASCII, and free of pleading.
#[test]
fn notice_texts_are_short_plain_and_concrete() {
    for text in [
        REPEAT_CALL_NOTICE,
        REPEAT_SHAPE_NOTICE,
        WAIT_COMMAND_NOTICE,
        WAIT_TALK_NOTICE,
        WINDOW_REPEAT_NOTICE,
    ] {
        assert!(
            text.chars().count() <= 300,
            "{} chars: {text}",
            text.chars().count()
        );
        assert!(text.is_ascii(), "{text}");
        assert!(!text.to_ascii_lowercase().contains("please"), "{text}");
    }
}

/// A tool that answers every call with the same fixed text (or fixed error).
struct FixedTool {
    name: &'static str,
    text: String,
    is_error: bool,
}

impl FixedTool {
    fn ok(name: &'static str, text: &str) -> Box<dyn Tool> {
        Box::new(Self {
            name,
            text: text.into(),
            is_error: false,
        })
    }

    fn err(name: &'static str, text: String) -> Box<dyn Tool> {
        Box::new(Self {
            name,
            text,
            is_error: true,
        })
    }
}

#[async_trait]
impl Tool for FixedTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "test only".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        if self.is_error {
            Err(self.text.clone())
        } else {
            Ok(ToolOutput::text(self.text.clone()))
        }
    }
}

struct ScriptedModel {
    replies: Vec<AssistantMessage>,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
}

#[async_trait]
impl Model for ScriptedModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.requests.lock().unwrap().push(messages.to_vec());
        Ok((self.replies.remove(0), None))
    }
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

fn assistant(calls: Vec<ToolCall>, reasoning: Option<&str>) -> AssistantMessage {
    AssistantMessage {
        content: None,
        tool_calls: calls,
        reasoning: reasoning.map(Into::into),
    }
}

fn answer(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: Some(text.into()),
        tool_calls: vec![],
        reasoning: None,
    }
}

/// Run one prompt through the REAL production path: `SessionRunner`, the loop a
/// main session and every subagent actually take. `Agent::run` is a direct-API
/// path no session uses, which is exactly why the detectors live in the runner.
/// Returns the durable entries the turn wrote and the session's event log.
async fn run_turn(
    model: Box<dyn Model>,
    tools: Vec<Box<dyn Tool>>,
    context_window: Option<u64>,
) -> (Vec<SessionEntry>, Vec<AgentEvent>) {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut agent = Agent::new(model, tools);
    if let Some(window) = context_window {
        agent.set_context_window(window);
    }
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "poll-live".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("poll".into()));
    tokio::time::timeout(std::time::Duration::from_secs(30), task.join())
        .await
        .expect("the session did not finish its turn")
        .expect("the session task panicked");
    let entries = SessionStore::Jsonl
        .load(temp.path(), "poll-live")
        .await
        .expect("load the committed session")
        .entries;
    (entries, handle.snapshot())
}

/// How many committed `SessionEntry::Notice` entries start with this text.
fn notices(entries: &[SessionEntry], text: &str) -> usize {
    entries
        .iter()
        .filter(|entry| matches!(entry, SessionEntry::Notice { text: notice } if notice.starts_with(text)))
        .count()
}

/// The one notice entry whose text starts with this body.
fn notice_text(entries: &[SessionEntry], body: &str) -> Option<String> {
    entries.iter().find_map(|entry| match entry {
        SessionEntry::Notice { text } if text.starts_with(body) => Some(text.clone()),
        _ => None,
    })
}

/// Positions of the notice inside one provider request (it is user-SHAPED but
/// is never a real user prompt).
fn notice_positions(request: &[Message], text: &str) -> Vec<usize> {
    request
        .iter()
        .enumerate()
        .filter(|(_, message)| {
            matches!(message, Message::User { content, .. } if content.starts_with(text))
        })
        .map(|(index, _)| index)
        .collect()
}

/// The core bug, pinned on the production path: scoring runs in the runner's
/// turn loop, so a main session and every subagent get the one advisory notice
/// as a session EVENT that rides the next request — not a side channel.
#[tokio::test]
async fn runner_emits_one_scored_notice_as_an_event_on_the_next_request() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let arguments = r#"{"command":"git status --short"}"#;
    let model = ScriptedModel {
        replies: vec![
            assistant(
                vec![
                    tool_call("c1", "bash", arguments),
                    tool_call("c2", "bash", arguments),
                    tool_call("c3", "bash", arguments),
                ],
                None,
            ),
            answer("done"),
        ],
        requests: requests.clone(),
    };
    let (entries, events) =
        run_turn(Box::new(model), vec![FixedTool::ok("bash", "clean")], None).await;

    // Three identical calls: A (+2) then G (+1) cross NOTICE_AT once, and the
    // hit that crosses (G) names the turn's one notice.
    assert_eq!(notices(&entries, WINDOW_REPEAT_NOTICE), 1);
    assert_eq!(notices(&entries, REPEAT_CALL_NOTICE), 0);
    // A durable Notice entry, never a user message.
    assert!(
        !entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Message {
                message: Message::User { content, .. }
            } if content.starts_with(WINDOW_REPEAT_NOTICE)
        )),
        "{entries:?}"
    );
    // It is a session event on the one fanout path.
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::Notice(text) if text.starts_with(WINDOW_REPEAT_NOTICE)
        )),
        "{events:?}"
    );
    // It rides the NEXT request, after the whole tool batch.
    let requests = requests.lock().unwrap();
    let request = &requests[1];
    let positions = notice_positions(request, WINDOW_REPEAT_NOTICE);
    let last_tool = request
        .iter()
        .rposition(|message| matches!(message, Message::Tool { .. }))
        .expect("tool results in the second request");
    assert_eq!(positions, vec![last_tool + 1], "{request:?}");
}

/// Intercepted calls are part of the scored call sequence: two identical
/// reads, twelve intercepted `get_goal` calls, then the same read must not be
/// G's third occurrence. (The twelve get_goal calls here are real, distinct
/// error results, so they advance the window without matching each other.)
#[tokio::test]
async fn intercepted_calls_advance_the_window_so_reads_do_not_repeat() {
    let arguments = r#"{"path":"a.rs"}"#;
    let mut calls = vec![
        tool_call("r1", "read_file", arguments),
        tool_call("r2", "read_file", arguments),
    ];
    for index in 0..12 {
        calls.push(tool_call(
            &format!("g{index}"),
            "get_goal",
            &format!(r#"{{"unknown_{index}":true}}"#),
        ));
    }
    calls.push(tool_call("r3", "read_file", arguments));
    let model = ScriptedModel {
        replies: vec![assistant(calls, None), answer("done")],
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let (entries, _) = run_turn(
        Box::new(model),
        vec![FixedTool::ok("read_file", "same")],
        None,
    )
    .await;
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Notice { .. })),
        "the reads are separated by twelve intercepted calls: {entries:?}"
    );
}

/// The evidence a notice carries is a reference to the events — round index,
/// tool name, arguments digest — and never an excerpt of tool output: the model
/// already holds the real result, and a clipped copy would misreport it.
#[tokio::test]
async fn repeat_notice_cites_the_event_and_never_pastes_the_result() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let arguments = r#"{"command":"cat build.log"}"#;
    let huge = format!("{}TAIL-OF-THE-REAL-RESULT", "x".repeat(4_000));
    let model = ScriptedModel {
        replies: vec![
            assistant(
                vec![
                    tool_call("c1", "bash", arguments),
                    tool_call("c2", "bash", arguments),
                    tool_call("c3", "bash", arguments),
                ],
                None,
            ),
            answer("done"),
        ],
        requests: requests.clone(),
    };
    let (entries, _) = run_turn(Box::new(model), vec![FixedTool::ok("bash", &huge)], None).await;

    let text = notice_text(&entries, WINDOW_REPEAT_NOTICE).expect("one crossing notice");
    assert!(text.starts_with(WINDOW_REPEAT_NOTICE));
    // The events it observed: the round of the turn, the tool, the arguments.
    assert!(text.contains("round 1"), "{text}");
    assert!(text.contains("tool bash"), "{text}");
    assert!(
        text.contains(&arguments_digest(arguments)),
        "the citation names the call's arguments: {text}"
    );
    // Never the result, clipped or otherwise.
    assert!(!text.contains("xxxx"), "{text}");
    assert!(!text.contains("TAIL-OF-THE-REAL-RESULT"), "{text}");
    assert!(
        text.chars().count() < 600,
        "{} chars: {text}",
        text.chars().count()
    );
}

/// The shipped unchanged-snapshot poll guard owns a repeated poll: every result
/// it answered is kept out of the detectors, so the same repetition never gets
/// two advisories. The two guard answers below are byte-identical, which would
/// otherwise be detector A's first repeat.
#[tokio::test]
async fn the_poll_guard_owns_a_repeated_poll_so_only_one_advisory_is_emitted() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let guarded = format!("{SNAPSHOT}\n\n{POLL_GUARD_ERROR}");
    let model = ScriptedModel {
        replies: vec![
            assistant(
                vec![
                    tool_call("c1", "get_background_tasks", "{}"),
                    tool_call("c2", "get_background_tasks", "{}"),
                    tool_call("c3", "get_background_tasks", "{}"),
                ],
                None,
            ),
            answer("done"),
        ],
        requests: requests.clone(),
    };
    let (entries, _) = run_turn(
        Box::new(model),
        vec![FixedTool::err("get_background_tasks", guarded)],
        None,
    )
    .await;

    // Exactly one mechanism advised the loop: the guard, in its own results.
    assert_eq!(notices(&entries, REPEAT_CALL_NOTICE), 0);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::Notice { .. }))
            .count(),
        0,
        "the detector must stay silent when the shipped guard answered: {entries:?}"
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                entry,
                SessionEntry::Message {
                    message: Message::Tool { content, .. }
                } if content.contains(POLL_GUARD_ERROR)
            ))
            .count(),
        3,
        "the guard answered every unchanged poll"
    );
    let requests = requests.lock().unwrap();
    assert!(notice_positions(&requests[1], REPEAT_CALL_NOTICE).is_empty());
}

/// Detector C reaches the model the same way: two sleeps in one turn arm one
/// advisory notice on the next request, and the turn still finishes.
#[tokio::test]
async fn sleep_wait_notice_rides_the_next_request() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![
            assistant(
                vec![
                    tool_call("c1", "bash", r#"{"command":"sleep 30; echo ok"}"#),
                    // Identical to c1: A (+2) and C (+1) cross together.
                    tool_call("c2", "bash", r#"{"command":"sleep 30; echo ok"}"#),
                ],
                None,
            ),
            answer("done"),
        ],
        requests: requests.clone(),
    };
    let (entries, _) = run_turn(Box::new(model), vec![FixedTool::ok("bash", "ok")], None).await;

    assert_eq!(notices(&entries, WAIT_COMMAND_NOTICE), 1);
    let requests = requests.lock().unwrap();
    assert_eq!(notice_positions(&requests[1], WAIT_COMMAND_NOTICE).len(), 1);
}

/// Detector E observes the round's reasoning at the model-call boundary, so
/// sustained waiting talk arms exactly one notice on the next request; it cites
/// its round, never a tool result.
#[tokio::test]
async fn wait_talk_notice_rides_the_next_request() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![
            // Two identical polls: A (+2) and the poll corroboration E needs.
            assistant(
                vec![
                    tool_call("c1", "get_background_tasks", "{}"),
                    tool_call("c2", "get_background_tasks", "{}"),
                ],
                Some("Wait. I need to wait for the completion notice."),
            ),
            // The second wait-talk message is E's hit (+1): 3, the crossing.
            assistant(
                vec![tool_call("c3", "get_background_tasks", "{}")],
                Some("Wait. I will wait for the notice again."),
            ),
            answer("done"),
        ],
        requests: requests.clone(),
    };
    let (entries, _) = run_turn(
        Box::new(model),
        vec![FixedTool::ok("get_background_tasks", SNAPSHOT)],
        None,
    )
    .await;

    assert_eq!(notices(&entries, WAIT_TALK_NOTICE), 1);
    assert_eq!(notices(&entries, WAIT_COMMAND_NOTICE), 0);
    assert_eq!(notices(&entries, REPEAT_SHAPE_NOTICE), 0);
    let text = notice_text(&entries, WAIT_TALK_NOTICE).expect("one wait-talk notice");
    assert!(text.contains("round 2"), "{text}");
    let requests = requests.lock().unwrap();
    assert_eq!(notice_positions(&requests[2], WAIT_TALK_NOTICE).len(), 1);
}

/// A scripted model that also reports token usage per reply: a reply whose
/// input fills the context window makes the runner auto-compact before that
/// round's tool calls run.
struct MeteredModel {
    replies: Vec<(AssistantMessage, Option<Usage>)>,
}

#[async_trait]
impl Model for MeteredModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        Ok(self.replies.remove(0))
    }
}

fn usage(input_tokens: u64) -> Option<Usage> {
    Some(Usage {
        input_tokens,
        ..Usage::default()
    })
}

/// A compaction replaces the rounds a notice would cite, so the evidence is
/// dropped: the byte-identical poll after it is the FIRST observation, not a
/// repeat, and that poll cannot cite a round that no longer exists.
#[tokio::test]
async fn a_compaction_drops_the_evidence_of_the_rounds_it_replaced() {
    let poll = || assistant(vec![tool_call("c1", "get_background_tasks", "{}")], None);
    let model = MeteredModel {
        replies: vec![
            (poll(), usage(10)),
            // 900 of a 1000-token window: ≥80%, so the runner auto-compacts
            // before this round's poll executes.
            (poll(), usage(900)),
            (answer("summary of the compacted history"), None),
            (answer("done"), None),
        ],
    };
    let (entries, _) = run_turn(
        Box::new(model),
        vec![FixedTool::ok("get_background_tasks", SNAPSHOT)],
        Some(1000),
    )
    .await;

    assert!(
        entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. })),
        "the auto-compaction ran: {entries:?}"
    );
    assert_eq!(
        notices(&entries, REPEAT_CALL_NOTICE),
        0,
        "the round the repeat would cite was compacted away: {entries:?}"
    );
}

/// A model that parks inside the model call with index `block_at` until
/// released, so a `/model` switch can be queued while that call is in flight.
struct BlockingModel {
    replies: Vec<AssistantMessage>,
    block_at: usize,
    calls: usize,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Model for BlockingModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        if self.calls == self.block_at {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.calls += 1;
        Ok((self.replies.remove(0), None))
    }
}

/// Switching the model replaces the context the notices cite, so the evidence
/// is dropped: the identical poll the new model sees is its FIRST observation,
/// not a repeat of a round only the old model ever saw.
#[tokio::test]
async fn a_model_switch_drops_the_evidence_of_rounds_the_new_model_never_saw() {
    let temp = tempfile::tempdir().expect("tempdir");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let old = BlockingModel {
        replies: vec![
            assistant(vec![tool_call("c1", "get_background_tasks", "{}")], None),
            assistant(vec![tool_call("c2", "get_background_tasks", "{}")], None),
        ],
        block_at: 1,
        calls: 0,
        entered: entered.clone(),
        release: release.clone(),
    };
    let agent = Agent::new(
        Box::new(old),
        vec![FixedTool::ok("get_background_tasks", SNAPSHOT)],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "poll-live".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("poll".into()));
    // Round 2's provider call is in flight: the switch lands before its tool
    // batch runs, so every round of this turn belongs to the old model.
    entered.notified().await;
    handle.switch_model(
        "replacement",
        Box::new(ScriptedModel {
            replies: vec![answer("done")],
            requests: Arc::new(Mutex::new(Vec::new())),
        }),
        None,
    );
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(30), task.join())
        .await
        .expect("the switched session did not finish its turn")
        .expect("the session task panicked");

    let entries = SessionStore::Jsonl
        .load(temp.path(), "poll-live")
        .await
        .expect("load the committed session")
        .entries;
    assert_eq!(
        notices(&entries, REPEAT_CALL_NOTICE),
        0,
        "the rounds the repeat would cite were never in the new model's context: {entries:?}"
    );
}
