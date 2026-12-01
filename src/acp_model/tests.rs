//! The ACP agent as one DELEGATED session's model.
//!
//! Every test runs a `/bin/bash -c` stub agent speaking the same
//! newline-delimited JSON-RPC the tool tests use (see
//! [`crate::tools::acp::tests`]), so the wire sequence asserted here is the one
//! a real `agy acp` would see.

use super::*;
use crate::agent::{Agent, AssistantMessage, Message, Model, ModelDeltaKind, Tool, ToolSpec};
use crate::config::SandboxPolicy;
use crate::delegate::Delegate;
use crate::model::ConfiguredModel;
use crate::runner::{IdlePolicy, PromptSubmission, SessionResult, SessionRunner, SessionStatus};
use crate::session_store::SessionStore;
use crate::tools::acp::tests::{STUB, count, logged_frames, next_question, stub_config};
use crate::workspace::Workspace;
use tokio::sync::watch;

/// The user turn a model call is given: ACP is stateful, so the model only
/// needs the newest user text.
fn user_turn(text: &str) -> Vec<Message> {
    vec![Message::User {
        content: text.to_owned(),
        images: Vec::new(),
    }]
}

async fn complete(model: &mut AcpModel, text: &str) -> AssistantMessage {
    let (message, _usage) = model
        .complete(&user_turn(text), &[], None)
        .await
        .expect("the ACP turn succeeds");
    message
}

/// Text with a NEWLINE, so the coalescing rules produce a display line: the
/// shared stub streams `alpha `/`beta` (one unterminated line, deliberately),
/// which must not become a line of its own.
const STREAM_STUB: &str = r#"
log="$1"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | grep -o '"id":[0-9]*' | head -1 | cut -d: -f2)
  printf '%s\n' "$line" >> "$log"
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"agentInfo":{"name":"stub-acp","version":"9.9.9"},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sess-stream-1"}}\n' "$id"
      ;;
    *'"method":"session/load"'*)
      sid=$(printf '%s' "$line" | grep -o '"sessionId":"[^"]*"' | head -1 | cut -d'"' -f4)
      # A load REPLAYS the prior conversation as updates before its response.
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"REPLAY-old-turn\\n"}}}}\n' "$sid"
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"tool_call","toolCallId":"old-1","title":"old call","kind":"read"}}}\n' "$sid"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"%s"}}\n' "$id" "$sid"
      ;;
    *'"method":"session/prompt"'*)
      sid=$(printf '%s' "$line" | grep -o '"sessionId":"[^"]*"' | head -1 | cut -d'"' -f4)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"first line\\nsecond line\\n"}}}}\n' "$sid"
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"tool_call","toolCallId":"t1","title":"run ls","kind":"execute","rawInput":{"command":"ls -la"}}}}\n' "$sid"
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"tool_call_update","toolCallId":"t1","title":"run ls","status":"completed"}}}\n' "$sid"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#;

fn display_lines(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<crate::agent::AgentEvent>,
) -> Vec<String> {
    let mut lines = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let crate::agent::AgentEvent::Display(text) = event {
            lines.push(text);
        }
    }
    lines
}

#[tokio::test]
async fn one_turn_becomes_a_prompt_and_returns_the_streamed_answer() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let mut model = AcpModel::new(stub_config(STUB, &log, "ok"), root);

    let answer = complete(&mut model, "list the files").await;
    assert_eq!(answer.content.as_deref(), Some("alpha beta"));
    assert!(
        answer.tool_calls.is_empty(),
        "ACP tools are the agent's own"
    );

    let frames = logged_frames(&log);
    assert_eq!(count(&frames, "initialize"), 1);
    assert_eq!(count(&frames, "session/new"), 1);
    assert_eq!(count(&frames, "session/prompt"), 1);
    // The prompt carries ONLY this turn's text: the agent owns the history.
    assert!(
        frames
            .iter()
            .filter(|frame| frame.contains("session/prompt"))
            .all(|frame| frame.contains(r#""text":"list the files""#)),
        "{frames:?}"
    );

    // A second turn reuses the live child: one handshake per session, not one
    // per turn.
    let answer = complete(&mut model, "and again").await;
    assert_eq!(answer.content.as_deref(), Some("alpha beta"));
    let frames = logged_frames(&log);
    assert_eq!(count(&frames, "initialize"), 1);
    assert_eq!(count(&frames, "session/new"), 1);
    assert_eq!(count(&frames, "session/prompt"), 2);
    // No second turn's text leaks into the first answer's window.
    assert!(
        !answer
            .content
            .unwrap_or_default()
            .contains("alpha betaalpha beta")
    );
}

#[tokio::test]
async fn the_first_handshake_writes_the_session_id_and_a_restart_loads_it() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let store = SessionStore::Jsonl;
    store
        .create_meta(&root, "sub-acp", Some("acp"), None, None, None, None)
        .await
        .unwrap();
    let config = stub_config(STUB, &log, "ok");

    let mut model = AcpModel::new(config.clone(), root.clone());
    model
        .bind(root.clone(), store.clone(), root.clone(), "sub-acp")
        .expect("bind");
    complete(&mut model, "list the files").await;
    // Continuation is durable: the child's row names the ACP session.
    assert_eq!(
        store.acp_session_id(&root, "sub-acp").await.unwrap(),
        Some("sess-new-1".to_owned())
    );

    // A NEW process: a second model instance bound to the same session row
    // must `session/load` instead of starting a cold conversation.
    let mut resumed = AcpModel::new(config, root.clone());
    resumed
        .bind(root.clone(), store.clone(), root.clone(), "sub-acp")
        .expect("bind");
    let answer = complete(&mut resumed, "continue").await;
    assert_eq!(answer.content.as_deref(), Some("alpha beta"));
    let frames = logged_frames(&log);
    assert_eq!(count(&frames, "session/load"), 1);
    assert_eq!(count(&frames, "session/new"), 1, "the load succeeded");
    assert_eq!(
        resumed.session_id(),
        Some("sess-new-1"),
        "the loaded id is the conversation this session continues"
    );
}

#[tokio::test]
async fn a_failed_load_starts_over_and_persists_the_fresh_id() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let store = SessionStore::Jsonl;
    store
        .create_meta(&root, "sub-acp", Some("acp"), None, None, None, None)
        .await
        .unwrap();
    store
        .set_acp_binding(
            &root,
            "sub-acp",
            Some("sess-gone"),
            Some(&root.to_string_lossy()),
        )
        .await
        .unwrap();
    let mut model = AcpModel::new(stub_config(STUB, &log, "fail"), root.clone());
    model
        .bind(root.clone(), store.clone(), root.clone(), "sub-acp")
        .expect("bind");

    complete(&mut model, "list the files").await;
    // The abandoned id is replaced, so the NEXT process resumes the session
    // that actually exists.
    assert_eq!(
        store.acp_session_id(&root, "sub-acp").await.unwrap(),
        Some("sess-new-1".to_owned())
    );
}

#[tokio::test]
async fn progress_reaches_the_display_sink_but_a_load_replay_does_not() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let store = SessionStore::Jsonl;
    store
        .create_meta(&root, "sub-acp", Some("acp"), None, None, None, None)
        .await
        .unwrap();
    let config = stub_config(STREAM_STUB, &log, "ok");

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let mut model = AcpModel::new(config.clone(), root.clone());
    model
        .bind(root.clone(), store.clone(), root.clone(), "sub-acp")
        .expect("bind");
    model.set_event_sender(sender);
    complete(&mut model, "go").await;
    let lines = display_lines(&mut events);
    assert!(
        lines.contains(&"[acp] first line".to_owned()),
        "the streamed answer text becomes one line per finished line: {lines:?}"
    );
    assert!(lines.contains(&"[acp] second line".to_owned()), "{lines:?}");
    assert!(
        lines.contains(&"[acp] run ls: ls -la".to_owned()),
        "a tool call is one line, with its command: {lines:?}"
    );
    assert_eq!(
        lines.iter().filter(|line| line.contains("run ls")).count(),
        1,
        "a status update for the same call is not a new line: {lines:?}"
    );

    // A resumed turn repeats a load: the agent replays its history as
    // `session/update`s BEFORE the load response, and none of it may be
    // painted — e-agent already holds that transcript.
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let mut resumed = AcpModel::new(config, root.clone());
    resumed
        .bind(root.clone(), store.clone(), root.clone(), "sub-acp")
        .expect("bind");
    resumed.set_event_sender(sender);
    complete(&mut resumed, "continue").await;
    let lines = display_lines(&mut events);
    assert!(
        lines.iter().all(|line| !line.contains("REPLAY")),
        "a session/load replay must not reach the UI: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains("old call")),
        "a replayed tool call must not reach the UI: {lines:?}"
    );
    assert!(
        lines.contains(&"[acp] first line".to_owned())
            && lines.contains(&"[acp] second line".to_owned()),
        "the live answer still streams: {lines:?}"
    );
}

/// A child session that runs on the ACP agent, with its store row created.
async fn acp_child(
    root: &std::path::Path,
    session: &str,
    config: crate::config::AcpConfig,
) -> (
    SessionRunner,
    crate::runner::SessionHandle,
    watch::Receiver<SessionStatus>,
) {
    let store = SessionStore::Jsonl;
    store
        .create_meta(root, session, Some("acp"), None, None, None, None)
        .await
        .unwrap();
    let mut model = AcpModel::new(config, root.to_path_buf());
    model
        .bind(
            root.to_path_buf(),
            store.clone(),
            root.to_path_buf(),
            session,
        )
        .expect("bind");
    let agent = Agent::new(Box::new(model), Vec::new());
    let (runner, handle) = SessionRunner::new(
        agent,
        store,
        root.to_path_buf(),
        session.to_owned(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, _events, status) = handle.attach();
    // A delegated ACP session is an attachable session, so it may park on the
    // agent's permission request (the delegate spawn path sets this too).
    (runner.with_user_input_allowed(), handle, status)
}

#[tokio::test]
async fn a_permission_request_asks_the_user_and_the_chosen_id_goes_back() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let (runner, handle, mut status) =
        acp_child(&root, "sub-ask", stub_config(STUB, &log, "ok")).await;
    let task = runner.start(Some("go".into()));

    // Request 9001 (a `read`): the agent's own options become the question.
    let read = next_question(&mut status, "").await;
    assert_eq!(read.questions.len(), 1);
    assert_eq!(read.questions[0].prompt, "read notes.md");
    assert_eq!(
        read.questions[0]
            .options
            .iter()
            .map(|option| option.id.as_str())
            .collect::<Vec<_>>(),
        ["allow-1", "reject-1"]
    );
    assert_eq!(
        handle.submit_prompt_with_call_id(Some(read.call_id.clone()), "allow-1".into()),
        PromptSubmission::Answered
    );

    // Request 9002 (an `execute`): the human's own choice is used verbatim,
    // even when it is a reject.
    let run = next_question(&mut status, &read.call_id).await;
    assert_eq!(run.questions[0].prompt, "run ls: ls -la");
    assert_eq!(
        handle.submit_prompt_with_call_id(Some(run.call_id.clone()), "reject-1".into()),
        PromptSubmission::Answered
    );

    assert!(
        matches!(
            crate::tools::acp::tests::finished(&mut status).await,
            SessionResult::Completed(Some(_))
        ),
        "the turn finishes with the agent's answer"
    );
    drop(task);
    let frames = logged_frames(&log);
    assert_eq!(
        frames[3],
        r#"{"jsonrpc":"2.0","id":9001,"result":{"outcome":{"outcome":"selected","optionId":"allow-1"}}}"#
    );
    assert_eq!(
        frames[4],
        r#"{"jsonrpc":"2.0","id":9002,"result":{"outcome":{"outcome":"selected","optionId":"reject-1"}}}"#
    );
    // The transcript holds the agent's answer, not the question.
    let entries = SessionStore::Jsonl
        .load(&root, "sub-ask")
        .await
        .unwrap()
        .entries;
    let text = entries
        .iter()
        .find_map(|entry| match entry {
            crate::agent::SessionEntry::Message {
                message: Message::Assistant(assistant),
            } => assistant.content.clone(),
            _ => None,
        })
        .expect("the ACP answer is committed as an assistant message");
    assert_eq!(text, "alpha beta");
}

#[tokio::test]
async fn an_unanswered_request_is_never_granted() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let (runner, handle, mut status) =
        acp_child(&root, "sub-cancel", stub_config(STUB, &log, "ok")).await;
    let task = runner.start(Some("go".into()));

    let read = next_question(&mut status, "").await;
    assert_eq!(read.questions[0].prompt, "read notes.md");
    // Cancelling the turn while the question is open releases it: nothing is
    // granted, and the released connection never answers "selected".
    handle.cancel();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !matches!(*status.borrow(), SessionStatus::Finished(_)) {
            status.changed().await.expect("the runner keeps its status");
        }
    })
    .await;
    drop(task);
    assert!(
        !logged_frames(&log)
            .iter()
            .any(|frame| frame.contains(r#""outcome":"selected""#)),
        "a cancelled ask must not turn into a grant: {:?}",
        logged_frames(&log)
    );
}

#[tokio::test]
async fn the_agent_authenticates_itself_and_no_token_is_read() {
    // Requirement, as a grep: nothing on the ACP path reads an e-agent OAuth
    // token, because the agent owns its credentials. This is a source
    // assertion, not a runtime one, so a future edit that starts reading a
    // token fails here.
    for source in [
        include_str!("../acp_model.rs"),
        include_str!("../tools/acp.rs"),
    ] {
        let lowered = source.to_ascii_lowercase();
        for forbidden in [
            "access_token",
            "id_token",
            "oauth",
            "credentials.json",
            "codex_auth",
            "api_key",
        ] {
            assert!(
                !lowered.contains(forbidden),
                "the ACP path must not read credentials ({forbidden}): the agent authenticates itself"
            );
        }
    }
}

#[tokio::test]
async fn a_dead_child_is_reopened_with_session_load_on_the_next_turn() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let store = SessionStore::Jsonl;
    store
        .create_meta(&root, "sub-acp", Some("acp"), None, None, None, None)
        .await
        .unwrap();
    // `load fail` keeps the second handshake's load failing visibly while
    // proving a NEW child was spawned at all.
    let config = stub_config(STUB, &log, "ok");
    let mut model = AcpModel::new(config, root.clone());
    model
        .bind(root.clone(), store.clone(), root.clone(), "sub-acp")
        .expect("bind");
    complete(&mut model, "first").await;

    // Kill the child behind the model's back: the next turn must reopen the
    // SAME ACP session, because the conversation lives in the agent.
    let frames = logged_frames(&log);
    assert_eq!(count(&frames, "session/new"), 1);
    model.forget_child_for_test();
    complete(&mut model, "second").await;
    let frames = logged_frames(&log);
    assert_eq!(count(&frames, "initialize"), 2, "a new child handshakes");
    assert_eq!(
        count(&frames, "session/load"),
        1,
        "and it resumes, not restarts"
    );
    assert_eq!(count(&frames, "session/new"), 1);
}

/// An unused model call proves the `Model` trait's other members are
/// implemented: the display name is the agent binary, ACP is text-only.
#[tokio::test]
async fn the_model_names_its_agent_and_claims_no_vision() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let mut model = AcpModel::new(stub_config(STUB, &log, "ok"), root);
    assert_eq!(model.name(), "/bin/bash");
    assert!(!model.supports_vision());
    model.set_request_session_id("sub-acp");
    let deltas = std::sync::atomic::AtomicUsize::new(0);
    let mut on_delta = |_: ModelDeltaKind, _: &str| {
        deltas.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    };
    let (message, _) = model
        .complete(&user_turn("go"), &[] as &[ToolSpec], Some(&mut on_delta))
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("alpha beta"));
    assert!(
        message.tool_calls.is_empty(),
        "an ACP agent runs its own tools; e-agent sees only the answer"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegate_runs_an_acp_child_as_a_real_session() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    // A handshake pause, so the child is still live when the assertions below
    // read the registry (a finished child is unregistered).
    let slow = format!("sleep 0.6\n{NO_ASK_STUB}");
    let config = stub_config(&slow, &log, "ok");
    let workspace = Workspace::new(temp.path()).unwrap();
    let (_, background) =
        crate::tools::builtins(workspace.clone(), SandboxPolicy::fixed(None), false, None);
    let parent_store = SessionStore::Jsonl;
    parent_store
        .create_meta(&root, "main-1", Some("p1/m1"), None, None, None, None)
        .await
        .unwrap();
    let source_config = config.clone();
    let source_root = root.clone();
    let delegate = Delegate::new(
        ConfiguredModel::chat(
            crate::model::OpenAiModel::new(
                "http://localhost".into(),
                "test-key".into(),
                "test-model".into(),
                None,
            )
            .unwrap(),
        ),
        workspace,
        background,
    )
    .with_persist_store(crate::config::SessionBackend::Jsonl)
    .persist_sessions(root.clone())
    .record_background_tasks_in(root.clone(), "main-1", parent_store)
    .with_model_source(std::sync::Arc::new(move |name: &str| {
        // The session factory's `[acp]` resolution, reduced to what this test
        // needs: ONLY `acp` is routed here.
        (name == crate::config::ACP_MODEL).then(|| {
            (
                ConfiguredModel::acp(AcpModel::new(source_config.clone(), source_root.clone())),
                None,
            )
        })
    }));
    let mut delegate = delegate;
    let (sender, mut completions) = tokio::sync::mpsc::unbounded_channel();
    delegate.set_event_sender(sender);

    // `model: "acp"` is the delegate entry: the child runs on the external
    // agent, and it is an ordinary delegate child in every other respect.
    let output = delegate
        .execute(serde_json::json!({
            "model": "acp",
            "workspace": ".",
            "task": "review the change",
            "label": "acp review",
        }))
        .await
        .expect("the ACP child is spawned");
    assert!(
        output.content.contains("subagent session: sub-"),
        "the tool reports the started task: {}",
        output.content
    );
    // The child is registered in the SAME live-session registry the web
    // sidebar, the task panel's jump-to-transcript and `send_message` use.
    let listed = delegate.sessions().list();
    assert_eq!(listed.len(), 1, "one live ACP child");
    let live = listed[0].1.clone();
    assert_eq!(live.model, crate::config::ACP_MODEL);
    assert_eq!(live.role, None);

    let completion = tokio::time::timeout(std::time::Duration::from_secs(20), completions.recv())
        .await
        .expect("timed out waiting for the ACP child")
        .expect("the completion channel stays open");
    let text = match completion {
        crate::agent::AgentEvent::BackgroundCompleted { output, .. } => output,
        other => panic!("expected BackgroundCompleted, got {other:?}"),
    };
    assert!(
        text.contains("alpha beta"),
        "the child's answer comes back: {text}"
    );

    // The child is a real session: it has the sidebar's own row (linked to
    // the parent, labelled with the caller's `label`), a persisted transcript,
    // and — below — the ACP conversation id that lets `resume` continue it.
    let child_id = text
        .split("subagent session: ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .expect("the completion names the child session")
        .to_owned();
    assert!(child_id.starts_with("sub-"), "{child_id}");
    let rows = SessionStore::Jsonl.list_meta(&root).await.unwrap();
    let row = rows
        .iter()
        .find(|row| row.session_id == child_id)
        .unwrap_or_else(|| panic!("the child has a session row: {rows:?}"));
    assert_eq!(row.model.as_deref(), Some(crate::config::ACP_MODEL));
    assert_eq!(row.parent_session_id.as_deref(), Some("main-1"));
    let transcript = SessionStore::Jsonl.load(&root, &child_id).await.unwrap();
    assert!(
        transcript.entries.iter().any(|entry| matches!(
            entry,
            crate::agent::SessionEntry::Message {
                message: Message::Assistant(assistant),
            } if assistant.content.as_deref() == Some("alpha beta")
        )),
        "the child's transcript carries the ACP answer: {:?}",
        transcript.entries
    );
    assert_eq!(
        SessionStore::Jsonl
            .acp_session_id(&root, &child_id)
            .await
            .unwrap(),
        Some("sess-new-1".to_owned()),
        "the child continues this ACP conversation after a restart"
    );
    // The finished child's own handle still replays its transcript: that is
    // exactly what the web child view attaches to.
    let (events, _live, _status) = live.handle.attach();
    assert!(
        events.iter().any(|event| matches!(
            event,
            crate::agent::AgentEvent::AssistantText(text) if text == "alpha beta"
        )),
        "the child's event log carries the ACP answer: {events:?}"
    );
}

/// A bare delegate (no persistence, no live resolver) for the `model`
/// argument's own validation: those errors must win before any spawn. It has a
/// live completion sink, because the delivery preflight runs first.
fn bare_delegate(root: &std::path::Path) -> Delegate {
    let workspace = Workspace::new(root).unwrap();
    let (_, background) =
        crate::tools::builtins(workspace.clone(), SandboxPolicy::fixed(None), false, None);
    let mut delegate = Delegate::new(
        ConfiguredModel::chat(
            crate::model::OpenAiModel::new(
                "http://localhost".into(),
                "test-key".into(),
                "test-model".into(),
                None,
            )
            .unwrap(),
        ),
        workspace,
        background,
    );
    let (sender, completions) = tokio::sync::mpsc::unbounded_channel();
    // Keep the receiver alive: a closed sink fails the preflight first.
    std::mem::forget(completions);
    delegate.set_event_sender(sender);
    delegate
}

#[tokio::test]
async fn an_unknown_model_names_the_acp_entry_in_its_error() {
    let temp = tempfile::tempdir().unwrap();
    let delegate =
        bare_delegate(temp.path()).with_model_source(std::sync::Arc::new(|_: &str| None));
    let error = delegate
        .execute(serde_json::json!({
            "model": "nowhere",
            "workspace": ".",
            "task": "x",
        }))
        .await
        .unwrap_err();
    assert!(error.contains("unknown model `nowhere`"), "{error}");
    assert!(error.contains("`acp`"), "{error}");
    assert!(error.contains("`[acp]`"), "{error}");
}

#[tokio::test]
async fn fork_and_model_are_mutually_exclusive() {
    let temp = tempfile::tempdir().unwrap();
    // `bare_delegate` has no fork head, so the `fork`+`model` rejection must
    // fire before the fork machinery is even required.
    let delegate = bare_delegate(temp.path());
    let error = delegate
        .execute(serde_json::json!({
            "fork": true,
            "model": "acp",
            "workspace": ".",
            "task": "x",
        }))
        .await
        .unwrap_err();
    assert!(error.contains("`fork` and `model`"), "{error}");
}

/// Streams `alpha `/`beta` and finishes: the plain delegate-pipeline stub,
/// with no permission request (that half is pinned by the test below).
const NO_ASK_STUB: &str = r#"
log="$1"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | grep -o '"id":[0-9]*' | head -1 | cut -d: -f2)
  printf '%s\n' "$line" >> "$log"
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"agentInfo":{"name":"stub-acp","version":"9.9.9"},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sess-new-1"}}\n' "$id"
      ;;
    *'"method":"session/load"'*)
      sid=$(printf '%s' "$line" | grep -o '"sessionId":"[^"]*"' | head -1 | cut -d'"' -f4)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"%s"}}\n' "$id" "$sid"
      ;;
    *'"method":"session/prompt"'*)
      sid=$(printf '%s' "$line" | grep -o '"sessionId":"[^"]*"' | head -1 | cut -d'"' -f4)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"alpha "}}}}\n' "$sid"
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"beta"}}}}\n' "$sid"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#;

/// A stub that streams text with NEWLINES and a tool call, asks for permission
/// ONCE, and only then finishes — the shape a real `agy acp` turn has. It
/// sleeps before reading anything, so the test can subscribe to the child
/// session's live event stream first.
const DELEGATE_STUB: &str = r#"
log="$1"
sleep 0.4
while IFS= read -r line; do
  id=$(printf '%s' "$line" | grep -o '"id":[0-9]*' | head -1 | cut -d: -f2)
  printf '%s\n' "$line" >> "$log"
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"agentInfo":{"name":"stub-acp","version":"1.0.0"},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sess-delegate-1"}}\n' "$id"
      ;;
    *'"method":"session/load"'*)
      sid=$(printf '%s' "$line" | grep -o '"sessionId":"[^"]*"' | head -1 | cut -d'"' -f4)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"%s"}}\n' "$id" "$sid"
      ;;
    *'"method":"session/prompt"'*)
      sid=$(printf '%s' "$line" | grep -o '"sessionId":"[^"]*"' | head -1 | cut -d'"' -f4)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"first line\\nsecond line\\n"}}}}\n' "$sid"
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"tool_call","toolCallId":"t1","title":"run ls","kind":"execute","rawInput":{"command":"ls -la"}}}}\n' "$sid"
      printf '{"jsonrpc":"2.0","id":9001,"method":"session/request_permission","params":{"sessionId":"%s","toolCall":{"toolCallId":"r1","title":"read notes.md","kind":"read"},"options":[{"optionId":"allow-1","name":"Allow once","kind":"allow_once"},{"optionId":"reject-1","name":"Reject","kind":"reject_once"}]}}\n' "$sid"
      IFS= read -r answer
      printf '%s\n' "$answer" >> "$log"
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}\n' "$sid"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#;

/// Answers the handshake, streams one answer, and then EXITS: the next turn
/// finds a live-looking model whose child is gone.
const EXIT_STUB: &str = r#"
log="$1"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | grep -o '"id":[0-9]*' | head -1 | cut -d: -f2)
  printf '%s\n' "$line" >> "$log"
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"agentInfo":{"name":"stub-acp","version":"1.0.0"},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sess-exit-1"}}\n' "$id"
      ;;
    *'"method":"session/load"'*)
      sid=$(printf '%s' "$line" | grep -o '"sessionId":"[^"]*"' | head -1 | cut -d'"' -f4)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"%s"}}\n' "$id" "$sid"
      ;;
    *'"method":"session/prompt"'*)
      sid=$(printf '%s' "$line" | grep -o '"sessionId":"[^"]*"' | head -1 | cut -d'"' -f4)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"first answer"}}}}\n' "$sid"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      exit 0
      ;;
  esac
done
"#;

/// Answers the handshake and then never answers a `session/prompt`.
const HANG_PROMPT_STUB: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | grep -o '"id":[0-9]*' | head -1 | cut -d: -f2)
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"stub-acp","version":"1.0.0"},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sess-hang-1"}}\n' "$id"
      ;;
  esac
done
"#;

fn chat_model() -> ConfiguredModel {
    ConfiguredModel::chat(
        crate::model::OpenAiModel::new(
            "http://localhost".into(),
            "test-key".into(),
            "test-model".into(),
            None,
        )
        .unwrap(),
    )
}

/// A delegate whose `model: "acp"` entry resolves to the given stub agent,
/// plus the completion receiver that keeps its sink open (a closed sink fails
/// the delegate's delivery preflight).
async fn acp_delegate(
    root: &std::path::Path,
    script: &str,
    log: &std::path::Path,
) -> (
    Delegate,
    tokio::sync::mpsc::UnboundedReceiver<crate::agent::AgentEvent>,
) {
    let config = stub_config(script, log, "ok");
    let source_config = config.clone();
    let source_root = root.to_path_buf();
    let workspace = Workspace::new(root).unwrap();
    let (_, background) =
        crate::tools::builtins(workspace.clone(), SandboxPolicy::fixed(None), false, None);
    let parent_store = SessionStore::Jsonl;
    parent_store
        .create_meta(root, "main-1", Some("p1/m1"), None, None, None, None)
        .await
        .unwrap();
    let mut delegate = Delegate::new(chat_model(), workspace, background)
        .with_persist_store(crate::config::SessionBackend::Jsonl)
        .persist_sessions(root.to_path_buf())
        .record_background_tasks_in(root.to_path_buf(), "main-1", parent_store)
        .with_model_source(std::sync::Arc::new(move |name: &str| {
            (name == crate::config::ACP_MODEL).then(|| {
                (
                    ConfiguredModel::acp(AcpModel::new(source_config.clone(), source_root.clone())),
                    None,
                )
            })
        }));
    let (sender, completions) = tokio::sync::mpsc::unbounded_channel();
    delegate.set_event_sender(sender);
    (delegate, completions)
}

/// The real delegate path: the child's model is a `ConfiguredModel`, which is
/// what the runner actually holds — so this is the test that proves the
/// wrapper forwards the session endpoint and the display sink.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_delegate_path_carries_permissions_and_progress() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let (delegate, _completions) = acp_delegate(&root, DELEGATE_STUB, &log).await;

    delegate
        .execute(serde_json::json!({
            "model": "acp",
            "workspace": ".",
            "task": "review the change",
            "label": "acp review",
        }))
        .await
        .expect("the ACP child is spawned");
    let listed = delegate.sessions().list();
    assert_eq!(listed.len(), 1, "one live ACP child");
    let live = listed[0].1.clone();
    // Subscribe BEFORE the agent's (deliberately delayed) handshake: the
    // receiver is the same live stream the web child view attaches to.
    let (_, mut events, status) = live.handle.attach();

    let mut displays = Vec::new();
    let mut answered: Option<String> = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let waiting = match &*status.borrow() {
            SessionStatus::WaitingInput(ask) => Some(ask.clone()),
            _ => None,
        };
        if let Some(ask) = waiting
            && answered.as_deref() != Some(ask.call_id.as_str())
        {
            assert_eq!(ask.questions.len(), 1);
            assert_eq!(ask.questions[0].prompt, "read notes.md");
            assert_eq!(
                ask.questions[0]
                    .options
                    .iter()
                    .map(|option| option.id.as_str())
                    .collect::<Vec<_>>(),
                ["allow-1", "reject-1"],
                "the question carries the agent's own options"
            );
            assert_eq!(
                live.handle
                    .submit_prompt_with_call_id(Some(ask.call_id.clone()), "allow-1".into()),
                PromptSubmission::Answered
            );
            answered = Some(ask.call_id.clone());
            continue;
        }
        if matches!(*status.borrow(), SessionStatus::Finished(_)) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the ACP child never finished; status={:?}, displays={displays:?}",
            *status.borrow()
        );
        tokio::select! {
            event = events.recv() => {
                if let Ok(crate::agent::AgentEvent::Display(line)) = event {
                    displays.push(line);
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
        }
    }

    assert!(
        answered.is_some(),
        "the permission request reached the child's own frontend"
    );
    // Progress arrived on the live event stream, not as transcript text.
    assert!(
        displays.iter().any(|line| line == "[acp] first line"),
        "streamed text: {displays:?}"
    );
    assert!(
        displays.iter().any(|line| line == "[acp] run ls: ls -la"),
        "tool call: {displays:?}"
    );
    // The human's answer went back to the agent verbatim.
    let frames = logged_frames(&log);
    assert!(
        frames
            .iter()
            .any(|frame| frame.contains(r#""optionId":"allow-1""#)),
        "{frames:?}"
    );
    // Presentation only: the session store keeps the ANSWER, never a
    // `[acp] …` progress line.
    let entries = SessionStore::Jsonl
        .load(&root, &live.session_id)
        .await
        .unwrap()
        .entries;
    let stored = format!("{entries:?}");
    assert!(
        !stored.contains("[acp]"),
        "Display lines are transient, never persisted: {stored}"
    );
    assert!(stored.contains("first line"), "{stored}");
}

#[tokio::test]
async fn a_read_only_role_cannot_run_the_external_agent() {
    let temp = tempfile::tempdir().unwrap();
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    std::fs::create_dir_all(root.join("agents")).unwrap();
    std::fs::write(
        root.join("agents/acp-reader.md"),
        "---\nread_only = true\n---\nRead and report.\n",
    )
    .unwrap();
    let log = temp.path().join("frames.log");
    let config = stub_config(STUB, &log, "ok");
    let source_config = config.clone();
    let source_root = root.clone();
    let delegate = bare_delegate(&root)
        .with_roles_root(root.clone())
        .with_model_source(std::sync::Arc::new(move |name: &str| {
            (name == crate::config::ACP_MODEL).then(|| {
                (
                    ConfiguredModel::acp(AcpModel::new(source_config.clone(), source_root.clone())),
                    None,
                )
            })
        }));
    let error = delegate
        .execute(serde_json::json!({
            "role": "acp-reader",
            "model": "acp",
            "workspace": ".",
            "task": "read only",
        }))
        .await
        .unwrap_err();
    assert!(error.contains("read_only"), "{error}");
    assert!(error.contains("ambient authority"), "{error}");
    assert!(
        !log.exists(),
        "nothing was spawned for a refused combination"
    );
}

#[tokio::test]
async fn a_child_that_exited_between_turns_is_reloaded_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let store = SessionStore::Jsonl;
    store
        .create_meta(&root, "sub-acp", Some("acp"), None, None, None, None)
        .await
        .unwrap();
    let mut model = AcpModel::new(stub_config(EXIT_STUB, &log, "ok"), root.clone());
    model
        .bind(root.clone(), store.clone(), root.clone(), "sub-acp")
        .expect("bind");

    let answer = complete(&mut model, "first").await;
    assert_eq!(answer.content.as_deref(), Some("first answer"));
    // The agent answered and exited; wait until the reader observed it. The
    // next turn must NOT prompt the corpse.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !model.child_gone_for_test() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the agent's exit was never observed"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let answer = complete(&mut model, "second").await;
    assert_eq!(answer.content.as_deref(), Some("first answer"));
    let frames = logged_frames(&log);
    assert_eq!(count(&frames, "initialize"), 2, "a new child handshakes");
    assert_eq!(
        count(&frames, "session/load"),
        1,
        "the same conversation is reopened, not restarted"
    );
    assert_eq!(count(&frames, "session/new"), 1);
    assert_eq!(count(&frames, "session/prompt"), 2);
}

#[tokio::test]
async fn a_prompt_that_never_answers_times_out_and_drops_the_child() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let mut model = AcpModel::new(stub_config(HANG_PROMPT_STUB, &log, "ok"), root)
        .with_prompt_timeout(std::time::Duration::from_millis(200));
    let error = model
        .complete(&user_turn("go"), &[], None)
        .await
        .expect_err("a wedged agent must not hold the turn forever");
    let text = format!("{error:#}");
    assert!(text.contains("timed out"), "{text}");
    assert!(
        model.session_id().is_none(),
        "the wedged child is dropped, so the next turn reopens the session"
    );
}

#[tokio::test]
async fn an_open_conversation_is_not_reused_in_another_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let here = temp.path().join("here");
    let elsewhere = temp.path().join("elsewhere");
    std::fs::create_dir_all(&here).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    let store = SessionStore::Jsonl;
    store
        .create_meta(temp.path(), "sub-acp", Some("acp"), None, None, None, None)
        .await
        .unwrap();
    let mut model = AcpModel::new(stub_config(STUB, &log, "ok"), here.clone());
    model
        .bind(
            here.clone(),
            store.clone(),
            temp.path().to_path_buf(),
            "sub-acp",
        )
        .expect("bind");
    complete(&mut model, "first").await;

    let error = model
        .bind(
            elsewhere.clone(),
            store.clone(),
            temp.path().to_path_buf(),
            "sub-acp",
        )
        .expect_err("an ACP conversation is bound to its cwd");
    let text = format!("{error:#}");
    assert!(text.contains("bound to its working directory"), "{text}");
    assert!(text.contains(&here.display().to_string()), "{text}");
    assert!(text.contains(&elsewhere.display().to_string()), "{text}");

    // The workspace it was opened in is still accepted.
    model
        .bind(here.clone(), store, temp.path().to_path_buf(), "sub-acp")
        .expect("the original workspace still binds");
    complete(&mut model, "second").await;
}

/// A fixed-answer model: the session starts on it, and the test then switches
/// to the ACP agent through the runtime `/model` path.
struct ScriptModel;

#[async_trait::async_trait]
impl Model for ScriptModel {
    async fn complete(
        &mut self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        Ok((
            AssistantMessage {
                content: Some("scripted".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            None,
        ))
    }
}

/// A runtime `/model` switch onto the ACP entry is refused, so the ONLY way an
/// AcpModel reaches a live session is a delegate child... except for the
/// session factory's own resolver, which the delegate uses. What this test
/// pins is that a model switched in at runtime still gets the session endpoint
/// and the display sink (the bindings belong to the session, not to the model
/// object).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switched_model_is_rebound_to_the_session() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let store = SessionStore::Jsonl;
    store
        .create_meta(&root, "switched", Some("acp"), None, None, None, None)
        .await
        .unwrap();
    let session = "switched";
    let config = stub_config(DELEGATE_STUB, &log, "ok");
    let mut acp = AcpModel::new(config, root.clone());
    acp.bind(root.clone(), store.clone(), root.clone(), session)
        .expect("bind");
    let agent = Agent::new(Box::new(ScriptModel), Vec::new());
    let (runner, handle) = SessionRunner::new(
        agent,
        store,
        root.clone(),
        session.to_owned(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut events, status) = handle.attach();
    // The switch path: a NEW model object must inherit the session endpoint
    // and the display sink from the agent, or the ACP agent could neither ask
    // nor stream.
    handle.switch_model(
        crate::config::ACP_MODEL,
        Box::new(ConfiguredModel::acp(acp)),
        None,
    );
    let task = runner.with_user_input_allowed().start(Some("go".into()));

    let mut displays = Vec::new();
    let mut answered = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let waiting = match &*status.borrow() {
            SessionStatus::WaitingInput(ask) => Some(ask.clone()),
            _ => None,
        };
        if let Some(ask) = waiting
            && !answered
        {
            assert_eq!(ask.questions[0].prompt, "read notes.md");
            assert_eq!(
                handle.submit_prompt_with_call_id(Some(ask.call_id.clone()), "reject-1".into()),
                PromptSubmission::Answered
            );
            answered = true;
            continue;
        }
        if matches!(*status.borrow(), SessionStatus::Finished(_)) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the switched-in ACP model never finished"
        );
        tokio::select! {
            event = events.recv() => {
                if let Ok(crate::agent::AgentEvent::Display(line)) = event {
                    displays.push(line);
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
        }
    }
    drop(task);
    assert!(
        answered,
        "the switched-in model received the session endpoint"
    );
    assert!(
        displays.iter().any(|line| line == "[acp] first line"),
        "the switched-in model received the display sink: {displays:?}"
    );
}

/// Handshakes, then stops reading stdin while staying alive: the next frame the
/// client writes fills the pipe and the WRITE blocks, not just the reply.
const STALLED_STDIN_STUB: &str = r#"
log="$1"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | grep -o '"id":[0-9]*' | head -1 | cut -d: -f2)
  printf '%s\n' "$line" >> "$log"
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"stub-acp","version":"1.0.0"},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sess-stalled-1"}}\n' "$id"
      break
      ;;
  esac
done
# Never read stdin again: the client's next (large) frame blocks in write().
sleep 60
"#;

/// A resume in ANOTHER workspace must be refused before `session/load` goes
/// out — the persisted binding carries the workspace the agent opened the
/// conversation in, so a fresh model (the real resume path, no in-process
/// history) can prove the mismatch.
#[tokio::test]
async fn a_resume_into_another_workspace_is_refused_before_session_load() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let here = temp.path().join("here");
    let elsewhere = temp.path().join("elsewhere");
    std::fs::create_dir_all(&here).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    let store = SessionStore::Jsonl;
    store
        .create_meta(temp.path(), "sub-acp", Some("acp"), None, None, None, None)
        .await
        .unwrap();
    let config = stub_config(STUB, &log, "ok");

    // Workspace A: open the conversation and persist (id, workspace) together.
    let mut model = AcpModel::new(config.clone(), here.clone());
    model
        .bind(
            here.clone(),
            store.clone(),
            temp.path().to_path_buf(),
            "sub-acp",
        )
        .expect("bind");
    complete(&mut model, "first").await;
    let binding = store
        .acp_binding(temp.path(), "sub-acp")
        .await
        .unwrap()
        .expect("the conversation is durable");
    assert_eq!(binding.session_id, "sess-new-1");
    let here_canonical = std::fs::canonicalize(&here).unwrap();
    assert_eq!(
        binding.workspace.as_deref(),
        Some(here_canonical.to_string_lossy().as_ref()),
        "the workspace is recorded WITH the id"
    );

    // A NEW process resumed into B: a fresh model has no in-process history,
    // so only the durable binding can catch this.
    let mut resumed = AcpModel::new(config, elsewhere.clone());
    resumed
        .bind(
            elsewhere.clone(),
            store.clone(),
            temp.path().to_path_buf(),
            "sub-acp",
        )
        .expect("bind");
    let error = resumed
        .complete(&user_turn("second"), &[], None)
        .await
        .expect_err("a cross-workspace resume must be refused");
    let text = format!("{error:#}");
    assert!(text.contains("sess-new-1"), "{text}");
    assert!(text.contains("bound to its working directory"), "{text}");
    assert!(
        text.contains(&here_canonical.display().to_string()),
        "{text}"
    );
    assert!(
        text.contains(
            &std::fs::canonicalize(&elsewhere)
                .unwrap()
                .display()
                .to_string()
        ),
        "{text}"
    );

    // Nothing was sent for workspace B: no load, no new session, no prompt.
    let frames = logged_frames(&log);
    assert_eq!(count(&frames, "session/load"), 0, "{frames:?}");
    assert_eq!(count(&frames, "session/new"), 1, "{frames:?}");
    assert_eq!(count(&frames, "session/prompt"), 1, "{frames:?}");
}

/// The REAL delegate resume: child spawned in `a`, then resumed with
/// `workspace: "b"`. The refusal is durable (the resumed runner builds a fresh
/// model), and it lands in the child's own transcript instead of attaching a
/// conversation from the other directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delegate_resume_into_another_workspace_never_loads_the_conversation() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::create_dir_all(root.join("b")).unwrap();
    let (delegate, mut completions) = acp_delegate(&root, NO_ASK_STUB, &log).await;

    delegate
        .execute(serde_json::json!({
            "model": "acp",
            "workspace": "a",
            "task": "first",
            "label": "a",
        }))
        .await
        .expect("the ACP child is spawned in a");
    let first = tokio::time::timeout(std::time::Duration::from_secs(20), completions.recv())
        .await
        .expect("the first child finished")
        .expect("the completion channel stays open");
    let first = match first {
        crate::agent::AgentEvent::BackgroundCompleted { output, .. } => output,
        other => panic!("expected BackgroundCompleted, got {other:?}"),
    };
    let child_id = first
        .split("subagent session: ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .expect("the completion names the child session")
        .to_owned();

    // Resume the SAME child in a DIFFERENT workspace.
    delegate
        .execute(serde_json::json!({
            "model": "acp",
            "resume": child_id,
            "workspace": "b",
            "task": "second",
        }))
        .await
        .expect("the resume is admitted (the failure belongs to the turn)");
    let _ = tokio::time::timeout(std::time::Duration::from_secs(20), completions.recv())
        .await
        .expect("the resumed child reported back");

    let entries = SessionStore::Jsonl
        .load(&root, &child_id)
        .await
        .unwrap()
        .entries;
    let stored = format!("{entries:?}");
    let here_a = std::fs::canonicalize(root.join("a")).unwrap();
    let here_b = std::fs::canonicalize(root.join("b")).unwrap();
    assert!(
        stored.contains("bound to its working directory"),
        "the child's transcript carries the refusal: {stored}"
    );
    assert!(stored.contains(&here_a.display().to_string()), "{stored}");
    assert!(stored.contains(&here_b.display().to_string()), "{stored}");
    // The other workspace never touched the agent: one new conversation only.
    let frames = logged_frames(&log);
    assert_eq!(count(&frames, "session/load"), 0, "{frames:?}");
    assert_eq!(count(&frames, "session/new"), 1, "{frames:?}");
    assert_eq!(count(&frames, "session/prompt"), 1, "{frames:?}");
}

#[tokio::test]
async fn a_prompt_that_blocks_the_pipe_times_out_and_kills_the_child() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let mut model = AcpModel::new(stub_config(STALLED_STDIN_STUB, &log, "ok"), root)
        .with_prompt_timeout(std::time::Duration::from_millis(400));
    // Larger than any pipe buffer: the client's write() blocks once the child
    // stops reading, so the deadline has to cover the SEND.
    let huge = "x".repeat(256 * 1024);
    let started = tokio::time::Instant::now();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        model.complete(&user_turn(&huge), &[], None),
    )
    .await;
    let text = match outcome {
        Ok(Err(error)) => format!("{error:#}"),
        Ok(Ok(_)) => panic!("a stalled stdin must not produce an answer"),
        Err(_) => panic!(
            "the turn never returned: a deadline that covers only the REPLY cannot \
             release a blocked WRITE"
        ),
    };
    assert!(text.contains("timed out"), "{text}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "the deadline covers send + reply, elapsed={:?}",
        started.elapsed()
    );
    assert!(
        model.session_id().is_none(),
        "the wedged child is dropped (kill + reap), so the next turn reopens"
    );
}

/// The parent writes the child's `sessions` row AFTER starting it (R3), so the
/// first turn must not run before that row exists: the conversation binding is
/// required to be durable, and a session with no row cannot hold it.
#[tokio::test]
async fn the_first_turn_cannot_succeed_without_a_durable_binding() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    // A store bound to a session whose metadata row does NOT exist (the parent
    // never got to write it), with the readiness signal already spent.
    let store = SessionStore::Jsonl;
    let mut model = AcpModel::new(stub_config(STUB, &log, "ok"), root.clone());
    model
        .bind(root.clone(), store.clone(), root.clone(), "sub-no-row")
        .expect("bind");
    let (ready, waiting) = tokio::sync::oneshot::channel();
    model.await_metadata_row(waiting);
    // The parent's row write "failed"/never landed: the signal resolves anyway
    // (that is what keeps the child from hanging) and the turn must FAIL.
    drop(ready);

    let error = model
        .complete(&user_turn("first"), &[], None)
        .await
        .expect_err("a turn without a durable binding must not report success");
    let text = format!("{error:#}");
    assert!(text.contains("no sessions-metadata row"), "{text}");
    // The agent was never asked: no prompt went out before the row existed.
    let frames = logged_frames(&log);
    assert_eq!(count(&frames, "session/prompt"), 0, "{frames:?}");
}

/// ...and the normal order works: once the row lands (even late), the turn runs
/// and the (id, workspace) binding is durable BEFORE the prompt.
#[tokio::test]
async fn a_late_metadata_row_still_yields_a_durable_binding_before_the_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let store = SessionStore::Jsonl;
    let mut model = AcpModel::new(stub_config(STUB, &log, "ok"), root.clone());
    model
        .bind(root.clone(), store.clone(), root.clone(), "sub-late-row")
        .expect("bind");
    let (ready, waiting) = tokio::sync::oneshot::channel();
    model.await_metadata_row(waiting);
    // The parent creates the row 100 ms later, then signals — exactly the
    // order the delegate's spawn hook has (it writes the row from the hook).
    let writer_store = store.clone();
    let writer_root = root.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        writer_store
            .create_meta(
                &writer_root,
                "sub-late-row",
                Some("acp"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let _ = ready.send(());
    });

    let answer = complete(&mut model, "first").await;
    assert_eq!(answer.content.as_deref(), Some("alpha beta"));
    let binding = store
        .acp_binding(&root, "sub-late-row")
        .await
        .unwrap()
        .expect("the binding is durable");
    assert_eq!(binding.session_id, "sess-new-1");
    assert_eq!(
        binding.workspace.as_deref(),
        Some(
            std::fs::canonicalize(&root)
                .unwrap()
                .to_string_lossy()
                .as_ref()
        )
    );
    // One prompt, and it went out after the row existed (the stub only ever
    // answers prompts, so the answer above proves the ordering held).
    assert_eq!(count(&logged_frames(&log), "session/prompt"), 1);
}

/// The delegate path, with the parent's row write deliberately delayed: the
/// child's first turn waits for it, so the binding is durable by the time the
/// answer comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delayed_parent_row_write_still_binds_before_the_first_answer() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("frames.log");
    let root = Workspace::new(temp.path()).unwrap().root().to_path_buf();
    let (delegate, mut completions) = acp_delegate(&root, NO_ASK_STUB, &log).await;
    let delegate = delegate.with_meta_create_delay(std::time::Duration::from_millis(300));

    delegate
        .execute(serde_json::json!({
            "model": "acp",
            "workspace": ".",
            "task": "first",
            "label": "slow row",
        }))
        .await
        .expect("the ACP child is spawned");
    let completion = tokio::time::timeout(std::time::Duration::from_secs(20), completions.recv())
        .await
        .expect("the child finished despite the delayed row")
        .expect("the completion channel stays open");
    let text = match completion {
        crate::agent::AgentEvent::BackgroundCompleted { output, .. } => output,
        other => panic!("expected BackgroundCompleted, got {other:?}"),
    };
    let child_id = text
        .split("subagent session: ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .expect("the completion names the child session")
        .to_owned();
    let binding = SessionStore::Jsonl
        .acp_binding(&root, &child_id)
        .await
        .unwrap()
        .expect("the binding landed even though the parent's row was late");
    assert_eq!(binding.session_id, "sess-new-1");
    assert_eq!(
        binding.workspace.as_deref(),
        Some(
            std::fs::canonicalize(&root)
                .unwrap()
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(count(&logged_frames(&log), "session/prompt"), 1);
}
