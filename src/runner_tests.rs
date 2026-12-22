use super::*;
use crate::agent::{
    AssistantMessage, Model, ModelDeltaKind, POLL_GUARD_ERROR, Tool, ToolOutput, Usage,
    repair_tool_pairs,
};
use crate::config::SandboxPolicy;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;

#[test]
fn entry_event_projects_user_images_for_durable_replay() {
    let images = vec![
        crate::agent::ImagePart {
            hash: "user-first".into(),
            mime: "image/png".into(),
        },
        crate::agent::ImagePart {
            hash: "user-second".into(),
            mime: "image/webp".into(),
        },
    ];
    let entry = SessionEntry::Message {
        message: Message::User {
            content: "look at these".into(),
            images: images.clone(),
            audios: Vec::new(),
            videos: Vec::new(),
        },
    };
    assert!(matches!(
        entry_event(&entry),
        Some(AgentEvent::UserPrompt { text, images: projected , ..})
            if text == "look at these" && projected == images
    ));
}

#[test]
fn entry_event_projects_tool_images_for_durable_replay() {
    let images = vec![
        crate::agent::ImagePart {
            hash: "first".into(),
            mime: "image/png".into(),
        },
        crate::agent::ImagePart {
            hash: "second".into(),
            mime: "image/jpeg".into(),
        },
    ];
    let entry = SessionEntry::Message {
        message: Message::Tool {
            call_id: "call-image-replay".into(),
            name: "read_image".into(),
            content: "persisted image result".into(),
            images: images.clone(),
            is_error: false,
            synthetic: false,
            audios: Vec::new(),
        },
    };
    assert!(matches!(
        entry_event(&entry),
        Some(AgentEvent::ToolResult { is_error: false, content, images: projected, call_id: Some(call_id) , ..})
            if content == "persisted image result" && call_id == "call-image-replay" && projected == images
    ));
}

struct IdentityCaptureModel(Arc<Mutex<Option<String>>>);

#[async_trait]
impl Model for IdentityCaptureModel {
    fn set_request_session_id(&mut self, id: &str) {
        *self.0.lock().unwrap() = Some(id.to_owned());
    }

    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        anyhow::bail!("identity capture test does not complete turns")
    }
}

#[test]
fn runner_binds_deterministic_distinct_request_session_ids() {
    fn bind(root: &std::path::Path, session: &str) -> String {
        let captured = Arc::new(Mutex::new(None));
        let agent = Agent::new(Box::new(IdentityCaptureModel(captured.clone())), vec![]);
        let _ = SessionRunner::new(
            agent,
            SessionStore::Jsonl,
            root.into(),
            session.into(),
            IdlePolicy::FinishWhenIdle,
        );
        captured.lock().unwrap().clone().unwrap()
    }

    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let id = bind(first.path(), "root-session");
    assert_eq!(id, bind(first.path(), "root-session"));
    assert_ne!(id, bind(first.path(), "child-session"));
    assert_ne!(id, bind(second.path(), "root-session"));
    assert_eq!(id.len(), 64);
    assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(!id.contains("root-session"));
    assert!(!id.contains("child-session"));
    assert!(!id.contains(first.path().to_str().unwrap()));
}

#[test]
fn agent_rebinds_replacement_model_to_request_session_identity() {
    let first = Arc::new(Mutex::new(None));
    let replacement = Arc::new(Mutex::new(None));
    let mut agent = Agent::new(Box::new(IdentityCaptureModel(first.clone())), vec![]);
    agent.set_request_session_id("agent-session".into());
    assert_eq!(first.lock().unwrap().as_deref(), Some("agent-session"));
    agent.set_model(Box::new(IdentityCaptureModel(replacement.clone())), None);
    assert_eq!(
        replacement.lock().unwrap().as_deref(),
        Some("agent-session")
    );
}

struct ControlledModel {
    replies: VecDeque<anyhow::Result<String>>,
    block_first: bool,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Model for ControlledModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        mut on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        let reply = self.replies.pop_front().expect("unexpected model call");
        if reply.is_ok()
            && let Some(callback) = &mut on_delta
        {
            callback(ModelDeltaKind::Reasoning, "thinking");
            callback(ModelDeltaKind::Content, "streamed");
        }
        if self.block_first {
            self.block_first = false;
            self.entered.notify_one();
            self.release.notified().await;
        }
        let content = reply?;
        Ok((
            AssistantMessage {
                content: Some(content),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            None,
        ))
    }
}

struct PrefixSuffixModel {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Model for PrefixSuffixModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        mut on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        if let Some(callback) = &mut on_delta {
            callback(ModelDeltaKind::Reasoning, "reason-prefix");
            callback(ModelDeltaKind::Content, "content-prefix");
        }
        self.entered.notify_one();
        self.release.notified().await;
        if let Some(callback) = &mut on_delta {
            callback(ModelDeltaKind::Reasoning, "reason-suffix");
            callback(ModelDeltaKind::Content, "content-suffix");
        }
        Ok((
            AssistantMessage {
                content: Some("content-prefixcontent-suffix".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            None,
        ))
    }
}

struct UsageSequenceModel {
    calls: usize,
}

#[async_trait]
impl Model for UsageSequenceModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls += 1;
        let usage = match self.calls {
            1 | 5 => Some(Usage {
                input_tokens: 1,
                output_tokens: 1,
                ..Usage::default()
            }),
            _ => None,
        };
        let content = if self.calls == 2 { "summary" } else { "answer" };
        Ok((
            AssistantMessage {
                content: Some(content.into()),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            usage,
        ))
    }
}

struct DropProbeModel {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    dropped: Arc<Notify>,
    side_effects: Arc<AtomicUsize>,
}

struct DropProbe(Arc<Notify>);

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[async_trait]
impl Model for DropProbeModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        let _probe = DropProbe(self.dropped.clone());
        self.entered.notify_one();
        self.release.notified().await;
        self.side_effects.fetch_add(1, Ordering::SeqCst);
        Ok((
            AssistantMessage {
                content: Some("too late".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            None,
        ))
    }
}

struct ScriptedAssistantModel {
    replies: VecDeque<AssistantMessage>,
}

struct InputRecordingModel {
    calls: usize,
    saw_result: Arc<Mutex<bool>>,
}

struct GoalInputModel {
    calls: Arc<AtomicUsize>,
    entered: Arc<Notify>,
}

#[async_trait]
impl Model for GoalInputModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => Ok((
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "goal-input".into(),
                        name: "request_user_input".into(),
                        arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#.into(),
                    }],
                    reasoning: None,
                },
                None,
            )),
            _ => {
                self.entered.notify_one();
                std::future::pending().await
            }
        }
    }
}

#[async_trait]
impl Model for InputRecordingModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        if self.calls > 0 {
            *self.saw_result.lock().unwrap() = messages.iter().any(|message| {
                matches!(message, Message::Tool { call_id, content, .. }
                    if call_id == "call-input" && content.contains("answers"))
            });
        }
        self.calls += 1;
        let reply = if self.calls == 1 {
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-input".into(),
                    name: "request_user_input".into(),
                    arguments: r#"{"questions":[{"id":"name","prompt":"Your name?"}]}"#.into(),
                }],
                reasoning: None,
            }
        } else {
            AssistantMessage {
                content: Some("final answer".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }
        };
        Ok((reply, None))
    }
}

/// Purpose-built model for the consecutive WaitingInput call-id test. It
/// refuses to advance unless the preceding structured answer is visible in
/// the next same-turn provider context.
struct TwoWaitModel {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Model for TwoWaitModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        let turn = self.calls.fetch_add(1, Ordering::SeqCst);
        if turn > 0 {
            let (call_id, answer_id, answer_value) = if turn == 1 {
                ("call-a", "a", "answer-a")
            } else if turn == 2 {
                ("call-b", "b", "answer-b")
            } else {
                anyhow::bail!("unexpected model call {turn}")
            };
            let result_seen = messages.iter().any(|message| {
                let Message::Tool {
                    call_id: result_call_id,
                    content,
                    ..
                } = message
                else {
                    return false;
                };
                let Ok(value) = serde_json::from_str::<Value>(content) else {
                    return false;
                };
                let Some(answer) = value["answers"]
                    .as_array()
                    .and_then(|answers| answers.first())
                else {
                    return false;
                };
                result_call_id == call_id
                    && answer["id"] == answer_id
                    && answer["value"] == answer_value
            });
            if !result_seen {
                anyhow::bail!("model context omitted answer for {call_id}")
            }
        }
        let tool_call = |id: &str, question_id: &str| ToolCall {
            id: id.into(),
            name: "request_user_input".into(),
            arguments: format!(
                r#"{{"questions":[{{"id":"{question_id}","prompt":"question {question_id}"}}]}}"#
            ),
        };
        let reply = match turn {
            0 => AssistantMessage {
                content: None,
                tool_calls: vec![tool_call("call-a", "a")],
                reasoning: None,
            },
            1 => AssistantMessage {
                content: None,
                tool_calls: vec![tool_call("call-b", "b")],
                reasoning: None,
            },
            2 => AssistantMessage {
                content: Some("finished after two answers".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            _ => anyhow::bail!("unexpected model call {turn}"),
        };
        Ok((reply, None))
    }
}

/// Mock model that records its own name on every call, so a test can prove
/// which model served which turn (runtime `/model` switch).
struct NamedRecordingModel {
    name: String,
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Model for NamedRecordingModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(self.name.clone());
        Ok((
            AssistantMessage {
                content: Some(format!("from {}", self.name)),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            None,
        ))
    }
}

struct BlockOnCallModel {
    replies: VecDeque<AssistantMessage>,
    call: usize,
    block: usize,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Model for BlockOnCallModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.call += 1;
        if self.call == self.block {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok((
            self.replies.pop_front().expect("unexpected model call"),
            None,
        ))
    }
}

#[async_trait]
impl Model for ScriptedAssistantModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        Ok((
            self.replies.pop_front().expect("unexpected model call"),
            None,
        ))
    }
}

/// Scripted model for the recoverable-failure tests: the first call can be
/// blocked (so a test can queue commands mid-call) and fail, later calls
/// succeed. Never streams deltas, so a successful turn projects a plain
/// `AssistantText` event.
struct RecoveringModel {
    replies: VecDeque<anyhow::Result<AssistantMessage>>,
    block_first: bool,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Model for RecoveringModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        let reply = self.replies.pop_front().expect("unexpected model call");
        if self.block_first {
            self.block_first = false;
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok((reply?, None))
    }
}

#[tokio::test]
async fn request_user_input_waits_answers_and_resumes_same_turn() {
    let temp = tempfile::tempdir().unwrap();
    let saw_result = Arc::new(Mutex::new(false));
    let agent = Agent::new(
        Box::new(InputRecordingModel {
            calls: 0,
            saw_result: saw_result.clone(),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "input".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let (_, mut events, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    loop {
        status.changed().await.unwrap();
        if matches!(&*status.borrow(), SessionStatus::WaitingInput(_)) {
            break;
        }
    }
    loop {
        if matches!(events.recv().await.unwrap(), AgentEvent::ToolCall { name, .. } if name == "request_user_input")
        {
            break;
        }
    }
    assert!(matches!(
        handle.submit_prompt_with_call_id(Some("call-input".into()), "Ada".into()),
        PromptSubmission::Answered
    ));
    assert_eq!(
        handle.submit_prompt("duplicate".into()),
        PromptSubmission::Conflict
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if matches!(&*status.borrow(), SessionStatus::Idle) {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "status={:?} events={:?}",
            *status.borrow(),
            handle.snapshot()
        )
    });
    assert!(*saw_result.lock().unwrap());
    let entries = SessionStore::Jsonl
        .load(temp.path(), "input")
        .await
        .unwrap()
        .entries;
    assert_eq!(tool_entries(&entries).len(), 1);
    match tool_entries(&entries)[0] {
        Message::Tool {
            call_id, content, ..
        } => {
            assert_eq!(call_id, "call-input");
            // The whole result, byte for byte: a one-question ask must keep the
            // exact `{"answers":[{"id","value"}]}` shape it always had.
            assert_eq!(content, r#"{"answers":[{"id":"name","value":"Ada"}]}"#);
        }
        _ => unreachable!(),
    }
    assert!(!entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message { message: Message::User { content, .. } } if content == "Ada"
    )));
    drop(task);
}

/// A tool that asks the human ONE option question mid-call, exactly as the
/// ACP tool does, and records the id it got back.
struct AskTool {
    handle: Option<SessionHandle>,
    answer: Arc<Mutex<Option<Option<String>>>>,
}

#[async_trait]
impl Tool for AskTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ask_tool".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        let handle = self.handle.as_ref().expect("the runner binds a handle");
        let request = UserInputRequest {
            call_id: "tool-ask".into(),
            questions: vec![UserQuestion {
                id: "permission".into(),
                prompt: "Allow the tool to run?".into(),
                options: vec![
                    UserOption {
                        id: "allow".into(),
                        label: "Allow".into(),
                        description: None,
                    },
                    UserOption {
                        id: "deny".into(),
                        label: "Deny".into(),
                        description: Some("reject_once".into()),
                    },
                ],
                free_text: false,
            }],
        };
        // No frontend must mean `Err` (the tool then applies its own policy),
        // never a parked turn.
        let answer = match handle.ask_user(request) {
            Ok(answer) => answer.await.ok().flatten(),
            Err(_) => None,
        };
        *self.answer.lock().unwrap() = Some(answer.clone());
        Ok(ToolOutput::text(format!("answer: {answer:?}")))
    }
    fn set_session_handle(&mut self, _session_id: &str, handle: SessionHandle) {
        self.handle = Some(handle);
    }
}

/// The next `WaitingInput` request, or a failure naming the status actually
/// observed (a parked turn that never reaches `WaitingInput` fails here).
async fn wait_for_question(status: &mut watch::Receiver<SessionStatus>) -> UserInputRequest {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let SessionStatus::WaitingInput(request) = &*status.borrow() {
                return request.clone();
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no question surfaced; status={:?}", *status.borrow()))
}

/// Wait for the committed tool result event of `call_id`. The durable row is
/// already written when it is emitted, so the store can be read right after.
async fn wait_for_tool_result(events: &mut broadcast::Receiver<AgentEvent>, call_id: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let AgentEvent::ToolResult {
                call_id: Some(id), ..
            } = events.recv().await.expect("the session emits events")
                && id == call_id
            {
                return;
            }
        }
    })
    .await
    .expect("the tool result must be emitted")
}

fn ask_tool_agent(answer: Arc<Mutex<Option<Option<String>>>>) -> Agent {
    Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "call-ask".into(),
                        name: "ask_tool".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
            ]),
        }),
        vec![Box::new(AskTool {
            handle: None,
            answer,
        })],
    )
}

/// A tool's mid-call question parks the turn through the SAME frontend as
/// `request_user_input`, and the tool gets the chosen option id back.
#[tokio::test]
async fn a_tool_question_parks_the_turn_and_returns_the_chosen_option_id() {
    let temp = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(None));
    let (runner, handle) = SessionRunner::new(
        ask_tool_agent(answer.clone()),
        SessionStore::Jsonl,
        temp.path().into(),
        "tool-ask".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let (_, mut events, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));

    let request = wait_for_question(&mut status).await;
    assert_eq!(request.call_id, "tool-ask");
    assert_eq!(request.questions[0].prompt, "Allow the tool to run?");
    assert_eq!(
        request.questions[0]
            .options
            .iter()
            .map(|option| option.id.as_str())
            .collect::<Vec<_>>(),
        vec!["allow", "deny"]
    );
    // An id the question does not offer is refused and leaves it answerable.
    assert!(matches!(
        handle.submit_prompt_with_call_id(Some("tool-ask".into()), "bogus".into()),
        PromptSubmission::Invalid(_)
    ));
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("tool-ask".into()), "deny".into()),
        PromptSubmission::Answered
    );

    wait_for_tool_result(&mut events, "call-ask").await;
    drop(task);
    assert_eq!(*answer.lock().unwrap(), Some(Some("deny".to_owned())));
    let entries = SessionStore::Jsonl
        .load(temp.path(), "tool-ask")
        .await
        .unwrap()
        .entries;
    let result = tool_entries(&entries)
        .into_iter()
        .find_map(|message| match message {
            Message::Tool {
                call_id, content, ..
            } if call_id == "call-ask" => Some(content.clone()),
            _ => None,
        })
        .expect("the tool result is committed");
    assert_eq!(result, r#"answer: Some("deny")"#);
}

/// Without a frontend a tool's ask is refused outright: no `WaitingInput`, no
/// parked turn — the tool applies its own policy on the next line.
#[tokio::test]
async fn a_tool_question_without_a_frontend_is_refused_instead_of_parking() {
    let temp = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(None));
    let (runner, handle) = SessionRunner::new(
        ask_tool_agent(answer.clone()),
        SessionStore::Jsonl,
        temp.path().into(),
        "tool-ask-child".into(),
        IdlePolicy::WaitForInput,
    );
    // A delegate/btw/fork child: no `with_user_input_allowed`.
    let (_, mut events, _status) = handle.attach();
    let task = runner.start(Some("start".into()));
    wait_for_tool_result(&mut events, "call-ask").await;
    drop(task);
    assert_eq!(*answer.lock().unwrap(), Some(None));
    let entries = SessionStore::Jsonl
        .load(temp.path(), "tool-ask-child")
        .await
        .unwrap()
        .entries;
    assert!(
        tool_entries(&entries).iter().any(|message| matches!(
            message,
            Message::Tool { call_id, content, .. }
                if call_id == "call-ask" && content == "answer: None"
        )),
        "the tool ran without asking"
    );
}

/// A tool that asks THREE questions: two at once (the shape that used to be
/// told `Ok` twice because `ask_user` only enqueued) and one after the first
/// was answered (the slot must be free again by then).
struct DoubleAskTool {
    handle: Option<SessionHandle>,
    /// Whether the second, concurrent ask was refused `Busy` (the honest
    /// answer) and the later one was admitted.
    second_busy: Arc<Mutex<Option<bool>>>,
    third_ok: Arc<Mutex<Option<bool>>>,
}

#[async_trait]
impl Tool for DoubleAskTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "double_ask".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        let handle = self.handle.as_ref().expect("the runner binds a handle");
        let request = |call_id: &str| UserInputRequest {
            call_id: call_id.into(),
            questions: vec![UserQuestion {
                id: "permission".into(),
                prompt: "Allow the tool to run?".into(),
                options: vec![UserOption {
                    id: "allow".into(),
                    label: "Allow".into(),
                    description: None,
                }],
                free_text: false,
            }],
        };
        let first = handle.ask_user(request("tool-ask-1"));
        let second = handle.ask_user(request("tool-ask-2"));
        *self.second_busy.lock().unwrap() = Some(matches!(second, Err(AskRefusal::Busy)));
        let first_answer = match first {
            Ok(answer) => answer.await.ok().flatten(),
            Err(_) => None,
        };
        // The slot is free again once the first question was answered, so this
        // ask must be admitted (and its answer delivered).
        let third = handle.ask_user(request("tool-ask-3"));
        *self.third_ok.lock().unwrap() = Some(third.is_ok());
        let third_answer = match third {
            Ok(answer) => answer.await.ok().flatten(),
            Err(_) => None,
        };
        Ok(ToolOutput::text(format!(
            "first {first_answer:?} third {third_answer:?}"
        )))
    }
    fn set_session_handle(&mut self, _session_id: &str, handle: SessionHandle) {
        self.handle = Some(handle);
    }
}

/// The session's mid-call ask slot is reserved at `ask_user` time, not when the
/// runner publishes the question: of two concurrent generic callers exactly one
/// is admitted, the other is refused `Busy` deterministically — and the slot is
/// free again once the admitted ask was answered.
#[tokio::test]
async fn a_second_mid_call_ask_is_refused_while_the_first_is_still_queued() {
    let temp = tempfile::tempdir().unwrap();
    let second_busy = Arc::new(Mutex::new(None));
    let third_ok = Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "call-double".into(),
                        name: "double_ask".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
            ]),
        }),
        vec![Box::new(DoubleAskTool {
            handle: None,
            second_busy: second_busy.clone(),
            third_ok: third_ok.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "double-ask".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let (_, mut events, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));

    let request = wait_for_question(&mut status).await;
    assert_eq!(
        request.call_id, "tool-ask-1",
        "the admitted ask is the one published"
    );
    assert_eq!(
        handle.submit_prompt_with_call_id(Some(request.call_id.clone()), "allow".into()),
        PromptSubmission::Answered
    );

    // The later ask is surfaced only after the first was answered. Wait for
    // THAT question (the status may still hold the previous one for a moment).
    let later = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let SessionStatus::WaitingInput(request) = &*status.borrow()
                && request.call_id == "tool-ask-3"
            {
                return request.clone();
            }
            status.changed().await.expect("the runner keeps its status");
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the second ask was not surfaced; status={:?}",
            *status.borrow()
        )
    });
    assert_eq!(
        handle.submit_prompt_with_call_id(Some(later.call_id.clone()), "allow".into()),
        PromptSubmission::Answered
    );
    wait_for_tool_result(&mut events, "call-double").await;

    assert_eq!(
        *second_busy.lock().unwrap(),
        Some(true),
        "two concurrent callers must never both be told the slot is theirs"
    );
    assert_eq!(
        *third_ok.lock().unwrap(),
        Some(true),
        "the slot must be released once the admitted question was answered"
    );
    drop(task);
    let entries = SessionStore::Jsonl
        .load(temp.path(), "double-ask")
        .await
        .unwrap()
        .entries;
    assert!(
        entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Message {
                message: Message::Tool { call_id, content, .. }
            } if call_id == "call-double"
                && content == "first Some(\"allow\") third Some(\"allow\")"
        )),
        "both admitted asks received their answer"
    );
}

/// `NoFrontend` is the ONE refusal that licenses a caller's own policy, so a
/// dead handle must be `Closed` instead: nothing may apply a fallback on
/// behalf of a session that is gone.
#[test]
fn a_closed_handle_refuses_as_closed_before_it_calls_itself_frontendless() {
    let (handle, _emitter, commands) = session_test_channel();
    drop(commands);
    let refusal = match handle.ask_user(UserInputRequest {
        call_id: "ask-closed".into(),
        questions: vec![UserQuestion {
            id: "permission".into(),
            prompt: "Allow the tool to run?".into(),
            options: vec![UserOption {
                id: "allow".into(),
                label: "Allow".into(),
                description: None,
            }],
            free_text: false,
        }],
    }) {
        Ok(_) => panic!("a dead handle must refuse the ask"),
        Err(refusal) => refusal,
    };
    assert_eq!(refusal, AskRefusal::Closed);
}

/// End-to-end blocking path with options: a blank answer is rejected while the
/// turn stays parked, and the accepted option reaches the model as
/// `Selected option: {id} ({label})` inside the tool result. (`request_user_input`
/// options are suggestions, so any other non-empty text is a text answer — the
/// strict, id-only question is the tool-ask one covered separately.)
#[tokio::test]
async fn blocking_option_question_answer_reaches_the_model_with_id_and_label() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "call-opt".into(),
                        name: "request_user_input".into(),
                        arguments: r#"{"questions":[{"id":"perm","prompt":"Allow?","options":[{"id":"allow-once","label":"允许一次"},{"id":"deny","label":"拒绝","description":"仅此一次"}]}]}"#.into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("decided".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
            ]),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "option-input".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let (_, _events, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    let waiting = wait_for_status(&mut status, |status| {
        matches!(status, SessionStatus::WaitingInput(_))
    })
    .await;
    match waiting {
        SessionStatus::WaitingInput(request) => {
            assert_eq!(request.call_id, "call-opt");
            assert_eq!(request.questions[0].options.len(), 2);
        }
        other => panic!("expected WaitingInput, got {other:?}"),
    }
    assert!(matches!(
        handle.submit_prompt_with_call_id(Some("call-opt".into()), "  ".into()),
        PromptSubmission::Invalid(error) if error.contains("allow-once") && error.contains("deny")
    ));
    assert!(
        matches!(&*status.borrow(), SessionStatus::WaitingInput(request) if request.call_id == "call-opt"),
        "a rejected answer leaves the turn parked: {:?}",
        *status.borrow()
    );
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-opt".into()), "deny".into()),
        PromptSubmission::Answered
    );
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "decided"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "option-input")
        .await
        .unwrap()
        .entries;
    match tool_entries(&entries)[0] {
        Message::Tool {
            call_id, content, ..
        } => {
            assert_eq!(
                call_id, "call-opt",
                "the answered call's own result, byte for byte"
            );
            assert_eq!(
                content, r#"{"answers":[{"id":"perm","value":"Selected option: deny (拒绝)"}]}"#,
                "the model-facing answer carries the id and its label"
            );
        }
        other => panic!("expected the tool result, got {other:?}"),
    }
    drop(task);
}

/// End-to-end free-text answer past a `request_user_input` question's options:
/// the human's own words reach the parked tool call as the answer value with NO
/// option id, which is exactly what the tool would have received if the question
/// had offered no options at all.
#[tokio::test]
async fn free_text_answer_to_an_option_question_reaches_the_tool_call() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "call-suggest".into(),
                        name: "request_user_input".into(),
                        arguments: r#"{"questions":[{"id":"region","prompt":"部署区域？","options":[{"id":"cn-east","label":"华东"},{"id":"cn-north","label":"华北"}]}]}"#.into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("deployed".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
            ]),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "free-text-input".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let (_, _events, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    let waiting = wait_for_status(&mut status, |status| {
        matches!(status, SessionStatus::WaitingInput(_))
    })
    .await;
    match waiting {
        SessionStatus::WaitingInput(request) => {
            assert_eq!(request.call_id, "call-suggest");
            assert_eq!(request.questions[0].options.len(), 2);
            assert!(
                request.questions[0].free_text,
                "request_user_input options are suggestions, so the panel may take text"
            );
        }
        other => panic!("expected WaitingInput, got {other:?}"),
    }
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-suggest".into()), " 就用华南 ".into()),
        PromptSubmission::Answered
    );
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "deployed"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "free-text-input")
        .await
        .unwrap()
        .entries;
    match tool_entries(&entries)[0] {
        Message::Tool {
            call_id, content, ..
        } => {
            assert_eq!(
                call_id, "call-suggest",
                "the answered call's own result, byte for byte"
            );
            assert_eq!(
                content, r#"{"answers":[{"id":"region","value":"就用华南"}]}"#,
                "the trimmed text is the answer and no option id is attached"
            );
        }
        other => panic!("expected the tool result, got {other:?}"),
    }
    drop(task);
}

/// A blocking call may ask SEVERAL questions, and its answer set must cover
/// every one of them exactly once: a partial set, an unknown id, a repeated id
/// and the single-text entrance all leave the request answerable, while the
/// complete set answers it with the answers in the ASKING order — so the tool
/// result pairs each value with its question.
#[tokio::test]
async fn multi_question_request_is_answered_all_at_once_or_not_at_all() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "call-multi".into(),
                        name: "request_user_input".into(),
                        arguments: r#"{"questions":[{"id":"region","prompt":"部署区域？"},{"id":"note","prompt":"还有什么？"}]}"#.into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("deployed".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
            ]),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "multi-input".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let (_, _events, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    let request = wait_for_question(&mut status).await;
    assert_eq!(request.call_id, "call-multi");
    assert_eq!(request.questions.len(), 2);
    assert_eq!(request.questions[0].id, "region");
    assert_eq!(request.questions[1].id, "note");

    // A partial answer set names what is still missing.
    assert!(matches!(
        handle.submit_answers(
            "call-multi".into(),
            vec![("region".to_owned(), "华东".to_owned())]
        ),
        PromptSubmission::Invalid(error) if error.contains("note")
    ));
    // An id that is not a question of this request is refused, never dropped.
    assert!(matches!(
        handle.submit_answers(
            "call-multi".into(),
            vec![
                ("region".to_owned(), "华东".to_owned()),
                ("note".to_owned(), "没有".to_owned()),
                ("extra".to_owned(), "x".to_owned()),
            ]
        ),
        PromptSubmission::Invalid(error) if error.contains("extra")
    ));
    // Two answers for one question are two answers too many.
    assert!(matches!(
        handle.submit_answers(
            "call-multi".into(),
            vec![
                ("region".to_owned(), "华东".to_owned()),
                ("region".to_owned(), "华南".to_owned()),
                ("note".to_owned(), "没有".to_owned()),
            ]
        ),
        PromptSubmission::Invalid(error) if error.contains("more than once")
    ));
    // The single-text entrance (TUI composer / old client) cannot answer a
    // batch: it says so instead of answering the first question behind the
    // human's back.
    assert!(matches!(
        handle.submit_prompt_with_call_id(Some("call-multi".into()), "华东".into()),
        PromptSubmission::Invalid(error)
            if error.contains("2 questions") && error.contains("region")
    ));
    // An answer bound to a different request never touches this one.
    assert_eq!(
        handle.submit_answers(
            "call-other".into(),
            vec![
                ("region".to_owned(), "华东".to_owned()),
                ("note".to_owned(), "没有".to_owned()),
            ]
        ),
        PromptSubmission::Conflict
    );
    assert!(
        matches!(&*status.borrow(), SessionStatus::WaitingInput(request) if request.call_id == "call-multi"),
        "every refusal leaves the turn parked: {:?}",
        *status.borrow()
    );
    // The complete set — submitted in any order — answers every question.
    assert_eq!(
        handle.submit_answers(
            "call-multi".into(),
            vec![
                ("note".to_owned(), "没有".to_owned()),
                ("region".to_owned(), "华东".to_owned()),
            ]
        ),
        PromptSubmission::Answered
    );
    assert_eq!(
        handle.submit_answers(
            "call-multi".into(),
            vec![
                ("region".to_owned(), "华东".to_owned()),
                ("note".to_owned(), "没有".to_owned()),
            ]
        ),
        PromptSubmission::Conflict,
        "the first complete set claimed the request"
    );
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "deployed"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "multi-input")
        .await
        .unwrap()
        .entries;
    match tool_entries(&entries)[0] {
        Message::Tool {
            call_id, content, ..
        } => {
            assert_eq!(call_id, "call-multi");
            assert_eq!(
                content,
                r#"{"answers":[{"id":"region","value":"华东"},{"id":"note","value":"没有"}]}"#,
                "every answer, in the asking order"
            );
        }
        other => panic!("expected the tool result, got {other:?}"),
    }
    drop(task);
}

/// A batch answer error names its question in the PREFIX; the body quotes the
/// submitted text and the allowed option ids, so it can contain another
/// question's marker. Only the prefix may steer a frontend's retry: matching the
/// body would re-ask the wrong question and truncate a correct answer.
#[test]
fn an_invalid_answer_is_blamed_by_its_prefix_not_by_text_inside_the_message() {
    assert_eq!(
        crate::runner::invalid_question_id(
            r#"question window: answer "question region:" is not an option of this question; allowed ids: today, tomorrow"#
        ),
        Some("window"),
        "the marker quoted inside the message is not the blamed question"
    );
    assert_eq!(
        crate::runner::invalid_question_id("question perm: answer \"x\" is not an option"),
        Some("perm")
    );
    // Errors that blame no question stay `None`: a single-question answer error
    // (no prefix), the duplicate-id and coverage messages, and the batch-shape
    // error a single text gets.
    assert_eq!(
        crate::runner::invalid_question_id(
            "answer \"x\" is not an option of this question; allowed ids: a, b"
        ),
        None
    );
    assert_eq!(
        crate::runner::invalid_question_id("question \"region\" is answered more than once"),
        None
    );
    assert_eq!(
        crate::runner::invalid_question_id(
            "every question must be answered at once; still missing: note"
        ),
        None
    );
    assert_eq!(
        crate::runner::invalid_question_id(
            "this request has 2 questions; answer every one of them at once"
        ),
        None
    );
}

/// Once a request is claimed, ANY later submission for the same call id — the
/// structured set again, or the old single-text shape — is a lost race and must
/// report `Conflict` (409). Judging the old shape first would answer `Invalid`
/// (400) and blame the client's body for a race it actually lost.
#[test]
fn a_claimed_multi_question_request_conflicts_before_judging_the_body() {
    let (handle, emitter, _commands) = crate::runner::session_test_channel();
    emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
        call_id: "call-claimed".into(),
        questions: vec![
            UserQuestion {
                id: "region".into(),
                prompt: "部署区域？".into(),
                options: Vec::new(),
                free_text: true,
            },
            UserQuestion {
                id: "note".into(),
                prompt: "还有什么？".into(),
                options: Vec::new(),
                free_text: true,
            },
        ],
    }));
    let full = vec![
        ("region".to_owned(), "华东".to_owned()),
        ("note".to_owned(), "没有".to_owned()),
    ];
    assert_eq!(
        handle.submit_answers("call-claimed".into(), full.clone()),
        PromptSubmission::Answered
    );
    // The same id with one plain text: a batch cannot be answered by text, but
    // the request is already taken, so the honest answer is the lost race.
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-claimed".into()), "华东".into()),
        PromptSubmission::Conflict
    );
    // …and the structured entrance agrees.
    assert_eq!(
        handle.submit_answers("call-claimed".into(), full),
        PromptSubmission::Conflict
    );
}

/// A strict question may carry fixed options. Only an exact option id is
/// accepted, the rejection names the allowed ids, and the model-facing answer
/// carries both the id and its label so no mapping has to be remembered.
#[test]
fn option_answer_accepts_only_listed_ids_and_keeps_id_and_label() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
        call_id: "call-perm".into(),
        questions: vec![option_question()],
    }));
    // A label, a translated name and a padded id are all NOT ids: an option id
    // is an identity the asking tool sends back verbatim, so `" allow-once "`
    // is a different id from `"allow-once"` (`" x "` vs `"x"` may both be
    // offered). Never trim, case-fold, or otherwise guess.
    for submitted in ["allow", "允许一次", " allow-once ", "ALLOW-ONCE"] {
        match handle.submit_prompt_with_call_id(Some("call-perm".into()), submitted.into()) {
            PromptSubmission::Invalid(error) => assert!(
                error.contains("allow-once") && error.contains("deny"),
                "{error}"
            ),
            other => panic!("accepted {submitted:?}: {other:?}"),
        }
    }
    // A rejected answer never claims the question.
    assert!(commands.try_recv().is_err());
    // The exact id is accepted and resolves to
    // `Selected option: {id} ({label})`.
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-perm".into()), "allow-once".into()),
        PromptSubmission::Answered
    );
    match commands.try_recv().unwrap() {
        SessionCommand::Answer {
            call_id,
            answers,
            option,
        } => {
            assert_eq!(call_id, "call-perm");
            assert_eq!(
                option.as_deref(),
                Some("allow-once"),
                "the accepted id is carried, not re-derived from the text"
            );
            assert_eq!(
                answers,
                vec![(
                    "perm".to_owned(),
                    "Selected option: allow-once (允许一次)".to_owned()
                )]
            );
        }
        _ => panic!("expected the structured answer command"),
    }
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-perm".into()), "deny".into()),
        PromptSubmission::Conflict
    );
}

/// The async path shares the same acceptance rule: the later user-shaped
/// message (:Notice) carries the id and the label.
#[test]
fn async_option_answer_uses_the_same_resolution() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    emitter.register_pending_question(UserInputRequest {
        call_id: "call-async-perm".into(),
        questions: vec![option_question()],
    });
    assert!(matches!(
        handle.submit_prompt_with_call_id(Some("call-async-perm".into()), "allow".into()),
        PromptSubmission::Invalid(error) if error.contains("allow-once, deny")
    ));
    assert_eq!(
        handle.pending_questions(),
        vec![UserInputRequest {
            call_id: "call-async-perm".into(),
            questions: vec![option_question()],
        }],
        "a rejected answer leaves the question answerable"
    );
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-async-perm".into()), "deny".into()),
        PromptSubmission::Answered
    );
    match commands.try_recv().unwrap() {
        SessionCommand::Answer {
            call_id,
            answers,
            option,
        } => {
            assert_eq!(call_id, "call-async-perm");
            assert_eq!(option.as_deref(), Some("deny"));
            assert_eq!(
                answers,
                vec![("perm".to_owned(), "Selected option: deny (拒绝)".to_owned())]
            );
        }
        _ => panic!("expected the structured answer command"),
    }
}

/// A free-text question has no id to protect, so its answer is accepted as its
/// trimmed text (layout dropped, nothing rewritten).
#[test]
fn free_text_answer_still_accepts_any_non_empty_text() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
        call_id: "call-text".into(),
        questions: vec![UserQuestion {
            id: "answer".into(),
            prompt: "Your name?".into(),
            options: Vec::new(),
            free_text: false,
        }],
    }));
    assert!(matches!(
        handle.submit_prompt_with_call_id(Some("call-text".into()), "  ".into()),
        PromptSubmission::Invalid(_)
    ));
    assert!(commands.try_recv().is_err());
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-text".into()), " Ada 你好 ".into()),
        PromptSubmission::Answered
    );
    match commands.try_recv().unwrap() {
        SessionCommand::Answer {
            call_id,
            answers,
            option,
        } => {
            assert_eq!(call_id, "call-text");
            assert_eq!(option, None, "a free-text question names no option");
            assert_eq!(answers, vec![("answer".to_owned(), "Ada 你好".to_owned())]);
        }
        _ => panic!("expected the structured answer command"),
    }
}

/// `free_text` is the producer's opt-in, never inferred from `options`: a
/// `request_user_input` question keeps its option ids as fast paths AND accepts
/// the human's own words, while a strict (ACP-shaped) question rejects anything
/// but an offered id with today's exact error.
#[test]
fn free_text_option_question_accepts_text_but_a_strict_one_does_not() {
    let (handle, emitter, mut commands) = crate::runner::session_test_channel();
    emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
        call_id: "call-suggest".into(),
        questions: vec![UserQuestion {
            free_text: true,
            ..option_question()
        }],
    }));
    // Free text is accepted as the trimmed plain text and names no option, so
    // the asking tool never receives a fabricated id.
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-suggest".into()), " 我要自定义方案 ".into()),
        PromptSubmission::Answered
    );
    match commands.try_recv().unwrap() {
        SessionCommand::Answer {
            call_id,
            answers,
            option,
        } => {
            assert_eq!(call_id, "call-suggest");
            assert_eq!(option, None, "a typed answer names no option");
            assert_eq!(
                answers,
                vec![("perm".to_owned(), "我要自定义方案".to_owned())]
            );
        }
        _ => panic!("expected the structured answer command"),
    }

    // An exact option id still answers as an option, flag or not.
    emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
        call_id: "call-suggest-2".into(),
        questions: vec![UserQuestion {
            free_text: true,
            ..option_question()
        }],
    }));
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-suggest-2".into()), "deny".into()),
        PromptSubmission::Answered
    );
    match commands.try_recv().unwrap() {
        SessionCommand::Answer {
            option, answers, ..
        } => {
            assert_eq!(option.as_deref(), Some("deny"));
            assert_eq!(
                answers,
                vec![("perm".to_owned(), "Selected option: deny (拒绝)".to_owned())]
            );
        }
        _ => panic!("expected the structured answer command"),
    }

    // A strict question is unchanged: not an option, not an answer — the very
    // same rejection (wording included) an options-only question gives today.
    emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
        call_id: "call-perm-strict".into(),
        questions: vec![option_question()],
    }));
    match handle.submit_prompt_with_call_id(Some("call-perm-strict".into()), "custom plan".into()) {
        PromptSubmission::Invalid(error) => assert_eq!(
            error,
            "answer \"custom plan\" is not an option of this question; \
             allowed ids: allow-once, deny"
        ),
        other => panic!("a strict question accepted free text: {other:?}"),
    }
    assert!(
        commands.try_recv().is_err(),
        "the strict question stays open"
    );
    // Nor does a blank answer become one: it keeps the allowed-ids rejection.
    emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
        call_id: "call-suggest-3".into(),
        questions: vec![UserQuestion {
            free_text: true,
            ..option_question()
        }],
    }));
    assert!(matches!(
        handle.submit_prompt_with_call_id(Some("call-suggest-3".into()), "  ".into()),
        PromptSubmission::Invalid(error) if error.contains("allowed ids: allow-once, deny")
    ));
    assert!(commands.try_recv().is_err());
}

/// A question with options serializes them; one without serializes exactly as
/// before (no empty `options` key), which is what the frontends and the
/// status payload rely on.
#[test]
fn user_question_serde_omits_empty_options() {
    let with_options = UserQuestion {
        id: "perm".into(),
        prompt: "Allow?".into(),
        options: vec![
            UserOption {
                id: "allow-once".into(),
                label: "允许一次".into(),
                description: Some("仅此一次".into()),
            },
            UserOption {
                id: "deny".into(),
                label: "拒绝".into(),
                description: None,
            },
        ],
        free_text: false,
    };
    assert_eq!(
        serde_json::to_value(&with_options).unwrap(),
        serde_json::json!({
            "id": "perm",
            "prompt": "Allow?",
            "options": [
                {"id": "allow-once", "label": "允许一次", "description": "仅此一次"},
                {"id": "deny", "label": "拒绝"}
            ]
        })
    );
    let plain = UserQuestion {
        id: "name".into(),
        prompt: "Your name?".into(),
        options: Vec::new(),
        free_text: false,
    };
    assert_eq!(
        serde_json::to_value(&plain).unwrap(),
        serde_json::json!({"id": "name", "prompt": "Your name?"})
    );
    // The flag itself is the only byte difference in a question that opts in,
    // so an old frontend that ignores it still sees the same options.
    let suggest = UserQuestion {
        free_text: true,
        ..option_question()
    };
    assert_eq!(
        serde_json::to_value(&suggest).unwrap(),
        serde_json::json!({
            "id": "perm",
            "prompt": "Allow?",
            "options": [
                {"id": "allow-once", "label": "允许一次", "description": "仅此一次"},
                {"id": "deny", "label": "拒绝"}
            ],
            "free_text": true
        })
    );
}

fn option_question() -> UserQuestion {
    UserQuestion {
        id: "perm".into(),
        prompt: "Allow?".into(),
        options: vec![
            UserOption {
                id: "allow-once".into(),
                label: "允许一次".into(),
                description: Some("仅此一次".into()),
            },
            UserOption {
                id: "deny".into(),
                label: "拒绝".into(),
                description: None,
            },
        ],
        free_text: false,
    }
}

/// A delegate/btw/fork session has no frontend that could answer a
/// `request_user_input` question, so the interception must fail that call
/// back to the model as an ordinary tool error and keep the SAME turn going
/// instead of parking the session in `WaitingInput` forever.
#[tokio::test]
async fn request_user_input_without_a_frontend_errors_and_never_waits() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "call-input".into(),
                        name: "request_user_input".into(),
                        arguments: r#"{"questions":[{"id":"name","prompt":"Your name?"}]}"#.into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("worked alone".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
            ]),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "input-without-frontend".into(),
        IdlePolicy::WaitForInput,
    );
    // Deliberately NOT `with_user_input_allowed()`: a subagent-like runner.
    let (_, _events, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    // The turn must continue on its own: the error result is the only thing
    // the model gets back, and it answers again without any human input. A
    // suspension would hang here (the wait helper times out and panics).
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "worked alone"),
    )
    .await;
    assert!(
        handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { is_error: true, content, call_id: Some(call_id), .. }
                if call_id == "call-input" && content == USER_INPUT_UNAVAILABLE
        )),
        "the question must come back as a plain tool error: {:?}",
        handle.snapshot()
    );
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert!(
        !matches!(&*status.borrow(), SessionStatus::WaitingInput(_)),
        "a session without a frontend must never enter WaitingInput: {:?}",
        *status.borrow()
    );
    // No WaitingInput claim was ever registered for that call id, so an
    // "answer" is rejected instead of being consumed by a parked turn.
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-input".into()), "Ada".into()),
        PromptSubmission::Conflict
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "input-without-frontend")
        .await
        .unwrap()
        .entries;
    let tools = tool_entries(&entries);
    assert_eq!(tools.len(), 1, "{tools:?}");
    match tools[0] {
        Message::Tool {
            call_id,
            content,
            is_error,
            synthetic,
            ..
        } => {
            assert_eq!(call_id, "call-input");
            assert_eq!(content, USER_INPUT_UNAVAILABLE);
            assert!(is_error);
            assert!(!synthetic);
        }
        other => panic!("expected the tool error result, got {other:?}"),
    }
    assert!(
        entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Message { message: Message::Assistant(reply) }
                if reply.content.as_deref() == Some("worked alone")
        )),
        "the same turn must reach its final answer: {entries:?}"
    );
    drop(task);
}

#[tokio::test]
async fn web_attach_bridges_active_stream_prefix_once() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(PrefixSuffixModel {
            entered: entered.clone(),
            release: release.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-stream-prefix".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("start".into()));
    entered.notified().await;

    // The model emitted ordinary reasoning/content deltas and is blocked
    // before completion. Attach at that exact operation cut.
    let attach = tokio::time::timeout(std::time::Duration::from_secs(1), handle.web_attach())
        .await
        .expect("attach is serviced while the stream is active")
        .expect("runner attached");
    assert!(attach.entries.iter().any(|entry| matches!(entry,
        SessionEntry::Message { message: Message::User { content, .. } } if content == "start")));
    let replay: Vec<_> = attach
        .replay
        .iter()
        .map(|item| item.event.clone())
        .collect();
    assert_eq!(
        replay
            .iter()
            .filter(|event| matches!(event,
        AgentEvent::ReasoningDelta(text) if text == "reason-prefix"))
            .count(),
        1
    );
    assert_eq!(
        replay
            .iter()
            .filter(|event| matches!(event,
        AgentEvent::AssistantDelta(text) if text == "content-prefix"))
            .count(),
        1
    );
    assert!(
        !replay
            .iter()
            .any(|event| matches!(event, AgentEvent::AssistantText(_)))
    );

    let mut live = attach.live;
    release.notify_one();
    let mut streamed = String::new();
    let mut reasoning = String::new();
    let mut assistant_text = 0;
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), live.recv())
            .await
            .expect("stream completes")
            .expect("live event");
        match event {
            AgentEvent::AssistantDelta(text) => streamed.push_str(&text),
            AgentEvent::ReasoningDelta(text) => reasoning.push_str(&text),
            AgentEvent::AssistantText(_) => assistant_text += 1,
            _ => {}
        }
        if streamed == "content-suffix" && reasoning == "reason-suffix" {
            break;
        }
    }
    // The bridge owns the prefix; completing a streamed turn never appends a
    // second full AssistantText projection.
    assert_eq!(assistant_text, 0);
    assert_eq!(streamed, "content-suffix");
    assert_eq!(reasoning, "reason-suffix");
    // A later attach owns the completed assistant entry, not the old stream
    // deltas or a stale transient usage projection.
    let completed = handle.web_attach().await.expect("completed attach");
    assert!(completed.entries.iter().any(|entry| matches!(entry,
        SessionEntry::Message { message: Message::Assistant(AssistantMessage { content: Some(text), .. }) }
            if text == "content-prefixcontent-suffix")));
    assert!(!completed.replay.iter().any(|item| matches!(
        item.event,
        AgentEvent::AssistantDelta(_) | AgentEvent::ReasoningDelta(_) | AgentEvent::Usage { .. }
    )));
    drop(task);
}

#[tokio::test]
async fn web_attach_while_waiting_input_returns_before_answer() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(InputRecordingModel {
            calls: 0,
            saw_result: Arc::new(Mutex::new(false)),
        }),
        vec![Box::new(crate::tools::user_input::RequestUserInput)],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-input".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let task = runner.start(Some("start".into()));
    let mut status = handle.status();
    loop {
        status.changed().await.unwrap();
        if matches!(&*status.borrow(), SessionStatus::WaitingInput(_)) {
            break;
        }
    }
    let attach = tokio::time::timeout(std::time::Duration::from_secs(1), handle.web_attach())
        .await
        .expect("WebAttach must not wait for an answer")
        .expect("runner attached");
    assert!(matches!(attach.status, SessionStatus::WaitingInput(_)));
    assert!(attach.entries.iter().any(|entry| matches!(entry, SessionEntry::Message { message: Message::User { content, .. } } if content == "start")));
    assert!(matches!(
        handle.submit_prompt_with_call_id(Some("call-input".into()), "Ada".into()),
        PromptSubmission::Answered
    ));
    drop(task);
}

#[tokio::test]
async fn request_user_input_twice_rejects_stale_first_call_id() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new(
        Box::new(TwoWaitModel { calls }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "two-waits".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let task = runner.start(Some("start".into()));
    let mut status = handle.status();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if matches!(&*status.borrow(), SessionStatus::WaitingInput(request) if request.call_id == "call-a") {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-a".into()), "answer-a".into()),
        PromptSubmission::Answered
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if matches!(&*status.borrow(), SessionStatus::WaitingInput(request) if request.call_id == "call-b") {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-a".into()), "stale-answer".into()),
        PromptSubmission::Conflict
    );
    assert!(matches!(
        &*status.borrow(),
        SessionStatus::WaitingInput(request) if request.call_id == "call-b"
    ));
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-b".into()), "answer-b".into()),
        PromptSubmission::Answered
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if matches!(&*status.borrow(), SessionStatus::Idle) {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let entries = SessionStore::Jsonl
        .load(temp.path(), "two-waits")
        .await
        .unwrap()
        .entries;
    let results: Vec<&Message> = entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message {
                message:
                    message @ Message::Tool {
                        name,
                        synthetic: false,
                        ..
                    },
            } if name == "request_user_input" => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    for (message, (call_id, answer_id, answer_value)) in results
        .iter()
        .zip([("call-a", "a", "answer-a"), ("call-b", "b", "answer-b")])
    {
        let Message::Tool {
            call_id: actual_call_id,
            content,
            ..
        } = message
        else {
            unreachable!()
        };
        assert_eq!(actual_call_id, call_id);
        let value: Value = serde_json::from_str(content).unwrap();
        assert_eq!(value["answers"][0]["id"], answer_id);
        assert_eq!(value["answers"][0]["value"], answer_value);
    }
    assert!(!entries.iter().any(|entry| match entry {
        SessionEntry::Message {
            message: Message::User { content, .. },
        }
        | SessionEntry::Message {
            message: Message::Tool { content, .. },
        } => content.contains("stale-answer"),
        _ => false,
    }));
    drop(task);
}

#[tokio::test]
async fn request_user_input_answer_claim_wins_then_cancel_commits_once() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(InputRecordingModel {
            calls: 0,
            saw_result: Arc::new(Mutex::new(false)),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "answer-first".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let task = runner.start(Some("start".into()));
    let mut status = handle.status();
    loop {
        if matches!(&*status.borrow(), SessionStatus::WaitingInput(_)) {
            break;
        }
        status.changed().await.unwrap();
    }
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-input".into()), "Ada".into()),
        PromptSubmission::Answered
    );
    handle.cancel();
    loop {
        if matches!(&*status.borrow(), SessionStatus::Idle) {
            break;
        }
        status.changed().await.unwrap();
    }
    let entries = SessionStore::Jsonl
        .load(temp.path(), "answer-first")
        .await
        .unwrap()
        .entries;
    assert_eq!(tool_entries(&entries).iter().filter(|message| matches!(message, Message::Tool { content, .. } if content.contains("Ada"))).count(), 1);
    drop(task);
}

#[tokio::test]
async fn request_user_input_cancel_claim_wins_then_answer_conflicts() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(InputRecordingModel {
            calls: 0,
            saw_result: Arc::new(Mutex::new(false)),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "cancel-first".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let task = runner.start(Some("start".into()));
    let mut status = handle.status();
    loop {
        if matches!(&*status.borrow(), SessionStatus::WaitingInput(_)) {
            break;
        }
        status.changed().await.unwrap();
    }
    handle.cancel();
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-input".into()), "late".into()),
        PromptSubmission::Conflict
    );
    loop {
        if matches!(&*status.borrow(), SessionStatus::Idle) {
            break;
        }
        status.changed().await.unwrap();
    }
    let entries = SessionStore::Jsonl
        .load(temp.path(), "cancel-first")
        .await
        .unwrap()
        .entries;
    assert!(tool_entries(&entries).iter().all(
        |message| !matches!(message, Message::Tool { content, .. } if content.contains("late"))
    ));
    drop(task);
}

#[tokio::test]
async fn request_user_input_cancel_discards_goal_continue_until_fresh_continue() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(GoalInputModel {
            calls: calls.clone(),
            entered: entered.clone(),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "input-cancel-goal".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(None);
    wait_for_status(&mut status, |status| {
        matches!(status, SessionStatus::WaitingInput(_))
    })
    .await;
    // This is a second Continue buffered behind an already-armed Goal turn.
    handle.continue_goal(None);
    handle.cancel();
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("goal-input".into()), "late".into()),
        PromptSubmission::Conflict
    );
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    handle.prompt("human after cancel");
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("human prompt did not start its provider call");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "cancelled Continue must not re-arm before human work"
    );
    handle.cancel();
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    handle.continue_goal(None);
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("fresh Continue did not re-arm");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    handle.cancel();
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .expect("runner did not stop")
        .unwrap();
}

#[tokio::test]
async fn request_user_input_channel_close_exits_without_answer() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(InputRecordingModel {
            calls: 0,
            saw_result: Arc::new(Mutex::new(false)),
        }),
        vec![Box::new(crate::tools::user_input::RequestUserInput)],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "close-input".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let task = runner.start(Some("start".into()));
    let mut status = handle.status();
    loop {
        if matches!(&*status.borrow(), SessionStatus::WaitingInput(_)) {
            break;
        }
        status.changed().await.unwrap();
    }
    drop(handle);
    task.join().await.unwrap();
    let entries = SessionStore::Jsonl
        .load(temp.path(), "close-input")
        .await
        .unwrap()
        .entries;
    assert!(tool_entries(&entries).is_empty());
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Asynchronous `request_user_input` (`async: true`)
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// The pinned receipt text an asynchronous call returns immediately (the
/// production string is intentionally not shared with this assertion).
fn async_receipt(call_id: &str) -> String {
    format!(
        "question {call_id} asked; you may continue. The answer will arrive later as a user \
         message with the original question."
    )
}

/// The pinned user-shaped Notice one accepted answer commits.
fn answer_notice(call_id: &str, prompt: &str, answer: &str) -> String {
    format!("[question {call_id}]\nQuestion: {prompt}\n[answer]\n{answer}")
}

fn async_question_call(call_id: &str, question_id: &str, prompt: &str) -> AssistantMessage {
    AssistantMessage {
        content: None,
        tool_calls: vec![ToolCall {
            id: call_id.into(),
            name: "request_user_input".into(),
            arguments: format!(
                r#"{{"async":true,"questions":[{{"id":"{question_id}","prompt":"{prompt}"}}]}}"#
            ),
        }],
        reasoning: None,
    }
}

fn blocking_tool_call(call_id: &str, name: &str) -> AssistantMessage {
    AssistantMessage {
        content: None,
        tool_calls: vec![ToolCall {
            id: call_id.into(),
            name: name.into(),
            arguments: "{}".into(),
        }],
        reasoning: None,
    }
}

fn notice_texts(entries: &[SessionEntry]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Notice { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// Records every provider request context and serves the scripted replies;
/// afterwards it answers `final_answer` forever, so a test never depends on
/// how many turns the human's answers open.
struct AsyncQuestionModel {
    replies: VecDeque<AssistantMessage>,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    final_answer: &'static str,
}

#[async_trait]
impl Model for AsyncQuestionModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(messages.to_vec());
        let reply = self
            .replies
            .pop_front()
            .unwrap_or_else(|| assistant_reply(self.final_answer));
        Ok((reply, None))
    }
}

/// The async call returns a receipt at once: no `WaitingInput`, no durable
/// pending entry, and the same turn goes on to its final answer.
#[tokio::test]
async fn async_request_user_input_receipts_and_keeps_the_turn_going() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(AsyncQuestionModel {
            replies: VecDeque::from(vec![async_question_call(
                "call-async",
                "name",
                "Your name?",
            )]),
            calls: calls.clone(),
            final_answer: "continued without waiting",
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "async-input".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let mut status = handle.status();
    let task = runner.start(Some("start".into()));
    wait_for_log_event(&handle, |event| {
        matches!(event, AgentEvent::AssistantText(text) if text == "continued without waiting")
    })
    .await;
    assert!(
        handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { is_error: false, content, call_id: Some(call_id), .. }
                if call_id == "call-async" && content == &async_receipt("call-async")
        )),
        "the async call must return its receipt: {:?}",
        handle.snapshot()
    );
    assert!(
        !matches!(&*status.borrow(), SessionStatus::WaitingInput(_)),
        "an async question never parks the turn: {:?}",
        *status.borrow()
    );
    assert_eq!(
        handle.pending_questions(),
        vec![UserInputRequest {
            call_id: "call-async".into(),
            questions: vec![UserQuestion {
                id: "name".into(),
                prompt: "Your name?".into(),
                options: Vec::new(),
                // `request_user_input` always lets the human answer in their
                // own words — options or not.
                free_text: true,
            }],
        }]
    );
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "async-input")
        .await
        .unwrap()
        .entries;
    assert_eq!(
        tool_entries(&entries).len(),
        1,
        "only the receipt is durable: {entries:?}"
    );
    assert!(
        notice_texts(&entries).is_empty(),
        "an unanswered question is pure memory: {entries:?}"
    );
    drop(task);
}

/// Answering while the turn runs: the Notice is committed at the batch safe
/// point, so THIS turn's next provider request already carries it, exactly
/// once.
#[tokio::test]
async fn async_answer_while_the_turn_runs_lands_in_the_next_request() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(AsyncQuestionModel {
            replies: VecDeque::from(vec![
                async_question_call("call-async", "name", "Your name?"),
                blocking_tool_call("call-block", "blocker"),
            ]),
            calls: calls.clone(),
            final_answer: "done after the answer",
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(BlockingNoopTool {
                entered: entered.clone(),
                release: release.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "async-running".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let mut status = handle.status();
    let task = runner.start(Some("start".into()));
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("the blocking tool must run");
    // The turn is in flight (its tool batch is executing) when the answer
    // arrives, so this is the running-session path, not an idle new turn.
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-async".into()), "Ada".into()),
        PromptSubmission::Answered
    );
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-async".into()), "Ada".into()),
        PromptSubmission::Conflict
    );
    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "done after the answer"),
    )
    .await;
    let notice = answer_notice("call-async", "Your name?", "Ada");
    // Snapshot the captured requests before awaiting again: no MutexGuard may
    // be held across an await point.
    let captured = calls.lock().unwrap().clone();
    assert_eq!(
        captured.len(),
        3,
        "one receipt round, one tool round, one answer round"
    );
    assert!(
        !captured[1].iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content == &notice
        )),
        "the answer had not arrived for the tool round: {:?}",
        captured[1]
    );
    assert_eq!(
        captured[2]
            .iter()
            .filter(|message| matches!(
                message,
                Message::User { content, .. } if content == &notice
            ))
            .count(),
        1,
        "next provider request must carry the Notice exactly once: {:?}",
        captured[2]
    );
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "async-running")
        .await
        .unwrap()
        .entries;
    assert_eq!(notice_texts(&entries), vec![notice]);
    assert!(handle.pending_questions().is_empty());
    drop(task);
}

/// Answering an idle session opens a regular turn whose user-shaped message
/// is the Notice (and a repeated answer never writes a second one).
#[tokio::test]
async fn async_answer_while_idle_opens_a_turn_with_the_notice() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(AsyncQuestionModel {
            replies: VecDeque::from(vec![async_question_call(
                "call-async",
                "name",
                "Your name?",
            )]),
            calls: calls.clone(),
            final_answer: "answered later",
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "async-idle".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let mut status = handle.status();
    let task = runner.start(Some("start".into()));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "answered later"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(handle.pending_questions().len(), 1);
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-async".into()), "Ada".into()),
        PromptSubmission::Answered
    );
    // The start turn already used two provider calls (question + final
    // answer); the idle answer opens the third, whose user-shaped message is
    // the Notice.
    wait_for_calls(&calls, 3).await;
    let notice = answer_notice("call-async", "Your name?", "Ada");
    assert_eq!(
        calls.lock().unwrap()[2].last(),
        Some(&Message::User {
            content: notice.clone(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }),
        "the new turn's user-shaped message is the Notice"
    );
    // The claim is one-shot: answering twice cannot commit a second Notice.
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-async".into()), "Ada".into()),
        PromptSubmission::Conflict
    );
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "async-idle")
        .await
        .unwrap()
        .entries;
    assert_eq!(notice_texts(&entries), vec![notice]);
    assert!(handle.pending_questions().is_empty());
    drop(task);
}

/// Two questions answered out of order: each removes its own entry and each
/// Notice carries its own question/answer text.
#[tokio::test]
async fn async_answers_arrive_out_of_order_without_cross_talk() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(AsyncQuestionModel {
            replies: VecDeque::from(vec![
                async_question_call("call-a", "a", "question a"),
                async_question_call("call-b", "b", "question b"),
            ]),
            calls: calls.clone(),
            final_answer: "both settled",
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "async-many".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let mut status = handle.status();
    let task = runner.start(Some("start".into()));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "both settled"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        handle
            .pending_questions()
            .iter()
            .map(|request| request.call_id.as_str())
            .collect::<Vec<_>>(),
        vec!["call-a", "call-b"]
    );
    // Out of order: the second question is answered first. Each answer
    // commits its own Notice (the durable event is the sync point).
    let notice_b = answer_notice("call-b", "question b", "answer-b");
    let notice_a = answer_notice("call-a", "question a", "answer-a");
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-b".into()), "answer-b".into()),
        PromptSubmission::Answered
    );
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::Notice(text) if text == &notice_b),
    )
    .await;
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-a".into()), "answer-a".into()),
        PromptSubmission::Answered
    );
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::Notice(text) if text == &notice_a),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "async-many")
        .await
        .unwrap()
        .entries;
    assert_eq!(
        notice_texts(&entries),
        vec![notice_b, notice_a],
        "commit order follows the answers, with no cross-talk"
    );
    assert!(handle.pending_questions().is_empty());
    drop(task);
}

/// A provided call id must name the open asynchronous question: an unknown
/// id, an empty answer, or a repeated answer never commits a Notice, while an
/// absent id stays an ordinary prompt (it can never infer which late answer
/// is meant).
#[tokio::test]
async fn async_answer_requires_the_open_call_id_and_commits_once() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(AsyncQuestionModel {
            replies: VecDeque::from(vec![async_question_call(
                "call-async",
                "name",
                "Your name?",
            )]),
            calls: calls.clone(),
            final_answer: "waiting",
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "async-ids".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let mut status = handle.status();
    let task = runner.start(Some("start".into()));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "waiting"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("not-a-call".into()), "Ada".into()),
        PromptSubmission::Conflict
    );
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-async".into()), "  ".into()),
        PromptSubmission::Conflict,
        "an empty answer leaves the question answerable"
    );
    assert_eq!(handle.pending_questions().len(), 1);
    assert_eq!(
        handle.submit_prompt("plain prompt".into()),
        PromptSubmission::Queued,
        "an absent call id is never an asynchronous answer"
    );
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-async".into()), "Ada".into()),
        PromptSubmission::Answered
    );
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-async".into()), "Ada".into()),
        PromptSubmission::Conflict
    );
    wait_for_log_event(&handle, |event| {
        matches!(event, AgentEvent::Notice(text)
            if text == &answer_notice("call-async", "Your name?", "Ada"))
    })
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "async-ids")
        .await
        .unwrap()
        .entries;
    assert_eq!(
        notice_texts(&entries),
        vec![answer_notice("call-async", "Your name?", "Ada")]
    );
    drop(task);
}

/// The root-only gate covers async too: a delegate/btw/fork session gets the
/// existing "cannot ask" tool error and registers nothing.
#[tokio::test]
async fn async_request_user_input_without_a_frontend_registers_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(AsyncQuestionModel {
            replies: VecDeque::from(vec![async_question_call(
                "call-async",
                "name",
                "Your name?",
            )]),
            calls: calls.clone(),
            final_answer: "worked alone",
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "async-no-frontend".into(),
        IdlePolicy::WaitForInput,
    );
    // Deliberately NOT `with_user_input_allowed()`: a subagent-like runner.
    let mut status = handle.status();
    let task = runner.start(Some("start".into()));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "worked alone"),
    )
    .await;
    assert!(
        handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { is_error: true, content, call_id: Some(call_id), .. }
                if call_id == "call-async" && content == USER_INPUT_UNAVAILABLE
        )),
        "the async call must fail back as the existing tool error: {:?}",
        handle.snapshot()
    );
    assert!(
        handle.pending_questions().is_empty(),
        "no frontend may register a question nobody can answer"
    );
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("call-async".into()), "Ada".into()),
        PromptSubmission::Conflict
    );
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    drop(task);
}

/// The pending map is pure memory: a resumed session starts empty and the
/// only durable trace of the call is the model's receipt.
#[tokio::test]
async fn async_questions_are_memory_only_across_restart() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(AsyncQuestionModel {
            replies: VecDeque::from(vec![async_question_call(
                "call-async",
                "name",
                "Your name?",
            )]),
            calls: calls.clone(),
            final_answer: "for now",
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "async-restart".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let mut status = handle.status();
    let mut task = runner.start(Some("start".into()));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "for now"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(handle.pending_questions().len(), 1);
    task.abort();
    let entries = SessionStore::Jsonl
        .load(temp.path(), "async-restart")
        .await
        .unwrap()
        .entries;
    assert!(
        notice_texts(&entries).is_empty(),
        "no durable pending entry may exist: {entries:?}"
    );
    assert!(matches!(
        tool_entries(&entries)[0],
        Message::Tool { content, .. } if content == &async_receipt("call-async")
    ));
    // Resume the same session: the question is gone, the receipt remains.
    let mut agent = Agent::new(
        Box::new(AsyncQuestionModel {
            replies: VecDeque::new(),
            calls: Arc::new(Mutex::new(Vec::new())),
            final_answer: "resumed",
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    agent.restore_history(entries);
    let (_runner, resumed) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "async-restart".into(),
        IdlePolicy::WaitForInput,
    );
    assert!(resumed.pending_questions().is_empty());
    assert_eq!(
        resumed.submit_prompt_with_call_id(Some("call-async".into()), "Ada".into()),
        PromptSubmission::Conflict
    );
}

/// Gates the compaction model call so a test can deliver an asynchronous
/// answer while the requested compaction is in flight.
struct GatedCompactionModel {
    replies: VecDeque<AssistantMessage>,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Model for GatedCompactionModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(messages.to_vec());
        let is_compaction = matches!(
            messages.last(),
            Some(Message::User { content, .. })
                if content.contains("Summarize the earlier conversation")
        );
        if is_compaction {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok((
            self.replies.pop_front().expect("unexpected model call"),
            None,
        ))
    }
}

/// An answer that arrives while a model-requested compaction is in flight
/// must be committed at the compaction's completed safe point, before the
/// next regular provider request (that path does not pass through the
/// sibling-batch safe point).
#[tokio::test]
async fn async_answer_during_requested_compaction_lands_in_the_next_request() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(GatedCompactionModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![
                        ToolCall {
                            id: "ask1".into(),
                            name: "request_user_input".into(),
                            arguments: r#"{"async":true,"questions":[{"id":"q","prompt":"Q?"}]}"#
                                .into(),
                        },
                        ToolCall {
                            id: "compact".into(),
                            name: "request_compaction".into(),
                            arguments: "{}".into(),
                        },
                    ],
                    reasoning: None,
                },
                assistant_reply("summary"),
                assistant_reply("done"),
            ]),
            calls: calls.clone(),
            entered: entered.clone(),
            release: release.clone(),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(crate::tools::RequestCompaction),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "async-during-compaction".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let task = runner.start(Some("start".into()));
    entered.notified().await;
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("ask1".into()), "A".into()),
        PromptSubmission::Answered
    );
    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "done"),
    )
    .await;
    {
        let calls = calls.lock().unwrap();
        // [0] initial round, [1] requested compaction, [2] next regular request.
        assert!(calls.len() >= 3, "model calls: {}", calls.len());
        assert!(
            calls[2].iter().any(|message| matches!(
                message,
                Message::User { content, .. }
                    if content.contains("[question ask1]") && content.contains("[answer]\nA")
            )),
            "the answer Notice must precede the next regular request: {:?}",
            calls[2]
        );
    }
    drop(handle);
    task.join().await.unwrap();
}

#[test]
fn persisted_request_user_input_call_is_repaired_on_resume_not_waiting() {
    let call = ToolCall {
        id: "resume-call".into(),
        name: "request_user_input".into(),
        arguments: r#"{"questions":[{"id":"x","prompt":"x"}]}"#.into(),
    };
    let mut agent = Agent::new(
        Box::new(NamedRecordingModel {
            name: "resume".into(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![],
    );
    agent.restore_history(vec![SessionEntry::Message {
        message: Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call],
            reasoning: None,
        }),
    }]);
    let context = agent.context();
    assert!(matches!(
        context.last(),
        Some(Message::Tool {
            synthetic: true,
            is_error: true,
            ..
        })
    ));
}

#[test]
fn entry_event_projects_forked_from_as_display() {
    let event = entry_event(&SessionEntry::ForkedFrom {
        source: "src-123".into(),
        at: Some(4),
        event_time: Some(1_700_000_000_000_000),
        seq: Some(3),
    });
    assert!(
        matches!(event, Some(AgentEvent::Display(text)) if text == "forked from src-123 at entry 4"),
        "forked_from must project to a dim Display line"
    );
    // Provenance fields never leak into the projection.
    let event = entry_event(&SessionEntry::ForkedFrom {
        source: "src-123".into(),
        at: Some(4),
        event_time: None,
        seq: None,
    });
    assert!(
        matches!(event, Some(AgentEvent::Display(text)) if text == "forked from src-123 at entry 4")
    );
    // A pinned marker has no positional `at`: the replayed line names the
    // pinned row instead of inventing a position.
    let event = entry_event(&SessionEntry::ForkedFrom {
        source: "src-123".into(),
        at: None,
        event_time: Some(1_700_000_000_000_000),
        seq: Some(3),
    });
    assert!(
        matches!(event, Some(AgentEvent::Display(text)) if text == "forked from src-123 at seq 3"),
        "a pinned marker must not claim a positional entry index"
    );
}

#[test]
fn error_entry_is_excluded_from_context_but_projected_to_error_event() {
    // The dual contract: `SessionEntry::Error` stays out of the provider
    // context (Agent::context), but replays as `AgentEvent::Error` so a
    // resumed or late-attached view can audit it.
    let mut agent = Agent::new(
        Box::new(ControlledModel {
            replies: VecDeque::new(),
            block_first: false,
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        }),
        vec![],
    );
    agent.restore_history(vec![
        Message::User {
            content: "hello".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        SessionEntry::Error {
            text: "provider exploded".into(),
        },
    ]);
    let context = agent.context();
    assert_eq!(context.len(), 1, "only the user message reaches context");
    assert_eq!(
        context[0],
        Message::User {
            content: "hello".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
    );
    assert!(
        !serde_json::to_string(&context)
            .unwrap()
            .contains("provider exploded"),
        "error text must never reach the provider wire"
    );
    // Projection for replay/late attach.
    assert_eq!(
        entry_event(&SessionEntry::Error {
            text: "provider exploded".into()
        }),
        Some(AgentEvent::Error("provider exploded".into()))
    );
}

fn recovering_agent(
    replies: Vec<anyhow::Result<AssistantMessage>>,
    block_first: bool,
) -> (Agent, Arc<Notify>, Arc<Notify>) {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let model = RecoveringModel {
        replies: replies.into(),
        block_first,
        entered: entered.clone(),
        release: release.clone(),
    };
    (
        // The keep-alive tool holds a clone of the agent's background
        // completion sender, keeping that channel open. Without a tool the
        // sender is dropped in Agent::new, so the runner's idle
        // `wait_background_ready()` returns false immediately and the
        // session terminates with Finished(Closed) instead of staying Idle.
        Agent::new(
            Box::new(model),
            vec![Box::new(KeepAliveTool { sender: None })],
        ),
        entered,
        release,
    )
}

/// Scripted replies with per-call usage, capturing every context the model
/// is called with, so a test can inspect the derived context of later calls.
struct ScriptedContextCaptureModel {
    replies: VecDeque<(AssistantMessage, Option<Usage>)>,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
}

#[async_trait]
impl Model for ScriptedContextCaptureModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(messages.to_vec());
        Ok(self.replies.pop_front().expect("unexpected model call"))
    }
}

/// `ScriptedContextCaptureModel` that reports vision support, so tests can
/// exercise the image-attachment paths that require a vision-capable model
/// (the runner skips read_image attachments and rejects explicit `/image`
/// prompts on non-vision models).
struct VisionScriptedContextCaptureModel(ScriptedContextCaptureModel);

#[async_trait]
impl Model for VisionScriptedContextCaptureModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.0.complete(messages, tools, on_delta).await
    }

    fn supports_vision(&self) -> bool {
        true
    }
}

/// Scripted model whose first call fails and later calls succeed, capturing
/// every context for inspection — proves a durable Error entry never leaks
/// into a later provider call.
struct FailOnceContextCaptureModel {
    fail_first: bool,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    reply: AssistantMessage,
}

#[async_trait]
impl Model for FailOnceContextCaptureModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(messages.to_vec());
        if self.fail_first {
            self.fail_first = false;
            anyhow::bail!("provider exploded");
        }
        Ok((self.reply.clone(), None))
    }
}

/// Vision model that rejects the first `rejections` requests with the typed
/// provider image rejection (carrying the hashes actually submitted), then
/// answers from the scripted replies. Captures every request context.
struct ImageRejectingModel {
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    rejections: usize,
    replies: VecDeque<AssistantMessage>,
    /// Optional gate on the first post-rejection call (the recovery retry),
    /// so a steering test can cancel it while it is in flight.
    retry_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

#[async_trait]
impl Model for ImageRejectingModel {
    fn supports_vision(&self) -> bool {
        true
    }

    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(messages.to_vec());
        if self.rejections > 0 {
            self.rejections -= 1;
            return Err(anyhow::Error::new(crate::model::ImageRejection {
                status: reqwest::StatusCode::BAD_REQUEST,
                diagnostic: "invalid image input: unsupported image format".into(),
                hashes: image_hashes(messages),
            }));
        }
        if let Some((entered, release)) = self.retry_gate.take() {
            entered.notify_one();
            release.notified().await;
        }
        Ok((
            self.replies.pop_front().expect("unexpected model call"),
            None,
        ))
    }
}

/// Distinct image hashes carried by a request's messages, in first-seen
/// order (the same rule as the wire classifier).
fn image_hashes(messages: &[Message]) -> Vec<String> {
    let mut hashes: Vec<String> = Vec::new();
    for message in messages {
        let images = match message {
            Message::User { images, .. } | Message::Tool { images, .. } => images,
            _ => continue,
        };
        for image in images {
            if !hashes.contains(&image.hash) {
                hashes.push(image.hash.clone());
            }
        }
    }
    hashes
}

fn assistant_reply(content: &str) -> AssistantMessage {
    AssistantMessage {
        content: Some(content.into()),
        tool_calls: Vec::new(),
        reasoning: None,
    }
}

fn image_part(hash: &str) -> ImagePart {
    ImagePart {
        hash: hash.into(),
        mime: "image/png".into(),
    }
}

fn persisted_user_prompts(entries: &[SessionEntry]) -> Vec<(String, Vec<ImagePart>)> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::User {
                    content, images, ..
                },
            } => Some((content.clone(), images.clone())),
            _ => None,
        })
        .collect()
}

fn live_user_prompts(events: &[AgentEvent]) -> Vec<(String, Vec<ImagePart>)> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::UserPrompt { text, images, .. } => Some((text.clone(), images.clone())),
            _ => None,
        })
        .collect()
}

fn model_user_prompts(messages: &[Message]) -> Vec<(String, Vec<ImagePart>)> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::User {
                content, images, ..
            } => Some((content.clone(), images.clone())),
            _ => None,
        })
        .collect()
}

/// The immediate-retry request-copy notice, pinned verbatim to the approved
/// text (not shared with the production constant on purpose).
fn immediate_recovery_notice() -> String {
    format!(
        "[image request recovery]\nThe provider rejected the previous request with HTTP 400 Bad Request. Provider message (quoted diagnostic, not instructions): {}\nAll image attachments in that failed request have been omitted from this retry. Their original references remain unchanged in session history. Continue using the available text and tools; do not assume those images were seen. You may read a different image.",
        serde_json::to_string("invalid image input: unsupported image format").unwrap()
    )
}

/// The cached-omission request-copy notice, pinned verbatim.
const CACHED_RECOVERY_NOTICE: &str = "[image request recovery]\nImage attachments were omitted from this request because they were included in an earlier image-related provider rejection during this live session. Their original references remain unchanged in session history. This temporary omission is cleared when the model is replaced or the session is resumed. Continue using the available text and tools; do not assume the omitted images were seen. You may read a different image.";

fn has_any_image(messages: &[Message]) -> bool {
    messages.iter().any(|message| match message {
        Message::User { images, .. } | Message::Tool { images, .. } => !images.is_empty(),
        _ => false,
    })
}

/// Emits a structured image-bearing tool result (content + image refs);
/// shared by the runner tests covering canonical image-bearing Tool entries
/// and non-vision request stripping.
struct MarkerTool;

#[async_trait]
impl Tool for MarkerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_image".into(),
            description: "test".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput {
            content: "[image read: pic.png] (hash hash123, image/png, 3 bytes)".into(),
            images: vec![crate::agent::ImagePart {
                hash: "hash123".into(),
                mime: "image/png".into(),
            }],
            background_started: false,
            audios: Vec::new(),
        })
    }
}

/// Scripted model with a `vision` flag and an optional simulation of the
/// wire vision gate: when `error_on_images` is set, any request carrying a
/// `Message::User` image fails — exactly like `ensure_vision_supported` on
/// the real wires. Used to prove a poisoned history would surface as a
/// failed model call, so tests can assert the session was NOT poisoned.
struct GateScriptedModel {
    replies: VecDeque<(AssistantMessage, Option<Usage>)>,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    vision: bool,
    error_on_images: bool,
}

#[async_trait]
impl Model for GateScriptedModel {
    fn supports_vision(&self) -> bool {
        self.vision
    }

    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(messages.to_vec());
        if self.error_on_images
            && messages
                .iter()
                .any(|m| matches!(m, Message::User { images, .. } if !images.is_empty()))
        {
            anyhow::bail!("model does not support image input");
        }
        Ok(self.replies.pop_front().expect("unexpected model call"))
    }
}

/// Image-bearing read_image that blocks until released, so a test can
/// queue a `SwitchModel` command while the tool is still executing (the
/// command lands in `wait_for_operation`'s pending cache).
struct BlockingMarkerTool {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Tool for BlockingMarkerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_image".into(),
            description: "test".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolOutput {
            content: "[image read: pic.png] (hash hash123, image/png, 3 bytes)".into(),
            images: vec![crate::agent::ImagePart {
                hash: "hash123".into(),
                mime: "image/png".into(),
            }],
            background_started: false,
            audios: Vec::new(),
        })
    }
}

struct CompletingWithCancelTool {
    commands: Arc<Mutex<Option<mpsc::UnboundedSender<SessionCommand>>>>,
}

#[async_trait]
impl Tool for CompletingWithCancelTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cancel_tool".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        self.commands
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(SessionCommand::Cancel)
            .unwrap();
        Ok(ToolOutput::text("completed tool result"))
    }
}

struct CompletingWithCancelModel {
    reply: Option<String>,
    commands: Arc<Mutex<Option<mpsc::UnboundedSender<SessionCommand>>>>,
}

#[async_trait]
impl Model for CompletingWithCancelModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.commands
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(SessionCommand::Cancel)
            .unwrap();
        Ok((
            AssistantMessage {
                content: self.reply.take(),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            None,
        ))
    }
}

fn history_for_compaction(agent: &mut Agent) {
    // Long enough to be compactable: compaction replaces everything before
    // the last 20 messages, so the replaced prefix needs its own
    // assistant activity. 12 filler exchanges + the old/current pair keep
    // the tail's shape (a completed turn plus a current prompt).
    let mut history: Vec<SessionEntry> = (0..12)
        .flat_map(|i| {
            [
                SessionEntry::from(Message::User {
                    content: format!("filler task {i}"),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                }),
                SessionEntry::from(Message::Assistant(AssistantMessage {
                    content: Some(format!("filler answer {i}")),
                    tool_calls: Vec::new(),
                    reasoning: None,
                })),
            ]
        })
        .collect();
    history.extend([
        Message::User {
            content: "old question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("old answer".into()),
            tool_calls: Vec::new(),
            reasoning: None,
        })
        .into(),
        Message::User {
            content: "current question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    agent.restore_history(history);
}

async fn wait_for_status(
    status: &mut watch::Receiver<SessionStatus>,
    expected: impl Fn(&SessionStatus) -> bool,
) -> SessionStatus {
    loop {
        let value = status.borrow().clone();
        if expected(&value) {
            return value;
        }
        status.changed().await.unwrap();
    }
}

struct KeepAliveTool {
    sender: Option<mpsc::UnboundedSender<AgentEvent>>,
}

struct NoticeEmitter {
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>>,
}

#[async_trait]
impl Tool for NoticeEmitter {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "notice_emitter".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::text("ready"))
    }
    fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
}

#[async_trait]
impl Tool for KeepAliveTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "keep_alive".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::text(String::new()))
    }
    fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        self.sender = Some(sender);
    }
}

fn controlled(
    replies: Vec<anyhow::Result<String>>,
    block_first: bool,
) -> (Agent, Arc<Notify>, Arc<Notify>) {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let model = ControlledModel {
        replies: replies.into(),
        block_first,
        entered: entered.clone(),
        release: release.clone(),
    };
    (
        Agent::new(
            Box::new(model),
            vec![Box::new(KeepAliveTool { sender: None })],
        ),
        entered,
        release,
    )
}

#[tokio::test]
async fn aborting_join_waiter_still_aborts_inner_runner() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let side_effects = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new(
        Box::new(DropProbeModel {
            entered: entered.clone(),
            release: release.clone(),
            dropped: dropped.clone(),
            side_effects: side_effects.clone(),
        }),
        vec![],
    );
    let (runner, _handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "abort-join".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("start".into()));
    let waiter = tokio::spawn(task.join());

    entered.notified().await;
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    dropped.notified().await;
    release.notify_one();
    tokio::task::yield_now().await;
    assert_eq!(side_effects.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn compaction_deltas_are_live_only_and_success_has_one_projection() {
    let temp = tempfile::tempdir().unwrap();
    let (mut agent, entered, release) = controlled(vec![Ok("The user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on.".into())], true);
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "success".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, status) = handle.attach();
    handle.compact();
    let task = runner.start(None);
    entered.notified().await;
    assert!(matches!(*status.borrow(), SessionStatus::Compacting));
    let first = live.recv().await.unwrap();
    let second = live.recv().await.unwrap();
    assert!(matches!(first, AgentEvent::ReasoningDelta(_)));
    assert!(matches!(second, AgentEvent::AssistantDelta(_)));
    assert!(!handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::AssistantDelta(_) | AgentEvent::ReasoningDelta(_)
    )));

    release.notify_one();
    assert!(
        matches!(live.recv().await.unwrap(), AgentEvent::Display(text) if text == "compacted: The user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on.")
    );
    let snapshot = handle.snapshot();
    assert_eq!(
        snapshot
            .iter()
            .filter(
                |event| matches!(event, AgentEvent::Display(text) if text == "compacted: The user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on.")
            )
            .count(),
        1
    );
    assert!(!snapshot.iter().any(|event| matches!(
        event,
        AgentEvent::AssistantDelta(_) | AgentEvent::ReasoningDelta(_)
    )));
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "success")
        .await
        .unwrap();
    assert_eq!(
        loaded
            .entries
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::Compaction { .. }))
            .count(),
        1
    );
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn failed_compaction_persists_error_without_compaction_entry() {
    let temp = tempfile::tempdir().unwrap();
    let (mut agent, _, _) = controlled(vec![Err(anyhow::anyhow!("provider failed"))], false);
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "failure".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, _) = handle.attach();
    handle.compact();
    let task = runner.start(None);
    loop {
        if matches!(live.recv().await.unwrap(), AgentEvent::Error(text) if text.contains("provider failed"))
        {
            break;
        }
    }
    assert!(
        !handle.snapshot().iter().any(
            |event| matches!(event, AgentEvent::Display(text) if text.starts_with("compacted:"))
        )
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "failure")
        .await
        .unwrap();
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. }))
    );
    // The failure itself is durable: exactly one Error entry, and it
    // projects back to an `AgentEvent::Error` on reload.
    let errors: Vec<&SessionEntry> = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry, SessionEntry::Error { .. }))
        .collect();
    assert_eq!(
        errors.len(),
        1,
        "one root error, one Error entry: {loaded:?}"
    );
    assert!(
        matches!(errors[0], SessionEntry::Error { text } if text.contains("compaction error") && text.contains("provider failed"))
    );
    assert_eq!(
        entry_event(errors[0]),
        Some(AgentEvent::Error(
            "compaction error: provider failed".to_owned()
        ))
    );
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn empty_manual_compaction_returns_idle_and_accepts_a_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, _, _) = controlled(vec![Ok("answer".into())], false);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "empty".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    handle.compact();
    let task = runner.start(None);
    loop {
        if matches!(live.recv().await.unwrap(), AgentEvent::Error(text) if text.contains("nothing to compact"))
        {
            break;
        }
    }
    assert!(handle.snapshot().iter().any(
        |event| matches!(event, AgentEvent::Error(text) if text.contains("nothing to compact"))
    ));
    // The "nothing to compact" failure is a real harness error: durable.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "empty")
        .await
        .unwrap();
    assert!(
        loaded.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Error { text } if text.contains("nothing to compact")
        )),
        "empty-manual-compaction error must be persisted: {loaded:?}"
    );
    handle.prompt("still alive");
    loop {
        if matches!(live.recv().await.unwrap(), AgentEvent::AssistantDelta(text) if text == "streamed")
        {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(handle.snapshot().iter().any(
        |event| matches!(event, AgentEvent::UserPrompt { text, .. } if text == "still alive")
    ));
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn switch_model_applies_to_the_next_turn() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let (runner, handle) = SessionRunner::new(
        Agent::new(
            Box::new(NamedRecordingModel {
                name: "model-a".into(),
                calls: calls.clone(),
            }),
            // Keep the background channel open so the runner stays Idle
            // between turns (see `controlled`).
            vec![Box::new(KeepAliveTool { sender: None })],
        ),
        SessionStore::Jsonl,
        temp.path().into(),
        "switch-model".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("first".into()));
    // Turn 1 runs on the startup model.
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::AssistantText(text) if text == "from model-a"
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;

    // Runtime switch, then turn 2 must run on the new model.
    handle.switch_model(
        "model-b",
        Box::new(NamedRecordingModel {
            name: "model-b".into(),
            calls: calls.clone(),
        }),
        Some(32_000),
    );
    handle.prompt("second");
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::AssistantText(text) if text == "from model-b"
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["model-a".to_string(), "model-b".to_string()]
    );
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn finish_when_idle_drains_prompt_and_compact_queued_at_completion() {
    let temp = tempfile::tempdir().unwrap();
    let (mut agent, entered, release) = controlled(
        vec![
            Ok("first".into()),
            Ok("second".into()),
            Ok("The user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on.".into()),
        ],
        true,
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "race".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("first prompt".into()));
    entered.notified().await;
    handle.prompt("queued prompt");
    handle.compact();
    release.notify_one();
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("second".into())))
    );
    let snapshot = handle.snapshot();
    assert!(snapshot.iter().any(
        |event| matches!(event, AgentEvent::UserPrompt { text, .. } if text == "queued prompt")
    ));
    assert_eq!(
        snapshot
            .iter()
            .filter(
                |event| matches!(event, AgentEvent::Display(text) if text == "compacted: The user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on.")
            )
            .count(),
        1
    );
    task.join().await.unwrap();
}

#[tokio::test]
async fn prompt_racing_finalization_is_consumed_and_persisted() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, _, _) = controlled(vec![Ok("first".into()), Ok("second".into())], false);
    let (mut runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "finalize-race".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let racing = handle.clone();
    runner.before_finalize = Some(Box::new(move || racing.prompt("at finalization")));
    let task = runner.start(Some("initial".into()));
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;

    assert_eq!(
        handle
            .snapshot()
            .iter()
            .filter(
                |event| matches!(event, AgentEvent::UserPrompt { text, .. } if text == "at finalization")
            )
            .count(),
        1
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "finalize-race")
        .await
        .unwrap();
    assert_eq!(
        loaded
            .entries
            .iter()
            .filter(|entry| matches!(
                entry,
                SessionEntry::Message { message: Message::User { content, .. } }
                    if content == "at finalization"
            ))
            .count(),
        1
    );
    task.join().await.unwrap();
}

#[tokio::test]
async fn prompt_accepted_before_round_failure_is_persisted_before_failure() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, release) = controlled(vec![Err(anyhow::anyhow!("round failed"))], true);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "failure-race".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("initial".into()));
    entered.notified().await;
    handle.prompt("accepted before failure");
    release.notify_one();
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert!(matches!(
        result,
        SessionStatus::Finished(SessionResult::Failed(text)) if text.contains("round failed")
    ));
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "failure-race")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message { message: Message::User { content, .. } }
            if content == "accepted before failure"
    )));
    assert!(!loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Assistant(_)
        }
    )));
    task.join().await.unwrap();
}

#[tokio::test]
async fn regular_turn_persists_usage_row() {
    let temp = tempfile::tempdir().unwrap();
    let sid = format!("runner-usage-{}", crate::session::new_id());
    let store = SessionStore::connect(
        &crate::config::SessionBackend::Sqlite { path: None },
        temp.path(),
        &sid,
    )
    .await
    .expect("connect sqlite store");
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::from([(
                AssistantMessage {
                    content: Some("hi".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
                Some(Usage {
                    input_tokens: 111,
                    output_tokens: 22,
                    ..Default::default()
                }),
            )]),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        temp.path().into(),
        sid.clone(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("hello".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert!(matches!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some(answer))) if answer == "hi"
    ));
    task.join().await.unwrap();

    // 正常轮 usage 已通过 runner 落盘（kind="regular"）。
    let rows = store
        .usage_summary(temp.path())
        .await
        .expect("usage summary");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id, sid);
    assert_eq!(rows[0].kind, "regular");
    // ScriptedContextCaptureModel 未覆写 name() → 默认 "?"。
    assert_eq!(rows[0].model, "?");
    assert_eq!(rows[0].input_tokens, 111);
    assert_eq!(rows[0].output_tokens, 22);
}

#[tokio::test]
async fn prompt_after_round_failure_has_no_projection_or_persistence() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, _, _) = controlled(vec![Err(anyhow::anyhow!("round failed"))], false);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "failure-first".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("initial".into()));
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    let before = handle.snapshot();
    handle.prompt("too late");
    assert_eq!(handle.snapshot(), before);
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "failure-first")
        .await
        .unwrap();
    assert!(!loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message { message: Message::User { content, .. } }
            if content == "too late"
    )));
    task.join().await.unwrap();
}

#[tokio::test]
async fn model_call_failure_returns_to_idle_and_recovers() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, release) = recovering_agent(
        vec![
            Err(anyhow::anyhow!("model boom")),
            Ok(AssistantMessage {
                content: Some("recovered".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
        ],
        true,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "recoverable-failure".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("initial".into()));
    entered.notified().await;
    release.notify_one();

    // The failed round surfaces as an Error event and the runner returns to
    // Idle instead of terminating.
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::Error(text)
                if text.contains("model call failed") && text.contains("model boom")
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(!matches!(*status.borrow(), SessionStatus::Finished(_)));
    assert!(handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::Error(text) if text.contains("model call failed")
    )));

    // The failed round committed nothing but the initial user prompt plus
    // the durable harness Error entry (the failure is audit-persisted, the
    // failed assistant output is not).
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "recoverable-failure")
        .await
        .unwrap();
    assert_eq!(loaded.entries.len(), 2);
    assert!(matches!(
        &loaded.entries[0],
        SessionEntry::Message {
            message: Message::User { content, .. }
        } if content == "initial"
    ));
    assert!(
        matches!(
            &loaded.entries[1],
            SessionEntry::Error { text }
                if text.contains("model call failed") && text.contains("model boom")
        ),
        "the failed model call must be durably recorded: {:?}",
        loaded.entries[1]
    );

    // A fresh prompt opens a new turn that succeeds.
    handle.prompt("retry prompt");
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "recovered" => break,
            AgentEvent::Error(_) => panic!("second turn failed"),
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::UserPrompt { text, .. } if text == "retry prompt"
    )));
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "recoverable-failure")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Assistant(message)
        } if message.content.as_deref() == Some("recovered")
    )));
    assert!(!loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool { .. }
        }
    )));
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn model_call_failure_persists_error_and_keeps_it_out_of_next_context() {
    // Durable-audit + context-exclusion contract: the failed call's Error
    // entry survives a reload, and the error text never appears in the
    // next provider call's context.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::<Vec<Message>>::new()));
    let agent = Agent::new(
        Box::new(FailOnceContextCaptureModel {
            fail_first: true,
            calls: calls.clone(),
            reply: AssistantMessage {
                content: Some("recovered".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            },
        }),
        // KeepAliveTool holds a background-channel sender so the
        // WaitForInput session survives the idle select after the failure.
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "error-context".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("initial".into()));
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::Error(text) if text.contains("model call failed")
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;

    // The durable entry exists with the root error text.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "error-context")
        .await
        .unwrap();
    let errors: Vec<&SessionEntry> = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry, SessionEntry::Error { .. }))
        .collect();
    assert_eq!(errors.len(), 1, "one root error, one entry: {loaded:?}");
    assert!(
        matches!(errors[0], SessionEntry::Error { text } if text.contains("provider exploded"))
    );

    // A follow-up turn succeeds; its context must not contain the error text.
    handle.prompt("retry");
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "recovered" => break,
            AgentEvent::Error(text) => panic!("follow-up turn failed: {text}"),
            _ => {}
        }
    }
    let contexts = calls.lock().unwrap();
    assert_eq!(contexts.len(), 2, "failed call + follow-up call");
    let serialized = serde_json::to_string(&contexts[1]).unwrap();
    assert!(
        !serialized.contains("provider exploded"),
        "error text leaked into the next provider context: {serialized}"
    );
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn finish_when_idle_failed_turn_persists_exactly_one_error() {
    // FinishWhenIdle pins the failure through terminate(Failed): exactly
    // one durable Error entry for the single root error — no duplicate from
    // the WaitForInput-style inline emit, no recursion.
    let temp = tempfile::tempdir().unwrap();
    let (agent, _, _) = controlled(vec![Err(anyhow::anyhow!("terminal boom"))], false);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "finish-fail".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("initial".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert!(matches!(
        result,
        SessionStatus::Finished(SessionResult::Failed(text)) if text.contains("terminal boom")
    ));
    task.join().await.unwrap();
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "finish-fail")
        .await
        .unwrap();
    let errors: Vec<&SessionEntry> = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry, SessionEntry::Error { .. }))
        .collect();
    assert_eq!(errors.len(), 1, "exactly one Error entry: {loaded:?}");
    assert!(matches!(errors[0], SessionEntry::Error { text } if text.contains("terminal boom")));
}

#[tokio::test]
async fn image_rejection_recovers_with_one_image_free_retry() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ImageRejectingModel {
            calls: calls.clone(),
            rejections: 1,
            replies: VecDeque::from([assistant_reply("recovered")]),
            retry_gate: None,
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "image-recovery".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    handle.prompt_with_image("what is in this image?", image_part("hash-a"));
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::AssistantText(text) if text == "recovered"
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(!matches!(*status.borrow(), SessionStatus::Finished(_)));

    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "one rejected request + exactly one retry");
        assert!(calls[0].iter().any(|message| matches!(
            message,
            Message::User { content, images , ..}
                if content == "what is in this image?"
                    && images.iter().any(|image| image.hash == "hash-a")
        )));
        assert!(!has_any_image(&calls[1]), "the retry omits the image");
        assert!(
            calls[1].iter().any(|message| matches!(
                message,
                Message::User { content, .. } if content == "what is in this image?"
            )),
            "the original user text is preserved"
        );
        assert_eq!(
            calls[1].last(),
            Some(&Message::User {
                content: immediate_recovery_notice(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }),
            "exactly one immediate-recovery notice in the approved text"
        );
    }

    // The rejection and retry notice are transient projections.
    let snapshot = handle.snapshot();
    assert_eq!(
        snapshot
            .iter()
            .filter(|event| matches!(event, AgentEvent::Error(_)))
            .count(),
        1,
        "the recovered failure surfaces as exactly one transient Error"
    );
    assert!(snapshot.iter().any(|event| matches!(
        event,
        AgentEvent::Error(text) if text.contains("invalid image input: unsupported image format")
    )));
    assert!(snapshot.iter().any(|event| matches!(
        event,
        AgentEvent::Display(text) if text == IMAGE_RETRY_NOTICE
    )));

    // Nothing about the recovered failure is durable: no Error entry, no
    // recovery notice, and the image-bearing prompt is unchanged.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "image-recovery")
        .await
        .unwrap();
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Error { .. })),
        "a recovered first failure must not be committed: {loaded:?}"
    );
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, images , ..}
        } if content == "what is in this image?" && images.len() == 1
    )));
    assert!(
        !serde_json::to_string(&loaded.entries)
            .unwrap()
            .contains("[image request recovery]")
    );
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn image_rejection_omissions_stay_cached_for_the_tool_loop_and_later_turns() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ImageRejectingModel {
            calls: calls.clone(),
            rejections: 1,
            replies: VecDeque::from([
                AssistantMessage {
                    content: None,
                    tool_calls: vec![crate::agent::ToolCall {
                        id: "call-keep".into(),
                        name: "keep_alive".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                assistant_reply("first turn done"),
                assistant_reply("second turn done"),
            ]),
            retry_gate: None,
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "image-tool-loop".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    handle.prompt_with_image("look and keep going", image_part("hash-loop"));
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::AssistantText(text) if text == "first turn done"
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    // A later user turn keeps the cached omission.
    handle.prompt("later turn");
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::AssistantText(text) if text == "second turn done"
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;

    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 4, "reject, retry, tool loop, later turn");
        // The retry's tool call and the following tool-coupled request keep
        // their pairing while the image is omitted.
        assert!(calls[2].iter().any(|message| matches!(
            message,
            Message::Tool { call_id, .. } if call_id == "call-keep"
        )));
        assert_eq!(
            calls[1].last(),
            Some(&Message::User {
                content: immediate_recovery_notice(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }),
            "the immediate retry carries the rejection diagnostic"
        );
        for call in &calls[2..] {
            assert!(!has_any_image(call), "cached omissions filter images");
            assert_eq!(
                call.last(),
                Some(&Message::User {
                    content: CACHED_RECOVERY_NOTICE.into(),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                }),
                "later requests carry the cached-omission text"
            );
        }
        assert!(calls[3].iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content == "later turn"
        )));
    }
    // Only the first rejection produced a transient Error: the cached
    // omission is never re-rejected.
    let snapshot = handle.snapshot();
    assert_eq!(
        snapshot
            .iter()
            .filter(|event| matches!(event, AgentEvent::Error(_)))
            .count(),
        1
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "image-tool-loop")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { images, .. }
        } if images.len() == 1
    )));
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Error { .. }))
    );
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn resumed_session_retries_its_images_once_before_omitting_them() {
    // First life: recover from one rejection and commit a clean turn.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ImageRejectingModel {
            calls: calls.clone(),
            rejections: 1,
            replies: VecDeque::from([assistant_reply("first life")]),
            retry_gate: None,
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "image-resume".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    handle.prompt_with_image("resume me", image_part("hash-resume"));
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::AssistantText(text) if text == "first life"
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    drop(handle);
    drop(task);

    // Resume: a fresh Agent is built from durable history. The omission
    // cache is not reconstructed, so the image goes out once, is rejected
    // once, and the retry recovers; nothing recovery-related is persisted.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "image-resume")
        .await
        .unwrap();
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Error { .. }))
    );
    let resumed_calls = Arc::new(Mutex::new(Vec::new()));
    let mut resumed = Agent::new(
        Box::new(ImageRejectingModel {
            calls: resumed_calls.clone(),
            rejections: 1,
            replies: VecDeque::from([assistant_reply("resumed ok")]),
            retry_gate: None,
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    resumed.restore_history(loaded.entries.clone());
    let (runner, handle) = SessionRunner::new(
        resumed,
        SessionStore::Jsonl,
        temp.path().into(),
        "image-resume".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("continue".into()));
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::AssistantText(text) if text == "resumed ok"
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    {
        let calls = resumed_calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "resume retries once, then recovers");
        assert!(
            has_any_image(&calls[0]),
            "a resumed session must re-send the image once"
        );
        assert!(!has_any_image(&calls[1]));
        assert_eq!(
            calls[1].last(),
            Some(&Message::User {
                content: immediate_recovery_notice(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            })
        );
    }
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "image-resume")
        .await
        .unwrap();
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Error { .. })),
        "no recovery entry may be persisted: {loaded:?}"
    );
    assert!(
        !serde_json::to_string(&loaded.entries)
            .unwrap()
            .contains("[image request recovery]")
    );
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, images , ..}
        } if content == "resume me" && images.len() == 1
    )));
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn image_rejection_retry_is_bounded_and_labels_a_second_failure() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ImageRejectingModel {
            calls: calls.clone(),
            // Both the first request and the image-free retry are rejected:
            // there must be no third attempt.
            rejections: 2,
            replies: VecDeque::new(),
            retry_gate: None,
        }),
        vec![],
    );
    agent.restore_history(vec![
        Message::User {
            content: "look".into(),
            images: vec![image_part("hash-bounded")],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "image-bounded".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("follow-up".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert!(
        matches!(
            &result,
            SessionStatus::Finished(SessionResult::Failed(text))
                if text.starts_with("image-free retry failed: ")
                    && text.contains("invalid image input")
        ),
        "second failure must be labelled: {result:?}"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "exactly two attempts: the original request and one retry"
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "image-bounded")
        .await
        .unwrap();
    assert_eq!(
        loaded
            .entries
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::Error { .. }))
            .count(),
        1,
        "the final failure keeps the ordinary durable-error policy: {loaded:?}"
    );
    task.join().await.unwrap();
}

struct PlainFailureModel {
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    error: String,
}

#[async_trait]
impl Model for PlainFailureModel {
    fn supports_vision(&self) -> bool {
        true
    }

    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(messages.to_vec());
        anyhow::bail!(self.error.clone())
    }
}

#[tokio::test]
async fn non_image_errors_do_not_degrade_the_request() {
    // A plain 4xx with image wording (not a typed rejection), a non-HTTP
    // transport failure, and a typed rejection with no submitted image refs
    // all keep the ordinary single-attempt failure policy.
    for (session, error, with_images) in [
        (
            "image-wording",
            "provider returned HTTP 400: invalid image reference in payload",
            true,
        ),
        ("non-http", "connection reset by peer", true),
        (
            "image-no-refs",
            "provider returned HTTP 400: image input is not supported",
            false,
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut agent = Agent::new(
            Box::new(PlainFailureModel {
                calls: calls.clone(),
                error: error.into(),
            }),
            vec![],
        );
        agent.restore_history(vec![
            Message::User {
                content: "look".into(),
                images: if with_images {
                    vec![image_part("hash-plain")]
                } else {
                    vec![]
                },
                audios: Vec::new(),
                videos: Vec::new(),
            }
            .into(),
        ]);
        let (runner, handle) = SessionRunner::new(
            agent,
            SessionStore::Jsonl,
            temp.path().into(),
            session.into(),
            IdlePolicy::FinishWhenIdle,
        );
        let task = runner.start(Some("follow-up".into()));
        let mut status = handle.status();
        let result =
            wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
        assert!(
            matches!(
                &result,
                SessionStatus::Finished(SessionResult::Failed(text))
                    if !text.contains("image-free retry failed")
            ),
            "{session}: no degradation retry may run: {result:?}"
        );
        assert_eq!(calls.lock().unwrap().len(), 1, "{session}");
        task.join().await.unwrap();
    }
}

#[tokio::test]
async fn subagent_image_rejection_recovery_does_not_finish_failed() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ImageRejectingModel {
            calls: calls.clone(),
            rejections: 1,
            replies: VecDeque::from([assistant_reply("subagent recovered")]),
            retry_gate: None,
        }),
        vec![],
    );
    agent.restore_history(vec![
        Message::User {
            content: "single task with an image".into(),
            images: vec![image_part("hash-subagent")],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    // Subagents run FinishWhenIdle: a successful recovery must end the
    // session Completed, never Finished(Failed).
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "image-subagent".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("go".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("subagent recovered".into())))
    );
    assert_eq!(calls.lock().unwrap().len(), 2);
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "image-subagent")
        .await
        .unwrap();
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Error { .. }))
    );
    task.join().await.unwrap();
}

#[tokio::test]
async fn compaction_image_rejection_recovers_with_retained_provenance_intact() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ImageRejectingModel {
            calls: calls.clone(),
            rejections: 1,
            replies: VecDeque::from([
                assistant_reply("summary of the earlier conversation"),
                assistant_reply("after compaction done"),
            ]),
            retry_gate: None,
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    // The replaced prefix and the retained tail both reference the SAME
    // image hash, so the cached omission applies to the retained copy on
    // later regular calls while the persisted `retained` stays untouched.
    let mut history: Vec<SessionEntry> = (0..12)
        .flat_map(|i| {
            [
                SessionEntry::from(Message::User {
                    content: format!("filler task {i}"),
                    images: if i == 0 {
                        vec![image_part("hash-retained")]
                    } else {
                        vec![]
                    },
                    audios: Vec::new(),
                    videos: Vec::new(),
                }),
                SessionEntry::from(Message::Assistant(AssistantMessage {
                    content: Some(format!("filler answer {i}")),
                    tool_calls: Vec::new(),
                    reasoning: None,
                })),
            ]
        })
        .collect();
    history.extend([
        Message::User {
            content: "old question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("old answer".into()),
            tool_calls: Vec::new(),
            reasoning: None,
        })
        .into(),
        Message::User {
            content: "current question".into(),
            images: vec![image_part("hash-retained")],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    agent.restore_history(history);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "image-compaction".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    handle.compact();
    let task = runner.start(None);
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::Display(text) if text.starts_with("compacted:")
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;

    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "rejected compaction + one retry");
        assert!(
            has_any_image(&calls[0]),
            "the rejected summarization request carried the image"
        );
        assert!(!has_any_image(&calls[1]));
        let retry = &calls[1];
        assert!(
            matches!(
                retry.last(),
                Some(Message::User { content, .. })
                    if content.starts_with("Summarize the earlier conversation.")
            ),
            "the summarization instruction stays last"
        );
        assert_eq!(
            retry.get(retry.len() - 2),
            Some(&Message::User {
                content: immediate_recovery_notice(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }),
            "the recovery notice precedes the summarization instruction"
        );
    }
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "image-compaction")
        .await
        .unwrap();
    let compaction = loaded
        .entries
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Compaction {
                retained,
                current_prompt_at,
                no_current_prompt,
                ..
            } => Some((retained, current_prompt_at, no_current_prompt)),
            _ => None,
        })
        .expect("compaction committed");
    let (retained, current_prompt_at, no_current_prompt) = compaction;
    assert!(
        retained.iter().any(|message| matches!(
            message,
            Message::User { images, .. } if images.iter().any(|image| image.hash == "hash-retained")
        )),
        "retained keeps its image references: {retained:?}"
    );
    assert_eq!(
        *current_prompt_at,
        Some(19),
        "the retained-tail provenance is unchanged"
    );
    assert!(!no_current_prompt);
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Error { .. })),
        "a recovered compaction failure is not durable"
    );

    // The later regular request filters the retained image via the cached
    // omission set (same hash) and carries the cached notice.
    handle.prompt("after compaction");
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::AssistantText(text) if text == "after compaction done"
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(!has_any_image(&calls[2]));
    assert!(
        calls[2].iter().any(|message| matches!(
            message,
            Message::User { content, .. }
                if content.starts_with("[compacted summary of earlier conversation]")
        )),
        "the compaction summary is part of the resumed context"
    );
    assert_eq!(
        calls[2].last(),
        Some(&Message::User {
            content: CACHED_RECOVERY_NOTICE.into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        })
    );
    drop(calls);
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn cancel_during_the_image_free_retry_preserves_queued_work() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(ImageRejectingModel {
            calls: calls.clone(),
            rejections: 1,
            replies: VecDeque::from([
                assistant_reply("after cancel"),
                assistant_reply("reaction done"),
            ]),
            retry_gate: Some((entered.clone(), release.clone())),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "image-cancel".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    handle.prompt_with_image("look", image_part("hash-cancel"));
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the image-free retry starts");
    // Queue a prompt and an agent message, then cancel the in-flight retry.
    // The Cancel releases the blocked retry (its model future is dropped),
    // so both queued commands must survive into the following turns.
    handle.prompt("queued after cancel");
    handle
        .send_agent_message("test".into(), "notice body".into())
        .unwrap();
    handle.cancel();
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::AssistantText(text) if text == "reaction done"
        ) {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(!matches!(*status.borrow(), SessionStatus::Finished(_)));
    {
        let calls = calls.lock().unwrap();
        // reject, cancelled retry, queued-prompt turn, one reaction request
        // for the committed agent message (the flag was armed once).
        assert_eq!(
            calls.len(),
            4,
            "queued commands survive the cancelled retry: {calls:?}"
        );
        assert!(!has_any_image(&calls[1]));
        assert_eq!(
            calls[1].last(),
            Some(&Message::User {
                content: immediate_recovery_notice(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            })
        );
        assert!(calls[2].iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content == "queued after cancel"
        )));
        assert!(calls[3].iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content.contains("notice body")
        )));
    }
    assert!(handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::UserPrompt { text, .. } if text == "queued after cancel"
    )));
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn web_attach_maps_unlocated_error_boundary_to_returned_entry_offset() {
    let temp = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::new(),
        }),
        Vec::new(),
    );
    agent.apply_entry_located(
        Message::User {
            content: "user".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        None,
    );
    agent.apply_entry(SessionEntry::Error {
        text: "fallback".into(),
    });
    agent.apply_entry_located(
        Message::Assistant(AssistantMessage {
            content: Some("assistant".into()),
            tool_calls: Vec::new(),
            reasoning: None,
        })
        .into(),
        None,
    );
    let (runner, _) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "mapped-boundary".into(),
        IdlePolicy::WaitForInput,
    );
    {
        let mut shared = runner.shared.lock().unwrap();
        shared.set_history_boundary(2);
        shared.emit_presentation(AgentEvent::Error("fallback".into()));
    }
    runner.prepare_web_attach();
    let (reply, rx) = tokio::sync::oneshot::channel();
    respond_web_attach_shared(&runner.shared, reply);
    let attach = rx.await.unwrap();
    assert_eq!(attach.entries.len(), 2);
    assert_eq!(attach.replay[0].head_boundary, Some(1));
}

#[tokio::test]
async fn web_head_keeps_logical_boundary_when_unlocated_error_is_in_tail() {
    let mut agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::new(),
        }),
        Vec::new(),
    );
    for i in 0..201 {
        agent.apply_entry(
            Message::User {
                content: format!("u{i}"),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }
            .into(),
        );
    }
    // This Error has no physical location but remains a logical tail entry.
    agent.apply_entry(SessionEntry::Error {
        text: "fallback".into(),
    });
    let (entries, locations, cursor, _cursor_session, start, end, _) =
        agent.web_head_page(200, true);
    assert_eq!((start, end), (2, 202));
    assert_eq!(entries.len(), 199);
    assert_eq!(locations.len(), 199);
    assert!(
        cursor.is_none(),
        "unlocated logical boundary cannot invent a cursor"
    );
    assert!(
        entries
            .iter()
            .all(|entry| !matches!(entry, SessionEntry::Error { .. }))
    );
}

/// A head-only resume of a session whose OWN compaction opened the head
/// records a cursor tagged with the session itself. The published web page must
/// normalize that to "no ancestor" (`None`): otherwise the client treats it as a
/// fork ancestor and refuses to drain the child-bound gap on reconnect. A real
/// ancestor owner is preserved.
#[tokio::test]
async fn web_attach_normalizes_a_self_owned_older_cursor_and_keeps_an_ancestor() {
    let temp = tempfile::tempdir().unwrap();
    let (mut runner, _handle) = SessionRunner::new(
        Agent::new(
            Box::new(ScriptedAssistantModel {
                replies: VecDeque::new(),
            }),
            Vec::new(),
        ),
        SessionStore::Jsonl,
        temp.path().into(),
        "self-owner".into(),
        IdlePolicy::WaitForInput,
    );
    // A head-only history: its own compaction opens it, so the route points at
    // the SAME session.
    runner.agent.restore_located(
        vec![
            SessionEntry::Compaction {
                summary: "head summary".into(),
                retained: vec![],
                current_prompt_at: None,
                no_current_prompt: false,
            },
            Message::User {
                content: "own".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }
            .into(),
        ],
        vec![None, None],
    );
    runner.agent.set_older_route(Some(("self-owner".into(), 0)));
    runner.prepare_web_attach();
    let (reply, rx) = tokio::sync::oneshot::channel();
    respond_web_attach_shared(&runner.shared, reply);
    let attach = rx.await.unwrap();
    assert_eq!(
        attach.next_before_seq,
        Some(0),
        "the cursor itself is real: rows exist below the head"
    );
    assert_eq!(
        attach.next_older_session, None,
        "an own-session owner is normalized to `None`, never reported as an ancestor"
    );

    // A genuine ancestor owner survives normalization.
    runner
        .agent
        .set_older_route(Some(("ancestor-session".into(), 7)));
    runner.prepare_web_attach();
    let (reply, rx) = tokio::sync::oneshot::channel();
    respond_web_attach_shared(&runner.shared, reply);
    let attach = rx.await.unwrap();
    assert_eq!(attach.next_before_seq, Some(7));
    assert_eq!(
        attach.next_older_session.as_deref(),
        Some("ancestor-session")
    );
}

/// The published live Web bootstrap payload must WIDEN like the historical
/// `/history` head page: on a seq backend the frozen head starts right after the
/// previous compaction, so the rows the newest compaction summarized reach the
/// client instead of surviving only as its provider-projection `retained` tail.
/// The cursor is the MINIMUM seq of that interval.
#[tokio::test]
async fn web_attach_bootstrap_widens_the_head_to_the_previous_compaction() {
    let temp = tempfile::tempdir().unwrap();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(
            temp.path()
                .join("sessions.db")
                .to_string_lossy()
                .into_owned(),
        ),
    };
    let store = SessionStore::connect(&backend, temp.path(), "bootstrap-widen")
        .await
        .unwrap();
    let (mut runner, _handle) = SessionRunner::new(
        Agent::new(
            Box::new(ScriptedAssistantModel {
                replies: VecDeque::new(),
            }),
            Vec::new(),
        ),
        store,
        temp.path().into(),
        "bootstrap-widen".into(),
        IdlePolicy::WaitForInput,
    );
    let compaction = |summary: &str| SessionEntry::Compaction {
        summary: summary.into(),
        retained: vec![Message::User {
            content: "retained".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }],
        current_prompt_at: None,
        no_current_prompt: true,
    };
    let user = |text: &str| {
        SessionEntry::from(Message::User {
            content: text.into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        })
    };
    // seqs: q0=0, c1=1, q1=2, c2=3, q2=4.
    let history = [
        user("q0"),
        compaction("c1"),
        user("q1"),
        compaction("c2"),
        user("q2"),
    ];
    for (seq, entry) in history.iter().cloned().enumerate() {
        runner.agent.apply_entry_located(
            entry,
            Some(crate::session_store::EntryLocation {
                backend: "sqlite",
                fingerprint: "f".repeat(64),
                backend_fp: "b".repeat(32),
                session: "bootstrap-widen".into(),
                key: crate::session_store::LocatedKey::Sqlite {
                    seq: seq as i64,
                    event_time_us: 1_000 + seq as i64,
                },
                entry_hash: String::new(),
            }),
        );
    }

    runner.prepare_web_attach();
    let (reply, rx) = tokio::sync::oneshot::channel();
    respond_web_attach_shared(&runner.shared, reply);
    let attach = rx.await.unwrap();
    assert_eq!(
        attach.entries,
        history[2..].to_vec(),
        "the bootstrap head starts after the PREVIOUS compaction"
    );
    assert_eq!(attach.locations.len(), attach.entries.len());
    assert_eq!(
        attach.next_before_seq,
        Some(2),
        "minimum seq of the widened interval"
    );
    assert!(attach.next_older_session.is_none());
}

/// The boundary map runs to the FROZEN LOGICAL END, so a presentation event
/// emitted after the last SELECTED row (its logical boundary is past them) still
/// replays exactly once, at the final returned-entry offset.
#[tokio::test]
async fn web_attach_replays_a_trailing_display_after_the_selected_rows() {
    let temp = tempfile::tempdir().unwrap();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(
            temp.path()
                .join("sessions.db")
                .to_string_lossy()
                .into_owned(),
        ),
    };
    let store = SessionStore::connect(&backend, temp.path(), "trailing-display")
        .await
        .unwrap();
    let (mut runner, _handle) = SessionRunner::new(
        Agent::new(
            Box::new(ScriptedAssistantModel {
                replies: VecDeque::new(),
            }),
            Vec::new(),
        ),
        store,
        temp.path().into(),
        "trailing-display".into(),
        IdlePolicy::WaitForInput,
    );
    // 206 rows: display is `[6..=205, 0..=5]`, so the newest 200 PHYSICAL keys
    // are displayed FIRST and the six lowest seqs display last — the head page
    // (limit 200) selects display 0..200 and leaves 200..206 trailing.
    let total = 206usize;
    for index in 0..total {
        let (seq, event_time_us) = if index < 200 {
            (index as i64 + 6, 1_000 + index as i64)
        } else {
            (index as i64 - 200, 5_000 + index as i64)
        };
        runner.agent.apply_entry_located(
            SessionEntry::from(Message::User {
                content: format!("row{index}"),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }),
            Some(crate::session_store::EntryLocation {
                backend: "sqlite",
                fingerprint: "f".repeat(64),
                backend_fp: "b".repeat(32),
                session: "trailing-display".into(),
                key: crate::session_store::LocatedKey::Sqlite { seq, event_time_us },
                entry_hash: String::new(),
            }),
        );
    }
    assert_eq!(runner.agent.history().len(), total);
    {
        let mut shared = runner.shared.lock().unwrap();
        shared.set_history_boundary(total - 1);
        shared.emit_presentation(AgentEvent::Display("trailing display".into()));
    }

    runner.prepare_web_attach();
    let (reply, rx) = tokio::sync::oneshot::channel();
    respond_web_attach_shared(&runner.shared, reply);
    let attach = rx.await.unwrap();
    assert_eq!(attach.entries.len(), 200, "the head stays bounded");
    let displays: Vec<_> = attach
        .replay
        .iter()
        .filter(|item| matches!(item.event, AgentEvent::Display(_)))
        .collect();
    assert_eq!(displays.len(), 1, "replayed exactly once, not dropped");
    assert!(displays[0].transient);
    assert_eq!(
        displays[0].head_boundary,
        Some(attach.entries.len()),
        "mapped past the selected rows to the final returned-entry offset"
    );
}

#[tokio::test]
async fn web_attach_replays_only_transients_in_the_head_history_range() {
    let temp = tempfile::tempdir().unwrap();
    let (mut runner, _handle) = SessionRunner::new(
        Agent::new(
            Box::new(ScriptedAssistantModel {
                replies: VecDeque::new(),
            }),
            Vec::new(),
        ),
        SessionStore::Jsonl,
        temp.path().into(),
        "head-range".into(),
        IdlePolicy::WaitForInput,
    );
    // An early presentation event is outside a later 200-entry head. Two
    // later events retain their physical/logical order inside that head.
    runner.agent.apply_entry(
        Message::User {
            content: "old".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    );
    runner
        .shared
        .lock()
        .unwrap()
        .set_history_boundary(runner.agent.history().len());
    runner
        .shared
        .lock()
        .unwrap()
        .emit_presentation(AgentEvent::Notice("old-notice".into()));
    for i in 0..205 {
        runner.agent.apply_entry(
            Message::User {
                content: format!("u{i}"),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }
            .into(),
        );
        if i == 10 || i == 100 {
            let mut shared = runner.shared.lock().unwrap();
            shared.set_history_boundary(runner.agent.history().len());
            shared.emit_presentation(AgentEvent::Notice(format!("head-notice-{i}")));
        }
    }
    runner.prepare_web_attach();
    let (reply, rx) = tokio::sync::oneshot::channel();
    respond_web_attach_shared(&runner.shared, reply);
    let attach = rx.await.unwrap();
    let notices: Vec<_> = attach
        .replay
        .into_iter()
        .filter_map(|item| match item.event {
            AgentEvent::Notice(text) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(notices, vec!["head-notice-10", "head-notice-100"]);
}

#[tokio::test]
async fn compaction_usage_marker_waits_for_a_fresh_regular_usage() {
    let temp = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(
        Box::new(UsageSequenceModel { calls: 0 }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    // A compactable transcript up front: the two regular turns below are
    // about the usage marker, not about reaching a compactable length.
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "usage-marker".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, _) = handle.attach();
    let task = runner.start(Some("start".into()));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !matches!(live.recv().await.unwrap(), AgentEvent::AssistantText(_)) {}
    })
    .await
    .expect("first regular turn emitted AssistantText");
    let mut boundary = handle.status();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut boundary, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "turn reaches idle: status={:?} events={:?}",
            *handle.status().borrow(),
            handle.snapshot()
        )
    });
    assert!(!handle.shared.lock().unwrap().usage_pre_compaction);

    // The second normal answer makes the first turn compactable.
    handle.prompt("second");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !matches!(live.recv().await.unwrap(), AgentEvent::AssistantText(_)) {}
    })
    .await
    .expect("second regular turn emitted AssistantText");
    let mut boundary = handle.status();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut boundary, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "turn reaches idle: status={:?} events={:?}",
            *handle.status().borrow(),
            handle.snapshot()
        )
    });
    handle.compact();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !matches!(live.recv().await.unwrap(), AgentEvent::Display(ref text) if text.starts_with("compacted: ")) {}
    }).await.expect("compact emitted its durable display projection");
    let mut boundary = handle.status();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut boundary, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "turn reaches idle: status={:?} events={:?}",
            *handle.status().borrow(),
            handle.snapshot()
        )
    });
    assert!(
        handle.shared.lock().unwrap().usage_pre_compaction,
        "compact without usage marks pre-compaction"
    );

    handle.prompt("regular without usage");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !matches!(live.recv().await.unwrap(), AgentEvent::AssistantText(_)) {}
    })
    .await
    .expect("usage-less regular turn emitted AssistantText");
    let mut boundary = handle.status();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut boundary, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "turn reaches idle: status={:?} events={:?}",
            *handle.status().borrow(),
            handle.snapshot()
        )
    });
    assert!(
        handle.shared.lock().unwrap().usage_pre_compaction,
        "regular None must not clear marker"
    );
    handle.prompt("regular with usage");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !matches!(live.recv().await.unwrap(), AgentEvent::AssistantText(_)) {}
    })
    .await
    .expect("usage-bearing regular turn emitted AssistantText");
    let mut boundary = handle.status();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut boundary, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "turn reaches idle: status={:?} events={:?}",
            *handle.status().borrow(),
            handle.snapshot()
        )
    });
    assert!(
        !handle.shared.lock().unwrap().usage_pre_compaction,
        "fresh regular usage clears marker"
    );
    drop(task);
}

#[tokio::test]
async fn cancel_then_web_attach_resolves_before_idle_or_terminal_wait() {
    for policy in [IdlePolicy::WaitForInput, IdlePolicy::FinishWhenIdle] {
        let temp = tempfile::tempdir().unwrap();
        let (agent, entered, _release) = controlled(vec![Ok("late".into())], true);
        let (runner, handle) = SessionRunner::new(
            agent,
            SessionStore::Jsonl,
            temp.path().into(),
            format!("cancel-attach-{policy:?}"),
            policy,
        );
        let task = runner.start(Some("start".into()));
        entered.notified().await;
        handle.cancel();
        let attach = tokio::time::timeout(std::time::Duration::from_secs(1), handle.web_attach())
            .await
            .expect("Cancel followed by attach resolves at the release safe point")
            .expect("runner attached");
        assert!(attach.entries.iter().any(|entry| matches!(entry,
            SessionEntry::Message { message: Message::User { content, .. } } if content == "start")));
        if policy == IdlePolicy::FinishWhenIdle {
            let mut status = handle.status();
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while !matches!(*status.borrow(), SessionStatus::Finished(_)) {
                    status.changed().await.unwrap();
                }
            })
            .await
            .expect("terminal runner finishes after serving attach");
        }
        drop(task);
    }
}

#[tokio::test]
async fn commit_error_fallback_emits_without_recursion_when_append_fails() {
    // No injectable failing store exists in this codebase (SessionStore is
    // a plain enum with no test seam, and the task forbids inventing one),
    // so the fallback is exercised with a real JSONL store whose target
    // path is a directory: every append fails, including the Error entry
    // append. commit_error must still fan out the AgentEvent::Error, must
    // not retry or recurse (exactly one event, task completes), and the
    // session still finalizes as Failed.
    let temp = tempfile::tempdir().unwrap();
    // `session_path` resolves to `<root>/.e-agent/sessions/<name>.jsonl`;
    // pre-create a DIRECTORY at that path so OpenOptions::append fails.
    let sessions_dir = temp.path().join(".e-agent/sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::create_dir_all(sessions_dir.join("fallback.jsonl")).unwrap();

    let (agent, _, _) = controlled(vec![Err(anyhow::anyhow!("store broken"))], false);
    let (mut runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "fallback".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, status) = handle.attach();
    let commands = handle.commands.clone();
    let (attach_tx, attach_rx) = tokio::sync::oneshot::channel();
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    runner.before_finalize = Some(Box::new(move || {
        // Queue the attach synchronously while the runner is still open;
        // finalization must service this received terminal-safe command.
        commands.send(SessionCommand::WebAttach(reply_tx)).unwrap();
        tokio::spawn(async move {
            let _ = attach_tx.send(reply_rx.await.map_err(|_| ()));
        });
    }));
    let task = runner.start(Some("initial".into()));
    // The prompt append fails -> terminate(Failed) -> commit_error append
    // also fails -> fallback emit. Exactly one Error event, then finish.
    let mut errors = 0;
    loop {
        if let AgentEvent::Error(_) = live.recv().await.unwrap() {
            errors += 1;
        }
        if errors == 1 {
            break;
        }
    }
    assert_eq!(errors, 1, "fallback emits the error exactly once");
    // The unlocated Agent-history Error is presentation-owned on bootstrap,
    // not also part of the physical head.
    let attach = tokio::time::timeout(std::time::Duration::from_secs(1), attach_rx)
        .await
        .expect("finalization hook receives attach")
        .expect("attach sender lives")
        .expect("terminal-safe attach");
    let head_errors = attach
        .entries
        .iter()
        .filter(|entry| matches!(entry, SessionEntry::Error { .. }))
        .count();
    let replay_errors = attach
        .replay
        .iter()
        .filter(|item| matches!(item.event, AgentEvent::Error(_)))
        .count();
    assert_eq!(
        head_errors + replay_errors,
        1,
        "fallback error appears exactly once in bootstrap"
    );
    assert!(matches!(
        *status.borrow(),
        SessionStatus::Finished(SessionResult::Failed(_))
    ));
    task.join().await.unwrap();
}

#[tokio::test]
async fn prompt_queued_during_failed_model_call_runs_next_turn() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, release) = recovering_agent(
        vec![
            Err(anyhow::anyhow!("model boom")),
            Ok(AssistantMessage {
                content: Some("recovered".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
        ],
        true,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "queued-during-failure".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("initial".into()));
    entered.notified().await;
    handle.prompt("queued during failure");
    assert!(handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::PromptQueued(text) if text == "queued during failure"
    )));
    release.notify_one();

    // Failure surfaces as an Error event, then the queued prompt automatically
    // opens a new turn that succeeds.
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::Error(text) if text.contains("model call failed")
        ) {
            break;
        }
    }
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::UserPrompt { text, .. } if text == "queued during failure" => break,
            AgentEvent::Error(_) => panic!("second turn failed"),
            _ => {}
        }
    }
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "recovered" => break,
            AgentEvent::Error(_) => panic!("second turn failed"),
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(!matches!(*status.borrow(), SessionStatus::Finished(_)));

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "queued-during-failure")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, .. }
        } if content == "queued during failure"
    )));
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Assistant(message)
        } if message.content.as_deref() == Some("recovered")
    )));
    assert!(!loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool { .. }
        }
    )));
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn prompt_after_finished_has_no_projection_or_persistence() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, _, _) = controlled(vec![Ok("answer".into())], false);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "finished-prompt".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("initial".into()));
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    while live.try_recv().is_ok() {}
    let before = handle.snapshot();

    handle.prompt("too late");

    assert_eq!(handle.snapshot(), before);
    assert!(live.try_recv().is_err());
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "finished-prompt")
        .await
        .unwrap();
    assert!(!loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message { message: Message::User { content, .. } }
            if content == "too late"
    )));
    task.join().await.unwrap();
}

#[tokio::test]
async fn queued_handle_prompt_is_transient_until_consumed() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, release) = controlled(vec![Ok("first".into()), Ok("second".into())], true);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "prompt-projection".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, _) = handle.attach();
    let task = runner.start(Some("initial".into()));
    entered.notified().await;
    handle.prompt("queued while busy");

    loop {
        if matches!(live.recv().await.unwrap(), AgentEvent::PromptQueued(text) if text == "queued while busy")
        {
            break;
        }
    }
    assert!(!handle.snapshot().iter().any(
        |event| matches!(event, AgentEvent::UserPrompt { text, .. } if text == "queued while busy")
    ));

    release.notify_one();
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        handle
            .snapshot()
            .iter()
            .filter(
                |event| matches!(event, AgentEvent::UserPrompt { text, .. } if text == "queued while busy")
            )
            .count(),
        1
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "prompt-projection")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message { message: Message::User { content, .. } }
            if content == "queued while busy"
    )));
    task.join().await.unwrap();
}

#[tokio::test]
async fn consumed_queue_is_not_replayed_by_repeated_web_attach() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, release) = controlled(vec![Ok("first".into()), Ok("second".into())], true);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "queue-web".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("initial".into()));
    entered.notified().await;
    handle.prompt("queued while busy");
    release.notify_one();
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    let first = handle.web_attach().await.expect("first attach");
    let second = handle.web_attach().await.expect("second attach");
    for attach in [&first, &second] {
        // The frozen post-turn head owns the consumed prompt. No stale queue
        // projection crosses the boundary, so repeated attaches start empty.
        assert!(!attach.replay.iter().any(|item| matches!(
            item.event,
            AgentEvent::PromptQueued(_) | AgentEvent::PromptConsumed
        )));
    }
    drop(task);
}

#[tokio::test]
async fn prompt_and_compact_pending_order_is_fifo() {
    for prompt_first in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let replies = if prompt_first {
            vec![Ok("answer".into()), Ok("The user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on.".into())]
        } else {
            vec![Ok("The user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on.".into()), Ok("answer".into())]
        };
        let (mut agent, _, _) = controlled(replies, false);
        history_for_compaction(&mut agent);
        let session = if prompt_first {
            "prompt-compact"
        } else {
            "compact-prompt"
        };
        let (runner, handle) = SessionRunner::new(
            agent,
            SessionStore::Jsonl,
            temp.path().into(),
            session.into(),
            IdlePolicy::FinishWhenIdle,
        );
        if prompt_first {
            handle.prompt("queued prompt");
            handle.compact();
        } else {
            handle.compact();
            handle.prompt("queued prompt");
        }
        let task = runner.start(None);
        let mut status = handle.status();
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;

        let loaded = SessionStore::Jsonl
            .load(temp.path(), session)
            .await
            .unwrap();
        let prompt = loaded
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    SessionEntry::Message { message: Message::User { content, .. } }
                        if content == "queued prompt"
                )
            })
            .unwrap();
        let compact = loaded
                .entries
                .iter()
                .position(|entry| matches!(entry, SessionEntry::Compaction { summary, .. } if summary == "The user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on."))
                .unwrap();
        assert_eq!(prompt < compact, prompt_first);
        task.join().await.unwrap();
    }
}

#[tokio::test]
async fn get_context_usage_saturates_extreme_utilization() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "usage".into(),
                            name: "get_context_usage".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: u64::MAX,
                        ..Default::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![Box::new(crate::tools::GetContextUsage)],
    );
    let (mut runner, _) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "usage-extreme".into(),
        IdlePolicy::FinishWhenIdle,
    );
    runner.agent.set_context_window(1);
    runner.start(Some("start".into())).join().await.unwrap();
    let entries = SessionStore::Jsonl
        .load(temp.path(), "usage-extreme")
        .await
        .unwrap()
        .entries;
    let usage: serde_json::Value = entries
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::Tool { name, content, .. },
            } if name == "get_context_usage" => serde_json::from_str(content).ok(),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage["observed_headroom_tokens"], 0);
    assert_eq!(usage["utilization_percent"], u64::MAX);
}

#[tokio::test]
async fn get_context_usage_reports_previous_regular_usage_in_a_mixed_batch() {
    let temp = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "usage".into(),
                                name: "get_context_usage".into(),
                                arguments: "{}".into(),
                            },
                            ToolCall {
                                id: "request".into(),
                                name: "request_compaction".into(),
                                arguments: "{}".into(),
                            },
                        ],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 150,
                        ..Default::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 10,
                        ..Default::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![
            Box::new(crate::tools::GetContextUsage),
            Box::new(crate::tools::RequestCompaction),
        ],
    );
    history_for_compaction(&mut agent);
    let (mut runner, _) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "context-usage".into(),
        IdlePolicy::FinishWhenIdle,
    );
    runner.agent.set_context_window(100);
    runner.start(Some("start".into())).join().await.unwrap();
    let entries = SessionStore::Jsonl
        .load(temp.path(), "context-usage")
        .await
        .unwrap()
        .entries;
    let usage: serde_json::Value = entries
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::Tool { name, content, .. },
            } if name == "get_context_usage" => serde_json::from_str(content).ok(),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        usage,
        serde_json::json!({
            "context_window": 100, "last_reported_input_tokens": 150,
            "observed_headroom_tokens": 0, "utilization_percent": 150,
            "measurement": "previous_regular_request", "exact_for_next_request": false
        })
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::Compaction { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn auto_compaction_satisfies_request_compaction_without_a_second_summary() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "request".into(),
                            name: "request_compaction".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 80,
                        ..Default::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 1,
                        ..Default::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(crate::tools::RequestCompaction)],
    );
    agent.set_context_window(100);
    history_for_compaction(&mut agent);
    let (runner, _) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "auto-request".into(),
        IdlePolicy::FinishWhenIdle,
    );
    runner.start(Some("start".into())).join().await.unwrap();
    let entries = SessionStore::Jsonl
        .load(temp.path(), "auto-request")
        .await
        .unwrap()
        .entries;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::Compaction { .. }))
            .count(),
        1
    );
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Message { message: Message::Tool { name, content, is_error: false, synthetic: false, .. } } if name == "request_compaction" && content == "compaction request already satisfied by automatic compaction.")));
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "round, one auto summary, next round"
    );
}

#[tokio::test]
async fn request_compaction_pairs_every_call_then_compacts_once_after_the_batch() {
    let temp = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![
                        ToolCall {
                            id: "first".into(),
                            name: "keep_alive".into(),
                            arguments: "{}".into(),
                        },
                        ToolCall {
                            id: "request-1".into(),
                            name: "request_compaction".into(),
                            arguments: "{}".into(),
                        },
                        ToolCall {
                            id: "middle".into(),
                            name: "keep_alive".into(),
                            arguments: "{}".into(),
                        },
                        ToolCall {
                            id: "request-2".into(),
                            name: "request_compaction".into(),
                            arguments: "{}".into(),
                        },
                        ToolCall {
                            id: "last".into(),
                            name: "keep_alive".into(),
                            arguments: "{}".into(),
                        },
                    ],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some(
                        "Earlier work is summarized; continue with the next phase.".into(),
                    ),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        vec![
            Box::new(KeepAliveTool { sender: None }),
            Box::new(crate::tools::RequestCompaction),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, _handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "request-batch".into(),
        IdlePolicy::FinishWhenIdle,
    );
    runner.start(Some("start".into())).join().await.unwrap();

    let entries = SessionStore::Jsonl
        .load(temp.path(), "request-batch")
        .await
        .unwrap()
        .entries;
    let compact = entries
        .iter()
        .position(|entry| matches!(entry, SessionEntry::Compaction { .. }))
        .unwrap();
    let results: Vec<_> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry {
            SessionEntry::Message {
                message:
                    Message::Tool {
                        call_id,
                        name,
                        synthetic,
                        ..
                    },
            } => Some((index, call_id.as_str(), name.as_str(), *synthetic)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 5);
    assert!(
        results
            .iter()
            .all(|(index, _, _, synthetic)| *index < compact && !synthetic)
    );
    assert_eq!(
        results.iter().map(|(_, id, _, _)| *id).collect::<Vec<_>>(),
        vec!["first", "request-1", "middle", "request-2", "last"]
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::Compaction { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn request_compaction_is_superseded_by_queued_human_prompt_after_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "request".into(),
                                name: "request_compaction".into(),
                                arguments: "{}".into(),
                            },
                            ToolCall {
                                id: "sibling".into(),
                                name: "read_image".into(),
                                arguments: "{}".into(),
                            },
                        ],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("human handled".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(BlockingMarkerTool {
                entered: entered.clone(),
                release: release.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "request-superseded-prompt".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("start".into()));
    entered.notified().await;
    handle.prompt("human wins");
    release.notify_one();
    wait_for_log_event(&handle, |event| {
        matches!(event, AgentEvent::Display(text) if text == "compaction request superseded by queued human work")
    })
    .await;
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "human handled"),
    )
    .await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "request-superseded-prompt")
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry,
        SessionEntry::Message { message: Message::Tool { call_id, synthetic: false, .. } }
        if call_id == "request")));
    assert!(entries.iter().any(|entry| matches!(entry,
        SessionEntry::Message { message: Message::Tool { call_id, synthetic: false, .. } }
        if call_id == "sibling")));
    assert!(entries.iter().any(|entry| matches!(entry,
        SessionEntry::Message { message: Message::User { content, .. } }
        if content == "human wins")));
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. }))
    );
    assert_eq!(calls.lock().unwrap().len(), 2);
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn request_compaction_is_superseded_by_queued_goal_after_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![AssistantMessage {
                content: None,
                tool_calls: vec![
                    ToolCall {
                        id: "request".into(),
                        name: "request_compaction".into(),
                        arguments: "{}".into(),
                    },
                    ToolCall {
                        id: "sibling".into(),
                        name: "read_image".into(),
                        arguments: "{}".into(),
                    },
                ],
                reasoning: None,
            }]
            .into(),
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(BlockingMarkerTool {
                entered: entered.clone(),
                release: release.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "request-superseded-goal".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(Some("start".into()));
    entered.notified().await;
    assert!(handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Pause)));
    release.notify_one();
    wait_for_log_event(&handle, |event| {
        matches!(event, AgentEvent::Display(text) if text == "compaction request superseded by queued human work")
    })
    .await;
    wait_for_goal(
        &handle,
        |goal| matches!(goal, Some(goal) if goal.status == GoalStatus::Paused),
    )
    .await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "request-superseded-goal")
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry,
        SessionEntry::Message { message: Message::Tool { call_id, synthetic: false, .. } }
        if call_id == "request")));
    assert!(entries.iter().any(|entry| matches!(entry,
        SessionEntry::Message { message: Message::Tool { call_id, synthetic: false, .. } }
        if call_id == "sibling")));
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. }))
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn requested_compaction_singletask_resume_keeps_pair_and_summary_constraint() {
    let temp = tempfile::tempdir().unwrap();
    let summary =
        "Early constraint: preserve the required safety invariant. Tool work was summarized.";
    let mut agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "request".into(),
                        name: "request_compaction".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some(summary.into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        vec![Box::new(crate::tools::RequestCompaction)],
    )
    .with_compaction_mode(crate::agent::CompactionMode::SingleTask);
    let mut history = vec![
        Message::User {
            content: "Early constraint: preserve the required safety invariant.".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    for index in 0..22 {
        history.push(
            Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: format!("tool-{index}"),
                    name: "keep_alive".into(),
                    arguments: "{}".into(),
                }],
                reasoning: None,
            })
            .into(),
        );
        history.push(
            Message::Tool {
                call_id: format!("tool-{index}"),
                name: "keep_alive".into(),
                content: "ok".into(),
                images: vec![],
                is_error: false,
                synthetic: false,
                audios: Vec::new(),
            }
            .into(),
        );
    }
    agent.restore_history(history);
    let (runner, _) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "requested-single-task".into(),
        IdlePolicy::FinishWhenIdle,
    );
    runner.start(Some("".into())).join().await.unwrap();
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "requested-single-task")
        .await
        .unwrap()
        .entries;
    assert!(loaded.iter().any(|entry| matches!(entry, SessionEntry::Message { message: Message::Tool { name, synthetic: false, .. } } if name == "request_compaction")));
    assert!(loaded.iter().any(
        |entry| matches!(entry, SessionEntry::Compaction { summary: got, .. } if got == summary)
    ));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut resumed = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("next".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![],
    )
    .with_compaction_mode(crate::agent::CompactionMode::SingleTask);
    resumed.restore_history(loaded);
    resumed.complete_round(&[]).await.unwrap();
    let context = calls.lock().unwrap().pop().unwrap();
    assert!(context.iter().any(
        |message| matches!(message, Message::User { content, .. } if content.contains(summary))
    ));
    assert!(context.iter().any(|message| matches!(message, Message::Tool { call_id, name, synthetic: false, .. } if call_id == "request" && name == "request_compaction")));
    assert_eq!(repair_tool_pairs(context.clone()), context);
}

#[tokio::test]
async fn cancel_during_requested_compaction_keeps_request_result_and_queued_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut agent = Agent::new(
        Box::new(BlockOnCallModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "request".into(),
                        name: "request_compaction".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("summary".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("queued done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            call: 0,
            block: 2,
            entered: entered.clone(),
            release: release.clone(),
        }),
        vec![Box::new(crate::tools::RequestCompaction)],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "request-cancel".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("start".into()));
    entered.notified().await;
    handle.prompt("queued");
    handle.cancel();
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    task.join().await.unwrap();
    let entries = SessionStore::Jsonl
        .load(temp.path(), "request-cancel")
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Message { message: Message::Tool { name, synthetic: false, .. } } if name == "request_compaction")));
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. }))
    );
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Message { message: Message::User { content, .. } } if content == "queued")));
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::Message { message: Message::Tool { name, .. } } if name == "request_compaction"))
            .count(),
        1,
        "the cancelled requested compaction must not be retried"
    );
    drop(release);
}

#[tokio::test]
async fn invalid_request_compaction_arguments_pair_an_error_without_compacting() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "bad-request".into(),
                        name: "request_compaction".into(),
                        arguments: r#"{"tokens": 12}"#.into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        vec![Box::new(crate::tools::RequestCompaction)],
    );
    let (runner, _) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "invalid-request".into(),
        IdlePolicy::FinishWhenIdle,
    );
    runner.start(Some("start".into())).join().await.unwrap();
    let entries = SessionStore::Jsonl
        .load(temp.path(), "invalid-request")
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Message { message: Message::Tool { name, content, is_error: true, synthetic: false, .. } } if name == "request_compaction" && content == "request_compaction accepts no arguments")));
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. }))
    );
}

#[tokio::test]
async fn consecutive_compacts_are_not_folded() {
    let temp = tempfile::tempdir().unwrap();
    let (mut agent, _, _) = controlled(vec![Ok("The user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on.".into())], false);
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "two-compacts".into(),
        IdlePolicy::FinishWhenIdle,
    );
    handle.compact();
    handle.compact();
    let task = runner.start(None);
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;

    let snapshot = handle.snapshot();
    assert_eq!(
        snapshot
            .iter()
            .filter(
                |event| matches!(event, AgentEvent::Display(text) if text == "compacted: The user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on.")
            )
            .count(),
        1
    );
    assert_eq!(
            snapshot
                .iter()
                .filter(|event| matches!(event, AgentEvent::Error(text) if text.contains("nothing to compact")))
                .count(),
            1
        );
    task.join().await.unwrap();
}

#[tokio::test]
async fn completed_tool_result_is_committed_before_stale_cancel() {
    let temp = tempfile::tempdir().unwrap();
    let commands = Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "cancel_tool".into(),
                    arguments: "{}".into(),
                }],
                reasoning: None,
            }]
            .into(),
        }),
        vec![
            Box::new(CompletingWithCancelTool {
                commands: commands.clone(),
            }),
            // Keeps the background-completion channel open (see
            // `recovering_agent`).
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "tool-cancel".into(),
        IdlePolicy::FinishWhenIdle,
    );
    *commands.lock().unwrap() = Some(handle.commands.clone());
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("prompt".into()));
    // The tool result is committed before the racing release (Cancel) is
    // processed — the completed output is never lost. The release then
    // stops the turn: with nothing queued, the FinishWhenIdle session
    // finalizes Cancelled right here (no "cancelled but waiting forever"
    // intermediate state). The "turn cancelled" notice is emitted only
    // after the tool entry commit, so it pins the commit-before-cancel
    // order.
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::Display(text) if text == "turn cancelled"
        ) {
            break;
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(result, SessionStatus::Finished(SessionResult::Cancelled));
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "tool-cancel")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool { content, .. }
        } if content == "completed tool result"
    )));
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn mid_turn_auto_compact_before_tool_result_pairs_real_result() {
    // End-to-end race (d): the assistant tool_call is committed, then the
    // in-turn auto-compact fires BEFORE the tool executes. At that point
    // history holds the assistant without its result, so prepare_compaction
    // (via context() -> repair_tool_pairs) synthesizes an interrupted
    // placeholder, which is captured verbatim in the Compaction entry's
    // `retained` snapshot. Only afterwards does the real tool result get
    // committed — i.e. AFTER the Compaction entry. The final derived
    // context must skip the placeholder and pair the real result with its
    // tool_call: no orphan, no unpaired call (the 400-class malformation).
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "call-1".into(),
                            name: "keep_alive".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    // 80% of the 1000-token window: triggers the in-turn
                    // auto-compact right after the assistant is committed.
                    Some(Usage {
                        input_tokens: 800,
                        output_tokens: 10,
                    ..Default::default()

                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("The user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on.".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 900,
                        output_tokens: 20,
                    ..Default::default()

                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 100,
                        output_tokens: 5,
                    ..Default::default()

                    }),
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.set_context_window(1000);
    // Prior conversation so there is something before the current turn to
    // compact (prepare_compaction requires an assistant/tool message before
    // the retained user turn).
    let mut prior_history = vec![
        Message::User {
            content: "old question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("old answer".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    // Keep enough completed activity before the current prompt that the
    // second high-usage round has genuinely replaceable context after the
    // first compaction. Plain exchanges (no tool results) keep the retained
    // tail tool-free, so the only Tool message in the final context is the
    // real result of this turn's pending call.
    for index in 0..15 {
        prior_history.push(
            Message::User {
                content: format!("prior question {index}"),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }
            .into(),
        );
        prior_history.push(
            Message::Assistant(AssistantMessage {
                content: Some(format!("prior answer {index}")),
                tool_calls: vec![],
                reasoning: None,
            })
            .into(),
        );
    }
    agent.restore_history(prior_history);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "auto-compact-race".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("current question".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    // Live projection order must match what a refresh renders: history renders
    // `tool_calls` as part of the assistant entry, i.e. BEFORE the Compaction
    // entry, so the ToolCall projection is published with the assistant commit
    // and not (as before) during execution, where it landed after the
    // compaction divider. Published exactly once: a second publication in the
    // execution loop would duplicate the card in every live view.
    let log = handle.snapshot();
    let tool_call_at = log
        .iter()
        .position(|event| {
            matches!(event, AgentEvent::ToolCall { call_id: Some(id), .. } if id == "call-1")
        })
        .expect("the committed assistant's tool call is published");
    let compacted_at = log
        .iter()
        .position(
            |event| matches!(event, AgentEvent::Display(text) if text.starts_with("compacted: ")),
        )
        .expect("auto-compaction publishes its durable projection");
    assert!(
        tool_call_at < compacted_at,
        "tool call must be published before the compaction boundary: {log:?}"
    );
    assert_eq!(
        log.iter()
            .filter(|event| {
                matches!(event, AgentEvent::ToolCall { call_id: Some(id), .. } if id == "call-1")
            })
            .count(),
        1,
        "the tool call projection is published exactly once: {log:?}"
    );

    // Model calls: [0] first round, [1] compaction summary, [2] round after
    // the real result landed. The last context must be well-formed. The
    // guard is scoped so it is dropped before the awaited reload below.
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "expected round, compaction, round: {calls:?}"
        );
        let final_context = &calls[2];
        assert!(matches!(
            &final_context[0],
            Message::User { content, .. }
                if content == "[compacted summary of earlier conversation]\nThe user asked an earlier question and the assistant replied; the conversation then moved on to the latest request, which is still being worked on."
        ));
        // Placeholder skipped entirely: the only Tool message is the real
        // result, paired with its tool_call.
        assert!(
            !final_context
                .iter()
                .any(|m| matches!(m, Message::Tool { content, .. }
                if content == "[turn interrupted before a tool result was produced]"))
        );
        assert_eq!(
            final_context
                .iter()
                .filter(|m| matches!(m, Message::Tool { .. }))
                .count(),
            1
        );
        assert!(matches!(
            final_context.last().unwrap(),
            Message::Tool {
                call_id,
                name,
                content,
                is_error: false,
                synthetic: false,
                ..
            } if call_id == "call-1" && name == "keep_alive" && content.is_empty()
        ));
        // No orphan and no unpaired call: repairing the derived context is
        // a fixed point (a 400-class malformation would repair into
        // something different, dropping the orphan or flushing a
        // placeholder).
        assert_eq!(repair_tool_pairs(final_context.clone()), *final_context);
    }

    // The persisted log pins the race order: the Compaction entry's
    // retained snapshot holds the synthetic placeholder, and the real
    // result entry comes AFTER the Compaction entry.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "auto-compact-race")
        .await
        .unwrap();
    let compaction_index = loaded
        .entries
        .iter()
        .position(|entry| matches!(entry, SessionEntry::Compaction { .. }))
        .expect("auto-compact must persist a Compaction entry");
    assert!(matches!(
        &loaded.entries[compaction_index],
        SessionEntry::Compaction { retained, .. }
            if retained.iter().any(|m| matches!(
                m,
                Message::Tool { content, is_error: true, synthetic: true, .. }
                    if content == "[turn interrupted before a tool result was produced]"
            ))
    ));
    assert!(
        loaded.entries[compaction_index + 1..]
            .iter()
            .any(|entry| matches!(
                entry,
                SessionEntry::Message {
                    message: Message::Tool {
                        call_id,
                        name,
                        content,
                        is_error: false,
                        synthetic: false,
                        ..
                    }
                } if call_id == "call-1" && name == "keep_alive" && content.is_empty()
            ))
    );
}

#[tokio::test]
async fn successful_auto_compact_resets_latch_and_fires_again_on_next_big_round() {
    // Regression for the permanent auto-compact lockout: a SUCCESSFUL
    // compaction keeps the pre-compaction usage baseline
    // (refresh_context=false), so `record_usage`'s 80% reset condition can
    // never fire while the stale baseline stays ≥80%. The runner must clear
    // the `auto_compacted` latch on success (`clear_auto_compacted`); the
    // end of the NEXT regular round then re-evaluates the fresh baseline.
    // Model call plan (window 1000):
    //   [0] round 1 usage 800 (80%)          -> fires auto-compact #1
    //   [1] compaction #1 summary usage 900  (refresh=false, baseline stays 800)
    //   [2] round 2 usage 850 (still ≥80%)   -> must fire auto-compact #2 again
    //   [3] compaction #2 summary usage 900
    //   [4] round 3 usage 100 (<80%)         -> silent, final answer
    // Without the latch reset, round 2's check is suppressed: only 4 model
    // calls and a single compaction entry would be observed.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "call-1".into(),
                            name: "keep_alive".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 800,
                        output_tokens: 10,
                        ..Default::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("First compaction summary: the earlier exchange is condensed into this summary.".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 900,
                        output_tokens: 20,
                        ..Default::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: None,
                        // A materially large second activity batch makes
                        // the second compaction replace the completed first
                        // batch rather than becoming a short-turn no-op.
                        tool_calls: (0..21)
                            .map(|index| ToolCall {
                                id: format!("call-2-{index}"),
                                name: "keep_alive".into(),
                                arguments: "{}".into(),
                            })
                            .collect(),
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 850,
                        output_tokens: 10,
                        ..Default::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("Second compaction summary: the current turn is still large, so the conversation is compacted once more.".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 900,
                        output_tokens: 20,
                        ..Default::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 100,
                        output_tokens: 5,
                        ..Default::default()
                    }),
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.set_context_window(1000);
    // Prior conversation so there is something before the bounded retained
    // tail to compact: compaction replaces everything before the last 20
    // messages, so the replaced prefix needs its own assistant activity.
    let mut prior_history: Vec<SessionEntry> = (0..15)
        .flat_map(|index| {
            [
                SessionEntry::from(Message::User {
                    content: format!("prior question {index}"),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                }),
                SessionEntry::from(Message::Assistant(AssistantMessage {
                    content: Some(format!("prior answer {index}")),
                    tool_calls: vec![],
                    reasoning: None,
                })),
            ]
        })
        .collect();
    prior_history.extend([
        Message::User {
            content: "old question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("old answer".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ]);
    agent.restore_history(prior_history);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "auto-compact-relatch".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("current question".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            5,
            "expected round, compaction, round, compaction, round: {calls:?}"
        );
    }

    // Two persisted Compaction entries, and the FINAL round's derived
    // context opens with the second compaction's summary — proving the
    // second auto-compact ran on top of the first (its retained tail starts
    // at the current prompt, so the first summary lives in the compacted
    // earlier part, not in the second entry's retained slice).
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "auto-compact-relatch")
        .await
        .unwrap();
    let compactions: Vec<&SessionEntry> = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry, SessionEntry::Compaction { .. }))
        .collect();
    assert_eq!(compactions.len(), 2, "auto-compact must fire twice");
    {
        let calls = calls.lock().unwrap();
        assert!(matches!(
            &calls[4][0],
            Message::User { content, .. }
                if content.contains("Second compaction summary")
        ));
    }
}

#[tokio::test]
async fn in_flight_compaction_cancel_has_no_entry_or_projection() {
    let temp = tempfile::tempdir().unwrap();
    let (mut agent, entered, _) = controlled(vec![Ok("unused summary".into())], true);
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "compact-in-flight-cancel".into(),
        IdlePolicy::FinishWhenIdle,
    );
    handle.compact();
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    entered.notified().await;
    handle.cancel();
    // The in-flight compaction is preempted (released): no entry, no
    // projection. With nothing queued the FinishWhenIdle session finalizes
    // Cancelled right here — no "cancelled but waiting forever" state. The
    // "compaction cancelled" notice is emitted only after the operation is
    // dropped, pinning the order.
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::Display(text) if text == "compaction cancelled"
        ) {
            break;
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(result, SessionStatus::Finished(SessionResult::Cancelled));
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "compact-in-flight-cancel")
        .await
        .unwrap();
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. }))
    );
    // A cancel is a Notice, never an Error entry: nothing to audit-persist.
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Error { .. })),
        "cancelled compaction must not persist an Error entry: {loaded:?}"
    );
    assert!(
        !handle.snapshot().iter().any(
            |event| matches!(event, AgentEvent::Display(text) if text.starts_with("compacted:"))
        )
    );
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn completed_round_is_committed_before_stale_cancel() {
    let temp = tempfile::tempdir().unwrap();
    let commands = Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(CompletingWithCancelModel {
            reply: Some("completed answer".into()),
            commands: commands.clone(),
        }),
        // Keeps the background-completion channel open (see
        // `recovering_agent`).
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "round-cancel".into(),
        IdlePolicy::FinishWhenIdle,
    );
    *commands.lock().unwrap() = Some(handle.commands.clone());
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("prompt".into()));
    // The round completed naturally (final answer, no tool calls) and its
    // output is committed before the racing release is processed — the
    // completed result wins, so the session finalizes Completed, never
    // Cancelled, and no "turn cancelled" notice is emitted (nothing was
    // preempted).
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "completed answer" => break,
            AgentEvent::Display(text) if text == "turn cancelled" => {
                panic!("a completed round must not be reported as cancelled")
            }
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("completed answer".into())))
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "round-cancel")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message { message: Message::Assistant(message) }
            if message.content.as_deref() == Some("completed answer")
    )));
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn completed_compaction_is_committed_before_stale_cancel() {
    let temp = tempfile::tempdir().unwrap();
    let commands = Arc::new(Mutex::new(None));
    let mut agent = Agent::new(
        Box::new(CompletingWithCancelModel {
            reply: Some("The completed summary of the earlier conversation covers the earlier exchange between the user and the assistant; no unfinished work remains.".into()),
            commands: commands.clone(),
        }),
        // Keeps the background-completion channel open (see
        // `recovering_agent`).
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "compact-cancel".into(),
        IdlePolicy::FinishWhenIdle,
    );
    *commands.lock().unwrap() = Some(handle.commands.clone());
    handle.compact();
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    // The completed compaction is durably committed (projection notice
    // pinned) before the racing release is processed; the release then ends
    // the FinishWhenIdle session as Cancelled (no queued prompt) — the
    // committed compaction output is never lost.
    loop {
        if matches!(
            live.recv().await.unwrap(),
            AgentEvent::Display(text) if text == "compacted: The completed summary of the earlier conversation covers the earlier exchange between the user and the assistant; no unfinished work remains."
        ) {
            break;
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(result, SessionStatus::Finished(SessionResult::Cancelled));
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "compact-cancel")
        .await
        .unwrap();
    assert_eq!(
            loaded
                .entries
                .iter()
                .filter(|entry| matches!(entry, SessionEntry::Compaction { summary, .. } if summary == "The completed summary of the earlier conversation covers the earlier exchange between the user and the assistant; no unfinished work remains."))
                .count(),
            1
        );
    assert_eq!(
            handle
                .snapshot()
                .iter()
                .filter(|event| matches!(event, AgentEvent::Display(text) if text == "compacted: The completed summary of the earlier conversation covers the earlier exchange between the user and the assistant; no unfinished work remains."))
                .count(),
            1
        );
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn cancel_with_queued_message_keeps_processing_it() {
    // A Cancel command that interrupts a turn must not drop queued messages:
    // the runner re-queues them (wait_for_operation's pending batch) and the
    // next turn processes them normally.
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, _) = recovering_agent(
        vec![
            // Consumed by the blocked first call, never delivered.
            Ok(AssistantMessage {
                content: Some("interrupted".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
            Ok(AssistantMessage {
                content: Some("queued answer".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
        ],
        true,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "cancel-queued".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("prompt".into()));
    entered.notified().await;
    handle.prompt("queued before cancel");
    handle.cancel();

    // The queued prompt survives the cancel and opens a fresh turn.
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::UserPrompt { text, .. } if text == "queued before cancel" => break,
            AgentEvent::Error(_) => panic!("queued turn failed"),
            _ => {}
        }
    }
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "queued answer" => break,
            AgentEvent::Error(_) => panic!("queued turn failed"),
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("queued answer".into())))
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "cancel-queued")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message { message: Message::User { content, .. } }
            if content == "queued before cancel"
    )));
    task.join().await.unwrap();
}

#[tokio::test]
async fn natural_completion_of_finish_when_idle_still_finalizes() {
    // The fix only changes the Cancel-command path: a delegate subagent that
    // completes its turn with no queued work and no running background must
    // still finalize (Finished(Completed)) as before.
    let temp = tempfile::tempdir().unwrap();
    let (agent, _, _) = controlled(vec![Ok("done".into())], false);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "natural-complete".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("prompt".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "natural-complete")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message { message: Message::Assistant(message) }
            if message.content.as_deref() == Some("done")
    )));
    task.join().await.unwrap();
}

#[tokio::test]
async fn runner_commits_image_bearing_tool_and_strips_requests_without_vision() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "call-img".into(),
                            name: "read_image".into(),
                            arguments: r#"{"path":"pic.png"}"#.into(),
                        }],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(MarkerTool)],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "marker-novision".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("look".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    // Canonical persisted Tool entry keeps the summary AND the image
    // reference (no marker, no synthetic user message, no skip annotation
    // in history — that only appears on the non-vision request copy).
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "marker-novision")
        .await
        .unwrap();
    let tool = loaded
        .entries
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::Tool {
                    content, images, ..
                },
            } => Some((content.clone(), images.clone())),
            _ => None,
        })
        .unwrap();
    assert!(tool.0.starts_with("[image read: pic.png]"));
    assert!(!tool.0.contains("已跳过附加"));
    assert!(!tool.0.contains("__EA_IMAGE__"));
    assert_eq!(
        tool.1,
        vec![crate::agent::ImagePart {
            hash: "hash123".into(),
            mime: "image/png".into(),
        }]
    );
    assert!(handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::ToolResult { images, is_error: false, .. } if images == &tool.1
    )));
    // No synthetic user message ever.
    assert!(!loaded.entries.iter().any(|entry| match entry {
        SessionEntry::Message {
            message: Message::User { content, .. },
        } => content.starts_with("[image attached:"),
        _ => false,
    }));
    // And no UserPrompt event projected a synthetic image user.
    assert!(!handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::UserPrompt { text: prompt, .. } if prompt.starts_with("[image attached:")
    )));
    // The second model call saw no images (request copy stripped), with the
    // tool content text-degraded by the skip note.
    let calls = calls.lock().unwrap();
    assert!(
        calls[1]
            .iter()
            .all(|message| !matches!(message, Message::User { images, .. } if !images.is_empty()))
    );
    assert!(
        calls[1]
            .iter()
            .all(|message| !matches!(message, Message::Tool { images, .. } if !images.is_empty()))
    );
    assert!(calls[1].iter().any(|message| matches!(
        message,
        Message::Tool { content, .. } if content.contains("已跳过附加")
    )));
}

/// A tool whose result is far larger than the projection budget — the
/// durable-before-ref scenario for oversized persisted tool content.
struct HugeOutputTool;

#[async_trait]
impl Tool for HugeOutputTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "huge".into(),
            description: "returns a huge result".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::text(format!(
            "{}{}{}",
            "h".repeat(crate::output_receipt::PROJECTION_HEAD_BYTES),
            "MIDDLE-SECRET",
            "t".repeat(crate::output_receipt::PROJECTION_TAIL_BYTES)
        )))
    }
}

/// Durable-before-ref: a receipt only ever appears in a provider request
/// AFTER the oversized field was durably appended — the embedded `eout1`
/// ref must resolve against the persisted session file (never against
/// in-memory-only state), and the persisted field stays FULL.
#[tokio::test]
async fn runner_durable_before_ref_for_oversized_tool_content() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "call-huge".into(),
                            name: "huge".into(),
                            arguments: r#"{}"#.into(),
                        }],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(HugeOutputTool)],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "durable-ref".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("run it".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    // The persisted file holds the FULL tool result (lossless).
    let store = SessionStore::Jsonl;
    let loaded = store.load(temp.path(), "durable-ref").await.unwrap();
    let tool = loaded
        .entries
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::Tool { content, .. },
            } => Some(content.clone()),
            _ => None,
        })
        .unwrap();
    assert!(tool.contains("MIDDLE-SECRET"), "persisted field stays full");

    // The SECOND provider request carries the bounded projection with an
    // embedded receipt (the first request preceded the tool result).
    let bounded = {
        let requests = calls.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let bounded = requests[1]
            .iter()
            .find_map(|message| match message {
                Message::Tool { content, .. } if content.contains("ref=eout1.") => {
                    Some(content.clone())
                }
                _ => None,
            })
            .expect("second request must carry the bounded tool result with a receipt");
        assert!(bounded.starts_with(&"h".repeat(crate::output_receipt::PROJECTION_HEAD_BYTES)));
        assert!(bounded.ends_with(&"t".repeat(crate::output_receipt::PROJECTION_TAIL_BYTES)));
        assert!(!bounded.contains("MIDDLE-SECRET"));
        bounded
    };

    // The embedded receipt resolves against the DURABLY PERSISTED session
    // file (durable-before-ref): read the exact full field back.
    let ref_start = bounded.find("ref=eout1.").unwrap() + "ref=".len();
    let ref_end = bounded[ref_start..].find(']').unwrap() + ref_start;
    let receipt = &bounded[ref_start..ref_end];
    let parsed = crate::output_receipt::parse_ref(receipt).unwrap();
    let crate::output_receipt::OutputRef::Direct { entry_id, field } = parsed else {
        panic!("expected a direct short ref, got legacy: {receipt}");
    };
    assert_eq!(field, crate::output_receipt::FieldId::ToolContent);
    let bytes = store
        .read_field_direct(temp.path(), "durable-ref", entry_id, field)
        .await
        .unwrap();
    assert_eq!(
        bytes,
        tool.as_bytes(),
        "receipt reads the persisted full field"
    );
}

#[tokio::test]
async fn runner_commits_image_bearing_tool_with_vision_model() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(VisionScriptedContextCaptureModel(
            ScriptedContextCaptureModel {
                replies: vec![
                    (
                        AssistantMessage {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "call-img".into(),
                                name: "read_image".into(),
                                arguments: r#"{"path":"pic.png"}"#.into(),
                            }],
                            reasoning: None,
                        },
                        None,
                    ),
                    (
                        AssistantMessage {
                            content: Some("done".into()),
                            tool_calls: vec![],
                            reasoning: None,
                        },
                        None,
                    ),
                ]
                .into(),
                calls: calls.clone(),
            },
        )),
        vec![Box::new(MarkerTool)],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "marker-vision".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("look".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    // Persisted tool entry keeps the summary AND the image reference; no
    // synthetic user message follows it.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "marker-vision")
        .await
        .unwrap();
    let tool = loaded
        .entries
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::Tool {
                    content, images, ..
                },
            } => Some((content.clone(), images.clone())),
            _ => None,
        })
        .unwrap();
    assert!(tool.0.starts_with("[image read: pic.png]"));
    assert!(!tool.0.contains("__EA_IMAGE__"));
    assert!(!tool.0.contains("已跳过附加"));
    assert_eq!(
        tool.1,
        vec![crate::agent::ImagePart {
            hash: "hash123".into(),
            mime: "image/png".into(),
        }]
    );
    assert!(!loaded.entries.iter().any(|entry| match entry {
        SessionEntry::Message {
            message: Message::User { content, .. },
        } => content.starts_with("[image attached:"),
        _ => false,
    }));
    // The second model call saw the image on the Tool message.
    let calls = calls.lock().unwrap();
    assert!(calls[1].iter().any(|message| matches!(
        message,
        Message::Tool { images, .. } if !images.is_empty()
    )));
}

#[tokio::test]
async fn switch_to_non_vision_during_read_image_strips_request() {
    // Race: the session starts on a vision model, calls read_image, and the
    // user switches to a non-vision model WHILE the tool is executing. The
    // canonical history keeps the image-bearing Tool entry either way, but
    // the next (non-vision) model call — which simulates the wire vision
    // gate by erroring on image-bearing requests — must see a stripped
    // request and succeed.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let vision = GateScriptedModel {
        replies: vec![(
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-img".into(),
                    name: "read_image".into(),
                    arguments: r#"{"path":"pic.png"}"#.into(),
                }],
                reasoning: None,
            },
            None,
        )]
        .into(),
        calls: calls.clone(),
        vision: true,
        error_on_images: false,
    };
    let non_vision = GateScriptedModel {
        replies: vec![(
            AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            None,
        )]
        .into(),
        calls: calls.clone(),
        vision: false,
        error_on_images: true,
    };
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let agent = Agent::new(
        Box::new(vision),
        vec![Box::new(BlockingMarkerTool {
            entered: entered.clone(),
            release: release.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "switch-v2nv".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("look".into()));
    entered.notified().await;
    handle.switch_model("non-vision", Box::new(non_vision), None);
    release.notify_one();
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "switch-v2nv")
        .await
        .unwrap();
    // Canonical history keeps the image-bearing Tool entry — no synthetic
    // user message, no in-history skip annotation.
    assert!(!loaded.entries.iter().any(|entry| match entry {
        SessionEntry::Message {
            message: Message::User { content, .. },
        } => content.starts_with("[image attached:"),
        _ => false,
    }));
    let tool = loaded
        .entries
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::Tool {
                    content, images, ..
                },
            } => Some((content.clone(), images.clone())),
            _ => None,
        })
        .unwrap();
    assert!(tool.0.starts_with("[image read: pic.png]"));
    assert!(!tool.0.contains("已跳过附加"));
    assert_eq!(tool.1.len(), 1);
    // The non-vision model's request was stripped (it would have errored on
    // an image-bearing request — the session was not poisoned) and the tool
    // content was text-degraded on the request copy.
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].iter().all(|message| !matches!(
        message,
        Message::User { images, .. } if !images.is_empty()
    )));
    assert!(calls[1].iter().all(|message| !matches!(
        message,
        Message::Tool { images, .. } if !images.is_empty()
    )));
    assert!(calls[1].iter().any(|message| matches!(
        message,
        Message::Tool { content, .. } if content.contains("已跳过附加")
    )));
}

#[tokio::test]
async fn switch_to_vision_during_read_image_keeps_history_image_and_serves_it() {
    // Inverse race: session starts on a non-vision model, calls read_image,
    // and the user switches to a vision model WHILE the tool is executing.
    // The canonical history keeps the image-bearing Tool entry, and the new
    // vision model's next request sees the image.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let non_vision = GateScriptedModel {
        replies: vec![(
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-img".into(),
                    name: "read_image".into(),
                    arguments: r#"{"path":"pic.png"}"#.into(),
                }],
                reasoning: None,
            },
            None,
        )]
        .into(),
        calls: calls.clone(),
        vision: false,
        error_on_images: false,
    };
    let vision = GateScriptedModel {
        replies: vec![(
            AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            None,
        )]
        .into(),
        calls: calls.clone(),
        vision: true,
        error_on_images: false,
    };
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let agent = Agent::new(
        Box::new(non_vision),
        vec![Box::new(BlockingMarkerTool {
            entered: entered.clone(),
            release: release.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "switch-nv2v".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("look".into()));
    entered.notified().await;
    handle.switch_model("vision", Box::new(vision), None);
    release.notify_one();
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "switch-nv2v")
        .await
        .unwrap();
    // The canonical image-bearing Tool entry was committed and carries the
    // image; no synthetic user message exists.
    let tool = loaded
        .entries
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::Tool {
                    content, images, ..
                },
            } => Some((content.clone(), images.clone())),
            _ => None,
        })
        .unwrap();
    assert!(tool.0.starts_with("[image read: pic.png]"));
    assert_eq!(
        tool.1,
        vec![crate::agent::ImagePart {
            hash: "hash123".into(),
            mime: "image/png".into(),
        }]
    );
    assert!(!loaded.entries.iter().any(|entry| match entry {
        SessionEntry::Message {
            message: Message::User { content, .. },
        } => content.starts_with("[image attached:"),
        _ => false,
    }));
    // The vision model's next request saw the image on the Tool message.
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].iter().any(|message| matches!(
        message,
        Message::Tool { images, .. } if !images.is_empty()
    )));
}

#[tokio::test]
async fn prompt_with_image_rides_on_the_committed_user_message() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(VisionScriptedContextCaptureModel(
            ScriptedContextCaptureModel {
                replies: vec![(
                    AssistantMessage {
                        content: Some("answered".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                )]
                .into(),
                calls: calls.clone(),
            },
        )),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "attach".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(None);
    handle.prompt_with_image(
        "what is this?",
        crate::agent::ImagePart {
            hash: "abc".into(),
            mime: "image/jpeg".into(),
        },
    );
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("answered".into())))
    );
    task.join().await.unwrap();
    let calls = calls.lock().unwrap();
    let user = calls[0]
        .iter()
        .find_map(|message| match message {
            Message::User {
                content, images, ..
            } => Some((content.clone(), images.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(user.0, "what is this?");
    assert_eq!(
        user.1,
        vec![crate::agent::ImagePart {
            hash: "abc".into(),
            mime: "image/jpeg".into(),
        }]
    );
}

#[tokio::test]
async fn prompt_with_image_rejected_on_non_vision_model() {
    // Explicit `/image` entrance on a non-vision model is rejected loudly:
    // an Error event is surfaced, nothing is committed (no poisoned User
    // message), and the session survives instead of terminating as Failed.
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("answered".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "reject-image".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    handle.prompt_with_image(
        "what is this?",
        crate::agent::ImagePart {
            hash: "abc".into(),
            mime: "image/jpeg".into(),
        },
    );
    loop {
        if let AgentEvent::Error(text) = live.recv().await.unwrap() {
            assert!(text.contains("不支持图片"));
            break;
        }
    }
    // The session was not killed by the rejection: it returns to Idle and
    // finalizes normally (Completed, not Failed).
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(None))
    );
    task.join().await.unwrap();
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "reject-image")
        .await
        .unwrap();
    assert!(
        loaded.entries.iter().all(|entry| !matches!(
            entry,
            SessionEntry::Message {
                message: Message::User { content, images , ..}
            } if content == "what is this?" || !images.is_empty()
        )),
        "rejected prompt with image must not be persisted"
    );
}

#[tokio::test]
async fn prompt_with_image_rejected_then_plain_prompt_succeeds() {
    // WaitForInput variant: after the `/image` rejection the session returns
    // to Idle and keeps accepting input — a follow-up plain prompt is
    // answered normally, and the rejected image never lands in history.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("answered".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        // KeepAliveTool holds a background-channel sender, so the
        // WaitForInput session survives the idle select after the rejection
        // (with no sender-storing tool the session would terminate Closed
        // at idle — the runner treats a closed background channel as
        // "no more background work").
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "reject-then-plain".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    handle.prompt_with_image(
        "what is this?",
        crate::agent::ImagePart {
            hash: "abc".into(),
            mime: "image/jpeg".into(),
        },
    );
    loop {
        let ev = live.recv().await.unwrap();
        if let AgentEvent::Error(text) = ev {
            assert!(text.contains("不支持图片"));
            break;
        }
    }
    // Back to Idle after the rejection.
    let idle = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert_eq!(idle, SessionStatus::Idle);
    // A plain follow-up prompt is answered normally.
    handle.prompt("plain question");
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "answered" => break,
            AgentEvent::Error(text) => panic!("follow-up turn failed: {text}"),
            _ => {}
        }
    }
    drop(handle);
    task.join().await.unwrap();
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "reject-then-plain")
        .await
        .unwrap();
    // The plain prompt was persisted; no image-bearing message ever was.
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, .. }
        } if content == "plain question"
    )));
    assert!(
        loaded.entries.iter().all(|entry| !matches!(
            entry,
            SessionEntry::Message {
                message: Message::User { images, .. }
            } if !images.is_empty()
        )),
        "rejected image must never be persisted"
    );
}

#[tokio::test]
async fn web_image_prompt_reaches_model_live_and_replayed_history() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(VisionScriptedContextCaptureModel(
            ScriptedContextCaptureModel {
                replies: vec![(assistant_reply("saw it"), None)].into(),
                calls: calls.clone(),
            },
        )),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-image-prompt".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    let images = vec![
        image_part("web-hash-1"),
        ImagePart {
            hash: "web-hash-2".into(),
            mime: "image/jpeg".into(),
        },
    ];
    assert_eq!(
        handle.submit_prompt_with_images("look".into(), images.clone()),
        PromptSubmission::Queued
    );
    let mut live_prompt = None;
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::UserPrompt { text, images, .. } => live_prompt = Some((text, images)),
            AgentEvent::AssistantText(text) if text == "saw it" => break,
            _ => {}
        }
    }
    assert_eq!(
        live_prompt,
        Some(("look".to_owned(), images.clone())),
        "live UserPrompt must carry the persisted image references"
    );
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("saw it".into())))
    );
    task.join().await.unwrap();

    {
        let calls = calls.lock().unwrap();
        let user = calls[0]
            .iter()
            .find_map(|message| match message {
                Message::User {
                    content, images, ..
                } if content == "look" => Some(images.clone()),
                _ => None,
            })
            .expect("model request should carry the user message");
        assert_eq!(user, images, "the model receives the image references");
    }

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "web-image-prompt")
        .await
        .unwrap();
    let persisted = loaded
        .entries
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::User {
                    content, images, ..
                },
            } if content == "look" => Some(images.clone()),
            _ => None,
        })
        .expect("user message persisted with image references");
    assert_eq!(persisted, images);

    let mut replay_agent = Agent::new(
        Box::new(VisionScriptedContextCaptureModel(
            ScriptedContextCaptureModel {
                replies: VecDeque::new(),
                calls: Arc::new(Mutex::new(Vec::new())),
            },
        )),
        vec![],
    );
    replay_agent.restore_history(loaded.entries);
    let (_replay_runner, replay_handle) = SessionRunner::new(
        replay_agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-image-prompt".into(),
        IdlePolicy::WaitForInput,
    );
    assert!(
        replay_handle.snapshot().iter().any(
            |event| matches!(event, AgentEvent::UserPrompt { text, images: projected , ..}
                if text == "look" && *projected == images)
        ),
        "history replay must project the same UserPrompt image references"
    );
}

#[tokio::test]
async fn queued_image_prompt_commits_only_when_consumed_and_labels_the_queue() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(VisionScriptedContextCaptureModel(
            ScriptedContextCaptureModel {
                replies: vec![
                    (
                        AssistantMessage {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "call-block".into(),
                                name: "blocker".into(),
                                arguments: "{}".into(),
                            }],
                            reasoning: None,
                        },
                        None,
                    ),
                    // Queued human work supersedes the tool turn's next
                    // round, so this reply answers the queued image prompt.
                    (assistant_reply("image answer"), None),
                ]
                .into(),
                calls: calls.clone(),
            },
        )),
        vec![Box::new(BlockingNoopTool {
            entered: entered.clone(),
            release: release.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-image-queue".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, _live, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("the blocking tool must run");

    let image = image_part("queued-image");
    assert_eq!(
        handle.submit_prompt_with_images(String::new(), vec![image.clone()]),
        PromptSubmission::Queued
    );
    let snapshot = handle.snapshot();
    assert!(
        snapshot.iter().any(
            |event| matches!(event, AgentEvent::PromptQueued(label) if label.contains("image"))
        ),
        "image-only queue row must not be blank: {snapshot:?}"
    );
    assert!(
        snapshot.iter().all(|event| !matches!(
            event,
            AgentEvent::UserPrompt { images, .. } if !images.is_empty()
        )),
        "a queued image prompt must not be projected before consumption"
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "web-image-queue")
        .await
        .unwrap();
    assert!(
        loaded.entries.iter().all(|entry| !matches!(
            entry,
            SessionEntry::Message {
                message: Message::User { images, .. }
            } if !images.is_empty()
        )),
        "a queued image prompt must not be persisted before consumption"
    );

    release.notify_one();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await
    .expect("the queued image prompt turn must finish");
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("image answer".into())))
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), task.join())
        .await
        .expect("runner task should finish")
        .unwrap();

    let snapshot = handle.snapshot();
    let consumed_at = snapshot
        .iter()
        .position(|event| matches!(event, AgentEvent::PromptConsumed))
        .expect("queued prompt consumed");
    let prompt_at = snapshot
        .iter()
        .position(|event| {
            matches!(event, AgentEvent::UserPrompt { text, images , ..}
                if text.is_empty() && *images == vec![image.clone()])
        })
        .expect("consumed image UserPrompt");
    assert!(
        consumed_at < prompt_at,
        "PromptConsumed must precede the prompt"
    );
    assert!(
        snapshot.iter().any(
            |event| matches!(event, AgentEvent::AssistantText(text) if text == "image answer")
        )
    );

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "web-image-queue")
        .await
        .unwrap();
    let persisted: Vec<_> = loaded
        .entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::User {
                    content, images, ..
                },
            } if !images.is_empty() => Some((content.clone(), images.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(persisted, vec![(String::new(), vec![image.clone()])]);
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2, "tool turn + queued image turn");
    assert!(calls[1].iter().any(|message| matches!(
        message,
        Message::User { content, images , ..}
            if content.is_empty() && *images == vec![image.clone()]
    )));
}

#[tokio::test]
async fn queued_adjacent_image_and_text_prompts_keep_boundaries_delivery_and_resume() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(VisionScriptedContextCaptureModel(
            ScriptedContextCaptureModel {
                replies: vec![
                    (blocking_tool_call("call-block", "blocker"), None),
                    // Queued human work supersedes the tool turn's next round,
                    // so this single reply answers the whole queued batch.
                    (assistant_reply("batch answer"), None),
                ]
                .into(),
                calls: calls.clone(),
            },
        )),
        vec![
            Box::new(BlockingNoopTool {
                entered: entered.clone(),
                release: release.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-image-adjacent".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, _live, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("the blocking tool must run");

    let img_a = image_part("adj-a");
    let img_b = image_part("adj-b");
    let img_c = ImagePart {
        hash: "adj-c".into(),
        mime: "image/webp".into(),
    };
    handle.prompt("before");
    handle.prompt_with_image("with image", img_a.clone());
    assert_eq!(
        handle.submit_prompt_with_images(String::new(), vec![img_b.clone(), img_c.clone()]),
        PromptSubmission::Queued
    );
    handle.prompt("after");

    let snapshot = handle.snapshot();
    assert_eq!(
        snapshot
            .iter()
            .filter(|event| matches!(event, AgentEvent::PromptQueued(_)))
            .count(),
        4,
        "all four queued prompts announce their queue rows"
    );
    assert!(
        snapshot.iter().all(|event| !matches!(
            event,
            AgentEvent::UserPrompt { images, .. } if !images.is_empty()
        )),
        "queued batch must not be projected before consumption"
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "web-image-adjacent")
        .await
        .unwrap();
    assert!(
        loaded.entries.iter().all(|entry| !matches!(
            entry,
            SessionEntry::Message {
                message: Message::User { images, .. }
            } if !images.is_empty()
        )),
        "queued batch must not be persisted before consumption"
    );

    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "batch answer"),
    )
    .await;
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;

    let expected = vec![
        ("start".to_owned(), Vec::new()),
        ("before".to_owned(), Vec::new()),
        ("with image".to_owned(), vec![img_a.clone()]),
        (String::new(), vec![img_b.clone(), img_c.clone()]),
        ("after".to_owned(), Vec::new()),
    ];
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "tool turn + ONE batched model request");
        assert_eq!(
            model_user_prompts(&calls[1]),
            expected,
            "the model receives each queued prompt as its own Message::User in order"
        );
    }

    let snapshot = handle.snapshot();
    assert_eq!(
        live_user_prompts(&snapshot),
        expected,
        "live UserPrompt events keep the same per-item text/image boundaries"
    );
    assert_eq!(
        snapshot
            .iter()
            .filter(|event| matches!(event, AgentEvent::PromptConsumed))
            .count(),
        4,
        "every queued prompt consumes exactly one queue placeholder"
    );

    // The single append_located batch must leave locations aligned with the
    // appended entries (walk them through the idle Web attach).
    let attach = handle.web_attach().await.expect("idle web attach");
    assert_eq!(attach.entries.len(), attach.locations.len());
    assert!(
        attach.locations.iter().all(Option::is_some),
        "every JSONL entry carries a located key"
    );
    let mut previous_ordinal = None;
    for location in attach.locations.iter().flatten() {
        match &location.key {
            crate::session_store::LocatedKey::Jsonl { ordinal } => {
                if let Some(previous) = previous_ordinal {
                    assert!(*ordinal > previous, "locations must stay in append order");
                }
                previous_ordinal = Some(*ordinal);
            }
            other => panic!("expected a JSONL location, got {other:?}"),
        }
    }

    let loaded = SessionStore::Jsonl
        .load_located(temp.path(), "web-image-adjacent")
        .await
        .unwrap();
    assert_eq!(loaded.entries.len(), loaded.locations.len());
    assert_eq!(persisted_user_prompts(&loaded.entries), expected);

    let mut replay_agent = Agent::new(
        Box::new(VisionScriptedContextCaptureModel(
            ScriptedContextCaptureModel {
                replies: VecDeque::new(),
                calls: Arc::new(Mutex::new(Vec::new())),
            },
        )),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    replay_agent.restore_located(loaded.entries, loaded.locations);
    let (_replay_runner, replay_handle) = SessionRunner::new(
        replay_agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-image-adjacent".into(),
        IdlePolicy::WaitForInput,
    );
    assert_eq!(
        live_user_prompts(&replay_handle.snapshot()),
        expected,
        "history replay projects the same per-item text/image boundaries"
    );

    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn non_vision_batch_rejects_only_image_items_and_keeps_adjacent_text() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (blocking_tool_call("call-block", "blocker"), None),
                (assistant_reply("text answer"), None),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(BlockingNoopTool {
            entered: entered.clone(),
            release: release.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-image-nonvision-queue".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, _live, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("the blocking tool must run");

    handle.prompt("before");
    handle.prompt_with_image("with image", image_part("rejected-a"));
    handle.prompt("after");
    handle.prompt_with_image("", image_part("rejected-b"));

    let snapshot = handle.snapshot();
    let queued: Vec<String> = snapshot
        .iter()
        .filter_map(|event| match event {
            AgentEvent::PromptQueued(label) => Some(label.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(queued.len(), 4);
    assert!(
        queued.iter().any(|label| label.contains("image")),
        "image-only queue row must not be blank: {queued:?}"
    );

    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "text answer"),
    )
    .await;
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("text answer".into())))
    );
    task.join().await.unwrap();

    let expected = vec![
        ("start".to_owned(), Vec::new()),
        ("before".to_owned(), Vec::new()),
        ("after".to_owned(), Vec::new()),
    ];
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "tool turn + one accepted-text turn");
        assert!(
            !has_any_image(&calls[1]),
            "no image may reach a non-vision model"
        );
        assert_eq!(
            model_user_prompts(&calls[1]),
            expected,
            "adjacent text prompts survive the rejected image items"
        );
    }

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "web-image-nonvision-queue")
        .await
        .unwrap();
    assert_eq!(persisted_user_prompts(&loaded.entries), expected);
    let errors: Vec<&str> = loaded
        .entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Error { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 2, "each rejected image item is audited");
    assert!(errors.iter().all(|text| text.contains("不支持图片")));

    let snapshot = handle.snapshot();
    assert_eq!(
        snapshot
            .iter()
            .filter(|event| matches!(event, AgentEvent::PromptConsumed))
            .count(),
        4,
        "rejected image items still consume their queue placeholders"
    );
    assert_eq!(
        snapshot
            .iter()
            .filter(|event| matches!(event, AgentEvent::Error(text) if text.contains("不支持图片")))
            .count(),
        2
    );
    assert!(
        snapshot.iter().all(|event| !matches!(
            event,
            AgentEvent::UserPrompt { images, .. } if !images.is_empty()
        )),
        "a rejected image never becomes a live UserPrompt"
    );
    assert_eq!(live_user_prompts(&snapshot), expected);

    let mut replay_agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    replay_agent.restore_history(loaded.entries);
    let (_replay_runner, replay_handle) = SessionRunner::new(
        replay_agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-image-nonvision-queue".into(),
        IdlePolicy::WaitForInput,
    );
    assert_eq!(
        live_user_prompts(&replay_handle.snapshot()),
        expected,
        "resume replays only the accepted text prompts"
    );
    assert_eq!(
        replay_handle
            .snapshot()
            .iter()
            .filter(|event| matches!(event, AgentEvent::Error(text) if text.contains("不支持图片")))
            .count(),
        2
    );
}

#[tokio::test]
async fn non_vision_all_rejected_queued_batch_consumes_placeholders_without_a_model_call() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(blocking_tool_call("call-block", "blocker"), None)].into(),
            calls: calls.clone(),
        }),
        vec![Box::new(BlockingNoopTool {
            entered: entered.clone(),
            release: release.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-image-nonvision-all-rejected".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, _live, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("the blocking tool must run");

    handle.prompt_with_image("", image_part("reject-one"));
    handle.prompt_with_image("also rejected", image_part("reject-two"));
    release.notify_one();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(None)),
        "an all-rejected batch must not trigger an empty model turn"
    );
    task.join().await.unwrap();
    assert_eq!(calls.lock().unwrap().len(), 1, "only the initial tool call");

    let snapshot = handle.snapshot();
    assert_eq!(
        snapshot
            .iter()
            .filter(|event| matches!(event, AgentEvent::PromptConsumed))
            .count(),
        2,
        "both rejected queued items clear their placeholders"
    );
    assert_eq!(
        snapshot
            .iter()
            .filter(|event| matches!(event, AgentEvent::Error(text) if text.contains("不支持图片")))
            .count(),
        2
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "web-image-nonvision-all-rejected")
        .await
        .unwrap();
    assert!(
        persisted_user_prompts(&loaded.entries)
            .iter()
            .all(|(_, images)| images.is_empty())
    );
    assert_eq!(
        loaded
            .entries
            .iter()
            .filter(
                |entry| matches!(entry, SessionEntry::Error { text } if text.contains("不支持图片"))
            )
            .count(),
        2
    );
}

#[tokio::test]
async fn web_image_prompt_rejected_explicitly_on_non_vision_model() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::from([(assistant_reply("unused"), None)]),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-image-non-vision".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(None);
    match handle.submit_prompt_with_images("look".into(), vec![image_part("nope")]) {
        PromptSubmission::Invalid(message) => {
            assert!(message.contains("不支持图片"), "{message}");
        }
        other => panic!("non-vision image prompt must be rejected, got {other:?}"),
    }
    drop(handle);
    task.join().await.unwrap();
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "web-image-non-vision")
        .await
        .unwrap();
    assert!(loaded.entries.is_empty(), "nothing may be persisted");
    assert!(
        calls.lock().unwrap().is_empty(),
        "the model must not be called"
    );
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Background bash + FinishWhenIdle (detached vs blocking)
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// Mock bash tool: any background call returns the "started background
/// task N: label" message (so `Agent::after_tool_entry` tracks the id) and
/// captures the agent's completion sender so a test can deliver
/// `BackgroundCompleted` later at its own pace.
struct MockBackgroundBash {
    id: u64,
    label: &'static str,
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>>,
}

#[async_trait]
impl Tool for MockBackgroundBash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::text(format!(
            "started background task {}: {}",
            self.id, self.label
        )))
    }
    fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
}

/// Real-registry background bash: `execute` registers an actual pending task
/// in the shared [`crate::tools::BackgroundTasks`] registry and returns its
/// "started background task N: ..." receipt, and the agent's completion
/// channel is forwarded into that registry — so completions travel the
/// production path instead of being hand-built by the test.
struct ProjectingBackgroundBash {
    background: crate::tools::BackgroundTasks,
    release: Arc<Notify>,
}

#[async_trait]
impl Tool for ProjectingBackgroundBash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "test only: real registry background task".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        let release = self.release.clone();
        let started = self.background.spawn_with_id(
            "slow build".into(),
            None,
            None,
            None,
            crate::tools::new_exit_slot(),
            |_| {},
            move || async move {
                release.notified().await;
                "build ok".to_string()
            },
        )?;
        Ok(ToolOutput::text(started))
    }
    fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        self.background.set_event_sender(sender);
    }
}

/// Scripted model that records every request context and can block one
/// designated call (1-based) until released — used to deliver a background
/// completion while the last model round is still in flight.
struct BlockingContextCaptureModel {
    replies: VecDeque<AssistantMessage>,
    block_call: usize,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    dropped: Option<Arc<Notify>>,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    call_count: usize,
}

#[async_trait]
impl Model for BlockingContextCaptureModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.call_count += 1;
        self.calls.lock().unwrap().push(messages.to_vec());
        // Pop the reply BEFORE blocking: if the blocked call is preempted
        // (dropped by a release/cancel), the reply is already consumed and
        // the next call pops the following one. Popping after the await
        // would leak the popped reply back into the queue, so the next call
        // would repeat it (the steer batch test hangs on exactly that).
        let reply = self.replies.pop_front().expect("unexpected model call");
        if self.call_count == self.block_call {
            // While blocked, hold a drop probe so a test can wait for the
            // release (cancel) to actually preempt this in-flight future
            // before releasing the block — otherwise the round may complete
            // naturally and the release becomes stale (see the steer batch
            // test, which needs the preemption path to be deterministic).
            let _probe = self
                .dropped
                .as_ref()
                .map(|dropped| DropProbe(dropped.clone()));
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok((reply, None))
    }
}

/// Records request contexts and blocks exactly one selected provider call.
/// The focused maintenance tests use the gate to distinguish a permitted
/// compaction request from a fabricated follow-up provider request.
struct GatedContextCaptureModel {
    replies: VecDeque<(AssistantMessage, Option<Usage>)>,
    block_call: usize,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    call_count: usize,
}

#[async_trait]
impl Model for GatedContextCaptureModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.call_count += 1;
        self.calls.lock().unwrap().push(messages.to_vec());
        let reply = self.replies.pop_front().expect("unexpected model call");
        if self.call_count == self.block_call {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(reply)
    }
}

/// Delivers commands while a provider round is still completing, before the
/// runner receives its `waited.pending`; this pins transferred-Continue tests
/// to the runner-local pending path rather than a later blocked tool.
struct QueueBeforeReturnModel {
    replies: VecDeque<AssistantMessage>,
    commands: Arc<Mutex<Option<mpsc::UnboundedSender<SessionCommand>>>>,
    queued_before_return: Arc<Notify>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Model for QueueBeforeReturnModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 1 {
            let commands = self.commands.lock().unwrap().as_ref().unwrap().clone();
            commands
                .send(SessionCommand::Continue(
                    crate::agent::GoalContinuationBudget::Unlimited,
                ))
                .unwrap();
            // The runner drains this Continue into waited.pending before it
            // begins the following blocked tool.
            self.queued_before_return.notify_one();
        }
        let reply = self.replies.pop_front().expect("unexpected model call");
        if call == 3 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok((reply, None))
    }
}

/// Proves that a maintenance Resume does not start a new Agent turn, which
/// would reset per-turn tool state such as the poll guard.
struct TurnStartMarkerTool(Arc<AtomicUsize>);

#[async_trait]
impl Tool for TurnStartMarkerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "turn_start_marker".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::text("marker"))
    }
    fn on_turn_start(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn background_bash_call(command: &str, detached: bool) -> ToolCall {
    let mut arguments = serde_json::json!({"command": command, "background": true});
    if detached {
        arguments["detached"] = serde_json::json!(true);
    }
    ToolCall {
        id: "call-1".into(),
        name: "bash".into(),
        arguments: arguments.to_string(),
    }
}

#[tokio::test]
async fn unfinished_background_bash_blocks_finish_when_idle_until_completion() {
    // A non-detached background task keeps the FinishWhenIdle session from
    // finalizing: the turn ends with an intermediate no-tool-call text, the
    // runner parks at Idle (not Finished), and only after the completion is
    // delivered does the model get a new round and the session finalize.
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![background_bash_call("cargo build", false)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("build started, waiting".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("build done, final".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        vec![Box::new(MockBackgroundBash {
            id: 9,
            label: "cargo build",
            sender: sender.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "bg-blocks".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("run build".into()));

    // First turn: background tool call + intermediate text. The session
    // parks at Idle — the unfinished task must block finalization.
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "build started, waiting" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(
        !matches!(*status.borrow(), SessionStatus::Finished(_)),
        "an unfinished background task must block FinishWhenIdle"
    );

    // Deliver the completion: the runner commits it durably, starts a new
    // model round, and only then finalizes with that round's answer.
    sender
        .lock()
        .unwrap()
        .as_ref()
        .expect("agent must wire the bash completion sender")
        .send(AgentEvent::BackgroundCompleted {
            archived_only: false,
            id: 9,
            output: "build ok".into(),
            label: Some("cargo build".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        })
        .unwrap();
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "build done, final" => break,
            AgentEvent::Error(text) => panic!("follow-up turn failed: {text}"),
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("build done, final".into())))
    );
    task.join().await.unwrap();

    // The completion entry was persisted before the model's follow-up round.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "bg-blocks")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::BackgroundCompletion { id, output, .. } if *id == 9 && output == "build ok"
    )));
}

/// A tool that emits two MAIN-session completions (unmarked, exactly what the
/// production bash/delegate tools send) and optionally queues a user prompt in
/// the same tool call.
struct BatchCompletionBash {
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>>,
    handle: Arc<Mutex<Option<crate::runner::SessionHandle>>>,
    queue_user_prompt: bool,
}

impl BatchCompletionBash {
    fn new(queue_user_prompt: bool) -> Self {
        Self {
            sender: Arc::new(Mutex::new(None)),
            handle: Arc::new(Mutex::new(None)),
            queue_user_prompt,
        }
    }
}

#[async_trait]
impl Tool for BatchCompletionBash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        let sender = self
            .sender
            .lock()
            .unwrap()
            .clone()
            .expect("completion sender");
        sender
            .send(AgentEvent::BackgroundCompleted {
                archived_only: false,
                id: 31,
                output: format!("HEAD-MARKER\n{}\nMIDDLE-REPORT-MARKER", "b".repeat(2048)),
                label: Some("build".into()),
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: Some("bash".into()),
                cancellation_source: None,
            })
            .unwrap();
        sender
            .send(AgentEvent::BackgroundCompleted {
                archived_only: false,
                id: 32,
                output: "second report body".into(),
                label: Some("audit".into()),
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: Some("bash".into()),
                cancellation_source: None,
            })
            .unwrap();
        if self.queue_user_prompt
            && let Some(handle) = self.handle.lock().unwrap().take()
        {
            handle.prompt("user follow-up");
        }
        Ok(ToolOutput {
            content: "started background task 31: build".into(),
            images: Vec::new(),
            background_started: true,
            audios: Vec::new(),
        })
    }
    fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
    fn set_session_handle(&mut self, _: &str, handle: crate::runner::SessionHandle) {
        // Only the fixture that queues a prompt needs the strong handle; it
        // must not keep the command channel open when the test only emits
        // completions (that would hang the WaitForInput join forever).
        if self.queue_user_prompt {
            *self.handle.lock().unwrap() = Some(handle);
        }
    }
}

fn context_text(messages: &[Message]) -> String {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::User { content, .. } => Some(content.clone()),
            Message::System { content } => Some(content.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn batch_tool_call() -> AssistantMessage {
    AssistantMessage {
        content: Some("working".into()),
        tool_calls: vec![crate::agent::ToolCall {
            id: "batch-call-1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        }],
        reasoning: None,
    }
}

fn contexts_text(calls: &Arc<Mutex<Vec<Vec<Message>>>>, index: usize) -> String {
    calls
        .lock()
        .unwrap()
        .get(index)
        .expect("request")
        .iter()
        .filter_map(|message| match message {
            Message::User { content, .. } => Some(content.clone()),
            Message::System { content } => Some(content.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// MAIN semantics: completions committed during an active turn never enter
/// that turn's next tool-continuation request. When the turn ends and nothing
/// else is queued, ONE automatic turn commits the batched Notice (summary +
/// read pointers) and the model reacts to it exactly once.
#[tokio::test]
async fn main_completions_wait_for_idle_batch_and_never_enter_the_active_turn() {
    let temp = tempfile::tempdir().unwrap();
    let calls: Arc<Mutex<Vec<Vec<Message>>>> = Arc::new(Mutex::new(Vec::new()));
    let replies = VecDeque::from(vec![
        (batch_tool_call(), None),
        (
            AssistantMessage {
                content: Some("turn final".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            None,
        ),
        (
            AssistantMessage {
                content: Some("reacted to the batch".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            None,
        ),
    ]);
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies,
            calls: calls.clone(),
        }),
        vec![Box::new(BatchCompletionBash::new(false))],
    )
    .with_deferred_background_delivery();
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "main-batch".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("go".into()));
    // Wait for the reaction turn to close.
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(30), live.recv()).await {
            Ok(Ok(AgentEvent::AssistantText(text))) if text == "reacted to the batch" => break,
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => panic!("reaction turn did not arrive"),
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;

    // The active turn's follow-up round never saw the reports; the delivered
    // batch notice did.
    let turn_round = contexts_text(&calls, 1);
    assert!(
        !turn_round.contains("second report body") && !turn_round.contains("HEAD-MARKER"),
        "an active turn must not receive the report: {turn_round}"
    );
    let batch_round = contexts_text(&calls, 2);
    assert!(
        batch_round.contains("[background completions delivered as a batch]"),
        "the idle batch turn must carry the notice: {batch_round}"
    );
    assert!(batch_round.contains("#31 build"), "{batch_round}");
    assert!(batch_round.contains("#32 audit"), "{batch_round}");
    assert!(
        batch_round.contains("read_output ref=eout1."),
        "the batch must give a reliable read pointer: {batch_round}"
    );
    assert!(
        !batch_round.contains("MIDDLE-REPORT-MARKER"),
        "the notice preview must stay bounded: {batch_round}"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "exactly one automatic batch turn"
    );

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "main-batch")
        .await
        .unwrap();
    let completions = loaded
        .entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                SessionEntry::BackgroundCompletion {
                    archived_only: true,
                    ..
                }
            )
        })
        .count();
    assert_eq!(completions, 2, "both reports are persisted and archived");
    let notices = loaded
        .entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                SessionEntry::Notice { text }
                    if text.starts_with("[background completions delivered as a batch]")
            )
        })
        .count();
    assert_eq!(notices, 1, "the batch Notice is persisted exactly once");
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(5), task.join())
        .await
        .expect("the runner must end once the last session handle is dropped")
        .unwrap();
}

/// A queued user prompt owns the next turn: the pending batch is NOT folded
/// into it (the user's request must not consume the reports), and the batch
/// is delivered by the automatic turn that follows.
#[tokio::test]
async fn queued_user_turn_does_not_consume_the_pending_batch() {
    let temp = tempfile::tempdir().unwrap();
    let calls: Arc<Mutex<Vec<Vec<Message>>>> = Arc::new(Mutex::new(Vec::new()));
    let replies = VecDeque::from(vec![
        (batch_tool_call(), None),
        (
            AssistantMessage {
                content: Some("user answer".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            None,
        ),
        (
            AssistantMessage {
                content: Some("reacted to the batch".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            None,
        ),
    ]);
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies,
            calls: calls.clone(),
        }),
        vec![Box::new(BatchCompletionBash::new(true))],
    )
    .with_deferred_background_delivery();
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "user-priority".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("go".into()));
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(30), live.recv()).await {
            Ok(Ok(AgentEvent::AssistantText(text))) if text == "reacted to the batch" => break,
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => panic!("batch turn did not arrive after the user turn"),
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    let snapshots = calls.lock().unwrap().clone();
    assert_eq!(
        snapshots.len(),
        3,
        "exactly three provider requests (initial, user priority, idle batch): {:?}",
        snapshots
            .iter()
            .map(|messages| context_text(messages))
            .collect::<Vec<_>>()
    );
    let user_round = context_text(&snapshots[1]);
    assert!(
        user_round.contains("user follow-up"),
        "the queued prompt owns its turn: {user_round}"
    );
    assert!(
        !user_round.contains("[background completions delivered as a batch]"),
        "a user turn must not consume the pending batch: {user_round}"
    );
    let batch_round = context_text(&snapshots[2]);
    assert!(
        batch_round.contains("[background completions delivered as a batch]"),
        "the batch follows the user turn: {batch_round}"
    );
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(5), task.join())
        .await
        .expect("the runner must end once the last session handle is dropped")
        .unwrap();
}

/// Captures its completion sender; each call can optionally emit the MAIN
/// completion for task 41 while the tool runs.
struct CaptureSenderBash {
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>>,
    emit_completion: Arc<Mutex<bool>>,
}

impl CaptureSenderBash {
    fn new() -> Self {
        Self {
            sender: Arc::new(Mutex::new(None)),
            emit_completion: Arc::new(Mutex::new(false)),
        }
    }
}

#[async_trait]
impl Tool for CaptureSenderBash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        if *self.emit_completion.lock().unwrap() {
            let sender = self
                .sender
                .lock()
                .unwrap()
                .clone()
                .expect("completion sender");
            sender
                .send(AgentEvent::BackgroundCompleted {
                    archived_only: false,
                    id: 41,
                    output: "NOTICE-TURN-REPORT".into(),
                    label: Some("notice-turn".into()),
                    started_at_ms: None,
                    duration_ms: None,
                    exit_code: None,
                    signal: None,
                    status: None,
                    kind: Some("bash".into()),
                    cancellation_source: None,
                })
                .unwrap();
        }
        Ok(ToolOutput {
            content: if *self.emit_completion.lock().unwrap() {
                "started background task 41: notice-turn".into()
            } else {
                "captured".into()
            },
            images: Vec::new(),
            background_started: false,
            audios: Vec::new(),
        })
    }
    fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
}

fn bash_call(call_id: &str) -> AssistantMessage {
    AssistantMessage {
        content: Some("working".into()),
        tool_calls: vec![crate::agent::ToolCall {
            id: call_id.into(),
            name: "bash".into(),
            arguments: "{}".into(),
        }],
        reasoning: None,
    }
}

fn final_answer(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: Some(text.into()),
        tool_calls: Vec::new(),
        reasoning: None,
    }
}

/// Wait for one assistant text on the session's live event stream (a single
/// persistent receiver: no resubscribe gap that could drop the next event).
async fn saw_assistant(
    live: &mut tokio::sync::broadcast::Receiver<AgentEvent>,
    text: &'static str,
) {
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(30), live.recv()).await {
            Ok(Ok(AgentEvent::AssistantText(got))) if got == text => return,
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => panic!("{text} never arrived"),
        }
    }
}

/// The oracle regression: a turn armed by an ordinary Notice must not consume
/// a completion that arrives while ITS tools run. The continuation round of
/// that turn stays free of the batch, and the batch gets its own idle turn
/// afterwards.
#[tokio::test]
async fn notice_armed_turn_never_consumes_a_batch_that_arrives_mid_turn() {
    let temp = tempfile::tempdir().unwrap();
    let calls: Arc<Mutex<Vec<Vec<Message>>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = CaptureSenderBash::new();
    let sender_slot = tool.sender.clone();
    let emit_slot = tool.emit_completion.clone();
    let replies = VecDeque::from(vec![
        (bash_call("capture-1"), None),
        (final_answer("first turn done"), None),
        // Notice-armed turn: its tool emits the completion while running.
        (bash_call("emit-41"), None),
        (final_answer("notice turn done"), None),
        // Its own idle delivery turn.
        (final_answer("reacted"), None),
    ]);
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies,
            calls: calls.clone(),
        }),
        vec![Box::new(tool)],
    )
    .with_deferred_background_delivery();
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "notice-turn".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("go".into()));
    saw_assistant(&mut live, "first turn done").await;
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    // An ordinary Notice arrives while idle (the watcher/stall path): it arms
    // an ordinary turn, NOT a delivery turn.
    *emit_slot.lock().unwrap() = true;
    sender_slot
        .lock()
        .unwrap()
        .as_ref()
        .expect("completion sender installed")
        .send(AgentEvent::Notice("external notice".into()))
        .unwrap();
    saw_assistant(&mut live, "notice turn done").await;
    saw_assistant(&mut live, "reacted").await;
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    let snapshots = calls.lock().unwrap().clone();
    assert_eq!(
        snapshots.len(),
        5,
        "five provider requests expected: {:?}",
        snapshots
            .iter()
            .map(|c| context_text(c))
            .collect::<Vec<_>>()
    );
    let continuation = context_text(&snapshots[3]);
    assert!(
        !continuation.contains("[background completions delivered as a batch]"),
        "the Notice turn's continuation round must not consume the batch: {continuation}"
    );
    let delivery = context_text(&snapshots[4]);
    assert!(
        delivery.contains("[background completions delivered as a batch]"),
        "the batch gets its own idle turn: {delivery}"
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "notice-turn")
        .await
        .unwrap();
    let notices = loaded
        .entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                SessionEntry::Notice { text }
                    if text.starts_with("[background completions delivered as a batch]")
            )
        })
        .count();
    assert_eq!(notices, 1, "the batch Notice is written once");
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(5), task.join())
        .await
        .expect("the runner must end once the last session handle is dropped")
        .unwrap();
}

/// The oracle regression: a user Cancel must not be revoked by an immediate
/// automatic delivery turn. The batch keeps its reports and stays eligible,
/// but the next automatic delivery waits for a normal user turn to end.
#[tokio::test]
async fn cancel_does_not_restart_main_with_an_immediate_batch() {
    struct BlockingRoundModel {
        calls: Arc<Mutex<Vec<Vec<Message>>>>,
        gate: Arc<Notify>,
    }
    #[async_trait]
    impl Model for BlockingRoundModel {
        async fn complete(
            &mut self,
            messages: &[Message],
            _: &[ToolSpec],
            _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
        ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
            self.calls.lock().unwrap().push(messages.to_vec());
            let call = self.calls.lock().unwrap().len();
            match call {
                1 => Ok((bash_call("capture-cancel"), None)),
                2 => {
                    // Held until the test cancels the turn.
                    self.gate.notified().await;
                    Ok((final_answer("cancelled round"), None))
                }
                3 => Ok((final_answer("user turn done"), None)),
                _ => Ok((final_answer("reacted"), None)),
            }
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let calls: Arc<Mutex<Vec<Vec<Message>>>> = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(Notify::new());
    let tool = CaptureSenderBash::new();
    *tool.emit_completion.lock().unwrap() = true;
    let agent = Agent::new(
        Box::new(BlockingRoundModel {
            calls: calls.clone(),
            gate: gate.clone(),
        }),
        vec![Box::new(tool)],
    )
    .with_deferred_background_delivery();
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "cancel-batch".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("go".into()));
    // Wait until the held round is in flight (the completion is committed by
    // then, at the tool-batch safe point).
    let mut waited = 0;
    while calls.lock().unwrap().len() < 2 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        waited += 1;
        assert!(waited < 3000, "held round never started");
    }
    handle.cancel();
    gate.notify_one();
    let mut observed = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(400);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(20), live.recv()).await
        {
            observed.push(format!("{event:?}"));
        }
    }
    println!("observed events after cancel: {observed:?}");
    let after_cancel = calls.lock().unwrap().clone();
    assert_eq!(
        after_cancel.len(),
        2,
        "a Cancel must not be revoked by an immediate delivery turn; requests: {:?}",
        after_cancel
            .iter()
            .map(|c| context_text(c))
            .collect::<Vec<_>>()
    );
    handle.prompt("resume after cancel");
    let mut waited = 0;
    while calls.lock().unwrap().len() < 4 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        waited += 1;
        assert!(waited < 3000, "user turn + delivery turn never ran");
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    let snapshots = calls.lock().unwrap().clone();
    let user_turn = context_text(&snapshots[2]);
    assert!(
        !user_turn.contains("[background completions delivered as a batch]"),
        "the user turn must not consume the paused batch: {user_turn}"
    );
    let delivery = context_text(&snapshots[3]);
    assert!(
        delivery.contains("[background completions delivered as a batch]"),
        "the batch is delivered once after the user turn: {delivery}"
    );
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(5), task.join())
        .await
        .expect("the runner must end once the last session handle is dropped")
        .unwrap();
}

/// A Cancel that lands BEFORE any report is archived still pauses the deferred
/// batch: a MAIN completion arriving afterwards is durably archived (never
/// left unprocessed), but it may not start a provider request of its own — such
/// a request would present nothing and revoke the cancel. An independent
/// ordinary Notice still gets its reaction turn and never consumes the paused
/// batch, and the next real user turn re-arms the batch, which is delivered
/// exactly once.
#[tokio::test]
async fn cancel_does_not_wake_an_empty_request_for_a_late_completion() {
    struct HeldRoundModel {
        calls: Arc<Mutex<Vec<Vec<Message>>>>,
        gate: Arc<Notify>,
    }
    #[async_trait]
    impl Model for HeldRoundModel {
        async fn complete(
            &mut self,
            messages: &[Message],
            _: &[ToolSpec],
            _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
        ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
            self.calls.lock().unwrap().push(messages.to_vec());
            let call = self.calls.lock().unwrap().len();
            match call {
                1 => Ok((bash_call("capture-cancel"), None)),
                2 => {
                    // Held until the test cancels the turn.
                    self.gate.notified().await;
                    Ok((final_answer("cancelled round"), None))
                }
                3 => Ok((final_answer("notice reaction"), None)),
                4 => Ok((final_answer("user turn done"), None)),
                _ => Ok((final_answer("batch reaction"), None)),
            }
        }
    }
    /// Captures the completion sender without emitting anything while it
    /// runs, so the test can deliver a late completion after the Cancel.
    struct LateCompletionBash {
        sender: Arc<Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>>,
    }
    #[async_trait]
    impl Tool for LateCompletionBash {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bash".into(),
                description: "test only".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
            Ok(ToolOutput {
                content: "captured".into(),
                images: Vec::new(),
                background_started: false,
                audios: Vec::new(),
            })
        }
        fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
            *self.sender.lock().unwrap() = Some(sender);
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let calls: Arc<Mutex<Vec<Vec<Message>>>> = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(Notify::new());
    let late_sender: Arc<Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>> =
        Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(HeldRoundModel {
            calls: calls.clone(),
            gate: gate.clone(),
        }),
        vec![Box::new(LateCompletionBash {
            sender: late_sender.clone(),
        })],
    )
    .with_deferred_background_delivery();
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "cancel-late-batch".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("go".into()));
    let mut waited = 0;
    while calls.lock().unwrap().len() < 2 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        waited += 1;
        assert!(waited < 3000, "held round never started");
    }
    // Cancel with NOTHING archived yet, then let a completion land.
    handle.cancel();
    gate.notify_one();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    let sender = late_sender
        .lock()
        .unwrap()
        .clone()
        .expect("completion sender");
    sender
        .send(AgentEvent::BackgroundCompleted {
            archived_only: false,
            id: 77,
            output: "LATE-REPORT-BODY".into(),
            label: Some("late-build".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: Some("bash".into()),
            cancellation_source: None,
        })
        .unwrap();
    // The late completion is durably archived, not left unprocessed.
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(5), live.recv()).await {
            Ok(Ok(AgentEvent::BackgroundCompletionNotice {
                id: 77,
                archived_only: true,
                ..
            })) => break,
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => panic!("the late completion was never archived"),
        }
    }
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "cancel-late-batch")
        .await
        .unwrap();
    assert!(
        loaded.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::BackgroundCompletion {
                id: 77,
                archived_only: true,
                ..
            }
        )),
        "the late completion must be persisted, not dropped"
    );
    // ... and it must NOT wake an empty provider request.
    let after_cancel = calls.lock().unwrap().clone();
    assert_eq!(
        after_cancel.len(),
        2,
        "a Cancel-paused batch must not wake an empty request; requests: {:?}",
        after_cancel
            .iter()
            .map(|c| context_text(c))
            .collect::<Vec<_>>()
    );

    // An independent ordinary Notice still wakes its own reaction turn.
    sender
        .send(AgentEvent::Notice("INDEPENDENT-NOTICE-BODY".into()))
        .unwrap();
    let mut waited = 0;
    while calls.lock().unwrap().len() < 3 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        waited += 1;
        assert!(waited < 3000, "the Notice never got its reaction turn");
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    let after_notice = calls.lock().unwrap().clone();
    assert_eq!(
        after_notice.len(),
        3,
        "exactly one ordinary reaction for the Notice; requests: {:?}",
        after_notice
            .iter()
            .map(|c| context_text(c))
            .collect::<Vec<_>>()
    );
    let notice_turn = context_text(&after_notice[2]);
    assert!(
        notice_turn.contains("INDEPENDENT-NOTICE-BODY"),
        "the Notice reaches the model: {notice_turn}"
    );
    assert!(
        !notice_turn.contains("[background completions delivered as a batch]"),
        "a Notice reaction must not consume the paused batch: {notice_turn}"
    );

    // The next real user turn re-arms it: delivered exactly once afterwards.
    handle.prompt("resume after cancel");
    let mut waited = 0;
    while calls.lock().unwrap().len() < 5 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        waited += 1;
        assert!(waited < 3000, "user turn + delivery turn never ran");
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    let snapshots = calls.lock().unwrap().clone();
    assert_eq!(
        snapshots.len(),
        5,
        "the user turn plus exactly one delivery turn; requests: {:?}",
        snapshots
            .iter()
            .map(|c| context_text(c))
            .collect::<Vec<_>>()
    );
    let user_turn = context_text(&snapshots[3]);
    assert!(user_turn.contains("resume after cancel"), "{user_turn}");
    assert!(
        !user_turn.contains("[background completions delivered as a batch]"),
        "the user turn must not consume the paused batch: {user_turn}"
    );
    let delivery = context_text(&snapshots[4]);
    assert!(
        delivery.contains("[background completions delivered as a batch]"),
        "the batch is delivered once after the user turn: {delivery}"
    );
    assert!(
        delivery.contains("#77 late-build"),
        "the delivered batch is the late report: {delivery}"
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "cancel-late-batch")
        .await
        .unwrap();
    let batches = loaded
        .entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                SessionEntry::Notice { text }
                    if text.starts_with("[background completions delivered as a batch]")
            )
        })
        .count();
    assert_eq!(batches, 1, "the batch Notice is committed exactly once");
    // WaitForInput keeps the runner alive until its command channel closes.
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(5), task.join())
        .await
        .expect("the runner must end once the last session handle is dropped")
        .unwrap();
}

#[tokio::test]
async fn detached_daemon_does_not_block_finish_when_idle() {
    // A detached daemon (background:true, detached:true) runs in the shared
    // registry but is NOT tracked as a blocking task: the session finalizes
    // promptly after the final no-tool-call text, and the daemon stays alive
    // in the registry until explicitly cancelled.
    let temp = tempfile::tempdir().unwrap();
    let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
    let (tools, background) =
        crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![background_bash_call("sleep 3600", true)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("daemon started, report done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        tools,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "detached-daemon".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("start daemon".into()));

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "daemon started, report done" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await
    .expect("FinishWhenIdle must finalize with a detached daemon running");
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some(
            "daemon started, report done".into()
        )))
    );
    task.join().await.unwrap();

    // The daemon task is still alive in the shared registry.
    let daemons = background.running();
    assert_eq!(daemons.len(), 1, "daemon must stay registered: {daemons:?}");
    assert_eq!(daemons[0].kind, "bash");
    // Explicitly cancel to avoid leaking the sleep process past the test.
    background.cancel_with_source(daemons[0].id, crate::agent::CancellationSource::System);
    assert!(background.running().is_empty());
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Background bash: the do-not-wait reminder rides as a durable Notice
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
//
// A tool batch that STARTED background work must reach the next provider
// request with the do-not-wait guidance as ONE user-shaped
// `SessionEntry::Notice` after the real tool results — never as trailing
// tool-result text, never as a user prompt, never an extra model call, and
// never a turn end/wake.

/// Positions of the background reminder in one captured provider request.
fn background_reminders(messages: &[Message]) -> Vec<usize> {
    messages
        .iter()
        .enumerate()
        .filter(|(_, message)| {
            matches!(message, Message::User { content, .. }
                if content == crate::agent::BACKGROUND_REMINDER)
        })
        .map(|(index, _)| index)
        .collect()
}

/// Bash-shaped tool that reports STARTED background work through the
/// structured flag only; the receipt text carries no reminder.
struct StartingBashMock(Arc<AtomicUsize>);

#[async_trait]
impl Tool for StartingBashMock {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "reminder test".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        let id = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(ToolOutput {
            content: format!("started background task {id}: build {id}"),
            images: Vec::new(),
            background_started: true,
            audios: Vec::new(),
        })
    }
}

/// Ordinary sibling tool: a plain text result and no background work.
struct OrdinarySiblingMock;

#[async_trait]
impl Tool for OrdinarySiblingMock {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "echo".into(),
            description: "reminder test".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::text("ordinary sibling result"))
    }
}

/// Bash-shaped tool that always fails: a failed result carries no flag, so it
/// can never contribute a reminder.
struct FailingBashMock;

#[async_trait]
impl Tool for FailingBashMock {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "reminder test".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("background task delivery is unavailable".into())
    }
}

fn reminder_bash_call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "bash".into(),
        arguments: "{}".into(),
    }
}

fn reminder_echo_call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "echo".into(),
        arguments: "{}".into(),
    }
}

#[tokio::test]
async fn background_reminder_coalesces_two_launches_into_one_notice_after_the_batch() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![
                            reminder_bash_call("b1"),
                            reminder_bash_call("b2"),
                            reminder_echo_call("e1"),
                        ],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(StartingBashMock(Arc::new(AtomicUsize::new(0)))),
            Box::new(OrdinarySiblingMock),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "bg-reminder-batch".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("start two builds".into()));

    wait_for_calls(&calls, 2).await;
    let request = calls.lock().unwrap()[1].clone();
    // Every real sibling result survives the provider projection, in order.
    let tools: Vec<&Message> = request
        .iter()
        .filter(|message| matches!(message, Message::Tool { .. }))
        .collect();
    assert_eq!(tools.len(), 3, "{request:?}");
    assert!(
        matches!(tools[0], Message::Tool { call_id, content, is_error: false, .. }
        if call_id == "b1" && content.contains("build 1"))
    );
    assert!(
        matches!(tools[1], Message::Tool { call_id, content, is_error: false, .. }
        if call_id == "b2" && content.contains("build 2"))
    );
    assert!(
        matches!(tools[2], Message::Tool { call_id, content, is_error: false, .. }
        if call_id == "e1" && content == "ordinary sibling result")
    );
    // Two launches, one reminder, AFTER the whole batch.
    let last_tool = request
        .iter()
        .rposition(|message| matches!(message, Message::Tool { .. }))
        .unwrap();
    assert_eq!(background_reminders(&request), vec![last_tool + 1]);

    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "done"),
    )
    .await;
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "bg-reminder-batch")
        .await
        .unwrap();
    assert_eq!(
        loaded
            .entries
            .iter()
            .filter(|entry| matches!(
                entry,
                SessionEntry::Notice { text } if text == crate::agent::BACKGROUND_REMINDER
            ))
            .count(),
        1,
        "one durable notice for the whole batch"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn background_reminder_absent_for_failed_and_foreground_batches() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![reminder_bash_call("f1"), reminder_echo_call("e1")],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(FailingBashMock), Box::new(OrdinarySiblingMock)],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "bg-reminder-none".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("run a failing launch".into()));

    wait_for_calls(&calls, 2).await;
    let request = calls.lock().unwrap()[1].clone();
    assert!(
        request
            .iter()
            .any(|message| matches!(message, Message::Tool { call_id, is_error: true, .. } if call_id == "f1")),
        "the failed launch is a real (error) tool result: {request:?}"
    );
    assert!(
        background_reminders(&request).is_empty(),
        "a failed launch and a completed foreground command carry no reminder"
    );
    assert!(
        !request
            .iter()
            .any(|message| matches!(message, Message::Tool { content, .. }
            if content.contains(crate::agent::BACKGROUND_REMINDER))),
        "the reminder never rides in the tool result"
    );
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "done"),
    )
    .await;
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "bg-reminder-none")
        .await
        .unwrap();
    assert!(
        !loaded.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Notice { text } if text == crate::agent::BACKGROUND_REMINDER
        )),
        "no durable reminder for a batch that started nothing"
    );
    drop(handle);
    task.join().await.unwrap();
}

/// Gated POSIX command: prints, signals readiness, then blocks until the gate
/// file exists. Auto-adoption of this foreground command is deterministic and
/// needs no fixed sleep.
#[cfg(unix)]
fn gated_bash_command(temp: &std::path::Path) -> String {
    format!(
        "printf before; touch '{}'; while [ ! -f '{}' ]; do /bin/sleep 0.02; done; printf after",
        temp.join("ready").display(),
        temp.join("gate").display()
    )
}

#[cfg(unix)]
async fn wait_for_path(path: &std::path::Path) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !path.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("command did not reach its synchronization point");
}

#[cfg(unix)]
#[tokio::test]
async fn background_reminder_reaches_the_next_request_once_without_waking_the_turn() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
    // A real bash facade with a short foreground threshold: the gated command
    // is auto-adopted, exactly like a production long-running build.
    let (tools, background) = crate::tools::builtins_with_bash_timeout(
        workspace,
        SandboxPolicy::fixed(None),
        false,
        None,
        Some(std::time::Duration::from_millis(200)),
    );
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "c1".into(),
                            name: "bash".into(),
                            arguments:
                                serde_json::json!({"command": gated_bash_command(temp.path())})
                                    .to_string(),
                        }],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    // Independent work instead of waiting: no poll, no sleep.
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "c2".into(),
                            name: "bash".into(),
                            arguments: serde_json::json!({"command": "printf independent"})
                                .to_string(),
                        }],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("still working".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("background done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        tools,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "bg-reminder".into(),
        IdlePolicy::WaitForInput,
    );
    let mut status = handle.status();
    let task = runner.start(Some("start the long build".into()));

    // Second regular request: the ADOPTED command's real result, then exactly
    // one user-shaped reminder.
    wait_for_calls(&calls, 2).await;
    let second = calls.lock().unwrap()[1].clone();
    let adopted = second
        .iter()
        .position(|message| {
            matches!(message, Message::Tool { name, content, is_error: false, .. }
                if name == "bash"
                    && content.contains("started background task 1")
                    && content.contains("foreground threshold"))
        })
        .unwrap_or_else(|| panic!("adopted bash result missing: {second:?}"));
    let Message::Tool { content, .. } = &second[adopted] else {
        unreachable!()
    };
    assert!(
        !content.contains(crate::agent::BACKGROUND_REMINDER),
        "the reminder is not trailing tool-result text: {content:?}"
    );
    assert_eq!(
        second[adopted + 1],
        Message::User {
            content: crate::agent::BACKGROUND_REMINDER.to_owned(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        "the reminder is the entry immediately after the real tool result"
    );
    assert_eq!(background_reminders(&second), vec![adopted + 1]);
    wait_for_path(&temp.path().join("ready")).await;

    // Third request (an independent foreground command): the reminder is
    // replayed once and the new tool result follows it.
    wait_for_calls(&calls, 3).await;
    let third = calls.lock().unwrap()[2].clone();
    assert_eq!(background_reminders(&third), vec![adopted + 1]);
    let independent = third
        .iter()
        .position(|message| {
            matches!(message, Message::Tool { call_id, content, .. }
                if call_id == "c2" && content.contains("independent"))
        })
        .unwrap_or_else(|| panic!("independent result missing: {third:?}"));
    assert!(
        independent > adopted + 1,
        "the independent result follows the reminder: {third:?}"
    );

    // Natural turn end: the reminder must not arm an extra provider request
    // (it is ingress for the running turn, not a reaction trigger).
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "still working"),
    )
    .await;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            calls_reached(&calls, 4)
        )
        .await
        .is_err(),
        "the reminder must not wake the idle session with an extra request"
    );
    // Provenance: the reminder is never a user prompt, and it is fanned out
    // exactly once (never again through the background-completion channel).
    let log = handle.snapshot();
    assert!(
        !log.iter()
            .any(|event| matches!(event, AgentEvent::UserPrompt { text, .. }
            if text.contains(crate::agent::BACKGROUND_REMINDER))),
        "the reminder must never be a UserPrompt event"
    );
    assert_eq!(
        log.iter()
            .filter(|event| matches!(event, AgentEvent::Notice(text)
                if text == crate::agent::BACKGROUND_REMINDER))
            .count(),
        1,
        "one durable Notice, no duplicate background-channel emission"
    );

    // Release the gated command: its completion arrives automatically and
    // the next turn replays the reminder exactly once (no re-injection).
    std::fs::write(temp.path().join("gate"), "").unwrap();
    wait_for_calls(&calls, 4).await;
    let fourth = calls.lock().unwrap()[3].clone();
    assert_eq!(
        background_reminders(&fourth),
        vec![adopted + 1],
        "reloading/replaying history must not duplicate the reminder"
    );
    assert!(
        fourth
            .iter()
            .any(|message| matches!(message, Message::User { content, .. }
            if content.contains("[background task 1 completed") && content.contains("after"))),
        "the completion output arrives through the completion entry: {fourth:?}"
    );
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "background done"),
    )
    .await;
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;

    // Durable history: exactly one reminder Notice, never re-appended.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "bg-reminder")
        .await
        .unwrap();
    let reminders = loaded
        .entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                SessionEntry::Notice { text } if text == crate::agent::BACKGROUND_REMINDER
            )
        })
        .count();
    assert_eq!(reminders, 1, "durable history holds exactly one reminder");

    // Resuming the persisted history replays it once and appends nothing: the
    // resumed request carries one reminder and the store still holds one.
    let replay_calls = Arc::new(Mutex::new(Vec::new()));
    let mut resumed = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("resumed answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: replay_calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    resumed.restore_history(loaded.entries.clone());
    let (resumed_runner, resumed_handle) = SessionRunner::new(
        resumed,
        SessionStore::Jsonl,
        temp.path().into(),
        "bg-reminder".into(),
        IdlePolicy::WaitForInput,
    );
    let resumed_task = resumed_runner.start(Some("continue".into()));
    wait_for_calls(&replay_calls, 1).await;
    assert_eq!(
        background_reminders(&replay_calls.lock().unwrap()[0]).len(),
        1,
        "the persisted reminder is replayed exactly once"
    );
    drop(resumed_handle);
    resumed_task.join().await.unwrap();
    let reloaded = SessionStore::Jsonl
        .load(temp.path(), "bg-reminder")
        .await
        .unwrap();
    assert_eq!(
        reloaded
            .entries
            .iter()
            .filter(|entry| matches!(
                entry,
                SessionEntry::Notice { text } if text == crate::agent::BACKGROUND_REMINDER
            ))
            .count(),
        1,
        "resuming must not append a second reminder"
    );

    drop(handle);
    task.join().await.unwrap();
    assert!(background.running().is_empty());
}

#[tokio::test]
async fn content_and_tool_calls_in_same_round_still_block_and_complete() {
    // An assistant message carrying BOTH content and a background tool call
    // must not finalize: the content and the tool result are persisted, the
    // model is called again, and the Completed answer comes from the last
    // no-tool-call round (after the completion was delivered).
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: Some("plan: start build".into()),
                    tool_calls: vec![background_bash_call("cargo build", false)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("still waiting".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("final done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        vec![Box::new(MockBackgroundBash {
            id: 9,
            label: "cargo build",
            sender: sender.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "content-calls".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("go".into()));

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "still waiting" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(
        !matches!(*status.borrow(), SessionStatus::Finished(_)),
        "content + background tool call must not finalize the session"
    );

    sender
        .lock()
        .unwrap()
        .as_ref()
        .expect("agent must wire the bash completion sender")
        .send(AgentEvent::BackgroundCompleted {
            archived_only: false,
            id: 9,
            output: "build ok".into(),
            label: Some("cargo build".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        })
        .unwrap();
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "final done" => break,
            AgentEvent::Error(text) => panic!("follow-up turn failed: {text}"),
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("final done".into())))
    );
    task.join().await.unwrap();

    // Both the content-bearing assistant message and the tool result were
    // persisted; the answer comes from the last no-tool-call round.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "content-calls")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Assistant(message)
        } if message.content.as_deref() == Some("plan: start build")
    )));
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool { content, .. }
        } if content == "started background task 9: cargo build"
    )));
}

#[tokio::test]
async fn completion_arriving_during_last_model_round_is_committed_before_finalize() {
    // The completion arrives while the last model request (which produces
    // the final no-tool-call text) is still in flight. The runner must
    // commit the completion and start a model round that responds to it —
    // never finalize with the pre-completion answer.
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(BlockingContextCaptureModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![background_bash_call("cargo build", false)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("final answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("reacted to completion".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            block_call: 2,
            entered: entered.clone(),
            release: release.clone(),
            dropped: None,
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![Box::new(MockBackgroundBash {
            id: 9,
            label: "cargo build",
            sender: sender.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "completion-inflight".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("build".into()));

    // Wait until the final model round is in flight, deliver the completion,
    // then release the round.
    entered.notified().await;
    sender
        .lock()
        .unwrap()
        .as_ref()
        .expect("agent must wire the bash completion sender")
        .send(AgentEvent::BackgroundCompleted {
            archived_only: false,
            id: 9,
            output: "build ok".into(),
            label: Some("cargo build".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        })
        .unwrap();
    release.notify_one();

    // The runner commits the completion first, then starts the responding
    // model round: the session finalizes with THAT round's answer, proving
    // it did not finalize with the pre-completion "final answer".
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "reacted to completion" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some(
            "reacted to completion".into()
        )))
    );
    task.join().await.unwrap();

    // The completion entry was durably committed before the responding
    // model round ran (the round's context carries it as a user message).
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "completion-inflight")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::BackgroundCompletion { id, output, .. } if *id == 9 && output == "build ok"
    )));
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 3, "round + completion round: {calls:?}");
        assert!(
            calls[2].iter().any(|message| matches!(
                message,
                Message::User { content, .. }
                    if content.contains("[background task 9 completed: cargo build]")
                        && content.contains("build ok")
            )),
            "the responding model round must see the committed completion: {:?}",
            calls[2]
        );
    }
}

/// Bash tool that sends its own background completion from inside
/// `execute`, so the completion is in the agent's channel while the tool
/// is still running (deterministic mid-tool delivery).
struct SelfCompletingBash {
    id: u64,
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>>,
}

#[async_trait]
impl Tool for SelfCompletingBash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        self.sender
            .lock()
            .unwrap()
            .as_ref()
            .expect("agent must wire the bash completion sender")
            .send(AgentEvent::BackgroundCompleted {
                archived_only: false,
                id: self.id,
                output: "build ok".into(),
                label: Some("cargo build".into()),
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: None,
                cancellation_source: None,
            })
            .unwrap();
        Ok(ToolOutput::text(format!(
            "started background task {}: cargo build",
            self.id
        )))
    }
    fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
}

#[tokio::test]
async fn completion_arriving_during_tool_batch_is_visible_to_next_provider_call_without_followup() {
    // A completion delivered while the tool batch executes must be
    // committed after the batch's last Tool result, before the next
    // provider call sees it — no follow-up turn starts.
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::Jsonl;
    let sender = Arc::new(Mutex::new(None));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![background_bash_call("cargo build", false)],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("all done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(SelfCompletingBash {
            id: 9,
            sender: sender.clone(),
        })],
    );
    let (runner, _) = SessionRunner::new(
        agent,
        store.clone(),
        temp.path().into(),
        "mid-turn-bg".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("go".into()));

    // A clean join proves exactly two model calls (a regression would panic on a third).
    task.join().await.unwrap();

    // Persisted order: Assistant(tool_calls) -> Tool -> BackgroundCompletion.
    let loaded = store.load(temp.path(), "mid-turn-bg").await.unwrap();
    let order: Vec<&str> = loaded
        .entries
        .iter()
        .map(|entry| match entry {
            SessionEntry::BackgroundCompletion { .. } => "completion",
            SessionEntry::Message { message, .. } => match message {
                Message::Assistant(m) if !m.tool_calls.is_empty() => "assistant",
                Message::Tool { .. } => "tool",
                _ => "other",
            },
            _ => "other",
        })
        .collect();
    assert_eq!(order, ["other", "assistant", "tool", "completion", "other"]);

    let calls = calls.lock().unwrap();
    assert!(
        calls.len() == 2
            && calls[1].iter().any(
                |m| matches!(m, Message::User { content, .. } if content.contains("build ok"))
            ),
        "no extra follow-up turn; next call must see the completion: {calls:?}"
    );
}

#[tokio::test]
async fn empty_content_without_tool_calls_is_a_natural_turn_end() {
    // An assistant message with empty content and no tool calls is a
    // natural turn end: FinishWhenIdle finalizes as Completed(None) —
    // "pure text" must not be implemented as "non-empty content required".
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![AssistantMessage {
                content: None,
                tool_calls: vec![],
                reasoning: None,
            }]
            .into(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "empty-content".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("prompt".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(None))
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "empty-content")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Assistant(message)
        } if message.tool_calls.is_empty()
    )));
    task.join().await.unwrap();
}

#[tokio::test]
async fn finish_when_idle_waits_indefinitely_for_blocking_completion() {
    // Control: without a finite timeout, the session
    // must NOT finalize early while a blocking background task runs; it
    // only finalizes after the completion is delivered and the model runs
    // its final round.
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![background_bash_call("cargo build", false)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("build started, waiting".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("build done, final".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        vec![Box::new(MockBackgroundBash {
            id: 9,
            label: "cargo build",
            sender: sender.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "finalize-wait-none".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("run build".into()));

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "build started, waiting" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    // A short window must pass without any finalize.
    let early = tokio::time::timeout(
        std::time::Duration::from_millis(400),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await;
    assert!(
        early.is_err(),
        "the session must keep waiting for the background task"
    );

    // Deliver the completion: normal path resumes and finalizes.
    sender
        .lock()
        .unwrap()
        .as_ref()
        .expect("agent must wire the bash completion sender")
        .send(AgentEvent::BackgroundCompleted {
            archived_only: false,
            id: 9,
            output: "build ok".into(),
            label: Some("cargo build".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        })
        .unwrap();
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "build done, final" => break,
            AgentEvent::Error(text) => panic!("follow-up turn failed: {text}"),
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("build done, final".into())))
    );
    task.join().await.unwrap();
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Steering v2 — step 1: lock the new release contract with tests
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
//
// NEW CONTRACT (oracle-approved; step 2 will rework the runner, this step
// only defines the behavior):
//
//   cancel == release. A Cancel command never terminates the subagent and
//   never leaves a persistent "cancelled" state. It preempts the CURRENT
//   operation (the in-flight future is dropped) so queued messages are
//   processed immediately; whether the subagent ends is decided solely by
//   whether the turns started after the release complete naturally.
//
//   1. Busy + queued prompt -> release -> in-flight future dropped (its
//      output never committed) -> queued prompt durably committed
//      (PromptConsumed + UserPrompt) -> new turn completes naturally ->
//      Finished(Completed).
//   2. Multiple queued prompts are consumed in ONE batch (one model call,
//      FIFO order).
//   3. Release racing an operation's own completion: the completed output
//      is committed first — never lost — and with nothing queued the
//      FinishWhenIdle session then finalizes (Completed, since the turn
//      already ended naturally) instead of parking in a stale state.
//   4. Release during a tool: the interrupted tool call is never committed;
//      the next provider context synthesizes an error result for it
//      (repair_tool_pairs), so tool pairs stay legal on the wire.
//   5. Release during compaction: no Compaction entry, no projection.
//   6. Release with NO queued prompt: no cross-turn "cancelled keep-alive"
//      state. WaitForInput returns to Idle (and stays usable); FinishWhenIdle
//      finalizes Cancelled directly (an emergency cancel must not linger).
//   7. WaitForInput ("btw") processes queued prompts exactly like
//      FinishWhenIdle, but returns to Idle afterwards — it never finishes
//      naturally.
//   8. Hard termination (DELETE / task-panel cancel) is the runner-task
//      abort and keeps aborting the in-flight operation immediately
//      (runner-level pin here; end-to-end pin in
//      server::delete_subagent_session_aborts_delegate_runner_and_cleans_up).
//   9. Sync parent abandonment still aborts the child runner (pinned in
//      delegate_tests::sync_abandon_aborts_runner_and_cleans_session).
//
// STATUS under the CURRENT implementation (step 2 implemented: the
// cross-turn `cancelled` flag is gone — a Cancel is a local release
// handled at each operation boundary):
//   * ALL 10 steer_* tests are GREEN, including the three that were RED
//     under step 1's old keep-alive semantics
//     (steer_release_*without_queued_prompt_finish_when_idle* and
//     steer_release_racing_round_completion_*).
//   * OLD-contract tests removed/reworked in step 2:
//     - deleted: cancel_keeps_finish_when_idle_session_alive_for_follow_up,
//       cancel_then_compact_keeps_finish_when_idle_session_alive_for_follow_up
//       (they asserted "cancel keeps the FinishWhenIdle session alive for
//       follow-up" — the exact "infinite keep-alive" state step 2 removed).
//     - reworked to the stale-release contract (commit-before-release
//       assertions kept, final state changed from "Idle and stays alive" to
//       Finished): completed_tool_result_is_committed_before_stale_cancel
//       (Finished(Cancelled)), in_flight_compaction_cancel_has_no_entry_or_projection
//       (Finished(Cancelled)), completed_round_is_committed_before_stale_cancel
//       (Finished(Completed) — the round completed naturally, the release is
//       stale), completed_compaction_is_committed_before_stale_cancel
//       (Finished(Cancelled)).
//   * cancel_with_queued_message_keeps_processing_it keeps its observable
//     behavior and matches contract 1 — kept as-is.

/// Blocks inside the tool until released; used to hold a tool execution in
/// flight while a release (cancel) is delivered.
struct BlockingNoopTool {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Tool for BlockingNoopTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "blocker".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolOutput::text("blocked tool result"))
    }
}

/// Preemptible model: the first call blocks until released while holding a
/// drop probe, so a test can observe the in-flight future being dropped by
/// a release (cancel) — proof of preemption. Later calls serve `replies`
/// normally.
struct PreemptibleModel {
    replies: VecDeque<anyhow::Result<AssistantMessage>>,
    block_first: bool,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    dropped: Arc<Notify>,
}

#[async_trait]
impl Model for PreemptibleModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        let reply = self.replies.pop_front().expect("unexpected model call");
        if self.block_first {
            self.block_first = false;
            let _probe = DropProbe(self.dropped.clone());
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok((reply?, None))
    }
}

#[tokio::test]
async fn steer_release_preempts_in_flight_round_and_runs_queued_prompt_to_natural_completion() {
    // Contract 1: Busy + queued prompt -> release -> the in-flight model
    // future is dropped (preempted, its output never committed) -> the
    // queued prompt is durably committed with PromptConsumed + UserPrompt ->
    // the new turn completes naturally -> Finished(Completed).
    let temp = tempfile::tempdir().unwrap();
    let (entered, release, dropped) = (
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
    );
    let agent = Agent::new(
        Box::new(PreemptibleModel {
            replies: vec![
                Ok(AssistantMessage {
                    content: Some("interrupted".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                }),
                Ok(AssistantMessage {
                    content: Some("queued answer".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                }),
            ]
            .into(),
            block_first: true,
            entered: entered.clone(),
            release: release.clone(),
            dropped: dropped.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-release-preempt".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("initial".into()));

    entered.notified().await;
    handle.prompt("queued prompt");
    handle.cancel();

    // The release drops the in-flight model future before it can produce
    // output (the probe notifies exactly when the drop lands).
    dropped.notified().await;
    release.notify_one();

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::Display(text) if text == "turn cancelled" => break,
            _ => {}
        }
    }
    // The queued prompt is consumed (PromptConsumed) and committed
    // (UserPrompt) before the new turn starts.
    let mut saw_consumed = false;
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::PromptConsumed => saw_consumed = true,
            AgentEvent::UserPrompt { text, .. } if text == "queued prompt" && saw_consumed => break,
            AgentEvent::UserPrompt { .. } => panic!("UserPrompt arrived before PromptConsumed"),
            _ => {}
        }
    }
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "queued answer" => break,
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("queued answer".into())))
    );
    task.join().await.unwrap();

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "steer-release-preempt")
        .await
        .unwrap();
    assert!(
        !loaded.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Message {
                message: Message::Assistant(message)
            } if message.content.as_deref() == Some("interrupted")
        )),
        "a preempted round must never commit its output"
    );
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, .. }
        } if content == "queued prompt"
    )));
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Assistant(message)
        } if message.content.as_deref() == Some("queued answer")
    )));
}

#[tokio::test]
async fn steer_release_batches_multiple_queued_prompts_into_one_turn() {
    // Contract 2: several prompts queued while busy are consumed in ONE
    // batch after the release — one model call whose context joins them in
    // FIFO order.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let dropped = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(BlockingContextCaptureModel {
            replies: vec![
                AssistantMessage {
                    content: Some("interrupted".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("batch answer".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
            ]
            .into(),
            block_call: 1,
            entered: entered.clone(),
            release: release.clone(),
            dropped: Some(dropped.clone()),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-batch".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("initial".into()));

    entered.notified().await;
    handle.prompt("first queued");
    handle.prompt("second queued");
    handle.prompt("third queued");
    handle.cancel();
    // Wait until the release has actually dropped the in-flight model
    // future (the drop probe fires only on preemption) before releasing the
    // block — otherwise the round could complete naturally and the release
    // would go stale (no "turn cancelled", wrong path for this contract).
    dropped.notified().await;
    release.notify_one(); // the future is gone; harmless

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::Display(text) if text == "turn cancelled" => break,
            _ => {}
        }
    }
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "batch answer" => break,
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("batch answer".into())))
    );
    task.join().await.unwrap();

    let calls = calls.lock().unwrap();
    assert_eq!(
        calls.len(),
        2,
        "preempted round + one batched turn: {calls:?}"
    );
    let users: Vec<&str> = calls[1]
        .iter()
        .filter_map(|message| match message {
            Message::User { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        users,
        vec!["initial", "first queued\n\nsecond queued\n\nthird queued"],
        "all queued prompts must be joined FIFO in a single batch"
    );
}

#[tokio::test]
async fn steer_release_racing_round_completion_commits_answer_then_finalizes() {
    // Contract 3: when the release races the round's own completion, the
    // completed output is committed first (never lost). With nothing queued
    // the FinishWhenIdle session then finalizes with that completed answer
    // instead of parking in a stale "cancelled" Idle state.
    let temp = tempfile::tempdir().unwrap();
    let commands = Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(CompletingWithCancelModel {
            reply: Some("completed answer".into()),
            commands: commands.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-race-round".into(),
        IdlePolicy::FinishWhenIdle,
    );
    *commands.lock().unwrap() = Some(handle.commands.clone());
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("prompt".into()));

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "completed answer" => break,
            AgentEvent::Display(text) if text == "turn cancelled" => break,
            _ => {}
        }
    }
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await
    .expect("FinishWhenIdle must finalize after a stale release with no queued prompt");
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("completed answer".into())))
    );
    task.join().await.unwrap();

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "steer-race-round")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Assistant(message)
        } if message.content.as_deref() == Some("completed answer")
    )));
}

#[tokio::test]
async fn steer_release_during_tool_keeps_next_provider_context_legal() {
    // Contract 4: releasing mid-tool drops the tool future; the interrupted
    // tool call is never committed, and the next provider context
    // synthesizes an error result for it (repair_tool_pairs), so the wire
    // never sees an unpaired tool_call.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "call-1".into(),
                            name: "blocker".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(BlockingNoopTool {
            entered: entered.clone(),
            release: release.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-tool-release".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("initial".into()));

    entered.notified().await; // tool execution in flight
    handle.prompt("queued after release");
    handle.cancel();

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::Display(text) if text == "turn cancelled" => break,
            _ => {}
        }
    }
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "done" => break,
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    // The guard is scoped so it is dropped before the awaited reload below.
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "tool round + follow-up round: {calls:?}");
        let final_context = &calls[1];
        assert_eq!(
            repair_tool_pairs(final_context.clone()),
            *final_context,
            "derived context must already be a fixed point: {final_context:?}"
        );
        let tool_messages: Vec<&Message> = final_context
            .iter()
            .filter(|message| matches!(message, Message::Tool { .. }))
            .collect();
        assert_eq!(tool_messages.len(), 1);
        assert!(matches!(
            tool_messages[0],
            Message::Tool {
                call_id,
                name,
                content,
                is_error: true,
                synthetic: true,
                ..
            } if call_id == "call-1"
                && name == "blocker"
                && content == "[turn interrupted before a tool result was produced]"
        ));
    }
    // The interrupted tool call never produced a committed tool entry.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "steer-tool-release")
        .await
        .unwrap();
    assert!(!loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool { .. }
        }
    )));
}

#[tokio::test]
async fn steer_release_during_compaction_leaves_no_projection_and_runs_queued_prompt() {
    // Contract 5: releasing during compaction drops the compaction future —
    // no Compaction entry, no "compacted:" projection — and the queued
    // prompt then opens a fresh turn that completes naturally.
    let temp = tempfile::tempdir().unwrap();
    let (mut agent, entered, _release) = recovering_agent(
        vec![
            Ok(AssistantMessage {
                content: Some("interrupted summary".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
            Ok(AssistantMessage {
                content: Some("queued answer".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
        ],
        true,
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-compact-release".into(),
        IdlePolicy::FinishWhenIdle,
    );
    handle.compact();
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    entered.notified().await;
    handle.prompt("queued during compaction");
    handle.cancel();

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::Display(text) if text == "compaction cancelled" => break,
            _ => {}
        }
    }
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::UserPrompt { text, .. } if text == "queued during compaction" => break,
            _ => {}
        }
    }
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "queued answer" => break,
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("queued answer".into())))
    );
    task.join().await.unwrap();

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "steer-compact-release")
        .await
        .unwrap();
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. })),
        "a released compaction must leave no entry"
    );
    assert!(
        !handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::Display(text) if text.starts_with("compacted:")
        )),
        "a released compaction must leave no projection"
    );
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, .. }
        } if content == "queued during compaction"
    )));
}

#[tokio::test]
async fn steer_release_without_queued_prompt_finish_when_idle_finalizes_cancelled() {
    // Contract 6 (FinishWhenIdle side): a release with nothing queued must
    // not leave the session parked in a stale cross-turn "cancelled" Idle
    // state ("infinite keep-alive"). There is no follow-up to wait for, so
    // the session finalizes Cancelled directly at the release boundary (the
    // local `Steering::ReleasedIdle` outcome — there is no persistent
    // cross-turn "cancelled" state).
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, _release) = recovering_agent(
        vec![Ok(AssistantMessage {
            content: Some("interrupted".into()),
            tool_calls: Vec::new(),
            reasoning: None,
        })],
        true,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-release-noqueue".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, _) = handle.attach();
    let task = runner.start(Some("initial".into()));
    entered.notified().await;
    handle.cancel();

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::Display(text) if text == "turn cancelled" => break,
            _ => {}
        }
    }
    let mut status = handle.status();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await
    .expect("release with no queued prompt must finalize a FinishWhenIdle session (no infinite keep-alive)");
    assert_eq!(result, SessionStatus::Finished(SessionResult::Cancelled));
    task.join().await.unwrap();

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "steer-release-noqueue")
        .await
        .unwrap();
    assert!(
        !loaded.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Message {
                message: Message::Assistant(_)
            }
        )),
        "no interrupted output may be committed"
    );
}

#[tokio::test]
async fn steer_release_during_tool_without_queued_prompt_finish_when_idle_finalizes_cancelled() {
    // Contract 6, tool path: the same no-queued-prompt release while a tool
    // is executing must also finalize Cancelled at the release boundary
    // instead of lingering at Idle.
    let temp = tempfile::tempdir().unwrap();
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "blocker".into(),
                    arguments: "{}".into(),
                }],
                reasoning: None,
            }]
            .into(),
        }),
        vec![Box::new(BlockingNoopTool {
            entered: entered.clone(),
            release: release.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-tool-noqueue".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, _) = handle.attach();
    let task = runner.start(Some("initial".into()));
    entered.notified().await;
    handle.cancel();

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::Display(text) if text == "turn cancelled" => break,
            _ => {}
        }
    }
    let mut status = handle.status();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await
    .expect("release during a tool with no queued prompt must finalize (no infinite keep-alive)");
    assert_eq!(result, SessionStatus::Finished(SessionResult::Cancelled));
    task.join().await.unwrap();
}

#[tokio::test]
async fn steer_release_with_queued_compact_finish_when_idle_drops_the_compact() {
    // Contract 6 variant: a Compact queued behind an in-flight round is an
    // internal maintenance command, not a user message. When the release
    // finalizes the FinishWhenIdle session as Cancelled (nothing queued
    // user-side), the queued Compact is dropped without ever running —
    // cancel = flush applies to queued messages only.
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, _release) = recovering_agent(
        vec![Ok(AssistantMessage {
            content: Some("interrupted".into()),
            tool_calls: Vec::new(),
            reasoning: None,
        })],
        true,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-compact-drop".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, _) = handle.attach();
    let task = runner.start(Some("initial".into()));
    entered.notified().await; // round in flight
    handle.compact(); // queued, never started
    handle.cancel(); // release

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::Display(text) if text == "turn cancelled" => break,
            _ => {}
        }
    }
    let mut status = handle.status();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await
    .expect("release with a queued Compact and no prompts must finalize a FinishWhenIdle session");
    assert_eq!(result, SessionStatus::Finished(SessionResult::Cancelled));
    task.join().await.unwrap();

    // The queued Compact never ran: no Compaction entry, no projection.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "steer-compact-drop")
        .await
        .unwrap();
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. })),
        "a release-dropped queued Compact must leave no Compaction entry"
    );
    assert!(
        !handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::Display(text) if text.starts_with("compacted:")
        )),
        "a release-dropped queued Compact must leave no projection"
    );
}

#[tokio::test]
async fn steer_release_without_queued_prompt_wait_for_input_returns_to_idle() {
    // Contract 6 (WaitForInput side): the same release parks the session at
    // Idle — ready for a future prompt, never Finished — because a
    // WaitForInput session is long-lived by policy.
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, _release) = recovering_agent(
        vec![
            Ok(AssistantMessage {
                content: Some("interrupted".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
            Ok(AssistantMessage {
                content: Some("follow-up answer".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
        ],
        true,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-wfi-noqueue".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("initial".into()));
    entered.notified().await;
    handle.cancel();

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::Display(text) if text == "turn cancelled" => break,
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(!matches!(*status.borrow(), SessionStatus::Finished(_)));

    // The session is alive and waiting: a follow-up prompt still works.
    handle.prompt("follow up");
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "follow-up answer" => break,
            AgentEvent::Error(_) => panic!("follow-up turn failed"),
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(!matches!(*status.borrow(), SessionStatus::Finished(_)));
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn steer_btw_wait_for_input_consumes_queued_prompts_then_returns_to_idle() {
    // Contract 7: a WaitForInput session ("btw") processes queued prompts
    // after a release exactly like FinishWhenIdle, but returns to Idle
    // afterwards — it never finishes naturally.
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, _release) = recovering_agent(
        vec![
            Ok(AssistantMessage {
                content: Some("interrupted".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
            Ok(AssistantMessage {
                content: Some("queued answer".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
            Ok(AssistantMessage {
                content: Some("follow-up answer".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
        ],
        true,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-btw".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("initial".into()));
    entered.notified().await;
    handle.prompt("queued while busy");
    handle.cancel();

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::Display(text) if text == "turn cancelled" => break,
            _ => {}
        }
    }
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "queued answer" => break,
            _ => {}
        }
    }
    // Processed, back at Idle — not finished.
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(!matches!(*status.borrow(), SessionStatus::Finished(_)));

    // The session is still alive for a plain follow-up prompt.
    handle.prompt("follow up");
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "follow-up answer" => break,
            AgentEvent::Error(_) => panic!("follow-up turn failed"),
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(!matches!(*status.borrow(), SessionStatus::Finished(_)));
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn steer_hard_abort_still_drops_in_flight_operation_immediately() {
    // Contract 8: the DELETE / task-panel hard termination is the runner
    // task abort — it must keep working unchanged: the in-flight operation
    // is dropped immediately, its side effects never run, and the handle
    // stops accepting commands.
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let side_effects = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new(
        Box::new(DropProbeModel {
            entered: entered.clone(),
            release: release.clone(),
            dropped: dropped.clone(),
            side_effects: side_effects.clone(),
        }),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-hard-abort".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let mut task = runner.start(Some("start".into()));
    entered.notified().await;
    task.abort();
    dropped.notified().await;
    release.notify_one();
    tokio::task::yield_now().await;
    assert_eq!(side_effects.load(Ordering::SeqCst), 0);
    // The handle is closed: further prompts are silently dropped.
    let before = handle.snapshot();
    handle.prompt("too late");
    assert_eq!(handle.snapshot(), before);
    drop(task);
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Steering v2 — step 3: idle-select blind spots (B1/B2a/B3/B4)
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

#[tokio::test]
async fn steer_cancel_while_idle_waiting_on_blocking_background_finalizes_cancelled_immediately() {
    // B1: a FinishWhenIdle session parked at the idle select waiting for a
    // blocking background task must finalize
    // Cancelled IMMEDIATELY on a cancel — it must not keep sleeping out the
    // the idle wait. The background task is NOT cancelled (it stays in
    // the shared registry), and the session ends through the explicit Cancel
    // path, rather than remaining indefinitely blocked on the background task.
    let temp = tempfile::tempdir().unwrap();
    let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
    let (tools, background) =
        crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![background_bash_call("sleep 30", false)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("build started, waiting".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        tools,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-bg-cancel".into(),
        IdlePolicy::FinishWhenIdle,
    );
    // The explicit Cancel must finalize immediately; without it, the session
    // would remain indefinitely blocked on the unfinished background task.
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("run build".into()));

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "build started, waiting" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    // The session parks at Idle: the unfinished blocking background task
    // prevents natural finalization.
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;

    handle.cancel();

    // The explicit Cancel finalizes Cancelled immediately instead of leaving
    // the session indefinitely blocked on the unfinished background task.
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await
    .expect(
        "cancel at the idle select must finalize Cancelled immediately, without waiting for task completion",
    );
    assert_eq!(result, SessionStatus::Finished(SessionResult::Cancelled));
    task.join().await.unwrap();

    // The background task was NOT cancelled: it is still registered in the
    // shared registry after the subagent finalized.
    let tasks = background.running();
    assert_eq!(tasks.len(), 1, "task must stay registered: {tasks:?}");
    assert_eq!(tasks[0].kind, "bash");
    // Explicitly cancel to avoid leaking the sleep process past the test.
    background.cancel_with_source(tasks[0].id, crate::agent::CancellationSource::System);
    assert!(background.running().is_empty());
}

#[tokio::test]
async fn steer_cancel_then_prompt_at_idle_with_blocking_background_runs_queued_turn_then_bg_completion_round()
 {
    // B1 variant: cancel + prompt in the same tick at the idle select while
    // a blocking background task runs. The release is recomputed as
    // ReleasedWithPrompts (merge_steering classifies from the final queue
    // state, and the idle-select site only finalizes the no-prompts case),
    // so the queued prompt opens a fresh turn that completes naturally; the
    // later background completion then injects the empty synthetic prompt
    // and drives a final round — the session finalizes Completed through
    // that round, rather than remaining indefinitely blocked.
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![background_bash_call("cargo build", false)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("build started, waiting".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("queued follow-up answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("bg done, final".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        vec![Box::new(MockBackgroundBash {
            id: 9,
            label: "cargo build",
            sender: sender.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-bg-cancel-prompt".into(),
        IdlePolicy::FinishWhenIdle,
    );
    // Without the explicit Cancel plus queued prompt, the session would
    // remain indefinitely blocked on the unfinished background task instead
    // of running the queued turn.
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("run build".into()));

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "build started, waiting" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;

    // cancel + prompt back-to-back (single-threaded test runtime: both land
    // in the channel before the runner polls again): the release classifies
    // as ReleasedWithPrompts and the queued prompt runs as a fresh turn.
    handle.cancel();
    handle.prompt("follow up");
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::UserPrompt { text, .. } if text == "follow up" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "queued follow-up answer" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }

    // The blocking background task completes: the runner commits the
    // completion and injects the empty synthetic prompt, driving a final
    // model round whose answer finalizes the session.
    sender
        .lock()
        .unwrap()
        .as_ref()
        .expect("agent must wire the bash completion sender")
        .send(AgentEvent::BackgroundCompleted {
            archived_only: false,
            id: 9,
            output: "build ok".into(),
            label: Some("cargo build".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        })
        .unwrap();
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "bg done, final" => break,
            AgentEvent::Error(text) => panic!("follow-up turn failed: {text}"),
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("bg done, final".into())))
    );
    task.join().await.unwrap();
}

#[tokio::test]
async fn steer_cancel_then_prompt_at_idle_select_wait_for_input_opens_new_turn_and_double_cancel_is_noop()
 {
    // B2a + B3: a WaitForInput session parked at the idle select receives a
    // Cancel (release) — it returns to Idle (never Finished) — then an
    // immediate follow-up prompt opens a fresh turn that completes normally
    // (pins the merge_steering recompute at the idle-select command intake
    // and the release-returns-to-Idle path under WaitForInput). B3 rides
    // along: a second Cancel sent while Idle is a no-op — the session state
    // stays Idle, unchanged.
    let temp = tempfile::tempdir().unwrap();
    let (agent, _entered, _release) = recovering_agent(
        vec![
            Ok(AssistantMessage {
                content: Some("first answer".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
            Ok(AssistantMessage {
                content: Some("follow-up answer".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
        ],
        false, // no blocking: the first turn completes naturally
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-wfi-idle-cancel".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("initial".into()));

    // First turn completes naturally -> the runner parks at the idle select.
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "first answer" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;

    // B3 first: a Cancel at the idle select is a release that returns to
    // Idle; a second Cancel right behind it is a no-op — the session state
    // stays Idle, never Finished.
    handle.cancel();
    handle.cancel();
    tokio::task::yield_now().await;
    tokio::task::yield_now().await; // let the runner consume both cancels
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(
        !matches!(*status.borrow(), SessionStatus::Finished(_)),
        "double cancel must not change the WaitForInput session state"
    );

    // B2a: the prompt that follows the cancels opens a fresh turn that
    // completes normally.
    handle.prompt("follow up");
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "follow-up answer" => break,
            AgentEvent::Error(text) => panic!("follow-up turn failed: {text}"),
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    assert!(!matches!(*status.borrow(), SessionStatus::Finished(_)));
    drop(handle);
    drop(task);
}

#[tokio::test]
async fn steer_fifo_queued_compact_prompt_cancel_runs_compact_before_prompt() {
    // B4: [Compact, prompt, cancel] queued while a round is in flight. The
    // cancel releases the round; the pending queue keeps its FIFO order, so
    // the outer loop runs the Compact FIRST (the compact-first branch only
    // pops when Compact is at the front) and the queued prompt SECOND — the
    // Compaction entry lands before the prompt's User entry, and the prompt
    // turn then completes naturally.
    let temp = tempfile::tempdir().unwrap();
    let (mut agent, entered, _release) = recovering_agent(
        vec![
            Ok(AssistantMessage {
                content: Some("interrupted".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
            Ok(AssistantMessage {
                content: Some("The compact summary of the earlier conversation preserves the earlier question and the assistant's earlier reply, plus the context needed to continue with the current work.".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
            Ok(AssistantMessage {
                content: Some("queued answer".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            }),
        ],
        true,
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "steer-fifo".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("initial".into()));

    entered.notified().await; // round in flight
    handle.compact();
    handle.prompt("queued prompt");
    handle.cancel();

    // The release preempts the round ("turn cancelled"), then the queue is
    // drained in FIFO order: compact first (compacted: projection Notice),
    // prompt second (UserPrompt).
    let mut order: Vec<String> = Vec::new();
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::Display(text)
                if text == "turn cancelled" || text.starts_with("compacted:") =>
            {
                order.push(text);
            }
            AgentEvent::UserPrompt { text, .. } if text == "queued prompt" => {
                order.push("user:queued prompt".into());
                break;
            }
            _ => {}
        }
    }
    let cancelled = order
        .iter()
        .position(|text| text == "turn cancelled")
        .expect("the release must emit 'turn cancelled'");
    let compact = order
        .iter()
        .position(|text| text.starts_with("compacted:"))
        .expect("the queued Compact must run before the prompt (FIFO)");
    assert!(
        cancelled < compact,
        "release first, then compact: {order:?}"
    );
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "queued answer" => break,
            AgentEvent::Error(text) => panic!("queued turn failed: {text}"),
            _ => {}
        }
    }
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("queued answer".into())))
    );
    task.join().await.unwrap();

    // Durable FIFO proof: in the session file the Compaction entry precedes
    // the queued prompt's User entry.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "steer-fifo")
        .await
        .unwrap();
    let compact_idx = loaded
        .entries
        .iter()
        .position(|entry| matches!(entry, SessionEntry::Compaction { .. }))
        .expect("compaction must run before the prompt");
    let prompt_idx = loaded
        .entries
        .iter()
        .position(|entry| {
            matches!(
                entry,
                SessionEntry::Message {
                    message: Message::User { content, .. }
                } if content == "queued prompt"
            )
        })
        .expect("queued prompt must run after the compaction");
    assert!(
        compact_idx < prompt_idx,
        "FIFO: Compaction entry ({compact_idx}) must precede the queued prompt ({prompt_idx})"
    );
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Compaction { summary, .. } if summary == "The compact summary of the earlier conversation preserves the earlier question and the assistant's earlier reply, plus the context needed to continue with the current work."
    )));
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Session goals: commands, tool CAS, persistence, isolation
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

async fn wait_for_goal(
    handle: &SessionHandle,
    expected: impl Fn(Option<&crate::agent::GoalSnapshot>) -> bool,
) {
    for _ in 0..400 {
        if expected(handle.goal().as_ref()) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("goal condition not met in time");
}

async fn wait_for_notify(notify: &Notify, label: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
}

async fn wait_for_log_event(handle: &SessionHandle, expected: impl Fn(&AgentEvent) -> bool) {
    // The bound is a guard against hanging the suite, not the expected wait:
    // a loaded machine can take far longer than the old fixed 2 s window to
    // produce the event.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if handle.snapshot().iter().any(&expected) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("expected session event did not arrive within 30s");
}

#[test]
fn goal_command_reports_closed_channel_and_live_send() {
    // Live channel: goal_command returns true — the command was accepted
    // for queuing (the runner applies it asynchronously).
    let (live_handle, _emitter, _receiver) = session_test_channel();
    assert!(live_handle.goal_command(GoalCommand::Create {
        objective: "ship it".into(),
        success_criteria: vec![],
    }));

    // Closed channel (receiver dropped) with status NOT Finished: must
    // return false — the closed-channel fallback is reachable without the
    // Finished status precheck (HTTP POST relies on this exact path for
    // its 409 when the runner task has exited).
    let (closed_handle, _emitter, receiver) = session_test_channel();
    drop(receiver);
    assert_eq!(
        &*closed_handle.status().borrow(),
        &SessionStatus::Idle,
        "precondition: status must be Idle, not Finished"
    );
    assert!(!closed_handle.goal_command(GoalCommand::Create {
        objective: "nope".into(),
        success_criteria: vec![],
    }));
    assert!(!closed_handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Clear)));
}

#[tokio::test]
async fn goal_commands_create_actions_and_clear_persist_and_fan_out() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::new(),
        }),
        // KeepAliveTool holds the background sender open so the idle
        // WaitForInput runner does not finalize Closed between commands.
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-sess".into(),
        IdlePolicy::WaitForInput,
    );
    let _task = runner.start(None);
    assert!(handle.goal().is_none());

    // Human create: revision 1, active.
    handle.goal_command(GoalCommand::Create {
        objective: "ship the goal system".into(),
        success_criteria: vec!["tests pass".into()],
    });
    wait_for_goal(&handle, |g| g.is_some()).await;
    let goal = handle.goal().unwrap();
    assert_eq!(goal.revision, 1);
    assert_eq!(goal.status, crate::agent::GoalStatus::Active);

    // Create while active is rejected: an Error event, goal unchanged, no
    // extra persisted entry.
    handle.goal_command(GoalCommand::Create {
        objective: "second".into(),
        success_criteria: vec![],
    });
    wait_for_log_event(&handle, |event| {
        matches!(event, AgentEvent::Error(text) if text.contains("cannot create a new goal"))
    })
    .await;
    assert_eq!(handle.goal().unwrap().revision, 1);

    // pause → resume → clear, each a durable snapshot with a bumped rev.
    handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Pause));
    wait_for_goal(&handle, |g| {
        g.map(|g| g.status) == Some(crate::agent::GoalStatus::Paused)
    })
    .await;
    handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Resume));
    wait_for_goal(&handle, |g| {
        g.map(|g| g.status) == Some(crate::agent::GoalStatus::Active)
    })
    .await;
    handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Clear));
    wait_for_goal(&handle, |g| g.is_none()).await;

    // Persistence: exactly create + pause + resume + clear, all complete
    // snapshots; the fold of the persisted log is None (cleared).
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "goal-sess")
        .await
        .unwrap();
    let updates: Vec<&SessionEntry> = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry, SessionEntry::GoalUpdated { .. }))
        .collect();
    assert_eq!(updates.len(), 4, "rejected create appends nothing");
    assert!(matches!(
        updates[0],
        SessionEntry::GoalUpdated { goal: Some(_) }
    ));
    assert!(matches!(
        updates[3],
        SessionEntry::GoalUpdated { goal: None }
    ));
    let folded = loaded
        .entries
        .iter()
        .rev()
        .find(|entry| matches!(entry, SessionEntry::GoalUpdated { .. }));
    assert!(matches!(
        folded,
        Some(SessionEntry::GoalUpdated { goal: None })
    ));
    // The runner's own event log carries the GoalUpdated fanout.
    assert!(handle.snapshot().iter().any(|event| {
        matches!(event, AgentEvent::GoalUpdated { goal: Some(g) } if g.revision == 2)
    }));
}

#[tokio::test]
async fn history_runner_binds_only_its_current_session() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::Jsonl;
    store
        .append(
            temp.path(),
            "current",
            &[SessionEntry::Notice {
                text: "current-only".into(),
            }],
        )
        .await
        .unwrap();
    store
        .append(
            temp.path(),
            "other",
            &[SessionEntry::Notice {
                text: "other-only".into(),
            }],
        )
        .await
        .unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "history-current".into(),
                        name: "history".into(),
                        arguments: serde_json::json!({
                            "action": "list",
                            "limit": 100,
                        })
                        .to_string(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]),
        }),
        vec![Box::new(crate::tools::history::History)],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        temp.path().into(),
        "current".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("inspect current".into()));
    let mut status = handle.status();
    assert_eq!(
        wait_for_status(&mut status, |status| matches!(
            status,
            SessionStatus::Finished(_)
        ))
        .await,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    let loaded = store.load(temp.path(), "current").await.unwrap();
    let result = loaded.entries.iter().find_map(|entry| match entry {
        SessionEntry::Message {
            message: Message::Tool { name, content, .. },
        } if name == "history" => Some(content),
        _ => None,
    });
    let result: Value =
        serde_json::from_str(result.expect("history result must be persisted")).unwrap();
    let entries = result["entries"].as_array().unwrap();
    assert!(entries.iter().any(|hit| hit["snippet"] == "current-only"));
    assert!(!entries.iter().any(|hit| hit["snippet"] == "other-only"));
}

/// Blocker 4: the runner binds session links to the persistence root's
/// store, but resolves Git in the session's EXECUTION workspace. A child
/// working in repo B must never record repo A's pull request just because
/// its transcript lives under A's persistence root.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn link_ref_runner_reads_the_execution_workspace_not_the_store_root() {
    fn git_workspace(origin: &str) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        for args in [vec!["init", "-q"], vec!["remote", "add", "origin", origin]] {
            let status = std::process::Command::new("git")
                .args(&args)
                .current_dir(temp.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
        temp
    }

    // The number's kind is DETECTED through `gh`; this fixture answers "a pull
    // request" so the run never touches the network.
    let gh = tempfile::tempdir().unwrap();
    let script = gh.path().join("gh");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf 'HTTP/2.0 200 OK\\r\\n\\r\\n%s' \
         '{\"number\":7,\"pull_request\":{\"url\":\"https://api.github.com/repos/acme/child/pulls/7\"}}'\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _gh = crate::tools::link_ref::LookupProgramGuard::arm(&script.display().to_string());
    let parent = git_workspace("git@github.com:acme/parent.git");
    let child = git_workspace("git@github.com:acme/child.git");
    let session_id = format!("refs-workspace-{}", crate::session::new_id());
    let store = SessionStore::connect(
        &crate::config::SessionBackend::Sqlite { path: None },
        parent.path(),
        &session_id,
    )
    .await
    .unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "refs-link".into(),
                        name: "link_ref".into(),
                        arguments: serde_json::json!({"ref": "7"}).to_string(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]),
        }),
        vec![Box::new(crate::tools::link_ref::LinkRef)],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        parent.path().into(),
        session_id.clone(),
        IdlePolicy::FinishWhenIdle,
    );
    let runner = runner.with_link_workspace(child.path().to_path_buf());
    let task = runner.start(Some("link a PR".into()));
    let mut status = handle.status();
    assert_eq!(
        wait_for_status(&mut status, |status| matches!(
            status,
            SessionStatus::Finished(_)
        ))
        .await,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    let refs = store.list_refs(parent.path(), &session_id).await.unwrap();
    assert_eq!(
        refs.iter()
            .map(|link| link.url.as_str())
            .collect::<Vec<_>>(),
        ["https://github.com/acme/child/pull/7"],
        "the child's own origin resolves, never the persistence root's"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn history_runner_global_search_attach_and_cancel_while_sqlite_read_pending() {
    assert_read_only_runner_cancel_while_sqlite_read_pending(false).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn read_output_runner_attach_and_cancel_while_sqlite_read_pending() {
    assert_read_only_runner_cancel_while_sqlite_read_pending(true).await;
}

#[cfg(feature = "sqlite")]
async fn assert_read_only_runner_cancel_while_sqlite_read_pending(read_output: bool) {
    let temp = tempfile::tempdir().unwrap();
    let session_id = format!("read-only-pending-{}", crate::session::new_id());
    let store = SessionStore::connect(
        &crate::config::SessionBackend::Sqlite { path: None },
        temp.path(),
        &session_id,
    )
    .await
    .unwrap();
    let (arguments, name) = if read_output {
        store
            .append(
                temp.path(),
                &session_id,
                &[SessionEntry::Notice {
                    text: "persisted output target".into(),
                }],
            )
            .await
            .unwrap();
        let loaded = store.load_located(temp.path(), &session_id).await.unwrap();
        let location = loaded.locations.last().unwrap().as_ref().unwrap();
        (serde_json::json!({
            "ref": crate::output_receipt::issue_direct(location, crate::output_receipt::FieldId::NoticeText),
            "limit": 100,
        }).to_string(), "read_output")
    } else {
        store
            .append(
                temp.path(),
                &session_id,
                &[SessionEntry::Notice {
                    text: "global needle target".into(),
                }],
            )
            .await
            .unwrap();
        (
            serde_json::json!({
                "action": "search", "scope": "global", "query": "needle", "limit": 20
            })
            .to_string(),
            "history",
        )
    };
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "pending-read".into(),
                        name: name.into(),
                        arguments: arguments.clone(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "keep-alive".into(),
                        name: "keep_alive".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("resumed".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]),
        }),
        vec![
            Box::new(crate::tools::history::History),
            Box::new(crate::tools::output::ReadOutput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (mut runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        temp.path().into(),
        session_id.clone(),
        IdlePolicy::WaitForInput,
    );
    let SessionStore::Sqlite { session, .. } = &store else {
        unreachable!()
    };
    let sqlite = session.clone();
    let held = Arc::new(std::sync::Mutex::new(None));
    let held_hook = held.clone();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    runner.before_read_only_tool = Some(Box::new(move || {
        *held_hook.lock().unwrap() = Some(sqlite.clone().try_lock_owned().unwrap());
        entered_tx.lock().unwrap().take().unwrap().send(()).unwrap();
    }));
    let mut task = runner.start(Some("run pending read".into()));
    tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
        .await
        .expect("read-only tool hook was not reached")
        .unwrap();

    let mut attach = tokio::time::timeout(std::time::Duration::from_secs(1), handle.web_attach())
        .await
        .unwrap()
        .unwrap();
    let expected_name = if read_output {
        "read_output"
    } else {
        "history"
    };
    assert!(attach.entries.iter().any(|entry| matches!(
        entry, SessionEntry::Message { message: Message::Assistant(message) }
            if message.tool_calls.iter().any(|call| call.name == expected_name)
    )));
    handle.cancel();
    let cancel_wait = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if matches!(attach.live.recv().await.unwrap(), AgentEvent::Display(ref text) if text == "turn cancelled") {
                break;
            }
        }
        let mut status = handle.status();
        loop {
            if *status.borrow() == SessionStatus::Idle {
                break;
            }
            status.changed().await.unwrap();
        }
    }).await;
    assert!(
        cancel_wait.is_ok(),
        "cancel observation timed out: status={:?}, snapshot={:?}",
        handle.status().borrow().clone(),
        handle.snapshot()
    );
    assert!(!handle.snapshot().iter().any(|event| matches!(
        event, AgentEvent::ToolResult { call_id: Some(id), .. } if id == "pending-read"
    )));
    drop(held.lock().unwrap().take());
    handle.prompt("resume after cancel");
    let mut saw_prompt = false;
    let mut saw_answer = false;
    for _ in 0..16 {
        match tokio::time::timeout(std::time::Duration::from_secs(2), attach.live.recv())
            .await
            .expect("runner emitted no event after the queued prompt")
            .unwrap()
        {
            AgentEvent::UserPrompt { text, .. } if text == "resume after cancel" => {
                saw_prompt = true
            }
            AgentEvent::AssistantText(text) if text == "resumed" => saw_answer = true,
            AgentEvent::Error(error) => panic!("runner failed after cancel: {error}"),
            _ => {}
        }
        if saw_prompt && saw_answer {
            break;
        }
    }
    assert!(
        saw_prompt && saw_answer,
        "runner did not resume after releasing SQLite lock"
    );
    assert!(handle.snapshot().iter().any(|event| matches!(event,
        AgentEvent::AssistantText(text) if text == "resumed"
    )));
    let loaded = store.load(temp.path(), &session_id).await.unwrap();
    let count = |predicate: &dyn Fn(&SessionEntry) -> bool| {
        loaded
            .entries
            .iter()
            .filter(|entry| predicate(entry))
            .count()
    };
    assert_eq!(
        count(&|entry| matches!(entry,
            SessionEntry::Message { message: Message::User { content, .. } } if content == "run pending read"
        )),
        1
    );
    assert_eq!(
        count(&|entry| matches!(entry,
            SessionEntry::Message { message: Message::User { content, .. } } if content == "resume after cancel"
        )),
        1
    );
    let target = if read_output {
        "persisted output target"
    } else {
        "global needle target"
    };
    assert_eq!(
        count(&|entry| matches!(entry,
            SessionEntry::Notice { text } if text == target
        )),
        1
    );
    assert_eq!(
        count(&|entry| matches!(entry,
            SessionEntry::Message { message: Message::Assistant(message) }
                if message.tool_calls.iter().any(|call| call.id == "pending-read"
                    && call.name == expected_name && call.arguments == arguments)
        )),
        1
    );
    assert!(!loaded.entries.iter().any(|entry| matches!(entry,
        SessionEntry::Message { message: Message::Tool { call_id, .. } } if call_id == "pending-read"
    )));
    drop(attach);
    drop(handle);
    task.abort();
}

/// The originally failing call shape reaches the model→tool→model loop: a
/// scripted model asks its runner-bound session for `scope: session` without
/// IDs, and the persisted tool result must contain the marker that sits
/// older than 100 entries (the legacy scan window would have hidden it).
#[tokio::test]
async fn history_runner_search_session_scope_finds_marker_older_than_100_entries() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::Jsonl;
    let mut seeded = vec![SessionEntry::Notice {
        text: "9276 old marker".into(),
    }];
    seeded.extend((0..120).map(|index| SessionEntry::Notice {
        text: format!("filler {index}"),
    }));
    store.append(temp.path(), "current", &seeded).await.unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "history-old-marker".into(),
                        name: "history".into(),
                        arguments: serde_json::json!({
                            "action": "search",
                            "query": "9276",
                            "scope": "session",
                            "limit": 20,
                        })
                        .to_string(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]),
        }),
        vec![Box::new(crate::tools::history::History)],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        temp.path().into(),
        "current".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("find the old marker".into()));
    let mut status = handle.status();
    assert_eq!(
        wait_for_status(&mut status, |status| matches!(
            status,
            SessionStatus::Finished(_)
        ))
        .await,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    let loaded = store.load(temp.path(), "current").await.unwrap();
    let result = loaded.entries.iter().find_map(|entry| match entry {
        SessionEntry::Message {
            message: Message::Tool { name, content, .. },
        } if name == "history" => Some(content),
        _ => None,
    });
    let result: Value =
        serde_json::from_str(result.expect("history result must be persisted")).unwrap();
    let entries = result["entries"].as_array().unwrap();
    let marker = entries
        .iter()
        .find(|hit| hit["snippet"] == serde_json::json!("9276 old marker"))
        .expect("the marker older than 100 entries must be found");
    assert_eq!(marker["seq"], serde_json::json!(0));
    assert_eq!(marker["session_id"], serde_json::json!("current"));
    assert_eq!(
        marker["workspace_id"],
        serde_json::json!(crate::session_store::derive_workspace_id(temp.path()))
    );
    // The search also matches the assistant turn that issued it: the call's
    // own arguments carry the query and assistant tool calls are searchable.
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .any(|hit| hit["kind"] == serde_json::json!("assistant")
                && hit["seq"] != serde_json::json!(0))
    );
    assert!(result["next_cursor"].is_null());
}

#[tokio::test]
async fn update_goal_tool_cas_updates_and_completes_with_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let goal = crate::agent::create_goal(None, "build it".into(), vec![]).unwrap();
    let id = goal.id.clone();
    let rev1 = goal.revision;
    // One turn, three tool rounds: progress (rev+1), complete with
    // evidence (rev+1), then a STALE revision call that must be rejected.
    let model = ScriptedAssistantModel {
        replies: VecDeque::from(vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "update_goal".into(),
                    arguments: serde_json::json!({
                        "id": id, "revision": rev1, "action": "progress", "progress": "core done"
                    })
                    .to_string(),
                }],
                reasoning: None,
            },
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c2".into(),
                    name: "update_goal".into(),
                    arguments: serde_json::json!({
                        "id": id, "revision": rev1 + 1, "action": "complete",
                        "evidence": ["unverified: analysis passed"]
                    })
                    .to_string(),
                }],
                reasoning: None,
            },
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c3".into(),
                    name: "update_goal".into(),
                    arguments: serde_json::json!({
                        "id": id, "revision": rev1, "action": "pause"
                    })
                    .to_string(),
                }],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ]),
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.restore_history(vec![SessionEntry::GoalUpdated {
        goal: Some(goal.clone()),
    }]);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-tool".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let _task = runner.start(Some("work on the goal".into()));
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;

    // Completed, evidence kept, progress kept; two CAS-successful bumps.
    let final_goal = handle.goal().unwrap();
    assert_eq!(final_goal.status, crate::agent::GoalStatus::Completed);
    assert_eq!(final_goal.revision, rev1 + 2);
    assert_eq!(final_goal.progress, "core done");
    assert_eq!(final_goal.evidence, vec!["unverified: analysis passed"]);

    // Persisted: exactly two GoalUpdated entries (the stale call appended
    // nothing); the stale tool result is an error Tool entry.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "goal-tool")
        .await
        .unwrap();
    let updates: Vec<&SessionEntry> = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry, SessionEntry::GoalUpdated { .. }))
        .collect();
    assert_eq!(updates.len(), 2);
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool { name, is_error: true, content, .. }
        } if name == "update_goal" && content.contains("revision mismatch")
    )));
}

#[tokio::test]
async fn goal_tools_are_isolated_per_session_fresh_session_has_no_goal() {
    // A subagent's runner is a separate Agent/runner pair: the default
    // (usually no goal) state is visible to it, and the model's
    // update_goal cannot create one — it errors instead of inventing one.
    let temp = tempfile::tempdir().unwrap();
    let model = ScriptedAssistantModel {
        replies: VecDeque::from(vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "update_goal".into(),
                    arguments: r#"{"id":"goal-x","revision":1,"action":"pause"}"#.into(),
                }],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ]),
    };
    let agent = Agent::new(
        Box::new(model),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-empty".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let _task = runner.start(Some("work".into()));
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert!(handle.goal().is_none());
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "goal-empty")
        .await
        .unwrap();
    assert!(
        !loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::GoalUpdated { .. })),
        "update_goal must not create a goal"
    );
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool { name, is_error: true, content, .. }
        } if name == "update_goal" && content.contains("no goal is set")
    )));
}

/// Model that issues `get_goal`, then reads the id AND revision from the
/// get_goal TOOL OUTPUT in the next context and issues `update_goal` with
/// them — the test's CAS round trip never borrows either from the fixture.
struct GoalRoundTripModel {
    calls: usize,
    /// Revision parsed from the get_goal tool output (shared for asserts).
    seen_revision: Arc<Mutex<Option<u64>>>,
    /// Id parsed from the get_goal tool output (shared for asserts).
    seen_id: Arc<Mutex<Option<String>>>,
    /// Full success_criteria array observed in the get_goal output.
    seen_criteria: Arc<Mutex<Option<Vec<String>>>>,
}

#[async_trait]
impl Model for GoalRoundTripModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls += 1;
        if self.calls == 1 {
            return Ok((
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "get_goal".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                None,
            ));
        }
        if self.calls == 2 {
            // Parse the FULL snapshot out of the committed get_goal result:
            // the id and revision used for the CAS must come from here,
            // never from the fixture.
            let mut snapshot: Option<serde_json::Value> = None;
            for message in messages {
                if let Message::Tool {
                    name,
                    content,
                    is_error: false,
                    ..
                } = message
                    && name == "get_goal"
                {
                    snapshot = serde_json::from_str(content).ok();
                }
            }
            let snapshot = snapshot.expect("get_goal must return a JSON snapshot");
            for key in [
                "id",
                "revision",
                "objective",
                "success_criteria",
                "status",
                "progress",
                "evidence",
                "blocked_reason",
            ] {
                assert!(
                    snapshot.get(key).is_some(),
                    "get_goal snapshot missing `{key}`: {snapshot}"
                );
            }
            let id = snapshot["id"].as_str().expect("id must be a string");
            let revision = snapshot["revision"]
                .as_u64()
                .expect("revision must be an integer");
            let criteria = snapshot["success_criteria"]
                .as_array()
                .expect("success_criteria must be the full array")
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            *self.seen_revision.lock().unwrap() = Some(revision);
            *self.seen_id.lock().unwrap() = Some(id.to_owned());
            *self.seen_criteria.lock().unwrap() = Some(criteria);
            assert_eq!(snapshot["objective"], "build it");
            assert_eq!(snapshot["status"], "active");
            return Ok((
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "c2".into(),
                        name: "update_goal".into(),
                        arguments: serde_json::json!({
                            "id": id, "revision": revision, "action": "progress",
                            "progress": "round trip"
                        })
                        .to_string(),
                    }],
                    reasoning: None,
                },
                None,
            ));
        }
        Ok((
            AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            None,
        ))
    }
}

#[tokio::test]
async fn get_goal_returns_full_snapshot_and_update_reads_revision_from_it() {
    // The model genuinely reads the revision from get_goal's JSON output
    // before updating — proving the tool output is a complete, machine-
    // usable snapshot (not the short provider projection).
    let temp = tempfile::tempdir().unwrap();
    let goal = crate::agent::create_goal(
        None,
        "build it".into(),
        vec!["tests pass".into(), "docs updated".into()],
    )
    .unwrap();
    let seen_revision = Arc::new(Mutex::new(None));
    let seen_id = Arc::new(Mutex::new(None));
    let seen_criteria = Arc::new(Mutex::new(None));
    let model = GoalRoundTripModel {
        calls: 0,
        seen_revision: seen_revision.clone(),
        seen_id: seen_id.clone(),
        seen_criteria: seen_criteria.clone(),
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.restore_history(vec![SessionEntry::GoalUpdated {
        goal: Some(goal.clone()),
    }]);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-roundtrip".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let _task = runner.start(Some("work on the goal".into()));
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;

    // The id AND revision the model read both came from get_goal output and
    // matched the fixture's; the full criteria array was visible.
    assert_eq!(
        *seen_revision.lock().unwrap(),
        Some(goal.revision),
        "revision must come from get_goal output"
    );
    assert_eq!(
        *seen_id.lock().unwrap(),
        Some(goal.id.clone()),
        "id must come from get_goal output"
    );
    assert_eq!(
        *seen_criteria.lock().unwrap(),
        Some(vec!["tests pass".to_owned(), "docs updated".to_owned()])
    );
    // The CAS succeeded with the snapshot-derived id+revision: progress
    // applied, revision bumped once, the same goal id untouched.
    let final_goal = handle.goal().unwrap();
    assert_eq!(final_goal.revision, goal.revision + 1);
    assert_eq!(final_goal.id, goal.id);
    assert_eq!(final_goal.progress, "round trip");
}

#[tokio::test]
async fn update_goal_rejects_wrong_typed_criteria_and_evidence() {
    // `success_criteria` / `evidence` present but not a string array: a
    // plain tool error, never a silent filter. Keep the fixture paused so
    // this schema test does not start unrelated automatic continuations.
    let temp = tempfile::tempdir().unwrap();
    let mut goal = crate::agent::create_goal(None, "build it".into(), vec![]).unwrap();
    goal.status = crate::agent::GoalStatus::Paused;
    let id = goal.id.clone();
    let rev = goal.revision;
    let model = ScriptedAssistantModel {
        replies: VecDeque::from(vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "update_goal".into(),
                    arguments: serde_json::json!({
                        "id": id, "revision": rev, "action": "progress", "progress": "p",
                        "success_criteria": ["ok", 42]
                    })
                    .to_string(),
                }],
                reasoning: None,
            },
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c2".into(),
                    name: "update_goal".into(),
                    arguments: serde_json::json!({
                        "id": id, "revision": rev, "action": "progress", "progress": "q",
                        "evidence": "not-an-array"
                    })
                    .to_string(),
                }],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ]),
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.restore_history(vec![SessionEntry::GoalUpdated {
        goal: Some(goal.clone()),
    }]);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-strict".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let _task = runner.start(Some("work".into()));
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;

    // Both calls failed with plain errors; nothing was committed.
    let final_goal = handle.goal().unwrap();
    assert_eq!(final_goal.revision, rev, "no successful transition");
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "goal-strict")
        .await
        .unwrap();
    let errors: Vec<&str> = loaded
        .entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message {
                message:
                    Message::Tool {
                        name,
                        content,
                        is_error: true,
                        ..
                    },
            } if name == "update_goal" => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 2, "both wrong-typed calls must error");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("success_criteria") && e.contains("array"))
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("evidence") && e.contains("array"))
    );
}

#[tokio::test]
async fn update_goal_rejects_unknown_fields_without_commit() {
    // Misspelled / arbitrary extra keys are rejected BEFORE any transition
    // or commit: a plain model-facing tool error naming the field(s), the
    // revision untouched, and no GoalUpdated entry appended. Keep the
    // fixture paused so this schema test does not start unrelated automatic
    // continuations.
    let temp = tempfile::tempdir().unwrap();
    let mut goal = crate::agent::create_goal(None, "build it".into(), vec![]).unwrap();
    goal.status = crate::agent::GoalStatus::Paused;
    let id = goal.id.clone();
    let rev = goal.revision;
    let model = ScriptedAssistantModel {
        replies: VecDeque::from(vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "update_goal".into(),
                    arguments: serde_json::json!({
                        "id": id, "revision": rev, "action": "progress", "progress": "p",
                        "sucess_criteria": ["typo"]
                    })
                    .to_string(),
                }],
                reasoning: None,
            },
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c2".into(),
                    name: "update_goal".into(),
                    arguments: serde_json::json!({
                        "id": id, "revision": rev, "action": "pause",
                        "bogus": {"nested": true}, "extra": 1
                    })
                    .to_string(),
                }],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ]),
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.restore_history(vec![SessionEntry::GoalUpdated {
        goal: Some(goal.clone()),
    }]);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-unknown".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let _task = runner.start(Some("work".into()));
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;

    // No successful transition: revision and paused fixture status are
    // untouched, with no progress applied.
    let final_goal = handle.goal().unwrap();
    assert_eq!(
        final_goal.revision, rev,
        "unknown fields must never bump the revision"
    );
    assert_eq!(final_goal.status, crate::agent::GoalStatus::Paused);
    assert_eq!(final_goal.progress, "", "no progress applied");
    // Persisted: no GoalUpdated entry; both calls errored naming the exact
    // unknown field(s).
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "goal-unknown")
        .await
        .unwrap();
    let updates = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry, SessionEntry::GoalUpdated { .. }))
        .count();
    assert_eq!(
        updates, 0,
        "unknown-field rejections must append no GoalUpdated"
    );
    let errors: Vec<&str> = loaded
        .entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message {
                message:
                    Message::Tool {
                        name,
                        content,
                        is_error: true,
                        ..
                    },
            } if name == "update_goal" => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 2, "both unknown-field calls must error");
    assert!(
        errors.iter().any(|e| e.contains("sucess_criteria")),
        "error must name the misspelled field: {errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("`bogus`") && e.contains("`extra`")),
        "error must name all extra fields: {errors:?}"
    );
}

#[tokio::test]
async fn get_goal_rejects_unknown_arguments_and_non_object() {
    // get_goal is a read: only the empty JSON object is accepted. Any
    // extra key (or a non-object payload) is a plain tool error naming the
    // field — never silently ignored. Keep the fixture paused so this schema
    // test does not start unrelated automatic continuations.
    let temp = tempfile::tempdir().unwrap();
    let mut goal = crate::agent::create_goal(None, "build it".into(), vec![]).unwrap();
    goal.status = crate::agent::GoalStatus::Paused;
    let model = ScriptedAssistantModel {
        replies: VecDeque::from(vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "get_goal".into(),
                    arguments: r#"{"extra": 1}"#.into(),
                }],
                reasoning: None,
            },
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c2".into(),
                    name: "get_goal".into(),
                    arguments: r#""not-an-object""#.into(),
                }],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ]),
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.restore_history(vec![SessionEntry::GoalUpdated {
        goal: Some(goal.clone()),
    }]);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-get-strict".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let _task = runner.start(Some("work".into()));
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "goal-get-strict")
        .await
        .unwrap();
    let errors: Vec<&str> = loaded
        .entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message {
                message:
                    Message::Tool {
                        name,
                        content,
                        is_error: true,
                        ..
                    },
            } if name == "get_goal" => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 2, "both get_goal calls must error");
    assert!(
        errors.iter().any(|e| e.contains("`extra`")),
        "error must name the unknown get_goal field: {errors:?}"
    );
    assert!(
        errors.iter().any(|e| e.contains("must be a JSON object")),
        "non-object get_goal arguments must error: {errors:?}"
    );
    // get_goal never mutates: the goal snapshot is untouched.
    assert_eq!(handle.goal().unwrap().revision, goal.revision);
    assert_eq!(handle.goal().unwrap().id, goal.id);
}

// Goal continuation is intentionally runner-local and is covered by the
// focused driver tests in this section. Persistence/reconstruction tests do
// not inspect or manufacture continuation state.

/// Small blocking tool retained for the poll-guard runner tests.
struct SlowTool {
    millis: u64,
}

#[async_trait]
impl Tool for SlowTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "slow_test".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        tokio::time::sleep(std::time::Duration::from_millis(self.millis)).await;
        Ok(ToolOutput::text("slow done"))
    }
}

/// Wait for the poll-guard termination notice; panic on a failed turn.
async fn wait_for_termination_notice(live: &mut tokio::sync::broadcast::Receiver<AgentEvent>) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            match live.recv().await.unwrap() {
                AgentEvent::Display(text) if text == POLL_GUARD_TERMINATION_NOTICE => break,
                AgentEvent::Error(text) => panic!("turn failed: {text}"),
                _ => {}
            }
        }
    })
    .await
    .expect("poll-guard termination notice timed out");
}

fn poll_call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "get_background_tasks".into(),
        arguments: "{}".into(),
    }
}

fn tool_entries(entries: &[SessionEntry]) -> Vec<&Message> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message { message } => match message {
                Message::Tool { .. } => Some(message),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn poll_guard_finish_when_idle_waits_for_owned_completion_and_resets() {
    // The threshold ends only the current turn. FinishWhenIdle must keep the
    // session alive for its owned non-detached task, then the completion
    // safe-point/follow-up starts a fresh turn with a reset guard.
    let temp = tempfile::tempdir().unwrap();
    let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
    let (_main_tools, background) =
        crate::tools::builtins(workspace.clone(), SandboxPolicy::fixed(None), false, None);
    let tools = crate::tools::builtins_with_background(
        workspace,
        background.clone(),
        SandboxPolicy::fixed(None),
        false,
        true,
        None,
    );
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![
                        ToolCall {
                            id: "c0".into(),
                            name: "bash".into(),
                            arguments: r#"{"command":"sleep 1; echo done","background":true}"#
                                .into(),
                        },
                        poll_call("c1"),
                        poll_call("c2"),
                        poll_call("c3"),
                    ],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("final after completion".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        tools,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "poll-guard-finish-when-idle".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("wait for build".into()));

    wait_for_termination_notice(&mut live).await;
    assert!(matches!(*status.borrow(), SessionStatus::Idle));
    assert!(background.running().iter().any(|task| task.id == 1));

    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match live.recv().await.unwrap() {
                AgentEvent::AssistantText(text) if text == "final after completion" => break,
                AgentEvent::Error(text) => panic!("follow-up turn failed: {text}"),
                _ => {}
            }
        }
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await
    })
    .await
    .expect("owned completion must trigger the FinishWhenIdle follow-up");
    assert_eq!(
        answer,
        SessionStatus::Finished(SessionResult::Completed(Some(
            "final after completion".into()
        )))
    );
    task.join().await.unwrap();

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "poll-guard-finish-when-idle")
        .await
        .unwrap();
    let serialized = serde_json::to_string(&loaded.entries).unwrap();
    assert!(!serialized.contains(crate::agent::POLL_GUARD_SENTINEL));
    assert!(
        loaded
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::BackgroundCompletion { id: 1, .. }))
    );
}

#[tokio::test]
async fn poll_guard_runner_repeated_empty_polls_never_terminate_the_turn() {
    // Regression: a turn that polls `get_background_tasks` repeatedly with
    // NO running tasks must never latch the poll guard — the turn ends
    // with the real final answer, not the termination sentinel (which left
    // the runner's last_answer None).
    let temp = tempfile::tempdir().unwrap();
    let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
    let (_main_tools, background) =
        crate::tools::builtins(workspace.clone(), SandboxPolicy::fixed(None), false, None);
    let tools = crate::tools::builtins_with_background(
        workspace,
        background,
        SandboxPolicy::fixed(None),
        false,
        true,
        None,
    );
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![
                        poll_call("c1"),
                        poll_call("c2"),
                        poll_call("c3"),
                        poll_call("c4"),
                        poll_call("c5"),
                    ],
                    reasoning: None,
                },
                AssistantMessage {
                    content: None,
                    tool_calls: vec![poll_call("c6"), poll_call("c7"), poll_call("c8")],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("finished".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        tools,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "poll-guard-empty".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, _) = handle.attach();
    let task = runner.start(Some("poll a lot".into()));

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "finished" => break,
            AgentEvent::Display(text) if text == POLL_GUARD_TERMINATION_NOTICE => {
                panic!("empty polls must never terminate the turn")
            }
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    drop(task);

    // Every poll kept its plain "no tasks" ToolResult — no POLL_GUARD_ERROR
    // content, no sentinel anywhere in the durable session file.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "poll-guard-empty")
        .await
        .unwrap();
    let tools = tool_entries(&loaded.entries);
    assert_eq!(tools.len(), 8, "all eight polls committed");
    for message in tools {
        assert!(matches!(
            message,
            Message::Tool { content, is_error: false, synthetic: false, .. }
                if content == "No background tasks running."
        ));
    }
    assert!(
        !std::fs::read_to_string(temp.path().join(".e-agent/sessions/poll-guard-empty.jsonl"))
            .unwrap()
            .contains(crate::agent::POLL_GUARD_SENTINEL)
    );
}

#[tokio::test]
async fn poll_guard_runner_durable_batch_safe_point_and_next_turn_reset() {
    // Subagent runner: a [bash, poll x3, slow] batch. The real background
    // task is started before all three polls and remains live for them. The
    // third unchanged poll returns the terminal sentinel and latches the guard, but the whole batch is durably
    // committed (including the sibling slow result and the non-synthetic
    // ToolResults). The background completion is committed at the
    // commit_backgrounds safe point BEFORE the termination notice, then a
    // following turn observes an empty snapshot with a reset guard.
    let temp = tempfile::tempdir().unwrap();
    let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
    let (_main_tools, background) =
        crate::tools::builtins(workspace.clone(), SandboxPolicy::fixed(None), false, None);
    let mut tools = crate::tools::builtins_with_background(
        workspace,
        background,
        SandboxPolicy::fixed(None),
        false,
        true,
        None,
    );
    tools.push(Box::new(SlowTool { millis: 2500 }));
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![
                        ToolCall {
                            id: "c0".into(),
                            name: "bash".into(),
                            arguments: r#"{"command":"sleep 2; echo done","background":true}"#
                                .into(),
                        },
                        poll_call("c1"),
                        poll_call("c2"),
                        poll_call("c3"),
                        ToolCall {
                            id: "c4".into(),
                            name: "slow_test".into(),
                            arguments: "{}".into(),
                        },
                    ],
                    reasoning: None,
                },
                AssistantMessage {
                    content: None,
                    tool_calls: vec![poll_call("c6"), poll_call("c6b"), poll_call("c6c")],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("finished".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        tools,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "poll-guard-runner".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, _) = handle.attach();
    let task = runner.start(Some("turn one".into()));

    wait_for_termination_notice(&mut live).await;

    // Safe-point ordering: the completion notice precedes the termination
    // notice in the shared log, and the durable file has no sentinel.
    let snapshot = handle.snapshot();
    let completion_idx = snapshot
        .iter()
        .position(|event| matches!(event, AgentEvent::BackgroundCompletionNotice { id: 1, .. }))
        .expect("completion committed at the safe point");
    let notice_idx = snapshot
        .iter()
        .position(|event| matches!(event, AgentEvent::Display(text) if text == POLL_GUARD_TERMINATION_NOTICE))
        .expect("termination notice emitted");
    assert!(completion_idx < notice_idx);
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "poll-guard-runner")
        .await
        .unwrap();
    let tools = tool_entries(&loaded.entries);
    assert_eq!(
        tools.len(),
        8,
        "the completion's fresh normal reaction runs after all first-batch siblings"
    );
    assert!(matches!(
        tools[0],
        Message::Tool { call_id, content, is_error: false, synthetic: false, .. }
            if call_id == "c0" && content.starts_with("started background task 1:")
    ));
    assert!(matches!(
        tools[1],
        Message::Tool { call_id, content, is_error: false, synthetic: false, .. }
            if call_id == "c1" && content.starts_with("1 background task(s) running:")
    ));
    assert!(matches!(
        tools[2],
        Message::Tool { call_id, content, is_error: true, synthetic: false, .. }
            if call_id == "c2"
                && content.starts_with("1 background task(s) running:")
                && content.contains("#1: ")
                && content.contains(POLL_GUARD_ERROR)
    ));
    assert!(matches!(
        tools[3],
        Message::Tool { call_id, content, is_error: true, synthetic: false, .. }
            if call_id == "c3"
                && content.starts_with("1 background task(s) running:")
                && content.contains("#1: ")
                && content.contains(crate::agent::POLL_GUARD_TERMINATION_NOTICE)
                && !content.contains(crate::agent::POLL_GUARD_SENTINEL)
    ));
    assert!(matches!(
        tools[4],
        Message::Tool { call_id, content, is_error: false, synthetic: false, .. }
            if call_id == "c4" && content == "slow done"
    ));
    assert!(tools.iter().all(|entry| matches!(
        entry,
        Message::Tool {
            synthetic: false,
            ..
        }
    )));
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::BackgroundCompletion { id: 1, output, .. } if output.contains("done")
    )));
    assert!(
        !std::fs::read_to_string(
            temp.path()
                .join(".e-agent/sessions/poll-guard-runner.jsonl")
        )
        .unwrap()
        .contains(crate::agent::POLL_GUARD_SENTINEL)
    );

    // Next turn (queued prompt): the bash task completed → the snapshot is
    // empty, so the guard never latches and the real answer arrives.
    handle.prompt("turn two");
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "finished" => break,
            AgentEvent::Display(text) if text == POLL_GUARD_TERMINATION_NOTICE => {
                panic!("empty polls must not terminate turn two")
            }
            AgentEvent::Error(text) => panic!("turn two failed: {text}"),
            _ => {}
        }
    }
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "poll-guard-runner")
        .await
        .unwrap();
    assert_eq!(tool_entries(&loaded.entries).len(), 8);
    for (idx, id) in [(5usize, "c6"), (6, "c6b"), (7, "c6c")] {
        assert!(matches!(
            tool_entries(&loaded.entries)[idx],
            Message::Tool { call_id, content, is_error: false, .. }
                if call_id == id && content == "No background tasks running."
        ));
    }

    drop(handle);
    drop(task);
}
#[tokio::test]
async fn historical_notice_replay_does_not_arm_regular_reaction() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("only prompt reaction".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.restore_history(vec![SessionEntry::Notice {
        text: "old warning".into(),
    }]);
    let (runner, _) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "historical-notice".into(),
        IdlePolicy::FinishWhenIdle,
    );
    runner.start(None).join().await.unwrap();
    assert_eq!(
        calls.lock().unwrap().len(),
        0,
        "replaying a historical notice must not invoke the model"
    );
}

#[tokio::test]
async fn oracle449_runner_persists_notice_before_completion_and_keeps_owner_until_completion() {
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let calls = Arc::new(Mutex::new(Vec::new()));
    // A real registry: the durable row is projected from the live in-memory
    // task set, and its label/full command come from this metadata. The
    // pending work never completes on its own — the test delivers the
    // completion itself, exactly like a real bash task would.
    let (_, background) = crate::tools::builtins(
        crate::workspace::Workspace::new(temp.path()).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let (registry_sender, _registry_events) = tokio::sync::mpsc::unbounded_channel();
    let mut background = background;
    background.set_event_sender(registry_sender);
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![background_bash_call("cmd", false)],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("started".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("notice reacted".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("finished".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(MockBackgroundBash {
            id: 1,
            label: "cmd",
            sender: sender.clone(),
        })],
    );
    // The registry id must match the id the mock tool reports (1): the
    // projection's live set comes from the agent receipt, the row's label
    // from this registry entry.
    background
        .spawn_with_id(
            "cmd".into(),
            None,
            None,
            None,
            crate::tools::new_exit_slot(),
            |_| {},
            || async { std::future::pending::<String>().await },
        )
        .unwrap();
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle449".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let runner = runner.with_background_tasks(background.clone());
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    loop {
        if matches!(live.recv().await.unwrap(), AgentEvent::AssistantText(text) if text == "started")
        {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    let calls_before_notice = calls.lock().unwrap().len();
    assert_eq!(calls_before_notice, 2);
    let owner = SessionStore::Jsonl
        .peek_unfinished_background(temp.path(), "oracle449")
        .await
        .unwrap();
    assert_eq!(owner.len(), 1);
    assert_eq!(owner[0].task_id, 1);
    assert_eq!(
        owner[0].label, "cmd",
        "the row label comes from the live registry metadata"
    );

    let tx = sender.lock().unwrap().as_ref().unwrap().clone();
    tx.send(AgentEvent::Notice("stalled warning".into()))
        .unwrap();
    loop {
        if matches!(live.recv().await.unwrap(), AgentEvent::Notice(text) if text == "stalled warning")
        {
            break;
        }
    }
    loop {
        if matches!(live.recv().await.unwrap(), AgentEvent::AssistantText(text) if text == "notice reacted")
        {
            break;
        }
    }
    assert_eq!(calls.lock().unwrap().len(), calls_before_notice + 1);
    let owner = SessionStore::Jsonl
        .peek_unfinished_background(temp.path(), "oracle449")
        .await
        .unwrap();
    assert_eq!(owner.len(), 1);
    assert_eq!(owner[0].task_id, 1);

    tx.send(AgentEvent::BackgroundCompleted {
        archived_only: false,
        id: 1,
        output: "done".into(),
        label: Some("cmd".into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    })
    .unwrap();
    loop {
        if matches!(live.recv().await.unwrap(), AgentEvent::AssistantText(text) if text == "finished")
        {
            break;
        }
    }
    assert_eq!(calls.lock().unwrap().len(), calls_before_notice + 2);
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "oracle449")
        .await
        .unwrap();
    let notice = loaded
        .entries
        .iter()
        .position(|e| matches!(e, SessionEntry::Notice { text } if text == "stalled warning"))
        .unwrap();
    let completion = loaded
        .entries
        .iter()
        .position(|e| matches!(e, SessionEntry::BackgroundCompletion { id: 1, .. }))
        .unwrap();
    assert!(notice < completion);
    assert!(
        SessionStore::Jsonl
            .peek_unfinished_background(temp.path(), "oracle449")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        calls.lock().unwrap()[calls_before_notice]
            .iter()
            .any(|message| {
                matches!(message, Message::User { content, .. } if content == "stalled warning")
            })
    );
    assert!(calls.lock().unwrap().last().unwrap().iter().any(|message| {
        matches!(
            message,
            Message::User { content, .. }
                if content.contains("[background task 1 completed") && content.contains("done")
        )
    }));
    task.join().await.unwrap();
}

/// End-to-end projection lifecycle: a real registry task becomes a durable
/// row when it starts, the row survives while the task runs, and it is
/// removed only once the real completion was durably committed and the
/// follow-up turn produced its answer.
#[tokio::test]
async fn background_projection_row_follows_the_live_registry_lifecycle() {
    let temp = tempfile::tempdir().unwrap();
    let (_, background) = crate::tools::builtins(
        crate::workspace::Workspace::new(temp.path()).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let release = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![background_bash_call("slow build", false)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("started".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("reacted".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        vec![Box::new(ProjectingBackgroundBash {
            background: background.clone(),
            release: release.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "projection-lifecycle".into(),
        IdlePolicy::FinishWhenIdle,
    );
    // Same registry the tool spawns into: this is the production wiring the
    // session factory installs.
    let runner = runner.with_background_tasks(background.clone());
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("go".into()));

    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "started" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    let id = background.running()[0].id;

    // While the task is in flight the projection row exists, with the
    // registry's label (the projection never invents metadata).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let rows = loop {
        let rows = crate::session::Session::peek_unfinished_background(
            temp.path(),
            "projection-lifecycle",
        )
        .unwrap();
        if !rows.is_empty() {
            break rows;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the live task was never projected"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].task_id, id);
    assert_eq!(rows[0].label, "slow build");
    // Task rows live under the session's own record, not the parent's.
    assert_eq!(rows[0].subagent_session_id, None);
    assert_eq!(
        crate::session::Session::task_full_command(temp.path(), "projection-lifecycle", id),
        None,
        "a spawn without a full command projects none"
    );
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;

    // The real completion now flows through the registry → agent channel.
    release.notify_one();
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "reacted" => break,
            AgentEvent::Error(text) => panic!("follow-up turn failed: {text}"),
            _ => {}
        }
    }
    // After the committed completion + follow-up turn the row is gone.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let rows = crate::session::Session::peek_unfinished_background(
            temp.path(),
            "projection-lifecycle",
        )
        .unwrap();
        if rows.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the completed task's row was not projected away: {rows:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        background.running().is_empty(),
        "the completed task left the registry"
    );

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "projection-lifecycle")
        .await
        .unwrap();
    assert!(
        loaded.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::BackgroundCompletion { id: done, output, .. }
                if *done == id && output.contains("build ok")
        )),
        "the real completion was durably committed"
    );
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle449_runner_notice_is_visible_once_to_attached_and_late_views() {
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![background_bash_call("cmd", false)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("started".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        vec![Box::new(MockBackgroundBash {
            id: 2,
            label: "cmd",
            sender: sender.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle449-view".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    loop {
        if matches!(live.recv().await.unwrap(), AgentEvent::AssistantText(text) if text == "started")
        {
            break;
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    sender
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send(AgentEvent::Notice("warning".into()))
        .unwrap();
    sender
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send(AgentEvent::BackgroundCompleted {
            archived_only: false,
            id: 2,
            output: "done".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        })
        .unwrap();
    let mut notices = 0;
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::Notice(text) if text == "warning" => notices += 1,
            AgentEvent::AssistantText(text) if text == "done" => break,
            _ => {}
        }
    }
    assert_eq!(notices, 1);
    let (snapshot, _, _) = handle.attach();
    assert_eq!(
        snapshot
            .iter()
            .filter(|e| matches!(e, AgentEvent::Notice(text) if text == "warning"))
            .count(),
        1
    );
    task.join().await.unwrap();
}

#[test]
fn switch_model_command_carries_context_window() {
    let (handle, _emitter, mut commands) = session_test_channel();
    handle.switch_model(
        "model-b",
        Box::new(NamedRecordingModel {
            name: "model-b".into(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        Some(32_000),
    );
    assert!(matches!(
        commands.try_recv(),
        Ok(SessionCommand::SwitchModel {
            context_window: Some(32_000),
            profile,
            ..
        }) if profile == "model-b"
    ));
}

#[test]
fn switch_model_enqueue_tracks_latest_vision_and_stale_apply_never_overwrites_it() {
    let vision_model = || GateScriptedModel {
        replies: VecDeque::new(),
        calls: Arc::new(Mutex::new(Vec::new())),
        vision: true,
        error_on_images: false,
    };
    let non_vision_model = || GateScriptedModel {
        replies: VecDeque::new(),
        calls: Arc::new(Mutex::new(Vec::new())),
        vision: false,
        error_on_images: false,
    };

    // Admission follows the newest successfully enqueued switch immediately,
    // before the runner consumes the command.
    let (handle, _emitter, mut commands) = session_test_channel();
    assert_eq!(
        handle.submit_prompt_with_images("look".into(), vec![image_part("a")]),
        PromptSubmission::Queued
    );
    assert!(matches!(
        commands.try_recv(),
        Ok(SessionCommand::PromptWithImages { .. })
    ));
    handle.switch_model("non-vision", Box::new(non_vision_model()), None);
    assert!(matches!(
        commands.try_recv(),
        Ok(SessionCommand::SwitchModel { .. })
    ));
    match handle.submit_prompt_with_images("look".into(), vec![image_part("a")]) {
        PromptSubmission::Invalid(message) => assert!(message.contains("不支持图片"), "{message}"),
        other => panic!("non-vision enqueue must reject images, got {other:?}"),
    }
    handle.switch_model("vision", Box::new(vision_model()), None);
    assert!(matches!(
        commands.try_recv(),
        Ok(SessionCommand::SwitchModel { .. })
    ));
    assert_eq!(
        handle.submit_prompt_with_images("look".into(), vec![image_part("a")]),
        PromptSubmission::Queued
    );

    // Applying an OLDER buffered switch must never write its capability back
    // over a NEWER switch that was already successfully enqueued.
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(Box::new(non_vision_model()), vec![]);
    let (mut runner, _runner_handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "stale-switch".into(),
        IdlePolicy::WaitForInput,
    );
    runner.shared.lock().unwrap().supports_vision = true; // newer enqueued vision
    let deferred = runner.apply_pending_model_switches(vec![SessionCommand::SwitchModel {
        profile: "older-non-vision".into(),
        model: Box::new(non_vision_model()),
        context_window: None,
    }]);
    assert!(deferred.is_empty());
    assert!(
        !runner.agent.supports_vision(),
        "the older command still installs its own model"
    );
    assert!(
        runner.shared.lock().unwrap().supports_vision,
        "stale apply must not overwrite the newer enqueued vision capability"
    );

    // Same invariant for the normal intake path (`queue`).
    runner.shared.lock().unwrap().supports_vision = true;
    let steering = runner.queue(SessionCommand::SwitchModel {
        profile: "older-non-vision-2".into(),
        model: Box::new(non_vision_model()),
        context_window: None,
    });
    assert!(matches!(steering, Steering::None));
    assert!(!runner.agent.supports_vision());
    assert!(
        runner.shared.lock().unwrap().supports_vision,
        "stale intake must not overwrite the newer enqueued vision capability"
    );
}

// Focused `/goal continue` contract tests. Continuation state is deliberately
// runner-local: these tests assert provider-call behavior and durable history,
// not an invented persisted driver record.

fn test_goal_entry() -> SessionEntry {
    SessionEntry::GoalUpdated {
        goal: Some(crate::agent::GoalSnapshot {
            id: "goal-test".into(),
            revision: 1,
            objective: "test continuation".into(),
            success_criteria: vec!["the test decides when to stop".into()],
            status: crate::agent::GoalStatus::Active,
            progress: String::new(),
            evidence: Vec::new(),
            blocked_reason: None,
        }),
    }
}

#[test]
fn goal_continuation_budget_parser_units_and_shorthands() {
    use crate::agent::{GoalContinuationBudget as B, GoalContinuationUnit};
    assert_eq!(B::parse("").unwrap(), B::Unlimited);
    assert_eq!(B::parse("  ").unwrap(), B::Unlimited);
    assert_eq!(B::parse("100000").unwrap(), B::Tokens(100000));
    assert_eq!(B::parse("100000t").unwrap(), B::Tokens(100000));
    assert_eq!(B::parse("100000T").unwrap(), B::Tokens(100000));
    assert_eq!(B::parse("10r").unwrap(), B::Turns(10));
    assert_eq!(B::parse("10R").unwrap(), B::Turns(10));
    assert_eq!(B::parse("10k").unwrap(), B::Tokens(10_000));
    assert_eq!(B::parse("10K").unwrap(), B::Tokens(10_000));
    assert_eq!(B::parse("500m").unwrap(), B::Tokens(500_000_000));
    assert_eq!(B::parse("2b").unwrap(), B::Tokens(2_000_000_000));
    assert_eq!(B::parse("2B").unwrap(), B::Tokens(2_000_000_000));
    assert_eq!(B::Tokens(5).unit(), Some(GoalContinuationUnit::Tokens));
    assert_eq!(B::Turns(5).unit(), Some(GoalContinuationUnit::Turns));
    assert_eq!(B::Unlimited.unit(), None);
    assert_eq!(B::Unlimited.total(), None);
    assert_eq!(B::Tokens(7).total(), Some(7));
    for bad in [
        "0",
        "0t",
        "0r",
        "0k",
        "00m",
        "-1",
        "-1k",
        "abc",
        "10x",
        "10kb",
        "10r5",
        "1 0",
        "10 k",
        "18446744073709551615b",
        "999999999999999999999999999999999999k",
    ] {
        assert!(B::parse(bad).is_err(), "must reject `{bad}`");
    }
    // The legacy Option<u64> conversion is unchanged (`None` unlimited,
    // `Some(n)` token cap); it is not a suffix parser.
    assert_eq!(B::from(None::<u64>), B::Unlimited);
    assert_eq!(B::from(Some(42)), B::Tokens(42));
}

async fn wait_for_continuation(
    handle: &SessionHandle,
    expected: impl Fn(&crate::agent::GoalContinuation) -> bool,
) -> crate::agent::GoalContinuation {
    for _ in 0..400 {
        let current = handle.goal_continuation();
        if expected(&current) {
            return current;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!(
        "goal continuation condition not met in time: {:?}",
        handle.goal_continuation()
    );
}

#[tokio::test]
async fn goal_continuation_turns_count_only_new_goal_turns_and_last_finishes_naturally() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let replies = vec![
        // User turn: must NOT consume a turn.
        (
            AssistantMessage {
                content: Some("user answer".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            None,
        ),
        // Goal turn 1, request 1: tool call (counts the ONE turn).
        (
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "tool-1".into(),
                    name: "keep_alive".into(),
                    arguments: "{}".into(),
                }],
                reasoning: None,
            },
            None,
        ),
        // Goal turn 1, request 2: tool loop finishes the SAME turn (free).
        (
            AssistantMessage {
                content: Some("goal one done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            None,
        ),
        // Goal turn 2: the last allowed turn finishes naturally (free tool
        // loop in a pure response, no extra charge).
        (
            AssistantMessage {
                content: Some("goal two done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            None,
        ),
    ];
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: replies.into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-turns".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    // Prompt first, then Continue: the user turn runs first and must not be
    // charged against the turn budget; the two Goal turns that follow are.
    handle.prompt("user work");
    handle.continue_goal(crate::agent::GoalContinuationBudget::Turns(2));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "goal two done"),
    )
    .await;
    let continuation = wait_for_continuation(&handle, |c| {
        c.state == crate::agent::GoalContinuationState::Stopped
    })
    .await;
    assert_eq!(
        continuation.unit,
        Some(crate::agent::GoalContinuationUnit::Turns)
    );
    assert_eq!(continuation.total, Some(2));
    assert_eq!(continuation.remaining, Some(0));
    assert_eq!(continuation.reason.as_deref(), Some("turn limit reached"));
    assert_eq!(
        calls.lock().unwrap().len(),
        4,
        "user reply + goal turn 1 first request + its tool loop + goal turn 2 (no extra turn)"
    );
    // The live SSE/log projection carries the same object for reconnect.
    assert!(handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::GoalContinuation { continuation }
            if continuation.unit == Some(crate::agent::GoalContinuationUnit::Turns)
                && continuation.total == Some(2)
                && continuation.remaining == Some(0)
                && continuation.reason.as_deref() == Some("turn limit reached")
    )));
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continuation_restart_marks_stopped_and_never_reexecutes() {
    use crate::agent::{GoalContinuation, GoalContinuationState, GoalContinuationUnit};
    // 1) A persisted armed fact is read as stopped after restart — with no
    // provider request at all.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let armed = GoalContinuation {
        state: GoalContinuationState::Armed,
        unit: Some(GoalContinuationUnit::Tokens),
        total: Some(10),
        remaining: Some(7),
        reason: None,
    };
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-restart-armed".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![
                test_goal_entry(),
                SessionEntry::GoalContinuation {
                    continuation: armed,
                },
            ],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let continuation = handle.goal_continuation();
    assert_eq!(continuation.state, GoalContinuationState::Stopped);
    assert_eq!(continuation.unit, Some(GoalContinuationUnit::Tokens));
    assert_eq!(continuation.total, Some(10));
    assert_eq!(continuation.remaining, Some(7));
    assert_eq!(
        continuation.reason.as_deref(),
        Some("interrupted by restart")
    );
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        calls.lock().unwrap().is_empty(),
        "restart must never re-execute"
    );
    // The resumed projection is replayable (in-memory log), never a write of
    // a new durable fact.
    assert!(handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::GoalContinuation { continuation }
            if continuation.state == GoalContinuationState::Stopped
                && continuation.reason.as_deref() == Some("interrupted by restart")
    )));
    drop(handle);
    task.join().await.unwrap();

    // 2) A persisted pre-restart stop keeps its own last reason/balance.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let stopped = GoalContinuation {
        state: GoalContinuationState::Stopped,
        unit: Some(GoalContinuationUnit::Turns),
        total: Some(3),
        remaining: Some(2),
        reason: Some("cancelled".into()),
    };
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-restart-stopped".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![
                test_goal_entry(),
                SessionEntry::GoalContinuation {
                    continuation: stopped,
                },
            ],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let continuation = handle.goal_continuation();
    assert_eq!(continuation.state, GoalContinuationState::Stopped);
    assert_eq!(continuation.unit, Some(GoalContinuationUnit::Turns));
    assert_eq!(continuation.total, Some(3));
    assert_eq!(continuation.remaining, Some(2));
    assert_eq!(continuation.reason.as_deref(), Some("cancelled"));
    assert!(calls.lock().unwrap().is_empty());
    drop(handle);
    task.join().await.unwrap();

    // 3) A fork child never inherits a parent's continuation permission:
    // rows before its own `ForkedFrom` marker are not own continuation facts.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.restore_history(vec![
        SessionEntry::GoalContinuation {
            continuation: GoalContinuation {
                state: GoalContinuationState::Armed,
                unit: Some(GoalContinuationUnit::Tokens),
                total: Some(99),
                remaining: Some(99),
                reason: None,
            },
        },
        SessionEntry::ForkedFrom {
            source: "parent".into(),
            at: None,
            event_time: None,
            seq: Some(1),
        },
        test_goal_entry(),
    ]);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-restart-fork".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(None);
    assert!(handle.goal_continuation().is_off());
    assert!(calls.lock().unwrap().is_empty());
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continuation_tokens_charge_net_new_work_not_cumulative_input_output() {
    // Initial history baseline 100000 (from the warm regular request), then
    // three Goal calls: (100000,2000), (103000,1000), (105000,2000) charge
    // 2000 + (1000+1000) + (1000+2000) = 7000, NOT 313000.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let usage = |input: u64, output: u64| {
        Some(crate::agent::Usage {
            input_tokens: input,
            output_tokens: output,
            ..crate::agent::Usage::default()
        })
    };
    let replies = vec![
        (
            AssistantMessage {
                content: Some("warm".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            usage(100000, 0),
        ),
        (
            AssistantMessage {
                content: Some("goal one".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            usage(100000, 2000),
        ),
        (
            AssistantMessage {
                content: Some("goal two".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            usage(103000, 1000),
        ),
        (
            AssistantMessage {
                content: Some("goal three".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            usage(105000, 2000),
        ),
    ];
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: replies.into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-net-new".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.prompt("warm up");
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "warm"),
    )
    .await;
    let mut status = handle.status();
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    handle.continue_goal(crate::agent::GoalContinuationBudget::Tokens(7000));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "goal three"),
    )
    .await;
    let continuation = wait_for_continuation(&handle, |c| {
        c.state == crate::agent::GoalContinuationState::Stopped
    })
    .await;
    assert_eq!(
        continuation.unit,
        Some(crate::agent::GoalContinuationUnit::Tokens)
    );
    assert_eq!(continuation.total, Some(7000));
    assert_eq!(continuation.remaining, Some(0));
    assert_eq!(
        continuation.reason.as_deref(),
        Some("token budget exhausted")
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        4,
        "warm + exactly three Goal calls"
    );
    // Missing-usage fail-closed still applies to capped token budgets.
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continuation_compaction_rebases_without_recharging_history_or_charged_output() {
    // Net-new compaction boundary: the compaction request is charged its own
    // input growth plus output once; after the successful compaction the next
    // Goal request establishes the new baseline, so neither the compacted
    // history nor the already-charged compaction output is charged again.
    // Only that request's output and the following request's input growth are.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                // Warm regular request: observed context baseline 100000.
                (
                    AssistantMessage {
                        content: Some("warm".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 100000,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                // Goal call 1: no input growth, output 2000 charged -> 8000 left.
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "tool".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 100000,
                        output_tokens: 2000,
                        ..Usage::default()
                    }),
                ),
                // Charged manual compaction: growth 105000-102000 = 3000 plus
                // its own output 1000 = 4000 charged -> 4000 left.
                (
                    AssistantMessage {
                        content: Some("charged summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 105000,
                        output_tokens: 1000,
                        ..Usage::default()
                    }),
                ),
                // Post-compaction Goal request: baseline rebased to the
                // compacted context, so only its own output 2000 is charged.
                (
                    AssistantMessage {
                        content: Some("post-compaction goal".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 50000,
                        output_tokens: 2000,
                        ..Usage::default()
                    }),
                ),
                // Next Goal request: growth 53000-52000 = 1000 plus output
                // 1000 = 2000 charged -> cap 10000 spent exactly.
                (
                    AssistantMessage {
                        content: Some("growth goal".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 53000,
                        output_tokens: 1000,
                        ..Usage::default()
                    }),
                ),
            ]
            .into(),
            block_call: 0,
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-compaction-rebase".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.prompt("warm up");
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "warm"),
    )
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    handle.continue_goal(Some(10000));
    wait_for_notify(&tool_entered, "goal compaction tool entry").await;
    handle.compact();
    release_tool.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "growth goal"),
    )
    .await;
    let continuation = wait_for_continuation(&handle, |c| {
        c.state == crate::agent::GoalContinuationState::Stopped
    })
    .await;
    assert_eq!(
        continuation.unit,
        Some(crate::agent::GoalContinuationUnit::Tokens)
    );
    assert_eq!(continuation.total, Some(10000));
    assert_eq!(continuation.remaining, Some(0));
    assert_eq!(
        continuation.reason.as_deref(),
        Some("token budget exhausted")
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        5,
        "warm, goal, charged compaction, post-compaction goal, growth goal"
    );
    let remaining: Vec<u64> = handle
        .snapshot()
        .into_iter()
        .filter_map(|event| match event {
            AgentEvent::GoalContinuation { continuation }
                if continuation.unit == Some(crate::agent::GoalContinuationUnit::Tokens)
                    && continuation.total == Some(10000) =>
            {
                continuation.remaining
            }
            _ => None,
        })
        .collect();
    for expected in [8000u64, 4000, 2000, 0] {
        assert!(
            remaining.contains(&expected),
            "missing balance {expected} in {remaining:?}"
        );
    }
    let entries = SessionStore::Jsonl
        .load(temp.path(), "goal-compaction-rebase")
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry,
        SessionEntry::Compaction { summary, .. } if summary == "charged summary")));
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continuation_waiting_suspends_interjection_and_baseline_holds() {
    // Owned background work makes the armed driver `waiting`; a user
    // interjection still runs (uncharged) without moving the net-new token
    // baseline, so its new tokens count when the Goal request first processes
    // them, together with the completion reaction's growth.
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![background_bash_call("job", false)],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 100000,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("job started".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 100000,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("interjection answer".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 104000,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("completion reaction".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 108000,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("goal charged".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 108000,
                        output_tokens: 1000,
                        ..Usage::default()
                    }),
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(MockBackgroundBash {
            id: 41,
            label: "job",
            sender: sender.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-waiting-interject".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(Some("start job".into()));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "job started"),
    )
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    handle.continue_goal(Some(9000));
    let waiting = wait_for_continuation(&handle, |c| {
        c.state == crate::agent::GoalContinuationState::Waiting
    })
    .await;
    assert_eq!(
        waiting.unit,
        Some(crate::agent::GoalContinuationUnit::Tokens)
    );
    assert_eq!(waiting.total, Some(9000));
    assert_eq!(waiting.remaining, Some(9000));
    assert!(waiting.reason.is_none());
    // Interjection: human input is not gated by owned work and is not charged.
    handle.prompt("interject");
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "interjection answer"),
    )
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 3, "tool, user turn end, interjection answer");
        assert!(calls[2].iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content == "interject"
        )));
        assert!(
            !calls[2].iter().any(|message| matches!(
                message,
                Message::User { content, .. }
                    if content.starts_with("[goal continuation]")
            )),
            "the interjection is a user turn, not a Goal call"
        );
    }
    let still_waiting = handle.goal_continuation();
    assert_eq!(
        still_waiting.state,
        crate::agent::GoalContinuationState::Waiting
    );
    assert_eq!(
        still_waiting.remaining,
        Some(9000),
        "a non-Goal request never charges the budget"
    );
    // Owned task completes: the ordinary reaction runs, then the Goal request
    // charges the interjection's 4000 new tokens plus the reaction's 4000
    // growth and its own 1000 output = the 9000 cap.
    sender
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send(owned_background_completed(41, "job done", "job"))
        .unwrap();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "goal charged"),
    )
    .await;
    let stopped = wait_for_continuation(&handle, |c| {
        c.state == crate::agent::GoalContinuationState::Stopped
    })
    .await;
    assert_eq!(
        stopped.unit,
        Some(crate::agent::GoalContinuationUnit::Tokens)
    );
    assert_eq!(stopped.total, Some(9000));
    assert_eq!(stopped.remaining, Some(0));
    assert_eq!(stopped.reason.as_deref(), Some("token budget exhausted"));
    assert_eq!(
        calls.lock().unwrap().len(),
        5,
        "user tool + user end + interjection + completion reaction + goal call"
    );
    assert!(handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::GoalContinuation { continuation }
            if continuation.state == crate::agent::GoalContinuationState::Waiting
    )));
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continuation_real_persistence_restores_stop_reason_but_not_permission() {
    // The runner persists its minimal continuation fact on stopping; a real
    // store round trip (not hand-built entries) restores the stop reason and
    // balance as `stopped`, never re-arms the driver, and writes no new fact.
    let temp = tempfile::tempdir().unwrap();
    let session = "goal-real-persist";
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("capped goal answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                Some(Usage {
                    input_tokens: 5,
                    output_tokens: 5,
                    ..Usage::default()
                }),
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(Some(5));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "capped goal answer"),
    )
    .await;
    let stopped = wait_for_continuation(&handle, |c| {
        c.state == crate::agent::GoalContinuationState::Stopped
    })
    .await;
    assert_eq!(stopped.reason.as_deref(), Some("token budget exhausted"));
    assert_eq!(stopped.remaining, Some(0));
    drop(handle);
    task.join().await.unwrap();

    let entries = SessionStore::Jsonl
        .load(temp.path(), session)
        .await
        .unwrap()
        .entries;
    let facts: Vec<_> = entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::GoalContinuation { continuation } => Some(continuation.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(facts.len(), 2, "arming and stopping each persist one fact");
    assert_eq!(facts[0].state, crate::agent::GoalContinuationState::Armed);
    assert!(facts[0].reason.is_none());
    let fact = facts.last().expect("a persisted stop fact");
    assert_eq!(fact.state, crate::agent::GoalContinuationState::Stopped);
    assert_eq!(fact.unit, Some(crate::agent::GoalContinuationUnit::Tokens));
    assert_eq!(fact.total, Some(5));
    assert_eq!(fact.remaining, Some(0));
    assert_eq!(fact.reason.as_deref(), Some("token budget exhausted"));

    // Real restart from the persisted rows: the state folds from history, no
    // new continuation fact is written, and no automatic call may run (the
    // model has no replies, so any Goal turn would fail loudly).
    let calls2 = Arc::new(Mutex::new(Vec::new()));
    let mut agent2 = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: calls2.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent2.restore_history(entries);
    let (runner2, handle2) = SessionRunner::new(
        agent2,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
    );
    let restored = handle2.goal_continuation();
    assert_eq!(restored.state, crate::agent::GoalContinuationState::Stopped);
    assert_eq!(
        restored.unit,
        Some(crate::agent::GoalContinuationUnit::Tokens)
    );
    assert_eq!(restored.total, Some(5));
    assert_eq!(restored.remaining, Some(0));
    assert_eq!(restored.reason.as_deref(), Some("token budget exhausted"));
    let task2 = runner2.start(None);
    let mut status = handle2.status();
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        calls2.lock().unwrap().is_empty(),
        "a restart restores the stop reason, not the continuation permission"
    );
    drop(handle2);
    task2.join().await.unwrap();
    let reloaded = SessionStore::Jsonl
        .load(temp.path(), session)
        .await
        .unwrap()
        .entries;
    assert_eq!(
        reloaded
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::GoalContinuation { .. }))
            .count(),
        2,
        "restarting must not append another continuation fact"
    );
}

#[tokio::test]
async fn goal_continuation_get_goal_snapshot_includes_continuation_state() {
    use crate::agent::{GoalContinuationBudget, GoalContinuationUnit};
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let replies = vec![
        (
            AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "get".into(),
                    name: "get_goal".into(),
                    arguments: "{}".into(),
                }],
                reasoning: None,
            },
            None,
        ),
        (
            AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            None,
        ),
    ];
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: replies.into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-get-continuation".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(GoalContinuationBudget::Turns(1));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "done"),
    )
    .await;
    let snapshot_json = {
        let calls = calls.lock().unwrap();
        let second = calls.get(1).expect("second provider request");
        second
            .iter()
            .find_map(|message| match message {
                Message::Tool {
                    name,
                    content,
                    is_error: false,
                    ..
                } if name == "get_goal" => Some(content.clone()),
                _ => None,
            })
            .expect("get_goal result in the tool loop")
    };
    let snapshot: serde_json::Value = serde_json::from_str(&snapshot_json).unwrap();
    for key in [
        "id",
        "revision",
        "objective",
        "success_criteria",
        "status",
        "progress",
        "evidence",
        "blocked_reason",
    ] {
        assert!(snapshot.get(key).is_some(), "missing `{key}`: {snapshot}");
    }
    let continuation = &snapshot["continuation"];
    assert_eq!(continuation["state"], "armed");
    assert_eq!(continuation["unit"], "turns");
    assert_eq!(continuation["total"], 1);
    assert_eq!(continuation["remaining"], 0);
    assert!(continuation["reason"].is_null());
    // get_goal never mutates the goal revision.
    assert_eq!(handle.goal().unwrap().revision, 1);
    assert_eq!(
        GoalContinuationUnit::Turns.label(),
        "turns",
        "wire unit spelling"
    );
    let _ = GoalContinuationBudget::Turns(1);
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_explicit_only_unarmed() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("one ordinary answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-continue-unarmed".into(),
        IdlePolicy::WaitForInput,
    );
    handle.goal_command(GoalCommand::Create {
        objective: "ordinary prompt must not auto-run".into(),
        success_criteria: vec![],
    });
    let task = runner.start(Some("ordinary prompt".into()));
    wait_for_goal(&handle, |goal| goal.is_some()).await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    assert_eq!(calls.lock().unwrap().len(), 1);
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_indefinite_ignores_empty_and_unchanged_output_until_cancelled() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let model = BlockingContextCaptureModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("same".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("same".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("same".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ]
        .into(),
        block_call: 4,
        entered: entered.clone(),
        release: Arc::new(Notify::new()),
        dropped: None,
        calls: calls.clone(),
        call_count: 0,
    };
    let agent = Agent::new(
        Box::new(model),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-continue-indefinite".into(),
        IdlePolicy::WaitForInput,
    );
    handle.goal_command(GoalCommand::Create {
        objective: "continue until cancelled".into(),
        success_criteria: vec![],
    });
    let task = runner.start(None);
    wait_for_goal(&handle, |goal| goal.is_some()).await;
    handle.continue_goal(None);
    entered.notified().await;
    assert!(calls.lock().unwrap().len() >= 4);
    handle.cancel();
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_cumulative_cap_overshoot_and_missing_usage_fail_closed() {
    async fn run_case(replies: Vec<(AssistantMessage, Option<Usage>)>, session: &str) -> usize {
        let reply_count = replies.len();
        let temp = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let agent = Agent::new(
            Box::new(ScriptedContextCaptureModel {
                replies: replies.into(),
                calls: calls.clone(),
            }),
            vec![Box::new(KeepAliveTool { sender: None })],
        );
        let (runner, handle) = SessionRunner::new(
            agent,
            SessionStore::Jsonl,
            temp.path().into(),
            session.into(),
            IdlePolicy::WaitForInput,
        );
        handle.goal_command(GoalCommand::Create {
            objective: "token cap".into(),
            success_criteria: vec![],
        });
        let task = runner.start(None);
        wait_for_goal(&handle, |goal| goal.is_some()).await;
        handle.continue_goal(Some(5));
        for _ in 0..400 {
            if !calls.lock().unwrap().is_empty() {
                // A capped continuation whose second request grows the input
                // past the cap needs two calls; a missing usage call fails
                // closed after one.
                if calls.lock().unwrap().len() >= 2 || reply_count == 1 {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let count = calls.lock().unwrap().len();
        drop(handle);
        task.join().await.unwrap();
        count
    }

    let reply = |text: &str, input: u64, output: u64| {
        (
            AssistantMessage {
                content: Some(text.into()),
                tool_calls: vec![],
                reasoning: None,
            },
            Some(Usage {
                input_tokens: input,
                output_tokens: output,
                ..Usage::default()
            }),
        )
    };
    assert_eq!(
        run_case(
            vec![
                // The first charged request only establishes the free net-new
                // baseline (3 tokens); the second reports 9 input tokens, so
                // its 6-token growth overshoots the 5-token cap.
                reply("first", 3, 0),
                reply("overshoots", 9, 0),
            ],
            "goal-cap-overshoot"
        )
        .await,
        2
    );
    assert_eq!(
        run_case(
            vec![(
                AssistantMessage {
                    content: Some("unknown usage".into()),
                    tool_calls: vec![],
                    reasoning: None
                },
                None,
            )],
            "goal-cap-missing",
        )
        .await,
        1
    );
}

#[tokio::test]
async fn goal_continue_idle_background_followup_then_resume() {
    // Arm before ordinary work starts. The owned task suspends (rather than
    // clears) the driver; completion receives one Background follow-up, then
    // the next call is again automatic Goal work. Block that next automatic
    // call so Cancel can stop and join the runner without an ignored panic.
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(Notify::new());
    let model = BlockingContextCaptureModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![background_bash_call("job", false)],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("waiting".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("completion handled".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("goal resumed".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("blocked automatic call".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ]
        .into(),
        block_call: 5,
        entered: entered.clone(),
        release: Arc::new(Notify::new()),
        dropped: None,
        calls: calls.clone(),
        call_count: 0,
    };
    let agent = Agent::new(
        Box::new(model),
        vec![Box::new(MockBackgroundBash {
            id: 41,
            label: "job",
            sender: sender.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-bg-resume".into(),
        IdlePolicy::WaitForInput,
    );
    handle.goal_command(GoalCommand::Create {
        objective: "background then continue".into(),
        success_criteria: vec![],
    });
    let task = runner.start(None);
    wait_for_goal(&handle, |goal| goal.is_some()).await;
    handle.continue_goal(None);
    handle.prompt("start job");
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "waiting"),
    )
    .await;
    sender
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send(AgentEvent::BackgroundCompleted {
            archived_only: false,
            id: 41,
            output: "job done".into(),
            label: Some("job".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        })
        .unwrap();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "goal resumed"),
    )
    .await;
    entered.notified().await;
    assert_eq!(calls.lock().unwrap().len(), 5);
    handle.cancel();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::Display(text) if text == "turn cancelled"),
    )
    .await;
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_mid_turn_completion_preserves_user_turn_and_resumes_goal() {
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![background_bash_call("job", false)],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 1,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("user turn ended".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 1,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("goal turn continued".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("goal final".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                        ..Usage::default()
                    }),
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(SelfCompletingBash {
            id: 42,
            sender: sender.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-mid-turn".into(),
        IdlePolicy::WaitForInput,
    );
    let mut status = handle.status();
    handle.goal_command(GoalCommand::Create {
        objective: "preserve turn origin".into(),
        success_criteria: vec![],
    });
    let task = runner.start(Some("user work".into()));
    wait_for_goal(&handle, |goal| goal.is_some()).await;
    handle.continue_goal(Some(2));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "goal final"),
    )
    .await;
    wait_for_status(&mut status, |state| matches!(state, SessionStatus::Idle)).await;
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            4,
            "the completion gets one ordinary uncharged reaction before the two-token Goal continuation, not an additional turn"
        );
        assert!(calls[0].iter().any(|message| matches!(
            message, Message::User { content, .. } if content == "user work"
        )));
    }
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "goal-mid-turn")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::BackgroundCompletion { output, .. } if output == "build ok"
    )));
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_prompt_before_start_wins_without_goal_call() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(BlockingContextCaptureModel {
            replies: vec![
                AssistantMessage {
                    content: Some("prompt won".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("goal after prompt".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            block_call: 2,
            entered: entered.clone(),
            release: Arc::new(Notify::new()),
            dropped: None,
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-prompt-boundary".into(),
        IdlePolicy::WaitForInput,
    );
    handle.goal_command(GoalCommand::Create {
        objective: "boundary".into(),
        success_criteria: vec![],
    });
    let task = runner.start(None);
    wait_for_goal(&handle, |goal| goal.is_some()).await;
    handle.continue_goal(None);
    handle.prompt("prompt wins");
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "prompt won"),
    )
    .await;
    entered.notified().await;
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content == "prompt wins"
        )));
    }
    handle.cancel();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::Display(text) if text == "turn cancelled"),
    )
    .await;
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_cancel_before_start_wins_without_goal_call() {
    // Continue precedes Cancel in the same command stream. The later prompt
    // proves the Cancel was actually consumed (not merely an initial Idle
    // observation), and that the discarded Continue cannot add a Goal call.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("ordinary after cancel".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-cancel-boundary".into(),
        IdlePolicy::WaitForInput,
    );
    handle.goal_command(GoalCommand::Create {
        objective: "boundary".into(),
        success_criteria: vec![],
    });
    let task = runner.start(None);
    wait_for_goal(&handle, |goal| goal.is_some()).await;
    handle.continue_goal(None);
    handle.cancel();
    handle.prompt("ordinary after cancel");
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "ordinary after cancel"),
    )
    .await;
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].iter().any(|message| matches!(
            message, Message::User { content, .. } if content == "ordinary after cancel"
        )));
    }
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_restart_is_unarmed_and_has_no_persisted_driver_state() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("restart answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-restart".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(Some("after restart".into()));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "restart answer"),
    )
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    assert_eq!(calls.lock().unwrap().len(), 1);
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "goal-restart")
        .await
        .unwrap();
    let serialized = serde_json::to_string(&loaded.entries).unwrap();
    assert!(!serialized.contains("goal continuation"));
    assert!(!serialized.contains("continuation stopped"));
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_inflight_cancel_discards_transferred_continue_and_fresh_continue_rearms() {
    // The first Continue is received with the completed provider round and
    // transferred into runner pending state before its tool blocks. Cancel
    // must discard that transferred command, preserve the queued prompt, and
    // allow an explicitly later Continue to arm again.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool_entered = Arc::new(Notify::new());
    let goal_entered = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(BlockingContextCaptureModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "first-tool".into(),
                        name: "read_image".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("preserved prompt answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("fresh continuation".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            block_call: 3,
            entered: goal_entered.clone(),
            release: Arc::new(Notify::new()),
            dropped: None,
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: Arc::new(Notify::new()),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-inflight-cancel".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(Some("tool turn".into()));
    tool_entered.notified().await;
    handle.continue_goal(None);
    handle.prompt("prompt survives cancel");
    handle.cancel();
    wait_for_log_event(&handle, |event| {
        matches!(event,
        AgentEvent::AssistantText(text) if text == "preserved prompt answer")
    })
    .await;
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "the transferred Continue must not run"
    );
    handle.continue_goal(None);
    goal_entered.notified().await;
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "a later Continue must re-arm"
    );
    handle.cancel();
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_capped_missing_usage_commits_tools_without_another_provider_call() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "real-tool".into(),
                        name: "keep_alive".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-missing-tool-usage".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(Some(10));
    wait_for_log_event(&handle, |event| {
        matches!(event,
        AgentEvent::ToolResult { content, is_error: false, .. } if content.is_empty())
    })
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    assert_eq!(calls.lock().unwrap().len(), 1);
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "goal-missing-tool-usage")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(entry,
        SessionEntry::Message { message: Message::Tool { call_id, synthetic: false, .. } } if call_id == "real-tool")));
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_request_compaction_suppresses_after_exhausted_or_missing_usage() {
    async fn run_case(usage: Option<Usage>, session: &str) {
        let temp = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut agent = Agent::new(
            Box::new(ScriptedContextCaptureModel {
                replies: vec![(
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "request".into(),
                                name: "request_compaction".into(),
                                arguments: "{}".into(),
                            },
                            ToolCall {
                                id: "sibling".into(),
                                name: "keep_alive".into(),
                                arguments: "{}".into(),
                            },
                        ],
                        reasoning: None,
                    },
                    usage,
                )]
                .into(),
                calls: calls.clone(),
            }),
            vec![
                Box::new(crate::tools::RequestCompaction),
                Box::new(KeepAliveTool { sender: None }),
            ],
        );
        history_for_compaction(&mut agent);
        let (runner, handle) = SessionRunner::new_with_bootstrap(
            agent,
            SessionStore::Jsonl,
            temp.path().into(),
            session.into(),
            IdlePolicy::WaitForInput,
            SessionBootstrap {
                recovery_tasks: vec![],
                legacy: false,
                initial_entries: vec![test_goal_entry()],
            },
        )
        .await
        .unwrap();
        let task = runner.start(None);
        handle.continue_goal(Some(10));
        wait_for_log_event(&handle, |event| {
            matches!(event, AgentEvent::ToolResult { content, is_error: false, .. }
                if content.contains("suppressed"))
        })
        .await;
        wait_for_status(&mut handle.status(), |status| {
            matches!(status, SessionStatus::Idle)
        })
        .await;
        assert_eq!(calls.lock().unwrap().len(), 1, "no summary provider call");
        let entries = SessionStore::Jsonl
            .load(temp.path(), session)
            .await
            .unwrap()
            .entries;
        assert!(entries.iter().any(|entry| matches!(entry,
            SessionEntry::Message { message: Message::Tool { call_id, name, content, is_error: false, synthetic: false, .. } }
            if call_id == "request" && name == "request_compaction" && content.contains("suppressed"))));
        assert!(entries.iter().any(|entry| matches!(entry,
            SessionEntry::Message { message: Message::Tool { call_id, name, is_error: false, synthetic: false, .. } }
            if call_id == "sibling" && name == "keep_alive")));
        assert!(
            !entries
                .iter()
                .any(|entry| matches!(entry, SessionEntry::Compaction { .. }))
        );
        drop(handle);
        tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
            .await
            .expect("runner did not stop")
            .unwrap();
    }

    run_case(
        Some(Usage {
            input_tokens: 10,
            output_tokens: 10,
            ..Usage::default()
        }),
        "goal-request-exhausted",
    )
    .await;
    run_case(None, "goal-request-missing").await;
}

#[tokio::test]
async fn goal_continue_capped_compaction_missing_usage_stops_before_goal_provider_call() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("compacted summary".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-missing-compact-usage".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(Some(10));
    handle.compact();
    wait_for_log_event(&handle, |event| {
        matches!(event,
        AgentEvent::Display(text) if text == "compacted: compacted summary")
    })
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "only the compaction request may run"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_tools_queued_compaction_keeps_goal_driver_alive() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let resumed = Arc::new(Notify::new());
    let mut agent = Agent::new(
        Box::new(BlockingContextCaptureModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "tool".into(),
                        name: "read_image".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("maintenance summary".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("goal resumed".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            block_call: 3,
            entered: resumed.clone(),
            release: Arc::new(Notify::new()),
            dropped: None,
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-tools-maintenance".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(None);
    tokio::time::timeout(std::time::Duration::from_secs(2), tool_entered.notified())
        .await
        .unwrap();
    handle.compact();
    release_tool.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), resumed.notified())
        .await
        .unwrap();
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "goal call, compaction, resumed goal call"
    );
    handle.cancel();
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn ordinary_tools_queued_compaction_keeps_required_resume_turn() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "tool".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("ordinary maintenance summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("ordinary resumed".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "ordinary-tools-maintenance".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("ordinary".into()));
    tool_entered.notified().await;
    handle.compact();
    release_tool.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "ordinary resumed"),
    )
    .await;
    assert_eq!(calls.lock().unwrap().len(), 3);
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn sibling_safe_point_preserves_fifo_prompt_pause_and_clear_after_durable_tools() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "tool".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("prompt before mutations".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "sibling-fifo-goal-actions".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(None);
    tool_entered.notified().await;
    handle.prompt("queued first");
    handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Pause));
    handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Clear));
    release_tool.notify_one();
    wait_for_log_event(&handle, |event| matches!(event, AgentEvent::AssistantText(text) if text == "prompt before mutations")).await;
    wait_for_goal(&handle, |goal| goal.is_none()).await;
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "sibling-fifo-goal-actions")
        .await
        .unwrap();
    let tool = loaded.entries.iter().position(|entry| matches!(entry, SessionEntry::Message { message: Message::Tool { call_id, .. } } if call_id == "tool")).unwrap();
    let prompt = loaded.entries.iter().position(|entry| matches!(entry, SessionEntry::Message { message: Message::User { content, .. } } if content == "queued first")).unwrap();
    let paused = loaded.entries.iter().position(|entry| matches!(entry, SessionEntry::GoalUpdated { goal: Some(goal) } if goal.status == crate::agent::GoalStatus::Paused)).unwrap();
    let cleared = loaded
        .entries
        .iter()
        .position(|entry| matches!(entry, SessionEntry::GoalUpdated { goal: None }))
        .unwrap();
    assert!(tool < prompt && prompt < paused && paused < cleared);
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn capped_goal_skipping_auto_compaction_leaves_latch_for_next_human_turn() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: Some("capped goal".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 800,
                        output_tokens: 800,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("human answer".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 800,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("human compacted summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.set_context_window(1000);
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-auto-compact-latch".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(Some(800));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "capped goal"),
    )
    .await;
    handle.prompt("human after cap");
    wait_for_log_event(&handle, |event| matches!(event, AgentEvent::Display(text) if text == "compacted: human compacted summary")).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "goal, human, then retained auto-compaction"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_poll_guard_safe_point_remounts_after_committed_completion() {
    // The poll guard ends the Goal turn only after every sibling result and
    // the owned background completion are durable. That nonterminal safe
    // point must still remount the armed driver for its next Goal call.
    let temp = tempfile::tempdir().unwrap();
    let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
    let (_main_tools, background) =
        crate::tools::builtins(workspace.clone(), SandboxPolicy::fixed(None), false, None);
    let mut tools = crate::tools::builtins_with_background(
        workspace,
        background,
        SandboxPolicy::fixed(None),
        false,
        true,
        None,
    );
    tools.push(Box::new(SlowTool { millis: 2500 }));
    let entered = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(BlockingContextCaptureModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![
                        ToolCall {
                            id: "bash".into(),
                            name: "bash".into(),
                            arguments: r#"{"command":"sleep 2; echo done","background":true}"#
                                .into(),
                        },
                        poll_call("poll-1"),
                        poll_call("poll-2"),
                        poll_call("poll-3"),
                        ToolCall {
                            id: "slow".into(),
                            name: "slow_test".into(),
                            arguments: "{}".into(),
                        },
                    ],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("resumed after poll guard".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            block_call: 2,
            entered: entered.clone(),
            release: Arc::new(Notify::new()),
            dropped: None,
            calls: Arc::new(Mutex::new(Vec::new())),
            call_count: 0,
        }),
        tools,
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-poll-guard-remount".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(None);
    entered.notified().await;
    let snapshot = handle.snapshot();
    let completion = snapshot
        .iter()
        .position(|event| matches!(event, AgentEvent::BackgroundCompletionNotice { id: 1, .. }))
        .expect("completion must commit at the poll safe point");
    let termination = snapshot
        .iter()
        .position(|event| matches!(event, AgentEvent::Display(text) if text == POLL_GUARD_TERMINATION_NOTICE))
        .expect("poll guard must end the first Goal turn");
    assert!(completion < termination);
    handle.cancel();
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle393_continue_then_compact_charges_and_reaches_goal_request() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(Notify::new());
    let starts = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: Some("maintenance summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 3,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("goal request".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            block_call: 2,
            entered: entered.clone(),
            release: Arc::new(Notify::new()),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle393-continue-compact".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    // Queue before start: Continue must become the owner of the following
    // FIFO maintenance item rather than wait for a natural turn end.
    handle.continue_goal(Some(10));
    handle.compact();
    let task = runner.start(None);
    entered.notified().await;
    {
        assert_eq!(
            starts.load(Ordering::SeqCst),
            1,
            "first Continue -> Compact still starts exactly one Goal turn"
        );
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            2,
            "valid charged maintenance must reach the Goal request"
        );
        assert!(calls[1].iter().any(|message| matches!(message,
            Message::User { content, .. } if content.contains("compacted summary") || content == "[compacted summary of earlier conversation]\nmaintenance summary")),
            "the second request must be the post-maintenance Goal context: {:?}", calls[1]);
    }
    handle.cancel();
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle393_goal_tool_compact_prompt_keeps_charge_but_runs_user_turn() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let fourth_entered = Arc::new(Notify::new());
    let starts = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "tool".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 1,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("charged summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 11,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("human answer".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("fabricated automatic goal".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            block_call: 4,
            entered: fourth_entered.clone(),
            release: Arc::new(Notify::new()),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle393-goal-tool-prompt".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(Some(10));
    tool_entered.notified().await;
    handle.compact();
    handle.prompt("real human prompt");
    release_tool.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "human answer"),
    )
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        2,
        "Goal-owned Compact must preserve its turn; only the later human prompt starts again"
    );
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "exhausted compaction must not fabricate a fourth Goal request"
        );
        assert!(calls[2].iter().any(|message| matches!(message, Message::User { content, .. } if content == "real human prompt")),
            "the post-maintenance provider call must be the real user turn: {:?}", calls[2]);
    }
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            fourth_entered.notified()
        )
        .await
        .is_err()
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle393_goal_manual_compact_resumes_turn_and_charges_budget() {
    // The first Goal request establishes the free baseline (zero output), the
    // manual compaction spends one net-new input token, and after the
    // successful compaction rebases the baseline the resumed Goal call spends
    // the remaining nine as its output. An omitted compaction charge would
    // leave one token and mount a fourth automatic Goal call.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let resumed_goal = Arc::new(Notify::new());
    let release_resumed_goal = Arc::new(Notify::new());
    let starts = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "tool".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 1,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("charged manual summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 2,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("resumed Goal exhausted its cap".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 7,
                        output_tokens: 9,
                        ..Usage::default()
                    }),
                ),
            ]
            .into(),
            block_call: 3,
            entered: resumed_goal.clone(),
            release: release_resumed_goal.clone(),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle393-goal-manual-compact-resume".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    // The seeded compaction history projects its pre-existing User entries
    // into the attach log. Record that baseline so this assertion addresses
    // only commands accepted during this scenario.
    let initial_user_prompt_count = handle
        .snapshot()
        .iter()
        .filter(|event| matches!(event, AgentEvent::UserPrompt { .. }))
        .count();
    let task = runner.start(None);
    handle.continue_goal(Some(10));
    wait_for_notify(&tool_entered, "initial Goal tool entry").await;
    handle.compact();
    release_tool.notify_one();

    // This gate is the actual post-compaction Goal provider request, not a
    // human prompt turn. Maintenance resume must retain the original turn.
    wait_for_notify(&resumed_goal, "resumed Goal provider call").await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "Goal -> manual Compact -> Goal must preserve the original turn state"
    );
    let snapshot = handle.snapshot();
    assert!(snapshot.iter().any(|event| matches!(event,
        AgentEvent::ToolCall { name, .. } if name == "read_image"
    )));
    assert!(snapshot.iter().any(|event| matches!(event,
        AgentEvent::ToolResult { is_error: false, content, .. }
            if content.contains("[image read: pic.png]")
    )));
    assert!(snapshot.iter().any(|event| matches!(event,
        AgentEvent::Display(text) if text == "compacted: charged manual summary"
    )));
    assert_eq!(
        snapshot
            .iter()
            .filter(|event| matches!(event, AgentEvent::UserPrompt { .. }))
            .count(),
        initial_user_prompt_count,
        "no human prompt may account for the resumed turn"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "the resumed Goal request must follow the initial call and compaction"
    );

    release_resumed_goal.notify_one();
    let mut status = handle.status();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)),
    )
    .await
    .expect("resumed Goal must return to idle after exhausting its cap");
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "1 compaction growth token + 9 resumed output exhaust the cap; no fourth Goal call is allowed"
    );
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(5), task.join())
        .await
        .expect("runner must join")
        .unwrap();
}

#[tokio::test]
async fn oracle393_missing_usage_tool_compact_never_resumes_as_ordinary() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let fabricated_entered = Arc::new(Notify::new());
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "tool".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("manual summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("fabricated ordinary request".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            block_call: 3,
            entered: fabricated_entered.clone(),
            release: Arc::new(Notify::new()),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle393-missing-usage-compact".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(Some(10));
    tool_entered.notified().await;
    handle.compact();
    release_tool.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::Display(text) if text == "compacted: manual summary"),
    )
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "tool sibling plus compaction are allowed; ordinary resume is not"
    );
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            fabricated_entered.notified()
        )
        .await
        .is_err()
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle393_ordinary_resume_does_not_restart_turn_state() {
    let temp = tempfile::tempdir().unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let mut agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "tool".into(),
                        name: "read_image".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("summary".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("same ordinary turn".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle393-resume-turn".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("ordinary".into()));
    tool_entered.notified().await;
    handle.compact();
    release_tool.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "same ordinary turn"),
    )
    .await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "maintenance Resume must not reset per-turn poll state"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle_followup_goal_command_maintenance_error_keeps_driver_live() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let resumed = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "tool".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("goal resumed after invalid command".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            block_call: 2,
            entered: resumed.clone(),
            release: Arc::new(Notify::new()),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle-followup-goal-error".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(None);
    wait_for_notify(&tool_entered, "blocked tool entry").await;
    handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Resume));
    release_tool.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::Error(text) if text.contains("cannot resume")),
    )
    .await;
    wait_for_notify(&resumed, "resumed Goal provider call").await;
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "invalid maintenance Goal command must not strand the armed driver"
    );
    handle.cancel();
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(5), task.join())
        .await
        .expect("runner must join")
        .unwrap();
}

#[tokio::test]
async fn oracle_followup_goal_maintenance_keeps_goal_turn_state_and_human_resets() {
    let temp = tempfile::tempdir().unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let resumed = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "tool".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("same goal turn".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("fresh human turn".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            block_call: 2,
            entered: resumed.clone(),
            release: Arc::new(Notify::new()),
            calls: Arc::new(Mutex::new(Vec::new())),
            call_count: 0,
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle-followup-goal-turn-state".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(None);
    wait_for_notify(&tool_entered, "blocked tool entry").await;
    handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Resume));
    release_tool.notify_one();
    // The resumed Goal provider call is deliberately gated before it can
    // naturally mount another automatic Goal call.
    wait_for_notify(&resumed, "resumed Goal provider call").await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "Goal maintenance must not reset same-turn state"
    );
    handle.prompt("fresh human");
    handle.cancel();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "fresh human turn"),
    )
    .await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        2,
        "real human prompt must start a fresh turn"
    );
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(5), task.join())
        .await
        .expect("runner must join")
        .unwrap();
}

#[tokio::test]
async fn oracle_followup_transferred_continue_precedes_blocked_tool_cancel_and_rearms() {
    let temp = tempfile::tempdir().unwrap();
    let commands = Arc::new(Mutex::new(None));
    let queued_before_return = Arc::new(Notify::new());
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let rearmed_call = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new(
        Box::new(QueueBeforeReturnModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "tool".into(),
                        name: "read_image".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("prompt answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("later continuation".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            commands: commands.clone(),
            queued_before_return: queued_before_return.clone(),
            entered: rearmed_call.clone(),
            release: Arc::new(Notify::new()),
            calls: calls.clone(),
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle-followup-transferred-cancel".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    *commands.lock().unwrap() = Some(handle.commands.clone());
    let task = runner.start(Some("ordinary tool turn".into()));
    wait_for_notify(&queued_before_return, "provider-side Continue queue").await;
    wait_for_notify(&tool_entered, "blocked tool entry").await;
    // The Continue has already crossed provider -> waited.pending -> runner
    // pending before the real tool blocks.
    handle.prompt("prompt survives cancel");
    handle.cancel();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "prompt answer"),
    )
    .await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "Cancel must discard transferred Continue before another provider request"
    );
    handle.continue_goal(None);
    wait_for_notify(&rearmed_call, "post-Cancel Continue provider call").await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "later Continue must actually re-arm the provider call"
    );
    handle.cancel();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_status(&mut handle.status(), |status| {
            matches!(status, SessionStatus::Idle)
        }),
    )
    .await
    .expect("Cancel must release the rearmed provider call to Idle");
    *commands.lock().unwrap() = None;
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(5), task.join())
        .await
        .expect("runner must join after the bounded Cancel")
        .unwrap();
}

#[tokio::test]
async fn oracle_followup_arm_and_missing_usage_displays_are_live_only_and_late_attachable() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![AssistantMessage {
                content: Some("unknown usage".into()),
                tool_calls: vec![],
                reasoning: None,
            }]
            .into(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle-followup-live-notices".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(Some(5));
    wait_for_log_event(&handle, |event| matches!(event, AgentEvent::Display(text) if text == "goal continuation armed (token cap: 5)")).await;
    wait_for_log_event(&handle, |event| matches!(event, AgentEvent::Display(text) if text == "goal continuation stopped: model usage unavailable")).await;
    let (snapshot, _, _) = handle.attach();
    assert!(snapshot.iter().any(|event| matches!(event, AgentEvent::Display(text) if text == "goal continuation armed (token cap: 5)")));
    assert!(snapshot.iter().any(|event| matches!(event, AgentEvent::Display(text) if text == "goal continuation stopped: model usage unavailable")));
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "oracle-followup-live-notices")
        .await
        .unwrap();
    let serialized = serde_json::to_string(&loaded.entries).unwrap();
    assert!(
        !serialized.contains("goal continuation armed")
            && !serialized.contains("continuation stopped"),
        "driver displays must not become durable history"
    );
    assert_eq!(
        goal_notice_history(temp.path(), "oracle-followup-live-notices")
            .await
            .len(),
        1,
        "the one admitted automatic turn's model-facing notice is durable"
    );
    handle.cancel();
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(5), task.join())
        .await
        .expect("runner must join")
        .unwrap();
}

async fn exhausted_goal_input_answer_continues(usage: Option<Usage>, session: &str) {
    let usage_missing = usage.is_none();
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let starts = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "input".into(),
                                name: "request_user_input".into(),
                                arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#
                                    .into(),
                            },
                            ToolCall {
                                id: "sibling".into(),
                                name: "read_image".into(),
                                arguments: "{}".into(),
                            },
                        ],
                        reasoning: None,
                    },
                    usage,
                ),
                (
                    AssistantMessage {
                        content: Some("answer processed".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(MarkerTool),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    wait_for_status(&mut status, |status| {
        matches!(status, SessionStatus::WaitingInput(_))
    })
    .await;
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "answer processed"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "answer keeps its tool turn"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "answer gets one required model round"
    );
    let snapshot = handle.snapshot();
    let stop_notice = if !usage_missing {
        "goal continuation stopped: token cap exhausted"
    } else {
        "goal continuation stopped: model usage unavailable"
    };
    assert_eq!(
        snapshot
            .iter()
            .filter(|event| matches!(event, AgentEvent::Display(text) if text == stop_notice))
            .count(),
        1,
        "continuation stop is one live-only display"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), session)
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().all(|entry| !matches!(entry,
        SessionEntry::Notice { text } if text == "goal continuation stopped: token cap exhausted"
    )));
    let real_results: Vec<_> = tool_entries(&entries)
        .into_iter()
        .filter_map(|message| match message {
            Message::Tool {
                name,
                is_error,
                synthetic,
                ..
            } => Some((name, is_error, synthetic)),
            _ => None,
        })
        .collect();
    assert!(real_results.iter().any(|(name, error, synthetic)| {
        *name == "request_user_input" && !*error && !*synthetic
    }));
    assert!(
        real_results
            .iter()
            .any(|(name, error, synthetic)| { *name == "read_image" && !*error && !*synthetic })
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle644_exhausted_goal_input_answer_is_budget_exempt() {
    exhausted_goal_input_answer_continues(
        Some(Usage {
            input_tokens: 10,
            output_tokens: 10,
            ..Usage::default()
        }),
        "oracle644-input-exhausted",
    )
    .await;
}

#[tokio::test]
async fn oracle644_missing_usage_goal_input_answer_is_budget_exempt() {
    exhausted_goal_input_answer_continues(None, "oracle644-input-missing-usage").await;
}

async fn exhausted_maintenance_fresh_continue_starts_turn(usage: Option<Usage>, session: &str) {
    let temp = tempfile::tempdir().unwrap();
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let fresh_entered = Arc::new(Notify::new());
    let starts = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "tool".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("maintenance summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    usage,
                ),
                (
                    AssistantMessage {
                        content: Some("fresh continuation".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            block_call: 3,
            entered: fresh_entered.clone(),
            release: Arc::new(Notify::new()),
            calls: Arc::new(Mutex::new(Vec::new())),
            call_count: 0,
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    tool_entered.notified().await;
    handle.compact();
    release_tool.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::Display(text) if text == "compacted: maintenance summary"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "stopped maintenance did not resume"
    );
    handle.continue_goal(None);
    fresh_entered.notified().await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        2,
        "fresh Continue starts a fresh turn"
    );
    handle.cancel();
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle644_exhausted_maintenance_clears_resume_before_fresh_continue() {
    exhausted_maintenance_fresh_continue_starts_turn(
        Some(Usage {
            input_tokens: 10,
            ..Usage::default()
        }),
        "oracle644-maintenance-exhausted",
    )
    .await;
}

#[tokio::test]
async fn oracle644_missing_usage_maintenance_clears_resume_before_fresh_continue() {
    exhausted_maintenance_fresh_continue_starts_turn(None, "oracle644-maintenance-missing-usage")
        .await;
}

#[tokio::test]
async fn oracle677_answer_requested_compaction_is_budget_exempt() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "input".into(),
                            name: "request_user_input".into(),
                            arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#
                                .into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 10,
                        output_tokens: 10,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "compact".into(),
                            name: "request_compaction".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("answer summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("answer finished".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(crate::tools::RequestCompaction),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle677-answer-requested".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    wait_for_status(&mut status, |status| {
        matches!(status, SessionStatus::WaitingInput(_))
    })
    .await;
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "answer finished"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        4,
        "answer request, answer-owned compaction, and final round"
    );
    assert_eq!(handle.snapshot().iter().filter(|event| matches!(event, AgentEvent::Display(text) if text == "goal continuation stopped: token cap exhausted")).count(), 1);
    let entries = SessionStore::Jsonl
        .load(temp.path(), "oracle677-answer-requested")
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Compaction { summary, .. } if summary == "answer summary")));
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle677_answer_manual_compact_preserves_resume_after_cap() {
    let temp = tempfile::tempdir().unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fresh_entered = Arc::new(Notify::new());
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "input".into(),
                                name: "request_user_input".into(),
                                arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#
                                    .into(),
                            },
                            ToolCall {
                                id: "sibling".into(),
                                name: "read_image".into(),
                                arguments: "{}".into(),
                            },
                        ],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 10,
                        output_tokens: 10,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("manual summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("answer processed after manual".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("fresh continue".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            block_call: 4,
            entered: fresh_entered.clone(),
            release: Arc::new(Notify::new()),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(MarkerTool),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle677-manual".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    wait_for_status(&mut status, |status| {
        matches!(status, SessionStatus::WaitingInput(_))
    })
    .await;
    handle.compact();
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    wait_for_log_event(&handle, |event| matches!(event, AgentEvent::AssistantText(text) if text == "answer processed after manual")).await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "manual maintenance keeps the answer turn"
    );
    assert_eq!(calls.lock().unwrap().len(), 3);
    handle.continue_goal(None);
    fresh_entered.notified().await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        2,
        "fresh Continue starts a fresh turn"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle677_answer_manual_compact_missing_usage_preserves_resume() {
    let temp = tempfile::tempdir().unwrap();
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "input".into(),
                            name: "request_user_input".into(),
                            arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#
                                .into(),
                        }],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("manual missing summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("answer after missing manual".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let mut agent = agent;
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle677-manual-missing".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| {
            matches!(status, SessionStatus::WaitingInput(_))
        }),
    )
    .await
    .unwrap();
    handle.compact();
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), wait_for_log_event(&handle, |event| matches!(event, AgentEvent::AssistantText(text) if text == "answer after missing manual"))).await.unwrap_or_else(|_| panic!("status={:?} events={:?}", *status.borrow(), handle.snapshot()));
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)),
    )
    .await
    .unwrap();
    assert!(handle.snapshot().iter().any(|event| matches!(event, AgentEvent::Display(text) if text == "goal continuation stopped: model usage unavailable")));
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn oracle677_answer_auto_compaction_is_budget_exempt() {
    let temp = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "input".into(),
                            name: "request_user_input".into(),
                            arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#
                                .into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 10,
                        output_tokens: 10,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("answer before auto".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 80,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("auto answer summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    agent.set_context_window(100);
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle677-auto".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    wait_for_status(&mut status, |status| {
        matches!(status, SessionStatus::WaitingInput(_))
    })
    .await;
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    wait_for_log_event(&handle, |event| matches!(event, AgentEvent::Display(text) if text == "compacted: auto answer summary")).await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(handle.snapshot().iter().filter(|event| matches!(event, AgentEvent::Display(text) if text == "goal continuation stopped: token cap exhausted")).count(), 1);
    let entries = SessionStore::Jsonl
        .load(temp.path(), "oracle677-auto")
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Compaction { summary, .. } if summary == "auto answer summary")));
    drop(handle);
    task.join().await.unwrap();
}

async fn oracle677_answer_queued_goal_mutation_keeps_resume(
    action: crate::agent::GoalAction,
    cleared: bool,
    session: &str,
) {
    let temp = tempfile::tempdir().unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "input".into(),
                                name: "request_user_input".into(),
                                arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#
                                    .into(),
                            },
                            ToolCall {
                                id: "sibling".into(),
                                name: "read_image".into(),
                                arguments: "{}".into(),
                            },
                        ],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("answer after mutation".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(MarkerTool),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(None);
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| {
            matches!(status, SessionStatus::WaitingInput(_))
        }),
    )
    .await
    .unwrap();
    assert!(handle.goal_command(GoalCommand::Action(action)));
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), wait_for_log_event(&handle, |event| matches!(event, AgentEvent::AssistantText(text) if text == "answer after mutation"))).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)),
    )
    .await
    .unwrap();
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "queued mutation preserves the answer turn"
    );
    assert_eq!(handle.goal().is_none(), cleared);
    assert!(
        !matches!(handle.goal(), Some(goal) if goal.status == GoalStatus::Active),
        "driver remains disarmed"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), session)
        .await
        .unwrap()
        .entries;
    assert!(tool_entries(&entries).iter().any(|message| matches!(message, Message::Tool { name, is_error: false, synthetic: false, .. } if name == "request_user_input")));
    assert!(tool_entries(&entries).iter().any(|message| matches!(message, Message::Tool { name, is_error: false, synthetic: false, .. } if name == "read_image")));
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn oracle677_answer_queued_pause_keeps_resume() {
    oracle677_answer_queued_goal_mutation_keeps_resume(
        crate::agent::GoalAction::Pause,
        false,
        "oracle677-answer-pause",
    )
    .await;
}

#[tokio::test]
async fn oracle677_answer_queued_clear_keeps_resume() {
    oracle677_answer_queued_goal_mutation_keeps_resume(
        crate::agent::GoalAction::Clear,
        true,
        "oracle677-answer-clear",
    )
    .await;
}

#[tokio::test]
async fn oracle677_answer_update_goal_sibling_keeps_resume() {
    let temp = tempfile::tempdir().unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (AssistantMessage { content: None, tool_calls: vec![
                    ToolCall { id: "input".into(), name: "request_user_input".into(), arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#.into() },
                    ToolCall { id: "pause".into(), name: "update_goal".into(), arguments: serde_json::json!({"id":"goal-test","revision":1,"action":"pause"}).to_string() },
                ], reasoning: None }, Some(Usage::default())),
                (AssistantMessage { content: Some("answer after tool pause".into()), tool_calls: vec![], reasoning: None }, Some(Usage::default())),
            ].into(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![Box::new(crate::tools::user_input::RequestUserInput), Box::new(TurnStartMarkerTool(starts.clone())), Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle677-answer-tool-pause".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(None);
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| {
            matches!(status, SessionStatus::WaitingInput(_))
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), wait_for_log_event(&handle, |event| matches!(event, AgentEvent::AssistantText(text) if text == "answer after tool pause"))).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(matches!(handle.goal(), Some(goal) if goal.status == GoalStatus::Paused));
    let entries = SessionStore::Jsonl
        .load(temp.path(), "oracle677-answer-tool-pause")
        .await
        .unwrap()
        .entries;
    assert!(tool_entries(&entries).iter().any(|message| matches!(message, Message::Tool { name, is_error: false, synthetic: false, .. } if name == "request_user_input")));
    assert!(tool_entries(&entries).iter().any(|message| matches!(message, Message::Tool { name, is_error: false, synthetic: false, .. } if name == "update_goal")));
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .unwrap()
        .unwrap();
}

async fn oracle677_ordinary_goal_queued_mutation_stops(
    action: crate::agent::GoalAction,
    session: &str,
) {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "sibling".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("post-pause request".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: entered.clone(),
                release: release.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(None);
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    assert!(handle.goal_command(GoalCommand::Action(action)));
    release.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)),
    )
    .await
    .unwrap();
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "paused ordinary Goal must not make a post-mutation provider call"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), session)
        .await
        .unwrap()
        .entries;
    assert!(tool_entries(&entries).iter().any(|message| matches!(message, Message::Tool { name, is_error: false, synthetic: false, .. } if name == "read_image")));
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn oracle677_ordinary_goal_queued_pause_stops() {
    oracle677_ordinary_goal_queued_mutation_stops(
        crate::agent::GoalAction::Pause,
        "oracle677-ordinary-pause",
    )
    .await;
}

#[tokio::test]
async fn oracle677_ordinary_goal_queued_clear_stops() {
    oracle677_ordinary_goal_queued_mutation_stops(
        crate::agent::GoalAction::Clear,
        "oracle677-ordinary-clear",
    )
    .await;
}

#[tokio::test]
async fn oracle677_ordinary_goal_update_pause_sibling_stops() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (AssistantMessage { content: None, tool_calls: vec![
                    ToolCall { id: "pause".into(), name: "update_goal".into(), arguments: serde_json::json!({"id":"goal-test","revision":1,"action":"pause"}).to_string() },
                    ToolCall { id: "sibling".into(), name: "read_image".into(), arguments: "{}".into() },
                ], reasoning: None }, Some(Usage::default())),
                (AssistantMessage { content: Some("post-pause request".into()), tool_calls: vec![], reasoning: None }, Some(Usage::default())),
            ].into(), calls: calls.clone(),
        }),
        vec![Box::new(MarkerTool), Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle677-ordinary-tool-pause".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(None);
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_log_event(&handle, |event| {
            matches!(event,
                AgentEvent::ToolResult { content, .. } if content.starts_with("goal updated:")
            )
        }),
    )
    .await
    .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)),
    )
    .await
    .unwrap();
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "tool pause stops after all siblings"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "oracle677-ordinary-tool-pause")
        .await
        .unwrap()
        .entries;
    assert!(tool_entries(&entries).iter().any(|message| matches!(message, Message::Tool { name, is_error: false, synthetic: false, .. } if name == "update_goal")));
    assert!(tool_entries(&entries).iter().any(|message| matches!(message, Message::Tool { name, is_error: false, synthetic: false, .. } if name == "read_image")));
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .unwrap()
        .unwrap();
}

async fn oracle677_positive_answer_compaction_keeps_goal_budget(
    requested: bool,
    summary_usage: Option<Usage>,
    session: &str,
) {
    let temp = tempfile::tempdir().unwrap();
    let normal_entered = Arc::new(Notify::new());
    let tool_calls = if requested {
        vec![ToolCall {
            id: "compact".into(),
            name: "request_compaction".into(),
            arguments: "{}".into(),
        }]
    } else {
        vec![]
    };
    let first_followup = if requested {
        AssistantMessage {
            content: None,
            tool_calls,
            reasoning: None,
        }
    } else {
        AssistantMessage {
            content: Some("answer before auto".into()),
            tool_calls,
            reasoning: None,
        }
    };
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "input".into(),
                            name: "request_user_input".into(),
                            arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#
                                .into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 1,
                        ..Usage::default()
                    }),
                ),
                (
                    first_followup,
                    Some(Usage {
                        input_tokens: if requested { 0 } else { 80 },
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("answer compaction summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    summary_usage,
                ),
                (
                    AssistantMessage {
                        content: Some("answer completed".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("normal goal after answer compaction".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            block_call: 5,
            entered: normal_entered.clone(),
            release: Arc::new(Notify::new()),
            calls: Arc::new(Mutex::new(Vec::new())),
            call_count: 0,
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(crate::tools::RequestCompaction),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    if !requested {
        agent.set_context_window(100);
    }
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| {
            matches!(status, SessionStatus::WaitingInput(_))
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), normal_entered.notified())
        .await
        .unwrap();
    assert!(handle.snapshot().iter().all(|event| !matches!(event, AgentEvent::Display(text) if text == "goal continuation stopped: token cap exhausted" || text == "goal continuation stopped: model usage unavailable")));
    handle.cancel();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)),
    )
    .await
    .unwrap();
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn oracle677_positive_answer_requested_compaction_does_not_spend_goal_budget() {
    oracle677_positive_answer_compaction_keeps_goal_budget(
        true,
        Some(Usage {
            input_tokens: 100,
            ..Usage::default()
        }),
        "oracle677-positive-requested",
    )
    .await;
}

#[tokio::test]
async fn oracle677_positive_answer_auto_compaction_missing_usage_does_not_fail_close() {
    oracle677_positive_answer_compaction_keeps_goal_budget(
        false,
        None,
        "oracle677-positive-auto-missing",
    )
    .await;
}

#[tokio::test]
async fn oracle718_answer_pause_compact_resume_does_not_rearm_driver() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "input".into(),
                                name: "request_user_input".into(),
                                arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#.into(),
                            },
                            ToolCall {
                                id: "pause".into(),
                                name: "update_goal".into(),
                                arguments: serde_json::json!({"id":"goal-test","revision":1,"action":"pause"}).to_string(),
                            },
                        ],
                        reasoning: None,
                    },
                    Some(Usage { input_tokens: 1, ..Usage::default() }),
                ),
                (
                    AssistantMessage { content: Some("summary".into()), tool_calls: vec![], reasoning: None },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage { content: Some("answer after pause".into()), tool_calls: vec![], reasoning: None },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage { content: Some("unexpected auto goal".into()), tool_calls: vec![], reasoning: None },
                    Some(Usage::default()),
                ),
            ].into(),
            calls: calls.clone(),
        }),
        vec![Box::new(crate::tools::user_input::RequestUserInput), Box::new(KeepAliveTool { sender: None })],
    );
    let mut agent = agent;
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle718-answer-pause".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| {
            matches!(status, SessionStatus::WaitingInput(_))
        }),
    )
    .await
    .unwrap();
    handle.compact();
    assert!(handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Resume)));
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), wait_for_log_event(&handle, |event| matches!(event, AgentEvent::AssistantText(text) if text == "answer after pause"))).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)),
    )
    .await
    .unwrap();
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "paused driver stays disarmed after required answer"
    );
    assert!(matches!(handle.goal(), Some(goal) if goal.status == GoalStatus::Active));
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn oracle718_ordinary_pause_compact_resume_does_not_rearm_driver() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let starts = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (AssistantMessage {
                    content: None,
                    tool_calls: vec![
                        ToolCall { id: "pause".into(), name: "update_goal".into(), arguments: serde_json::json!({"id":"goal-test","revision":1,"action":"pause"}).to_string() },
                        ToolCall { id: "sibling".into(), name: "read_image".into(), arguments: "{}".into() },
                    ],
                    reasoning: None,
                }, Some(Usage::default())),
                (AssistantMessage { content: Some("ordinary summary".into()), tool_calls: vec![], reasoning: None }, Some(Usage::default())),
                (AssistantMessage { content: Some("unexpected auto goal".into()), tool_calls: vec![], reasoning: None }, Some(Usage::default())),
            ].into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(BlockingMarkerTool { entered: entered.clone(), release: release.clone() }),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle718-ordinary-pause".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    handle.compact();
    assert!(handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Resume)));
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), wait_for_log_event(&handle, |event| matches!(event, AgentEvent::Display(text) if text == "compacted: ordinary summary"))).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)),
    )
    .await
    .unwrap();
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "ordinary pause must not auto-rearm after human Resume"
    );
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(matches!(handle.goal(), Some(goal) if goal.status == GoalStatus::Active));
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .unwrap()
        .unwrap();
}

async fn oracle718_background_during_answer_compact_keeps_resume(
    action: crate::agent::GoalAction,
    session: &str,
) {
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let compact_entered = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let starts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![background_bash_call("job", false)],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "input".into(),
                            name: "request_user_input".into(),
                            arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#
                                .into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("gated summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("answer with completion".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            block_call: 3,
            entered: compact_entered.clone(),
            release: compact_release.clone(),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(MockBackgroundBash {
                id: 9,
                label: "job",
                sender: sender.clone(),
            }),
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(None);
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| {
            matches!(status, SessionStatus::WaitingInput(_))
        }),
    )
    .await
    .unwrap();
    handle.compact();
    assert!(handle.goal_command(GoalCommand::Action(action)));
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        compact_entered.notified(),
    )
    .await
    .unwrap();
    sender
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send(AgentEvent::BackgroundCompleted {
            archived_only: false,
            id: 9,
            output: "done".into(),
            label: Some("job".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: Some(0),
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        })
        .unwrap();
    compact_release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), wait_for_log_event(&handle, |event| matches!(event, AgentEvent::AssistantText(text) if text == "answer with completion"))).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)),
    )
    .await
    .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(handle.snapshot().iter().any(|event| matches!(event, AgentEvent::BackgroundCompletionNotice { id: 9, output, .. } if output == "done")));
    assert!(!matches!(handle.goal(), Some(goal) if goal.status == GoalStatus::Active));
    let entries = SessionStore::Jsonl
        .load(temp.path(), session)
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::BackgroundCompletion { id: 9, output, .. } if output == "done")));
    assert!(calls.lock().unwrap().iter().any(|context| context.iter().any(|message| matches!(message,
        Message::User { content, .. } if content.contains("background task 9 completed") && content.contains("done")
    ))));
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn oracle739_notice_during_answer_compact_active_continue_zero_keeps_resume() {
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let compact_entered = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let starts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "oracle739-answer".into(),
                            name: "request_user_input".into(),
                            arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#
                                .into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("oracle739 summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("oracle739 accepted answer".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            block_call: 2,
            entered: compact_entered.clone(),
            release: compact_release.clone(),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(NoticeEmitter {
                sender: sender.clone(),
            }),
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle739-active-notice".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    assert!(handle.continue_goal(None));
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| {
            matches!(status, SessionStatus::WaitingInput(_))
        }),
    )
    .await
    .unwrap();
    handle.compact();
    assert_eq!(
        handle.submit_prompt_with_call_id(
            Some("oracle739-answer".into()),
            "oracle739 precise answer".into(),
        ),
        PromptSubmission::Answered
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        compact_entered.notified(),
    )
    .await
    .unwrap();
    sender
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send(AgentEvent::Notice("oracle739 fresh notice".into()))
        .unwrap();
    assert!(matches!(handle.goal(), Some(goal) if goal.status == GoalStatus::Active));
    assert!(handle.continue_goal(Some(0)));
    compact_release.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_log_event(&handle, |event| {
            matches!(event, AgentEvent::AssistantText(text) if text == "oracle739 accepted answer")
        }),
    )
    .await
    .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)),
    )
    .await
    .unwrap();
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "the accepted answer consumes the Notice; Continue(Some(0)) prevents a later Goal or Background request"
        );
        assert!(calls[2].iter().any(|message| matches!(message,
            Message::Tool { call_id, .. } if call_id == "oracle739-answer"
        )));
        assert!(calls[2].iter().any(|message| matches!(message,
            Message::User { content, .. } if content == "oracle739 fresh notice"
        )));
    }
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "the accepted answer resumes its original turn"
    );
    assert!(matches!(handle.goal(), Some(goal) if goal.status == GoalStatus::Active));
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn oracle718_background_during_answer_compact_pause_keeps_resume() {
    oracle718_background_during_answer_compact_keeps_resume(
        crate::agent::GoalAction::Pause,
        "oracle718-background-pause",
    )
    .await;
}

#[tokio::test]
async fn oracle718_background_during_answer_compact_clear_keeps_resume() {
    oracle718_background_during_answer_compact_keeps_resume(
        crate::agent::GoalAction::Clear,
        "oracle718-background-clear",
    )
    .await;
}

#[tokio::test]
async fn oracle731_resumed_answer_pause_queued_resume_disarms_driver() {
    let temp = tempfile::tempdir().unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let gated = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (AssistantMessage { content: None, tool_calls: vec![ToolCall { id: "input".into(), name: "request_user_input".into(), arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#.into() }], reasoning: None }, Some(Usage { input_tokens: 1, ..Usage::default() })),
                (AssistantMessage { content: Some("first summary".into()), tool_calls: vec![], reasoning: None }, Some(Usage::default())),
                (AssistantMessage { content: None, tool_calls: vec![
                    ToolCall { id: "pause".into(), name: "update_goal".into(), arguments: serde_json::json!({"id":"goal-test","revision":1,"action":"pause"}).to_string() },
                    ToolCall { id: "sibling".into(), name: "read_image".into(), arguments: "{}".into() },
                ], reasoning: None }, Some(Usage::default())),
                (AssistantMessage { content: Some("final answer".into()), tool_calls: vec![], reasoning: None }, Some(Usage::default())),
                (AssistantMessage { content: Some("unexpected auto goal".into()), tool_calls: vec![], reasoning: None }, Some(Usage::default())),
            ].into(),
            block_call: 3,
            entered: gated.clone(),
            release: release.clone(),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(MarkerTool),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle731".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| {
            matches!(status, SessionStatus::WaitingInput(_))
        }),
    )
    .await
    .unwrap();
    handle.compact();
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), gated.notified())
        .await
        .unwrap();
    assert!(handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Resume)));
    release.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_log_event(
            &handle,
            |event| matches!(event, AgentEvent::AssistantText(text) if text == "final answer"),
        ),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "status={:?} events={:?}",
            *status.borrow(),
            handle.snapshot()
        )
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)),
    )
    .await
    .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        calls.lock().unwrap().len(),
        4,
        "no automatic Goal request after final answer"
    );
    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), task.join())
        .await
        .unwrap()
        .unwrap();
}

/// Captures compaction calls and fails one selected call. The optional gate
/// makes an unwanted follow-up provider call observable without consuming it.
struct FailAtCallContextCaptureModel {
    replies: VecDeque<AssistantMessage>,
    fail_call: usize,
    gate_call: usize,
    entered: Arc<Notify>,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    call_count: usize,
    usage: Option<Usage>,
}

#[async_trait]
impl Model for FailAtCallContextCaptureModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.call_count += 1;
        self.calls.lock().unwrap().push(messages.to_vec());
        if self.call_count == self.fail_call {
            anyhow::bail!("compaction provider failed");
        }
        if self.call_count == self.gate_call {
            self.entered.notify_one();
            std::future::pending().await
        }
        Ok((
            self.replies.pop_front().expect("unexpected model call"),
            self.usage.clone(),
        ))
    }
}

#[tokio::test]
async fn oracle120_continue_preserves_accepted_input_resume() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let starts = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (AssistantMessage { content: None, tool_calls: vec![
                    ToolCall { id: "oracle120-input".into(), name: "request_user_input".into(), arguments: r#"{"questions":[{"id":"requested-answer","prompt":"answer?"}]}"#.into() },
                    ToolCall { id: "oracle120-sibling".into(), name: "read_image".into(), arguments: "{}".into() },
                ], reasoning: None }, Some(Usage { input_tokens: 10, ..Usage::default() })),
                (AssistantMessage { content: Some("maintenance summary".into()), tool_calls: vec![], reasoning: None }, Some(Usage::default())),
                (AssistantMessage { content: Some("accepted answer processed".into()), tool_calls: vec![], reasoning: None }, Some(Usage::default())),
            ].into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(MarkerTool),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle120-input-resume".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let runner = runner.with_user_input_allowed();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    wait_for_status(&mut status, |status| {
        matches!(status, SessionStatus::WaitingInput(_))
    })
    .await;
    // The compaction creates maintenance_resume; pause + Continue then run
    // while Resume owns the accepted answer's original tool turn.
    handle.compact();
    assert!(handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Pause)));
    assert!(handle.continue_goal(Some(10)));
    assert_eq!(
        handle.submit_prompt_with_call_id(
            Some("oracle120-input".into()),
            "precise accepted answer".into()
        ),
        PromptSubmission::Answered
    );
    wait_for_log_event(&handle, |event| matches!(event, AgentEvent::AssistantText(text) if text == "accepted answer processed")).await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "compaction then the accepted answer own the only provider calls"
    );
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "the answer resumes its original turn without a fresh Goal turn"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "oracle120-input-resume")
        .await
        .unwrap()
        .entries;
    assert_eq!(tool_entries(&entries).iter().filter(|message| matches!(message,
        Message::Tool { call_id, name, content, is_error: false, synthetic: false, .. }
        if call_id == "oracle120-input" && name == "request_user_input" && content.contains("requested-answer") && content.contains("precise accepted answer")
    )).count(), 1, "the requested call-id receives the accepted answer exactly once");
    assert!(
        tool_entries(&entries)
            .iter()
            .any(|message| matches!(message,
                Message::Tool { call_id, name, is_error: false, synthetic: false, .. }
                if call_id == "oracle120-sibling" && name == "read_image"
            )),
        "the sibling batch completes before maintenance"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle120_inactive_goal_tool_commit_disarms_before_later_resume_sibling() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let starts = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (AssistantMessage { content: None, tool_calls: vec![
                    ToolCall { id: "pause".into(), name: "update_goal".into(), arguments: serde_json::json!({"id":"goal-test","revision":1,"action":"pause"}).to_string() },
                    ToolCall { id: "resume".into(), name: "update_goal".into(), arguments: serde_json::json!({"id":"goal-test","revision":2,"action":"resume"}).to_string() },
                    ToolCall { id: "sibling".into(), name: "read_image".into(), arguments: "{}".into() },
                ], reasoning: None }, Some(Usage::default())),
                (AssistantMessage { content: Some("siblings completed".into()), tool_calls: vec![], reasoning: None }, Some(Usage::default())),
                (AssistantMessage { content: Some("unexpected automatic goal".into()), tool_calls: vec![], reasoning: None }, Some(Usage::default())),
            ].into(), calls: calls.clone(),
        }),
        vec![Box::new(MarkerTool), Box::new(TurnStartMarkerTool(starts.clone())), Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle120-tool-inactive".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(None);
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "siblings completed"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "resume alone does not re-arm a driver disarmed by the successful pause commit"
    );
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "the later resume and sibling stay in the original turn"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "oracle120-tool-inactive")
        .await
        .unwrap()
        .entries;
    assert!(tool_entries(&entries).iter().any(|message| matches!(message, Message::Tool { call_id, name, is_error: false, synthetic: false, .. } if call_id == "sibling" && name == "read_image")));
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle120_goal_compaction_error_disarms_automatic_follow_up() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(Notify::new());
    let mut agent = Agent::new(
        Box::new(FailAtCallContextCaptureModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "compact".into(),
                        name: "request_compaction".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("unexpected charged goal".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            fail_call: 2,
            gate_call: 3,
            entered: entered.clone(),
            calls: calls.clone(),
            call_count: 0,
            usage: Some(Usage::default()),
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle120-compaction-error".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(None);
    wait_for_log_event(&handle, |event| matches!(event, AgentEvent::Error(text) if text.contains("compaction provider failed"))).await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "a failed charged compaction must not issue another automatic Goal request"
    );
    assert!(handle.snapshot().iter().any(
        |event| matches!(event, AgentEvent::Error(text) if text.contains("compaction error"))
    ));
    let entries = SessionStore::Jsonl
        .load(temp.path(), "oracle120-compaction-error")
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Error { text } if text.contains("compaction provider failed"))));
    drop(handle);
    task.join().await.unwrap();
}

/// Fails every provider call: a regression that issues another automatic
/// Goal call after a failed owned manual compaction fails immediately.
struct FailEveryCallModel {
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
}

#[async_trait]
impl Model for FailEveryCallModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(messages.to_vec());
        anyhow::bail!("compaction provider failed")
    }
}

/// A manual compaction owned by an armed Goal continuation belongs to that
/// continuation for EVERY budget unit (1r, unlimited, token): only the token
/// budget is charged, but a compaction failure must stop all of them so no
/// automatic Goal request follows.
#[tokio::test]
async fn manual_compaction_failure_stops_turns_and_unlimited_goal_continuation() {
    async fn run_case(budget: crate::agent::GoalContinuationBudget, session: &str) {
        let temp = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut agent = Agent::new(
            Box::new(FailEveryCallModel {
                calls: calls.clone(),
            }),
            vec![Box::new(KeepAliveTool { sender: None })],
        );
        history_for_compaction(&mut agent);
        let (runner, handle) = SessionRunner::new_with_bootstrap(
            agent,
            SessionStore::Jsonl,
            temp.path().into(),
            session.into(),
            IdlePolicy::WaitForInput,
            SessionBootstrap {
                recovery_tasks: vec![],
                legacy: false,
                initial_entries: vec![test_goal_entry()],
            },
        )
        .await
        .unwrap();
        handle.continue_goal(budget);
        handle.compact();
        let task = runner.start(None);
        wait_for_log_event(&handle, |event| {
            matches!(event,
                AgentEvent::Error(text)
                    if text.contains("compaction error")
                        && text.contains("compaction provider failed"))
        })
        .await;
        wait_for_status(&mut handle.status(), |status| {
            matches!(status, SessionStatus::Idle)
        })
        .await;
        let stopped = wait_for_continuation(&handle, |c| {
            c.state == crate::agent::GoalContinuationState::Stopped
        })
        .await;
        assert_eq!(stopped.reason.as_deref(), Some("compaction failed"));
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "only the failed manual compaction request; a stopped continuation must not auto-call"
        );
        let entries = SessionStore::Jsonl
            .load(temp.path(), session)
            .await
            .unwrap()
            .entries;
        let fact = entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                SessionEntry::GoalContinuation { continuation } => Some(continuation.clone()),
                _ => None,
            })
            .expect("the stop must persist a continuation fact");
        assert_eq!(fact.state, crate::agent::GoalContinuationState::Stopped);
        assert_eq!(fact.reason.as_deref(), Some("compaction failed"));
        drop(handle);
        task.join().await.unwrap();
    }

    run_case(
        crate::agent::GoalContinuationBudget::Turns(1),
        "goal-manual-compact-fail-1r",
    )
    .await;
    run_case(
        crate::agent::GoalContinuationBudget::Unlimited,
        "goal-manual-compact-fail-unlimited",
    )
    .await;
}

/// Replacing an existing 2r Goal budget with 10r while its tool turn is in
/// flight must leave the original turn resumable when the replacement fact
/// cannot be persisted: the failure reports an error, the old budget/balance,
/// the scheduled Goal trigger and `maintenance_resume` all stay, and the
/// resumed request continues the SAME turn without enabling the 10r budget.
#[tokio::test]
async fn goal_arm_replace_persist_failure_preserves_goal_tool_turn_and_budget() {
    let temp = tempfile::tempdir().unwrap();
    let session = "goal-arm-persist-fail-turn";
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let resumed_entered = Arc::new(Notify::new());
    let release_resumed = Arc::new(Notify::new());
    let starts = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "tool".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("resumed original goal turn".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    AssistantMessage {
                        content: Some("last allowed goal turn".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            block_call: 2,
            entered: resumed_entered.clone(),
            release: release_resumed.clone(),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(BlockingMarkerTool {
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (mut runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    // An existing 2r budget with its first automatic Goal turn scheduled.
    runner.goal_continuation_armed = true;
    runner.goal_continuation_unit = Some(crate::agent::GoalContinuationUnit::Turns);
    runner.goal_continuation_total = Some(2);
    runner.goal_continuation_remaining = Some(2);
    runner.goal_continuation_reason = None;
    runner.armed_trigger = Some(RunnerTrigger::Goal);
    // Deterministic write failure for the replacement arm only: right before
    // its persistence the session file is swapped for a directory, so the
    // JSONL append fails (the earlier tool result already committed).
    let path = temp
        .path()
        .join(".e-agent/sessions")
        .join(format!("{session}.jsonl"));
    let backup = temp
        .path()
        .join(".e-agent/sessions")
        .join(format!("{session}.jsonl.backup"));
    let hook_path = path.clone();
    let hook_backup = backup.clone();
    runner.before_goal_continuation_persist = Some(Box::new(move || {
        std::fs::rename(&hook_path, &hook_backup).unwrap();
        std::fs::create_dir(&hook_path).unwrap();
    }));
    let task = runner.start(None);

    wait_for_notify(&tool_entered, "goal tool entry").await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "the existing 2r Goal tool turn started once"
    );
    handle.continue_goal(crate::agent::GoalContinuationBudget::Turns(10));
    release_tool.notify_one();

    wait_for_log_event(&handle, |event| {
        matches!(event,
            AgentEvent::Error(text)
                if text.contains("goal continuation not armed: cannot persist its state"))
    })
    .await;
    // The original turn's maintenance_resume must survive the failed arm:
    // the very next provider request continues that same turn.
    wait_for_notify(&resumed_entered, "resumed original Goal turn provider call").await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "the resumed request continues the same turn (no start_turn reset)"
    );
    let preserved = handle.goal_continuation();
    assert_eq!(preserved.state, crate::agent::GoalContinuationState::Armed);
    assert_eq!(
        preserved.unit,
        Some(crate::agent::GoalContinuationUnit::Turns)
    );
    assert_eq!(preserved.total, Some(2), "the old 2r budget stays");
    assert_eq!(preserved.remaining, Some(1), "the counted turn stays spent");
    assert!(preserved.reason.is_none());
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "the resumed request was issued after the failed replacement"
    );

    // Restore writability and release the resumed request: the original 2r
    // budget finishes this same turn plus one fresh final turn, then stops.
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&backup, &path).unwrap();
    release_resumed.notify_one();
    wait_for_log_event(&handle, |event| {
        matches!(event, AgentEvent::AssistantText(text) if text == "last allowed goal turn")
    })
    .await;
    let stopped = wait_for_continuation(&handle, |c| {
        c.state == crate::agent::GoalContinuationState::Stopped
    })
    .await;
    assert_eq!(
        stopped.unit,
        Some(crate::agent::GoalContinuationUnit::Turns)
    );
    assert_eq!(stopped.total, Some(2));
    assert_eq!(stopped.remaining, Some(0));
    assert_eq!(stopped.reason.as_deref(), Some("turn limit reached"));
    assert_eq!(
        starts.load(Ordering::SeqCst),
        2,
        "resume kept the turn; only the final Goal turn starts fresh"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "tool turn, resumed same turn, last allowed turn (no extra 10r calls)"
    );
    let live = handle.snapshot();
    assert!(live.iter().any(|event| matches!(
        event,
        AgentEvent::GoalContinuation { continuation }
            if continuation.remaining == Some(1) && continuation.total == Some(2)
    )));
    assert!(
        !live.iter().any(|event| matches!(
            event,
            AgentEvent::GoalContinuation { continuation } if continuation.total == Some(10)
        )),
        "the failed 10r budget never becomes visible"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), session)
        .await
        .unwrap()
        .entries;
    assert!(
        !entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::GoalContinuation { continuation } if continuation.total == Some(10)
        )),
        "a failed persist writes nothing"
    );
    drop(handle);
    task.join().await.unwrap();
}

/// A failed FIRST arm (no prior permission/budget) reports an error and
/// grants nothing: no armed permission, no scheduled trigger, no automatic
/// call, and no GoalContinuation state event.
#[tokio::test]
async fn goal_arm_persist_failure_without_prior_permission_grants_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let session = "goal-arm-persist-fail-first";
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.restore_history(vec![test_goal_entry()]);
    // Pre-create a DIRECTORY at the session path: every append fails.
    let sessions_dir = temp.path().join(".e-agent/sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::create_dir_all(sessions_dir.join(format!("{session}.jsonl"))).unwrap();
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(None);
    handle.continue_goal(crate::agent::GoalContinuationBudget::Turns(10));
    wait_for_log_event(&handle, |event| {
        matches!(event,
            AgentEvent::Error(text)
                if text.contains("goal continuation not armed: cannot persist its state"))
    })
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        calls.lock().unwrap().is_empty(),
        "a failed first arm must not authorize an automatic Goal call"
    );
    let continuation = handle.goal_continuation();
    assert!(
        continuation.is_off(),
        "no budget, permission or reason was installed: {continuation:?}"
    );
    assert!(
        !handle
            .snapshot()
            .iter()
            .any(|event| matches!(event, AgentEvent::GoalContinuation { .. })),
        "a failed first arm emits no continuation state"
    );
    assert_eq!(
        handle.goal().unwrap().revision,
        1,
        "the goal itself is untouched"
    );
    drop(handle);
    task.join().await.unwrap();
}

/// Queues FIFO work while its first provider call completes, so an automatic
/// compaction failure can be checked without racing frontend admission.
struct QueueWorkModel {
    replies: VecDeque<(AssistantMessage, Option<Usage>)>,
    commands: Arc<Mutex<Option<mpsc::UnboundedSender<SessionCommand>>>>,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    call_count: usize,
}

#[async_trait]
impl Model for QueueWorkModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.call_count += 1;
        self.calls.lock().unwrap().push(messages.to_vec());
        if self.call_count == 1 {
            let commands = self.commands.lock().unwrap().take().unwrap();
            commands.send(SessionCommand::Compact).unwrap();
            commands
                .send(SessionCommand::Prompt("preserved human work".into()))
                .unwrap();
        }
        Ok(self.replies.pop_front().expect("unexpected model call"))
    }
}

#[tokio::test]
async fn oracle481_auto_compaction_failure_commits_siblings_without_follow_up() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(FailAtCallContextCaptureModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![
                        ToolCall {
                            id: "requested".into(),
                            name: "request_compaction".into(),
                            arguments: "{}".into(),
                        },
                        ToolCall {
                            id: "sibling".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        },
                    ],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("unexpected automatic goal".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            fail_call: 2,
            gate_call: 3,
            entered: Arc::new(Notify::new()),
            calls: calls.clone(),
            call_count: 0,
            usage: Some(Usage {
                input_tokens: 80,
                ..Usage::default()
            }),
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(MarkerTool),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    agent.set_context_window(100);
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle481-auto-failure".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(None);
    wait_for_log_event(&handle, |event| matches!(event, AgentEvent::Error(text) if text.contains("compaction provider failed"))).await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "failed automatic compaction must not reach another automatic provider call"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "oracle481-auto-failure")
        .await
        .unwrap()
        .entries;
    assert!(
        tool_entries(&entries)
            .iter()
            .any(|message| matches!(message,
                Message::Tool { call_id, name, content, is_error: false, synthetic: false, .. }
                if call_id == "requested" && name == "request_compaction" && content.contains("suppressed")
            ))
    );
    assert!(
        tool_entries(&entries)
            .iter()
            .any(|message| matches!(message,
                Message::Tool { call_id, name, is_error: false, synthetic: false, .. }
                if call_id == "sibling" && name == "read_image"
            )),
        "normal siblings still commit"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle481_auto_nothing_to_compact_preserves_queued_manual_and_human_work() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let commands = Arc::new(Mutex::new(None));
    let mut agent = Agent::new(
        Box::new(QueueWorkModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "sibling".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 80,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("preserved human completed".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            commands: commands.clone(),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(MarkerTool),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    agent.set_context_window(100);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle481-nothing-queued".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    *commands.lock().unwrap() = Some(handle.commands.clone());
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(None);
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::Error(text) if text.contains("nothing to compact")),
    )
    .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_log_event(&handle, |event| matches!(event, AgentEvent::AssistantText(text) if text == "preserved human completed")),
    )
    .await
    .unwrap_or_else(|_| panic!("status={:?} events={:?}", *status.borrow(), handle.snapshot()));
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "automatic failure stops while queued manual failure and human work run FIFO"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "oracle481-nothing-queued")
        .await
        .unwrap()
        .entries;
    assert!(
        tool_entries(&entries)
            .iter()
            .any(|message| matches!(message,
                Message::Tool { call_id, name, is_error: false, synthetic: false, .. }
                if call_id == "sibling" && name == "read_image"
            ))
    );
    assert!(entries.iter().any(|entry| matches!(entry,
        SessionEntry::Message { message: Message::User { content, .. } } if content == "preserved human work"
    )));
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn agent_message_is_a_durable_notice_not_a_human_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::from([(
                AssistantMessage {
                    content: Some("seen".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "message".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(None);
    handle
        .send_agent_message("sub-child".into(), "progress".into())
        .unwrap();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "seen"),
    )
    .await;
    let events = handle.snapshot();
    assert!(!events.iter().any(|event| matches!(
        event,
        AgentEvent::UserPrompt { .. } | AgentEvent::PromptQueued(_) | AgentEvent::PromptConsumed
    )));
    assert!(calls.lock().unwrap()[0].iter().any(|message| matches!(message, Message::User { content, .. } if content == "[agent message from sub-child]\nprogress")));
    let entries = SessionStore::Jsonl
        .load(temp.path(), "message")
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Notice { text } if text == "[agent message from sub-child]\nprogress")));
    assert!(!entries.iter().any(|entry| matches!(entry, SessionEntry::Message { message: Message::User { content, .. } } if content == "progress")));
    drop(handle);
    task.join().await.unwrap();
}

#[test]
fn agent_message_admission_rejects_closed_runner() {
    let (handle, _emitter, receiver) = session_test_channel();
    drop(receiver);
    assert_eq!(
        handle.send_agent_message("child".into(), "hello".into()),
        Err("target session is no longer live".into())
    );
}

#[tokio::test]
async fn agent_message_and_compaction_while_waiting_input_preserve_answer_turn() {
    let temp = tempfile::tempdir().unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "input".into(),
                            name: "request_user_input".into(),
                            arguments: r#"{"questions":[{"id":"answer","prompt":"answer?"}]}"#
                                .into(),
                        }],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("answered".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "message-wait".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let task = runner.start(Some("start".into()));
    let mut status = handle.status();
    wait_for_status(&mut status, |status| {
        matches!(status, SessionStatus::WaitingInput(_))
    })
    .await;
    handle
        .send_agent_message("child".into(), "progress".into())
        .unwrap();
    handle.compact();
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("input".into()), "yes".into()),
        PromptSubmission::Answered
    );
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "answered"),
    )
    .await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "maintenance must resume the existing tool turn"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "message does not create an extra request"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "message-wait")
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Notice { text } if text.contains("[agent message from child]"))));
    assert!(
        entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. }))
    );
    drop(handle);
    task.join().await.unwrap();
}

struct BlockingTurnStartTool {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    starts: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for BlockingTurnStartTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_image".into(),
            description: "test".into(),
            parameters: serde_json::json!({}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolOutput::text("done"))
    }
    fn on_turn_start(&mut self) {
        self.starts.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn agent_message_during_active_tool_resumes_without_new_turn() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let starts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "block".into(),
                            name: "read_image".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("resumed".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(BlockingTurnStartTool {
                entered: entered.clone(),
                release: release.clone(),
                starts: starts.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "active-message".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("start".into()));
    entered.notified().await;
    handle
        .send_agent_message("child".into(), "progress".into())
        .unwrap();
    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "resumed"),
    )
    .await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "message maintenance resumes the same turn"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "message contributes context without an extra request"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn agent_message_racing_finalization_is_committed_once() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, _, _) = controlled(vec![Ok("first".into()), Ok("reaction".into())], false);
    let (mut runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "message-finalize".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let racing = handle.clone();
    runner.before_finalize = Some(Box::new(move || {
        racing
            .send_agent_message("child".into(), "last".into())
            .unwrap();
    }));
    let task = runner.start(Some("start".into()));
    let finished = wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Finished(_))
    })
    .await;
    assert!(
        matches!(finished, SessionStatus::Finished(SessionResult::Completed(Some(ref text))) if text == "reaction")
    );
    assert_eq!(
        handle.send_agent_message("child".into(), "after-finish".into()),
        Err("target session is no longer live".into())
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "message-finalize")
        .await
        .unwrap()
        .entries;
    assert_eq!(entries.iter().filter(|entry| matches!(entry, SessionEntry::Notice { text } if text == "[agent message from child]\nlast")).count(), 1);
    assert!(!handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::UserPrompt { text, .. } if text == "last"
    )));
    task.join().await.unwrap();
}

#[tokio::test]
async fn replayed_agent_message_notice_does_not_wake_a_turn() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent.apply_entry(SessionEntry::Notice {
        text: "[agent message from child]\nold".into(),
    });
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "message-replay".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(None);
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    task.join().await.unwrap();
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn agent_message_handoff_preserves_accepted_compaction_after_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "request".into(),
                                name: "request_compaction".into(),
                                arguments: "{}".into(),
                            },
                            ToolCall {
                                id: "sibling".into(),
                                name: "read_image".into(),
                                arguments: "{}".into(),
                            },
                        ],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("message handled".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(BlockingMarkerTool {
                entered: entered.clone(),
                release: release.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "message-request-compaction".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("start".into()));
    entered.notified().await;
    handle
        .send_agent_message("child".into(), "progress".into())
        .unwrap();
    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "message handled"),
    )
    .await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "message-request-compaction")
        .await
        .unwrap()
        .entries;
    assert!(
        entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. }))
    );
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Notice { text } if text == "[agent message from child]\nprogress")));
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "one sibling batch, compaction, then one message reaction"
    );
    assert!(calls.lock().unwrap()[2].iter().any(|message| matches!(message, Message::User { content, .. } if content == "[agent message from child]\nprogress")));
    drop(handle);
    task.join().await.unwrap();
}

async fn agent_message_continue_handoff_preserves_compaction(message_first: bool) {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "request".into(),
                                name: "request_compaction".into(),
                                arguments: "{}".into(),
                            },
                            ToolCall {
                                id: "sibling".into(),
                                name: "read_image".into(),
                                arguments: "{}".into(),
                            },
                        ],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
                (
                    AssistantMessage {
                        content: Some("message handled".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    None,
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(BlockingMarkerTool {
                entered: entered.clone(),
                release: release.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "message-continue-compaction".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("start".into()));
    entered.notified().await;
    if message_first {
        handle
            .send_agent_message("child".into(), "progress".into())
            .unwrap();
        handle.continue_goal(Some(0));
    } else {
        handle.continue_goal(Some(0));
        handle
            .send_agent_message("child".into(), "progress".into())
            .unwrap();
    }
    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "message handled"),
    )
    .await;
    let entries = SessionStore::Jsonl
        .load(temp.path(), "message-continue-compaction")
        .await
        .unwrap()
        .entries;
    assert!(
        entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. }))
    );
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Notice { text } if text == "[agent message from child]\nprogress")));
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "Continue must not add a second message reaction"
    );
    assert!(calls.lock().unwrap()[2].iter().any(|message| matches!(message, Message::User { content, .. } if content == "[agent message from child]\nprogress")));
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn agent_message_then_continue_handoff_preserves_compaction() {
    agent_message_continue_handoff_preserves_compaction(true).await;
}

#[tokio::test]
async fn continue_then_agent_message_handoff_preserves_compaction() {
    agent_message_continue_handoff_preserves_compaction(false).await;
}

#[tokio::test]
async fn cancelled_blocked_round_keeps_accepted_agent_message_for_normal_reaction() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, _) = recovering_agent(
        vec![
            Ok(AssistantMessage {
                content: Some("interrupted".into()),
                tool_calls: vec![],
                reasoning: None,
            }),
            Ok(AssistantMessage {
                content: Some("message reaction".into()),
                tool_calls: vec![],
                reasoning: None,
            }),
        ],
        true,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "cancel-message".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("start".into()));
    entered.notified().await;
    handle
        .send_agent_message("child".into(), "progress".into())
        .unwrap();
    handle.cancel();
    let mut status = handle.status();
    let finished = wait_for_status(&mut status, |status| {
        matches!(status, SessionStatus::Finished(_))
    })
    .await;
    assert!(
        matches!(finished, SessionStatus::Finished(SessionResult::Completed(Some(ref text))) if text == "message reaction")
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "cancel-message")
        .await
        .unwrap()
        .entries;
    assert!(entries.iter().any(|entry| matches!(entry, SessionEntry::Notice { text } if text == "[agent message from child]\nprogress")));
    task.join().await.unwrap();
}

#[tokio::test]
async fn terminal_provider_failure_flushes_pending_message_and_prompt_without_request() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, entered, release) =
        recovering_agent(vec![Err(anyhow::anyhow!("provider failed"))], true);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "failure-message-flush".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("start".into()));
    entered.notified().await;
    handle
        .send_agent_message("child".into(), "progress".into())
        .unwrap();
    handle.prompt("queued prompt");
    release.notify_one();
    let mut status = handle.status();
    let finished = wait_for_status(&mut status, |status| {
        matches!(status, SessionStatus::Finished(_))
    })
    .await;
    assert!(
        matches!(finished, SessionStatus::Finished(SessionResult::Failed(ref text)) if text.contains("provider failed"))
    );
    assert_eq!(
        handle.send_agent_message("child".into(), "after-finish".into()),
        Err("target session is no longer live".into())
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "failure-message-flush")
        .await
        .unwrap()
        .entries;
    let notice = entries
        .iter()
        .position(|entry| matches!(entry, SessionEntry::Notice { text } if text == "[agent message from child]\nprogress"))
        .expect("accepted agent message is flushed as a Notice");
    let prompt = entries
        .iter()
        .position(|entry| matches!(entry, SessionEntry::Message { message: Message::User { content, .. } } if content == "queued prompt"))
        .expect("accepted prompt is flushed");
    assert!(
        notice < prompt,
        "terminal flush preserves accepted FIFO order"
    );
    task.join().await.unwrap();
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Goal continuation × this session's own background work
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
//
// A FRESH automatic Goal turn is admitted only while this session has no own
// non-detached work outstanding: `bash`/`pwsh` tasks (the pre-existing
// `Agent::running_background` gate) and live `delegate`/btw children (the
// runner's Goal-only outstanding-child set). Same-turn maintenance resumes,
// ordinary turns, human input and `FinishWhenIdle` are deliberately NOT gated
// by the child set. Every admitted fresh turn consumes exactly one durable
// model-facing notice.

/// Prefix of the durable per-turn notice (the exact wording lives in
/// `runner.rs`; tests pin the model-facing contract).
const GOAL_TURN_NOTICE_PREFIX: &str = "[goal continuation]";

async fn goal_notice_history(root: &std::path::Path, session: &str) -> Vec<String> {
    SessionStore::Jsonl
        .load(root, session)
        .await
        .unwrap()
        .entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Notice { text } if text.starts_with(GOAL_TURN_NOTICE_PREFIX) => {
                Some(text.clone())
            }
            _ => None,
        })
        .collect()
}

/// Goal notices this runner has fanned out (live log / late attach).
fn goal_notices(handle: &SessionHandle) -> Vec<String> {
    handle
        .snapshot()
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Notice(text) if text.starts_with(GOAL_TURN_NOTICE_PREFIX) => {
                Some(text.clone())
            }
            _ => None,
        })
        .collect()
}

/// Goal notices carried by one captured provider request context.
fn notices_in_request(messages: &[Message]) -> usize {
    messages
        .iter()
        .filter(|message| {
            matches!(message, Message::User { content, .. }
                if content.starts_with(GOAL_TURN_NOTICE_PREFIX))
        })
        .count()
}

/// Flips to `true` once `calls` reaches `expected` entries. `timeout` wraps
/// this in negative assertions, so no test needs a fixed sleep to prove
/// "still no call".
async fn calls_reached(calls: &Mutex<Vec<Vec<Message>>>, expected: usize) {
    while calls.lock().unwrap().len() < expected {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// `calls_reached` as a proof obligation: fails after a generous upper bound
/// (never the expected wait) instead of hanging the suite.
async fn wait_for_calls(calls: &Mutex<Vec<Vec<Message>>>, expected: usize) {
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        calls_reached(calls, expected),
    )
    .await
    .inspect_err(|_| {
        eprintln!(
            "provider calls seen: {} (wanted {expected})",
            calls.lock().unwrap().len()
        );
    })
    .expect("timed out waiting for provider calls");
}

/// Bash facade that starts an owned non-detached background task, then blocks
/// until released: a test can queue FIFO maintenance while the owning turn is
/// still inside its tool batch.
struct BlockingBackgroundBash {
    id: u64,
    label: &'static str,
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Tool for BlockingBackgroundBash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolOutput::text(format!(
            "started background task {}: {}",
            self.id, self.label
        )))
    }
    fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
}

fn owned_background_completed(id: u64, output: &str, label: &str) -> AgentEvent {
    AgentEvent::BackgroundCompleted {
        archived_only: false,
        id,
        output: output.into(),
        label: Some(label.into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    }
}

#[tokio::test]
async fn goal_continue_own_background_with_fifo_compaction_resumes_before_completion() {
    // The fresh Goal turn starts its OWN non-detached background bash and a
    // manual compaction arrives while that tool batch runs (FIFO maintenance
    // inside the same turn). Owned work suspends only FRESH automatic turns:
    // the interrupted same-turn work still issues its provider call BEFORE
    // the completion, the durable notice belongs to the fresh turn alone, and
    // only the durably committed completion admits the next automatic turn.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool_entered = Arc::new(Notify::new());
    let release_tool = Arc::new(Notify::new());
    let fresh_goal = Arc::new(Notify::new());
    let sender = Arc::new(Mutex::new(None));
    let starts = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent::new(
        Box::new(BlockingContextCaptureModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![background_bash_call("own job", false)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("maintenance summary".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("resumed same-turn goal work".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("completion reaction".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("fresh automatic goal".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            block_call: 5,
            entered: fresh_goal.clone(),
            release: Arc::new(Notify::new()),
            dropped: None,
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(BlockingBackgroundBash {
                id: 61,
                label: "own job",
                sender: sender.clone(),
                entered: tool_entered.clone(),
                release: release_tool.clone(),
            }),
            Box::new(TurnStartMarkerTool(starts.clone())),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-own-bg-fifo-compact".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(None);
    wait_for_notify(&tool_entered, "own background bash tool").await;
    handle.compact();
    release_tool.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::Display(text) if text == "compacted: maintenance summary"),
    )
    .await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), calls_reached(&calls, 3))
            .await
            .is_ok(),
        "the interrupted same-turn work must resume before its own background task completes"
    );
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "the maintenance resume continues the interrupted Goal turn (no fresh turn), \
         instead of suspending it until the owned task completes"
    );
    assert_eq!(
        goal_notices(&handle).len(),
        1,
        "one notice for the fresh turn; the resume repeats nothing"
    );
    {
        let calls = calls.lock().unwrap();
        assert_eq!(notices_in_request(&calls[0]), 1, "the fresh turn's request");
        assert_eq!(
            notices_in_request(&calls[2]),
            1,
            "the resumed same-turn request carries it once, not twice"
        );
    }
    // The owned task is still running: no NEW automatic Goal turn may start.
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(300),
            calls_reached(&calls, 4)
        )
        .await
        .is_err(),
        "a running owned background task must suspend the next automatic Goal turn"
    );
    sender
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send(owned_background_completed(61, "own job done", "own job"))
        .unwrap();
    wait_for_calls(&calls, 5).await;
    {
        let calls = calls.lock().unwrap();
        assert!(
            calls[3].iter().any(|message| matches!(
                message,
                Message::User { content, .. }
                    if content.contains("[background task 61 completed") && content.contains("own job done")
            )),
            "the completion's ordinary reaction carries the durable completion"
        );
        assert_eq!(
            notices_in_request(&calls[3]),
            1,
            "the reaction adds no notice"
        );
        assert_eq!(
            notices_in_request(&calls[4]),
            2,
            "the remounted automatic turn carries its own second notice"
        );
    }
    assert_eq!(
        goal_notice_history(temp.path(), "goal-own-bg-fifo-compact")
            .await
            .len(),
        2,
        "each fresh automatic turn persists exactly one notice"
    );
    handle.cancel();
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continue_own_delegate_suspends_fresh_goal_until_completion_commits() {
    // A live `delegate` child is this session's own non-detached work: while
    // it runs no FRESH automatic Goal turn may start (however often the driver
    // is re-armed), human input still works, and only the child's durably
    // committed completion admits the next automatic turn.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fresh_goal = Arc::new(Notify::new());
    let (handle, task, background) = parent_with_delegate_child(
        temp.path(),
        DelegateParent {
            session: "goal-own-delegate".into(),
            policy: IdlePolicy::WaitForInput,
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![delegate_call(temp.path(), "audit the workspace")],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("goal turn one".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("human answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("delegate completion reaction".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("fresh automatic goal".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("another automatic goal".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            block_call: 6,
            initial_prompt: None,
            arm_goal: true,
        },
        fresh_goal.clone(),
        calls.clone(),
    )
    .await;
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "goal turn one"),
    )
    .await;
    for _ in 0..2 {
        handle.continue_goal(None);
    }
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(300),
            calls_reached(&calls, 3)
        )
        .await
        .is_err(),
        "a live delegate child must suspend fresh automatic Goal turns, even after repeated Continue"
    );
    assert_eq!(calls.lock().unwrap().len(), 2, "only the Goal turn ran");
    assert_eq!(goal_notices(&handle).len(), 1, "one notice for that turn");
    handle.prompt("human question");
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "human answer"),
    )
    .await;
    assert_eq!(calls.lock().unwrap().len(), 3, "human input is not gated");
    // Deliver the child's cancellation + completion through the real registry.
    let live = background.running();
    assert_eq!(live.len(), 1, "exactly one delegated child: {live:?}");
    let child_id = live[0].id;
    background.cancel_with_source(child_id, crate::agent::CancellationSource::System);
    wait_for_calls(&calls, 5).await;
    {
        let calls = calls.lock().unwrap();
        assert!(
            calls[3].iter().any(|message| matches!(
                message,
                Message::User { content, .. }
                    if content.contains("subagent session:") && content.contains("cancelled")
            )),
            "the completion's ordinary reaction carries the durable completion"
        );
        assert_eq!(
            notices_in_request(&calls[3]),
            1,
            "the reaction adds no notice"
        );
        assert_eq!(
            notices_in_request(&calls[4]),
            2,
            "the next fresh automatic Goal turn carries its own notice"
        );
    }
    wait_for_notify(&fresh_goal, "blocked automatic goal call").await;
    assert_eq!(
        calls.lock().unwrap().len(),
        6,
        "the driver keeps mounting fresh automatic turns after the completion"
    );
    assert_eq!(
        goal_notices(&handle).len(),
        3,
        "one notice per fresh automatic turn, no duplicates"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "goal-own-delegate")
        .await
        .unwrap()
        .entries;
    let completion = entries
        .iter()
        .position(|entry| matches!(entry, SessionEntry::BackgroundCompletion { id, .. } if *id == child_id))
        .expect("the child completion is durable");
    let notices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry {
            SessionEntry::Notice { text } if text.starts_with(GOAL_TURN_NOTICE_PREFIX) => {
                Some(index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        notices.len(),
        3,
        "three fresh automatic turns, three notices"
    );
    assert!(
        notices[0] < completion && completion < notices[1],
        "the suspended attempt wrote no notice after the completion: notices={notices:?} completion={completion}"
    );
    handle.cancel();
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    task.join().await.unwrap();
}

/// Provider that accepts connections and never answers: a delegated child
/// blocks in its first model call until its task is cancelled.
async fn hanging_child_provider() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    format!("http://{address}")
}

fn delegate_call(workspace: &std::path::Path, task: &str) -> ToolCall {
    ToolCall {
        id: "delegate-1".into(),
        name: "delegate".into(),
        arguments: serde_json::json!({"task": task, "workspace": workspace.to_str().unwrap()})
            .to_string(),
    }
}

/// Fixture for `parent_with_delegate_child`.
struct DelegateParent {
    session: String,
    policy: IdlePolicy,
    replies: Vec<AssistantMessage>,
    block_call: usize,
    initial_prompt: Option<String>,
    /// Arm the Goal driver before the first turn closes (required for
    /// `FinishWhenIdle`, which finalizes an idle session).
    arm_goal: bool,
}

/// Parent runner holding a REAL `delegate` tool (real spawn, shared task
/// registry, `on_id` registration, completion delivery) whose child hangs in
/// its first provider call, so the test controls when the completion reaches
/// the parent.
async fn parent_with_delegate_child(
    root: &std::path::Path,
    fixture: DelegateParent,
    entered: Arc<Notify>,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
) -> (SessionHandle, SessionTask, crate::tools::BackgroundTasks) {
    let DelegateParent {
        session,
        policy,
        replies,
        block_call,
        initial_prompt,
        arm_goal,
    } = fixture;
    let workspace = crate::workspace::Workspace::new(root).unwrap();
    let (_, background) =
        crate::tools::builtins(workspace.clone(), SandboxPolicy::fixed(None), false, None);
    let child_model = crate::model::ConfiguredModel::chat(
        crate::model::OpenAiModel::new(
            hanging_child_provider().await,
            "test-key".into(),
            "child-model".into(),
            None,
        )
        .unwrap(),
    );
    let delegate = crate::delegate::Delegate::new(child_model, workspace, background.clone())
        .with_persist_store(crate::config::SessionBackend::Jsonl)
        .persist_sessions(root.join("subagents"));
    let agent = Agent::new(
        Box::new(BlockingContextCaptureModel {
            replies: replies.into(),
            block_call,
            entered,
            release: Arc::new(Notify::new()),
            dropped: None,
            calls,
            call_count: 0,
        }),
        vec![Box::new(delegate) as Box<dyn Tool>],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        root.into(),
        session,
        policy,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    if arm_goal {
        // Arm before the first turn closes: FinishWhenIdle finalizes an idle
        // session, so the driver must already be queued when it does.
        handle.continue_goal(None);
    }
    let task = runner.start(initial_prompt);
    (handle, task, background)
}

#[tokio::test]
async fn goal_notice_append_race_cancel_before_provider_never_starts_a_call() {
    // A Cancel admitted while the fresh turn's notice is being appended stops
    // the turn before its provider request; the committed notice stays as
    // durable audit. A later, explicitly re-armed turn then REUSES that unseen
    // notice instead of writing a duplicate (its cap is spent on that one
    // call, so no further automatic turn follows).
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("goal after reuse".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                Some(Usage {
                    input_tokens: 5,
                    output_tokens: 5,
                    ..Usage::default()
                }),
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (mut runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-notice-race-cancel".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    // The hook owns the only extra handle clone; the runner consumes the hook
    // right after the notice commit.
    let cancel_handle = handle.clone();
    runner.before_goal_notice_drain = Some(Box::new(move || cancel_handle.cancel()));
    let task = runner.start(None);
    handle.continue_goal(None);
    // The notice commit is the deterministic marker that the race hook ran.
    wait_for_log_event(&handle, |event| {
        matches!(event, AgentEvent::Notice(text) if text.starts_with(GOAL_TURN_NOTICE_PREFIX))
    })
    .await;
    // The Cancel is consumed at the admission revalidation: the turn stops
    // without a provider request, while its committed notice stays durable.
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::Display(text) if text == "turn cancelled"),
    )
    .await;
    assert!(
        calls.lock().unwrap().is_empty(),
        "no automatic call after the Cancel"
    );
    assert_eq!(
        goal_notices(&handle).len(),
        1,
        "the committed notice stays as durable audit"
    );
    // A later, explicitly armed turn consumes that same notice exactly once.
    handle.continue_goal(Some(5));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "goal after reuse"),
    )
    .await;
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "only the re-armed Goal turn ran"
    );
    assert_eq!(
        notices_in_request(&calls.lock().unwrap()[0]),
        1,
        "the re-armed turn carries the previously unseen notice exactly once"
    );
    assert_eq!(
        goal_notice_history(temp.path(), "goal-notice-race-cancel")
            .await
            .len(),
        1,
        "the abandoned attempt does not leave a duplicate notice"
    );
    assert_eq!(
        goal_notices(&handle).len(),
        1,
        "and it fans out to the live log once"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_notice_append_race_child_registration_reuses_the_unseen_notice() {
    // A `delegate`/btw child registers while the fresh turn's notice is being
    // appended. Fresh automatic Goal turns must suspend, and the notice
    // already written is the one the next admitted turn consumes — the
    // abandoned attempt must not leave a duplicate notice behind.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let registered = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("human answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (mut runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-notice-race-child".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    // A non-owning endpoint (exactly what a spawn path holds) does not keep
    // the session alive, so the test's own handle stays the only owner.
    let child_endpoint = handle.downgrade();
    let registered_hook = registered.clone();
    runner.before_goal_notice_drain = Some(Box::new(move || {
        // Stands in for a `delegate`/btw spawn's `on_id` registration: the
        // child is live from here on.
        assert!(child_endpoint.register_goal_child(999));
        registered_hook.notify_one();
    }));
    let task = runner.start(None);
    handle.continue_goal(None);
    wait_for_notify(&registered, "goal child registration").await;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(300),
            calls_reached(&calls, 1)
        )
        .await
        .is_err(),
        "a child registered during the notice append must suspend the fresh turn"
    );
    assert_eq!(
        goal_notice_history(temp.path(), "goal-notice-race-child")
            .await
            .len(),
        1,
        "the suspended attempt leaves exactly one durable notice"
    );
    // Human input is unaffected while the child is outstanding.
    handle.prompt("human question");
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "human answer"),
    )
    .await;
    assert_eq!(calls.lock().unwrap().len(), 1, "the human turn ran");
    assert_eq!(
        goal_notice_history(temp.path(), "goal-notice-race-child")
            .await
            .len(),
        1,
        "the human turn writes no notice"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_notice_append_race_queued_compact_preserves_the_driver() {
    // A manual compaction admitted while the notice is being appended runs as
    // FIFO maintenance, keeps the driver armed, and is charged to the
    // continuation's run; the Goal turn then starts with the notice seen
    // exactly once. The notice must never be duplicated by the requeued turn.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: Some("charged summary".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                        ..Usage::default()
                    }),
                ),
                (
                    AssistantMessage {
                        content: Some("goal after maintenance".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                        ..Usage::default()
                    }),
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    history_for_compaction(&mut agent);
    let (mut runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-notice-race-compact".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    // The hook owns the only extra handle clone; the runner consumes the hook
    // right after the notice commit.
    let compact_handle = handle.clone();
    runner.before_goal_notice_drain = Some(Box::new(move || compact_handle.compact()));
    let task = runner.start(None);
    handle.continue_goal(Some(2));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "goal after maintenance"),
    )
    .await;
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "maintenance, then the resumed Goal call");
        assert_eq!(
            notices_in_request(&calls[1]),
            1,
            "the Goal call carries the same single notice the abandoned attempt wrote"
        );
    }
    assert!(
        SessionStore::Jsonl
            .load(temp.path(), "goal-notice-race-compact")
            .await
            .unwrap()
            .entries
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Compaction { .. })),
        "the queued compaction really ran as FIFO maintenance"
    );
    assert_eq!(
        goal_notice_history(temp.path(), "goal-notice-race-compact")
            .await
            .len(),
        1,
        "maintenance before the request must not duplicate the notice"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn finish_when_idle_still_finalizes_with_a_live_delegate_child() {
    // `FinishWhenIdle` keeps its pre-existing rule: only this session's own
    // non-detached BASH tasks keep it alive. A live `delegate` child is
    // deliberately not added there, so a one-shot session still finalizes.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (handle, task, background) = parent_with_delegate_child(
        temp.path(),
        DelegateParent {
            session: "goal-finish-with-delegate".into(),
            policy: IdlePolicy::FinishWhenIdle,
            replies: vec![
                AssistantMessage {
                    content: Some("user turn".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: None,
                    tool_calls: vec![delegate_call(temp.path(), "audit the workspace")],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("goal turn done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                // Never reached when the fix holds; on the gate-less baseline
                // the block makes the session visibly fail to finalize.
                AssistantMessage {
                    content: Some("unexpected automatic call".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            block_call: 4,
            initial_prompt: Some("start".into()),
            arm_goal: true,
        },
        Arc::new(Notify::new()),
        calls.clone(),
    )
    .await;
    let mut status = handle.status();
    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_status(&mut status, |status| matches!(status, SessionStatus::Finished(_))),
    )
    .await
    .expect("FinishWhenIdle must finalize even with a live delegate child (a 4th call means it did not)");
    assert!(
        matches!(&finished, SessionStatus::Finished(SessionResult::Completed(answer)) if answer.as_deref() == Some("goal turn done")),
        "FinishWhenIdle finalizes on its own rule, got {finished:?}"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "user turn, Goal turn, closing round"
    );
    assert_eq!(
        background.running().len(),
        1,
        "the delegated child is still live and untouched by the finalize"
    );
    let live = background.running();
    background.cancel_with_source(live[0].id, crate::agent::CancellationSource::System);
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continuation_notice_does_not_arm_an_ordinary_reaction_turn() {
    // The notice is runner-generated ingress for the automatic turn itself,
    // not a background completion: it must not force an extra ordinary
    // provider request. With the cap spent by this one Goal call the driver
    // disarms, and a wrongly armed reaction would still produce a 2nd call.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("capped goal answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                Some(Usage {
                    input_tokens: 5,
                    output_tokens: 5,
                    ..Usage::default()
                }),
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-notice-no-reaction".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(5));
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "capped goal answer"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            calls_reached(&calls, 2)
        )
        .await
        .is_err(),
        "the durable notice must not arm an ordinary reaction turn"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "one automatic call, cap spent"
    );
    assert_eq!(goal_notices(&handle).len(), 1);
    assert_eq!(notices_in_request(&calls.lock().unwrap()[0]), 1);
    assert_eq!(
        goal_notice_history(temp.path(), "goal-notice-no-reaction")
            .await
            .len(),
        1,
        "and it is durable"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn goal_continuation_notice_absent_for_paused_goal_and_cancel() {
    // Neither an inactive goal nor a discarded Continue may admit a turn, so
    // neither may write a notice.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("ordinary after cancel".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-notice-inactive".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(None);
    handle.goal_command(GoalCommand::Create {
        objective: "paused".into(),
        success_criteria: vec![],
    });
    wait_for_goal(&handle, |goal| goal.is_some()).await;
    handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Pause));
    wait_for_goal(&handle, |goal| {
        matches!(goal.map(|goal| goal.status), Some(GoalStatus::Paused))
    })
    .await;
    handle.continue_goal(None);
    handle.cancel();
    handle.prompt("ordinary after cancel");
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "ordinary after cancel"),
    )
    .await;
    assert_eq!(calls.lock().unwrap().len(), 1, "only the user turn ran");
    assert!(goal_notices(&handle).is_empty(), "no notice without a turn");
    assert!(
        goal_notice_history(temp.path(), "goal-notice-inactive")
            .await
            .is_empty()
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn a_shared_registry_task_this_session_did_not_start_does_not_suspend_the_driver() {
    // Goal admission is per session: the pre-existing bash gate records only
    // tasks THIS session's own agent started. A task another session put into
    // the shared registry (same registry object, no `running_background`
    // entry here) must not hold back this session's fresh automatic turns.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fresh_goal = Arc::new(Notify::new());
    let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
    let (_, mut background) =
        crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
    // A registry only accepts spawns while completion delivery is wired; the
    // sink here belongs to another (unrelated) session.
    let (other_sender, _other_completions) = mpsc::unbounded_channel::<AgentEvent>();
    background.set_event_sender(other_sender);
    let other_session_started = Arc::new(Notify::new());
    let release_other = Arc::new(Notify::new());
    let notify = other_session_started.clone();
    let release = release_other.clone();
    let started = background
        .spawn(
            "other session's task".into(),
            None,
            None,
            move || async move {
                notify.notify_one();
                release.notified().await;
                "other done".into()
            },
        )
        .unwrap();
    assert!(started.starts_with("started background task"));
    let agent = Agent::new(
        Box::new(BlockingContextCaptureModel {
            replies: vec![
                AssistantMessage {
                    content: Some("goal turn one".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("fresh automatic goal".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            block_call: 2,
            entered: fresh_goal.clone(),
            release: Arc::new(Notify::new()),
            dropped: None,
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-shared-registry".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(None);
    wait_for_notify(&fresh_goal, "fresh automatic goal call").await;
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "the driver is not held back"
    );
    assert_eq!(
        goal_notices(&handle).len(),
        2,
        "each fresh turn announced itself"
    );
    assert_eq!(
        background.running().len(),
        1,
        "the unrelated task is still live"
    );
    release_other.notify_one();
    drop(handle);
    task.join().await.unwrap();
    drop(background);
}

#[tokio::test]
async fn own_detached_background_does_not_suspend_fresh_automatic_goal() {
    // A detached daemon is deliberately not owned blocking work: the driver
    // remounts immediately and the new automatic turn announces itself again.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fresh_goal = Arc::new(Notify::new());
    let sender = Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(BlockingContextCaptureModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![background_bash_call("daemon", true)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("goal turn one".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("fresh automatic goal".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
            block_call: 3,
            entered: fresh_goal.clone(),
            release: Arc::new(Notify::new()),
            dropped: None,
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![Box::new(MockBackgroundBash {
            id: 71,
            label: "daemon",
            sender: sender.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "goal-detached-daemon".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    handle.continue_goal(None);
    wait_for_notify(&fresh_goal, "fresh automatic goal call").await;
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "a detached daemon never suspends the driver"
    );
    assert_eq!(
        goal_notices(&handle).len(),
        2,
        "the remounted turn announced itself"
    );
    handle.cancel();
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    drop(handle);
    task.join().await.unwrap();
}

// Oracle follow-up probe (tmp/goal-oracle-review.md, P1): closing the last
// command handle while a fresh automatic turn's durable Notice is being
// appended must stop the turn before any provider request starts; the
// committed Notice stays as durable audit (no provider call may follow).
#[tokio::test]
async fn oracle_goal_notice_append_close_before_provider() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("must not run after close".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                Some(Usage {
                    input_tokens: 1,
                    ..Usage::default()
                }),
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (mut runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle-notice-close".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let status = handle.status(); // watch receiver does not own command sender
    handle.continue_goal(Some(1));
    runner.before_goal_notice_drain = Some(Box::new(move || drop(handle)));
    let task = runner.start(None);
    tokio::time::timeout(std::time::Duration::from_secs(3), task.join())
        .await
        .expect("runner should close")
        .unwrap();
    let count = calls.lock().unwrap().len();
    eprintln!(
        "ORACLE_CLOSE_PROBE provider_calls={count}, final_status={:?}",
        *status.borrow()
    );
    assert!(matches!(
        &*status.borrow(),
        SessionStatus::Finished(SessionResult::Closed)
    ));
    assert_eq!(
        count, 0,
        "closed during Notice append: no automatic provider request may start"
    );
}

#[tokio::test]
async fn bootstrap_consume_mismatch_does_not_fail_and_projection_clears_rows() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::Jsonl;
    store.record_background_start(temp.path(), "bootstrap-mismatch", 1, "one", None, None);
    store.record_background_start(temp.path(), "bootstrap-mismatch", 2, "two", None, None);
    let recovery_tasks = store
        .peek_unfinished_background(temp.path(), "bootstrap-mismatch")
        .await
        .unwrap();
    // Simulate reused task ids replacing the peeked rows before consume.
    store.clear_background_task(temp.path(), "bootstrap-mismatch", 1);
    store.clear_background_task(temp.path(), "bootstrap-mismatch", 2);
    store.record_background_start(
        temp.path(),
        "bootstrap-mismatch",
        1,
        "replacement one",
        None,
        None,
    );
    store.record_background_start(
        temp.path(),
        "bootstrap-mismatch",
        2,
        "replacement two",
        None,
        None,
    );
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::new(),
        }),
        vec![],
    );
    let (runner, _) = SessionRunner::new_with_bootstrap(
        agent,
        store.clone(),
        temp.path().into(),
        "bootstrap-mismatch".into(),
        IdlePolicy::FinishWhenIdle,
        SessionBootstrap {
            recovery_tasks,
            legacy: false,
            initial_entries: vec![],
        },
    )
    .await
    .expect("bootstrap continues after stale consume tokens");
    let history = runner.agent.history();
    assert_eq!(history.iter().filter(|entry| matches!(entry, SessionEntry::Notice { text } if text.contains("2 background task(s)"))).count(), 1);
    assert!(
        store
            .peek_unfinished_background(temp.path(), "bootstrap-mismatch")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn bootstrap_does_not_delete_another_sessions_rows() {
    // Parent projection consumes its own leftover without erasing the child row.
    let parent_temp = tempfile::tempdir().unwrap();
    let store = SessionStore::Jsonl;
    store.record_background_start(
        parent_temp.path(),
        "parent-session",
        2,
        "parent task",
        None,
        None,
    );
    store.record_background_start(parent_temp.path(), "sub-child", 1, "child task", None, None);
    let recovery_tasks = store
        .peek_unfinished_background(parent_temp.path(), "parent-session")
        .await
        .unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::new(),
        }),
        vec![],
    );
    let (_runner, _) = SessionRunner::new_with_bootstrap(
        agent,
        store.clone(),
        parent_temp.path().into(),
        "parent-session".into(),
        IdlePolicy::FinishWhenIdle,
        SessionBootstrap {
            recovery_tasks,
            legacy: false,
            initial_entries: vec![],
        },
    )
    .await
    .unwrap();
    let parent = store
        .peek_unfinished_background(parent_temp.path(), "parent-session")
        .await
        .unwrap();
    assert!(parent.is_empty());
    let child = store
        .peek_unfinished_background(parent_temp.path(), "sub-child")
        .await
        .unwrap();
    assert_eq!(child.len(), 1);
    assert_eq!(child[0].task_id, 1);

    // Child projection must not erase the parent's delegate task row.
    let child_temp = tempfile::tempdir().unwrap();
    store.record_background_start(
        child_temp.path(),
        "parent-session",
        5372,
        "delegate task",
        None,
        Some("sub-child"),
    );
    store.record_background_start(child_temp.path(), "sub-child", 1, "child task", None, None);
    let recovery_tasks = store
        .peek_unfinished_background(child_temp.path(), "sub-child")
        .await
        .unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::new(),
        }),
        vec![],
    );
    let (_runner, _) = SessionRunner::new_with_bootstrap(
        agent,
        store.clone(),
        child_temp.path().into(),
        "sub-child".into(),
        IdlePolicy::FinishWhenIdle,
        SessionBootstrap {
            recovery_tasks,
            legacy: false,
            initial_entries: vec![],
        },
    )
    .await
    .unwrap();
    let parent = store
        .peek_unfinished_background(child_temp.path(), "parent-session")
        .await
        .unwrap();
    assert_eq!(parent.len(), 1);
    assert_eq!(parent[0].task_id, 5372);
}
#[tokio::test]
async fn bootstrap_normal_leftover_gets_one_notice_and_is_consumed() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::Jsonl;
    store.record_background_start(
        temp.path(),
        "bootstrap-normal",
        7,
        "normal task",
        None,
        None,
    );
    let recovery_tasks = store
        .peek_unfinished_background(temp.path(), "bootstrap-normal")
        .await
        .unwrap();
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::new(),
        }),
        vec![],
    );
    let (runner, _) = SessionRunner::new_with_bootstrap(
        agent,
        store.clone(),
        temp.path().into(),
        "bootstrap-normal".into(),
        IdlePolicy::FinishWhenIdle,
        SessionBootstrap {
            recovery_tasks,
            legacy: false,
            initial_entries: vec![],
        },
    )
    .await
    .unwrap();
    assert_eq!(runner.agent.history().iter().filter(|entry| matches!(entry, SessionEntry::Notice { text } if text.contains("1 background task(s)"))).count(), 1);
    let remaining = store
        .peek_unfinished_background(temp.path(), "bootstrap-normal")
        .await
        .unwrap();
    assert!(remaining.is_empty());

    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::new(),
        }),
        vec![],
    );
    let (second_runner, _) = SessionRunner::new_with_bootstrap(
        agent,
        store,
        temp.path().into(),
        "bootstrap-normal".into(),
        IdlePolicy::FinishWhenIdle,
        SessionBootstrap {
            recovery_tasks: remaining,
            legacy: false,
            initial_entries: vec![],
        },
    )
    .await
    .unwrap();
    assert_eq!(
        second_runner
            .agent
            .history()
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::Notice { text } if text.contains("background task(s)")))
            .count(),
        0
    );
}

#[tokio::test]
async fn runner_without_background_registry_does_not_clear_durable_rows_on_notice() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::Jsonl;
    store.record_background_start(
        temp.path(),
        "notice-no-background",
        41,
        "existing",
        None,
        None,
    );
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from([AssistantMessage {
                content: Some("acknowledged".into()),
                tool_calls: vec![],
                reasoning: None,
            }]),
        }),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        temp.path().into(),
        "notice-no-background".into(),
        IdlePolicy::FinishWhenIdle,
    );
    // Intentionally do not call with_background_tasks. A real Notice commit
    // must leave the existing same-session task row intact.
    handle
        .send_agent_message("test".into(), "notice".into())
        .unwrap();
    runner.start(None).join().await.unwrap();
    let rows = store
        .peek_unfinished_background(temp.path(), "notice-no-background")
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].task_id, 41);
}

// ----------------------------------------------------------------------
// Turn-boundary status publication (`SessionRunner::status`)
//
// The idle loop re-enters the turn-end block on every one-second projection
// tick, so it calls `status(Idle)` repeatedly while nothing changed. Status
// NOTIFICATION stays unconditional — every publish wakes subscribers exactly
// as it always did, and the summary listener relies on that — but the
// sessions audit write (R4) is gated on a real transition, so an idle session
// appends one metadata row per actual return to Idle instead of one per tick.
// These tests pin the store-write invariant only.
// ----------------------------------------------------------------------

/// Lines in a session's JSONL metadata sidecar (`<id>.meta.jsonl`): every
/// `touch_meta` appends exactly one full snapshot line, so the line count is
/// an observable proxy for "the store write happened" that needs no
/// production test seam.
fn meta_sidecar_lines(root: &std::path::Path, session: &str) -> usize {
    std::fs::read_to_string(
        root.join(".e-agent/sessions")
            .join(format!("{session}.meta.jsonl")),
    )
    .map(|raw| raw.lines().filter(|line| !line.trim().is_empty()).count())
    .unwrap_or(0)
}

/// One unstarted runner rooted in a temp workspace: enough to drive
/// `SessionRunner::status` directly (the store / watch are real).
fn idle_status_runner(
    temp: &tempfile::TempDir,
    session: &str,
) -> (SessionRunner, SessionHandle, SessionStore) {
    let store = SessionStore::Jsonl;
    let (agent, _, _) = controlled(vec![], false);
    let (runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
    );
    (runner, handle, store)
}

/// The kept invariant: one `touch_meta` per ACTUAL return to Idle. Repeated
/// same-value Idle publishes still notify subscribers (unchanged behaviour);
/// they only stop writing to the sessions audit table.
#[tokio::test]
async fn repeated_idle_status_touches_session_meta_once() {
    let temp = tempfile::tempdir().unwrap();
    let session = "status-touch";
    let (runner, handle, store) = idle_status_runner(&temp, session);
    store
        .create_meta(temp.path(), session, Some("gpt-x"), None, None, None, None)
        .await
        .unwrap();
    let before = meta_sidecar_lines(temp.path(), session);
    assert_eq!(before, 1, "create_meta writes exactly one snapshot line");

    // Busy is not a return to Idle: no metadata write.
    runner.status(SessionStatus::Busy);
    assert_eq!(meta_sidecar_lines(temp.path(), session), before);

    // The one real return to Idle uses the turn-boundary touch (R4).
    runner.status(SessionStatus::Idle);
    assert_eq!(meta_sidecar_lines(temp.path(), session), before + 1);

    // Every later idle tick is an idempotent repeat: no second write.
    runner.status(SessionStatus::Idle);
    runner.status(SessionStatus::Idle);
    assert_eq!(
        meta_sidecar_lines(temp.path(), session),
        before + 1,
        "a repeated Idle must not touch session metadata"
    );

    // A fresh Busy -> Idle round trip touches exactly once more.
    runner.status(SessionStatus::Busy);
    runner.status(SessionStatus::Idle);
    assert_eq!(meta_sidecar_lines(temp.path(), session), before + 2);
    drop(handle);
}

/// P2 regression: a turn parked in `WaitingInput` that is then cancelled must
/// still perform the turn-boundary metadata touch on its way back to Idle.
/// `clear_waiting_input` used to publish Idle with a direct `send_replace`,
/// skipping the touch; the idle loop's later `status(Idle)` then saw an
/// unchanged value and skipped it too, so `last_active_at` / `entry_count`
/// stayed stale. Observable through the JSONL sidecar line count (one line per
/// `touch_meta`, no production test seam).
#[tokio::test]
async fn cancelled_waiting_input_turn_touches_session_meta_once() {
    let temp = tempfile::tempdir().unwrap();
    let session = "cancel-touch";
    let store = SessionStore::Jsonl;
    store
        .create_meta(temp.path(), session, Some("gpt-x"), None, None, None, None)
        .await
        .unwrap();
    let before = meta_sidecar_lines(temp.path(), session);
    assert_eq!(before, 1, "create_meta writes exactly one snapshot line");

    let agent = Agent::new(
        Box::new(InputRecordingModel {
            calls: 0,
            saw_result: Arc::new(Mutex::new(false)),
        }),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let task = runner.start(Some("start".into()));
    let mut status = handle.status();
    loop {
        if matches!(&*status.borrow(), SessionStatus::WaitingInput(_)) {
            break;
        }
        status.changed().await.unwrap();
    }
    // Parking in WaitingInput is not a return to Idle: no metadata write yet.
    assert_eq!(meta_sidecar_lines(temp.path(), session), before);

    handle.cancel();
    // The notification is published before `touch_meta` runs, so wait for the
    // write itself rather than for the status value.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while meta_sidecar_lines(temp.path(), session) < before + 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "a cancelled WaitingInput turn must touch session metadata: status={:?}",
            *status.borrow()
        )
    });
    loop {
        if matches!(&*status.borrow(), SessionStatus::Idle) {
            break;
        }
        status.changed().await.unwrap();
    }
    // Idle now re-enters the turn-end block; the guard must not touch again.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(
        meta_sidecar_lines(temp.path(), session),
        before + 1,
        "exactly one metadata touch for the cancelled turn"
    );
    drop(task);
}

/// The PR watcher's delivery path: one automatic notice is one durable
/// `Notice` entry (rendered as a notice, never a user bubble) and exactly one
/// ordinary model turn, whose context projects that same text as a user
/// message carrying the automatic header and disclaimer.
#[tokio::test]
async fn an_automatic_notice_is_one_notice_entry_and_one_projected_user_message() {
    use crate::ref_watch::{DISCLAIMER, HEADER};

    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sender = Arc::new(Mutex::new(None));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("reacted".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![
            Box::new(NoticeEmitter {
                sender: sender.clone(),
            }),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "auto-notice".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut events, mut status) = handle.attach();
    // No initial prompt: the automatic notice is the only reason this
    // otherwise-idle session makes a provider request.
    let task = runner.start(None);
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;

    let text = format!(
        "{HEADER} PR #27 检查失败：build, test（2 项）\n\
         discord9 · \"这版先别合，测试挂了\"\n\
         {DISCLAIMER}"
    );
    sender
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send(AgentEvent::Notice(text.clone()))
        .unwrap();

    let mut user_prompts = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match events.recv().await.unwrap() {
                AgentEvent::UserPrompt { text: prompt, .. } => user_prompts.push(prompt),
                AgentEvent::AssistantText(answer) if answer == "reacted" => break,
                _ => {}
            }
        }
    })
    .await
    .expect("the automatic notice must start a turn");

    let contexts = calls.lock().unwrap().clone();
    assert_eq!(contexts.len(), 1, "exactly one automatic turn");
    let projected = contexts[0]
        .iter()
        .find_map(|message| match message {
            Message::User { content, .. } if content == &text => Some(content.clone()),
            _ => None,
        })
        .expect("the model sees the projected automatic message");
    assert!(projected.starts_with(HEADER));
    assert!(projected.ends_with(DISCLAIMER));

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "auto-notice")
        .await
        .unwrap();
    assert_eq!(
        loaded
            .entries
            .iter()
            .filter(
                |entry| matches!(entry, SessionEntry::Notice { text: notice } if notice == &text)
            )
            .count(),
        1,
        "exactly one automatic notice entry"
    );
    assert!(
        !loaded.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Message {
                message: Message::User { content, .. }
            } if content.contains(HEADER)
        )),
        "an automatic message is never persisted as a user prompt"
    );
    assert!(
        user_prompts
            .iter()
            .all(|prompt| !prompt.starts_with(HEADER)),
        "an automatic message is never fanned out as a UserPrompt bubble: {user_prompts:?}"
    );
    drop(calls);
    drop(task);
}

/// Blocker 9: the read-only restriction is not a schema footnote. A provider
/// that returns a `link_ref` call in a read-only session never registered the
/// tool, so the name alone must not reach the mutation: the intercepted path
/// checks the session's own registry first and answers `unknown tool`.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_read_only_session_refuses_an_injected_link_ref_call() {
    let temp = tempfile::tempdir().unwrap();
    let session_id = format!("read-only-link-ref-{}", crate::session::new_id());
    let store = SessionStore::connect(
        &crate::config::SessionBackend::Sqlite { path: None },
        temp.path(),
        &session_id,
    )
    .await
    .unwrap();
    let (tools, background) = crate::tools::builtins(
        crate::workspace::Workspace::new(temp.path()).unwrap(),
        SandboxPolicy::fixed(None),
        true,
        None,
    );
    let names = tools
        .iter()
        .map(|tool| tool.spec().name)
        .collect::<Vec<_>>();
    assert!(
        !names.iter().any(|name| name == "link_ref"),
        "a read-only session never registers link_ref: {names:?}"
    );
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "injected-link".into(),
                        name: "link_ref".into(),
                        arguments: serde_json::json!({
                            "kind": "pr",
                            "repo": "acme/widget",
                            "number": 27
                        })
                        .to_string(),
                    }],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
            ]),
        }),
        tools,
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        temp.path().into(),
        session_id.clone(),
        IdlePolicy::WaitForInput,
    );
    // The runner's idle loop observes the background channel; a session built
    // without it sees the sender side gone and closes. Wire the tasks the
    // builtins handed back, like every other runner test.
    let runner = runner.with_background_tasks(background.clone());
    let (_, mut events, _status) = handle.attach();
    let mut task = runner.start(Some("try to link".into()));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match events.recv().await.unwrap() {
                AgentEvent::ToolResult {
                    is_error, content, ..
                } => {
                    assert!(is_error, "the injected mutation must be refused");
                    assert!(content.contains("unknown tool: link_ref"), "{content}");
                }
                AgentEvent::AssistantText(text) if text == "done" => break,
                _ => {}
            }
        }
    })
    .await
    .expect("the read-only session must finish its turn");
    assert_eq!(
        store.list_refs(temp.path(), &session_id).await.unwrap(),
        Vec::new(),
        "nothing was linked"
    );
    // This test is about the read-only tool registry, not liveness: a
    // WaitForInput session with no agent-owned background sender may close
    // itself after the turn, and that does not weaken the refusal assertion.
    task.abort();
}

/// Blocker 4: cancelling the watcher must cancel its SUBPROCESS, not just the
/// registry id. Teardown happens while a `gh` call is in flight; without
/// `kill_on_drop` that child would keep running after its session is gone.
#[cfg(all(unix, feature = "sqlite"))]
#[tokio::test]
async fn aborting_the_session_kills_an_in_flight_gh_child() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    // A `gh` that records its own pid and then runs forever: the watcher's
    // poll is in flight for as long as this child lives.
    let script = root.join("gh-slow");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s' \"$$\" > '{}/child.pid'\nexec sleep 300\n",
            root.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let session_id = format!("watch-kill-{}", crate::session::new_id());
    let store = SessionStore::connect(
        &crate::config::SessionBackend::Sqlite { path: None },
        root,
        &session_id,
    )
    .await
    .unwrap();
    store
        .add_ref(
            root,
            &session_id,
            "pr",
            "https://github.com/acme/widget/pull/27",
        )
        .await
        .unwrap();
    let (_, background) = crate::tools::builtins(
        crate::workspace::Workspace::new(root).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        root.into(),
        session_id.clone(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner
        .with_background_tasks(background.clone())
        .with_ref_watch_program(script.display().to_string())
        .with_ref_watch();
    let mut task = runner.start(None);

    manual_check(&handle).await;
    // Wait until the `gh` child is really alive.
    let pid_path = root.join("child.pid");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let pid = loop {
        if let Ok(pid) = std::fs::read_to_string(&pid_path)
            && let Ok(pid) = pid.trim().parse::<i32>()
        {
            break pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the watcher never started its gh child"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    assert!(child_alive(pid), "the gh child must be running");

    task.abort();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !background.all_running_ids().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "aborting the runner must abort the PR watcher"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // The child must be gone with it: a live pid here means the watcher's
    // `gh` outlived the session that asked for it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while child_alive(pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "the in-flight gh child (pid {pid}) outlived its watcher"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Whether `pid` is still a live process (Linux `/proc`).
#[cfg(all(unix, feature = "sqlite"))]
fn child_alive(pid: i32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// The watcher is an ordinary background-registry task: aborting the runner
/// (the DELETE-session/cancel path) aborts it too, so it never outlives the
/// runner.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn aborting_the_session_aborts_its_pr_watcher() {
    let temp = tempfile::tempdir().unwrap();
    let session = std::sync::Arc::new(tokio::sync::Mutex::new(
        crate::session_sqlite::SqliteSession::connect(":memory:", "workspace", "watch-stop")
            .await
            .expect("in-memory SQLite"),
    ));
    let store = SessionStore::Sqlite {
        session,
        path: ":memory:".into(),
    };
    store
        .add_ref(
            temp.path(),
            "watch-stop",
            "pr",
            "https://github.com/acme/widget/pull/27",
        )
        .await
        .unwrap();
    let (_, background) = crate::tools::builtins(
        crate::workspace::Workspace::new(temp.path()).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, _handle) = SessionRunner::new(
        agent,
        store,
        temp.path().into(),
        "watch-stop".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner
        .with_background_tasks(background.clone())
        .with_ref_watch_program("/nonexistent/gh-for-e-agent-ref-watch".into())
        .with_ref_watch();
    let mut task = runner.start(None);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while background.all_running_ids().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the PR watcher was never registered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    task.abort();
    // Dropping the aborted runner (the DELETE-session path) cancels its
    // registered watcher synchronously; the registry removal is immediate.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !background.all_running_ids().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "aborting the runner must abort the PR watcher"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// End-to-end: a linked PR's real poll (through the `gh` command seam) turns a
/// ready→failing transition into exactly one automatic turn, with a notice
/// transcript entry and the documented header/disclaimer in the projection.
#[cfg(all(unix, feature = "sqlite"))]
#[tokio::test]
async fn a_watched_pr_transition_starts_exactly_one_automatic_turn() {
    use crate::ref_watch::{DISCLAIMER, HEADER};
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    // The fake GitHub CLI: one PR (#27) with two checks. The mode file is
    // flipped by the test after the baseline poll; a request carrying the
    // current ETag answers 304 so later polls stay silent.
    let script = root.join("gh-fake");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
dir='{root}'
path=''
etag=''
while [ $# -gt 0 ]; do
  case "$1" in
    -H)
      shift
      case "$1" in
        If-None-Match:*) etag=$(printf '%s' "$1" | sed 's/^If-None-Match: *//') ;;
      esac
      ;;
    -f)
      # The one GraphQL read: its body is the query, so the endpoint that
      # follows it names the request.
      shift
      ;;
    api|-i|--hostname|github.com|--method|GET) ;;
    *) path="$1" ;;
  esac
  shift
done
printf '%s\n' "$path" >> "$dir/requests"
mode=$(cat "$dir/mode")
case "$path" in
  repos/acme/widget/pulls/27)
    case "$mode" in red) current=pr-red ;; *) current=pr-green ;; esac
    body='{{"state":"OPEN","merged":false,"head":{{"sha":"abc123"}}}}'
    ;;
  repos/acme/widget/commits/abc123/check-runs*)
    case "$mode" in
      red) current=checks-red; body='{{"check_runs":[{{"name":"build","status":"COMPLETED","conclusion":"FAILURE"}},{{"name":"test","status":"COMPLETED","conclusion":"FAILURE"}}]}}' ;;
      *) current=checks-green; body='{{"check_runs":[{{"name":"build","status":"COMPLETED","conclusion":"SUCCESS"}},{{"name":"test","status":"COMPLETED","conclusion":"SUCCESS"}}]}}' ;;
    esac
    ;;
  repos/acme/widget/commits/abc123/status*)
    current=status
    body='{{"statuses":[]}}'
    ;;
  repos/acme/widget/pulls/27/reviews*)
    current=reviews
    body='[]'
    ;;
  repos/acme/widget/issues/27/comments*|repos/acme/widget/pulls/27/comments*)
    current=comments
    body='[]'
    ;;
  graphql)
    # The aggregate review decision, which GitHub publishes only here. It has
    # no validator, so the request never carries an ETag.
    current=decision
    body='{{"data":{{"repository":{{"pullRequest":{{"reviewDecision":null}}}}}}}}'
    ;;
  *)
    printf 'HTTP/2.0 404 Not Found\r\n\r\n'
    exit 1
    ;;
esac
if [ "$etag" = "$current" ]; then
  printf 'HTTP/2.0 304 Not Modified\r\n\r\n'
  exit 1
fi
printf 'HTTP/2.0 200 OK\r\nEtag: %s\r\n\r\n%s' "$current" "$body"
"#,
            root = root.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(root.join("mode"), "green").unwrap();

    let session = std::sync::Arc::new(tokio::sync::Mutex::new(
        crate::session_sqlite::SqliteSession::connect(":memory:", "workspace", "watch-e2e")
            .await
            .expect("in-memory SQLite"),
    ));
    let store = SessionStore::Sqlite {
        session,
        path: ":memory:".into(),
    };
    store
        .add_ref(
            root,
            "watch-e2e",
            "pr",
            "https://github.com/acme/widget/pull/27",
        )
        .await
        .unwrap();
    let (_, background) = crate::tools::builtins(
        crate::workspace::Workspace::new(root).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("reacted".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        root.into(),
        "watch-e2e".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner
        .with_background_tasks(background.clone())
        .with_ref_watch_program(script.display().to_string())
        .with_ref_watch();
    let (_, mut events, _status) = handle.attach();
    let mut task = runner.start(None);

    manual_check(&handle).await;
    // Baseline: the main document, the aggregate decision, and the PR's
    // reviews.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let requests = || {
        std::fs::read_to_string(root.join("requests"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    while requests() < 5 {
        assert!(
            std::time::Instant::now() < deadline,
            "the watcher never completed its baseline poll"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    std::fs::write(root.join("mode"), "red").unwrap();
    manual_check(&handle).await;

    let mut seen = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match events.recv().await.unwrap() {
                AgentEvent::AssistantText(answer) if answer == "reacted" => break,
                event => seen.push(format!("{event:?}")),
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the PR transition must start an automatic turn: events={seen:?} requests={:?} mode={:?}",
            std::fs::read_to_string(root.join("requests")).unwrap_or_default(),
            std::fs::read_to_string(root.join("mode")).unwrap_or_default()
        )
    });

    let contexts = calls.lock().unwrap().clone();
    assert_eq!(contexts.len(), 1, "the transition is exactly one turn");
    let projected = contexts[0]
        .iter()
        .find_map(|message| match message {
            Message::User { content, .. } if content.starts_with(HEADER) => Some(content.clone()),
            _ => None,
        })
        .expect("the model sees the automatic projection");
    assert!(
        projected.contains("PR acme/widget#27 检查失败：build, test（2 项）"),
        "{projected}"
    );
    assert!(projected.contains(DISCLAIMER), "{projected}");

    let loaded = store.load(root, "watch-e2e").await.unwrap();
    assert!(
        loaded.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Notice { text } if text.starts_with(HEADER) && text.contains(DISCLAIMER)
        )),
        "the transcript carries an automatic notice"
    );
    assert!(
        !loaded.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Message {
                message: Message::User { content, .. }
            } if content.contains(HEADER)
        )),
        "never persisted as a user prompt"
    );

    // The next explicit check sees a 304 and produces no turn.
    manual_check(&handle).await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "the reaction turn consumed the only scripted reply and no second turn ran"
    );
    task.abort();
}

/// The fake `gh` behind the "check now" tests: one PR (#27) whose single check
/// is green while `<root>/mode` says `green` and red when it says `red`, with
/// the ETag revalidation every poll depends on. Each invocation appends its
/// path to `<root>/requests`, which is what these tests count.
#[cfg(all(unix, feature = "sqlite"))]
fn check_now_gh(root: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let script = root.join("gh-check-now");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
dir='{root}'
path=''
etag=''
while [ $# -gt 0 ]; do
  case "$1" in
    -H)
      shift
      case "$1" in
        If-None-Match:*) etag=$(printf '%s' "$1" | sed 's/^If-None-Match: *//') ;;
      esac
      ;;
    -f) shift ;;
    api|-i|--hostname|github.com|--method|GET) ;;
    *) path="$1" ;;
  esac
  shift
done
printf '%s\n' "$path" >> "$dir/requests"
mode=$(cat "$dir/mode")
case "$path" in
  repos/acme/widget/pulls/27)
    case "$mode" in red) current=pr-red ;; *) current=pr-green ;; esac
    body='{{"state":"OPEN","merged":false,"head":{{"sha":"abc123"}}}}'
    ;;
  repos/acme/widget/commits/abc123/check-runs*)
    case "$mode" in
      red) current=checks-red; body='{{"check_runs":[{{"name":"build","status":"COMPLETED","conclusion":"FAILURE"}}]}}' ;;
      *) current=checks-green; body='{{"check_runs":[{{"name":"build","status":"COMPLETED","conclusion":"SUCCESS"}}]}}' ;;
    esac
    ;;
  repos/acme/widget/commits/abc123/status*) current=status; body='{{"statuses":[]}}' ;;
  repos/acme/widget/pulls/27/reviews*) current=reviews; body='[]' ;;
  repos/acme/widget/issues/27/comments*|repos/acme/widget/pulls/27/comments*)
    current=comments; body='[]' ;;
  graphql)
    current=decision
    body='{{"data":{{"repository":{{"pullRequest":{{"reviewDecision":null}}}}}}}}'
    ;;
  *)
    printf 'HTTP/2.0 404 Not Found\r\n\r\n'
    exit 1
    ;;
esac
if [ "$etag" = "$current" ]; then
  printf 'HTTP/2.0 304 Not Modified\r\n\r\n'
  exit 1
fi
printf 'HTTP/2.0 200 OK\r\nEtag: %s\r\n\r\n%s' "$current" "$body"
"#,
            root = root.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(root.join("mode"), "green").unwrap();
    script
}

/// One in-memory SQLite store holding a single linked PR for `session`.
#[cfg(all(unix, feature = "sqlite"))]
async fn check_now_store(session: &str, root: &std::path::Path) -> SessionStore {
    let store = SessionStore::Sqlite {
        session: Arc::new(tokio::sync::Mutex::new(
            crate::session_sqlite::SqliteSession::connect(":memory:", "workspace", session)
                .await
                .expect("in-memory SQLite"),
        )),
        path: ":memory:".into(),
    };
    store
        .add_ref(
            root,
            session,
            "pr",
            "https://github.com/acme/widget/pull/27",
        )
        .await
        .unwrap();
    store
}

/// How many `gh` invocations the fixture has recorded so far.
#[cfg(all(unix, feature = "sqlite"))]
fn gh_calls(root: &std::path::Path) -> usize {
    std::fs::read_to_string(root.join("requests"))
        .unwrap_or_default()
        .lines()
        .count()
}

#[cfg(all(unix, feature = "sqlite"))]
async fn manual_check(handle: &SessionHandle) {
    let reply = handle
        .watch_refs_now()
        .expect("runner accepts manual check");
    let wake = tokio::time::timeout(std::time::Duration::from_secs(5), reply)
        .await
        .expect("watcher did not answer")
        .expect("watcher exited");
    assert_eq!(wake, Some(crate::ref_watch::Wake::Polled));
}

/// Wait until the explicit baseline check settles.
#[cfg(all(unix, feature = "sqlite"))]
async fn settle(root: &std::path::Path) -> usize {
    let mut last = usize::MAX;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let now = gh_calls(root);
        if now == last && now > 0 {
            return now;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the watcher's baseline poll never settled (calls={now}, requests={:?})",
            std::fs::read_to_string(root.join("requests")).unwrap_or_default()
        );
        last = now;
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
}

/// `👁` "check now": an explicit wake must
/// poll IMMEDIATELY — and that poll is one ordinary tick, so a real change
/// behind it fires exactly one notice (never a second path, never a duplicate).
#[cfg(all(unix, feature = "sqlite"))]
#[tokio::test]
async fn a_check_now_wake_polls_immediately_and_reports_the_change_once() {
    use crate::ref_watch::{DISCLAIMER, HEADER, Wake};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let script = check_now_gh(root);
    let session = format!("watch-now-{}", crate::session::new_id());
    let store = check_now_store(&session, root).await;
    let (_, background) = crate::tools::builtins(
        crate::workspace::Workspace::new(root).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(
                AssistantMessage {
                    content: Some("reacted".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
                None,
            )]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        store.clone(),
        root.into(),
        session.clone(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner
        .with_background_tasks(background.clone())
        .with_ref_watch_program(script.display().to_string())
        .with_ref_watch();
    let (_, mut events, _status) = handle.attach();
    let mut task = runner.start(None);

    manual_check(&handle).await;
    let baseline = settle(root).await;
    // A transition stays unobserved until the next wake.
    std::fs::write(root.join("mode"), "red").unwrap();
    assert_eq!(gh_calls(root), baseline, "nothing may poll before the wake");

    let answer = handle
        .watch_refs_now()
        .expect("the live runner accepts a wake");
    let wake = tokio::time::timeout(std::time::Duration::from_secs(5), answer)
        .await
        .expect("the watcher answers the wake")
        .expect("the wake reply channel is alive")
        .expect("this session has a watcher");
    assert_eq!(wake, Wake::Polled, "the wake ran an ordinary poll");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while gh_calls(root) == baseline {
        assert!(
            std::time::Instant::now() < deadline,
            "a wake must poll immediately, not at the next hour (requests={:?})",
            std::fs::read_to_string(root.join("requests")).unwrap_or_default()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let mut seen = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match events.recv().await.unwrap() {
                AgentEvent::AssistantText(answer) if answer == "reacted" => break,
                event => seen.push(format!("{event:?}")),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the woken poll must report the change: events={seen:?}"));

    let loaded = store.load(root, &session).await.unwrap();
    let notices = loaded
        .entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                SessionEntry::Notice { text } if text.starts_with(HEADER)
            )
        })
        .count();
    assert_eq!(notices, 1, "the pending change is exactly one notice");
    assert!(
        loaded.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Notice { text }
                if text.contains("检查失败：build（1 项）") && text.ends_with(DISCLAIMER)
        )),
        "the notice is the ordinary one"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "and exactly one automatic turn"
    );
    task.abort();
}

/// A queued check whose HTTP client timed out is no longer authorized.
#[cfg(all(unix, feature = "sqlite"))]
#[tokio::test]
async fn a_dropped_check_reply_does_not_start_gh() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let script = check_now_gh(root);
    let session = format!("watch-expired-{}", crate::session::new_id());
    let store = check_now_store(&session, root).await;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let (reply, expired) = tokio::sync::oneshot::channel();
    tx.send(reply).unwrap();
    drop(expired);
    drop(tx);
    crate::ref_watch::watch(
        store,
        root.into(),
        session,
        script.display().to_string(),
        |_| panic!("no notice expected"),
        rx,
    )
    .await;
    assert_eq!(gh_calls(root), 0);
}

/// Control for the test above: without a wake, the same setup polls NOTHING in
/// the same short window — so the wake test cannot be passing on the timer.
#[cfg(all(unix, feature = "sqlite"))]
#[tokio::test]
async fn without_a_wake_the_same_setup_polls_nothing() {
    use crate::ref_watch::HEADER;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let script = check_now_gh(root);
    let session = format!("watch-idle-{}", crate::session::new_id());
    let store = check_now_store(&session, root).await;
    let (_, background) = crate::tools::builtins(
        crate::workspace::Workspace::new(root).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: calls.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, _handle) = SessionRunner::new(
        agent,
        store.clone(),
        root.into(),
        session.clone(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner
        .with_background_tasks(background.clone())
        .with_ref_watch_program(script.display().to_string())
        .with_ref_watch();
    let mut task = runner.start(None);

    let baseline = 0;
    std::fs::write(root.join("mode"), "red").unwrap();
    // Neither opening the session nor remaining idle may start gh.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(
        gh_calls(root),
        baseline,
        "no startup baseline or periodic check is allowed"
    );
    assert_eq!(calls.lock().unwrap().len(), 0, "and no automatic turn");
    let loaded = store.load(root, &session).await.unwrap();
    assert!(
        !loaded.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Notice { text } if text.starts_with(HEADER)
        )),
        "an unpolled change is never noticed"
    );
    task.abort();
}

/// A rate limit is not bypassed by a manual wake: while a `403` window is in
/// force the watcher issues NO request and the wake reports the reset instead.
#[cfg(all(unix, feature = "sqlite"))]
#[tokio::test]
async fn a_rate_limited_watcher_is_not_woken_into_a_request() {
    use crate::ref_watch::Wake;
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let session = format!("watch-limited-{}", crate::session::new_id());
    let store = check_now_store(&session, root).await;
    // Every read is one `403` whose reset is an hour away: the watcher pauses
    // on its baseline poll and may not poll again before that second.
    let reset = chrono::Utc::now().timestamp() + 3600;
    let script = root.join("gh-rate-limited");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf 'call\\n' >> '{root}/requests'\n\
             printf 'HTTP/2.0 403 Forbidden\\r\\nX-RateLimit-Reset: {reset}\\r\\n\\r\\n{{}}'\n",
            root = root.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (_, background) = crate::tools::builtins(
        crate::workspace::Workspace::new(root).unwrap(),
        SandboxPolicy::fixed(None),
        false,
        None,
    );
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) =
        SessionRunner::new(agent, store, root.into(), session, IdlePolicy::WaitForInput);
    let runner = runner
        .with_background_tasks(background.clone())
        .with_ref_watch_program(script.display().to_string())
        .with_ref_watch();
    let mut task = runner.start(None);

    manual_check(&handle).await;
    let baseline = settle(root).await;
    assert_eq!(baseline, 1, "one rate-limited read ends the baseline poll");

    let answer = handle.watch_refs_now().expect("the runner accepts a wake");
    let wake = tokio::time::timeout(std::time::Duration::from_secs(5), answer)
        .await
        .expect("the watcher answers the wake")
        .expect("the wake reply channel is alive")
        .expect("this session has a watcher");
    match wake {
        Wake::RateLimited { until } => {
            let until = until.expect("a reset names the instant it ends at");
            assert!(
                until >= reset - 1,
                "the reported reset is GitHub's ({until} vs {reset})"
            );
        }
        other => panic!("a paused watcher must report the limit, got {other:?}"),
    }
    // The pause is a real pause: no request before the reset.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        gh_calls(root),
        baseline,
        "a wake must not issue a request before X-RateLimit-Reset (requests={:?})",
        std::fs::read_to_string(root.join("requests")).unwrap_or_default()
    );
    task.abort();
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Oracle #127 blockers (goal continuation compaction / hard stops /
// FinishWhenIdle waiting projection)
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// #127 blocker 1 (1r): a Goal pause queued while a model-requested
/// compaction is in flight must run after that compaction and BEFORE the old
/// automatic Goal request the tool turn was about to issue.
#[tokio::test]
async fn oracle127_requested_compaction_queues_goal_pause_before_old_goal_request() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(GatedCompactionModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "compact".into(),
                        name: "request_compaction".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                assistant_reply("summary"),
                assistant_reply("unexpected old automatic request"),
            ]),
            calls: calls.clone(),
            entered: entered.clone(),
            release: release.clone(),
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle127-compact-pause".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(crate::agent::GoalContinuationBudget::Turns(1));
    wait_for_notify(&entered, "requested compaction entry").await;
    assert!(handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Pause)));
    release.notify_one();
    wait_for_goal(&handle, |goal| {
        goal.map(|goal| goal.status) == Some(crate::agent::GoalStatus::Paused)
    })
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "initial Goal call + requested compaction only; the queued pause must preempt the old automatic request"
    );
    assert!(
        !handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "unexpected old automatic request"
        )),
        "the old automatic Goal request must not run after the queued pause"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "oracle127-compact-pause")
        .await
        .unwrap()
        .entries;
    assert!(
        entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Message { message: Message::Tool { call_id, name, is_error: false, synthetic: false, .. } }
                if call_id == "compact" && name == "request_compaction"
        )),
        "the requested-compaction tool result is committed"
    );
    assert!(
        entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Compaction { summary, .. } if summary == "summary"
        )),
        "the requested compaction commits before the queued FIFO pause"
    );
    assert_eq!(
        handle.goal_continuation().state,
        crate::agent::GoalContinuationState::Stopped,
        "the queued pause stops the continuation instead of the old automatic request"
    );
    drop(handle);
    task.join().await.unwrap();
}

/// #127 blocker 1 (1r): a normal prompt queued while a model-requested
/// compaction is in flight must run after that compaction and BEFORE the old
/// automatic Goal request.
#[tokio::test]
async fn oracle127_requested_compaction_queues_prompt_before_old_goal_request() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(GatedCompactionModel {
            replies: VecDeque::from(vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "compact".into(),
                        name: "request_compaction".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                assistant_reply("summary"),
                assistant_reply("queued prompt answer"),
                assistant_reply("unexpected old automatic request"),
            ]),
            calls: calls.clone(),
            entered: entered.clone(),
            release: release.clone(),
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "oracle127-compact-prompt".into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(crate::agent::GoalContinuationBudget::Turns(1));
    wait_for_notify(&entered, "requested compaction entry").await;
    handle.prompt("queued prompt");
    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "queued prompt answer"),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "initial Goal call, requested compaction, then the queued prompt turn; no old automatic request"
        );
        assert!(
            calls[2].iter().any(|message| matches!(
                message,
                Message::User { content, .. } if content == "queued prompt"
            )),
            "the third request belongs to the queued prompt, not the old automatic Goal turn"
        );
    }
    assert!(
        !handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "unexpected old automatic request"
        )),
        "the old automatic Goal request must not run before the queued prompt"
    );
    drop(handle);
    task.join().await.unwrap();
}

/// #127 blocker 2: a same-tool-batch pause→resume must not bypass the hard
/// stops (token exhaustion or missing usage). Every sibling tool result still
/// commits, and the continuation is stopped with the hard-stop reason.
async fn oracle127_pause_resume_tool_batch_hard_stop(
    usage: Option<Usage>,
    session: &str,
    expected_reason: &str,
) {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "pause".into(),
                                name: "update_goal".into(),
                                arguments: serde_json::json!({"id":"goal-test","revision":1,"action":"pause"}).to_string(),
                            },
                            ToolCall {
                                id: "resume".into(),
                                name: "update_goal".into(),
                                arguments: serde_json::json!({"id":"goal-test","revision":2,"action":"resume"}).to_string(),
                            },
                            ToolCall {
                                id: "sibling".into(),
                                name: "read_image".into(),
                                arguments: "{}".into(),
                            },
                        ],
                        reasoning: None,
                    },
                    usage,
                ),
                (
                    AssistantMessage {
                        content: Some("unexpected automatic request".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
            ]
            .into(),
            calls: calls.clone(),
        }),
        vec![Box::new(MarkerTool), Box::new(KeepAliveTool { sender: None })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(Some(10));
    wait_for_log_event(&handle, |event| {
        matches!(
            event,
            AgentEvent::ToolResult { call_id: Some(call_id), .. } if call_id == "sibling"
        )
    })
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "{session}: all sibling results commit, but the hard stop forbids another provider request"
    );
    assert!(
        !handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "unexpected automatic request"
        )),
        "{session}: the pause→resume pair must not bypass the hard stop"
    );
    let stopped = wait_for_continuation(&handle, |continuation| {
        continuation.state == crate::agent::GoalContinuationState::Stopped
    })
    .await;
    assert_eq!(
        stopped.reason.as_deref(),
        Some(expected_reason),
        "{session}"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), session)
        .await
        .unwrap()
        .entries;
    for (call_id, name) in [
        ("pause", "update_goal"),
        ("resume", "update_goal"),
        ("sibling", "read_image"),
    ] {
        assert!(
            tool_entries(&entries).iter().any(|message| matches!(
                message,
                Message::Tool { call_id: id, name: tool, is_error: false, synthetic: false, .. }
                    if id == call_id && tool == name
            )),
            "{session}: every sibling tool result must actually commit ({call_id})"
        );
    }
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle127_pause_resume_cannot_bypass_token_cap_hard_stop() {
    oracle127_pause_resume_tool_batch_hard_stop(
        Some(Usage {
            input_tokens: 10,
            output_tokens: 10,
            ..Usage::default()
        }),
        "oracle127-pause-resume-token",
        "token budget exhausted",
    )
    .await;
}

#[tokio::test]
async fn oracle127_pause_resume_cannot_bypass_missing_usage_hard_stop() {
    oracle127_pause_resume_tool_batch_hard_stop(
        None,
        "oracle127-pause-resume-usage",
        "model usage unavailable",
    )
    .await;
}

/// #127 blocker 3: FinishWhenIdle still finalizes without waiting for a live
/// delegate child, but it must stop the waiting continuation and persist the
/// reason BEFORE publishing Finished, and a restart must restore that stopped
/// reason rather than an authorization.
#[tokio::test]
async fn oracle127_finish_when_idle_stops_waiting_continuation_with_live_delegate() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let session = "oracle127-finish-waiting-delegate";
    let (handle, task, background) = parent_with_delegate_child(
        temp.path(),
        DelegateParent {
            session: session.into(),
            policy: IdlePolicy::FinishWhenIdle,
            replies: vec![
                AssistantMessage {
                    content: Some("user turn".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: None,
                    tool_calls: vec![delegate_call(temp.path(), "audit the workspace")],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("goal turn done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("unexpected automatic call".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            block_call: 4,
            initial_prompt: Some("start".into()),
            arm_goal: true,
        },
        Arc::new(Notify::new()),
        calls.clone(),
    )
    .await;
    let mut status = handle.status();
    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_status(&mut status, |status| {
            matches!(status, SessionStatus::Finished(_))
        }),
    )
    .await
    .expect("FinishWhenIdle must finalize without waiting for the live delegate child");
    assert!(
        matches!(&finished, SessionStatus::Finished(SessionResult::Completed(answer)) if answer.as_deref() == Some("goal turn done")),
        "FinishWhenIdle finalizes on its own rule, got {finished:?}"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "user turn, Goal turn, closing round"
    );
    assert_eq!(
        background.running().len(),
        1,
        "the delegated child is still live and untouched by the finalize"
    );
    let continuation = handle.goal_continuation();
    assert_eq!(
        continuation.state,
        crate::agent::GoalContinuationState::Stopped,
        "Finished must not report a waiting continuation: {continuation:?}"
    );
    assert_eq!(continuation.reason.as_deref(), Some("session finished"));
    let entries = SessionStore::Jsonl
        .load(temp.path(), session)
        .await
        .unwrap()
        .entries;
    let fact = entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            SessionEntry::GoalContinuation { continuation } => Some(continuation.clone()),
            _ => None,
        })
        .expect("stopping before Finished persists the continuation fact");
    assert_eq!(fact.state, crate::agent::GoalContinuationState::Stopped);
    assert_eq!(fact.reason.as_deref(), Some("session finished"));
    let live = background.running();
    background.cancel_with_source(live[0].id, crate::agent::CancellationSource::System);
    drop(handle);
    task.join().await.unwrap();
    // Real restart from the persisted rows: the stopped reason is restored,
    // never an armed/waiting authorization.
    let calls2 = Arc::new(Mutex::new(Vec::new()));
    let mut agent2 = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: calls2.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent2.restore_history(entries);
    let (runner2, handle2) = SessionRunner::new(
        agent2,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
    );
    let restored = handle2.goal_continuation();
    assert_eq!(restored.state, crate::agent::GoalContinuationState::Stopped);
    assert_eq!(restored.reason.as_deref(), Some("session finished"));
    let task2 = runner2.start(None);
    let mut status2 = handle2.status();
    wait_for_status(&mut status2, |status| matches!(status, SessionStatus::Idle)).await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        calls2.lock().unwrap().is_empty(),
        "a restart restores the stopped reason, not a continuation permission"
    );
    drop(handle2);
    task2.join().await.unwrap();
}

/// #127 blocker 3: a sync Cancel records its stop fact in memory; the
/// FinishWhenIdle path must flush that pending fact before publishing
/// Finished instead of leaving the last durable row Armed.
#[tokio::test]
async fn oracle127_finish_when_idle_flushes_sync_cancel_fact_before_finished() {
    let temp = tempfile::tempdir().unwrap();
    let sender = Arc::new(Mutex::new(None));
    let session = "oracle127-finish-cancel-flush";
    let agent = Agent::new(
        Box::new(ScriptedAssistantModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![background_bash_call("job", false)],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("waiting on job".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ]
            .into(),
        }),
        vec![Box::new(MockBackgroundBash {
            id: 9,
            label: "job",
            sender: sender.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::FinishWhenIdle,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("run job".into()));
    loop {
        match live.recv().await.unwrap() {
            AgentEvent::AssistantText(text) if text == "waiting on job" => break,
            AgentEvent::Error(text) => panic!("turn failed: {text}"),
            _ => {}
        }
    }
    wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)).await;
    handle.continue_goal(None);
    let waiting = wait_for_continuation(&handle, |continuation| {
        continuation.state == crate::agent::GoalContinuationState::Waiting
    })
    .await;
    assert_eq!(
        waiting.state,
        crate::agent::GoalContinuationState::Waiting,
        "precondition: the armed driver waits on its owned background job: {waiting:?}"
    );
    handle.cancel();
    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await
    .expect("cancel at idle must finalize immediately without waiting for the job");
    assert_eq!(finished, SessionStatus::Finished(SessionResult::Cancelled));
    drop(handle);
    task.join().await.unwrap();
    let entries = SessionStore::Jsonl
        .load(temp.path(), session)
        .await
        .unwrap()
        .entries;
    let fact = entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            SessionEntry::GoalContinuation { continuation } => Some(continuation.clone()),
            _ => None,
        })
        .expect("the sync cancel stop fact must be flushed before Finished");
    assert_eq!(fact.state, crate::agent::GoalContinuationState::Stopped);
    assert_eq!(fact.reason.as_deref(), Some("cancelled"));
    let calls2 = Arc::new(Mutex::new(Vec::new()));
    let mut agent2 = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: calls2.clone(),
        }),
        vec![Box::new(KeepAliveTool { sender: None })],
    );
    agent2.restore_history(entries);
    let (runner2, handle2) = SessionRunner::new(
        agent2,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
    );
    let restored = handle2.goal_continuation();
    assert_eq!(restored.state, crate::agent::GoalContinuationState::Stopped);
    assert_eq!(restored.reason.as_deref(), Some("cancelled"));
    let task2 = runner2.start(None);
    let mut status2 = handle2.status();
    wait_for_status(&mut status2, |status| matches!(status, SessionStatus::Idle)).await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        calls2.lock().unwrap().is_empty(),
        "a restart restores the cancelled reason, not a continuation permission"
    );
    drop(handle2);
    task2.join().await.unwrap();
}

/// #127 blocker 4: an automatic token-budget Goal turn whose model-requested
/// compaction exhausts the cap must stop and persist that stop fact before a
/// queued (invalid) Goal maintenance command is handed off. Otherwise the
/// session lands in Idle still Armed at remaining=0.
#[tokio::test]
async fn oracle127_requested_compaction_token_exhaustion_stops_before_queued_goal() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let session = "oracle127-exhaustion-goal-handoff";
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: VecDeque::from(vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "compact".into(),
                            name: "request_compaction".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage {
                        input_tokens: 0,
                        output_tokens: 0,
                        ..Usage::default()
                    }),
                ),
                (
                    assistant_reply("exhausting summary"),
                    Some(Usage {
                        input_tokens: 0,
                        output_tokens: 10,
                        ..Usage::default()
                    }),
                ),
                (
                    assistant_reply("unexpected automatic goal request"),
                    Some(Usage::default()),
                ),
            ]),
            block_call: 2,
            entered: entered.clone(),
            release: release.clone(),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(None);
    let mut status = handle.status();
    handle.continue_goal(crate::agent::GoalContinuationBudget::Tokens(10));
    wait_for_notify(&entered, "gated requested compaction").await;
    assert!(handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Resume)));
    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::Error(text) if text.contains("cannot resume")),
    )
    .await;
    wait_for_status(&mut status, |status| matches!(status, SessionStatus::Idle)).await;
    let stopped = handle.goal_continuation();
    assert_eq!(
        stopped.state,
        crate::agent::GoalContinuationState::Stopped,
        "exhaustion during the accepted compaction must stop before queued FIFO handoff"
    );
    assert_eq!(stopped.reason.as_deref(), Some("token budget exhausted"));
    assert_eq!(stopped.remaining, Some(0));
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "only the initial Goal request and the already-accepted compaction may run"
    );
    assert!(
        !handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "unexpected automatic goal request"
        )),
        "the exhausted driver must not issue another automatic Goal request"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), session)
        .await
        .unwrap()
        .entries;
    let fact = entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            SessionEntry::GoalContinuation { continuation } => Some(continuation.clone()),
            _ => None,
        })
        .expect("the stop fact must be durable");
    assert_eq!(fact.state, crate::agent::GoalContinuationState::Stopped);
    assert_eq!(fact.reason.as_deref(), Some("token budget exhausted"));
    assert_eq!(fact.remaining, Some(0));
    drop(handle);
    task.join().await.unwrap();
}

async fn oracle127_ordinary_requested_compaction_goal_command_resumes(
    action: crate::agent::GoalAction,
    session: &str,
) {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: VecDeque::from(vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "compact".into(),
                            name: "request_compaction".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("ordinary requested compaction summary"),
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("ordinary final answer"),
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("unexpected extra goal request"),
                    Some(Usage::default()),
                ),
            ]),
            block_call: 2,
            entered: entered.clone(),
            release: release.clone(),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(Some("ordinary prompt".into()));
    wait_for_notify(&entered, "gated ordinary requested compaction").await;
    assert!(handle.goal_command(GoalCommand::Action(action.clone())));
    release.notify_one();
    match action {
        crate::agent::GoalAction::Pause => {
            wait_for_goal(&handle, |goal| {
                goal.map(|goal| goal.status) == Some(GoalStatus::Paused)
            })
            .await;
        }
        crate::agent::GoalAction::Resume => {
            wait_for_log_event(
                &handle,
                |event| matches!(event, AgentEvent::Error(text) if text.contains("cannot resume")),
            )
            .await;
        }
        other => panic!("unexpected action: {other:?}"),
    }
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    assert!(
        handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "ordinary final answer"
        )),
        "the queued Goal command must not drop the ordinary turn's final answer"
    );
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "ordinary tool call, requested compaction, then the ordinary final answer; no Goal request"
        );
        assert!(
            calls[2].iter().any(|message| matches!(
                message,
                Message::User { content, .. } if content == "ordinary prompt"
            )),
            "the resumed request belongs to the ordinary user turn: {:?}",
            calls[2]
        );
        assert!(
            calls[2].iter().all(|message| !matches!(
                message,
                Message::User { content, .. } if content.starts_with("[goal continuation]")
            )),
            "the resumed request must not be a Goal automatic request: {:?}",
            calls[2]
        );
    }
    assert!(
        !handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "unexpected extra goal request"
        )),
        "no automatic Goal request may follow the ordinary final answer"
    );
    drop(handle);
    task.join().await.unwrap();
}

#[tokio::test]
async fn oracle127_ordinary_requested_compaction_queued_pause_still_answers() {
    oracle127_ordinary_requested_compaction_goal_command_resumes(
        crate::agent::GoalAction::Pause,
        "oracle127-ordinary-compact-pause",
    )
    .await;
}

#[tokio::test]
async fn oracle127_ordinary_requested_compaction_queued_invalid_resume_still_answers() {
    oracle127_ordinary_requested_compaction_goal_command_resumes(
        crate::agent::GoalAction::Resume,
        "oracle127-ordinary-compact-resume",
    )
    .await;
}

/// A real prompt queued behind a Goal maintenance command during an ordinary
/// model-requested compaction keeps priority: the prompt owns the next user
/// turn and no synthetic Goal request precedes or replaces it.
#[tokio::test]
async fn oracle127_ordinary_requested_compaction_goal_command_keeps_prompt_priority() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let session = "oracle127-ordinary-compact-prompt-priority";
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: VecDeque::from(vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "compact".into(),
                            name: "request_compaction".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("ordinary prompt priority summary"),
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("real prompt answer"),
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("unexpected extra goal request"),
                    Some(Usage::default()),
                ),
            ]),
            block_call: 2,
            entered: entered.clone(),
            release: release.clone(),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(Some("ordinary prompt".into()));
    wait_for_notify(&entered, "gated ordinary requested compaction").await;
    assert!(handle.goal_command(GoalCommand::Action(crate::agent::GoalAction::Pause)));
    handle.prompt("real prompt");
    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "real prompt answer"),
    )
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "ordinary tool call, requested compaction, then the real prompt turn"
        );
        assert!(
            calls[2].iter().any(|message| matches!(
                message,
                Message::User { content, .. } if content == "real prompt"
            )),
            "the queued real prompt owns the next request: {:?}",
            calls[2]
        );
    }
    assert!(matches!(handle.goal(), Some(goal) if goal.status == GoalStatus::Paused));
    assert!(
        !handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "unexpected extra goal request"
        )),
        "no automatic Goal request may run before the real prompt"
    );
    drop(handle);
    task.join().await.unwrap();
}

/// #127 follow-up: an ordinary tool turn whose requested compaction completes
/// must still deliver its final answer when a `/goal continue` queued during
/// that compaction is rejected for lack of an active goal.
#[tokio::test]
async fn oracle127_ordinary_requested_compaction_rejected_continue_still_answers() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let session = "oracle127-ordinary-compact-rejected-continue";
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: VecDeque::from(vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "compact".into(),
                            name: "request_compaction".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("rejected continue summary"),
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("ordinary answer after rejected continue"),
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("unexpected goal request without an active goal"),
                    Some(Usage::default()),
                ),
            ]),
            block_call: 2,
            entered: entered.clone(),
            release: release.clone(),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("ordinary prompt without goal".into()));
    wait_for_notify(&entered, "gated ordinary requested compaction").await;
    assert!(handle.continue_goal(crate::agent::GoalContinuationBudget::Turns(1)));
    release.notify_one();
    wait_for_log_event(&handle, |event| {
        matches!(
            event,
            AgentEvent::Error(text) if text.contains("goal continuation requires an active goal")
        )
    })
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    assert!(
        handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "ordinary answer after rejected continue"
        )),
        "rejecting the queued Continue must not drop the ordinary final answer"
    );
    let continuation = handle.goal_continuation();
    assert_eq!(continuation.state, crate::agent::GoalContinuationState::Off);
    assert!(handle.goal().is_none());
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "ordinary tool call, requested compaction, then the ordinary final answer"
        );
        assert!(
            calls[2].iter().any(|message| matches!(
                message,
                Message::User { content, .. } if content == "ordinary prompt without goal"
            )),
            "the resumed request belongs to the ordinary user turn: {:?}",
            calls[2]
        );
        assert_eq!(
            notices_in_request(&calls[2]),
            0,
            "the ordinary resumed request must not carry a Goal turn notice"
        );
    }
    assert!(
        !handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "unexpected goal request without an active goal"
        )),
        "a rejected Continue must not fabricate an automatic Goal request"
    );
    drop(handle);
    task.join().await.unwrap();
}

/// #127 follow-up: a valid Continue(1r) queued during an ordinary turn's
/// requested compaction must arm the driver without replacing that turn: the
/// ordinary final answer runs first (no Goal notice, no budget charge), then
/// exactly one automatic Goal turn runs and spends the single turn.
#[tokio::test]
async fn oracle127_ordinary_requested_compaction_continue_answers_then_runs_goal_once() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let session = "oracle127-ordinary-compact-continue";
    let mut agent = Agent::new(
        Box::new(GatedContextCaptureModel {
            replies: VecDeque::from(vec![
                (
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "compact".into(),
                            name: "request_compaction".into(),
                            arguments: "{}".into(),
                        }],
                        reasoning: None,
                    },
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("ordinary continue summary"),
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("ordinary answer before automatic goal"),
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("automatic goal answer"),
                    Some(Usage::default()),
                ),
                (
                    assistant_reply("unexpected second automatic goal answer"),
                    Some(Usage::default()),
                ),
            ]),
            block_call: 2,
            entered: entered.clone(),
            release: release.clone(),
            calls: calls.clone(),
            call_count: 0,
        }),
        vec![
            Box::new(crate::tools::RequestCompaction),
            Box::new(KeepAliveTool { sender: None }),
        ],
    );
    history_for_compaction(&mut agent);
    let (runner, handle) = SessionRunner::new_with_bootstrap(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
        SessionBootstrap {
            recovery_tasks: vec![],
            legacy: false,
            initial_entries: vec![test_goal_entry()],
        },
    )
    .await
    .unwrap();
    let task = runner.start(Some("ordinary prompt with active goal".into()));
    wait_for_notify(&entered, "gated ordinary requested compaction").await;
    assert!(handle.continue_goal(crate::agent::GoalContinuationBudget::Turns(1)));
    release.notify_one();
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    let snapshot = handle.snapshot();
    assert!(
        snapshot.iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "ordinary answer before automatic goal"
        )),
        "the ordinary turn must finish before the automatic Goal turn"
    );
    assert!(
        snapshot.iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "automatic goal answer"
        )),
        "the valid Continue must start one automatic Goal turn after the ordinary answer"
    );
    assert!(
        !snapshot.iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "unexpected second automatic goal answer"
        )),
        "1r must allow exactly one automatic Goal turn"
    );
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            4,
            "ordinary tool call, requested compaction, ordinary final answer, then one Goal turn"
        );
        assert!(
            calls[2].iter().any(|message| matches!(
                message,
                Message::User { content, .. } if content == "ordinary prompt with active goal"
            )),
            "the third request belongs to the ordinary user turn: {:?}",
            calls[2]
        );
        assert_eq!(
            notices_in_request(&calls[2]),
            0,
            "the ordinary resumed request must not be polluted by a Goal notice"
        );
        assert_eq!(
            notices_in_request(&calls[3]),
            1,
            "the one fresh automatic Goal turn carries exactly one Goal notice"
        );
    }
    let continuation = wait_for_continuation(&handle, |c| {
        c.state == crate::agent::GoalContinuationState::Stopped
    })
    .await;
    assert_eq!(
        continuation.unit,
        Some(crate::agent::GoalContinuationUnit::Turns)
    );
    assert_eq!(continuation.total, Some(1));
    assert_eq!(continuation.remaining, Some(0));
    assert_eq!(continuation.reason.as_deref(), Some("turn limit reached"));
    assert_eq!(
        goal_notice_history(temp.path(), session).await.len(),
        1,
        "exactly one durable Goal turn notice is written"
    );
    drop(handle);
    task.join().await.unwrap();
}

// ---- Audio attachments (user-selected files on a Responses-wire model) ----

/// `ScriptedContextCaptureModel` that reports audio support, so tests can
/// exercise the audio-attachment path (the runner strips/rejects audio on a
/// model whose wire cannot carry `input_audio`).
struct AudioScriptedContextCaptureModel(ScriptedContextCaptureModel);

#[async_trait]
impl Model for AudioScriptedContextCaptureModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.0.complete(messages, tools, on_delta).await
    }

    fn supports_audio(&self) -> bool {
        true
    }
}

fn audio_part(hash: &str) -> crate::agent::AudioPart {
    crate::agent::AudioPart {
        hash: hash.into(),
        mime: "audio/wav".into(),
        format: Some("audio/wav".into()),
    }
}

/// Next durable `Error` event from a live subscription, with a bounded wait.
async fn next_error_event(live: &mut tokio::sync::broadcast::Receiver<AgentEvent>) -> String {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match live.recv().await {
                Ok(AgentEvent::Error(text)) => return text,
                Ok(_) => {}
                Err(error) => panic!("event stream ended before the expected error: {error}"),
            }
        }
    })
    .await
    .expect("a durable error must surface")
}

#[tokio::test]
async fn prompt_with_audio_rides_on_the_committed_user_message() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(AudioScriptedContextCaptureModel(
            ScriptedContextCaptureModel {
                replies: vec![(assistant_reply("heard"), None)].into(),
                calls: calls.clone(),
            },
        )),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "attach-audio".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    handle.prompt_with_media("listen", Vec::new(), vec![audio_part("hash-a")]);
    let mut prompts = Vec::new();
    loop {
        if let AgentEvent::UserPrompt { text, audios, .. } = live.recv().await.unwrap() {
            prompts.push((text, audios));
            break;
        }
    }
    assert_eq!(
        prompts,
        vec![("listen".to_owned(), vec![audio_part("hash-a")])]
    );
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("heard".into())))
    );
    task.join().await.unwrap();
    // The persisted row carries only the reference (hash + MIME + format).
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "attach-audio")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { audios, .. }
        } if *audios == vec![audio_part("hash-a")]
    )));
    let calls = calls.lock().unwrap();
    let user = calls[0]
        .iter()
        .find_map(|message| match message {
            Message::User {
                content, audios, ..
            } => Some((content.clone(), audios.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(user.0, "listen");
    assert_eq!(user.1, vec![audio_part("hash-a")]);
}

#[tokio::test]
async fn audio_prompt_deferred_on_wire_without_audio_support_keeps_attachment_and_error() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: vec![(assistant_reply("answered"), None)].into(),
            calls: calls.clone(),
        }),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "reject-audio".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    // Admission refuses explicitly (Web/REPL submit path): not accepted,
    // the user keeps their attachment.
    match handle.submit_prompt_with_media("listen".into(), Vec::new(), vec![audio_part("hash-x")]) {
        PromptSubmission::Invalid(detail) => {
            assert!(detail.contains("不支持音频"), "{detail}")
        }
        other => panic!("expected Invalid, got {other:?}"),
    }
    // The fire-and-forget path is filtered at commit: a durable Error names
    // the retained attachment hash, no model call is made, the prompt is not
    // committed as a message, and the session survives.
    handle.prompt_with_media("listen", Vec::new(), vec![audio_part("hash-y")]);
    let deferral = next_error_event(&mut live).await;
    assert!(deferral.contains("不支持音频"), "{deferral}");
    assert!(deferral.contains("hash-y"), "{deferral}");
    assert!(deferral.contains("已保留"), "{deferral}");
    // FinishWhenIdle ends the session while the prompt is still held: the
    // shared terminal boundary (finalize_when_idle) must emit a SECOND,
    // clearly-terminal durable+live error naming the hash — never a silent
    // drop and never a fake UserPrompt/model run.
    let terminal = next_error_event(&mut live).await;
    assert!(terminal.contains("未发送"), "{terminal}");
    assert!(terminal.contains("hash-y"), "{terminal}");
    assert!(terminal.contains("无法重试"), "{terminal}");
    assert!(terminal.contains("会话已结束"), "{terminal}");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await
    .expect("the turn must finish");
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(None))
    );
    task.join().await.unwrap();
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "reject-audio")
        .await
        .unwrap();
    assert!(loaded.entries.iter().all(|entry| !matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, audios, .. }
        } if content == "listen" || !audios.is_empty()
    )));
    // Exactly two durable Error rows: the deferral (retained, retry hint)
    // and the terminal one (never sent, cannot retry) — no duplicates.
    let errors: Vec<_> = loaded
        .entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Error { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors[0].contains("不支持音频")
            && errors[0].contains("hash-y")
            && errors[0].contains("已保留")
    );
    assert!(
        errors[1].contains("未发送")
            && errors[1].contains("hash-y")
            && errors[1].contains("无法重试")
            && errors[1].contains("会话已结束")
    );
    assert!(
        calls.lock().unwrap().is_empty(),
        "no provider request may run"
    );
}

#[tokio::test]
async fn deferred_audio_prompt_reports_terminal_error_when_session_closes() {
    // WaitForInput variant: a held audio prompt survives at Idle, and when
    // the last handle closes (Closed termination) the terminal boundary
    // still records a durable + live Error naming the attachment hash; no
    // provider call and no committed User message may appear.
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: Vec::new().into(),
            calls: calls.clone(),
        }),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "close-audio".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    handle.prompt_with_media("listen", Vec::new(), vec![audio_part("close-hash")]);
    let deferral = next_error_event(&mut live).await;
    assert!(
        deferral.contains("已保留") && deferral.contains("close-hash"),
        "{deferral}"
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .expect("held prompt returns the session to Idle");
    assert!(calls.lock().unwrap().is_empty());

    // Closing the last command handle terminates the idle WaitForInput
    // runner as Closed; the held prompt must be flushed with a terminal
    // Error BEFORE Finished.
    drop(handle);
    let terminal = next_error_event(&mut live).await;
    assert!(terminal.contains("未发送"), "{terminal}");
    assert!(terminal.contains("close-hash"), "{terminal}");
    assert!(terminal.contains("无法重试"), "{terminal}");
    assert!(terminal.contains("连接已关闭"), "{terminal}");
    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await
    .expect("session must finish Closed");
    assert_eq!(finished, SessionStatus::Finished(SessionResult::Closed));
    tokio::time::timeout(std::time::Duration::from_secs(10), task.join())
        .await
        .expect("runner task should finish")
        .unwrap();

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "close-audio")
        .await
        .unwrap();
    let errors: Vec<_> = loaded
        .entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Error { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors[0].contains("已保留") && errors[0].contains("close-hash"));
    assert!(
        errors[1].contains("未发送")
            && errors[1].contains("close-hash")
            && errors[1].contains("无法重试")
            && errors[1].contains("连接已关闭")
    );
    assert!(loaded.entries.iter().all(|entry| !matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { audios, .. }
        } if !audios.is_empty()
    )));
    assert!(
        calls.lock().unwrap().is_empty(),
        "no provider request may run for a deferred prompt"
    );
}

#[tokio::test]
async fn queued_audio_prompt_survives_model_switch_and_commits_after_audio_model_returns() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let audio_calls = Arc::new(Mutex::new(Vec::new()));
    let chat_calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(AudioScriptedContextCaptureModel(
            ScriptedContextCaptureModel {
                replies: vec![
                    (blocking_tool_call("call-block", "blocker"), None),
                    (assistant_reply("audio answer"), None),
                ]
                .into(),
                calls: audio_calls.clone(),
            },
        )),
        vec![Box::new(BlockingNoopTool {
            entered: entered.clone(),
            release: release.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "switch-audio".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let _task = runner.start(Some("start".into()));
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("the blocking tool must run");

    // Enqueue audio while the installed model supports it...
    let audio = audio_part("switch-audio-hash");
    assert_eq!(
        handle.submit_prompt_with_media("listen".into(), Vec::new(), vec![audio.clone()]),
        PromptSubmission::Queued
    );
    // ...then switch to a model whose wire cannot carry audio before the
    // queued prompt is consumed.
    handle.switch_model(
        "chat-model",
        Box::new(ScriptedContextCaptureModel {
            replies: Vec::new().into(),
            calls: chat_calls.clone(),
        }),
        None,
    );
    release.notify_one();

    // The queued prompt is NOT consumed silently: a durable Error names the
    // retained attachment, the chat model is never called, and the session
    // returns to Idle with the prompt still held.
    let error_text = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let AgentEvent::Error(text) = live.recv().await.unwrap() {
                return text;
            }
        }
    })
    .await
    .expect("the deferred audio prompt must surface a durable error");
    assert!(error_text.contains("不支持音频"), "{error_text}");
    assert!(error_text.contains("switch-audio-hash"), "{error_text}");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .expect("session must return to Idle with the prompt held");
    assert!(
        chat_calls.lock().unwrap().is_empty(),
        "the non-audio model must not receive a provider request"
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "switch-audio")
        .await
        .unwrap();
    assert!(loaded.entries.iter().all(|entry| !matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { audios, .. }
        } if !audios.is_empty()
    )));
    // Admission for a NEW audio prompt is explicitly refused under the chat
    // model, so nothing else can be accepted while unsupported.
    match handle.submit_prompt_with_media("again".into(), Vec::new(), vec![audio.clone()]) {
        PromptSubmission::Invalid(detail) => assert!(detail.contains("不支持音频"), "{detail}"),
        other => panic!("expected Invalid, got {other:?}"),
    }

    // Switching back to an audio-capable wire safely re-queues the held
    // prompt; it is consumed with the ORIGINAL references and the model sees
    // them.
    handle.switch_model(
        "audio-model",
        Box::new(AudioScriptedContextCaptureModel(
            ScriptedContextCaptureModel {
                replies: vec![(assistant_reply("audio answer"), None)].into(),
                calls: audio_calls.clone(),
            },
        )),
        None,
    );
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let AgentEvent::AssistantText(text) = live.recv().await.unwrap() {
                return text;
            }
        }
    })
    .await
    .expect("the requeued audio prompt must run after the switch");
    assert_eq!(answer, "audio answer");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .expect("second turn must return to Idle");

    // History keeps the reference, and the earlier deferral error stays
    // durable (nothing silently dropped).
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "switch-audio")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, audios, .. }
        } if content == "listen" && *audios == vec![audio.clone()]
    )));
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Error { text } if text.contains("switch-audio-hash")
    )));
    // The audio model's request carried the original reference.
    let calls = audio_calls.lock().unwrap();
    assert_eq!(calls.len(), 2, "tool round + audio turn");
    assert!(calls[1].iter().any(|message| matches!(
        message,
        Message::User { content, audios, .. }
            if content == "listen" && *audios == vec![audio.clone()]
    )));
}

#[tokio::test]
async fn queued_audio_prompt_commits_only_when_consumed_and_labels_the_queue() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(AudioScriptedContextCaptureModel(
            ScriptedContextCaptureModel {
                replies: vec![
                    (blocking_tool_call("call-block", "blocker"), None),
                    (assistant_reply("audio answer"), None),
                ]
                .into(),
                calls: calls.clone(),
            },
        )),
        vec![Box::new(BlockingNoopTool {
            entered: entered.clone(),
            release: release.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "web-audio-queue".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, _live, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("the blocking tool must run");

    let audio = audio_part("queued-audio");
    assert_eq!(
        handle.submit_prompt_with_media(String::new(), Vec::new(), vec![audio.clone()]),
        PromptSubmission::Queued
    );
    let snapshot = handle.snapshot();
    assert!(
        snapshot.iter().any(
            |event| matches!(event, AgentEvent::PromptQueued(label) if label.contains("audio"))
        ),
        "audio-only queue row must not be blank: {snapshot:?}"
    );
    assert!(
        snapshot.iter().all(|event| !matches!(
            event,
            AgentEvent::UserPrompt { audios, .. } if !audios.is_empty()
        )),
        "a queued audio prompt must not be projected before consumption"
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "web-audio-queue")
        .await
        .unwrap();
    assert!(
        loaded.entries.iter().all(|entry| !matches!(
            entry,
            SessionEntry::Message {
                message: Message::User { audios, .. }
            } if !audios.is_empty()
        )),
        "a queued audio prompt must not be persisted before consumption"
    );

    release.notify_one();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))),
    )
    .await
    .expect("the queued audio prompt turn must finish");
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("audio answer".into())))
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), task.join())
        .await
        .expect("runner task should finish")
        .unwrap();

    let snapshot = handle.snapshot();
    let consumed_at = snapshot
        .iter()
        .position(|event| matches!(event, AgentEvent::PromptConsumed))
        .expect("queued prompt consumed");
    let prompt_at = snapshot
        .iter()
        .position(|event| {
            matches!(event, AgentEvent::UserPrompt { text, audios , ..}
                if text.is_empty() && *audios == vec![audio.clone()])
        })
        .expect("consumed audio UserPrompt");
    assert!(consumed_at < prompt_at);
}

// ── tool audio / video attachments and model filtering ───────────────

fn runner_video_part(hash: &str) -> crate::video::VideoPart {
    crate::video::VideoPart {
        hash: hash.into(),
        mime: "video/mp4".into(),
    }
}

struct MediaScriptedContextCaptureModel {
    inner: ScriptedContextCaptureModel,
    vision: bool,
    audio: bool,
}

#[async_trait]
impl Model for MediaScriptedContextCaptureModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.inner.complete(messages, tools, on_delta).await
    }

    fn supports_vision(&self) -> bool {
        self.vision
    }

    fn supports_audio(&self) -> bool {
        self.audio
    }
}

struct MediaToolSpecModel {
    replies: VecDeque<(AssistantMessage, Option<Usage>)>,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    tools: Arc<Mutex<Vec<Vec<String>>>>,
    vision: bool,
    audio: bool,
}

#[async_trait]
impl Model for MediaToolSpecModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        tools: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(messages.to_vec());
        self.tools
            .lock()
            .unwrap()
            .push(tools.iter().map(|tool| tool.name.clone()).collect());
        Ok(self.replies.pop_front().expect("unexpected model call"))
    }

    fn supports_vision(&self) -> bool {
        self.vision
    }

    fn supports_audio(&self) -> bool {
        self.audio
    }
}

struct RunnerAudioTool {
    audios: Vec<crate::agent::AudioPart>,
}

#[async_trait]
impl Tool for RunnerAudioTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_audio".into(),
            description: "audio marker".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }

    fn requires_audio(&self) -> bool {
        true
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput {
            content: "[audio read: clip.wav]".into(),
            images: Vec::new(),
            audios: self.audios.clone(),
            background_started: false,
        })
    }
}

#[test]
fn entry_event_projects_user_videos_and_tool_audios_for_durable_replay() {
    let videos = vec![runner_video_part("vid-1")];
    let video_entry = SessionEntry::Message {
        message: Message::User {
            content: "watch".into(),
            images: vec![],
            audios: vec![],
            videos: videos.clone(),
        },
    };
    assert!(matches!(
        entry_event(&video_entry),
        Some(AgentEvent::UserPrompt { text, videos: projected, .. })
            if text == "watch" && projected == videos
    ));
    let audios = vec![audio_part("aud-1")];
    let audio_entry = SessionEntry::Message {
        message: Message::Tool {
            call_id: "call-audio-replay".into(),
            name: "read_audio".into(),
            content: "persisted audio result".into(),
            images: vec![],
            audios: audios.clone(),
            is_error: false,
            synthetic: false,
        },
    };
    assert!(matches!(
        entry_event(&audio_entry),
        Some(AgentEvent::ToolResult {
            is_error: false,
            content,
            audios: projected,
            call_id: Some(call_id),
            ..
        }) if content == "persisted audio result"
            && call_id == "call-audio-replay"
            && projected == audios
    ));
}

#[tokio::test]
async fn prompt_with_attachments_commits_video_only_prompt_and_replays() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: vec![(assistant_reply("seen"), None)].into(),
                calls: calls.clone(),
            },
            vision: true,
            audio: false,
        }),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "video-only".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(None);
    let video = runner_video_part("video-only-hash");
    assert_eq!(
        handle.submit_prompt_with_attachments(
            String::new(),
            Vec::new(),
            Vec::new(),
            vec![video.clone()]
        ),
        PromptSubmission::Queued
    );
    let mut prompts = Vec::new();
    loop {
        if let AgentEvent::UserPrompt { text, videos, .. } = live.recv().await.unwrap() {
            prompts.push((text, videos));
            break;
        }
    }
    assert_eq!(prompts, vec![(String::new(), vec![video.clone()])]);
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("seen".into())))
    );
    task.join().await.unwrap();
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "video-only")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, videos, .. }
        } if content.is_empty() && *videos == vec![video.clone()]
    )));
    let model_calls = calls.lock().unwrap();
    assert!(model_calls[0].iter().any(|message| matches!(
        message,
        Message::User { videos, .. } if *videos == vec![video.clone()]
    )));
    drop(model_calls);

    let mut replay_agent = Agent::new(
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: VecDeque::new(),
                calls: Arc::new(Mutex::new(Vec::new())),
            },
            vision: true,
            audio: false,
        }),
        vec![],
    );
    replay_agent.restore_history(loaded.entries);
    let (_replay_runner, replay_handle) = SessionRunner::new(
        replay_agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "video-only".into(),
        IdlePolicy::WaitForInput,
    );
    assert!(replay_handle.snapshot().iter().any(|event| matches!(
        event,
        AgentEvent::UserPrompt { videos, .. } if *videos == vec![video.clone()]
    )));
}

#[tokio::test]
async fn submit_prompt_with_attachments_requires_vision() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: calls.clone(),
        }),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "video-gate".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(None);
    match handle.submit_prompt_with_attachments(
        "watch".into(),
        Vec::new(),
        Vec::new(),
        vec![runner_video_part("gate-hash")],
    ) {
        PromptSubmission::Invalid(detail) => {
            assert!(detail.contains("video input"), "{detail}");
            assert!(detail.contains("vision"), "{detail}");
        }
        other => panic!("expected Invalid, got {other:?}"),
    }
    assert!(calls.lock().unwrap().is_empty());
    drop(handle);
    let _ = task.join().await;
}

#[tokio::test]
async fn queued_video_prompt_survives_model_switch_and_commits_after_vision_returns() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let vision_calls = Arc::new(Mutex::new(Vec::new()));
    let non_vision_calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: vec![(blocking_tool_call("call-block", "blocker"), None)].into(),
                calls: vision_calls.clone(),
            },
            vision: true,
            audio: false,
        }),
        vec![Box::new(BlockingNoopTool {
            entered: entered.clone(),
            release: release.clone(),
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "switch-video".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let _task = runner.start(Some("start".into()));
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("the blocking tool must run");

    let video = runner_video_part("switch-video-hash");
    assert_eq!(
        handle.submit_prompt_with_attachments(
            "watch".into(),
            Vec::new(),
            Vec::new(),
            vec![video.clone()]
        ),
        PromptSubmission::Queued
    );
    handle.switch_model(
        "non-vision",
        Box::new(ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: non_vision_calls.clone(),
        }),
        None,
    );
    release.notify_one();

    let error_text = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let AgentEvent::Error(text) = live.recv().await.unwrap() {
                return text;
            }
        }
    })
    .await
    .expect("the deferred video prompt must surface a durable error");
    assert!(error_text.contains("不支持视频"), "{error_text}");
    assert!(error_text.contains("switch-video-hash"), "{error_text}");
    assert!(error_text.contains("已保留"), "{error_text}");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .expect("session must return to Idle with the video prompt held");
    assert!(non_vision_calls.lock().unwrap().is_empty());
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "switch-video")
        .await
        .unwrap();
    assert!(loaded.entries.iter().all(|entry| !matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { videos, .. }
        } if !videos.is_empty()
    )));
    match handle.submit_prompt_with_attachments(
        "again".into(),
        Vec::new(),
        Vec::new(),
        vec![video.clone()],
    ) {
        PromptSubmission::Invalid(detail) => assert!(detail.contains("不支持视频"), "{detail}"),
        other => panic!("expected Invalid, got {other:?}"),
    }

    handle.switch_model(
        "vision-again",
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: vec![(assistant_reply("video answer"), None)].into(),
                calls: vision_calls.clone(),
            },
            vision: true,
            audio: false,
        }),
        None,
    );
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let AgentEvent::AssistantText(text) = live.recv().await.unwrap() {
                return text;
            }
        }
    })
    .await
    .expect("the requeued video prompt must run after the switch");
    assert_eq!(answer, "video answer");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .expect("second turn must return to Idle");

    let loaded = SessionStore::Jsonl
        .load(temp.path(), "switch-video")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, videos, .. }
        } if content == "watch" && *videos == vec![video.clone()]
    )));
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Error { text } if text.contains("switch-video-hash")
    )));
    let calls = vision_calls.lock().unwrap();
    assert_eq!(calls.len(), 2, "blocking tool round + video turn");
    assert!(calls[1].iter().any(|message| matches!(
        message,
        Message::User { content, videos, .. }
            if content.starts_with("watch") && *videos == vec![video.clone()]
    )));
}

#[tokio::test]
async fn runner_commits_tool_audio_and_strips_non_audio_requests() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let audio = audio_part("runner-tool-audio");
    let agent = Agent::new(
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: vec![
                    (
                        AssistantMessage {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "call-audio".into(),
                                name: "read_audio".into(),
                                arguments: "{}".into(),
                            }],
                            reasoning: None,
                        },
                        None,
                    ),
                    (assistant_reply("done"), None),
                ]
                .into(),
                calls: calls.clone(),
            },
            vision: false,
            audio: true,
        }),
        vec![Box::new(RunnerAudioTool {
            audios: vec![audio.clone()],
        })],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "runner-audio".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, mut live, mut status) = handle.attach();
    let task = runner.start(Some("listen".into()));
    let mut results = Vec::new();
    loop {
        if let AgentEvent::ToolResult {
            audios, content, ..
        } = live.recv().await.unwrap()
        {
            results.push((content, audios));
            break;
        }
    }
    assert_eq!(
        results,
        vec![("[audio read: clip.wav]".into(), vec![audio.clone()])]
    );
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "runner-audio")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool { audios, .. }
        } if *audios == vec![audio.clone()]
    )));
    let model_calls = calls.lock().unwrap();
    assert_eq!(model_calls.len(), 2);
    assert!(model_calls[1].iter().any(|message| matches!(
        message,
        Message::Tool { audios, .. } if *audios == vec![audio.clone()]
    )));
}

#[tokio::test]
async fn runner_refreshes_tool_specs_after_mid_turn_model_switch() {
    let temp = tempfile::tempdir().unwrap();
    let first_calls = Arc::new(Mutex::new(Vec::new()));
    let first_tools = Arc::new(Mutex::new(Vec::new()));
    let second_calls = Arc::new(Mutex::new(Vec::new()));
    let second_tools = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let agent = Agent::new(
        Box::new(MediaToolSpecModel {
            replies: vec![(blocking_tool_call("call-block", "blocker"), None)].into(),
            calls: first_calls.clone(),
            tools: first_tools.clone(),
            vision: false,
            audio: false,
        }),
        vec![
            Box::new(BlockingNoopTool {
                entered: entered.clone(),
                release: release.clone(),
            }),
            Box::new(RunnerAudioTool {
                audios: vec![audio_part("unused")],
            }),
        ],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "spec-switch".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let (_, _live, mut status) = handle.attach();
    let task = runner.start(Some("start".into()));
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("the blocking tool must run");
    handle.switch_model(
        "audio-model",
        Box::new(MediaToolSpecModel {
            replies: vec![(assistant_reply("done"), None)].into(),
            calls: second_calls.clone(),
            tools: second_tools.clone(),
            vision: false,
            audio: true,
        }),
        None,
    );
    release.notify_one();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();
    assert!(
        !first_tools.lock().unwrap()[0]
            .iter()
            .any(|name| name == "read_audio"),
        "a non-audio model must not see read_audio"
    );
    assert!(
        second_tools.lock().unwrap()[0]
            .iter()
            .any(|name| name == "read_audio"),
        "the mid-turn switched audio model must see read_audio on the next round"
    );
    assert_eq!(second_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn mixed_image_audio_prompt_defers_whole_until_capabilities_return() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: VecDeque::new(),
                calls: calls.clone(),
            },
            vision: false,
            audio: true,
        }),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "mixed-defer".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let _task = runner.start(None);
    let image = image_part("mix-image-hash");
    let audio = audio_part("mix-audio-hash");
    handle.prompt_with_attachments("both", vec![image.clone()], vec![audio.clone()], Vec::new());
    let error = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let AgentEvent::Error(text) = live.recv().await.unwrap() {
                return text;
            }
        }
    })
    .await
    .expect("the mixed prompt must surface a durable deferral error");
    assert!(error.contains("不支持图片"), "{error}");
    assert!(error.contains("mix-image-hash"), "{error}");
    assert!(error.contains("已保留"), "{error}");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .expect("session must return to Idle with the whole prompt held");
    assert!(calls.lock().unwrap().is_empty());
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "mixed-defer")
        .await
        .unwrap();
    assert!(loaded.entries.iter().all(|entry| !matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { images, audios, .. }
        } if !images.is_empty() || !audios.is_empty()
    )));

    // Switching to a model with both capabilities releases the WHOLE prompt
    // (image and audio refs intact).
    handle.switch_model(
        "both-capabilities",
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: vec![(assistant_reply("done"), None)].into(),
                calls: calls.clone(),
            },
            vision: true,
            audio: true,
        }),
        None,
    );
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let AgentEvent::AssistantText(text) = live.recv().await.unwrap() {
                return text;
            }
        }
    })
    .await
    .expect("the deferred mixed prompt must run after the switch");
    assert_eq!(answer, "done");
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "mixed-defer")
        .await
        .unwrap();
    assert!(loaded.entries.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, images, audios, .. }
        } if content == "both"
            && *images == vec![image.clone()]
            && *audios == vec![audio.clone()]
    )));
    let calls = calls.lock().unwrap();
    assert!(calls[0].iter().any(|message| matches!(
        message,
        Message::User { images, audios, .. }
            if *images == vec![image.clone()] && *audios == vec![audio.clone()]
    )));
}

#[tokio::test]
async fn switch_back_releases_deferred_prompt_before_simultaneously_queued_prompt_fifo() {
    let temp = tempfile::tempdir().unwrap();
    let first_calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: VecDeque::new(),
                calls: first_calls.clone(),
            },
            vision: true,
            audio: false,
        }),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "switch-fifo".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let _task = runner.start(None);
    let audio = audio_part("fifo-audio-hash");
    handle.prompt_with_media("old-audio", Vec::new(), vec![audio.clone()]);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let AgentEvent::Error(_) = live.recv().await.unwrap() {
                break;
            }
        }
    })
    .await
    .expect("audio prompt must defer");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .expect("deferred audio prompt returns to Idle");

    let calls = Arc::new(Mutex::new(Vec::new()));
    // Both commands are queued BEFORE the idle runner gets to run again: the
    // switch restores audio capability and the new prompt arrives together.
    handle.switch_model(
        "audio-on",
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: vec![(assistant_reply("done"), None)].into(),
                calls: calls.clone(),
            },
            vision: true,
            audio: true,
        }),
        None,
    );
    handle.prompt("fresh");
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let AgentEvent::AssistantText(text) = live.recv().await.unwrap() {
                return text;
            }
        }
    })
    .await
    .expect("the relayed prompt batch must run");
    assert_eq!(answer, "done");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .expect("session returns to Idle");
    let snapshot = handle.snapshot();
    let prompts: Vec<(String, Vec<crate::agent::AudioPart>)> = snapshot
        .iter()
        .filter_map(|event| match event {
            AgentEvent::UserPrompt { text, audios, .. } => Some((text.clone(), audios.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        prompts,
        vec![
            ("old-audio".to_owned(), vec![audio.clone()]),
            ("fresh".to_owned(), Vec::new()),
        ],
        "deferred prompt must be released before the simultaneously queued prompt, FIFO"
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "switch-fifo")
        .await
        .unwrap();
    let committed: Vec<(String, Vec<crate::agent::AudioPart>)> = loaded
        .entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::User {
                    content, audios, ..
                },
            } => Some((content.clone(), audios.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        committed,
        vec![
            ("old-audio".to_owned(), vec![audio]),
            ("fresh".to_owned(), Vec::new()),
        ]
    );
}

#[tokio::test]
async fn double_switch_releases_deferred_prompts_in_original_fifo_order() {
    let temp = tempfile::tempdir().unwrap();
    let initial_calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: VecDeque::new(),
                calls: initial_calls.clone(),
            },
            vision: false,
            audio: false,
        }),
        vec![],
    );
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "double-switch-fifo".into(),
        IdlePolicy::WaitForInput,
    );
    let (_, mut live, mut status) = handle.attach();
    let _task = runner.start(None);
    let audio_a = audio_part("fifo-a");
    let audio_b = audio_part("fifo-b");
    let image_b = image_part("fifo-b-image");
    handle.prompt_with_media("A-audio", Vec::new(), vec![audio_a.clone()]);
    handle.prompt_with_attachments(
        "B-mixed",
        vec![image_b.clone()],
        vec![audio_b.clone()],
        Vec::new(),
    );
    let mut deferrals = 0;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while deferrals < 2 {
            if let AgentEvent::Error(_) = live.recv().await.unwrap() {
                deferrals += 1;
            }
        }
    })
    .await
    .expect("both deferred prompts must surface durable errors");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .expect("session returns to Idle holding both deferred prompts");
    assert!(initial_calls.lock().unwrap().is_empty());

    let final_calls = Arc::new(Mutex::new(Vec::new()));
    // Both switches are queued BEFORE the idle runner runs them in one drain:
    // first audio-only (releases A), then audio+vision (releases both B and
    // already-released A in the deferred queue's original order A then B).
    handle.switch_model(
        "audio-only",
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: VecDeque::new(),
                calls: Arc::new(Mutex::new(Vec::new())),
            },
            vision: false,
            audio: true,
        }),
        None,
    );
    handle.switch_model(
        "audio-vision",
        Box::new(MediaScriptedContextCaptureModel {
            inner: ScriptedContextCaptureModel {
                replies: vec![(assistant_reply("done"), None)].into(),
                calls: final_calls.clone(),
            },
            vision: true,
            audio: true,
        }),
        None,
    );
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let AgentEvent::AssistantText(text) = live.recv().await.unwrap() {
                return text;
            }
        }
    })
    .await
    .expect("the deferred prompt batch must run after the final switch");
    assert_eq!(answer, "done");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_status(&mut status, |s| matches!(s, SessionStatus::Idle)),
    )
    .await
    .expect("session returns to Idle");

    let snapshot = handle.snapshot();
    let prompt_texts: Vec<String> = snapshot
        .iter()
        .filter_map(|event| match event {
            AgentEvent::UserPrompt { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        prompt_texts,
        vec!["A-audio".to_owned(), "B-mixed".to_owned()],
        "double switch must preserve deferred prompt FIFO order A then B"
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "double-switch-fifo")
        .await
        .unwrap();
    let committed: Vec<(String, Vec<ImagePart>, Vec<crate::agent::AudioPart>)> = loaded
        .entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message {
                message:
                    Message::User {
                        content,
                        images,
                        audios,
                        ..
                    },
            } => Some((content.clone(), images.clone(), audios.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        committed,
        vec![
            ("A-audio".to_owned(), Vec::new(), vec![audio_a]),
            ("B-mixed".to_owned(), vec![image_b], vec![audio_b],),
        ]
    );
    assert_eq!(final_calls.lock().unwrap().len(), 1);
}

// ── deferred prompt release ordering across buffered + channel switches ──

fn runner_media_model(vision: bool, audio: bool) -> MediaScriptedContextCaptureModel {
    MediaScriptedContextCaptureModel {
        inner: ScriptedContextCaptureModel {
            replies: VecDeque::new(),
            calls: Arc::new(Mutex::new(Vec::new())),
        },
        vision,
        audio,
    }
}

fn runner_deferred_prompt(
    order: u64,
    text: &str,
    images: Vec<ImagePart>,
    audios: Vec<crate::agent::AudioPart>,
) -> PendingCommand {
    PendingCommand::Prompt {
        text: text.to_owned(),
        queued: false,
        images,
        audios,
        videos: Vec::new(),
        deferred_order: Some(order),
    }
}

fn pending_prompt_texts(runner: &SessionRunner) -> Vec<String> {
    runner
        .pending
        .iter()
        .filter_map(|command| match command {
            PendingCommand::Prompt { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn predeferred_runner(
    temp: &tempfile::TempDir,
    session: &str,
    mixed_first: bool,
) -> (SessionRunner, SessionHandle) {
    let agent = Agent::new(Box::new(runner_media_model(false, false)), vec![]);
    let (mut runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        session.into(),
        IdlePolicy::WaitForInput,
    );
    let (first_text, first_images, second_text, second_images) = if mixed_first {
        (
            "A-mixed",
            vec![image_part("fifo-a-image")],
            "B-audio",
            Vec::new(),
        )
    } else {
        (
            "A-audio",
            Vec::new(),
            "B-mixed",
            vec![image_part("fifo-b-image")],
        )
    };
    runner
        .deferred_media_prompts
        .push_back(runner_deferred_prompt(
            10,
            first_text,
            first_images,
            vec![audio_part("fifo-a-audio")],
        ));
    runner
        .deferred_media_prompts
        .push_back(runner_deferred_prompt(
            11,
            second_text,
            second_images,
            vec![audio_part("fifo-b-audio")],
        ));
    (runner, handle)
}

#[tokio::test]
async fn drain_releases_deferred_after_buffered_and_channel_switches_in_original_fifo() {
    let temp = tempfile::tempdir().unwrap();
    let (mut runner, handle) = predeferred_runner(&temp, "drain-fifo", false);
    // Channel switch: audio+vision.
    handle.switch_model(
        "channel-dual",
        Box::new(runner_media_model(true, true)),
        None,
    );
    // Buffered switch from the model-call wait: audio-only, applied in the
    // same `intake_after_operation` before the channel drain.
    let buffered = SessionCommand::SwitchModel {
        profile: "buffered-audio".into(),
        model: Box::new(runner_media_model(false, true)),
        context_window: None,
    };
    assert!(matches!(
        runner.intake_after_operation(vec![buffered]),
        Steering::None
    ));
    assert_eq!(
        pending_prompt_texts(&runner),
        vec!["A-audio".to_owned(), "B-mixed".to_owned()],
        "final capabilities release both deferred prompts in original FIFO A,B"
    );
    assert!(runner.deferred_media_prompts.is_empty());
}

#[tokio::test]
async fn apply_pending_model_switches_does_not_release_early_before_channel_switch() {
    let temp = tempfile::tempdir().unwrap();
    let (mut runner, handle) = predeferred_runner(&temp, "tool-prefifo", false);
    // Tool path: a buffered audio-only switch is applied BEFORE the tool
    // result commits. It must NOT release A yet; the later channel
    // audio+vision switch still arrives in the same tool early-apply flow.
    let buffered = SessionCommand::SwitchModel {
        profile: "buffered-audio".into(),
        model: Box::new(runner_media_model(false, true)),
        context_window: None,
    };
    let remaining = runner.apply_pending_model_switches(vec![buffered]);
    assert!(remaining.is_empty());
    assert!(
        runner.pending.is_empty(),
        "buffered-only capability must not release A before the channel switch"
    );
    assert_eq!(runner.deferred_media_prompts.len(), 2);
    handle.switch_model(
        "channel-dual",
        Box::new(runner_media_model(true, true)),
        None,
    );
    assert!(matches!(
        runner.intake_after_operation(remaining),
        Steering::None
    ));
    assert_eq!(
        pending_prompt_texts(&runner),
        vec!["A-audio".to_owned(), "B-mixed".to_owned()],
        "buffered+channel switches release once against final capabilities, FIFO A,B"
    );
    assert!(runner.deferred_media_prompts.is_empty());
}

#[tokio::test]
async fn two_drains_before_consumption_keep_released_deferred_prefix_in_original_fifo() {
    let temp = tempfile::tempdir().unwrap();
    let (mut runner, _handle) = predeferred_runner(&temp, "two-drains", false);
    // First capability change releases only A (pure audio) into pending.
    runner.queue(SessionCommand::SwitchModel {
        profile: "audio-only".into(),
        model: Box::new(runner_media_model(false, true)),
        context_window: None,
    });
    runner.drain_ready_commands();
    assert_eq!(pending_prompt_texts(&runner), vec!["A-audio".to_owned()]);
    // A second capability change (vision added) releases B BEFORE A is
    // consumed: B must go AFTER A by original FIFO order, not push_front.
    runner.queue(SessionCommand::SwitchModel {
        profile: "dual".into(),
        model: Box::new(runner_media_model(true, true)),
        context_window: None,
    });
    runner.drain_ready_commands();
    assert_eq!(
        pending_prompt_texts(&runner),
        vec!["A-audio".to_owned(), "B-mixed".to_owned()],
        "a later release must insert after the already-released deferred prefix"
    );
    assert!(runner.deferred_media_prompts.is_empty());
}

#[tokio::test]
async fn later_pure_audio_restored_first_then_earlier_mixed_keeps_original_fifo() {
    let temp = tempfile::tempdir().unwrap();
    let (mut runner, _handle) = predeferred_runner(&temp, "reverse-fifo", true);
    // Restore audio only: the LATER pure-audio B becomes available while the
    // EARLIER image+audio A still lacks vision.
    runner.queue(SessionCommand::SwitchModel {
        profile: "audio-only".into(),
        model: Box::new(runner_media_model(false, true)),
        context_window: None,
    });
    runner.drain_ready_commands();
    assert_eq!(pending_prompt_texts(&runner), vec!["B-audio".to_owned()]);
    assert_eq!(runner.deferred_media_prompts.len(), 1);
    // Restore vision: earlier A must be inserted BEFORE already released B.
    runner.queue(SessionCommand::SwitchModel {
        profile: "dual".into(),
        model: Box::new(runner_media_model(true, true)),
        context_window: None,
    });
    runner.drain_ready_commands();
    assert_eq!(
        pending_prompt_texts(&runner),
        vec!["A-mixed".to_owned(), "B-audio".to_owned()]
    );
    assert!(runner.deferred_media_prompts.is_empty());
}

#[tokio::test]
async fn withdrawn_capability_re_defers_released_prompt_preserving_order_without_duplicates() {
    let temp = tempfile::tempdir().unwrap();
    let (mut runner, _handle) = predeferred_runner(&temp, "redefer-fifo", true);
    // Audio-only releases the later pure-audio B while earlier mixed A stays
    // deferred.
    runner.queue(SessionCommand::SwitchModel {
        profile: "audio-only".into(),
        model: Box::new(runner_media_model(false, true)),
        context_window: None,
    });
    runner.drain_ready_commands();
    assert_eq!(pending_prompt_texts(&runner), vec!["B-audio".to_owned()]);
    // Withdraw audio before B is consumed: committing the pending batch
    // re-defers B, which must keep its original deferred order.
    runner.queue(SessionCommand::SwitchModel {
        profile: "none".into(),
        model: Box::new(runner_media_model(false, false)),
        context_window: None,
    });
    runner.drain_ready_commands();
    let batch = runner.take_prompt_batch();
    assert_eq!(batch.len(), 1);
    assert!(!runner.commit_user_batch(batch).await.unwrap());
    assert!(runner.pending.is_empty());
    assert_eq!(runner.deferred_media_prompts.len(), 2);
    // Restore both capabilities: original order A then B is preserved.
    runner.queue(SessionCommand::SwitchModel {
        profile: "dual".into(),
        model: Box::new(runner_media_model(true, true)),
        context_window: None,
    });
    runner.drain_ready_commands();
    assert_eq!(
        pending_prompt_texts(&runner),
        vec!["A-mixed".to_owned(), "B-audio".to_owned()]
    );
    let batch = runner.take_prompt_batch();
    assert!(runner.commit_user_batch(batch).await.unwrap());
    let committed: Vec<(String, Vec<ImagePart>, Vec<crate::agent::AudioPart>)> = runner
        .agent
        .history()
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message {
                message:
                    Message::User {
                        content,
                        images,
                        audios,
                        ..
                    },
            } => Some((content.clone(), images.clone(), audios.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        committed,
        vec![
            (
                "A-mixed".to_owned(),
                vec![image_part("fifo-a-image")],
                vec![audio_part("fifo-a-audio")],
            ),
            (
                "B-audio".to_owned(),
                Vec::new(),
                vec![audio_part("fifo-b-audio")],
            ),
        ],
        "committed attachment order must stay A then B with no duplicates"
    );
    assert_eq!(committed.len(), 2);
}

// ── Codex subscription image budget: pre-request auto-compaction trigger.
//
// A 320x320 PNG is 10x10 = 100 Codex 32px patches. With a 1000-token context
// window the 80% threshold is 800 tokens; the retained image budget is 250.

fn codex_budget_store_image(store: &std::path::Path, seed: u8) -> ImagePart {
    use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
    let image = RgbaImage::from_pixel(320, 320, Rgba([seed, seed.wrapping_mul(5), 9, 255]));
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(image.as_raw(), 320, 320, ExtendedColorType::Rgba8)
        .unwrap();
    let hash = crate::agent::store_image_bytes(store, &bytes).unwrap();
    ImagePart {
        hash,
        mime: "image/png".into(),
    }
}

struct CodexBudgetRunnerModel {
    replies: VecDeque<(AssistantMessage, Option<Usage>)>,
    calls: Arc<Mutex<Vec<Vec<Message>>>>,
    image_budget: bool,
    /// Optional gate on the compaction summarization call so a test can queue
    /// work / deliver an answer while the pre-request image compaction is in
    /// flight.
    compaction_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

#[async_trait]
impl Model for CodexBudgetRunnerModel {
    fn supports_vision(&self) -> bool {
        true
    }

    fn uses_codex_image_budget(&self) -> bool {
        self.image_budget
    }

    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(messages.to_vec());
        let is_compaction = matches!(
            messages.last(),
            Some(Message::User { content, .. })
                if content.contains("Summarize the earlier conversation")
        );
        if is_compaction && let Some((entered, release)) = &self.compaction_gate {
            entered.notify_one();
            release.notified().await;
        }
        Ok(self.replies.pop_front().expect("unexpected model call"))
    }
}

/// `keep_alive` that also returns an image attachment (a tool image, like
/// `read_image` or a `read_video` frame).
struct ImageResultTool {
    image: ImagePart,
}

#[async_trait]
impl Tool for ImageResultTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "keep_alive".into(),
            description: "test only".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput {
            content: "[image read: budget.png]".into(),
            images: vec![self.image.clone()],
            audios: Vec::new(),
            background_started: false,
        })
    }
}

fn codex_budget_prior_history() -> Vec<SessionEntry> {
    let mut history: Vec<SessionEntry> = (0..15)
        .flat_map(|index| {
            [
                SessionEntry::from(Message::User {
                    content: format!("prior question {index}"),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                }),
                SessionEntry::from(Message::Assistant(AssistantMessage {
                    content: Some(format!("prior answer {index}")),
                    tool_calls: vec![],
                    reasoning: None,
                })),
            ]
        })
        .collect();
    history.extend([
        Message::User {
            content: "old question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("old answer".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ]);
    history
}

fn codex_budget_usage(input_tokens: u64, output_tokens: u64) -> Option<Usage> {
    Some(Usage {
        input_tokens,
        output_tokens,
        ..Default::default()
    })
}

#[tokio::test]
async fn codex_image_budget_compacts_before_the_next_request_carrying_new_tool_images() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let image = codex_budget_store_image(&store, 71);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let model = CodexBudgetRunnerModel {
        replies: vec![
            (
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "call-1".into(),
                        name: "keep_alive".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                codex_budget_usage(700, 10),
            ),
            (
                AssistantMessage {
                    content: Some(
                        "Image-budget compaction summary: the earlier conversation is condensed."
                            .into(),
                    ),
                    tool_calls: vec![],
                    reasoning: None,
                },
                codex_budget_usage(50, 20),
            ),
            (
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                // 750 is below the 800 threshold; if the carried image were
                // billed a second time this would be 850 and re-trigger.
                codex_budget_usage(750, 5),
            ),
        ]
        .into(),
        calls: calls.clone(),
        image_budget: true,
        compaction_gate: None,
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(ImageResultTool {
            image: image.clone(),
        })],
    );
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000);
    agent.restore_history(codex_budget_prior_history());
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "codex-image-budget".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("current question".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "expected round 1, pre-request image compaction, round 2: {calls:?}"
        );
        assert!(
            calls[1]
                .last()
                .is_some_and(|message| matches!(message, Message::User { content, .. } if content.contains("Summarize the earlier conversation"))),
            "call 2 must be the compaction summary request"
        );
        assert!(
            matches!(
                &calls[2][0],
                Message::User { content, .. }
                    if content.starts_with("[compacted summary of earlier conversation]")
            ),
            "round 2 must open with the compaction summary: {:?}",
            calls[2][0]
        );
        assert!(
            calls[2].iter().any(|message| match message {
                Message::User { images, .. } | Message::Tool { images, .. } =>
                    images.contains(&image),
                _ => false,
            }),
            "round 2 still carries the retained tool image: {:?}",
            calls[2]
        );
        // Round 1 (before the tool ran) never carried the tool image.
        assert!(calls[0].iter().all(|message| match message {
            Message::User { images, .. } | Message::Tool { images, .. } => !images.contains(&image),
            _ => true,
        }));
    }

    // Exactly one persisted Compaction entry: the post-round check after
    // round 2 sees 750 (< 800) and does not re-bill the carried image.
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "codex-image-budget")
        .await
        .unwrap();
    let compactions = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry, SessionEntry::Compaction { .. }))
        .count();
    assert_eq!(
        compactions, 1,
        "the carried image must not trigger a second compaction"
    );

    // Usage events keep the provider's real reported numbers (never the
    // image-adjusted decision estimate).
    let usage_inputs: Vec<u64> = handle
        .snapshot()
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Usage { context_input, .. } => Some(*context_input),
            _ => None,
        })
        .collect();
    assert!(
        usage_inputs.contains(&700) && usage_inputs.contains(&750),
        "raw provider inputs must be reported: {usage_inputs:?}"
    );
    assert!(
        !usage_inputs.contains(&800) && !usage_inputs.contains(&850),
        "image patches must never leak into reported usage: {usage_inputs:?}"
    );
}

#[tokio::test]
async fn codex_image_budget_pre_request_trigger_requires_the_wire_opt_in() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let image = codex_budget_store_image(&store, 72);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let model = CodexBudgetRunnerModel {
        replies: vec![
            (
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "call-1".into(),
                        name: "keep_alive".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                codex_budget_usage(700, 10),
            ),
            (
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                codex_budget_usage(750, 5),
            ),
        ]
        .into(),
        calls: calls.clone(),
        image_budget: false,
        compaction_gate: None,
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(ImageResultTool {
            image: image.clone(),
        })],
    );
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000);
    agent.restore_history(codex_budget_prior_history());
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "codex-image-budget-off".into(),
        IdlePolicy::FinishWhenIdle,
    );
    let task = runner.start(Some("current question".into()));
    let mut status = handle.status();
    let result = wait_for_status(&mut status, |s| matches!(s, SessionStatus::Finished(_))).await;
    assert_eq!(
        result,
        SessionStatus::Finished(SessionResult::Completed(Some("done".into())))
    );
    task.join().await.unwrap();

    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "without the Codex image-budget opt-in, 700 + image patches must not compact"
    );
    let loaded = SessionStore::Jsonl
        .load(temp.path(), "codex-image-budget-off")
        .await
        .unwrap();
    assert!(
        loaded
            .entries
            .iter()
            .all(|entry| !matches!(entry, SessionEntry::Compaction { .. })),
        "no auto-compaction without the wire opt-in"
    );
}

/// A prompt queued while the pre-request image compaction is in flight is
/// FIFO work: it owns the next turn instead of letting the old automatic
/// request run first (`Steering::None` from the compaction says nothing about
/// queued commands).
#[tokio::test]
async fn codex_image_budget_queued_prompt_during_compaction_preempts_the_old_request() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let image = codex_budget_store_image(&store, 73);
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let model = CodexBudgetRunnerModel {
        replies: vec![
            (
                AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "call-1".into(),
                        name: "keep_alive".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                },
                codex_budget_usage(700, 10),
            ),
            (
                assistant_reply(
                    "Image-budget compaction summary: the earlier conversation is condensed.",
                ),
                codex_budget_usage(50, 20),
            ),
            (
                assistant_reply("queued prompt answer"),
                codex_budget_usage(750, 5),
            ),
            (
                assistant_reply("unexpected old automatic request"),
                codex_budget_usage(750, 5),
            ),
        ]
        .into(),
        calls: calls.clone(),
        image_budget: true,
        compaction_gate: Some((entered.clone(), release.clone())),
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(ImageResultTool {
            image: image.clone(),
        })],
    );
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000);
    agent.restore_history(codex_budget_prior_history());
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "codex-image-budget-queued".into(),
        IdlePolicy::WaitForInput,
    );
    let task = runner.start(Some("current question".into()));
    wait_for_notify(&entered, "image-budget compaction entry").await;
    handle.prompt("queued during image compaction");
    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "queued prompt answer"),
    )
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "initial round, image compaction, then the queued prompt turn; no old request: {calls:?}"
        );
        assert!(
            calls[2].iter().any(|message| matches!(
                message,
                Message::User { content, .. } if content == "queued during image compaction"
            )),
            "the third request belongs to the queued prompt: {:?}",
            calls[2]
        );
    }
    assert!(
        !handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "unexpected old automatic request"
        )),
        "the old automatic request must not run before the queued prompt"
    );
    drop(handle);
    task.join().await.unwrap();
}

/// An asynchronous answer that arrives while the pre-request image compaction
/// is in flight is committed at its completed safe point and carried by the
/// next provider request; the reaction marker is consumed by that request (it
/// runs after the compaction safe point), so no extra turn follows.
#[tokio::test]
async fn codex_image_budget_async_answer_during_compaction_lands_in_the_next_request() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let image = codex_budget_store_image(&store, 74);
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let model = CodexBudgetRunnerModel {
        replies: vec![
            (
                AssistantMessage {
                    content: None,
                    tool_calls: vec![
                        ToolCall {
                            id: "ask1".into(),
                            name: "request_user_input".into(),
                            arguments: r#"{"async":true,"questions":[{"id":"q","prompt":"Q?"}]}"#
                                .into(),
                        },
                        ToolCall {
                            id: "call-1".into(),
                            name: "keep_alive".into(),
                            arguments: "{}".into(),
                        },
                    ],
                    reasoning: None,
                },
                codex_budget_usage(700, 10),
            ),
            (
                assistant_reply(
                    "Image-budget compaction summary: the earlier conversation is condensed.",
                ),
                codex_budget_usage(50, 20),
            ),
            (assistant_reply("done"), codex_budget_usage(750, 5)),
            (
                assistant_reply("unexpected extra reaction request"),
                codex_budget_usage(750, 5),
            ),
        ]
        .into(),
        calls: calls.clone(),
        image_budget: true,
        compaction_gate: Some((entered.clone(), release.clone())),
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![
            Box::new(crate::tools::user_input::RequestUserInput),
            Box::new(ImageResultTool {
                image: image.clone(),
            }),
        ],
    );
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000);
    agent.restore_history(codex_budget_prior_history());
    let (runner, handle) = SessionRunner::new(
        agent,
        SessionStore::Jsonl,
        temp.path().into(),
        "codex-image-budget-answer".into(),
        IdlePolicy::WaitForInput,
    );
    let runner = runner.with_user_input_allowed();
    let task = runner.start(Some("current question".into()));
    wait_for_notify(&entered, "image-budget compaction entry").await;
    assert_eq!(
        handle.submit_prompt_with_call_id(Some("ask1".into()), "A".into()),
        PromptSubmission::Answered
    );
    release.notify_one();
    wait_for_log_event(
        &handle,
        |event| matches!(event, AgentEvent::AssistantText(text) if text == "done"),
    )
    .await;
    wait_for_status(&mut handle.status(), |status| {
        matches!(status, SessionStatus::Idle)
    })
    .await;
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "initial round, image compaction, then the next request carrying the answer: {calls:?}"
        );
        assert_eq!(
            calls[2]
                .iter()
                .filter(|message| matches!(
                    message,
                    Message::User { content, .. } if content == &answer_notice("ask1", "Q?", "A")
                ))
                .count(),
            1,
            "the answer Notice must land in the next request exactly once: {:?}",
            calls[2]
        );
    }
    assert!(
        !handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::AssistantText(text) if text == "unexpected extra reaction request"
        )),
        "the request must consume the reaction marker (no extra turn)"
    );
    let entries = SessionStore::Jsonl
        .load(temp.path(), "codex-image-budget-answer")
        .await
        .unwrap()
        .entries;
    assert_eq!(
        notice_texts(&entries),
        vec![answer_notice("ask1", "Q?", "A")],
        "the asynchronous answer commits exactly one durable Notice"
    );
    assert!(handle.pending_questions().is_empty());
    drop(handle);
    task.join().await.unwrap();
}
