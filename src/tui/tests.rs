use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{KeyEvent, KeyModifiers};

use super::*;
use crate::config::InputKeys;
use crate::config::SandboxPolicy;
use crate::tools::new_exit_slot;
use ratatui::buffer::CellDiffOption;

/// Test helper: attach with default metadata, mirroring the old 3-arg
/// signature for minimal test churn.
fn attach_test(state: &mut TuiState, id: u64, label: &str, handle: RunnerHandle) {
    let snapshot = handle.snapshot();
    let status = handle.status();
    state.attach(
        id,
        label.into(),
        handle,
        String::new(),
        None,
        String::new(),
        String::new(),
        None,
        snapshot,
        status,
    );
}

#[tokio::test]
async fn main_waiting_submission_is_call_id_bound_and_preserves_conflicts() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let request = crate::runner::UserInputRequest {
        call_id: "main-call".into(),
        questions: vec![crate::runner::UserQuestion {
            id: "q".into(),
            prompt: "?".into(),
            options: Vec::new(),
            free_text: false,
        }],
    };
    emitter.set_status(SessionStatus::WaitingInput(request));
    let mut state = TuiState::default();
    state.input.insert("你好");
    state.input.cursor = 1;
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
    let mut events =
        futures_util::stream::iter(Vec::<Result<crossterm::event::Event, std::io::Error>>::new())
            .peekable();
    let sessions = Sessions::default();
    let (sender, _receiver) = mpsc::unbounded_channel();
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("main-call".into()), "claimed".into()),
        crate::runner::PromptSubmission::Answered
    );
    let _ = commands.try_recv();
    assert!(matches!(
        handle_pressed_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
            &handle,
            &handle.status(),
            &sessions,
            &sender,
            &mut terminal,
            &mut events
        )
        .await
        .unwrap(),
        KeyHandled::Continue
    ));
    assert_eq!(state.input.text, "你好");
    assert_eq!(state.input.cursor, 1);
    assert!(commands.try_recv().is_err());
}

#[tokio::test]
async fn main_waiting_submission_routes_matching_answer_through_key_handler() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let request = crate::runner::UserInputRequest {
        call_id: "main-call".into(),
        questions: vec![crate::runner::UserQuestion {
            id: "q".into(),
            prompt: "?".into(),
            options: Vec::new(),
            free_text: false,
        }],
    };
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    let mut state = TuiState::default();
    // The main loop always projects the status BEFORE it handles a key; the
    // answer is submitted under the id captured there.
    project_main_status(&mut state, &SessionStatus::WaitingInput(request));
    state.input.insert("answer");
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
    let mut events =
        futures_util::stream::iter(Vec::<Result<crossterm::event::Event, std::io::Error>>::new())
            .peekable();
    let sessions = Sessions::default();
    let (sender, _receiver) = mpsc::unbounded_channel();
    handle_pressed_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        &handle,
        &handle.status(),
        &sessions,
        &sender,
        &mut terminal,
        &mut events,
    )
    .await
    .unwrap();
    assert!(
        matches!(commands.try_recv(), Ok(crate::runner::SessionCommand::Answer { call_id, .. }) if call_id == "main-call")
    );
}

/// A pending question with fixed options turns the input box into a
/// selectable list: ↑/↓ move the highlight, Enter and 1..9 submit the right
/// option id through the one `submit_prompt_with_call_id` path.
#[tokio::test]
async fn main_option_question_moves_selection_and_submits_the_chosen_id() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let request = option_request();
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    let mut state = TuiState::default();
    project_main_status(&mut state, &SessionStatus::WaitingInput(request.clone()));
    assert_eq!(state.waiting_options.len(), 2);
    assert_eq!(state.waiting_selection, 0);
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
    let mut events =
        futures_util::stream::iter(Vec::<Result<crossterm::event::Event, std::io::Error>>::new())
            .peekable();
    let sessions = Sessions::default();
    let (sender, _receiver) = mpsc::unbounded_channel();
    // Same call the pre-draw urgent peek and the select branch share.
    macro_rules! press {
        ($code:expr) => {
            handle_pressed_key(
                &mut state,
                KeyEvent::new($code, KeyModifiers::empty()),
                &handle,
                &handle.status(),
                &sessions,
                &sender,
                &mut terminal,
                &mut events,
            )
            .await
            .unwrap()
        };
    }
    // ↑/↓ only move the highlight; they never submit and never wrap past the
    // ends (the list owns the key, so the scrollback does not move).
    press!(KeyCode::Down);
    assert_eq!(state.waiting_selection, 1);
    press!(KeyCode::Down);
    assert_eq!(state.waiting_selection, 1);
    assert!(commands.try_recv().is_err());
    press!(KeyCode::Up);
    assert_eq!(state.waiting_selection, 0);
    press!(KeyCode::Down);
    // Enter submits the HIGHLIGHTED option's id.
    press!(KeyCode::Enter);
    match commands.try_recv().unwrap() {
        crate::runner::SessionCommand::Answer {
            call_id,
            answers,
            option,
        } => {
            assert_eq!(call_id, "perm-call");
            assert_eq!(
                option.as_deref(),
                Some("deny"),
                "the id travels with the answer"
            );
            assert_eq!(
                answers,
                vec![("perm".to_owned(), "Selected option: deny (拒绝)".to_owned())]
            );
        }
        _ => panic!("expected the structured answer command"),
    }
    // Digits are 1-based shortcuts that select and submit in one keystroke.
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    project_main_status(&mut state, &SessionStatus::WaitingInput(request.clone()));
    press!(KeyCode::Char('1'));
    assert_eq!(state.waiting_selection, 0);
    match commands.try_recv().unwrap() {
        crate::runner::SessionCommand::Answer { answers, .. } => assert_eq!(
            answers,
            vec![(
                "perm".to_owned(),
                "Selected option: allow-once (允许一次)".to_owned()
            )]
        ),
        _ => panic!("expected the structured answer command"),
    }
    // Printable keys must not accumulate into the invisible free-text buffer.
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    project_main_status(&mut state, &SessionStatus::WaitingInput(request.clone()));
    press!(KeyCode::Char('x'));
    assert!(state.input.text.is_empty());
    assert!(commands.try_recv().is_err());
}

/// One key press against the main view, with the terminal/event-stream/registry
/// the handler only needs to accept the key. Returns the handler's outcome so a
/// test can assert on Esc's "leave the view" meaning.
async fn press_main(state: &mut TuiState, handle: &RunnerHandle, code: KeyCode) -> KeyHandled {
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
    let mut events =
        futures_util::stream::iter(Vec::<Result<crossterm::event::Event, std::io::Error>>::new())
            .peekable();
    let sessions = Sessions::default();
    let (sender, _receiver) = mpsc::unbounded_channel();
    handle_pressed_key(
        state,
        KeyEvent::new(code, KeyModifiers::empty()),
        handle,
        &handle.status(),
        &sessions,
        &sender,
        &mut terminal,
        &mut events,
    )
    .await
    .unwrap()
}

/// On a `free_text` question a digit is an ordinary character, not a shortcut:
/// a typed answer may START with one (option 2 must not be submitted behind the
/// user's back), while a strict question keeps the 1..9 shortcuts.
#[tokio::test]
async fn main_free_text_question_types_a_leading_digit_instead_of_picking_it() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let request = free_text_option_request();
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    let mut state = TuiState::default();
    project_main_status(&mut state, &SessionStatus::WaitingInput(request));
    press_main(&mut state, &handle, KeyCode::Char('2')).await;
    assert_eq!(state.waiting_text, "2", "the digit is typed, not submitted");
    assert!(
        commands.try_recv().is_err(),
        "no option is approved by typing a digit"
    );
    assert_eq!(
        state.waiting_selection, 0,
        "the highlight never moved to the digit's option"
    );
    press_main(&mut state, &handle, KeyCode::Enter).await;
    match commands.try_recv().unwrap() {
        crate::runner::SessionCommand::Answer {
            answers, option, ..
        } => {
            assert_eq!(option, None, "a typed digit answer names no option");
            assert_eq!(answers, vec![("perm".to_owned(), "2".to_owned())]);
        }
        _ => panic!("expected the structured answer command"),
    }

    // The same key on a strict question still picks option 1 in one keystroke.
    let strict = option_request();
    emitter.set_status(SessionStatus::WaitingInput(strict.clone()));
    project_main_status(&mut state, &SessionStatus::WaitingInput(strict));
    press_main(&mut state, &handle, KeyCode::Char('1')).await;
    assert!(
        state.waiting_text.is_empty(),
        "a strict question has no text mode"
    );
    match commands.try_recv().unwrap() {
        crate::runner::SessionCommand::Answer { option, .. } => {
            assert_eq!(option.as_deref(), Some("allow-once"))
        }
        _ => panic!("expected the structured answer command"),
    }
}

/// A `free_text` option question (the producer said the options are
/// suggestions) also takes the human's own words: a printable key starts a
/// typed answer and Enter submits it through the same
/// `submit_prompt_with_call_id` path, with no option id attached.
#[tokio::test]
async fn main_free_text_option_question_submits_a_typed_answer() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let request = free_text_option_request();
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    let mut state = TuiState::default();
    project_main_status(&mut state, &SessionStatus::WaitingInput(request));
    assert!(state.waiting_free_text);
    press_main(&mut state, &handle, KeyCode::Char('华')).await;
    press_main(&mut state, &handle, KeyCode::Char('南')).await;
    assert_eq!(state.waiting_text, "华南");
    assert!(
        state.input.text.is_empty(),
        "the inert composer must not collect the answer"
    );
    assert!(commands.try_recv().is_err(), "typing submits nothing");
    press_main(&mut state, &handle, KeyCode::Enter).await;
    match commands.try_recv().unwrap() {
        crate::runner::SessionCommand::Answer {
            call_id,
            answers,
            option,
        } => {
            assert_eq!(call_id, "perm-call");
            assert_eq!(option, None, "a typed answer names no option");
            assert_eq!(answers, vec![("perm".to_owned(), "华南".to_owned())]);
        }
        _ => panic!("expected the structured answer command"),
    }
    assert!(
        state.waiting_text.is_empty(),
        "the accepted answer clears the typed buffer"
    );
}

/// Backspace eats the typed answer and, once it is empty, hands the keys back
/// to the option list: Enter then submits the highlighted id.
#[tokio::test]
async fn main_free_text_backspace_to_empty_returns_the_keys_to_the_options() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let request = free_text_option_request();
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    let mut state = TuiState::default();
    project_main_status(&mut state, &SessionStatus::WaitingInput(request));
    press_main(&mut state, &handle, KeyCode::Down).await;
    assert_eq!(state.waiting_selection, 1);
    press_main(&mut state, &handle, KeyCode::Char('n')).await;
    assert_eq!(state.waiting_text, "n");
    press_main(&mut state, &handle, KeyCode::Backspace).await;
    assert!(state.waiting_text.is_empty());
    assert!(commands.try_recv().is_err(), "editing submits nothing");
    press_main(&mut state, &handle, KeyCode::Enter).await;
    match commands.try_recv().unwrap() {
        crate::runner::SessionCommand::Answer {
            answers, option, ..
        } => {
            assert_eq!(option.as_deref(), Some("deny"));
            assert_eq!(
                answers,
                vec![("perm".to_owned(), "Selected option: deny (拒绝)".to_owned())]
            );
        }
        _ => panic!("expected the structured answer command"),
    }
}

/// Esc edits the started answer instead of leaving the view; with nothing
/// typed it keeps its usual meaning.
#[tokio::test]
async fn main_free_text_esc_clears_the_typed_answer_before_leaving() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let request = free_text_option_request();
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    let mut state = TuiState::default();
    project_main_status(&mut state, &SessionStatus::WaitingInput(request));
    press_main(&mut state, &handle, KeyCode::Char('a')).await;
    assert_eq!(state.waiting_text, "a");
    assert!(matches!(
        press_main(&mut state, &handle, KeyCode::Esc).await,
        KeyHandled::Continue
    ));
    assert!(state.waiting_text.is_empty());
    assert!(commands.try_recv().is_err(), "the ask is still open");
    assert!(
        matches!(
            press_main(&mut state, &handle, KeyCode::Esc).await,
            KeyHandled::Exit
        ),
        "with nothing typed Esc still leaves the view"
    );
}

/// A strict question (ACP permission) is untouched: no text mode, printable
/// keys stay swallowed, Esc keeps leaving, and Enter still submits the
/// highlighted option id.
#[tokio::test]
async fn main_strict_option_question_never_enters_text_mode() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let request = option_request();
    assert!(!request.questions[0].free_text);
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    let mut state = TuiState::default();
    project_main_status(&mut state, &SessionStatus::WaitingInput(request));
    assert!(!state.waiting_free_text);
    press_main(&mut state, &handle, KeyCode::Char('x')).await;
    assert!(state.waiting_text.is_empty(), "no text answer is collected");
    assert!(state.input.text.is_empty(), "nor the invisible composer");
    assert!(commands.try_recv().is_err());
    assert!(matches!(
        press_main(&mut state, &handle, KeyCode::Esc).await,
        KeyHandled::Exit
    ));
    press_main(&mut state, &handle, KeyCode::Enter).await;
    match commands.try_recv().unwrap() {
        crate::runner::SessionCommand::Answer { option, .. } => {
            assert_eq!(option.as_deref(), Some("allow-once"))
        }
        _ => panic!("expected the structured answer command"),
    }
}

/// A key is answered with the call id the rendered list was CAPTURED with,
/// never the one that happens to be live: another frontend can answer ask A
/// and ask B can open before the next redraw, and a key meant for A must never
/// approve B.
#[tokio::test]
async fn main_option_submission_uses_the_captured_call_id_not_the_live_one() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let shown = option_request();
    emitter.set_status(SessionStatus::WaitingInput(shown.clone()));
    let mut state = TuiState::default();
    project_main_status(&mut state, &SessionStatus::WaitingInput(shown.clone()));
    assert_eq!(state.waiting_call_id.as_deref(), Some("perm-call"));
    // Ask B opens before the redraw: the screen still shows A's list.
    let fresh = crate::runner::UserInputRequest {
        call_id: "perm-call-2".into(),
        questions: shown.questions.clone(),
    };
    emitter.set_status(SessionStatus::WaitingInput(fresh.clone()));
    assert!(
        matches!(
            &*handle.status().borrow(),
            SessionStatus::WaitingInput(request) if request.call_id == "perm-call-2"
        ),
        "the live question is B"
    );

    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
    let mut events =
        futures_util::stream::iter(Vec::<Result<crossterm::event::Event, std::io::Error>>::new())
            .peekable();
    let sessions = Sessions::default();
    let (sender, _receiver) = mpsc::unbounded_channel();
    handle_pressed_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        &handle,
        &handle.status(),
        &sessions,
        &sender,
        &mut terminal,
        &mut events,
    )
    .await
    .unwrap();
    // The key answers A, the ask the user was looking at. A is no longer open,
    // so the runner refuses it — and B is never answered with A's option.
    assert!(
        commands.try_recv().is_err(),
        "a key meant for A must never approve the live ask B"
    );
    // Proof that B was untouched: it is still answerable with its own id.
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("perm-call-2".into()), "deny".into()),
        crate::runner::PromptSubmission::Answered
    );
    match commands.try_recv().unwrap() {
        crate::runner::SessionCommand::Answer { call_id, .. } => {
            assert_eq!(call_id, "perm-call-2")
        }
        _ => panic!("expected the structured answer command"),
    }

    // Once B is drawn, the capture follows it.
    project_main_status(&mut state, &SessionStatus::WaitingInput(fresh));
    assert_eq!(state.waiting_call_id.as_deref(), Some("perm-call-2"));
}

/// The typed answer of a `free_text` option question renders on its own row
/// under the list, so typing is never invisible while the options stay on
/// screen.
#[test]
fn draw_shows_the_typed_answer_row_under_the_free_text_options() {
    let mut state = TuiState {
        waiting_question: Some("Allow?".into()),
        waiting_options: option_request().questions[0].options.clone(),
        waiting_free_text: true,
        waiting_text: "华南".into(),
        ..Default::default()
    };
    let backend = ratatui::backend::TestBackend::new(60, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    draw(&mut terminal, &mut state).unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..24)
        .map(|y| {
            (0..60)
                .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect();
    let squashed: Vec<String> = rows.iter().map(|row| row.replace(' ', "")).collect();
    let first = squashed
        .iter()
        .position(|row| row.contains("1.允许一次"))
        .unwrap_or_else(|| panic!("option 1 not drawn: {rows:?}"));
    let typed = squashed
        .iter()
        .position(|row| row.contains("回答:华南"))
        .unwrap_or_else(|| panic!("typed answer row not drawn: {rows:?}"));
    assert_eq!(
        typed,
        first + 2,
        "the typed answer sits under both options: {rows:?}"
    );
    assert!(
        squashed[first + 1].contains("2.拒绝"),
        "the options stay visible: {rows:?}"
    );
}

/// The list replaces the free-text buffer inside the SAME input box; the
/// highlighted row uses the panel's selection background.
#[test]
fn draw_shows_the_pending_option_list_in_the_input_box() {
    let mut state = TuiState {
        waiting_question: Some("Allow?".into()),
        waiting_options: option_request().questions[0].options.clone(),
        waiting_selection: 1,
        ..Default::default()
    };
    let backend = ratatui::backend::TestBackend::new(60, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    draw(&mut terminal, &mut state).unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..12)
        .map(|y| {
            (0..60)
                .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect();
    // TestBackend pads every wide (CJK) glyph with a placeholder cell, so the
    // comparisons run on the space-free row text.
    let squashed: Vec<String> = rows.iter().map(|row| row.replace(' ', "")).collect();
    let first = squashed
        .iter()
        .position(|row| row.contains("1.允许一次"))
        .unwrap_or_else(|| panic!("option 1 not drawn: {rows:?}"));
    let second = squashed
        .iter()
        .position(|row| row.contains("2.拒绝"))
        .unwrap_or_else(|| panic!("option 2 not drawn: {rows:?}"));
    assert_eq!(second, first + 1, "one row per option: {rows:?}");
    assert!(
        rows.iter().any(|row| row.contains("waiting: Allow?")),
        "the question keeps the input-box title: {rows:?}"
    );
    assert!(
        squashed[second].contains("仅此一次"),
        "the description rides on the option row: {:?}",
        rows[second]
    );
    // The highlighted row carries the selection background, the other one the
    // plain panel background.
    let selected_bg = buffer[(1, second as u16)].bg;
    let other_bg = buffer[(1, first as u16)].bg;
    assert_eq!(selected_bg, SOLARIZED_LIGHT.selection);
    assert_ne!(other_bg, SOLARIZED_LIGHT.selection);
}

fn option_request() -> crate::runner::UserInputRequest {
    crate::runner::UserInputRequest {
        call_id: "perm-call".into(),
        questions: vec![crate::runner::UserQuestion {
            id: "perm".into(),
            prompt: "Allow?".into(),
            options: vec![
                crate::runner::UserOption {
                    id: "allow-once".into(),
                    label: "允许一次".into(),
                    description: None,
                },
                crate::runner::UserOption {
                    id: "deny".into(),
                    label: "拒绝".into(),
                    description: Some("仅此一次".into()),
                },
            ],
            free_text: false,
        }],
    }
}

/// A blocking request asking TWO questions, neither with options: the TUI
/// shows one at a time and submits both answers together.
fn two_question_request() -> crate::runner::UserInputRequest {
    crate::runner::UserInputRequest {
        call_id: "multi-call".into(),
        questions: vec![
            crate::runner::UserQuestion {
                id: "region".into(),
                prompt: "部署区域？".into(),
                options: Vec::new(),
                free_text: true,
            },
            crate::runner::UserQuestion {
                id: "note".into(),
                prompt: "还要补充？".into(),
                options: Vec::new(),
                free_text: true,
            },
        ],
    }
}

/// A request asking several questions is answered ONE at a time: the first
/// answer moves to the next question and posts nothing, and the last one
/// submits the complete set in a single `Answer` command (never a partial one).
#[tokio::test]
async fn main_multi_question_request_is_answered_one_at_a_time() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let request = two_question_request();
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    let mut state = TuiState::default();
    project_main_status(&mut state, &SessionStatus::WaitingInput(request));
    assert_eq!(state.waiting_question.as_deref(), Some("部署区域？"));

    for key in [KeyCode::Char('华'), KeyCode::Char('东')] {
        press_main(&mut state, &handle, key).await;
    }
    press_main(&mut state, &handle, KeyCode::Enter).await;
    assert!(
        commands.try_recv().is_err(),
        "the first answer of a batch submits nothing"
    );
    assert_eq!(
        state.waiting_question.as_deref(),
        Some("还要补充？"),
        "the view moves to the next question"
    );
    assert_eq!(state.waiting_answers.len(), 1);

    for key in [KeyCode::Char('没'), KeyCode::Char('有')] {
        press_main(&mut state, &handle, key).await;
    }
    press_main(&mut state, &handle, KeyCode::Enter).await;
    match commands.try_recv().unwrap() {
        crate::runner::SessionCommand::Answer {
            call_id,
            answers,
            option,
        } => {
            assert_eq!(call_id, "multi-call");
            assert_eq!(option, None, "neither question offers options");
            assert_eq!(
                answers,
                vec![
                    ("region".to_owned(), "华东".to_owned()),
                    ("note".to_owned(), "没有".to_owned())
                ],
                "both answers, in the asking order"
            );
        }
        _ => panic!("expected the structured answer command"),
    }
}

/// A batch whose SECOND question is strict (options only): a text answer for it
/// is refused by the runner, which is exactly the retry path this covers.
fn mixed_two_question_request() -> crate::runner::UserInputRequest {
    crate::runner::UserInputRequest {
        call_id: "multi-mixed".into(),
        questions: vec![
            crate::runner::UserQuestion {
                id: "region".into(),
                prompt: "部署区域？".into(),
                options: Vec::new(),
                free_text: true,
            },
            crate::runner::UserQuestion {
                id: "window".into(),
                prompt: "什么时候上线？".into(),
                options: vec![
                    crate::runner::UserOption {
                        id: "today".into(),
                        label: "今天".into(),
                        description: None,
                    },
                    crate::runner::UserOption {
                        id: "tomorrow".into(),
                        label: "明天".into(),
                        description: None,
                    },
                ],
                free_text: false,
            },
        ],
    }
}

/// A refused LAST answer must not be appended twice: the retry has to replace
/// its earlier answer for that question, go back to the question the runner
/// blamed, and then submit the corrected set exactly once. Before the fix the
/// retry pushed the same id again, so every later attempt was refused as a
/// duplicate and the batch could never be answered.
#[tokio::test]
async fn main_multi_question_invalid_answer_is_replaced_not_appended() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let request = mixed_two_question_request();
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    let mut state = TuiState::default();
    project_main_status(&mut state, &SessionStatus::WaitingInput(request));
    assert!(state.answer_waiting("华东".into(), &handle));
    assert_eq!(state.waiting_question.as_deref(), Some("什么时候上线？"));

    // The strict question refuses free text: the runner names the question it
    // refused, and the view returns to it with the earlier answer still held.
    assert!(!state.answer_waiting("下周".into(), &handle));
    assert_eq!(state.waiting_question.as_deref(), Some("什么时候上线？"));
    assert_eq!(state.waiting_index, 1);
    assert_eq!(
        state.waiting_answers,
        vec![("region".to_owned(), "华东".to_owned())],
        "the refused answer is dropped, the earlier one kept"
    );
    assert!(commands.try_recv().is_err(), "nothing was submitted");

    // Fixing it submits the complete set ONCE, with each id exactly once.
    assert!(state.answer_waiting("tomorrow".into(), &handle));
    match commands.try_recv().unwrap() {
        crate::runner::SessionCommand::Answer {
            call_id,
            answers,
            option,
        } => {
            assert_eq!(call_id, "multi-mixed");
            assert_eq!(option, None, "the first question has no options");
            assert_eq!(
                answers,
                vec![
                    ("region".to_owned(), "华东".to_owned()),
                    (
                        "window".to_owned(),
                        "Selected option: tomorrow (明天)".to_owned()
                    ),
                ],
                "one answer per question, in the asking order"
            );
        }
        _ => panic!("expected the structured answer command"),
    }
    assert!(commands.try_recv().is_err(), "the set was submitted once");
}

/// Counter-example for the retry target: the refused answer's TEXT is itself the
/// other question's marker (`question region:`), so the runner's message starts
/// with `question window: ` and quotes `question region:` inside its body. Only
/// the prefix may steer the retry — matching the body would re-ask question 1
/// and discard its correct answer.
#[tokio::test]
async fn main_multi_question_retry_targets_the_prefix_question_not_quoted_text() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    let request = mixed_two_question_request();
    emitter.set_status(SessionStatus::WaitingInput(request.clone()));
    let mut state = TuiState::default();
    project_main_status(&mut state, &SessionStatus::WaitingInput(request));
    assert!(state.answer_waiting("华东".into(), &handle));
    assert!(!state.answer_waiting("question region:".into(), &handle));
    assert_eq!(
        state.waiting_index, 1,
        "the retry stays on the question the message's PREFIX blames"
    );
    assert_eq!(
        state.waiting_answers,
        vec![("region".to_owned(), "华东".to_owned())],
        "the correct answer for the other question is kept"
    );
    assert!(commands.try_recv().is_err(), "nothing was submitted");
    assert!(state.answer_waiting("today".into(), &handle));
    match commands.try_recv().unwrap() {
        crate::runner::SessionCommand::Answer { answers, .. } => assert_eq!(
            answers,
            vec![
                ("region".to_owned(), "华东".to_owned()),
                (
                    "window".to_owned(),
                    "Selected option: today (今天)".to_owned()
                )
            ]
        ),
        _ => panic!("expected the structured answer command"),
    }
}

/// The same option list, but its producer says the options are suggestions
/// (`request_user_input`), so the TUI also accepts a typed answer.
fn free_text_option_request() -> crate::runner::UserInputRequest {
    let mut request = option_request();
    request.questions[0].free_text = true;
    request
}

#[test]
fn main_status_projection_clears_waiting_question_for_all_non_waiting_states() {
    let mut state = TuiState {
        waiting_question: Some("?".into()),
        ..Default::default()
    };
    for status in [
        SessionStatus::Idle,
        SessionStatus::Compacting,
        SessionStatus::Finished(crate::runner::SessionResult::Cancelled),
    ] {
        project_main_status(&mut state, &status);
        assert!(state.waiting_question.is_none());
        assert!(state.waiting_call_id.is_none(), "no id outlives its list");
    }
    project_main_status(&mut state, &SessionStatus::Busy);
    assert!(state.waiting_question.is_none());
    assert!(matches!(
        state.busy,
        Some(BusyState {
            kind: BusyKind::Thinking,
            ..
        })
    ));
}

#[tokio::test]
async fn attached_waiting_submission_routes_and_restores_unicode_cursor_on_conflict() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    emitter.set_status(SessionStatus::WaitingInput(
        crate::runner::UserInputRequest {
            call_id: "attached-call".into(),
            questions: vec![crate::runner::UserQuestion {
                id: "q".into(),
                prompt: "?".into(),
                options: Vec::new(),
                free_text: false,
            }],
        },
    ));
    let mut state = TuiState::default();
    attach_test(&mut state, 7, "input", handle.clone());
    let attached = state.attached.as_mut().unwrap();
    attached.input.insert("你好");
    attached.input.cursor = 1;
    assert_eq!(attached.state.waiting_question.as_deref(), Some("?"));
    attached
        .handle
        .submit_prompt_with_call_id(Some("attached-call".into()), "claimed".into());
    let _ = commands.try_recv();
    let _ = attached;
    state.handle_attached_key(
        KeyEvent::new(crossterm::event::KeyCode::Enter, KeyModifiers::empty()),
        80,
    );
    let attached = state.attached.as_ref().unwrap();
    assert_eq!(attached.input.text, "你好");
    assert_eq!(attached.input.cursor, 1);
    let _ = attached;
    emitter.set_status(SessionStatus::Idle);
    let attached_status = handle.status().borrow().clone();
    let attached = state.attached.as_mut().unwrap();
    project_main_status(&mut attached.state, &attached_status);
    assert!(attached.state.waiting_question.is_none());
}

/// Verify that the lookbehind used by render_window is bounded even
/// when the full scrollback contains 10k preceding lines.
#[test]
fn lookbehind_is_bounded_with_10k_prefix() {
    // 10,000 preceding lines followed by one Normal line.
    let mut lines: Vec<DisplayLine> = (0..10_000)
        .map(|i| DisplayLine {
            text: format!("line {i}"),
            kind: LineKind::Dim,
            collapsed_summary: None,
        })
        .collect();
    lines.push(DisplayLine {
        text: "the actual rendered line".into(),
        kind: LineKind::Normal,
        collapsed_summary: None,
    });
    let source_start = 10_000;
    let lb = lookbehind_start(&lines, source_start);
    // The look-behind must be bounded to at most FENCE_LOOKBEHIND
    // preceding segments; with 10k identical-line entries each is 1
    // segment, so the start is at most FENCE_LOOKBEHIND away.
    assert!(
        source_start - lb <= FENCE_LOOKBEHIND + 1,
        "lookbehind_start gap was {} (max {})",
        source_start - lb,
        FENCE_LOOKBEHIND + 1
    );
    // Render the single line with the bounded prefix to prove it
    // completes without iterating the full 10k prefix.
    let rendered = render_window(&lines, source_start, source_start + 1, 80, false);
    assert_eq!(rendered.len(), 1);
    assert_eq!(rendered[0].spans.len(), 1);
    assert_eq!(rendered[0].spans[0].content, "the actual rendered line");
}

#[test]
fn is_exit_matches_esc_or_ctrl_c_idle() {
    // Idle: Esc exits.
    assert!(is_exit(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    // Idle: Ctrl+C exits (idle has no active turn to cancel).
    assert!(is_exit(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    // A plain character is not an exit.
    assert!(!is_exit(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE
    )));
    assert!(!is_exit(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::empty(),
    )));
}

#[test]
fn paste_routes_to_active_input_and_normalizes_line_endings() {
    let pasted = "one\r\ntwo\rthree";
    let mut state = TuiState::default();

    state.handle_paste(pasted);
    assert_eq!(state.input.text, "one\ntwo\nthree", "main paste");

    state.input.insert(" main");
    let (handle, _sink, _source) = crate::runner::session_test_channel();
    attach_test(&mut state, 7, "demo", handle);
    state.handle_paste(pasted);

    assert_eq!(
        state.attached.as_ref().unwrap().input.text,
        "one\ntwo\nthree",
        "attached paste uses the same CRLF/CR normalization"
    );
    assert_eq!(state.input.text, "one\ntwo\nthree main");
}

#[test]
fn f2_toggles_tasks_panel() {
    let mut state = TuiState::default();
    assert!(!state.show_tasks);
    let key = || KeyEvent::new(KeyCode::F(2), KeyModifiers::empty());
    assert_eq!(state.handle_key(key()), None);
    assert!(state.show_tasks);
    assert_eq!(state.handle_key(key()), None);
    assert!(!state.show_tasks);
}

#[test]
fn f2_toggles_the_panel_while_attached() {
    let (handle, _sink, _source) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    attach_test(&mut state, 7, "demo", handle);
    assert!(!state.show_tasks);
    state.handle_attached_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::empty()), 80);
    assert!(state.show_tasks, "F2 opens the panel while attached");
    assert!(state.attached.is_some(), "attach view is kept");
    state.handle_attached_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::empty()), 80);
    assert!(!state.show_tasks);
}

#[test]
fn tasks_panel_nav_clamps_cursor_and_ignores_non_nav_keys() {
    // Panel nav does not need real running tasks to test cursor
    // movement: with no background set the cursor just stays put and
    // plain characters fall through.
    let mut state = TuiState {
        show_tasks: true,
        ..Default::default()
    };
    let up = KeyEvent::new(KeyCode::Up, KeyModifiers::empty());
    let down = KeyEvent::new(KeyCode::Down, KeyModifiers::empty());
    assert_eq!(
        state.handle_tasks_panel_key(down),
        TaskSelection::None,
        "no tasks: cursor stays at 0"
    );
    assert_eq!(state.task_cursor, 0, "no tasks: cursor stays at 0");
    assert_eq!(state.handle_tasks_panel_key(up), TaskSelection::None);
    assert_eq!(state.task_cursor, 0);
    let a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::empty());
    assert_eq!(state.handle_tasks_panel_key(a), TaskSelection::None);
}

#[tokio::test]
async fn tasks_panel_selection_routes_bash_to_detail_and_delegate_to_attach() {
    let temp = tempfile::tempdir().unwrap();
    let (_, mut background) = crate::tools::builtins(
        crate::workspace::Workspace::new(temp.path()).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    background.set_event_sender(sender);
    background
        .start(
            crate::workspace::Workspace::new(temp.path()).unwrap(),
            "echo hello; sleep 30".into(),
            false,
        )
        .unwrap();
    background
        .spawn_with_id(
            "delegate task".into(),
            None,
            None,
            None,
            new_exit_slot(),
            |_| {},
            || async { std::future::pending::<String>().await },
        )
        .unwrap();
    let running = background.running();
    assert_eq!(running.len(), 2);
    assert_eq!(running[0].kind, "bash");
    assert_eq!(running[1].kind, "delegate");

    let mut state = TuiState {
        background: Some(background.clone()),
        show_tasks: true,
        ..Default::default()
    };
    let delegate_id = running[1].id;
    state.attachable = Some(Box::new(move |id| id == delegate_id));
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::empty());
    // Enter on the bash row opens the full-output detail view.
    assert_eq!(
        state.handle_tasks_panel_key(enter),
        TaskSelection::OpenDetail(running[0].id)
    );
    // Enter on the delegate row attaches (original behavior).
    state.task_cursor = 1;
    assert_eq!(
        state.handle_tasks_panel_key(enter),
        TaskSelection::Attach(running[1].id)
    );
    // Cursor moves open the selected task's view immediately, like Enter:
    // down onto the delegate row attaches…
    state.task_cursor = 0;
    assert_eq!(
        state.handle_tasks_panel_key(KeyEvent::new(KeyCode::Down, KeyModifiers::empty())),
        TaskSelection::Attach(running[1].id)
    );
    // …and up back onto the bash row opens its full-output detail.
    assert_eq!(
        state.handle_tasks_panel_key(KeyEvent::new(KeyCode::Up, KeyModifiers::empty())),
        TaskSelection::OpenDetail(running[0].id)
    );
    // Down again re-attaches to the delegate row.
    assert_eq!(
        state.handle_tasks_panel_key(KeyEvent::new(KeyCode::Down, KeyModifiers::empty())),
        TaskSelection::Attach(running[1].id)
    );
    background.cancel_with_source(running[0].id, crate::agent::CancellationSource::System);
    background.cancel_with_source(running[1].id, crate::agent::CancellationSource::System);
    tokio::task::yield_now().await;
}

#[tokio::test]
async fn open_task_detail_clears_attached_and_remembers_panel_state() {
    let temp = tempfile::tempdir().unwrap();
    let (_, mut background) = crate::tools::builtins(
        crate::workspace::Workspace::new(temp.path()).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    background.set_event_sender(sender);
    background
        .start(
            crate::workspace::Workspace::new(temp.path()).unwrap(),
            "echo hello; sleep 30".into(),
            false,
        )
        .unwrap();
    let id = background.running()[0].id;
    for _ in 0..50 {
        if background
            .spool(id)
            .is_some_and(|spool| spool.line_count() >= 1)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let (handle, _sink, _source) = crate::runner::session_test_channel();
    let mut state = TuiState {
        background: Some(background.clone()),
        show_tasks: true,
        cwd: temp.path().display().to_string(),
        session_id: "detail-attach-clear".into(),
        ..Default::default()
    };
    attach_test(&mut state, id, "bash task", handle);
    assert!(state.attached.is_some());

    // Opening the detail view drops the attached session — the detail is
    // an independent full-screen view and must never stack on attach —
    // and hides the panel, remembering it for Esc.
    state.open_task_detail(id);
    assert!(state.task_detail.is_some());
    assert!(
        state.attached.is_none(),
        "detail must clear the attached view"
    );
    assert!(!state.show_tasks, "detail is full-screen: panel hidden");
    assert!(
        state.detail_return_panel,
        "opened from the panel: Esc must return there"
    );

    // Esc restores the tasks panel (the state before the detail opened).
    state.handle_task_detail_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
    assert!(state.task_detail.is_none());
    assert!(state.show_tasks, "Esc returns to the tasks panel");

    // F2 closes the detail AND the panel, back to the main view.
    state.open_task_detail(id);
    assert!(state.task_detail.is_some());
    state.handle_task_detail_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::empty()));
    assert!(state.task_detail.is_none());
    assert!(!state.show_tasks, "F2 closes the detail and the panel");

    background.cancel_with_source(id, crate::agent::CancellationSource::System);
    tokio::task::yield_now().await;
}

#[tokio::test]
async fn open_task_detail_from_main_view_esc_returns_to_main_view() {
    let temp = tempfile::tempdir().unwrap();
    let (_, mut background) = crate::tools::builtins(
        crate::workspace::Workspace::new(temp.path()).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    background.set_event_sender(sender);
    background
        .start(
            crate::workspace::Workspace::new(temp.path()).unwrap(),
            "echo hello; sleep 30".into(),
            false,
        )
        .unwrap();
    let id = background.running()[0].id;
    for _ in 0..50 {
        if background
            .spool(id)
            .is_some_and(|spool| spool.line_count() >= 1)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Detail opened with no panel showing: Esc returns to the main view.
    let mut state = TuiState {
        background: Some(background.clone()),
        show_tasks: false,
        ..Default::default()
    };
    state.open_task_detail(id);
    assert!(state.task_detail.is_some());
    assert!(!state.show_tasks);
    assert!(
        !state.detail_return_panel,
        "opened from the main view: Esc returns to the main view"
    );
    state.handle_task_detail_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
    assert!(state.task_detail.is_none());
    assert!(!state.show_tasks, "Esc returns to the main view");

    background.cancel_with_source(id, crate::agent::CancellationSource::System);
    tokio::task::yield_now().await;
}

#[test]
fn task_detail_opens_at_head_and_pages() {
    let spool = Arc::new(crate::tools::TaskSpool::new());
    let mut text = String::new();
    for i in 0..300 {
        text.push_str(&format!("line {i:03}\n"));
    }
    spool.append(text.as_bytes());
    let mut state = TuiState {
        inner_width: 80,
        output_height: 10,
        ..Default::default()
    };
    let scroll = |code| KeyEvent::new(code, KeyModifiers::empty());

    // Open shows the head page (first viewport of lines) in follow
    // mode; the view only slides to the tail once output grows.
    let mut detail = TaskDetail::new(1, "demo".into(), spool, false);
    detail.load_head(80, 10);
    detail.last_seen_lines = detail.spool.line_count();
    assert!(detail.window.follow_bottom);
    assert_eq!(detail.base_line, 0);
    assert_eq!(detail.lines.first().unwrap().text, "line 000");
    assert_eq!(detail.lines.last().unwrap().text, "line 009");
    state.task_detail = Some(detail);

    // PgUp freezes and pages up one viewport at a time.
    state.handle_detail_scroll(scroll(KeyCode::PageUp));
    let detail = state.task_detail.as_ref().unwrap();
    assert!(!detail.window.follow_bottom);
    assert_eq!(detail.base_line, 0);
    assert_eq!(detail.lines.first().unwrap().text, "line 000");
    state.handle_detail_scroll(scroll(KeyCode::PageUp));
    assert_eq!(state.task_detail.as_ref().unwrap().base_line, 0);

    // Home jumps to the first page.
    state.handle_detail_scroll(scroll(KeyCode::Home));
    let detail = state.task_detail.as_ref().unwrap();
    assert_eq!(detail.base_line, 0);
    assert_eq!(detail.lines.first().unwrap().text, "line 000");
    assert_eq!(detail.window.local_offset, 0);
    // Up at the very first page stays put.
    state.handle_detail_scroll(scroll(KeyCode::Up));
    assert_eq!(state.task_detail.as_ref().unwrap().base_line, 0);

    // End restores follow at the tail and syncs last_seen_lines so
    // the next draw does not re-jump the anchored tail page.
    state.handle_detail_scroll(scroll(KeyCode::End));
    let detail = state.task_detail.as_ref().unwrap();
    assert!(detail.window.follow_bottom);
    assert_eq!(detail.base_line, 290);
    assert_eq!(detail.last_seen_lines, 300);
    // Down while following is a no-op.
    state.handle_detail_scroll(scroll(KeyCode::Down));
    assert!(state.task_detail.as_ref().unwrap().window.follow_bottom);

    // Up freezes; Down pages forward to the tail page, then a second
    // Down at the spool tail resumes follow.
    state.handle_detail_scroll(scroll(KeyCode::Up));
    let detail = state.task_detail.as_ref().unwrap();
    assert!(!detail.window.follow_bottom);
    assert_eq!(detail.base_line, 280);
    state.handle_detail_scroll(scroll(KeyCode::Down));
    let detail = state.task_detail.as_ref().unwrap();
    assert_eq!(detail.base_line, 290);
    assert!(!detail.window.follow_bottom);
    state.handle_detail_scroll(scroll(KeyCode::Down));
    assert!(state.task_detail.as_ref().unwrap().window.follow_bottom);
}

#[test]
fn task_detail_growth_follows_tail_from_head() {
    let spool = Arc::new(crate::tools::TaskSpool::new());
    let mut text = String::new();
    for i in 0..300 {
        text.push_str(&format!("line {i:03}\n"));
    }
    spool.append(text.as_bytes());
    let mut state = TuiState {
        inner_width: 80,
        output_height: 10,
        ..Default::default()
    };
    let scroll = |code| KeyEvent::new(code, KeyModifiers::empty());
    // Same open path as open_task_detail: head page + follow armed
    // with last_seen_lines at the current spool count.
    let mut detail = TaskDetail::new(1, "demo".into(), spool.clone(), false);
    detail.load_head(80, 10);
    detail.last_seen_lines = detail.spool.line_count();
    state.task_detail = Some(detail);

    let backend = ratatui::backend::TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).unwrap();

    // First draw with no growth: the head page stays on screen.
    draw(&mut terminal, &mut state).unwrap();
    let buffer = terminal.backend().buffer();
    let row: String = (1..79)
        .map(|x| buffer[(x, 1)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(row.trim_end(), "line 000");
    assert!(state.task_detail.as_ref().unwrap().window.follow_bottom);

    // Output grows -> the next draw slides to the live tail.
    let mut more = String::new();
    for i in 300..320 {
        more.push_str(&format!("line {i:03}\n"));
    }
    spool.append(more.as_bytes());
    draw(&mut terminal, &mut state).unwrap();
    let detail = state.task_detail.as_ref().unwrap();
    assert!(detail.window.follow_bottom);
    assert_eq!(detail.base_line, 310);
    assert_eq!(detail.lines.last().unwrap().text, "line 319");
    let buffer = terminal.backend().buffer();
    let row: String = (1..79)
        .map(|x| buffer[(x, 10)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(row.trim_end(), "line 319");

    // No growth -> a draw leaves the page untouched.
    draw(&mut terminal, &mut state).unwrap();
    let detail = state.task_detail.as_ref().unwrap();
    assert_eq!(detail.base_line, 310);
    assert_eq!(detail.last_seen_lines, 320);

    // PgUp freezes; growth while frozen does not move the view.
    state.handle_detail_scroll(scroll(KeyCode::PageUp));
    let detail = state.task_detail.as_ref().unwrap();
    assert!(!detail.window.follow_bottom);
    assert_eq!(detail.base_line, 300);
    let mut more = String::new();
    for i in 320..325 {
        more.push_str(&format!("line {i:03}\n"));
    }
    spool.append(more.as_bytes());
    draw(&mut terminal, &mut state).unwrap();
    let detail = state.task_detail.as_ref().unwrap();
    assert!(!detail.window.follow_bottom);
    assert_eq!(detail.base_line, 300);

    // End resumes follow at the new tail and syncs last_seen_lines,
    // so the following draw does not re-jump.
    state.handle_detail_scroll(scroll(KeyCode::End));
    let detail = state.task_detail.as_ref().unwrap();
    assert!(detail.window.follow_bottom);
    assert_eq!(detail.base_line, 315);
    assert_eq!(detail.last_seen_lines, 325);
    draw(&mut terminal, &mut state).unwrap();
    let detail = state.task_detail.as_ref().unwrap();
    assert_eq!(detail.base_line, 315);
}

#[test]
fn task_detail_tail_reload_is_throttled() {
    // Draw-driven tail reloads are rate-limited to TAIL_RELOAD_INTERVAL:
    // a frame within 100 ms of the previous reload keeps the cached page,
    // and the pending growth survives to the next due frame.
    let spool = Arc::new(crate::tools::TaskSpool::new());
    let mut text = String::new();
    for i in 0..10 {
        text.push_str(&format!("line {i:03}\n"));
    }
    spool.append(text.as_bytes());
    let mut state = TuiState {
        task_detail: Some(TaskDetail::new(1, "demo".into(), spool.clone(), false)),
        ..Default::default()
    };
    let backend = ratatui::backend::TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).unwrap();

    // First draw: the initial reload is always due (10 lines, tail page
    // base 0 with a 10-row viewport).
    draw(&mut terminal, &mut state).unwrap();
    let detail = state.task_detail.as_ref().unwrap();
    assert_eq!(detail.base_line, 0);
    assert_eq!(detail.last_seen_lines, 10);

    // Growth inside the throttle window: the cached page stays and
    // last_seen_lines is NOT advanced, so the growth is not dropped.
    let mut more = String::new();
    for i in 10..30 {
        more.push_str(&format!("line {i:03}\n"));
    }
    spool.append(more.as_bytes());
    draw(&mut terminal, &mut state).unwrap();
    let detail = state.task_detail.as_ref().unwrap();
    assert_eq!(detail.base_line, 0, "throttled frame must keep the page");
    assert_eq!(detail.last_seen_lines, 10);

    // After the interval the next frame reloads the live tail.
    std::thread::sleep(TAIL_RELOAD_INTERVAL + Duration::from_millis(20));
    draw(&mut terminal, &mut state).unwrap();
    let detail = state.task_detail.as_ref().unwrap();
    assert_eq!(detail.base_line, 20);
    assert_eq!(detail.last_seen_lines, 30);
}

#[test]
fn task_detail_wrap_budget_bounds_follow_wrap() {
    // Follow mode must not wrap the whole 64 KiB page per frame: the wrap
    // is bounded to the viewport's cell budget, so a page of long lines
    // renders its tail (which is all the viewport shows) while the head
    // of the page is cut instead of being wrapped and thrown away.
    let spool = Arc::new(crate::tools::TaskSpool::new());
    let mut text = String::new();
    for i in 0..10 {
        // 8-char prefix + 592 X's = 600 bytes per line (6 KiB page, over
        // the 4 KiB floor of detail_wrap_budget(78, 10)).
        text.push_str(&format!("line {i:03} {}", "X".repeat(592)));
        text.push('\n');
    }
    spool.append(text.as_bytes());
    let mut state = TuiState {
        task_detail: Some(TaskDetail::new(1, "demo".into(), spool, false)),
        ..Default::default()
    };
    let backend = ratatui::backend::TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    draw(&mut terminal, &mut state).unwrap();
    let buffer = terminal.backend().buffer();
    let page: String = (1..11)
        .map(|y| {
            (1..79)
                .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    // The live tail is on screen: the last line's prefix is visible and
    // its wrapped tail fills the bottom row (601 chars → 7 full rows of
    // 78 plus a final row of 55).
    assert!(page.contains("line 009"), "tail page must be rendered");
    let bottom: String = (1..79)
        .map(|x| buffer[(x, 10)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(bottom.trim_end(), &"X".repeat(55));
    // The head of the page (cut by the wrap budget, not wrapped) is gone:
    // a 600-byte line at width 78 wraps to 8 rows, so the full 10-line
    // page would need 80 rows; the budget keeps only the tail, and the
    // earliest line that survives is line 003's tail (prefix cut).
    assert!(
        !page.contains("line 000") && !page.contains("line 003"),
        "wrap budget must cut the page head: {page:?}"
    );
}

#[test]
fn task_detail_render_paints_header_and_finished() {
    let spool = Arc::new(crate::tools::TaskSpool::new());
    let mut text = String::new();
    for i in 0..30 {
        text.push_str(&format!("line {i}\n"));
    }
    spool.append(text.as_bytes());
    let mut state = TuiState {
        task_detail: Some(TaskDetail::new(9, "demo".into(), spool, false)),
        ..Default::default()
    };
    let backend = ratatui::backend::TestBackend::new(120, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    draw(&mut terminal, &mut state).unwrap();
    let buffer = terminal.backend().buffer();
    // Task 9 is not in the (empty) running snapshot → finished.
    assert!(state.task_detail.as_ref().unwrap().finished);
    // Header carries status, line count, and key hints.
    let header: String = (0..120)
        .map(|x| buffer[(x, 0)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert!(header.contains("finished"), "{header}");
    assert!(header.contains("30 lines"), "{header}");
    assert!(header.contains("Esc close"), "{header}");
    // Follow tail: lines 20..29 rendered as plain Dim text.
    assert_eq!(buffer[(1, 1)].fg, SOLARIZED_LIGHT.muted);
    assert!(buffer[(1, 1)].modifier.contains(Modifier::DIM));
    let row: String = (1..119)
        .map(|x| buffer[(x, 1)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(row.trim_end(), "line 20");
    let row: String = (1..119)
        .map(|x| buffer[(x, 10)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(row.trim_end(), "line 29");
}

#[test]
fn task_detail_render_shows_full_command_banner_below_header() {
    let spool = Arc::new(crate::tools::TaskSpool::new());
    spool.append(b"line 0\nline 1\n");
    // Longer than the 100-char panel label preview: the middle would be
    // elided with "…" in the header, but the banner must show it whole.
    let command = format!(
        "echo {} && echo tail",
        "abcdefghijklmnopqrstuvwxyz0123456789".repeat(4)
    );
    assert!(command.len() > 100);
    let mut state = TuiState {
        task_detail: Some(TaskDetail::new(9, "demo".into(), spool, false)),
        ..Default::default()
    };
    state.task_detail.as_mut().unwrap().command = Some(command.clone());
    let backend = ratatui::backend::TestBackend::new(120, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    draw(&mut terminal, &mut state).unwrap();
    let buffer = terminal.backend().buffer();
    // The header keeps the short label (no alphabet block, no ellipsis
    // over the long command): the full command lives in the banner.
    let header: String = (0..120)
        .map(|x| buffer[(x, 0)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert!(
        !header.contains("abcdefghijklmnopqrstuvwxyz0123456789"),
        "header should keep the short label: {header}"
    );
    // Banner rows directly under the header: the wrapped full command,
    // not the truncated label.
    let banner: String = (1..3)
        .map(|y| {
            (1..119)
                .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let joined: String = banner.lines().map(str::trim_end).collect();
    assert_eq!(
        joined, command,
        "full command must be visible in the detail banner"
    );
    // Banner is Dim like the spool output text.
    assert!(buffer[(1, 1)].modifier.contains(Modifier::DIM));
    // Output renders top-aligned directly below the fixed banner: the
    // short spool starts at the content top, no blank gap in between.
    let row: String = (1..119)
        .map(|x| buffer[(x, 3)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(row.trim_end(), "line 0");
    let row: String = (1..119)
        .map(|x| buffer[(x, 4)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(row.trim_end(), "line 1");
    let row: String = (1..119)
        .map(|x| buffer[(x, 10)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(
        row.trim_end(),
        "",
        "no bottom-aligned tail below short output"
    );
}

#[test]
fn task_detail_top_aligns_short_output_and_esc_f2_close() {
    let spool = Arc::new(crate::tools::TaskSpool::new());
    spool.append(b"one\ntwo\nthree\n");
    // State as open_task_detail leaves it when opened from the panel:
    // panel hidden, Esc-return target remembered.
    let mut state = TuiState {
        show_tasks: false,
        detail_return_panel: true,
        task_detail: Some(TaskDetail::new(9, "demo".into(), spool, false)),
        ..Default::default()
    };
    let backend = ratatui::backend::TestBackend::new(40, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    draw(&mut terminal, &mut state).unwrap();
    let buffer = terminal.backend().buffer();
    // The detail view is a viewer: fewer rows than the viewport still
    // render top-aligned from the content top (first row at the top, no
    // blank gap, no bottom-aligned tail).
    let row: String = (1..39)
        .map(|x| buffer[(x, 1)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(row.trim_end(), "one");
    let row: String = (1..39)
        .map(|x| buffer[(x, 2)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(row.trim_end(), "two");
    let row: String = (1..39)
        .map(|x| buffer[(x, 3)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(row.trim_end(), "three");
    let row: String = (1..39)
        .map(|x| buffer[(x, 10)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(
        row.trim_end(),
        "",
        "short detail output must not be bottom-aligned"
    );

    // Esc closes the detail and returns to the panel.
    state.handle_task_detail_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
    assert!(state.task_detail.is_none());
    assert!(state.show_tasks, "Esc returns to the tasks panel");

    // F2 closes the detail AND the panel.
    let spool = Arc::new(crate::tools::TaskSpool::new());
    spool.append(b"x\n");
    state.task_detail = Some(TaskDetail::new(9, "demo".into(), spool, false));
    state.handle_task_detail_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::empty()));
    assert!(state.task_detail.is_none());
    assert!(!state.show_tasks, "F2 closes the detail and the panel");
}

#[test]
fn task_detail_open_anchor_head_top_aligns_short_output() {
    // Opening a detail anchors the head page (load_head) in follow mode;
    // with fewer rows than the viewport the page must still render
    // top-aligned from the content top, not bottom-aligned with a blank
    // gap between the fixed command banner and the output.
    let spool = Arc::new(crate::tools::TaskSpool::new());
    spool.append(b"first\nsecond\n");
    let mut detail = TaskDetail::new(1, "demo".into(), spool, false);
    detail.load_head(38, 10);
    detail.last_seen_lines = detail.spool.line_count();
    assert!(detail.window.follow_bottom);
    assert_eq!(detail.base_line, 0);
    assert_eq!(detail.lines.len(), 2);
    let mut state = TuiState {
        show_tasks: true,
        task_detail: Some(detail),
        ..Default::default()
    };
    let backend = ratatui::backend::TestBackend::new(40, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    draw(&mut terminal, &mut state).unwrap();
    let buffer = terminal.backend().buffer();
    // First row at the content top (below the header border), no gap.
    let row: String = (1..39)
        .map(|x| buffer[(x, 1)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(row.trim_end(), "first");
    let row: String = (1..39)
        .map(|x| buffer[(x, 2)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(row.trim_end(), "second");
    let row: String = (1..39)
        .map(|x| buffer[(x, 10)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert_eq!(
        row.trim_end(),
        "",
        "opened head page must not be bottom-aligned"
    );
}

#[tokio::test]
async fn task_detail_cancel_by_id_keeps_the_spool_paged() {
    let temp = tempfile::tempdir().unwrap();
    let (_, mut background) = crate::tools::builtins(
        crate::workspace::Workspace::new(temp.path()).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    background.set_event_sender(sender);
    background
        .start(
            crate::workspace::Workspace::new(temp.path()).unwrap(),
            "echo hello; sleep 30".into(),
            false,
        )
        .unwrap();
    let id = background.running()[0].id;
    for _ in 0..50 {
        if background
            .spool(id)
            .is_some_and(|spool| spool.line_count() >= 1)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut state = TuiState {
        background: Some(background.clone()),
        show_tasks: true,
        cwd: temp.path().display().to_string(),
        session_id: "detail-cancel".into(),
        ..Default::default()
    };
    state.open_task_detail(id);
    let detail = state.task_detail.as_ref().unwrap();
    assert!(!detail.finished);
    assert_eq!(detail.lines.first().unwrap().text, "hello");
    // x cancels the task by the detail id (not the panel cursor).
    state.handle_task_detail_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty()));
    tokio::task::yield_now().await;
    assert!(background.running().is_empty());
    // The detail stays open; its Arc keeps the spool paged.
    assert!(state.task_detail.is_some());
    assert_eq!(
        state.task_detail.as_ref().unwrap().spool.line_count(),
        1,
        "cancelled task's spool is still readable"
    );
}

#[tokio::test]
async fn atomic_attach_snapshot_and_live_receiver_have_no_gap() {
    let (handle, sink, _source) = crate::runner::session_test_channel();
    sink.emit(AgentEvent::AssistantText("snapshot".into()));
    let (snapshot, mut live, _) = handle.attach();
    sink.emit(AgentEvent::AssistantDelta("live".into()));

    assert_eq!(snapshot, vec![AgentEvent::AssistantText("snapshot".into())]);
    assert_eq!(
        live.recv().await.unwrap(),
        AgentEvent::AssistantDelta("live".into())
    );
}

#[tokio::test]
async fn idle_attached_view_routes_ready_deltas_without_reattach() {
    let (handle, _sink, _source) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    attach_test(&mut state, 7, "demo", handle);
    let (sender, mut inbox) = mpsc::unbounded_channel();
    for text in ["live ", "while ", "idle"] {
        sender
            .send(UiEvent {
                session: 7,
                event: AgentEvent::AssistantDelta(text.into()),
            })
            .unwrap();
    }
    let first = inbox.recv().await.unwrap();
    route_idle_events(&mut state, first, &mut inbox);
    assert!(inbox.try_recv().is_err());
    assert_eq!(
        state.attached.as_ref().unwrap().state.lines[0].text,
        "live while idle"
    );
}

#[tokio::test]
async fn reattaching_forwards_each_delta_once() {
    let (handle, sink, _source) = crate::runner::session_test_channel();
    let (sender, mut inbox) = mpsc::unbounded_channel();
    let mut state = TuiState::default();
    attach_test(&mut state, 7, "demo", handle.clone());
    state.attached.as_mut().unwrap().bridge = Some(bridge(7, handle.attach().1, sender.clone()));
    state.detach();
    tokio::task::yield_now().await;

    attach_test(&mut state, 7, "demo", handle.clone());
    state.attached.as_mut().unwrap().bridge = Some(bridge(7, handle.attach().1, sender));
    sink.emit(AgentEvent::AssistantDelta("你".into()));
    let first = tokio::time::timeout(Duration::from_secs(1), inbox.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.session, 7);
    assert!(matches!(first.event, AgentEvent::AssistantDelta(text) if text == "你"));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), inbox.recv())
            .await
            .is_err(),
        "both the old and new bridges forwarded the same delta"
    );
}

#[test]
fn attached_view_replays_snapshot_and_marks_finished_on_completion() {
    let (handle, sink, _source) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    sink.emit(AgentEvent::AssistantDelta("partial".into()));
    sink.emit(AgentEvent::ToolCall {
        name: "bash".into(),
        arguments: r#"{"command":"ls"}"#.into(),
        call_id: None,
    });
    sink.emit(AgentEvent::ToolResult {
        is_error: false,
        content: "files".into(),
        images: vec![],
        call_id: None,
    });
    attach_test(&mut state, 7, "demo task", handle);
    let lines: Vec<_> = state
        .attached
        .as_ref()
        .unwrap()
        .state
        .lines
        .iter()
        .map(|line| line.text.as_str())
        .collect();
    assert_eq!(lines, ["partial", "bash: ls", "  ok: files",]);
    // The transient BackgroundCompleted flips the attached view to
    // finished but renders nothing (the persistent "finished" line
    // comes from the UserPrompt at the turn boundary).
    assert!(!state.attached.as_ref().unwrap().finished);
    state.push_event(UiEvent {
        session: 0,
        event: AgentEvent::BackgroundCompleted {
            subagent_session_id: None,
            archived_only: false,
            id: 7,
            output: "done".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        },
    });
    assert!(state.attached.as_ref().unwrap().finished);
    assert_eq!(
        state
            .attached
            .as_ref()
            .unwrap()
            .state
            .lines
            .last()
            .unwrap()
            .text,
        "  ok: files",
        "transient completion renders no line"
    );
    state.detach();
    assert!(state.attached.is_none());
}

#[test]
fn attached_view_clears_spinner_on_background_completed_from_bridge() {
    // BackgroundCompleted arriving via the bridge (session id != 0)
    // must clear the spinner and mark the view finished, same as the
    // main-session path.
    let (handle, sink, _source) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    // Attach with an unfinished session (no BackgroundCompleted in log).
    sink.emit(AgentEvent::AssistantDelta("working...".into()));
    attach_test(&mut state, 7, "demo task", handle);
    let attached = state.attached.as_ref().unwrap();
    assert!(!attached.finished);
    assert!(attached.state.busy.is_some(), "spinner should be active");
    // Simulate a BackgroundCompleted arriving from the bridge.
    state.push_event(UiEvent {
        session: 7,
        event: AgentEvent::BackgroundCompleted {
            subagent_session_id: None,
            archived_only: false,
            id: 7,
            output: "done".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        },
    });
    let attached = state.attached.as_ref().unwrap();
    assert!(attached.finished);
    assert!(attached.state.busy.is_none(), "spinner should be cleared");
}

#[test]
fn attach_after_completion_marks_finished_from_the_snapshot() {
    // Regression: a completion that raced into the session log before
    // the attach left the view stuck in "running" forever.
    let (handle, sink, _source) = crate::runner::session_test_channel();
    sink.emit(AgentEvent::AssistantText("work".into()));
    sink.emit(AgentEvent::BackgroundCompleted {
        subagent_session_id: None,
        archived_only: false,
        id: 3,
        output: "done".into(),
        label: None,
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    });
    let mut state = TuiState::default();
    attach_test(&mut state, 3, "demo task", handle);
    assert!(state.attached.as_ref().unwrap().finished);
}

#[test]
fn display_preserves_frozen_scrollback_and_separates_stream_lanes() {
    let mut state = TuiState::default();
    state.push_line("earlier line".into(), LineKind::Normal);
    state.window.source_start = 0;
    state.window.source_end = 1;
    state.window.local_offset = 0;
    state.window.follow_bottom = false;

    state.push_agent_event(AgentEvent::AssistantDelta("first".into()));
    state.push_agent_event(AgentEvent::Display("local status".into()));
    state.push_agent_event(AgentEvent::AssistantDelta("second".into()));

    assert!(!state.window.follow_bottom);
    assert_eq!(state.window.source_start, 0);
    assert_eq!(state.window.source_end, 1);
    assert_eq!(state.window.local_offset, 0);
    assert_eq!(
        state
            .lines
            .iter()
            .map(|line| (line.text.as_str(), line.kind))
            .collect::<Vec<_>>(),
        vec![
            ("earlier line", LineKind::Normal),
            ("first", LineKind::Normal),
            ("local status", LineKind::Dim),
            ("second", LineKind::Normal),
        ]
    );
}

#[test]
fn background_completion_notice_renders_as_dim_line() {
    // The turn-boundary completion is a structured Notice event (not a
    // UserPrompt with a magic prefix); the main view renders it dim.
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::Notice(
        "[background task 2 completed]\nall good".into(),
    ));
    assert_eq!(
        state.lines.last().unwrap().text,
        "[background task 2 completed]\nall good"
    );
    assert_eq!(state.lines.last().unwrap().kind, LineKind::Dim);
    // A regular user prompt still renders as user input.
    state.push_agent_event(AgentEvent::UserPrompt {
        text: "hello".into(),
        images: vec![],
    });
    assert_eq!(state.lines.last().unwrap().text, "you> hello");
}

#[test]
fn image_only_user_prompt_renders_a_nonblank_line() {
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::UserPrompt {
        text: String::new(),
        images: vec![crate::agent::ImagePart {
            hash: "img".into(),
            mime: "image/png".into(),
        }],
    });
    assert_eq!(state.lines.last().unwrap().text, "you> [1 image]");
}

#[test]
fn background_completion_notice_populates_finished_task_section() {
    // The structured notice (emitted only after the durable entry is
    // committed) is the projection source of the F2 finished section:
    // newest first, capped, trace metadata carried through.
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::BackgroundCompletionNotice {
        subagent_session_id: None,
        archived_only: false,
        id: 1,
        output: "exit code: 0\nstdout:\nok\n".into(),
        label: Some("build".into()),
        started_at_ms: Some(1_700_000_000_000),
        duration_ms: Some(500),
        exit_code: Some(0),
        signal: None,
        status: Some("completed".into()),
        kind: Some("bash".into()),
        cancellation_source: None,
    });
    assert_eq!(state.finished_tasks.len(), 1);
    assert_eq!(state.finished_tasks[0].id, 1);
    assert_eq!(state.finished_tasks[0].label.as_deref(), Some("build"));
    assert_eq!(state.finished_tasks[0].kind.as_deref(), Some("bash"));
    assert_eq!(state.finished_tasks[0].status.as_deref(), Some("completed"));
    assert_eq!(state.finished_tasks[0].exit_code, Some(0));
    assert_eq!(state.finished_tasks[0].duration_ms, Some(500));

    // A second notice lands newest-first.
    state.push_agent_event(AgentEvent::BackgroundCompletionNotice {
        subagent_session_id: None,
        archived_only: false,
        id: 2,
        output: "subagent session: sub-1\nanswer".into(),
        label: None,
        started_at_ms: Some(1_700_000_000_100),
        duration_ms: Some(900),
        exit_code: None,
        signal: None,
        status: Some("failed".into()),
        kind: Some("delegate".into()),
        cancellation_source: None,
    });
    assert_eq!(state.finished_tasks.len(), 2);
    assert_eq!(state.finished_tasks[0].id, 2, "newest first");
    assert_eq!(state.finished_tasks[0].kind.as_deref(), Some("delegate"));
    assert_eq!(state.finished_tasks[1].id, 1);
}

#[test]
fn archived_only_completion_updates_the_panel_without_interrupting_chat() {
    // MAIN session: the notice keeps the finished-task row live but does not
    // push the report into the scrollback — the batched Notice is the chat
    // signal. The archive view (persisted-entry replay) still shows it.
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::BackgroundCompletionNotice {
        subagent_session_id: None,
        archived_only: true,
        id: 3,
        output: "ARCHIVED-REPORT-BODY".into(),
        label: Some("audit".into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: Some("completed".into()),
        kind: Some("bash".into()),
        cancellation_source: None,
    });
    assert_eq!(state.finished_tasks.len(), 1, "panel row is immediate");
    assert_eq!(state.finished_tasks[0].id, 3);
    assert!(
        !state
            .lines
            .iter()
            .any(|line| line.text.contains("ARCHIVED-REPORT-BODY")),
        "the main chat must not be interrupted: {:?}",
        state.lines.iter().map(|l| &l.text).collect::<Vec<_>>()
    );

    // Persisted replay (the transcript/archive view) still renders the report.
    let replay = super::state::session_entry_to_lines(&SessionEntry::BackgroundCompletion {
        subagent_session_id: None,
        archived_only: true,
        id: 3,
        output: "ARCHIVED-REPORT-BODY".into(),
        label: Some("audit".into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    });
    assert!(
        replay
            .iter()
            .any(|line| line.text.contains("ARCHIVED-REPORT-BODY")),
        "the archive replay keeps the full report"
    );

    // Legacy/subagent notices (unmarked) render inline exactly as before.
    state.push_agent_event(AgentEvent::BackgroundCompletionNotice {
        subagent_session_id: None,
        archived_only: false,
        id: 4,
        output: "IMMEDIATE-REPORT-BODY".into(),
        label: None,
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    });
    assert!(
        state
            .lines
            .iter()
            .any(|line| line.text == "IMMEDIATE-REPORT-BODY"),
        "an unmarked completion keeps the immediate rendering"
    );
    assert_eq!(state.finished_tasks.len(), 2);
}

#[test]
fn finished_task_row_format_renders_metadata() {
    use crate::tui::render::format_finished_task;
    let task = FinishedTask {
        id: 7,
        label: Some("build project".into()),
        kind: Some("bash".into()),
        status: Some("failed".into()),
        exit_code: Some(3),
        signal: None,
        duration_ms: Some(1234),
        subagent_session_id: None,
        cancellation_source: None,
    };
    let text = format_finished_task(&task, 60);
    assert!(text.starts_with("#7 bash failed exit 3 1.23s"), "{text}");
    assert!(text.ends_with("build project"), "{text}");

    // Signal death: no exit code, signal marker + duration + label.
    let killed = FinishedTask {
        id: 8,
        label: None,
        kind: Some("bash".into()),
        status: Some("killed".into()),
        exit_code: None,
        signal: Some("SIGTERM".into()),
        duration_ms: Some(42),
        subagent_session_id: None,
        cancellation_source: None,
    };
    let text = format_finished_task(&killed, 60);
    assert_eq!(text, "#8 bash killed signal 42ms", "{text}");

    // Delegate row: the structured child id is shown before the label so a
    // long label preview cannot truncate it away.
    let delegate = FinishedTask {
        id: 9,
        label: Some("review".into()),
        kind: Some("delegate".into()),
        status: Some("completed".into()),
        exit_code: None,
        signal: None,
        duration_ms: Some(900),
        subagent_session_id: Some("sub-real-9".into()),
        cancellation_source: None,
    };
    let text = format_finished_task(&delegate, 60);
    // The child session tag and the status are identity: they lead the row
    // right after the task number, ahead of the redundant delegate kind.
    assert_eq!(
        text, "#9 [session: sub-real-9] completed delegate 900ms review",
        "{text}"
    );
}

#[test]
fn finished_task_row_keeps_child_session_id_and_status_at_sixty_chars() {
    use crate::tui::render::format_finished_task;
    // The real delegate id shape: `sub-` plus 32 hex characters (36 chars), so
    // `#12 [session: <36>] completed` already fills the 60-column row.
    const LONG_ID: &str = "sub-0123456789abcdef0123456789abcdef";
    let task = FinishedTask {
        id: 12,
        label: Some("audit the finished-task panel layout at eighty columns".into()),
        kind: Some("delegate".into()),
        status: Some("completed".into()),
        exit_code: None,
        signal: None,
        duration_ms: Some(1234),
        subagent_session_id: Some(LONG_ID.into()),
        cancellation_source: None,
    };
    let text = format_finished_task(&task, 60);
    // Identity and status are never truncated: the redundant kind, duration and
    // title are what gets dropped once the columns run out.
    assert_eq!(
        text,
        format!("#12 [session: {LONG_ID}] completed"),
        "{text}"
    );
    assert_eq!(text.matches(LONG_ID).count(), 1, "{text}");
    assert!(!text.contains("delegate"), "{text}");
    assert!(!text.contains('\u{2026}'), "{text}");
    assert!(!text.contains("audit"), "{text}");
}

#[test]
fn finished_task_row_previews_the_title_after_the_whole_child_id_and_status() {
    use crate::tui::render::format_finished_task;
    let task = FinishedTask {
        id: 3,
        label: Some("review every hunk of the finished-task panel diff".into()),
        kind: Some("delegate".into()),
        status: Some("completed".into()),
        exit_code: None,
        signal: None,
        duration_ms: Some(900),
        subagent_session_id: Some("sub-real-3".into()),
        cancellation_source: None,
    };
    let text = format_finished_task(&task, 60);
    // A short id leaves room for the kind, the duration and head/tail of the
    // title — appended after the whole id and status, never before them.
    assert!(
        text.starts_with("#3 [session: sub-real-3] completed delegate 900ms "),
        "{text}"
    );
    assert!(text.chars().count() <= 60, "{text}");
    assert!(text.contains('\u{2026}'), "{text}");
    assert!(!text.contains("panel diff"), "{text}");
}

#[test]
fn finished_task_row_keeps_identity_and_status_under_a_tiny_budget() {
    use crate::tui::render::format_finished_task;
    const LONG_ID: &str = "sub-0123456789abcdef0123456789abcdef";
    let task = FinishedTask {
        id: 12,
        label: Some("audit the finished-task panel layout".into()),
        kind: Some("delegate".into()),
        status: Some("completed".into()),
        exit_code: None,
        signal: None,
        duration_ms: Some(1234),
        subagent_session_id: Some(LONG_ID.into()),
        cancellation_source: None,
    };
    // Narrow screen: `#id [session: …] <status>` outranks the width budget, so
    // the row is the bare identity rather than an elided one.
    let text = format_finished_task(&task, 20);
    assert_eq!(
        text,
        format!("#12 [session: {LONG_ID}] completed"),
        "{text}"
    );
}

#[test]
fn finished_task_panel_shows_full_child_session_id_and_status_at_eighty_columns() {
    const COMPLETED_ID: &str = "sub-0123456789abcdef0123456789abcdef";
    const FAILED_ID: &str = "sub-11111111111111111111111111111111";
    const KILLED_ID: &str = "sub-22222222222222222222222222222222";
    let mut state = TuiState {
        show_tasks: true,
        ..Default::default()
    };
    let notices = [
        (12, COMPLETED_ID, "completed", Some(1234), None, None),
        (13, FAILED_ID, "failed", Some(2500), Some(1), None),
        (14, KILLED_ID, "killed", None, None, Some("SIGTERM")),
    ];
    for (id, subagent, status, duration_ms, exit_code, signal) in notices {
        state.push_agent_event(AgentEvent::BackgroundCompletionNotice {
            subagent_session_id: Some(subagent.into()),
            archived_only: false,
            id,
            output: "report body".into(),
            label: Some("audit the finished-task panel layout at eighty columns".into()),
            started_at_ms: None,
            duration_ms,
            exit_code,
            signal: signal.map(String::from),
            status: Some(status.into()),
            kind: Some("delegate".into()),
            cancellation_source: None,
        });
    }
    let backend = ratatui::backend::TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    draw(&mut terminal, &mut state).unwrap();
    let buffer = terminal.backend().buffer();
    // The F2 panel is a full-width bordered block: its interior is 78 columns,
    // and every finished row must be painted there without right-edge clipping.
    let interior: Vec<String> = (0..12)
        .map(|y| {
            (1..79)
                .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect::<String>()
        })
        .collect();
    for (id, subagent, status, ..) in notices {
        let row = interior
            .iter()
            .find(|line| line.contains(&format!("#{id} [")))
            .unwrap_or_else(|| panic!("no #{id} row on screen:\n{}", interior.join("\n")))
            .trim_end();
        assert!(
            row.contains(&format!("[session: {subagent}]")),
            "the F2 panel must paint the whole child session id: {row:?}"
        );
        assert!(row.contains(status), "the status stays whole: {row:?}");
        assert!(row.chars().count() <= 78, "clipped at 78 columns: {row:?}");
    }
}

#[test]
fn finished_task_section_keeps_authoritative_child_session_id() {
    use crate::tui::render::format_finished_task;
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::BackgroundCompletionNotice {
        subagent_session_id: Some("sub-real-1".into()),
        archived_only: false,
        id: 1,
        output: "subagent session: sub-fake-1\nanswer".into(),
        label: Some("review".into()),
        started_at_ms: None,
        duration_ms: Some(900),
        exit_code: None,
        signal: None,
        status: Some("completed".into()),
        kind: Some("delegate".into()),
        cancellation_source: None,
    });
    let row = &state.finished_tasks[0];
    assert_eq!(
        row.subagent_session_id.as_deref(),
        Some("sub-real-1"),
        "structured id wins over the body text"
    );
    let rendered = format_finished_task(row, 60);
    assert!(rendered.contains("[session: sub-real-1]"), "{rendered}");
    assert!(!rendered.contains("sub-fake-1"), "{rendered}");

    // Explicit non-delegate: a conflicting structured id is rejected.
    state.push_agent_event(AgentEvent::BackgroundCompletionNotice {
        subagent_session_id: Some("sub-stray-2".into()),
        archived_only: false,
        id: 2,
        output: "subagent session: sub-fake-2\nok".into(),
        label: Some("shell".into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: Some(0),
        signal: None,
        status: Some("completed".into()),
        kind: Some("bash".into()),
        cancellation_source: None,
    });
    let row = &state.finished_tasks[0];
    assert_eq!(row.subagent_session_id, None);
    let rendered = format_finished_task(row, 60);
    assert!(!rendered.contains("[session:"), "{rendered}");
    assert!(!rendered.contains("sub-stray-2"), "{rendered}");

    // Legacy delegate without the field: old display, no body parsing.
    state.push_agent_event(AgentEvent::BackgroundCompletionNotice {
        subagent_session_id: None,
        archived_only: false,
        id: 3,
        output: "subagent session: sub-legacy-3\nlegacy answer".into(),
        label: Some("legacy".into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: Some("completed".into()),
        kind: Some("delegate".into()),
        cancellation_source: None,
    });
    let row = &state.finished_tasks[0];
    assert_eq!(row.subagent_session_id, None);
    let rendered = format_finished_task(row, 60);
    assert_eq!(rendered, "#3 delegate completed legacy", "{rendered}");
    assert!(!rendered.contains("sub-legacy-3"), "{rendered}");

    // Absent kind is not an explicit non-delegate: the structured field is kept.
    state.push_agent_event(AgentEvent::BackgroundCompletionNotice {
        subagent_session_id: Some("sub-kindless-4".into()),
        archived_only: false,
        id: 4,
        output: "body".into(),
        label: None,
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    });
    assert_eq!(
        state.finished_tasks[0].subagent_session_id.as_deref(),
        Some("sub-kindless-4")
    );
}

#[test]
fn attached_enter_steers_and_ctrl_c_cancels_through_the_handle() {
    let (handle, _sink, mut source) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    attach_test(&mut state, 7, "demo task", handle);
    {
        let attached = state.attached.as_mut().unwrap();
        attached.input.insert("please also check tests");
    }
    state.handle_attached_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()), 80);
    assert!(matches!(
        source.try_recv().ok(),
        Some(crate::runner::SessionCommand::Prompt(ref text)) if text == "please also check tests"
    ));
    state.handle_attached_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), 80);
    assert!(matches!(
        source.try_recv().ok(),
        Some(crate::runner::SessionCommand::Cancel)
    ));
    // Finished sessions no longer accept steering.
    state.push_event(UiEvent {
        session: 0,
        event: AgentEvent::BackgroundCompleted {
            subagent_session_id: None,
            archived_only: false,
            id: 7,
            output: "done".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        },
    });
    state.handle_attached_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), 80);
    assert!(source.try_recv().ok().is_none());
}

#[test]
fn attached_enter_on_finished_keeps_input_and_sends_nothing() {
    // S1: Enter on a finished session must not silently swallow the
    // buffer — the input stays editable, no command goes out, and a dim
    // hint explains why.
    let (handle, _sink, mut source) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    attach_test(&mut state, 9, "done task", handle);
    state.push_event(UiEvent {
        session: 0,
        event: AgentEvent::BackgroundCompleted {
            subagent_session_id: None,
            archived_only: false,
            id: 9,
            output: "done".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        },
    });
    {
        let attached = state.attached.as_mut().unwrap();
        attached.input.insert("still typing");
    }
    state.handle_attached_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()), 80);
    assert!(source.try_recv().ok().is_none(), "no command may be sent");
    let attached = state.attached.as_mut().unwrap();
    assert_eq!(
        attached.input.text, "still typing",
        "input must be preserved"
    );
    assert_eq!(
        attached.state.lines.last().unwrap().text,
        "subagent finished — prompt not sent, press Esc to detach"
    );
    assert_eq!(attached.state.lines.last().unwrap().kind, LineKind::Dim);
}

#[test]
fn finish_with_queued_prompts_notes_them_as_unanswered() {
    // S2: prompts queued while the turn was in flight may be persisted
    // by the runner but never answered; the view must surface that
    // instead of leaving "queued" dangling forever.
    let (handle, _sink, _source) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    attach_test(&mut state, 11, "task", handle);
    state.push_event(UiEvent {
        session: 11,
        event: AgentEvent::PromptQueued("first".into()),
    });
    state.push_event(UiEvent {
        session: 11,
        event: AgentEvent::PromptQueued("second".into()),
    });
    assert_eq!(state.attached.as_ref().unwrap().state.queued.len(), 2);
    state.push_event(UiEvent {
        session: 0,
        event: AgentEvent::BackgroundCompleted {
            subagent_session_id: None,
            archived_only: false,
            id: 11,
            output: "done".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        },
    });
    let attached = state.attached.as_ref().unwrap();
    assert!(attached.finished);
    assert_eq!(
        attached.state.lines.last().unwrap().text,
        "2 queued prompt(s) not answered (session finished)"
    );
    assert_eq!(attached.state.lines.last().unwrap().kind, LineKind::Dim);
}

#[test]
fn attached_ctrl_c_clears_input_when_nonempty() {
    // S5: with a non-empty buffer Ctrl-C clears the line instead of
    // cancelling the in-flight turn; an empty buffer still cancels.
    let (handle, _sink, mut source) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    attach_test(&mut state, 7, "demo task", handle);
    {
        let attached = state.attached.as_mut().unwrap();
        attached.input.insert("half-typed");
    }
    state.handle_attached_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), 80);
    assert!(
        source.try_recv().ok().is_none(),
        "no cancel while the input is non-empty"
    );
    assert_eq!(state.attached.as_ref().unwrap().input.text, "");
    state.handle_attached_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), 80);
    assert!(matches!(
        source.try_recv().ok(),
        Some(crate::runner::SessionCommand::Cancel)
    ));
}

#[test]
fn attached_input_survives_detach_and_reattach() {
    // S6: detaching (Esc) and re-attaching must restore a half-typed
    // steering prompt instead of discarding it.
    let (handle, _sink, _source) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    attach_test(&mut state, 21, "task", handle.clone());
    state.handle_attached_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::empty()), 80);
    state.handle_attached_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::empty()), 80);
    assert_eq!(state.attached.as_ref().unwrap().input.text, "hi");
    state.detach();
    assert!(state.attached.is_none());
    attach_test(&mut state, 21, "task", handle.clone());
    assert_eq!(
        state.attached.as_ref().unwrap().input.text,
        "hi",
        "detach/reattach must restore the steering input"
    );
    // A sent prompt must not resurrect on the next re-attach.
    state.handle_attached_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()), 80);
    assert_eq!(state.attached.as_ref().unwrap().input.text, "");
    state.detach();
    attach_test(&mut state, 21, "task", handle);
    assert_eq!(
        state.attached.as_ref().unwrap().input.text,
        "",
        "a sent prompt must not be stashed"
    );
}

#[test]
fn attached_title_reflects_injected_status() {
    // S3: the title text is driven by the attached session's live
    // status receiver (injected here; run_inner keeps it in sync).
    let backend = ratatui::backend::TestBackend::new(60, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let (handle, _sink, _source) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    attach_test(&mut state, 5, "job", handle);
    let (tx, rx) = tokio::sync::watch::channel(SessionStatus::Idle);
    state.attached.as_mut().unwrap().status = rx;
    let title =
        |terminal: &mut Terminal<ratatui::backend::TestBackend>, state: &mut TuiState| -> String {
            draw(terminal, state).unwrap();
            let buffer = terminal.backend().buffer();
            (0..60)
                .map(|x| buffer[(x, 9)].symbol().chars().next().unwrap_or(' '))
                .collect()
        };
    // Idle: mirror what run_inner's status refresh does (no spinner).
    state.attached.as_mut().unwrap().state.busy = None;
    let top = title(&mut terminal, &mut state);
    assert!(top.contains("idle — subagent #5"), "got: {top:?}");
    // Busy and Compacting carry the spinner labels.
    tx.send_replace(SessionStatus::Busy);
    state.attached.as_mut().unwrap().state.busy = Some(BusyState::thinking());
    let top = title(&mut terminal, &mut state);
    assert!(top.contains("thinking… — subagent #5"), "got: {top:?}");
    tx.send_replace(SessionStatus::Compacting);
    state.attached.as_mut().unwrap().state.busy = Some(BusyState::compacting());
    let top = title(&mut terminal, &mut state);
    assert!(top.contains("compaction… — subagent #5"), "got: {top:?}");
    // Finished distinguishes the terminal result variants.
    tx.send_replace(SessionStatus::Finished(SessionResult::Completed(None)));
    let top = title(&mut terminal, &mut state);
    assert!(top.contains("finished — subagent #5"), "got: {top:?}");
    tx.send_replace(SessionStatus::Finished(SessionResult::Failed(
        "boom".into(),
    )));
    let top = title(&mut terminal, &mut state);
    assert!(top.contains("failed — subagent #5"), "got: {top:?}");
    tx.send_replace(SessionStatus::Finished(SessionResult::Cancelled));
    let top = title(&mut terminal, &mut state);
    assert!(top.contains("cancelled — subagent #5"), "got: {top:?}");
    // The dead "Enter steer  Ctrl-C interrupt" hint disappears once the
    // session is finished.
    assert!(
        !top.contains("Enter steer"),
        "finished view must not advertise steering, got: {top:?}"
    );
    assert!(
        top.contains("Esc detach"),
        "finished view must still offer detach, got: {top:?}"
    );
}

#[test]
fn attached_view_scrolls_independently() {
    let (handle, _sink, _source) = crate::runner::session_test_channel();
    let mut state = TuiState {
        window: ScrollWindow {
            local_offset: 2,
            ..Default::default()
        },
        ..Default::default()
    };
    attach_test(&mut state, 1, "task", handle);
    {
        let attached = state.attached.as_mut().unwrap();
        attached.state.lines.push(DisplayLine {
            text: "a".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        });
        attached.state.lines.push(DisplayLine {
            text: "b".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        });
        attached.state.window.source_start = 0;
        attached.state.window.source_end = 2;
        attached.state.window.local_offset = 1;
        attached.state.inner_width = 80;
    }
    // Scrolling while attached moves the subagent view only.
    state.handle_attached_key(KeyEvent::new(KeyCode::Up, KeyModifiers::empty()), 80);
    assert_eq!(state.window.local_offset, 2, "main scroll untouched");
    assert_eq!(
        state.attached.as_ref().unwrap().state.window.local_offset,
        0
    );
    state.handle_attached_key(KeyEvent::new(KeyCode::Down, KeyModifiers::empty()), 80);
    assert_eq!(
        state.attached.as_ref().unwrap().state.window.local_offset,
        1
    );
}

#[test]
fn attached_tab_toggles_thinking_collapse_in_the_attached_view() {
    let (handle, _sink, _source) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    attach_test(&mut state, 1, "task", handle);
    assert!(
        state.attached.as_ref().unwrap().state.collapse_thinking.0,
        "attached views default to collapsed"
    );
    // Tab in the attached view flips the ATTACHED view's collapse flag
    // (the main view's flag is a per-view toggle and must stay untouched).
    state.handle_attached_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::empty()), 80);
    assert!(!state.attached.as_ref().unwrap().state.collapse_thinking.0);
    assert!(
        state.collapse_thinking.0,
        "main view collapse state must be independent"
    );
    // Tab again collapses back to the summary.
    state.handle_attached_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::empty()), 80);
    assert!(state.attached.as_ref().unwrap().state.collapse_thinking.0);
}

#[test]
fn input_autoheight_and_wrapped_cursor_track_visual_rows() {
    let mut input = InputBuffer::default();
    input.insert("ab\ncdef");
    assert_eq!(input.visual_rows(10), 2);
    // "ab" (1 row) + newline + "cdef" wraps to 2 rows at width 3.
    assert_eq!(input.visual_rows(3), 3);
    input.end();
    assert_eq!(input.wrapped_cursor(3), (2, 1));
    input.home();
    assert_eq!(input.wrapped_cursor(3), (0, 0));
    // Exactly full row: reserve one more row so the cursor stays visible.
    let mut input = InputBuffer::default();
    input.insert("ab");
    assert_eq!(input.visual_rows(2), 2);
}

#[tokio::test]
async fn ready_scroll_keys_are_coalesced_without_consuming_following_input() {
    let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
    let page_down = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);
    let typing = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
    let mut events = futures_util::stream::iter(vec![
        Ok::<_, io::Error>(Event::Key(down)),
        Ok(Event::Key(page_down)),
        Ok(Event::Key(typing)),
    ])
    .peekable();
    // Start with follow_bottom = false so Down/PageDown are not no-ops.
    let mut state = TuiState {
        window: ScrollWindow {
            follow_bottom: false,
            local_offset: 0,
            source_start: 0,
            source_end: 1,
            ..Default::default()
        },
        lines: vec![DisplayLine {
            text: "hello".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        }],
        inner_width: 80,
        ..Default::default()
    };

    state.handle_scroll(down);
    drain_ready_scroll_keys(&mut events, &mut state).await;
    assert_eq!(
        state.window.local_offset, 12,
        "the ready scroll run is applied in order"
    );
    assert!(matches!(
        events.next().await,
        Some(Ok(Event::Key(key))) if key == typing
    ));

    let mut step = 0;
    let delayed_scroll = futures_util::stream::poll_fn(move |cx| match step {
        0 => {
            step = 1;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
        1 => {
            step = 2;
            std::task::Poll::Ready(Some(Ok::<_, io::Error>(Event::Key(down))))
        }
        _ => std::task::Poll::Ready(None),
    });
    let mut events = delayed_scroll
        .chain(futures_util::stream::iter(vec![Ok(Event::Key(typing))]))
        .peekable();
    let mut state = TuiState {
        window: ScrollWindow {
            follow_bottom: false,
            local_offset: 0,
            source_start: 0,
            source_end: 1,
            ..Default::default()
        },
        lines: vec![DisplayLine {
            text: "hello".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        }],
        inner_width: 80,
        ..Default::default()
    };
    state.handle_scroll(down);
    drain_ready_scroll_keys(&mut events, &mut state).await;
    assert_eq!(
        state.window.local_offset, 2,
        "a woken scroll key joins the quiet window"
    );
    assert!(matches!(
        events.next().await,
        Some(Ok(Event::Key(key))) if key == typing
    ));

    let (handle, _sink, _source) = crate::runner::session_test_channel();
    let mut parent = TuiState {
        window: ScrollWindow {
            local_offset: 7,
            ..Default::default()
        },
        ..Default::default()
    };
    attach_test(&mut parent, 1, "task", handle);
    let mut events = futures_util::stream::iter(vec![
        Ok::<_, io::Error>(Event::Key(down)),
        Ok(Event::Key(typing)),
    ])
    .peekable();
    {
        let attached = parent.attached.as_mut().unwrap();
        attached.state.lines.push(DisplayLine {
            text: "hello".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        });
        attached.state.window.source_start = 0;
        attached.state.window.source_end = 1;
        attached.state.window.follow_bottom = false;
        attached.state.inner_width = 80;
        attached.state.handle_scroll(down);
        drain_ready_scroll_keys(&mut events, &mut attached.state).await;
        assert_eq!(attached.state.window.local_offset, 2);
    }
    assert_eq!(
        parent.window.local_offset, 7,
        "attached coalescing leaves main scroll alone"
    );
    assert!(matches!(
        events.next().await,
        Some(Ok(Event::Key(key))) if key == typing
    ));

    let release = KeyEvent::new_with_kind(
        KeyCode::Down,
        KeyModifiers::NONE,
        crossterm::event::KeyEventKind::Release,
    );
    let mut events =
        futures_util::stream::iter(vec![Ok::<_, io::Error>(Event::Key(release))]).peekable();
    drain_ready_scroll_keys(&mut events, &mut state).await;
    assert!(matches!(
        events.next().await,
        Some(Ok(Event::Key(key))) if key == release
    ));
}

#[test]
fn wide_char_backspace_leaves_no_stale_trailing_cell_in_input() {
    // Regression: typing then deleting a wide char in the input area.
    // Frame 1: type "好" (wide, covering inner.x and x+1), draw.
    // Frame 2: backspace (input empty), draw.  The trailing cell that
    // was covered by 好 in frame 1 must carry the panel background.
    //
    // NOTE: this assertion also passes on the old Paragraph-based code
    // because the input Block repaints the entire frame area every draw
    // (set_style all-area paint already fixes bg).  The real regression
    // is in the scrollback area (Scenario B below) where no Block exists.
    let backend = ratatui::backend::TestBackend::new(12, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState::default();

    state.input.insert("好");
    draw(&mut terminal, &mut state).unwrap();
    state.input.backspace();
    draw(&mut terminal, &mut state).unwrap();

    let buffer = terminal.backend().buffer();
    // inner content row = y=6 (input.y=5 + 1 border)
    // 好 was at inner.x=1 → trailing cell at x=2
    let trailing = &buffer[(2, 6)];
    assert_eq!(
        trailing.bg, SOLARIZED_LIGHT.panel,
        "trailing cell of deleted wide char in input must get panel bg"
    );
    let sym = trailing.symbol();
    assert!(
        sym.is_empty() || sym == " ",
        "trailing cell must be blank, got {sym:?}"
    );
}

#[test]
fn wide_scroll_lines_leave_no_stale_trailing_cells() {
    // Regression: in the scrollback area (no Block repaint), trailing
    // cells of wide glyphs must carry the line's background style so
    // the completed buffer has the correct background.
    //
    // set_stringn resets covered cells; the fixup loop re-styles them
    // with the glyph's own style.  ratatui's BufferDiff force-emits
    // trailing cells when a previous wide glyph is replaced by narrower
    // content (the previous_width > cell_width path in
    // diff_cell_state), provided the previous background is non-Reset.
    //
    // We test this by verifying that trailing cells in the completed
    // (backend) buffer have the line's Solarized bg after a single
    // draw.
    let backend = ratatui::backend::TestBackend::new(12, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState::default();
    state.push_line("你好数据".into(), LineKind::Normal);
    state.window.follow_bottom = false;

    // Capture the CompletedFrame to check the rendered buffer.
    // The CompletedFrame.buffer is the non-current buffer after
    // swap_buffers — it holds exactly what the frame rendered.
    let completed = draw(&mut terminal, &mut state).unwrap();
    let frame_buf = completed.buffer;

    // The trailing cells (odd x positions) must carry the Normal
    // line's background style.  This is the condition that allows
    // BufferDiff to force-emit them when a wide glyph is later
    // replaced by narrower content (previous bg non-Reset).
    let line_bg = SOLARIZED_LIGHT.background;
    for trailing_x in [1, 3, 5, 7] {
        assert_eq!(
            frame_buf[(trailing_x, 0)].bg,
            line_bg,
            "trailing cell ({trailing_x}, 0) in frame buffer must have line bg, not Reset"
        );
    }

    // The glyph cells themselves must still be visible.
    assert_eq!(frame_buf[(0, 0)].symbol(), "你");
    assert_eq!(frame_buf[(2, 0)].symbol(), "好");
    assert_eq!(frame_buf[(4, 0)].symbol(), "数");
    assert_eq!(frame_buf[(6, 0)].symbol(), "据");
}

#[test]
fn wide_glyph_scroll_emits_trailing_cell_after_glyph() {
    // Regression: when a wide CJK glyph moves between frames (e.g. " 好"
    // → "好 " after scrolling), Ratatui's diff skips the cell immediately
    // after the wide glyph (x + width) because the logical content appears
    // unchanged (both frames carry a Solarized background).  The terminal
    // physically painted the old wide glyph across its trailing column,
    // so that column must be force-emitted to clear the stale glyph half.
    //
    // The post-render pass in force_wide_trailing_cell_updates marks
    // every cell at x + width with CellDiffOption::AlwaysUpdate so the
    // diff always emits it regardless of logical equality.
    let backend = ratatui::backend::TestBackend::new(6, 4);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState {
        lines: vec![
            DisplayLine {
                text: " 好".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "好 ".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
        ],
        ..Default::default()
    };

    // Frame 1: display " 好" (scroll to first line).
    // The wide glyph 好 sits at column 1, width=2, so its trailing
    // cell occupies column 2.  After the draw, the post-render pass
    // marks column 1+2=3 (x + width) with AlwaysUpdate.
    state.window.source_start = 0;
    state.window.source_end = 1;
    state.window.local_offset = 0;
    state.window.follow_bottom = false;
    state.inner_width = 6;
    let completed = draw(&mut terminal, &mut state).unwrap();
    let frame_buf = completed.buffer;

    // 好 at (1), covers (1,2).  Column 3 (x+width=1+2) gets AlwaysUpdate.
    assert_eq!(frame_buf[(1, 0)].symbol(), "好");
    assert_eq!(
        frame_buf[(3, 0)].diff_option,
        CellDiffOption::AlwaysUpdate,
        "cell after a wide glyph must be marked AlwaysUpdate"
    );

    // Frame 2: scroll to show "好 " (second line).
    // Now 好 sits at column 0, width=2, covering columns 0-1.
    // Column 2 becomes a plain space.  The post-render pass marks
    // column 0+2=2 with AlwaysUpdate so the diff emits it even though
    // it logically compares equal to column 2 of of the previous frame
    // (both had Solarized background, both have empty/space symbol).
    state.window.source_start = 1;
    state.window.source_end = 2;
    state.window.local_offset = 0;
    let completed = draw(&mut terminal, &mut state).unwrap();
    let frame_buf = completed.buffer;

    assert_eq!(frame_buf[(0, 0)].symbol(), "好");
    assert_eq!(
        frame_buf[(2, 0)].diff_option,
        CellDiffOption::AlwaysUpdate,
        "cell exposed after wide-glyph scroll must be AlwaysUpdate"
    );
    assert_eq!(frame_buf[(2, 0)].symbol(), " ");
}
#[test]
fn cursor_sits_at_the_insertion_point() {
    let backend = ratatui::backend::TestBackend::new(20, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState::default();
    state.input.insert("abc");
    state.input.left();
    state.input.left();
    draw(&mut terminal, &mut state).unwrap();
    let position = terminal.backend().cursor_position();
    // border at column 0, content starts at column 1, cursor between a/b -> on 'b'
    assert_eq!((position.x, position.y), (2, 8));

    state.input.end();
    draw(&mut terminal, &mut state).unwrap();
    let position = terminal.backend().cursor_position();
    // end of text: one cell past 'c', which is where the next char lands
    assert_eq!((position.x, position.y), (4, 8));
}

#[test]
fn draw_paints_the_entire_terminal_with_theme_backgrounds() {
    let backend = ratatui::backend::TestBackend::new(32, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState::default();
    state.push_line("assistant text".into(), LineKind::Normal);
    draw(&mut terminal, &mut state).unwrap();

    let buffer = terminal.backend().buffer();
    assert!(
        buffer.content().iter().all(|cell| cell.bg != Color::Reset),
        "every cell should have an explicit Solarized surface"
    );
    assert_eq!(buffer[(0, 0)].bg, SOLARIZED_LIGHT.background);
    assert_eq!(buffer[(0, 9)].bg, SOLARIZED_LIGHT.panel);
}

/// Row index of the fixed GoalBar (the first buffer row whose text starts
/// with the 🎯 glyph), if the bar is rendered.
fn goal_bar_row(terminal: &Terminal<ratatui::backend::TestBackend>) -> Option<u16> {
    let buffer = terminal.backend().buffer();
    let (w, h) = (buffer.area.width, buffer.area.height);
    for y in 0..h {
        for x in 0..w {
            if buffer[(x, y)].symbol() == "🎯" {
                return Some(y);
            }
        }
    }
    None
}

/// Narrow terminals must never panic, and the input/cursor must stay
/// usable: the GoalBar (when present) renders on its own row ABOVE the
/// input, the cursor lands inside the terminal, and a goal is dropped only
/// when the input would otherwise be starved.
#[test]
fn narrow_layout_no_goal_and_goal_only() {
    for (w, h) in [(20u16, 8u16), (16, 6), (12, 5)] {
        // No goal: no GoalBar row, cursor inside the terminal.
        let backend = ratatui::backend::TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = TuiState::default();
        state.input.insert("hello");
        draw(&mut terminal, &mut state).unwrap();
        assert_eq!(
            goal_bar_row(&terminal),
            None,
            "no goal -> no GoalBar row at {w}x{h}"
        );
        let cursor = terminal.backend().cursor_position();
        assert!(
            cursor.y < h,
            "cursor inside terminal at {w}x{h}: {cursor:?}"
        );

        // Goal only: exactly one GoalBar row, above the cursor/input.
        let backend = ratatui::backend::TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = TuiState::default();
        state.input.insert("hello");
        let goal = crate::agent::create_goal(None, "ship it".into(), vec![]).unwrap();
        state.push_agent_event(AgentEvent::GoalUpdated { goal: Some(goal) });
        draw(&mut terminal, &mut state).unwrap();
        let bar = goal_bar_row(&terminal).expect("goal -> GoalBar visible");
        let cursor = terminal.backend().cursor_position();
        assert!(
            bar < cursor.y,
            "GoalBar above cursor at {w}x{h}: bar={bar} cursor={cursor:?}"
        );
        assert!(
            cursor.y < h,
            "cursor inside terminal at {w}x{h}: {cursor:?}"
        );
    }
}

/// Goal + running tasks (collapsed hint and open panel) + typed multi-line
/// input on narrow terminals: no panic, GoalBar (when kept) above the
/// cursor, cursor inside the terminal. The tiny-terminal clamp drops the
/// tasks bar first, then the GoalBar, so the input always keeps its rows.
#[tokio::test]
async fn narrow_layout_goal_with_tasks_and_typed_input() {
    let temp = tempfile::tempdir().unwrap();
    let (_, mut background) = crate::tools::builtins(
        crate::workspace::Workspace::new(temp.path()).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    background.set_event_sender(sender);
    background
        .spawn_with_id(
            "long running task".into(),
            None,
            None,
            None,
            new_exit_slot(),
            |_| {},
            || async { std::future::pending::<String>().await },
        )
        .unwrap();
    for (w, h, panel) in [
        (20u16, 8u16, false),
        (20, 8, true),
        (16, 6, true),
        (12, 5, true),
    ] {
        let backend = ratatui::backend::TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = TuiState {
            background: Some(background.clone()),
            show_tasks: panel,
            ..Default::default()
        };
        // Typed input long enough to wrap at both 20 and 12 columns.
        state
            .input
            .insert("a fairly long typed input line that wraps over several rows at narrow widths");
        let goal =
            crate::agent::create_goal(None, "ship the narrow layout".into(), vec![]).unwrap();
        state.push_agent_event(AgentEvent::GoalUpdated { goal: Some(goal) });
        draw(&mut terminal, &mut state).unwrap();
        let bar = goal_bar_row(&terminal);
        let cursor = terminal.backend().cursor_position();
        if let Some(bar) = bar {
            assert!(
                bar < cursor.y,
                "GoalBar above cursor at {w}x{h} panel={panel}: bar={bar} cursor={cursor:?}"
            );
        }
        assert!(
            cursor.y < h,
            "cursor inside terminal at {w}x{h} panel={panel}: {cursor:?}"
        );
        // The cursor always sits in the bottom input block (3 rows).
        assert!(
            cursor.y >= h.saturating_sub(3),
            "cursor in the input block at {w}x{h} panel={panel}: {cursor:?}"
        );
    }
}

#[test]
fn scrolling_redraw_keeps_blank_scrollback_cells_on_solarized_surfaces() {
    let backend = ratatui::backend::TestBackend::new(12, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState {
        lines: vec![
            DisplayLine {
                text: "  leading and trailing  ".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "   ".into(),
                kind: LineKind::ToolCall,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "+    7 wrapped diff text  ".into(),
                kind: LineKind::Added,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "-    8 trailing   ".into(),
                kind: LineKind::Removed,
                collapsed_summary: None,
            },
        ],
        ..Default::default()
    };

    state.follow();
    draw(&mut terminal, &mut state).unwrap();
    state.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    draw(&mut terminal, &mut state).unwrap();
    assert_eq!(state.window.local_offset, 0);
    assert_eq!(state.window.source_start, 0);
    assert!(!state.window.follow_bottom);
    assert_eq!(
        terminal.backend().buffer()[(0, 0)].bg,
        SOLARIZED_LIGHT.background,
        "the leading blank cell on a normal line is repainted"
    );
    assert_eq!(
        terminal.backend().buffer()[(0, 2)].bg,
        SOLARIZED_LIGHT.element,
        "all-space tool line has its semantic surface"
    );

    state.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    draw(&mut terminal, &mut state).unwrap();
    state.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    draw(&mut terminal, &mut state).unwrap();
    assert_eq!(
        terminal.backend().buffer()[(0, 0)].bg,
        SOLARIZED_LIGHT.element,
        "scrolling reuses the terminal and repaints the all-space row"
    );

    state.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    draw(&mut terminal, &mut state).unwrap();
    state.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    draw(&mut terminal, &mut state).unwrap();
    assert_eq!(
        terminal.backend().buffer()[(0, 0)].bg,
        SOLARIZED_LIGHT.background,
        "scrolling back up clears the tool surface from the leading blank cell"
    );
    state.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    draw(&mut terminal, &mut state).unwrap();

    assert!(
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(12)
            .take(5)
            .flatten()
            .all(|cell| cell.bg != Color::Reset),
        "every output scrollback cell stays on an explicit Solarized surface after scrolling"
    );
}

#[test]
fn attached_view_paints_input_corners_like_the_main_view() {
    let backend = ratatui::backend::TestBackend::new(60, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let (handle, sink, _source) = crate::runner::session_test_channel();
    sink.emit(AgentEvent::Usage {
        context_input: 1_500,
        context_window: Some(4_096),
        session: crate::agent::Usage {
            input_tokens: 1_500,
            output_tokens: 0,
            ..Default::default()
        },
    });
    let mut state = TuiState::default();
    let snapshot = handle.snapshot();
    let status = handle.status();
    state.attach(
        7,
        "demo task".into(),
        handle,
        "deepseek-v4-flash".into(),
        Some("fixer".into()),
        "/repo".into(),
        "sub-abc123".into(),
        None,
        snapshot,
        status,
    );

    draw(&mut terminal, &mut state).unwrap();

    let buffer = terminal.backend().buffer();
    let row_text = |y: u16| -> String {
        (0..60)
            .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
            .collect()
    };
    let bottom = row_text(11);
    assert!(
        bottom.contains("deepseek-v4-flash fixer"),
        "bottom-left shows model role, got: {bottom:?}"
    );
    assert!(
        bottom.contains("/repo 1.5k"),
        "bottom-right shows cwd usage, got: {bottom:?}"
    );
    let top = row_text(9);
    assert!(
        top.contains("sub-abc123"),
        "top-right shows the session id, got: {top:?}"
    );
    // The title (top-row of the input block) starts with the status
    // followed by the subagent label. After attach with no
    // BackgroundCompleted, the subagent is in thinking state.
    assert!(
        top.contains("thinking… — subagent #7"),
        "title must show status before subagent label, got: {top:?}"
    );
    // The first display character after the block drawing is the spinner.
    let first_chars: String = top.chars().take(2).collect();
    assert!(
        first_chars.starts_with('┌'),
        "title row must start with the top-left corner, got: {first_chars:?}"
    );
    assert!(
        first_chars.chars().nth(1) == Some('⠋'),
        "spinner must be the second character (after the corner), got: {first_chars:?}"
    );
}

#[test]
fn attached_title_shows_finished_before_subagent_label() {
    let backend = ratatui::backend::TestBackend::new(60, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let (_handle, sink, _source) = crate::runner::session_test_channel();
    // Emit a completion so the attach marks the view as finished.
    sink.emit(AgentEvent::BackgroundCompleted {
        subagent_session_id: None,
        archived_only: false,
        id: 3,
        output: "done".into(),
        label: None,
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    });
    let mut state = TuiState::default();
    let snapshot = _handle.snapshot();
    let status = _handle.status();
    state.attach(
        3,
        "quick job".into(),
        _handle,
        String::new(),
        None,
        String::new(),
        String::new(),
        None,
        snapshot,
        status,
    );
    draw(&mut terminal, &mut state).unwrap();

    let buffer = terminal.backend().buffer();
    let top: String = (0..60)
        .map(|x| buffer[(x, 9)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert!(
        top.contains("finished — subagent #3"),
        "finished view must have status before subagent label, got: {top:?}"
    );
    assert!(
        !top.contains("(finished)"),
        "must not use old parenthesized format, got: {top:?}"
    );
}

#[test]
fn attached_title_shows_idle_status_before_subagent_label() {
    let backend = ratatui::backend::TestBackend::new(60, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let (_handle, sink, _source) = crate::runner::session_test_channel();
    // Emit a user prompt so the session has content but is not busy:
    // with the status receiver the title reflects the runner's real
    // state, and an idle (waiting-for-input) subagent shows "idle" —
    // the old synthetic "running" state is gone.
    sink.emit(AgentEvent::UserPrompt {
        text: "do work".into(),
        images: vec![],
    });
    sink.emit(AgentEvent::AssistantText("working...".into()));
    let (handle2, _sink2, _source2) = crate::runner::session_test_channel();
    let mut state = TuiState::default();
    let snapshot = handle2.snapshot();
    let status = handle2.status();
    state.attach(
        5,
        "long job".into(),
        handle2,
        String::new(),
        None,
        String::new(),
        String::new(),
        None,
        snapshot,
        status,
    );
    // The attach with no messages sets busy=thinking; override to
    // simulate an idle subagent (status Idle, no spinner), which is
    // what run_inner's per-iteration status refresh would do.
    let attached = state.attached.as_mut().unwrap();
    attached.state.busy = None;
    attached.finished = false;
    draw(&mut terminal, &mut state).unwrap();

    let buffer = terminal.backend().buffer();
    let top: String = (0..60)
        .map(|x| buffer[(x, 9)].symbol().chars().next().unwrap_or(' '))
        .collect();
    assert!(
        top.contains("idle — subagent #5"),
        "idle view must have status before subagent label, got: {top:?}"
    );
    assert!(
        !top.contains("(idle)"),
        "must not use old parenthesized format, got: {top:?}"
    );
}

#[test]
fn cwd_usage_text_shortens_home_to_tilde() {
    let home = std::env::var_os("HOME").expect("tests run with HOME set");
    let home = home.to_string_lossy().into_owned();
    let (text, fg) = cwd_usage_text(&format!("{home}/work"), 0, None);
    assert_eq!(text, "~/work", "paths under $HOME collapse to ~");
    assert_eq!(fg, SOLARIZED_LIGHT.orange, "zero tokens uses orange");
    let (text, _fg) = cwd_usage_text(&home, 0, None);
    assert_eq!(text, "~", "$HOME itself collapses to ~");
    let (text, _fg) = cwd_usage_text("/elsewhere", 0, None);
    assert_eq!(text, "/elsewhere", "paths outside $HOME stay absolute");
    let (text, _fg) = cwd_usage_text(&format!("{home}x"), 0, None);
    assert_eq!(
        text,
        format!("{home}x"),
        "a sibling sharing the prefix is not shortened"
    );
    let (text, _fg) = cwd_usage_text(&format!("{home}/work"), 1_500, None);
    assert_eq!(
        text, "~/work 1.5k",
        "token count still appended after shortening"
    );
}

#[test]
fn cwd_usage_text_shows_percentage_with_context_window() {
    let (text, fg) = cwd_usage_text("/repo", 45_000, Some(131_072));
    assert_eq!(text, "/repo 45.0k 34%");
    assert_eq!(fg, SOLARIZED_LIGHT.orange, "34% < 80% uses orange");
}

#[test]
fn cwd_usage_text_uses_red_at_80_percent_or_higher() {
    let (text, fg) = cwd_usage_text("/repo", 104_858, Some(131_072));
    // 104858 / 131072 ≈ 80.0% — at the boundary
    assert!(text.contains("80%"), "text = {text:?}");
    assert_eq!(fg, SOLARIZED_LIGHT.red, ">= 80% uses red");

    let (text, fg) = cwd_usage_text("/repo", 131_072, Some(131_072));
    assert!(text.contains("100%"), "text = {text:?}");
    assert_eq!(fg, SOLARIZED_LIGHT.red);

    let (_text, fg) = cwd_usage_text("/repo", 1_500, Some(131_072));
    assert_eq!(fg, SOLARIZED_LIGHT.orange, "1% uses orange");
}

#[test]
fn cwd_usage_text_behaves_normally_without_window() {
    let (text, fg) = cwd_usage_text("/repo", 1_500, None);
    assert_eq!(text, "/repo 1.5k");
    assert_eq!(fg, SOLARIZED_LIGHT.orange);
}

#[tokio::test]
async fn tasks_panel_tags_rows_with_the_agent_role() {
    let backend = ratatui::backend::TestBackend::new(50, 14);
    let mut terminal = Terminal::new(backend).unwrap();
    let (_, mut background) = crate::tools::builtins(
        crate::workspace::Workspace::new(".").unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    background.set_event_sender(sender);
    background
        .spawn_with_id(
            "find the render site".into(),
            Some("explorer".into()),
            None,
            None, // display_meta
            new_exit_slot(),
            |_| {},
            || async { "done".into() },
        )
        .unwrap();
    background
        .spawn_with_id(
            "sleep 5".into(),
            None,
            None,
            None, // display_meta
            new_exit_slot(),
            |_| {},
            || async { "done".into() },
        )
        .unwrap();
    let mut state = TuiState {
        background: Some(background),
        show_tasks: true,
        ..Default::default()
    };

    draw(&mut terminal, &mut state).unwrap();

    let buffer = terminal.backend().buffer();
    let text: String = buffer
        .content()
        .iter()
        .map(|cell| cell.symbol().chars().next().unwrap_or(' '))
        .collect();
    assert!(
        text.contains("[explorer] find the render site"),
        "role-tagged row, got: {text:?}"
    );
    assert!(
        text.contains("sleep 5"),
        "untagged bash row still shows its label"
    );
    assert!(
        !text.contains("[] sleep 5"),
        "bash row has no empty role tag"
    );
}

#[tokio::test]
async fn tasks_panel_selection_highlight_shows_on_non_attachable_task() {
    // Every selected task row uses SOLARIZED_LIGHT.selection as the
    // background, regardless of attachability (the old guard only
    // highlighted attachable tasks).
    let (_, mut background) = crate::tools::builtins(
        crate::workspace::Workspace::new(".").unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    background.set_event_sender(sender);
    for label in ["task-alpha", "task-beta"] {
        background
            .spawn_with_id(
                label.into(),
                None,
                None,
                None,
                new_exit_slot(),
                |_| {},
                || async { std::future::pending::<String>().await },
            )
            .unwrap();
    }
    let mut state = TuiState {
        background: Some(background),
        show_tasks: true,
        task_cursor: 0,
        ..Default::default()
    };

    let backend = ratatui::backend::TestBackend::new(50, 14);
    let mut terminal = Terminal::new(backend).unwrap();
    draw(&mut terminal, &mut state).unwrap();

    let buf = terminal.backend().buffer();
    // tasks_bar starts at y=6 (height 5); block inner starts at (1, 7).
    // Header is at y=7, task rows at y=8 (cursor=0) and y=9.
    assert_eq!(
        buf[(1, 8)].bg,
        SOLARIZED_LIGHT.selection,
        "selected task row has selection background"
    );
    assert_eq!(
        buf[(1, 9)].bg,
        SOLARIZED_LIGHT.panel,
        "non-selected task row keeps panel background"
    );

    // Same selection for cursor=1 (second task).
    state.task_cursor = 1;
    draw(&mut terminal, &mut state).unwrap();
    let buf = terminal.backend().buffer();
    assert_eq!(
        buf[(1, 9)].bg,
        SOLARIZED_LIGHT.selection,
        "cursor=1 highlights the second task"
    );
    assert_eq!(
        buf[(1, 8)].bg,
        SOLARIZED_LIGHT.panel,
        "non-selected first task keeps panel background"
    );
}

#[tokio::test]
async fn cancel_selected_task_leaves_projection_to_runner() {
    // Semantic change: the TUI no longer touches the durable projection.
    // The runner owns it and drops a task's row only once that task's real
    // completion is durably committed and acked, so a user cancel from the
    // panel must leave the row in place for the completion to clear.
    let temp = tempfile::tempdir().unwrap();
    let (_, mut background) = crate::tools::builtins(
        crate::workspace::Workspace::new(temp.path()).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    background.set_event_sender(sender);
    background
        .spawn_with_id(
            "task".into(),
            None,
            None,
            None,
            new_exit_slot(),
            |_| {},
            || async { std::future::pending::<String>().await },
        )
        .unwrap();
    let id = background.running()[0].id;
    // Seed the projection the runner would own for this live task.
    crate::session_store::SessionStore::Jsonl
        .project_background_tasks(
            temp.path(),
            "cancel-store",
            &[crate::session_store::ProjectedBackgroundTask {
                id,
                label: "task".into(),
                full_command: None,
                subagent_session_id: None,
            }],
        )
        .await
        .unwrap();
    assert_eq!(
        crate::session::Session::peek_unfinished_background(temp.path(), "cancel-store")
            .unwrap()
            .len(),
        1,
        "the seeded projection row exists before the cancel"
    );
    let mut state = TuiState {
        background: Some(background.clone()),
        cwd: temp.path().display().to_string(),
        session_id: "cancel-store".into(),
        ..Default::default()
    };

    state.cancel_selected_task();

    // The in-memory task is gone, but the projection row is not: only the
    // runner's post-completion reconciliation may delete it.
    assert!(
        background.running().is_empty(),
        "cancel must drop the in-memory task"
    );
    let rows =
        crate::session::Session::peek_unfinished_background(temp.path(), "cancel-store").unwrap();
    assert_eq!(
        rows.len(),
        1,
        "the TUI must not delete the durable projection row"
    );
    assert_eq!(rows[0].task_id, id);
}

#[tokio::test]
async fn cancel_selected_task_cancels_any_task_and_clamps_cursor() {
    // cancel_selected_task must remove the task at cursor even when the
    // attachable probe returns true for that id, then clamp cursor.
    let (_, mut background) = crate::tools::builtins(
        crate::workspace::Workspace::new(".").unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    background.set_event_sender(sender);

    // Three never-finishing tasks (ids 1, 2, 3).
    for _ in 0..3 {
        background
            .spawn_with_id(
                "task".into(),
                None,
                None,
                None,
                new_exit_slot(),
                |_| {},
                || async { std::future::pending::<String>().await },
            )
            .unwrap();
    }
    let running = background.running();
    assert_eq!(running.len(), 3);
    let task2_id = running[1].id; // middle task

    // Attachable probe returns true for task2_id specifically.
    let mut state = TuiState {
        background: Some(background),
        task_cursor: 1,
        ..Default::default()
    };
    state.attachable = Some(Box::new(move |id| id == task2_id));

    // Cancel the attachable task — should succeed despite the probe.
    state.cancel_selected_task();
    tokio::task::yield_now().await; // let spawned task abort settle

    let updated = state
        .background
        .as_ref()
        .map(|b| b.running())
        .unwrap_or_default();
    assert_eq!(
        updated.len(),
        2,
        "cancelled attachable task was removed from registry"
    );
    assert!(
        !updated.iter().any(|t| t.id == task2_id),
        "task {task2_id} was cancelled"
    );
    // Cursor clamped to min(1, 2-1) = 1 (still valid).
    assert_eq!(state.task_cursor, 1);

    // Cancel the last task: cursor should clamp downward.
    state.task_cursor = 1;
    let last_id = state
        .background
        .as_ref()
        .map(|b| b.running())
        .unwrap_or_default()[1]
        .id;
    state.cancel_selected_task();
    tokio::task::yield_now().await;

    let remaining = state
        .background
        .as_ref()
        .map(|b| b.running())
        .unwrap_or_default();
    assert_eq!(remaining.len(), 1);
    assert!(!remaining.iter().any(|t| t.id == last_id));
    // Cursor clamped from 1 to min(1, 1-1) = 0.
    assert_eq!(state.task_cursor, 0);

    // Cancel the last remaining task: cursor stays at 0 (empty list).
    state.cancel_selected_task();
    tokio::task::yield_now().await;
    let empty = state
        .background
        .as_ref()
        .map(|b| b.running())
        .unwrap_or_default();
    assert!(empty.is_empty());
    assert_eq!(state.task_cursor, 0, "cursor at 0 when list is empty");
}

#[test]
fn handle_panel_key_routes_x_ctrl_c_esc_f2() {
    let mut state = TuiState {
        show_tasks: true,
        ..Default::default()
    };

    // Ctrl-C → CancelTask (does not close panel).
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(state.handle_panel_key(ctrl_c), PanelAction::CancelTask);
    assert!(state.show_tasks, "CancelTask does not close panel");

    // x → CancelTask.
    let x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty());
    assert_eq!(state.handle_panel_key(x), PanelAction::CancelTask);
    assert!(state.show_tasks);

    // Esc → ClosePanel.
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::empty());
    assert_eq!(state.handle_panel_key(esc), PanelAction::ClosePanel);
    assert!(!state.show_tasks, "ClosePanel hides the panel");

    // F2 → ClosePanel.
    state.show_tasks = true;
    let f2 = KeyEvent::new(KeyCode::F(2), KeyModifiers::empty());
    assert_eq!(state.handle_panel_key(f2), PanelAction::ClosePanel);
    assert!(!state.show_tasks);

    // Plain character → Passthrough (panel stays open).
    state.show_tasks = true;
    let a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::empty());
    assert_eq!(state.handle_panel_key(a), PanelAction::Passthrough);
    assert!(state.show_tasks, "Passthrough leaves the panel open");
}

#[test]
fn draw_renders_normal_lines_as_markdown() {
    // A heading, an inline-code line, and a fenced code block all get
    // their markdown styles, and every painted cell keeps an explicit
    // Solarized background (no Reset leaking through the markdown path).
    let backend = ratatui::backend::TestBackend::new(30, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState::default();
    state.push_line("## Summary".into(), LineKind::Normal);
    state.push_line("run `cargo test` now".into(), LineKind::Normal);
    state.push_line("```".into(), LineKind::Normal);
    state.push_line("let x = 1;".into(), LineKind::Normal);
    state.push_line("```".into(), LineKind::Normal);
    state.window.follow_bottom = false;
    draw(&mut terminal, &mut state).unwrap();

    let buffer = terminal.backend().buffer();
    assert!(
        buffer.content().iter().all(|cell| cell.bg != Color::Reset),
        "markdown path must keep explicit Solarized backgrounds"
    );
    // The code-block line sits on the element (panel) background.
    let code_row_y = 3; // "## Summary", inline line, fence, then code
    assert_eq!(buffer[(0, code_row_y)].bg, SOLARIZED_LIGHT.element);
}

#[test]
fn dim_line_does_not_reset_markdown_code_fence() {
    // A background-completion aside (Dim) interleaving with a streaming
    // assistant message must not reset the code-fence state: the fenced
    // lines after the aside keep the panel background.
    let backend = ratatui::backend::TestBackend::new(40, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState::default();
    state.push_line("before\n```\ncode one".into(), LineKind::Normal);
    state.push_line("[background task 3 completed]".to_string(), LineKind::Dim);
    state.push_line("code two\n```\nafter".into(), LineKind::Normal);
    state.window.follow_bottom = false;
    draw(&mut terminal, &mut state).unwrap();

    let buffer = terminal.backend().buffer();
    let row_text = |y: u16| -> String {
        (0..40)
            .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
            .collect::<String>()
            .trim_end()
            .to_owned()
    };
    assert_eq!(row_text(0), "before");
    assert_eq!(row_text(1), "```");
    assert_eq!(row_text(2), "code one");
    assert_eq!(row_text(3), "[background task 3 completed]");
    assert_eq!(row_text(4), "code two");
    assert_eq!(row_text(5), "```");
    assert_eq!(row_text(6), "after");
    // Both fenced lines keep the panel background across the Dim aside.
    assert_eq!(buffer[(0, 2)].bg, SOLARIZED_LIGHT.element);
    assert_eq!(buffer[(0, 4)].bg, SOLARIZED_LIGHT.element);
    // Lines after the fence close are back on the body background.
    assert_eq!(buffer[(0, 6)].bg, SOLARIZED_LIGHT.background);
}

#[test]
fn markdown_preserves_embedded_newlines_across_a_code_block() {
    // A Normal line embedding newlines must render one visual row per
    // segment (no collapsed newlines), and the code fence opened on one
    // segment still applies to the next.
    let backend = ratatui::backend::TestBackend::new(40, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState::default();
    state.push_line(
        "before\n```\ncode line\n```\nafter".into(),
        LineKind::Normal,
    );
    state.window.follow_bottom = false;
    draw(&mut terminal, &mut state).unwrap();

    let buffer = terminal.backend().buffer();
    let row_text = |y: u16| -> String {
        (0..40)
            .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
            .collect::<String>()
            .trim_end()
            .to_owned()
    };
    assert_eq!(row_text(0), "before");
    assert_eq!(row_text(1), "```");
    assert_eq!(row_text(2), "code line");
    assert_eq!(row_text(3), "```");
    assert_eq!(row_text(4), "after");
    // The code line keeps the panel background from the still-open fence.
    assert_eq!(buffer[(0, 2)].bg, SOLARIZED_LIGHT.element);
    // Lines after the fence close are back on the body background.
    assert_eq!(buffer[(0, 4)].bg, SOLARIZED_LIGHT.background);
}

#[test]
fn draw_uses_semantic_solarized_message_styles() {
    let backend = ratatui::backend::TestBackend::new(50, 14);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState {
        window: ScrollWindow {
            follow_bottom: false,
            source_end: 8, // matches lines.len()
            ..Default::default()
        },
        lines: vec![
            DisplayLine {
                text: "normal".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "dim".into(),
                kind: LineKind::Dim,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "user".into(),
                kind: LineKind::User,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "tool".into(),
                kind: LineKind::ToolCall,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "ok".into(),
                kind: LineKind::ToolResult,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "error".into(),
                kind: LineKind::ToolError,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "+    7 added".into(),
                kind: LineKind::Added,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "-    7 removed".into(),
                kind: LineKind::Removed,
                collapsed_summary: None,
            },
        ],
        ..Default::default()
    };
    draw(&mut terminal, &mut state).unwrap();

    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(0, 0)].fg, SOLARIZED_LIGHT.text);
    assert_eq!(buffer[(0, 1)].fg, SOLARIZED_LIGHT.muted);
    assert!(buffer[(0, 1)].modifier.contains(Modifier::DIM));
    assert_eq!(buffer[(0, 2)].fg, SOLARIZED_LIGHT.cyan);
    assert_eq!(buffer[(0, 3)].bg, SOLARIZED_LIGHT.element);
    assert_eq!(buffer[(0, 3)].fg, SOLARIZED_LIGHT.violet);
    assert_eq!(buffer[(0, 4)].fg, SOLARIZED_LIGHT.green);
    assert_eq!(buffer[(0, 5)].fg, SOLARIZED_LIGHT.red);
    assert_eq!(buffer[(7, 6)].bg, SOLARIZED_LIGHT.diff_added_background);
    assert_eq!(
        buffer[(0, 6)].bg,
        SOLARIZED_LIGHT.diff_added_line_number_background
    );
    assert_eq!(buffer[(7, 7)].bg, SOLARIZED_LIGHT.diff_removed_background);
    assert_eq!(
        buffer[(0, 7)].bg,
        SOLARIZED_LIGHT.diff_removed_line_number_background
    );
}

#[test]
fn busy_enqueue_renders_queue_bar() {
    let backend = ratatui::backend::TestBackend::new(50, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState {
        busy: Some(BusyState::thinking()),
        ..TuiState::default()
    };
    state.push_agent_event(AgentEvent::PromptQueued("follow up".into()));
    draw(&mut terminal, &mut state).unwrap();

    let buffer = terminal.backend().buffer();
    // input is three rows high; with one queue row, the banner sits at y=6.
    let row: String = buffer.content()[6 * 50..7 * 50]
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(row.contains("queued 1: follow up"));
    let first = &buffer[(0, 6)];
    assert_eq!(first.fg, SOLARIZED_LIGHT.ink);
    assert_eq!(first.bg, SOLARIZED_LIGHT.blue);
    assert!(first.modifier.contains(Modifier::BOLD));
    assert_eq!(buffer[(49, 6)].bg, SOLARIZED_LIGHT.blue);
    assert!(state.lines.is_empty(), "queued prompt entered scrollback");
}

#[test]
fn prompt_consumption_drains_duplicate_prompts_fifo() {
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::PromptQueued("same".into()));
    state.push_agent_event(AgentEvent::PromptQueued("same".into()));
    state.push_agent_event(AgentEvent::PromptQueued("last".into()));

    state.push_agent_event(AgentEvent::PromptConsumed);
    assert_eq!(
        state.queued.iter().cloned().collect::<Vec<_>>(),
        ["same", "last"]
    );
    state.push_agent_event(AgentEvent::UserPrompt {
        text: "same".into(),
        images: vec![],
    });
    assert_eq!(state.lines.last().unwrap().text, "you> same");
}

#[test]
fn user_prompt_resets_active_stream_lane() {
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::AssistantDelta("answer".into()));
    state.push_agent_event(AgentEvent::UserPrompt {
        text: "next".into(),
        images: vec![],
    });
    state.push_agent_event(AgentEvent::AssistantDelta("new answer".into()));

    assert_eq!(state.lines.len(), 3);
    assert_eq!(state.lines[1].text, "you> next");
    assert_eq!(state.lines[2].text, "new answer");
}

#[test]
fn background_completion_ends_stream_lane_so_next_delta_starts_fresh_line() {
    // A background-completion notice interleaving with a streaming
    // assistant message must end the active lane: otherwise the next
    // AssistantDelta appends to the Dim line and the body loses its
    // markdown rendering (Dim lines are plain-text wrapped).
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::AssistantDelta("```rust\nlet x = 1;".into()));
    state.push_agent_event(AgentEvent::BackgroundCompletionNotice {
        subagent_session_id: None,
        archived_only: false,
        id: 7,
        output: "built ok".into(),
        label: Some("build".into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    });
    state.push_agent_event(AgentEvent::AssistantDelta("\nlet y = 2;\n```".into()));

    assert_eq!(
        state.lines.len(),
        4,
        "body, header, body line, fresh body line"
    );
    assert_eq!(state.lines[0].kind, LineKind::Normal);
    assert_eq!(state.lines[0].text, "```rust\nlet x = 1;");
    assert_eq!(state.lines[1].kind, LineKind::Dim);
    assert!(
        state.lines[1]
            .text
            .starts_with("[background task 7 completed")
    );
    assert_eq!(state.lines[2].kind, LineKind::Dim);
    assert_eq!(state.lines[2].text, "built ok");
    // The delta after the notice starts a NEW Normal line instead of
    // appending to the Dim line.
    assert_eq!(state.lines[3].kind, LineKind::Normal);
    assert_eq!(state.lines[3].text, "\nlet y = 2;\n```");
}

#[test]
fn input_title_distinguishes_compaction_from_model_thinking() {
    let backend = ratatui::backend::TestBackend::new(40, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = TuiState {
        busy: Some(BusyState::thinking()),
        ..Default::default()
    };
    draw(&mut terminal, &mut state).unwrap();
    let thinking_title: String = terminal.backend().buffer().content()[7 * 40..8 * 40]
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(thinking_title.contains("thinking…"));
    assert!(thinking_title.contains(BusyState::SPINNER[0].to_string().as_str()));
    assert!(!thinking_title.contains("compaction…"));

    state.busy = Some(BusyState::compacting());
    draw(&mut terminal, &mut state).unwrap();
    let compaction_title: String = terminal.backend().buffer().content()[7 * 40..8 * 40]
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(compaction_title.contains("compaction…"));
    assert!(!compaction_title.contains("thinking…"));
}

#[test]
fn input_edits_unicode_at_character_boundaries() {
    let mut input = InputBuffer::default();
    input.insert("你好a");
    input.left();
    input.backspace();
    input.insert("世");
    input.end();
    input.delete();
    assert_eq!(input.text, "你世a");
    assert_eq!(input.cursor, 3);
}

#[test]
fn unicode_cursor_uses_terminal_display_width() {
    let mut input = InputBuffer::default();
    input.insert("你好a");
    assert_eq!(input.wrapped_cursor(80), (0, 5));
}

#[test]
fn empty_content_delta_does_not_split_the_reasoning_line() {
    // kimi interleaves empty `content: ""` chunks into the reasoning
    // stream. Each one must NOT flip the active lane, or the reasoning
    // text scatters across many `thinking: ` lines.
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::AssistantDelta("".into()));
    state.push_agent_event(AgentEvent::ReasoningDelta("plan".into()));
    state.push_agent_event(AgentEvent::AssistantDelta("".into()));
    state.push_agent_event(AgentEvent::ReasoningDelta(" more".into()));
    let thinking: Vec<_> = state
        .lines
        .iter()
        .filter(|line| line.kind == LineKind::Thinking)
        .collect();
    assert_eq!(thinking.len(), 1, "reasoning must stay on one line");
    assert_eq!(thinking[0].text, "thinking: plan more");
}

/// Extract the text of a rendered visual row (same span-join as the
/// `text` closures in ux_tests).
fn rendered_text(line: &ratatui::text::Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// Parse the `(N 行)` row count out of a collapsed thinking summary row.
fn summary_row_count(line: &ratatui::text::Line<'_>) -> usize {
    let text = rendered_text(line);
    text.split_once('(')
        .and_then(|(_, rest)| rest.split_once(" 行)"))
        .and_then(|(n, _)| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("no (N 行) count in summary row: {text:?}"))
}

#[test]
fn thinking_lines_render_collapsed_by_default() {
    // A fresh session collapses model reasoning to a single summary row.
    let mut state = TuiState::default();
    assert!(
        state.collapse_thinking.0,
        "new sessions default to collapsed"
    );
    state.push_agent_event(AgentEvent::ReasoningDelta("plan ".into()));
    state.push_agent_event(AgentEvent::ReasoningDelta("more".into()));
    assert_eq!(state.lines.len(), 1);
    assert_eq!(state.lines[0].kind, LineKind::Thinking);
    // Scroll accounting and rendering must agree: one visual row.
    assert_eq!(line_visual_rows(&state.lines[0], 40, true), 1);
    let visual = render_window(&state.lines, 0, state.lines.len(), 40, true);
    assert_eq!(
        visual.len(),
        1,
        "collapsed thinking renders one summary row"
    );
    let text = rendered_text(&visual[0]);
    assert!(text.starts_with("▸ thinking"), "{text}");
    assert!(text.contains("(1 行)"), "{text}");
    assert!(text.contains("Tab 展开"), "{text}");
}

#[test]
fn tab_toggles_thinking_collapse_between_summary_and_full_text() {
    let mut state = TuiState::default();
    // Long enough to wrap at width 20, so the expanded form is multi-row.
    state.push_agent_event(AgentEvent::ReasoningDelta("word ".repeat(30)));
    let full_rows = hard_wrap(&state.lines[0].text, 20).len();
    assert!(full_rows > 1, "test text must wrap when expanded");
    assert_eq!(line_visual_rows(&state.lines[0], 20, true), 1);
    assert_eq!(render_window(&state.lines, 0, 1, 20, true).len(), 1);

    // Tab expands: the full wrapped text returns, and scroll accounting
    // follows the same flag.
    let _ = state.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(!state.collapse_thinking.0);
    assert_eq!(line_visual_rows(&state.lines[0], 20, false), full_rows);
    assert_eq!(
        render_window(&state.lines, 0, 1, 20, false).len(),
        full_rows
    );

    // Tab again collapses back to a single summary row.
    let _ = state.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(state.collapse_thinking.0);
    assert_eq!(render_window(&state.lines, 0, 1, 20, true).len(), 1);
}

#[test]
fn collapsed_thinking_summary_count_tracks_streaming_deltas() {
    let mut state = TuiState::default();
    assert!(state.collapse_thinking.0);
    state.push_agent_event(AgentEvent::ReasoningDelta("alpha ".repeat(30)));
    assert_eq!(state.lines.len(), 1);
    let n_before = summary_row_count(&render_window(&state.lines, 0, 1, 20, true)[0]);

    // Streaming deltas keep appending to the same line while collapsed;
    // the summary's row count grows with the accumulated text.
    state.push_agent_event(AgentEvent::ReasoningDelta("beta ".repeat(60)));
    assert_eq!(
        state.lines.len(),
        1,
        "deltas still merge into one thinking line"
    );
    let visual = render_window(&state.lines, 0, 1, 20, true);
    assert_eq!(visual.len(), 1, "still a single collapsed summary row");
    let n_after = summary_row_count(&visual[0]);
    assert!(
        n_after > n_before,
        "summary count grew {n_before} -> {n_after}"
    );
}

#[test]
fn collapsed_thinking_summary_count_survives_local_window_truncation() {
    // Production rendering goes through local_window_lines, which caps the
    // window at MAX_RENDER_BYTES. A thinking block larger than the cap is
    // truncated there; the collapsed summary's (N 行) count must still
    // reflect the FULL pre-truncation text, not the truncated tail. The
    // count now comes from the per-line cache, which is refreshed on the
    // source line when the text changes (the width must be known — a draw
    // has happened — for the cache to be populated).
    let mut state = TuiState::default();
    assert!(state.collapse_thinking.0);
    let width = 20;
    state.inner_width = width;
    state.push_agent_event(AgentEvent::ReasoningDelta("word ".repeat(MAX_RENDER_BYTES)));
    assert_eq!(state.lines.len(), 1);
    assert!(
        state.lines[0].text.len() > MAX_RENDER_BYTES,
        "test text must exceed the local-window byte cap"
    );
    let full_rows = hard_wrap(&state.lines[0].text, width).len();
    let window = ScrollWindow {
        source_start: 0,
        source_end: 1,
        ..ScrollWindow::new()
    };
    // The source line carries the cache computed from its full text.
    let expected_summary = collapsed_summary_for(&state.lines[0].text, width);
    assert_eq!(
        state.lines[0]
            .collapsed_summary
            .as_ref()
            .map(|c| c.text.as_str()),
        Some(expected_summary.as_str()),
        "delta append must cache the full-text summary"
    );

    // Collapsed: the local copy truncates the text (the byte cap applies to
    // every line now) but carries the cache, so the summary count is exact.
    let local = local_window_lines(&state.lines, &window, true);
    assert_eq!(local.len(), 1);
    assert!(
        local[0].text.len() < state.lines[0].text.len(),
        "collapsed truncated thinking must no longer keep its full text"
    );
    assert_eq!(local[0].text.len(), MAX_RENDER_BYTES);
    assert_eq!(
        local[0].collapsed_summary.as_ref().map(|c| c.text.as_str()),
        Some(expected_summary.as_str()),
        "the cache is cloned into the local copy"
    );
    let visual = render_window(&local, 0, 1, width, true);
    assert_eq!(visual.len(), 1, "still a single collapsed summary row");
    assert_eq!(
        summary_row_count(&visual[0]),
        full_rows,
        "summary count must reflect the full pre-truncation text"
    );
    // Sanity: the truncated tail alone would underestimate the count.
    let tail = &state.lines[0].text[state.lines[0].text.len() - MAX_RENDER_BYTES..];
    assert!(hard_wrap(tail, width).len() < full_rows);

    // Expanded (or non-thinking lines): the byte cap stays in force and
    // only the bounded tail is carried into the renderer.
    let local_expanded = local_window_lines(&state.lines, &window, false);
    assert_eq!(local_expanded.len(), 1);
    assert!(
        local_expanded[0].text.len() < state.lines[0].text.len(),
        "expanded path must keep the bounded tail"
    );
    assert!(local_expanded[0].text.len() <= MAX_RENDER_BYTES);
}

#[test]
fn collapsed_thinking_render_reads_cache_and_stays_bounded() {
    // The collapsed render path must read the per-line cache instead of
    // hard-wrapping the full text: rendering a thinking block larger than
    // the 64 KiB local-window cap produces exactly one small summary row
    // whose text is the cached string — the body is never materialized.
    let mut state = TuiState::default();
    assert!(state.collapse_thinking.0);
    let width = 30;
    state.inner_width = width;
    state.push_agent_event(AgentEvent::ReasoningDelta("word ".repeat(MAX_RENDER_BYTES)));
    assert!(state.lines[0].text.len() > MAX_RENDER_BYTES);
    let summary = state.lines[0]
        .collapsed_summary
        .as_ref()
        .map(|c| c.text.clone())
        .expect("cache is populated at append time once the width is known");
    let window = ScrollWindow {
        source_start: 0,
        source_end: 1,
        ..ScrollWindow::new()
    };
    // The bounded local copy feeds rendering, exactly like production draw.
    let local = local_window_lines(&state.lines, &window, true);
    assert_eq!(local[0].text.len(), MAX_RENDER_BYTES);
    assert_eq!(
        local[0].collapsed_summary.as_ref().map(|c| c.text.as_str()),
        Some(summary.as_str()),
        "cache is carried through the truncating local window"
    );
    let visual = render_window(&local, 0, 1, width, true);
    assert_eq!(visual.len(), 1, "collapsed renders exactly one row");
    let text = rendered_text(&visual[0]);
    assert_eq!(text, summary, "render outputs the cache verbatim");
    assert!(
        text.len() < MAX_RENDER_BYTES && !text.contains("word"),
        "rendered output is the small summary, not the wrapped body"
    );
}

#[test]
fn incremental_rows_matches_full_wrap_on_edge_cases() {
    // Every (old, delta) pair must extend the wrapped state exactly as
    // hard_wrap of the concatenated text would: partial-last-row merge,
    // exactly-full last row, empty text / trailing-newline empty row, wide
    // chars (exact fit and overflow), newlines inside and at the head of
    // the delta. Swept across many widths so the boundary conditions
    // (last_width == 0, last_width == width, wide-char fits) all fire.
    let cases: &[(&str, &str)] = &[
        ("ab", "cd"),
        ("ab", "cdef"),
        ("ab", "中"),
        ("ab", "中a"),
        ("a", "中"),        // wide char fits exactly in the free space
        ("ab中", "x"),      // wide char inside the old last row
        ("abcd", "e"),      // last row exactly full
        ("abcd", "\nrest"), // full last row + newline-headed delta
        ("abcd", "\n"),
        ("abcd\nwxyz", "\nrest"),
        ("", "hello"),    // empty text
        ("", "中中"),     // empty text + wide chars
        ("ab\n", "x"),    // trailing newline: empty last row
        ("ab\n", "\n"),   // trailing newline + newline delta
        ("ab", "\nrest"), // partial last row + newline-headed delta
        ("ab", "\n"),     // delta is only a newline
        ("ab", "\n\nrest"),
        // Zero-width characters (combining accent U+0301, variation
        // selector U+FE0F, ZWJ U+200D) never fire a wrap break: they must
        // attach to the old row — even one that is exactly full — instead
        // of starting a phantom new row, exactly like hard_wrap of the
        // concatenated text.
        ("a", "\u{0301}"),                  // zero-width delta onto a full last row
        ("a", "\u{0301}b"),                 // zero-width prefix then a normal char
        ("a", "\u{0301}\n"),                // zero-width prefix then a newline
        ("a", "\u{0301}\nrest"),            // zero-width prefix, newline, more text
        ("a", "\u{FE0F}"),                  // variation selector onto a full last row
        ("a", "\u{FE0F}x"),                 // variation selector then a normal char
        ("a", "x\u{FE0F}"),                 // variation selector after a char
        ("ab", "\u{0301}"),                 // zero-width delta onto a partial last row
        ("ab", "\u{0301}c"),                // zero-width prefix, partial last row
        ("ab", "\u{200D}\u{0301}\u{FE0F}"), // all-zero-width delta
        ("a", "\u{1F468}\u{200D}\u{1F469}"), // ZWJ family sequence
        ("\u{1F468}\u{200D}\u{1F469}", "x"), // old last row holds a ZWJ seq
        ("abcd\u{1F468}\u{200D}\u{1F469}", "\u{0301}"), // full row + ZWJ + accent
    ];
    for width in 1..=8usize {
        for &(old, delta) in cases {
            let (old_rows, old_last) = wrap_state(old, width);
            let got = incremental_rows(delta, width, old_rows, old_last);
            assert_eq!(
                got,
                wrap_state(&format!("{old}{delta}"), width),
                "old={old:?} delta={delta:?} width={width}"
            );
        }
    }
}

#[test]
fn collapsed_summary_incremental_deltas_match_full_wrap() {
    // Streaming many small ReasoningDeltas must maintain the cached
    // (N 行) count incrementally; at every step it must equal a full
    // hard_wrap of the accumulated text, including wide chars, newlines
    // and a delta that exactly fills the last row.
    let mut state = TuiState::default();
    let width = 23;
    state.inner_width = width;
    let deltas = [
        "word ".repeat(5),
        "中中中".to_string(),
        "narrow tail".to_string(),
        "\nnewline head".to_string(),
        "  pad  ".to_string(),
        "\u{0301}".to_string(),  // combining accent: zero-width chunk
        "x\u{FE0F}".to_string(), // variation selector after a char
        "\u{1F468}\u{200D}\u{1F469}".to_string(), // ZWJ family sequence
        "\n".to_string(),
        "final".to_string(),
    ];
    let mut full = String::new();
    for (i, delta) in deltas.iter().enumerate() {
        state.push_agent_event(AgentEvent::ReasoningDelta(delta.clone()));
        if i == 0 {
            full.push_str("thinking: ");
        }
        full.push_str(delta);
        let cache = state
            .lines
            .last()
            .unwrap()
            .collapsed_summary
            .as_ref()
            .expect("cache exists once the width is known");
        assert_eq!(cache.width, width);
        assert_eq!(
            cache.rows,
            wrap_state(&full, width).0,
            "incremental rows diverge after {i} deltas (text {} bytes)",
            full.len()
        );
        assert_eq!(
            cache.last_width,
            wrap_state(&full, width).1,
            "incremental last_width diverges after {i} deltas"
        );
    }
    // The rendered summary carries the same incremental count.
    let visual = render_window(&state.lines, 0, 1, width, true);
    assert_eq!(summary_row_count(&visual[0]), wrap_state(&full, width).0);

    // Resize: the full recompute at the new width must agree with a fresh
    // hard_wrap (and with the next incremental delta after the resize).
    state.refresh_window_collapsed_summaries(width + 7);
    let cache = state
        .lines
        .last()
        .unwrap()
        .collapsed_summary
        .as_ref()
        .unwrap();
    assert_eq!(
        cache.rows,
        wrap_state(&full, width + 7).0,
        "resize recompute must agree with a fresh full wrap"
    );
    state.inner_width = width + 7;
    state.push_agent_event(AgentEvent::ReasoningDelta("post-resize".into()));
    full.push_str("post-resize");
    let cache = state
        .lines
        .last()
        .unwrap()
        .collapsed_summary
        .as_ref()
        .unwrap();
    assert_eq!(
        cache.rows,
        wrap_state(&full, width + 7).0,
        "incremental delta after resize must stay exact"
    );
}

#[test]
fn refresh_window_collapsed_summaries_scan_is_bounded() {
    // Scrolling down from Home extends source_end without advancing
    // source_start (extend_window_down), so the window range can grow far
    // beyond MAX_RENDER_SOURCE_LINES. The per-frame refresh must scan only
    // the lines local_window_lines will actually render — the tail of the
    // window — not the whole browsed history.
    let mut state = TuiState::default();
    // Push with width unknown (inner_width == 0): no caches are populated,
    // so every Thinking line is stale and would be recomputed if scanned.
    let total = MAX_RENDER_SOURCE_LINES * 4;
    for i in 0..total {
        state.push_line(format!("thinking {i}"), LineKind::Thinking);
    }
    assert!(
        state.lines.iter().all(|l| l.collapsed_summary.is_none()),
        "precondition: no caches yet (width unknown at push time)"
    );
    // A window covering the whole scrollback, exactly like after paging
    // down from Home (source_start stayed 0, source_end reached the end).
    state.inner_width = 40;
    state.window.source_start = 0;
    state.window.source_end = total;
    state.window.follow_bottom = false;
    state.refresh_window_collapsed_summaries(40);
    let scanned = state
        .lines
        .iter()
        .filter(|l| l.collapsed_summary.is_some())
        .count();
    assert!(
        scanned <= MAX_RENDER_SOURCE_LINES,
        "refresh scanned {scanned} lines, must be bounded by MAX_RENDER_SOURCE_LINES"
    );
    // The scanned lines are exactly the tail local_window_lines selects:
    // the head of the window stays untouched, the last budget lines are
    // refreshed.
    assert!(
        state.lines[..total - MAX_RENDER_SOURCE_LINES]
            .iter()
            .all(|l| l.collapsed_summary.is_none()),
        "head lines outside the local window must not be scanned"
    );
    assert!(
        state.lines[total - MAX_RENDER_SOURCE_LINES..]
            .iter()
            .all(|l| l.collapsed_summary.is_some()),
        "tail lines inside the local window must all be refreshed"
    );
}

#[test]
fn attached_snapshot_replay_recomputes_summary_on_first_draw() {
    // Attach replay (problem: width unknown at append time): a fresh
    // TuiState (inner_width == 0, no draw yet) replays the snapshot
    // events, so append-time caching is skipped and every replayed
    // thinking line has NO cache. The first draw must recompute the
    // collapsed summary from the COMPLETE source line before
    // local_window_lines truncates it — the (N 行) count must not be
    // underestimated from the truncated tail.
    let (handle, emitter, _commands) = crate::runner::session_test_channel();
    let huge = "word ".repeat(MAX_RENDER_BYTES);
    emitter.emit(AgentEvent::ReasoningDelta(huge));
    let snapshot = handle.snapshot();
    let status = handle.status();
    let mut parent = TuiState::default();
    parent.attach(
        1,
        "task".into(),
        handle,
        String::new(),
        None,
        String::new(),
        String::new(),
        None,
        snapshot,
        status,
    );
    {
        let attached = parent.attached.as_mut().unwrap();
        assert_eq!(attached.state.lines.len(), 1);
        assert_eq!(
            attached.state.inner_width, 0,
            "attach replays before any draw"
        );
        assert!(
            attached.state.lines[0].collapsed_summary.is_none(),
            "no cache may be computed while the width is unknown"
        );
        assert!(attached.state.lines[0].text.len() > MAX_RENDER_BYTES);
    }
    let full_rows = hard_wrap(&parent.attached.as_ref().unwrap().state.lines[0].text, 44).len();

    // First draw at a real terminal width: the draw entry refreshes the
    // cache from the full source line before truncation.
    let backend = ratatui::backend::TestBackend::new(44, 10);
    let mut term = Terminal::new(backend).unwrap();
    draw(&mut term, &mut parent).unwrap();
    let attached = parent.attached.as_mut().unwrap();
    let cache = attached
        .state
        .lines
        .first()
        .unwrap()
        .collapsed_summary
        .as_ref()
        .expect("first draw populates the cache from the complete source line");
    assert_eq!(cache.width, 44, "cache bound to the real inner width");
    assert_eq!(
        cache.rows, full_rows,
        "count from the FULL pre-truncation text"
    );
    // And the truncated-tail fallback would have underestimated: prove the
    // rendered row shows the full count, not the tail's.
    let buffer = term.backend().buffer();
    let row = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect::<String>()
        })
        .find(|r| r.contains("Tab"))
        .unwrap_or_else(|| panic!("no collapsed summary row rendered"));
    let shown: usize = row
        .split_once('(')
        .and_then(|(_, rest)| rest.split("行").next())
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("no (N 行) count in {row:?}"));
    assert_eq!(shown, full_rows);
    let tail = {
        let text = &attached.state.lines[0].text;
        &text[text.len() - MAX_RENDER_BYTES..]
    };
    assert!(
        hard_wrap(tail, 44).len() < full_rows,
        "the truncated tail alone would underestimate — the test must be meaningful"
    );
}

#[test]
fn collapsed_summary_recomputes_on_terminal_resize() {
    // Problem: the cache is bound to the width it was computed at, and a
    // resize only re-anchored the window — an ended reasoning line kept
    // its old-width (N 行) forever. The draw entry must re-bind the cache
    // to the current width from the complete source line.
    let mut state = TuiState {
        inner_width: 20,
        ..Default::default()
    };
    state.push_agent_event(AgentEvent::ReasoningDelta("word ".repeat(200)));
    let cache = state.lines[0].collapsed_summary.as_ref().unwrap();
    assert_eq!(cache.width, 20);
    let w20 = wrap_state(&state.lines[0].text, 20).0;
    assert_eq!(cache.rows, w20);

    // A draw at a wider terminal re-wraps the cache at the new width.
    // The scrollback area spans the full terminal width, so the draw
    // inner width is 44.
    let backend = ratatui::backend::TestBackend::new(44, 10);
    let mut term = Terminal::new(backend).unwrap();
    draw(&mut term, &mut state).unwrap();
    let w44 = wrap_state(&state.lines[0].text, 44).0;
    assert_ne!(w44, w20, "width change must change the count");
    let cache = state.lines[0].collapsed_summary.as_ref().unwrap();
    assert_eq!(cache.width, 44);
    assert_eq!(cache.rows, w44);
    let buffer = term.backend().buffer();
    let row = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect::<String>()
        })
        .find(|r| r.contains("Tab"))
        .unwrap_or_else(|| panic!("no collapsed summary row rendered"));
    // The buffer splits wide glyphs across cells, so parse the count
    // tolerantly instead of matching the exact summary text.
    let shown: usize = row
        .split_once('(')
        .and_then(|(_, rest)| rest.split("行").next())
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("no (N 行) count in {row:?}"));
    assert_eq!(shown, w44);
    assert_ne!(shown, w20);

    // And the NEXT delta after the resize continues incrementally from the
    // new width (a stale-width cache would fall back to a full recompute —
    // correct, but the width-bound path must not regress to the old count).
    state.inner_width = 44;
    state.push_agent_event(AgentEvent::ReasoningDelta("more ".repeat(10)));
    let cache = state.lines[0].collapsed_summary.as_ref().unwrap();
    assert_eq!(
        cache.rows,
        wrap_state(&state.lines[0].text, 44).0,
        "delta after resize extends the width-fresh cache"
    );
}

#[test]
fn frozen_summary_rewraps_at_new_width_but_keeps_freeze_point() {
    // A frozen tail summary is pinned to the freeze-time text (deltas that
    // stream after the freeze must not grow its count), but a terminal
    // resize must re-wrap that freeze-time text at the new width instead of
    // pinning a stale old-width count forever.
    let mut state = TuiState {
        inner_width: 40,
        ..Default::default()
    };
    state.push_agent_event(AgentEvent::ReasoningDelta("alpha ".repeat(30)));
    state.handle_scroll(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    let frozen = state
        .window
        .frozen_tail_summary
        .clone()
        .expect("freeze pins the summary");
    assert_eq!(frozen.width, 40);
    let freeze_len = state.window.frozen_tail_cursor.unwrap();

    // Post-freeze deltas keep growing the live source line.
    state.push_agent_event(AgentEvent::ReasoningDelta("beta ".repeat(60)));
    assert!(state.lines.last().unwrap().text.len() > freeze_len);

    // Resize refresh: the frozen summary is re-wrapped from the text up to
    // the frozen cursor at the new width.
    state.refresh_window_collapsed_summaries(60);
    let re = state
        .window
        .frozen_tail_summary
        .as_ref()
        .expect("frozen summary survives the refresh");
    assert_eq!(re.width, 60);
    let freeze_text = &state.lines.last().unwrap().text[..freeze_len];
    assert_eq!(re.rows, wrap_state(freeze_text, 60).0);
    assert_ne!(
        re.rows,
        wrap_state(freeze_text, 40).0,
        "the re-wrap must change the count so the test is meaningful"
    );
    assert_ne!(
        re.rows,
        wrap_state(&state.lines.last().unwrap().text, 60).0,
        "post-freeze deltas must stay excluded from the frozen count"
    );
}

#[test]
fn reply_after_plain_text_turn_does_not_append_to_the_user_line() {
    // A turn ending on a plain text answer leaves active_lane = Content
    // (no ToolCall/ToolResult reset it). run_request clears it per turn;
    // simulate that reset, then the next turn's first delta must start a
    // fresh Normal line instead of appending onto the `you> …` line.
    let mut state = TuiState::default();
    // turn 1: plain text answer, lane left as Content.
    state.push_agent_event(AgentEvent::AssistantDelta("first answer".into()));
    assert_eq!(state.active_lane, Some(ActiveStreamLane::Content));
    // user submits the next prompt; run_request then resets the lane.
    state.push_line("you> next question".into(), LineKind::User);
    state.streamed = false;
    state.active_lane = None; // the per-turn reset in run_request
    // turn 2's first delta must open its own line.
    state.push_agent_event(AgentEvent::AssistantDelta("second answer".into()));
    assert_eq!(state.lines[1].text, "you> next question");
    assert_eq!(state.lines[1].kind, LineKind::User);
    assert_eq!(state.lines[2].text, "second answer");
    assert_eq!(state.lines[2].kind, LineKind::Normal);
}

#[test]
fn without_a_lane_reset_the_reply_would_append_to_the_user_line() {
    // Pin the failure mode the run_request reset prevents: a stale
    // Content lane makes the next delta append onto the `you> …` line,
    // keeping its User kind (the "reply dyed as user input" bug).
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::AssistantDelta("first answer".into()));
    state.push_line("you> next question".into(), LineKind::User);
    // NO lane reset (the bug): the stale Content lane appends.
    state.push_agent_event(AgentEvent::AssistantDelta("second".into()));
    assert_eq!(state.lines[1].text, "you> next questionsecond");
    assert_eq!(state.lines[1].kind, LineKind::User);
}

#[test]
fn new_events_do_not_yank_a_scrolled_up_view() {
    let mut state = TuiState {
        lines: vec![
            DisplayLine {
                text: "one".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "two".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
        ],
        ..Default::default()
    };
    state.window.source_start = 0;
    state.window.source_end = 2;
    state.window.follow_bottom = false;
    state.window.local_offset = 0;
    state.inner_width = 80;
    state.push_agent_event(AgentEvent::AssistantText("three".into()));
    assert!(!state.window.follow_bottom);
    assert_eq!(state.window.local_offset, 0);
    state.window.follow_bottom = true;
    state.push_agent_event(AgentEvent::AssistantText("four".into()));
    assert!(state.window.follow_bottom);
}

#[test]
fn home_and_end_jump_to_session_edges() {
    let mut state = TuiState {
        lines: vec![
            DisplayLine {
                text: "one".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "two".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
        ],
        ..Default::default()
    };
    state.window.local_offset = 10;
    state.window.source_start = 0;
    state.window.source_end = 2;
    state.inner_width = 80;
    state.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    assert_eq!(state.window.local_offset, 0);
    assert_eq!(state.window.source_start, 0);
    state.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    assert!(state.window.follow_bottom);
    state.input.insert("xy");
    state.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    assert_eq!(state.input.cursor, 0);
    state.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    assert_eq!(state.input.cursor, 2);
}

#[test]
fn scrolling_is_bounded_and_events_append_echo_lines() {
    let mut state = TuiState {
        lines: vec![
            DisplayLine {
                text: "one".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "two".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
        ],
        ..Default::default()
    };
    state.window.source_start = 0;
    state.window.source_end = 2;
    state.window.local_offset = 0;
    state.inner_width = 80;
    // Up disengages follow mode; then PageDown advances.
    state.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert!(!state.window.follow_bottom);
    state.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    assert!(!state.window.follow_bottom);
    assert_eq!(state.window.local_offset, 10);
    // ToolResult ends a delta; at_bottom is false so follow is NOT called.
    state.push_agent_event(AgentEvent::ToolResult {
        is_error: false,
        content: "done".into(),
        images: vec![],
        call_id: None,
    });
    assert_eq!(state.lines.last().unwrap().text, "  ok: done");
    assert_eq!(state.lines.last().unwrap().kind, LineKind::ToolResult);
    assert!(!state.window.follow_bottom);

    // When following, a ToolResult keeps follow_bottom = true.
    state.window.follow_bottom = true;
    state.push_agent_event(AgentEvent::ToolResult {
        is_error: true,
        content: "failed".into(),
        images: vec![],
        call_id: None,
    });
    assert_eq!(state.lines.last().unwrap().text, "  error: failed");
    assert_eq!(state.lines.last().unwrap().kind, LineKind::ToolError);
}

#[test]
fn wrapped_rows_counts_embedded_newlines_and_wrapping() {
    let lines = vec![
        DisplayLine {
            text: "short".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        },
        DisplayLine {
            text: "one\ntwo\nthree".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        },
        DisplayLine {
            text: "x".repeat(25),
            kind: LineKind::Normal,
            collapsed_summary: None,
        },
    ];
    // 1 + 3 + exact hard wrap of 25 cells at width 10
    assert_eq!(wrapped_rows(&lines, 10, false), 1 + 3 + 3);
    let cjk = vec![DisplayLine {
        text: "你好世界".into(),
        kind: LineKind::Normal,
        collapsed_summary: None,
    }];
    // Each CJK char is 2 cells: "你好" then "世界" at width 5.
    assert_eq!(wrapped_rows(&cjk, 5, false), 2);
}

#[test]
fn edit_file_tool_calls_render_as_a_numbered_diff_on_result() {
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::ToolCall {
        name: "edit_file".into(),
        arguments: r#"{"path":"src/a.rs","old":"fn a() {}\nfn b() {}","new":"fn a() { 1 }"}"#
            .into(),
        call_id: None,
    });
    assert_eq!(state.lines.len(), 1);
    assert_eq!(state.lines[0].text, "tool: edit_file src/a.rs");
    assert_eq!(state.lines[0].kind, LineKind::ToolCall);
    state.push_agent_event(AgentEvent::ToolResult {
        is_error: false,
        content: "file edited (line 7)".into(),
        images: vec![],
        call_id: None,
    });
    let lines: Vec<_> = state
        .lines
        .iter()
        .map(|line| (line.text.as_str(), line.kind))
        .collect();
    assert_eq!(
        lines,
        [
            ("tool: edit_file src/a.rs", LineKind::ToolCall),
            ("-    7 fn a() {}", LineKind::Removed),
            ("-    8 fn b() {}", LineKind::Removed),
            ("+    7 fn a() { 1 }", LineKind::Added),
        ]
    );

    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::ToolCall {
        name: "edit_file".into(),
        arguments: "not json".into(),
        call_id: None,
    });
    assert_eq!(state.lines.len(), 1);
    assert!(state.lines[0].text.starts_with("tool: edit_file not json"));
    assert_eq!(state.lines[0].kind, LineKind::ToolCall);
}

// ── older-history paging (Greptime segmented load) ──────────────────────

#[test]
fn up_at_scrollback_top_requests_older_history() {
    let scroll = |code| KeyEvent::new(code, KeyModifiers::empty());
    let mut state = TuiState {
        store: Some(crate::session_store::SessionStore::Jsonl),
        session_id: "s1".into(),
        root: std::path::PathBuf::from("/tmp"),
        lines: vec![DisplayLine {
            text: "only line".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        }],
        window: ScrollWindow {
            source_start: 0,
            source_end: 1,
            local_offset: 0,
            follow_bottom: false,
            ..Default::default()
        },
        inner_width: 80,
        ..Default::default()
    };
    // Up at the local top queues one request…
    state.handle_scroll(scroll(KeyCode::Up));
    assert!(state.older_pending);
    // …repeated scroll keys collapse into the same single request…
    state.handle_scroll(scroll(KeyCode::Up));
    state.handle_scroll(scroll(KeyCode::PageUp));
    assert!(state.older_pending);
    // …and once history is exhausted no further requests fire.
    state.older_pending = false;
    state.older_done = true;
    state.handle_scroll(scroll(KeyCode::Up));
    assert!(!state.older_pending);
}

#[test]
fn scrolled_up_mid_scrollback_or_without_store_never_requests_older() {
    let scroll = |code| KeyEvent::new(code, KeyModifiers::empty());
    let mut state = TuiState {
        store: Some(crate::session_store::SessionStore::Jsonl),
        lines: vec![
            DisplayLine {
                text: "a".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "b".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
        ],
        window: ScrollWindow {
            source_start: 1,
            source_end: 2,
            local_offset: 5,
            follow_bottom: false,
            ..Default::default()
        },
        inner_width: 80,
        ..Default::default()
    };
    state.handle_scroll(scroll(KeyCode::Up));
    assert!(!state.older_pending, "mid-window Up does not reach the top");
    assert_eq!(state.window.local_offset, 4);

    // No store wired (tests, Default): even at the very top nothing is
    // requested.
    let mut state = TuiState {
        lines: vec![DisplayLine {
            text: "a".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        }],
        window: ScrollWindow {
            source_start: 0,
            source_end: 1,
            local_offset: 0,
            follow_bottom: false,
            ..Default::default()
        },
        inner_width: 80,
        ..Default::default()
    };
    state.handle_scroll(scroll(KeyCode::Up));
    assert!(!state.older_pending);
}

#[test]
fn prepend_lines_shifts_window_indices_and_keeps_viewport() {
    let mut state = TuiState {
        lines: vec![
            DisplayLine {
                text: "head-1".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "head-2".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "head-3".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
        ],
        window: ScrollWindow {
            source_start: 1,
            source_end: 3,
            local_offset: 2,
            follow_bottom: false,
            frozen_source_end: 3,
            ..Default::default()
        },
        inner_width: 80,
        ..Default::default()
    };
    state.prepend_lines(vec![
        DisplayLine {
            text: "old-1".into(),
            kind: LineKind::Dim,
            collapsed_summary: None,
        },
        DisplayLine {
            text: "old-2".into(),
            kind: LineKind::Dim,
            collapsed_summary: None,
        },
    ]);
    assert_eq!(state.lines.len(), 5);
    assert_eq!(state.lines[0].text, "old-1");
    assert_eq!(state.lines[2].text, "head-1");
    // The window still covers head-2..head-3, now at shifted indices;
    // local_offset (a visual-row offset) and frozen state are untouched.
    assert_eq!(state.window.source_start, 3);
    assert_eq!(state.window.source_end, 5);
    assert_eq!(state.window.local_offset, 2);
    assert_eq!(state.window.frozen_source_end, 3);

    // An empty prepend is a no-op.
    let before = (
        state.lines.len(),
        state.window.source_start,
        state.window.source_end,
    );
    state.prepend_lines(Vec::new());
    assert_eq!(
        (
            state.lines.len(),
            state.window.source_start,
            state.window.source_end
        ),
        before
    );
}

#[test]
fn session_entry_to_lines_maps_persisted_entry_kinds() {
    use crate::agent::{AssistantMessage, Message, SessionEntry, ToolCall};

    let lines = |entry: &SessionEntry| session_entry_to_lines(entry);

    // User prompt → User line, same as the live UserPrompt rendering.
    let out = lines(&SessionEntry::Message {
        message: Message::User {
            content: "hello".into(),
            images: vec![],
        },
    });
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].text, "you> hello");
    assert_eq!(out[0].kind, LineKind::User);

    // Assistant text → Normal line; a tool-call-only assistant renders
    // nothing (matches the resume replay, which has no ToolCall events).
    let out = lines(&SessionEntry::Message {
        message: Message::Assistant(AssistantMessage {
            content: Some("answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
    });
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].text, "answer");
    assert_eq!(out[0].kind, LineKind::Normal);
    let out = lines(&SessionEntry::Message {
        message: Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: r#"{"command":"ls"}"#.into(),
            }],
            reasoning: None,
        }),
    });
    assert!(
        out.is_empty(),
        "tool-call-only assistant renders nothing on replay"
    );

    // Tool result → ok/error line like push_tool_result.
    let out = lines(&SessionEntry::Message {
        message: Message::Tool {
            call_id: "c1".into(),
            name: "bash".into(),
            content: "done".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
        },
    });
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].text, "  ok: done");
    assert_eq!(out[0].kind, LineKind::ToolResult);
    let out = lines(&SessionEntry::Message {
        message: Message::Tool {
            call_id: "c1".into(),
            name: "bash".into(),
            content: "boom".into(),
            is_error: true,
            synthetic: false,
            images: vec![],
        },
    });
    assert_eq!(out[0].text, "  error: boom");
    assert_eq!(out[0].kind, LineKind::ToolError);

    // System messages are never displayed.
    let out = lines(&SessionEntry::Message {
        message: Message::System {
            content: "AGENTS.md".into(),
        },
    });
    assert!(out.is_empty());

    // Compaction → dim summary line (same as the resume replay).
    let out = lines(&SessionEntry::Compaction {
        summary: "did things".into(),
        retained: vec![],
        current_prompt_at: None,
        no_current_prompt: false,
    });
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].text, "compacted: did things");
    assert_eq!(out[0].kind, LineKind::Dim);

    // Notice → dim; persisted compaction banners keep their banner kind.
    let out = lines(&SessionEntry::Notice {
        text: "background done".into(),
    });
    assert_eq!(out[0].kind, LineKind::Dim);
    let out = lines(&SessionEntry::Notice {
        text: "──── auto-compaction ────".into(),
    });
    assert_eq!(out[0].kind, LineKind::Compaction);

    // BackgroundCompletion → header + truncated body, all dim.
    let out = lines(&SessionEntry::BackgroundCompletion {
        subagent_session_id: None,
        archived_only: false,
        id: 7,
        output: "line1\nline2".into(),
        label: Some("demo".into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    });
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].text, "[background task 7 completed: demo]");
    assert!(out.iter().all(|line| line.kind == LineKind::Dim));

    // A delegate completion names the child's session id (the
    // `send_message` target) in the header, untruncated; a bash one does not.
    let child = "sub-0123456789abcdef0123456789abcdef";
    let out = lines(&SessionEntry::BackgroundCompletion {
        subagent_session_id: None,
        archived_only: false,
        id: 8,
        output: format!("subagent session: {child}\nanswer"),
        label: Some("demo".into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: Some("delegate".into()),
        cancellation_source: None,
    });
    assert_eq!(
        out[0].text,
        format!("[background task 8 completed: demo] [session: {child}]")
    );

    // ForkedFrom → dim provenance notice.
    let out = lines(&SessionEntry::ForkedFrom {
        source: "abc".into(),
        at: Some(3),
        event_time: None,
        seq: None,
    });
    assert_eq!(out[0].text, "forked from abc at entry 3");
    assert_eq!(out[0].kind, LineKind::Dim);
}

#[test]
fn background_completion_tui_header_uses_structured_session_id() {
    // New delegate rows: the structured id is authoritative even when the
    // output begins with a conflicting fake prefix or has an empty body.
    let replay = |output: &str, kind: Option<&str>, sid: Option<&str>| {
        session_entry_to_lines(&SessionEntry::BackgroundCompletion {
            subagent_session_id: sid.map(str::to_owned),
            archived_only: false,
            id: 11,
            output: output.into(),
            label: Some("review".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: kind.map(str::to_owned),
            cancellation_source: None,
        })
    };
    let out = replay(
        "subagent session: sub-fake\nanswer",
        Some("delegate"),
        Some("sub-real"),
    );
    assert_eq!(
        out[0].text,
        "[background task 11 completed: review] [session: sub-real]"
    );
    assert!(!out[0].text.contains("sub-fake"));
    assert_eq!(
        out[1].text, "subagent session: sub-fake",
        "the report body's first line is never stripped"
    );
    // Empty body: the structured id still names the child session.
    let out = replay("", Some("delegate"), Some("sub-empty-body"));
    assert_eq!(
        out[0].text,
        "[background task 11 completed: review] [session: sub-empty-body]"
    );
    assert_eq!(out.len(), 1, "empty body adds no display lines");
    // Explicit non-delegate kind (not just a shell kind) with a conflicting
    // structured id and a fake first line never yields a session tag.
    let out = replay(
        "subagent session: sub-fake\nbody",
        Some("custom-tool"),
        Some("sub-stray"),
    );
    assert_eq!(out[0].text, "[background task 11 completed: review]");
    assert!(!out[0].text.contains("[session:"));
    // The live event path uses the same structured id (fake prefix in body).
    let mut state = TuiState::default();
    state.push_agent_event(AgentEvent::BackgroundCompletionNotice {
        subagent_session_id: Some("sub-live-real".into()),
        archived_only: false,
        id: 12,
        output: "subagent session: sub-live-fake\nanswer".into(),
        label: None,
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: Some("delegate".into()),
        cancellation_source: None,
    });
    assert_eq!(
        state.lines[0].text,
        "[background task 12 completed] [session: sub-live-real]"
    );
    assert!(!state.lines[0].text.contains("sub-live-fake"));
    // Legacy delegate row without the structured field keeps the isolated
    // first-line fallback (delegate kind only, matching the old TUI shape).
    let out = replay("subagent session: sub-legacy\nold", Some("delegate"), None);
    assert_eq!(
        out[0].text,
        "[background task 11 completed: review] [session: sub-legacy]"
    );
    // A legacy row with no kind stays untagged, exactly as before.
    let out = replay("subagent session: sub-old-kind\nold", None, None);
    assert_eq!(out[0].text, "[background task 11 completed: review]");
}

#[tokio::test]
async fn jsonl_store_load_older_marks_history_done_without_lines() {
    let mut state = TuiState {
        store: Some(crate::session_store::SessionStore::Jsonl),
        session_id: "s1".into(),
        root: std::path::PathBuf::from("/tmp"),
        older_pending: true,
        lines: vec![DisplayLine {
            text: "head".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        }],
        ..Default::default()
    };
    state.load_older_history().await;
    assert!(!state.older_pending);
    assert!(!state.older_loading);
    assert!(state.older_done, "JSONL already holds the full session");
    assert_eq!(state.lines.len(), 1, "nothing older to splice in");
    assert_eq!(state.older_cursor, None);
}

// ── newer-history paging (downward middle-segment load) ─────────────────

#[test]
fn home_requests_oldest_jump_and_pageup_stays_stepwise() {
    let scroll = |code| KeyEvent::new(code, KeyModifiers::empty());
    let mut state = TuiState {
        store: Some(crate::session_store::SessionStore::Jsonl),
        session_id: "s1".into(),
        root: std::path::PathBuf::from("/tmp"),
        lines: vec![DisplayLine {
            text: "only line".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        }],
        window: ScrollWindow {
            source_start: 0,
            source_end: 1,
            local_offset: 0,
            follow_bottom: false,
            ..Default::default()
        },
        inner_width: 80,
        ..Default::default()
    };
    // Home queues the oldest-segment jump…
    state.handle_scroll(scroll(KeyCode::Home));
    assert!(state.older_pending);
    assert!(state.older_is_jump, "Home must flag a load_oldest jump");
    // …and repeated Home keys collapse into the same single request.
    state.handle_scroll(scroll(KeyCode::Home));
    assert!(state.older_pending);
    assert!(state.older_is_jump);

    // PageUp at the top instead queues the stepwise path.
    state.older_pending = false;
    state.older_is_jump = false;
    state.handle_scroll(scroll(KeyCode::PageUp));
    assert!(state.older_pending);
    assert!(
        !state.older_is_jump,
        "PageUp must not flag a jump (stepwise load_older)"
    );

    // Once exhausted, Home no longer queues (pure jump to the start).
    state.older_pending = false;
    state.older_done = true;
    state.handle_scroll(scroll(KeyCode::Home));
    assert!(!state.older_pending, "older_done suppresses the request");
}

#[tokio::test]
async fn home_jump_loads_oldest_and_positions_at_beginning() {
    let mut state = TuiState {
        store: Some(crate::session_store::SessionStore::Jsonl),
        session_id: "s1".into(),
        root: std::path::PathBuf::from("/tmp"),
        older_pending: true,
        older_is_jump: true,
        lines: vec![DisplayLine {
            text: "head".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        }],
        window: ScrollWindow {
            source_start: 1,
            source_end: 1,
            local_offset: 3,
            follow_bottom: false,
            ..Default::default()
        },
        ..Default::default()
    };
    state.load_older_history().await;
    assert!(!state.older_pending);
    assert!(!state.older_loading);
    assert!(
        !state.older_is_jump,
        "the jump flag is one-shot and consumed by the load"
    );
    assert!(state.older_done, "the oldest segment is the end of history");
    assert_eq!(state.newer_cursor, None, "JSONL has no middle segments");
    assert_eq!(
        state.window.source_start, 0,
        "jump must position the viewport at the true beginning"
    );
    assert_eq!(state.window.local_offset, 0);
}

#[test]
fn prepend_lines_shifts_head_start_with_window() {
    let mut state = TuiState {
        lines: vec![DisplayLine {
            text: "head-1".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        }],
        window: ScrollWindow {
            source_start: 0,
            source_end: 1,
            ..Default::default()
        },
        head_start: 0,
        ..Default::default()
    };
    state.prepend_lines(vec![
        DisplayLine {
            text: "old-1".into(),
            kind: LineKind::Dim,
            collapsed_summary: None,
        },
        DisplayLine {
            text: "old-2".into(),
            kind: LineKind::Dim,
            collapsed_summary: None,
        },
    ]);
    assert_eq!(state.lines.len(), 3);
    assert_eq!(
        state.head_start, 2,
        "head_start must follow the prepended lines"
    );
    // An empty prepend is a no-op for head_start too.
    state.prepend_lines(Vec::new());
    assert_eq!(state.head_start, 2);
}

#[test]
fn splice_newer_lines_shifts_indices_and_keeps_viewport() {
    // lines = [old-1, old-2, head-1, head-2, head-3], head starts at 2.
    let mut state = TuiState {
        lines: vec![
            DisplayLine {
                text: "old-1".into(),
                kind: LineKind::Dim,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "old-2".into(),
                kind: LineKind::Dim,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "head-1".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "head-2".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "head-3".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
        ],
        window: ScrollWindow {
            // Viewport inside the head segment (head-2..head-3).
            source_start: 3,
            source_end: 5,
            local_offset: 2,
            follow_bottom: false,
            frozen_source_end: 5,
            ..Default::default()
        },
        head_start: 2,
        inner_width: 80,
        ..Default::default()
    };
    state.splice_newer_lines(vec![
        DisplayLine {
            text: "mid-1".into(),
            kind: LineKind::Dim,
            collapsed_summary: None,
        },
        DisplayLine {
            text: "mid-2".into(),
            kind: LineKind::Dim,
            collapsed_summary: None,
        },
    ]);
    assert_eq!(state.lines.len(), 7);
    assert_eq!(state.lines[0].text, "old-1");
    assert_eq!(state.lines[2].text, "mid-1");
    assert_eq!(state.lines[4].text, "head-1");
    // The head segment moved with the insertion; the window indices at or
    // after the insertion point shifted by 2, so the viewport still shows
    // the same head lines (content stable). local_offset and frozen state
    // are untouched.
    assert_eq!(state.head_start, 4, "head_start follows the insertion");
    assert_eq!(state.window.source_start, 5);
    assert_eq!(state.window.source_end, 7);
    assert_eq!(state.window.local_offset, 2);
    assert_eq!(state.window.frozen_source_end, 5);

    // Boundary case: a window exactly at the insertion point (head-1 at
    // index 2) shifts to the head's new start; a window ending exactly at
    // the boundary shifts past the inserted middle segment.
    let mut boundary = TuiState {
        lines: vec![
            DisplayLine {
                text: "old-1".into(),
                kind: LineKind::Dim,
                collapsed_summary: None,
            },
            DisplayLine {
                text: "head-1".into(),
                kind: LineKind::Normal,
                collapsed_summary: None,
            },
        ],
        window: ScrollWindow {
            source_start: 1,
            source_end: 2,
            local_offset: 0,
            follow_bottom: false,
            ..Default::default()
        },
        head_start: 1,
        inner_width: 80,
        ..Default::default()
    };
    boundary.splice_newer_lines(vec![DisplayLine {
        text: "mid-1".into(),
        kind: LineKind::Dim,
        collapsed_summary: None,
    }]);
    assert_eq!(boundary.lines.len(), 3);
    assert_eq!(boundary.head_start, 2);
    assert_eq!(
        boundary.window.source_start, 2,
        "source_start at the insertion point shifts to the head start"
    );
    assert_eq!(
        boundary.window.source_end, 3,
        "source_end at the insertion point shifts past the middle segment"
    );

    // An empty splice is a no-op.
    let before = (
        state.lines.len(),
        state.head_start,
        state.window.source_start,
        state.window.source_end,
    );
    state.splice_newer_lines(Vec::new());
    assert_eq!(
        (
            state.lines.len(),
            state.head_start,
            state.window.source_start,
            state.window.source_end
        ),
        before
    );
}

#[test]
fn request_newer_is_guarded_and_stops_when_done() {
    let mut state = TuiState {
        store: Some(crate::session_store::SessionStore::Jsonl),
        newer_cursor: Some(5),
        ..Default::default()
    };
    state.request_newer();
    assert!(state.newer_pending);
    // Pending: repeated requests collapse into the same single one.
    state.request_newer();
    assert!(state.newer_pending);
    // Loading (in flight): no second request while the load runs.
    state.newer_pending = false;
    state.newer_loading = true;
    state.request_newer();
    assert!(!state.newer_pending);
    state.newer_loading = false;
    // Done: the head segment was reached, nothing more to fetch.
    state.newer_done = true;
    state.request_newer();
    assert!(!state.newer_pending);
    // No seeded cursor: nothing to fetch.
    state.newer_done = false;
    state.newer_cursor = None;
    state.request_newer();
    assert!(!state.newer_pending);
    // No store: never requests.
    state.newer_cursor = Some(5);
    state.store = None;
    state.request_newer();
    assert!(!state.newer_pending);
}

#[tokio::test]
async fn jsonl_store_load_newer_marks_done_without_lines() {
    let mut state = TuiState {
        store: Some(crate::session_store::SessionStore::Jsonl),
        session_id: "s1".into(),
        root: std::path::PathBuf::from("/tmp"),
        newer_pending: true,
        newer_cursor: Some(5),
        lines: vec![DisplayLine {
            text: "head".into(),
            kind: LineKind::Normal,
            collapsed_summary: None,
        }],
        head_start: 0,
        ..Default::default()
    };
    state.load_newer_history().await;
    assert!(!state.newer_pending);
    assert!(!state.newer_loading);
    assert!(
        state.newer_done,
        "JSONL holds the full session: no middle segments"
    );
    assert_eq!(state.lines.len(), 1, "nothing newer to splice in");
    assert_eq!(state.head_start, 0);
    assert_eq!(state.newer_cursor, None);
}

#[tokio::test]
async fn undo_command_reverses_last_file_op_and_notices() {
    // The undo stack is process-global; serialize with the backend undo
    // tests so no other test steals this snapshot.
    let _guard = crate::tools::UNDO_TEST_LOCK.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file.txt");
    std::fs::write(&path, "old").unwrap();
    let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
    let tools = crate::tools::file_tools(&workspace);
    let write = tools
        .iter()
        .find(|tool| tool.spec().name == "write_file")
        .expect("file_tools includes write_file");
    write
        .execute(serde_json::json!({"path": "file.txt", "content": "new"}))
        .await
        .unwrap();

    let mut state = TuiState::default();
    super::handle_undo(&mut state);

    assert_eq!(std::fs::read_to_string(path).unwrap(), "old");
    let notice = state.lines.last().unwrap().text.clone();
    assert!(notice.contains("已撤销 write_file: file.txt"), "{notice}");
}

// ── /fork ──────────────────────────────────────────────────────────────

/// Two completed turns: turn 1 is a plain User → Assistant exchange
/// (boundary at index 1), turn 2 is a User → Assistant(tool_calls) →
/// Tool → Assistant exchange (boundary at index 5). Indexes are 0-based
/// JSONL line ordinals, so `load_with_seq` reports seq 1 and seq 5.
fn fork_session_entries() -> Vec<SessionEntry> {
    use crate::agent::{AssistantMessage, Message, ToolCall};
    let mut entries: Vec<SessionEntry> = vec![
        Message::User {
            content: "q1".into(),
            images: vec![],
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a1".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        Message::User {
            content: "q2".into(),
            images: vec![],
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
            reasoning: None,
        })
        .into(),
        Message::Tool {
            call_id: "call-1".into(),
            name: "bash".into(),
            content: "ok".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a2".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    // A trailing non-boundary entry must be dropped from every fork.
    entries.push(SessionEntry::Notice {
        text: "[background task 1 completed]\nzzz".into(),
    });
    entries
}

/// The one `fork-…` session file in a temp root's sessions dir, if any.
fn fork_session_file(root: &std::path::Path) -> Option<std::path::PathBuf> {
    let dir = root.join(".e-agent/sessions");
    let mut forks: Vec<_> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("fork-")
                        && name.ends_with(".jsonl")
                        && !name.ends_with(".meta.jsonl")
                })
        })
        .collect();
    assert!(
        forks.len() <= 1,
        "expected at most one fork session: {forks:?}"
    );
    forks.pop()
}

/// A TuiState wired like `run_inner` does for a Jsonl-backed session,
/// with the given session id and root.
fn fork_state(root: &std::path::Path, session_id: &str) -> TuiState {
    TuiState {
        store: Some(crate::session_store::SessionStore::Jsonl),
        backend: Some(crate::config::SessionBackend::Jsonl),
        factory: Some(std::sync::Arc::new(
            crate::session_factory::SessionFactory::test_factory(root.to_path_buf()),
        )),
        root: root.to_path_buf(),
        session_id: session_id.to_string(),
        ..Default::default()
    }
}

#[tokio::test]
async fn fork_latest_creates_session_up_to_newest_boundary() {
    let temp = tempfile::tempdir().unwrap();
    crate::session::Session::rewrite(temp.path(), "src-session", &fork_session_entries()).unwrap();

    let mut state = fork_state(temp.path(), "src-session");
    super::handle_fork(ForkCommand::Latest, &mut state).await;

    let notice = state.lines.last().unwrap().text.clone();
    assert!(notice.starts_with("已 fork 到新会话：fork-"), "{notice}");
    assert!(notice.contains("保留 6 条历史"), "{notice}");
    let fork_path = fork_session_file(temp.path()).expect("fork session must exist");
    let fork_id = fork_path.file_stem().unwrap().to_str().unwrap().to_owned();
    // The fork's file holds the marker ALONE (zero-copy): the 6 source
    // entries are never copied, they are read back from the source session.
    let stored = crate::session::Session::load(temp.path(), &fork_id)
        .unwrap()
        .entries;
    assert_eq!(stored.len(), 1, "marker only: {stored:?}");
    match &stored[0] {
        SessionEntry::ForkedFrom {
            source,
            at,
            event_time: None,
            seq: Some(seq),
        } => {
            assert_eq!(source, "src-session");
            assert_eq!(*at, None, "a new marker pins the row, not a position");
            assert_eq!(*seq, 5, "marker seq = the boundary's JSONL ordinal");
        }
        other => panic!("expected ForkedFrom marker, got {other:?}"),
    }
    // Loading through the marker-aware path reconstructs the identical
    // history the built session received, cut at the newest boundary.
    let resolved = crate::session_store::SessionStore::Jsonl
        .load_fork_located(temp.path(), &fork_id)
        .await
        .unwrap();
    assert_eq!(resolved.inherited, 6);
    assert_eq!(resolved.entries.len(), 7);
    assert_eq!(
        resolved.entries[..6],
        fork_session_entries()[..6],
        "prefix must keep everything up to the newest boundary"
    );
    assert_eq!(resolved.entries[6], stored[0]);
}

#[tokio::test]
async fn fork_at_n_counts_boundaries_from_newest() {
    let temp = tempfile::tempdir().unwrap();
    crate::session::Session::rewrite(temp.path(), "src-session", &fork_session_entries()).unwrap();

    let mut state = fork_state(temp.path(), "src-session");
    super::handle_fork(ForkCommand::At(2), &mut state).await;

    let notice = state.lines.last().unwrap().text.clone();
    assert!(notice.starts_with("已 fork 到新会话：fork-"), "{notice}");
    assert!(notice.contains("保留 2 条历史"), "{notice}");
    let fork_path = fork_session_file(temp.path()).expect("fork session must exist");
    let fork_id = fork_path.file_stem().unwrap().to_str().unwrap().to_owned();
    // Marker only, no copied prefix.
    let stored = crate::session::Session::load(temp.path(), &fork_id)
        .unwrap()
        .entries;
    assert_eq!(stored.len(), 1, "marker only: {stored:?}");
    match &stored[0] {
        SessionEntry::ForkedFrom {
            source,
            at,
            event_time: None,
            seq: Some(seq),
        } => {
            assert_eq!(source, "src-session");
            assert_eq!(*at, None, "a new marker pins the row, not a position");
            assert_eq!(*seq, 1, "marker seq = the first boundary's JSONL ordinal");
        }
        other => panic!("expected ForkedFrom marker, got {other:?}"),
    }
    let resolved = crate::session_store::SessionStore::Jsonl
        .load_fork_located(temp.path(), &fork_id)
        .await
        .unwrap();
    assert_eq!(resolved.inherited, 2);
    assert_eq!(
        resolved.entries[..2],
        fork_session_entries()[..2],
        "prefix must keep everything up to the 2nd-newest boundary"
    );
    assert_eq!(resolved.entries[2], stored[0]);
}

#[tokio::test]
async fn fork_beyond_boundary_count_notices_and_creates_nothing() {
    let temp = tempfile::tempdir().unwrap();
    crate::session::Session::rewrite(temp.path(), "src-session", &fork_session_entries()).unwrap();

    let mut state = fork_state(temp.path(), "src-session");
    super::handle_fork(ForkCommand::At(99), &mut state).await;

    let notice = state.lines.last().unwrap().text.clone();
    assert_eq!(notice, "无法 fork：只有 2 个可 fork 的回合边界", "{notice}");
    assert!(
        fork_session_file(temp.path()).is_none(),
        "out-of-range fork must not create a session"
    );
}

#[tokio::test]
async fn fork_usage_and_unwired_state_notice_without_creating() {
    let temp = tempfile::tempdir().unwrap();

    // Usage: no session file, usage notice.
    let mut state = fork_state(temp.path(), "src-session");
    super::handle_fork(ForkCommand::Usage, &mut state).await;
    assert!(
        state.lines.last().unwrap().text.contains("用法：/fork"),
        "{}",
        state.lines.last().unwrap().text
    );
    assert!(fork_session_file(temp.path()).is_none());

    // Unwired (Default) state: "TUI 未接线" notice, no panic, no session.
    let mut state = TuiState::default();
    super::handle_fork(ForkCommand::Latest, &mut state).await;
    assert!(
        state
            .lines
            .last()
            .unwrap()
            .text
            .contains("无法 fork：TUI 未接线"),
        "{}",
        state.lines.last().unwrap().text
    );
    assert!(fork_session_file(temp.path()).is_none());
}

#[test]
fn swapped_keys_invert_main_view_enter_and_submit() {
    // [tui] submit = "alt+enter", newline = "enter": bare Enter inserts a
    // newline, Alt+Enter submits.
    let mut state = TuiState {
        keys: InputKeys {
            submit_modifiers: KeyModifiers::ALT,
            newline_modifiers: KeyModifiers::NONE,
        },
        ..Default::default()
    };
    state.input.insert("first");
    let submitted = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()));
    assert!(
        submitted.is_none(),
        "Enter must not submit under swapped keys"
    );
    assert_eq!(state.input.text, "first\n");
    let submitted = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    assert_eq!(submitted, Some("first\n".to_owned()));
}

#[test]
fn swapped_keys_apply_to_attached_view() {
    // The attached view inherits the main state's [tui] mapping: bare
    // Enter inserts a newline, Alt+Enter steers.
    let (handle, _sink, mut source) = crate::runner::session_test_channel();
    let mut state = TuiState {
        keys: InputKeys {
            submit_modifiers: KeyModifiers::ALT,
            newline_modifiers: KeyModifiers::NONE,
        },
        ..Default::default()
    };
    attach_test(&mut state, 7, "demo task", handle);
    {
        let attached = state.attached.as_mut().unwrap();
        attached.input.insert("please also check");
    }
    state.handle_attached_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()), 80);
    assert!(
        source.try_recv().ok().is_none(),
        "Enter must not steer under swapped keys"
    );
    assert_eq!(
        state.attached.as_ref().unwrap().input.text,
        "please also check\n"
    );
    state.handle_attached_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), 80);
    assert!(matches!(
        source.try_recv().ok(),
        Some(crate::runner::SessionCommand::Prompt(ref text)) if text == "please also check\n"
    ));
}
