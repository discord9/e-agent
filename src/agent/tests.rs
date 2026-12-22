use std::sync::{Arc, Mutex};

use serde_json::json;

use super::*;
use crate::config::SandboxPolicy;
use crate::output_receipt::{PROJECTION_HEAD_BYTES, PROJECTION_TAIL_BYTES, PROJECTION_THRESHOLD};

struct ScriptedModel {
    replies: Vec<AssistantMessage>,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
    /// Optional per-call latencies (popped in order; exhausted = no
    /// delay), to let a background completion land while a specific
    /// model call is in flight.
    delays: std::collections::VecDeque<Option<std::time::Duration>>,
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
        if let Some(Some(delay)) = self.delays.pop_front() {
            tokio::time::sleep(delay).await;
        }
        Ok((self.replies.remove(0), None))
    }
}

struct ReceiptTool;

#[async_trait]
impl Tool for ReceiptTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "receipt test".into(),
            parameters: json!({"type":"object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::text("started background task 7: x"))
    }
}

struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "echo".into(),
            description: "echoes input".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, arguments: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::text(arguments["value"].to_string()))
    }
}

struct FailingTool;

#[async_trait]
impl Tool for FailingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fail".into(),
            description: "always fails".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("execution failed".into())
    }
}

#[derive(Default)]
struct ScriptedBackgroundTool {
    sender: Option<mpsc::UnboundedSender<AgentEvent>>,
    completion_gate: Option<Arc<tokio::sync::Notify>>,
    completion_sent: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait]
impl Tool for ScriptedBackgroundTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "background test".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, arguments: Value) -> Result<ToolOutput, String> {
        assert_eq!(arguments["background"], true);
        let sender = self.sender.clone().unwrap();
        let completion_gate = self.completion_gate.clone();
        let completion_sent = self.completion_sent.clone();
        tokio::spawn(async move {
            if let Some(gate) = completion_gate {
                gate.notified().await;
            }
            let _ = sender.send(AgentEvent::BackgroundCompleted {
                archived_only: false,
                id: 1,
                output: "exit code: 0\nstdout:\ndone\nstderr:\n".into(),
                label: None,
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: None,
                cancellation_source: None,
            });
            if let Some(sent) = completion_sent {
                sent.notify_one();
            }
        });
        Ok(ToolOutput::text("started background task 1: echo done"))
    }

    fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        self.sender = Some(sender);
    }
}

struct NoticeBackgroundTool {
    sender: Option<mpsc::UnboundedSender<AgentEvent>>,
    send_completion: bool,
    notice_delay: Option<std::time::Duration>,
}

/// Deliver this tool's background events: one Notice, plus the completion that
/// belongs to the same task when the test wants one.
fn send_background_notices(sender: mpsc::UnboundedSender<AgentEvent>, send_completion: bool) {
    let _ = sender.send(AgentEvent::Notice("stall warning".into()));
    if send_completion {
        let _ = sender.send(AgentEvent::BackgroundCompleted {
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
        });
    }
}

#[async_trait]
impl Tool for NoticeBackgroundTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "notice background test".into(),
            parameters: json!({"type":"object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        let sender = self.sender.clone().unwrap();
        let send_completion = self.send_completion;
        // No delay ⇒ deliver BEFORE the tool result returns: the events are
        // already queued at the next boundary, so the assertions do not depend
        // on a spawned task winning a race against the model's own sleep (on a
        // loaded machine the spawn can be scheduled after the turn ended). A
        // real delay keeps the spawned form — there the point IS that the
        // notice arrives while the turn is in flight.
        match self.notice_delay {
            None => send_background_notices(sender, send_completion),
            Some(delay) => {
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    send_background_notices(sender, send_completion);
                });
            }
        }
        Ok(ToolOutput::text("started background task 1: cmd"))
    }
    fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        self.sender = Some(sender);
    }
}

#[tokio::test]
async fn direct_agent_notice_only_does_not_start_follow_up() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![call("b", "bash", r#"{"background":true}"#)],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("started".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ],
        requests: requests.clone(),
        delays: [None, Some(std::time::Duration::from_millis(20))]
            .into_iter()
            .collect(),
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(NoticeBackgroundTool {
            sender: None,
            send_completion: false,
            // Delivered with the tool result (see the tool): the event must be
            // in history when the turn ends, which is an ordering fact, not a
            // race between a 5 ms sleep and the model's reply.
            notice_delay: None,
        })],
    );

    assert_eq!(agent.run("go".into()).await.unwrap(), "started");
    assert_eq!(requests.lock().unwrap().len(), 2);
    assert!(
        agent
            .history()
            .iter()
            .any(|entry| matches!(entry, SessionEntry::Notice { text } if text == "stall warning"))
    );
}

#[tokio::test]
async fn direct_agent_consumes_notice_then_completion_in_order() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![call("b", "bash", r#"{"background":true}"#)],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("started".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("finished".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(NoticeBackgroundTool {
            sender: None,
            send_completion: true,
            notice_delay: None,
        })],
    );
    assert_eq!(agent.run("go".into()).await.unwrap(), "started");
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    assert_eq!(agent.run("next".into()).await.unwrap(), "finished");
    let history = agent.history();
    let notice = history
        .iter()
        .position(|entry| matches!(entry, SessionEntry::Notice { text } if text == "stall warning"))
        .unwrap();
    let completion = history
        .iter()
        .position(|entry| matches!(entry, SessionEntry::BackgroundCompletion { id: 1, .. }))
        .unwrap();
    assert!(notice < completion);
    assert!(requests.lock().unwrap().iter().any(|request| request.iter().any(|message| matches!(message, Message::User { content, .. } if content == "stall warning"))));
}

/// Tool that STARTS background work: the structured `background_started`
/// flag — never the receipt text — is what the batch-level reminder keys on.
struct BackgroundStartingTool;

#[async_trait]
impl Tool for BackgroundStartingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "background-start test".into(),
            parameters: json!({"type":"object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput {
            content: "started background task 1: build".into(),
            images: vec![],
            background_started: true,
            audios: Vec::new(),
        })
    }
}

/// Positions of the background reminder in one provider request (it is
/// user-SHAPED but is never a real user prompt).
fn reminder_positions(messages: &[Message]) -> Vec<usize> {
    messages
        .iter()
        .enumerate()
        .filter(|(_, message)| {
            matches!(message, Message::User { content, .. } if content == BACKGROUND_REMINDER)
        })
        .map(|(index, _)| index)
        .collect()
}

#[tokio::test]
async fn direct_agent_appends_one_background_reminder_after_the_whole_batch() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![
                    call("b1", "bash", r#"{"background":true}"#),
                    call("b2", "bash", r#"{"background":true}"#),
                ],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let mut agent = Agent::new(Box::new(model), vec![Box::new(BackgroundStartingTool)]);
    assert_eq!(agent.run("go".into()).await.unwrap(), "done");

    // Both real tool results survive the projection; the SINGLE reminder
    // follows the whole batch (two launches coalesce into one notice).
    let request = &requests.lock().unwrap()[1];
    let tools: Vec<usize> = request
        .iter()
        .enumerate()
        .filter(|(_, message)| matches!(message, Message::Tool { .. }))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(tools.len(), 2, "{request:?}");
    assert_eq!(reminder_positions(request), vec![tools[1] + 1]);
    assert_eq!(
        agent
            .history()
            .iter()
            .filter(|entry| matches!(
                entry,
                SessionEntry::Notice { text } if text == BACKGROUND_REMINDER
            ))
            .count(),
        1,
        "the reminder is committed once per batch, not once per launch"
    );
}

#[tokio::test]
async fn background_reminder_notice_is_never_the_compaction_current_prompt() {
    // The reminder is user-shaped in the provider projection but is NOT an
    // actual user prompt: a compaction must not record it as
    // `current_prompt_at`, or a resume would treat it as the live prompt.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![AssistantMessage {
            content: Some("summary".into()),
            tool_calls: vec![],
            reasoning: None,
        }],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    let history: Vec<SessionEntry> = vec![
        Message::User {
            content: "do work".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call("c1", "bash", r#"{}"#)],
            reasoning: None,
        })
        .into(),
        Message::Tool {
            call_id: "c1".into(),
            name: "bash".into(),
            content: "result".into(),
            images: vec![],
            is_error: false,
            synthetic: false,
            audios: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("still working".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        SessionEntry::Notice {
            text: BACKGROUND_REMINDER.to_owned(),
        },
        // The trailing assistant keeps the notice inside the retained tail
        // (the cut lands on the first assistant at/after the nominal one).
        Message::Assistant(AssistantMessage {
            content: Some("answer".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    agent.restore_history(history);
    agent.compact().await.unwrap();

    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        no_current_prompt,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    assert!(
        retained
            .iter()
            .any(|message| matches!(message, Message::User { content, .. } if content == BACKGROUND_REMINDER)),
        "the reminder must be part of the retained tail for this assertion to bind"
    );
    assert_eq!(*current_prompt_at, None);
    assert!(*no_current_prompt);
}

struct SlowEchoTool;

#[async_trait]
impl Tool for SlowEchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "slow_echo".into(),
            description: "sleeps, then echoes".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, arguments: Value) -> Result<ToolOutput, String> {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        Ok(ToolOutput::text(arguments["value"].to_string()))
    }
}

struct DeltaModel {
    calls: usize,
}

#[async_trait]
impl Model for DeltaModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        mut on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls += 1;
        if self.calls == 1 {
            if let Some(callback) = &mut on_delta {
                callback(ModelDeltaKind::Reasoning, "thinking");
                callback(ModelDeltaKind::Content, "streamed");
            }
            return Ok((
                AssistantMessage {
                    content: Some("streamed".into()),
                    tool_calls: vec![call("call-1", "echo", r#"{"value":"ok"}"#)],
                    reasoning: None,
                },
                None,
            ));
        }
        Ok((
            AssistantMessage {
                content: Some("final".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            None,
        ))
    }
}

fn call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

#[tokio::test]
async fn receipt_without_background_argument_registers_blocking_task_and_detached_is_excluded() {
    let model = ScriptedModel {
        replies: vec![AssistantMessage {
            content: None,
            tool_calls: vec![call("a", "bash", r#"{"command":"x"}"#)],
            reasoning: None,
        }],
        requests: Arc::new(Mutex::new(Vec::new())),
        delays: Default::default(),
    };
    let mut agent = Agent::new(Box::new(model), vec![Box::new(ReceiptTool)]);
    // Directly exercise the tool-result hook so no second model reply is needed.
    let receipt = Ok(ToolOutput::text("started background task 7: x"));
    agent
        .after_tool_entry(&call("a", "bash", r#"{"command":"x"}"#), &receipt)
        .await
        .unwrap();
    assert!(agent.background_task_ids().contains(&7));
    assert!(agent.has_blocking_background());
    agent
        .after_tool_entry(
            &call("b", "bash", r#"{"background":true,"detached":true}"#),
            &Ok(ToolOutput::text("started background task 8: detached")),
        )
        .await
        .unwrap();
    assert_eq!(agent.background_task_ids().len(), 1);
    assert!(agent.background_task_ids().contains(&7));
    assert!(!agent.background_task_ids().contains(&8));
}

#[test]
fn repair_tool_pairs_drops_orphan_results_after_a_synthetic_answer() {
    // Compaction captures a synthetic interrupted-result for call-1,
    // then the real result lands later (duplicate call_id). The second
    // Tool message has no pending tool_call and must be dropped.
    let messages = vec![
        Message::User {
            content: "u".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call("call-1", "bash", r#"{"cmd":"x"}"#)],
            reasoning: None,
        }),
        Message::Tool {
            call_id: "call-1".into(),
            name: "bash".into(),
            content: "[turn interrupted before a tool result was produced]".into(),
            is_error: true,
            synthetic: true,
            images: vec![],
            audios: Vec::new(),
        },
        Message::Tool {
            call_id: "call-1".into(),
            name: "bash".into(),
            content: "real result".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        },
    ];
    let repaired = repair_tool_pairs(messages);
    assert_eq!(repaired.len(), 3);
    // The synthetic placeholder is skipped so the real result can claim
    // the pending call: output = [User, Assistant(call-1), Tool(real)].
    assert!(matches!(
        &repaired[2],
        Message::Tool { call_id, content, is_error: false, synthetic: false, .. }
            if call_id == "call-1" && content == "real result"
    ));
    assert!(!repaired.iter().any(|m| matches!(
        m,
        Message::Tool {
            synthetic: true,
            ..
        }
    )));
}

#[test]
fn repair_tool_pairs_synthesizes_missing_results_in_order() {
    let messages = vec![
        Message::User {
            content: "u".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call("call-1", "bash", r#"{}"#)],
            reasoning: None,
        }),
        Message::User {
            content: "next".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ];
    let repaired = repair_tool_pairs(messages);
    assert!(repaired.iter().any(|message| matches!(
        message,
        Message::Tool { call_id, is_error: true, synthetic: true, .. }
            if call_id == "call-1" && message_tool_content(message) == "[turn interrupted before a tool result was produced]"
    )));
    // The synthetic result must precede the following user message.
    let index = repaired
        .iter()
        .position(|m| matches!(m, Message::Tool { call_id, .. } if call_id == "call-1"))
        .unwrap();
    assert!(matches!(&repaired[index + 1], Message::User { .. }));
}

#[test]
fn repair_tool_pairs_keeps_real_result_matching_placeholder_text() {
    // A real tool result whose content happens to equal the interrupted
    // placeholder text must still pair normally: it is not skipped and
    // no placeholder is synthesized on top of it.
    let messages = vec![
        Message::User {
            content: "u".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call("call-1", "bash", r#"{}"#)],
            reasoning: None,
        }),
        Message::Tool {
            call_id: "call-1".into(),
            name: "bash".into(),
            content: "[turn interrupted before a tool result was produced]".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        },
    ];
    let repaired = repair_tool_pairs(messages);
    assert_eq!(repaired.len(), 3);
    assert!(matches!(
        &repaired[2],
        Message::Tool { call_id, content, is_error: false, synthetic: false, .. }
            if call_id == "call-1"
                && content == "[turn interrupted before a tool result was produced]"
    ));
    // Only that one real result exists: no placeholder was flushed.
    assert_eq!(
        repaired
            .iter()
            .filter(|m| matches!(
                m,
                Message::Tool { content, .. }
                    if *content == "[turn interrupted before a tool result was produced]"
            ))
            .count(),
        1
    );
    assert!(!repaired.iter().any(|m| matches!(
        m,
        Message::Tool {
            synthetic: true,
            ..
        }
    )));
}

#[test]
fn repair_tool_pairs_keeps_image_bearing_tool_results() {
    // An image-bearing Tool result passes through repair untouched: the
    // structured image references stay on the canonical Tool message (no
    // synthetic User, no stripping).
    let image = ImagePart {
        hash: "deadbeef".into(),
        mime: "image/png".into(),
    };
    let messages = vec![
        Message::User {
            content: "u".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call("call-img", "read_image", r#"{"path":"a.png"}"#)],
            reasoning: None,
        }),
        Message::Tool {
            call_id: "call-img".into(),
            name: "read_image".into(),
            content: "[image read: a.png] (hash deadbeef, image/png, 4 bytes)".into(),
            is_error: false,
            synthetic: false,
            images: vec![image.clone()],
            audios: Vec::new(),
        },
        Message::User {
            content: "next".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ];
    let repaired = repair_tool_pairs(messages);
    assert!(repaired.iter().any(|message| matches!(
        message,
        Message::Tool { images, is_error: false, .. } if *images == vec![image.clone()]
    )));
    assert!(!repaired.iter().any(|message| matches!(
        message,
        Message::Tool {
            synthetic: true,
            ..
        }
    )));
}

#[test]
fn restore_history_migrates_legacy_interrupted_placeholders() {
    // A session file written before commit 92159c7: its interrupted-turn
    // placeholders — both a plain message entry and one inside a
    // compaction `retained` snapshot — carry no `synthetic` field and
    // deserialize as synthetic: false. restore_history must flag them so
    // repair_tool_pairs skips them instead of consuming them like real
    // results.
    let legacy_message = serde_json::json!({
        "type": "message",
        "message": {
            "Tool": {
                "call_id": "call-1",
                "name": "bash",
                "content": INTERRUPTED,
                "is_error": true,
            }
        }
    });
    let legacy_compaction = serde_json::json!({
        "type": "compaction",
        "summary": "old summary",
        "retained": [
            {
                "User": { "content": "current question" }
            },
            {
                "Assistant": {
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call-2",
                            "name": "bash",
                            "arguments": "{\"command\":\"make\"}"
                        }
                    ]
                }
            },
            {
                "Tool": {
                    "call_id": "call-2",
                    "name": "bash",
                    "content": INTERRUPTED,
                    "is_error": true,
                }
            }
        ]
    });
    let entries: Vec<SessionEntry> = vec![
        serde_json::from_value(legacy_message).unwrap(),
        serde_json::from_value(legacy_compaction).unwrap(),
    ];
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(entries);
    assert!(matches!(
        &agent.history()[0],
        SessionEntry::Message {
            message: Message::Tool {
                content,
                is_error: true,
                synthetic: true,
                ..
            }
        } if content == INTERRUPTED
    ));
    let SessionEntry::Compaction { retained, .. } = &agent.history()[1] else {
        panic!("expected compaction entry");
    };
    // The assistant turn is untouched; the legacy placeholder is flagged.
    assert!(matches!(&retained[1], Message::Assistant(_)));
    assert!(matches!(
        &retained[2],
        Message::Tool {
            content,
            is_error: true,
            synthetic: true,
            ..
        } if content == INTERRUPTED
    ));
}

#[test]
fn restore_history_migrates_legacy_placeholders_end_to_end() {
    // Full regression for the legacy gap: a pre-92159c7 session whose
    // compaction `retained` snapshot holds the assistant tool_call plus
    // the text-only interrupted placeholder, with the REAL result
    // persisted after the Compaction entry. After the load-time
    // migration, context() must skip the placeholder and pair the real
    // result — the model sees the real result, nothing is orphaned.
    let legacy_compaction = serde_json::json!({
        "type": "compaction",
        "summary": "old summary",
        "retained": [
            {
                "User": { "content": "current question" }
            },
            {
                "Assistant": {
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call-1",
                            "name": "bash",
                            "arguments": "{\"command\":\"make\"}"
                        }
                    ]
                }
            },
            {
                "Tool": {
                    "call_id": "call-1",
                    "name": "bash",
                    "content": INTERRUPTED,
                    "is_error": true,
                }
            }
        ]
    });
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![
        serde_json::from_value(legacy_compaction).unwrap(),
        Message::Tool {
            call_id: "call-1".into(),
            name: "bash".into(),
            content: "real result".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        }
        .into(),
    ]);
    let context = agent.context();
    assert_eq!(context.len(), 4);
    assert!(matches!(
        &context[0],
        Message::User { content, .. }
            if content == "[compacted summary of earlier conversation]\nold summary"
    ));
    assert!(matches!(&context[1], Message::User { .. }));
    assert!(matches!(
        &context[2],
        Message::Assistant(message)
            if message.tool_calls == vec![call("call-1", "bash", r#"{"command":"make"}"#)]
    ));
    assert!(matches!(
        &context[3],
        Message::Tool { call_id, content, is_error: false, synthetic: false, .. }
            if call_id == "call-1" && content == "real result"
    ));
    // No placeholder reaches the provider, and nothing is left orphaned:
    // re-running the repair over the derived context is a fixed point.
    assert!(!context.iter().any(|m| matches!(
        m,
        Message::Tool {
            synthetic: true,
            ..
        }
    )));
    assert_eq!(repair_tool_pairs(context.clone()), context);
}

#[test]
fn context_pairs_real_result_across_a_compaction_snapshot() {
    // End-to-end (c): a compaction `retained` snapshot holds the
    // assistant tool_call plus its synthetic interrupted placeholder
    // (post-92159c7 shape); the real tool result landed in the history
    // AFTER the Compaction entry. context() must skip the placeholder
    // and pair the real result with its tool_call — no orphan, no
    // unpaired call (the 400-class malformation).
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![
        SessionEntry::Compaction {
            summary: "summary text".into(),
            retained: vec![
                Message::User {
                    content: "current question".into(),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                },
                Message::Assistant(AssistantMessage {
                    content: None,
                    tool_calls: vec![call("call-1", "bash", r#"{"command":"make"}"#)],
                    reasoning: None,
                }),
                Message::Tool {
                    call_id: "call-1".into(),
                    name: "bash".into(),
                    content: INTERRUPTED.into(),
                    is_error: true,
                    synthetic: true,
                    images: vec![],
                    audios: Vec::new(),
                },
            ],
            current_prompt_at: None,
            no_current_prompt: false,
        },
        Message::Tool {
            call_id: "call-1".into(),
            name: "bash".into(),
            content: "real result".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        }
        .into(),
    ]);
    let context = agent.context();
    assert_eq!(context.len(), 4);
    assert!(matches!(
        &context[0],
        Message::User { content, .. }
            if content == "[compacted summary of earlier conversation]\nsummary text"
    ));
    assert!(matches!(&context[1], Message::User { .. }));
    assert!(matches!(
        &context[2],
        Message::Assistant(message)
            if message.tool_calls == vec![call("call-1", "bash", r#"{"command":"make"}"#)]
    ));
    assert!(matches!(
        &context[3],
        Message::Tool { call_id, content, is_error: false, synthetic: false, .. }
            if call_id == "call-1" && content == "real result"
    ));
    assert!(!context.iter().any(|m| matches!(
        m,
        Message::Tool {
            synthetic: true,
            ..
        }
    )));
    assert_eq!(repair_tool_pairs(context.clone()), context);
}

#[tokio::test]
async fn main_pending_batch_boundary_keeps_late_result_after_repair() {
    // More than RETAIN_TAIL pending calls force the nominal cut into the
    // synthetic-result portion of the batch. The cut must move backward to
    // the initiating Assistant, and a real result arriving after compaction
    // must replace the synthetic placeholder during projection.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let calls: Vec<ToolCall> = (0..(RETAIN_TAIL + 1))
        .map(|index| call(&format!("pending-{index}"), "bash", "{}"))
        .collect();
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("summary".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests,
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![
        Message::User {
            content: "earlier".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("done earlier".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        Message::User {
            content: "current".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: calls.clone(),
            reasoning: None,
        })
        .into(),
    ]);

    agent.compact().await.unwrap();
    assert!(matches!(
        agent.history().last(),
        Some(SessionEntry::Compaction { retained, .. })
            if retained.len() > RETAIN_TAIL + 1
                && matches!(retained.first(), Some(Message::Assistant(_)))
    ));

    for (index, call) in calls.iter().enumerate() {
        agent.push_entry(
            Message::Tool {
                call_id: call.id.clone(),
                name: "bash".into(),
                content: if index == RETAIN_TAIL {
                    "late real result".into()
                } else {
                    format!("real result {index}")
                },
                images: vec![],
                is_error: false,
                synthetic: false,
                audios: Vec::new(),
            }
            .into(),
        );
    }
    let context = agent.context();
    assert!(context.iter().any(|message| matches!(
        message,
        Message::Tool { call_id, content, synthetic: false, .. }
            if call_id == &calls[RETAIN_TAIL].id && content == "late real result"
    )));
    assert!(!context.iter().any(|message| matches!(
        message,
        Message::Tool {
            synthetic: true,
            ..
        }
    )));
    assert_eq!(repair_tool_pairs(context.clone()), context);
}

fn message_tool_content(message: &Message) -> &str {
    match message {
        Message::Tool { content, .. } => content,
        _ => "",
    }
}

#[tokio::test]
async fn feeds_assistant_calls_and_results_back_to_the_model() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![call("call-1", "echo", r#"{"value":"ok"}"#)],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("final answer".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let mut agent = Agent::new(Box::new(model), vec![Box::new(EchoTool)]);

    assert_eq!(agent.run("hello".into()).await.unwrap(), "final answer");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(matches!(
        &requests[1][1],
        Message::Assistant(message) if message.tool_calls == vec![call("call-1", "echo", r#"{"value":"ok"}"#)]
    ));
    assert!(matches!(
        &requests[1][2],
        Message::Tool { call_id, name, content, is_error: false, .. }
            if call_id == "call-1" && name == "echo" && content == "\"ok\""
    ));
}

#[tokio::test]
async fn keeps_transcript_across_runs() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: Some("first".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("second".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let mut agent = Agent::new(Box::new(model), vec![]);

    assert_eq!(agent.run("one".into()).await.unwrap(), "first");
    assert_eq!(agent.run("two".into()).await.unwrap(), "second");
    let requests = requests.lock().unwrap();
    assert_eq!(requests[0].len(), 1);
    assert_eq!(requests[1].len(), 3);
    assert!(matches!(
        &requests[1][0],
        Message::User { content, .. } if content == "one"
    ));
    assert!(matches!(
        &requests[1][1],
        Message::Assistant(message) if message.content.as_deref() == Some("first")
    ));
    assert!(matches!(
        &requests[1][2],
        Message::User { content, .. } if content == "two"
    ));
}

struct ReadablePollTerminationSpoofTool;

#[async_trait]
impl Tool for ReadablePollTerminationSpoofTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "unrelated_tool".into(),
            description: "test only".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err(format!(
            "unrelated failure; {}",
            POLL_GUARD_TERMINATION_NOTICE
        ))
    }
}

#[tokio::test]
async fn poll_guard_unrelated_tool_readable_notice_does_not_end_turn() {
    // Only the terminal internal sentinel on the get_background_tasks call
    // may end a turn. A human-readable suffix from another tool is ordinary
    // tool failure text, so the next model round must still run.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![call("c1", "unrelated_tool", "{}")],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("next round ran".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![Box::new(ReadablePollTerminationSpoofTool)],
    );

    assert_eq!(
        agent.run("check spoof".into()).await.unwrap(),
        "next round ran"
    );
    assert_eq!(requests.lock().unwrap().len(), 2);
    assert!(agent.history().iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool {
                name, content, is_error: true, ..
            }
        } if name == "unrelated_tool"
            && content.ends_with(POLL_GUARD_TERMINATION_NOTICE)
            && !content.contains(POLL_GUARD_SENTINEL)
    )));
}

#[tokio::test]
async fn poll_guard_direct_agent_ends_turn_after_full_batch_and_resets_next_turn() {
    // Subagent toolset on a direct Agent::run: [background bash, poll x3,
    // read_file] — the 3rd unchanged poll of the REAL task snapshot fires
    // the guard, but the turn ends only AFTER the full batch committed
    // real ToolResults (no synthetic holes, no sentinel in history/UI).
    // The next run resets the guard.
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("x.txt"), "hello").unwrap();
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

    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![
                    call("c0", "bash", r#"{"command":"sleep 60","background":true}"#),
                    call("c1", "get_background_tasks", "{}"),
                    call("c2", "get_background_tasks", "{}"),
                    call("c3", "get_background_tasks", "{}"),
                    call("c4", "read_file", r#"{"path":"x.txt"}"#),
                ],
                reasoning: None,
            },
            AssistantMessage {
                content: None,
                tool_calls: vec![
                    call("c5", "cancel_background_task", r#"{"id":1}"#),
                    call("c6", "get_background_tasks", "{}"),
                ],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("all done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ],
        requests: Arc::new(Mutex::new(Vec::new())),
        delays: Default::default(),
    };
    let mut agent = Agent::new(Box::new(model), tools);
    agent.set_event_handler(Box::new(move |event| captured.lock().unwrap().push(event)));

    assert_eq!(agent.run("turn one".into()).await.unwrap(), "");

    let history = agent.history().to_vec();
    let tools: Vec<&Message> = history
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message { message } => match message {
                Message::Tool { .. } => Some(message),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(tools.len(), 5, "every sibling call has a Tool result");
    assert!(matches!(
        tools[1],
        Message::Tool { call_id, content, is_error: false, synthetic: false, images, .. }
            if call_id == "c1" && content.starts_with("1 background task(s) running:") && images.is_empty()
    ));
    assert!(matches!(
        tools[2],
        Message::Tool { call_id, content, is_error: true, synthetic: false, images, .. }
            if call_id == "c2"
                && content.starts_with("1 background task(s) running:")
                && content.contains(POLL_GUARD_ERROR)
                && images.is_empty()
    ));
    assert!(matches!(
        tools[3],
        Message::Tool { call_id, content, is_error: true, synthetic: false, images, .. }
            if call_id == "c3"
                && content.starts_with("1 background task(s) running:")
                && content.contains(POLL_GUARD_TERMINATION_NOTICE)
                && !content.contains(POLL_GUARD_SENTINEL)
                && images.is_empty()
    ));
    assert!(matches!(
        tools[4],
        Message::Tool { call_id, content, is_error: false, synthetic: false, .. }
            if call_id == "c4" && content == "hello"
    ));
    // No sentinel in history, no synthetic holes, repair adds nothing.
    let serialized = serde_json::to_string(&history).unwrap();
    assert!(!serialized.contains(POLL_GUARD_SENTINEL));
    assert!(history.iter().all(|entry| !matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool {
                synthetic: true,
                ..
            }
        }
    )));
    // The termination Display projection was emitted through the event handler.
    assert!(events.lock().unwrap().iter().any(|event| matches!(
        event,
        AgentEvent::Display(text) if text == POLL_GUARD_TERMINATION_NOTICE
    )));

    assert_eq!(agent.run("turn two".into()).await.unwrap(), "all done");
    // The active task is cancelled first; the following empty poll proves
    // that cancellation resets the guard and bypasses escalation.
    let last_tool = agent.history().iter().rev().find_map(|entry| match entry {
        SessionEntry::Message {
            message: message @ Message::Tool { .. },
        } => Some(message),
        _ => None,
    });
    assert!(matches!(
        last_tool,
        Some(Message::Tool { call_id, content, is_error: false, .. })
            if call_id == "c6" && content == "No background tasks running."
    ));
}

#[tokio::test]
async fn poll_guard_main_builtins_carry_the_guard() {
    // Main-agent builtins carry the unchanged-snapshot poll guard with the
    // softer 5th-poll threshold on REAL task snapshots: in a [background
    // bash, poll x5, read_file] batch the 1st and 2nd polls are normal,
    // the 3rd and 4th return the model-facing POLL_ERROR, and the 5th
    // returns the terminal sentinel — the turn ends only AFTER the full sibling
    // batch (no synthetic holes, no sentinel in history/UI), and the next
    // run starts with a reset guard.
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("x.txt"), "hello").unwrap();
    let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
    let (tools, _background) =
        crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);

    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![
                    call("c0", "bash", r#"{"command":"sleep 60","background":true}"#),
                    call("c1", "get_background_tasks", "{}"),
                    call("c2", "get_background_tasks", "{}"),
                    call("c3", "get_background_tasks", "{}"),
                    call("c4", "get_background_tasks", "{}"),
                    call("c5", "get_background_tasks", "{}"),
                    call("c6", "read_file", r#"{"path":"x.txt"}"#),
                ],
                reasoning: None,
            },
            AssistantMessage {
                content: None,
                tool_calls: vec![
                    call("c7", "cancel_background_task", r#"{"id":1}"#),
                    call("c8", "get_background_tasks", "{}"),
                ],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("all done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ],
        requests: Arc::new(Mutex::new(Vec::new())),
        delays: Default::default(),
    };
    let mut agent = Agent::new(Box::new(model), tools);
    agent.set_event_handler(Box::new(move |event| captured.lock().unwrap().push(event)));

    assert_eq!(agent.run("turn one".into()).await.unwrap(), "");

    let history = agent.history().to_vec();
    let tools: Vec<&Message> = history
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message { message } => match message {
                Message::Tool { .. } => Some(message),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(tools.len(), 7, "every sibling call has a Tool result");
    for (idx, id) in [(1usize, "c1"), (2, "c2")] {
        assert!(matches!(
            tools[idx],
            Message::Tool { call_id, content, is_error: false, synthetic: false, images, .. }
                if call_id == id && content.starts_with("1 background task(s) running:") && images.is_empty()
        ));
    }
    for (idx, id) in [(3usize, "c3"), (4, "c4")] {
        assert!(matches!(
            tools[idx],
            Message::Tool { call_id, content, is_error: true, synthetic: false, images, .. }
                if call_id == id
                    && content.starts_with("1 background task(s) running:")
                    && content.contains(POLL_GUARD_ERROR)
                    && images.is_empty()
        ));
    }
    assert!(matches!(
        tools[5],
        Message::Tool { call_id, content, is_error: true, synthetic: false, images, .. }
            if call_id == "c5"
                && content.starts_with("1 background task(s) running:")
                && content.contains(POLL_GUARD_TERMINATION_NOTICE)
                && !content.contains(POLL_GUARD_SENTINEL)
                && images.is_empty()
    ));
    assert!(matches!(
        tools[6],
        Message::Tool { call_id, content, is_error: false, synthetic: false, .. }
            if call_id == "c6" && content == "hello"
    ));
    // No sentinel in history, no synthetic holes; termination notice emitted.
    let serialized = serde_json::to_string(&history).unwrap();
    assert!(!serialized.contains(POLL_GUARD_SENTINEL));
    assert!(history.iter().all(|entry| !matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool {
                synthetic: true,
                ..
            }
        }
    )));
    assert!(events.lock().unwrap().iter().any(|event| matches!(
        event,
        AgentEvent::Display(text) if text == POLL_GUARD_TERMINATION_NOTICE
    )));

    // The active task is cancelled first; c8 is then an empty poll, proving
    // the guard reset and empty snapshots bypass escalation.
    assert_eq!(agent.run("turn two".into()).await.unwrap(), "all done");
    let last_tool = agent.history().iter().rev().find_map(|entry| match entry {
        SessionEntry::Message {
            message: message @ Message::Tool { .. },
        } => Some(message),
        _ => None,
    });
    assert!(matches!(
        last_tool,
        Some(Message::Tool { call_id, content, is_error: false, .. })
            if call_id == "c8" && content == "No background tasks running."
    ));
}

#[tokio::test]
async fn returns_invalid_arguments_and_execution_failures_to_the_model() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![call("bad-json", "fail", "not json")],
                reasoning: None,
            },
            AssistantMessage {
                content: None,
                tool_calls: vec![call("failed", "fail", "{}")],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("recovered".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let mut agent = Agent::new(Box::new(model), vec![Box::new(FailingTool)]);

    assert_eq!(agent.run("hello".into()).await.unwrap(), "recovered");
    let requests = requests.lock().unwrap();
    assert!(matches!(
        &requests[1][2],
        Message::Tool { is_error: true, content, .. } if content.contains("invalid JSON")
    ));
    assert!(matches!(
        &requests[2][4],
        Message::Tool { is_error: true, content, .. } if content == "execution failed"
    ));
}

#[tokio::test]
async fn emits_assistant_tool_and_result_events_in_order() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: Some("working".into()),
                tool_calls: vec![call("call-1", "echo", r#"{"value":"ok"}"#)],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("final".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ],
        requests,
        delays: Default::default(),
    };
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(Box::new(model), vec![Box::new(EchoTool)]);
    let captured = events.clone();
    agent.set_event_handler(Box::new(move |event| captured.lock().unwrap().push(event)));

    assert_eq!(agent.run("hello".into()).await.unwrap(), "final");
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            AgentEvent::AssistantText("working".into()),
            AgentEvent::ToolCall {
                name: "echo".into(),
                arguments: r#"{"value":"ok"}"#.into(),
                call_id: Some("call-1".into()),
            },
            AgentEvent::ToolResult {
                is_error: false,
                content: "\"ok\"".into(),
                images: vec![],
                call_id: Some("call-1".into()),
                audios: Vec::new(),
            },
        ]
    );
}

#[tokio::test]
async fn emits_deltas_without_duplicate_assistant_text() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(Box::new(DeltaModel { calls: 0 }), vec![Box::new(EchoTool)]);
    let captured = events.clone();
    agent.set_event_handler(Box::new(move |event| captured.lock().unwrap().push(event)));
    assert_eq!(agent.run("hello".into()).await.unwrap(), "final");
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            AgentEvent::ReasoningDelta("thinking".into()),
            AgentEvent::AssistantDelta("streamed".into()),
            AgentEvent::ToolCall {
                name: "echo".into(),
                arguments: r#"{"value":"ok"}"#.into(),
                call_id: Some("call-1".into()),
            },
            AgentEvent::ToolResult {
                is_error: false,
                content: "\"ok\"".into(),
                images: vec![],
                call_id: Some("call-1".into()),
                audios: Vec::new(),
            },
        ]
    );
    assert!(agent.context().iter().all(|message| !matches!(
        message,
        Message::Assistant(AssistantMessage { content: Some(content), .. }) if content.contains("thinking")
    )));
}

#[tokio::test]
async fn injects_background_completion_before_the_next_prompt_and_forwards_it() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![call(
                    "background-1",
                    "bash",
                    r#"{"command":"echo done","background":true}"#,
                )],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("started".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("next".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let completion_gate = Arc::new(tokio::sync::Notify::new());
    let completion_sent = Arc::new(tokio::sync::Notify::new());
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(ScriptedBackgroundTool {
            sender: None,
            completion_gate: Some(completion_gate.clone()),
            completion_sent: Some(completion_sent.clone()),
        })],
    );
    assert_eq!(agent.run("first".into()).await.unwrap(), "started");
    let sent = completion_sent.notified();
    completion_gate.notify_one();
    sent.await;
    let (sender, mut receiver) = mpsc::unbounded_channel();
    agent.subscribe(sender);
    assert_eq!(agent.run("second".into()).await.unwrap(), "next");
    let completion = receiver
        .recv()
        .await
        .expect("event channel closed before background completion arrived");
    assert!(matches!(
        completion,
        AgentEvent::BackgroundCompleted { id: 1, .. }
    ));
    assert!(!matches!(
        receiver.try_recv(),
        Ok(AgentEvent::BackgroundCompleted { id: 1, .. })
    ));
    let requests = requests.lock().unwrap();
    assert!(matches!(
        &requests[1][2],
        Message::Tool { content, is_error: false, .. } if content.starts_with("started background task 1:")
    ));
    // The completion is injected as a BackgroundCompletion, which
    // context() surfaces as a Message::User so the model sees it.
    assert!(matches!(
        &requests[2][4],
        Message::User { content, .. } if content.starts_with("[background task 1 completed]\n")
    ));
    assert!(matches!(
        &requests[2][5],
        Message::User { content, .. } if content == "second"
    ));
}

#[tokio::test]
async fn injects_background_completion_mid_loop_before_the_next_model_call() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![call(
                    "background-1",
                    "bash",
                    r#"{"command":"echo done","background":true}"#,
                )],
                reasoning: None,
            },
            AssistantMessage {
                content: None,
                tool_calls: vec![call("call-2", "slow_echo", r#"{"value":"ok"}"#)],
                reasoning: None,
            },
            AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            },
        ],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![
            Box::new(ScriptedBackgroundTool::default()),
            Box::new(SlowEchoTool),
        ],
    );

    assert_eq!(agent.run("go".into()).await.unwrap(), "done");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(matches!(
        requests[2].last().unwrap(),
        Message::User { content, .. } if content.starts_with("[background task 1 completed]\n")
    ));
}

/// `n` completed filler exchanges (user + assistant) with no tool activity,
/// used to push a transcript past [`RETAIN_TAIL`] so compaction has
/// something to replace.
fn filler_turns(n: usize) -> Vec<Message> {
    (0..n)
        .flat_map(|i| {
            [
                Message::User {
                    content: format!("filler task {i}"),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                },
                Message::Assistant(AssistantMessage {
                    content: Some(format!("filler answer {i}")),
                    tool_calls: vec![],
                    reasoning: None,
                }),
            ]
        })
        .collect()
}

/// `n` assistant→tool round trips with no user turn: the shape of a long
/// tool loop inside a single turn. Tool ids are `{prefix}-{i}`.
fn tool_loop(prefix: &str, n: usize) -> Vec<Message> {
    (0..n)
        .flat_map(|i| {
            let id = format!("{prefix}-{i}");
            [
                Message::Assistant(AssistantMessage {
                    content: None,
                    tool_calls: vec![call(&id, "bash", r#"{}"#)],
                    reasoning: None,
                }),
                Message::Tool {
                    call_id: id,
                    name: "bash".into(),
                    content: format!("result {i}"),
                    is_error: false,
                    synthetic: false,
                    images: vec![],
                    audios: Vec::new(),
                },
            ]
        })
        .collect()
}

#[tokio::test]
async fn compacts_everything_before_the_bounded_tail() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![AssistantMessage {
            content: Some("The user's original goal was to build the project; the assistant ran the make build and its tests through bash before moving on to the latest user turn.".into()),
            tool_calls: vec![],
            reasoning: None,
        }],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let tool_call = call("call-1", "echo", r#"{"value":"old"}"#);
    let current_turn = vec![
        Message::User {
            content: "recent request".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![
                call("call-2", "bash", r#"{"command":"make"}"#),
                call("call-3", "bash", r#"{"command":"make test"}"#),
            ],
            reasoning: None,
        }),
        Message::Tool {
            call_id: "call-2".into(),
            name: "bash".into(),
            content: "building".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        },
        Message::Tool {
            call_id: "call-3".into(),
            name: "bash".into(),
            content: "still building".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("recent answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
    ];
    let mut transcript = filler_turns(12);
    transcript.extend([
        Message::User {
            content: "original goal".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![tool_call.clone()],
            reasoning: None,
        }),
        Message::Tool {
            call_id: tool_call.id,
            name: "echo".into(),
            content: "old result".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        },
        Message::User {
            content: "follow up".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("noted".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
    ]);
    transcript.extend(current_turn.clone());
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.restore_history(transcript.clone().into_iter().map(Into::into).collect());

    assert_eq!(
        agent.compact().await.unwrap(),
        "The user's original goal was to build the project; the assistant ran the make build and its tests through bash before moving on to the latest user turn."
    );
    // Full history is append-only: the original entries + 1 compaction.
    assert_eq!(agent.history().len(), transcript.len() + 1);
    let SessionEntry::Compaction {
        summary,
        retained,
        current_prompt_at,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    assert_eq!(
        summary,
        "The user's original goal was to build the project; the assistant ran the make build and its tests through bash before moving on to the latest user turn."
    );
    // The retained vector is the plain tail slice — the current prompt is
    // NOT prepended, it is retained only where it actually sits.
    let split = transcript.len() - retained.len();
    assert_eq!(retained, &transcript[split..]);
    assert!(matches!(retained.first(), Some(Message::Assistant(_))));
    assert!(
        split + RETAIN_TAIL >= transcript.len(),
        "the tail is the bounded recent slice"
    );
    assert!(retained.len() <= RETAIN_TAIL + 1);
    // The prompt is the first message of the retained current turn.
    assert_eq!(*current_prompt_at, Some(transcript.len() - 5 - split));
    // The derived context is the summary plus the retained tail.
    let context = agent.context();
    assert_eq!(context.len(), retained.len() + 1);
    assert!(matches!(
        &context[0],
        Message::User { content, .. } if content == "[compacted summary of earlier conversation]\nThe user's original goal was to build the project; the assistant ran the make build and its tests through bash before moving on to the latest user turn."
    ));
    assert_eq!(&context[1..], retained.as_slice());
    let requests = requests.lock().unwrap();
    // The request is the replaced prefix only: the current prompt lives in
    // the retained tail, so the summarizer never sees it.
    assert_eq!(requests[0].len(), split + 1);
    assert!(!requests[0].iter().any(|message| matches!(
        message,
        Message::User { content, .. } if content == "recent request"
    )));
    assert!(matches!(
        requests[0].last().unwrap(),
        Message::User { content, .. } if content.contains("Summarize the earlier conversation")
    ));
}

#[tokio::test]
async fn short_context_compacts_half_of_itself() {
    // A context of at most RETAIN_TAIL messages is NOT permanently
    // uncompactable: the retained window adapts to half the message count
    // (count only), so a short-but-large context — e.g. a few messages whose
    // tool-call arguments are huge and are never projected — can still be
    // summarized instead of failing every high-usage round.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("short summary".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    // 10 messages: exactly half is retained (5), the other 5 are replaced.
    let history = filler_turns(5);
    assert!(history.len() <= RETAIN_TAIL);
    let split = history.len() / 2;
    agent.restore_history(history.clone().into_iter().map(Into::into).collect());

    assert_eq!(agent.compact().await.unwrap(), "short summary");

    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    // Roughly half retained, as a plain suffix slice (no prepended prompt).
    assert_eq!(retained.len(), split);
    assert_eq!(retained, &history[split..]);
    assert!(matches!(retained.first(), Some(Message::Assistant(_))));
    assert_eq!(*current_prompt_at, Some(retained.len() - 2));
    // The summary request carries the replaced prefix only.
    let request = &requests.lock().unwrap()[0];
    assert_eq!(request.len(), split + 1);
    assert!(request.iter().any(|message| matches!(
        message,
        Message::User { content, .. } if content == "filler task 0"
    )));
    assert!(!request.iter().any(|message| matches!(
        message,
        Message::User { content, .. } if content == "filler task 3"
    )));
    assert!(matches!(
        request.last().unwrap(),
        Message::User { content, .. } if content.contains("Summarize the earlier conversation")
    ));
}

#[tokio::test]
async fn context_repairs_unanswered_tool_calls_from_interrupted_turns() {
    let interrupted = vec![
        Message::User {
            content: "do things".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![
                call("call-1", "bash", r#"{"command":"make"}"#),
                call("call-2", "bash", r#"{"command":"make test"}"#),
            ],
            reasoning: None,
        }),
        Message::Tool {
            call_id: "call-1".into(),
            name: "bash".into(),
            content: "built".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        },
    ];
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(interrupted.into_iter().map(Into::into).collect());
    let context = agent.context();
    assert_eq!(context.len(), 4);
    assert!(matches!(
        &context[3],
        Message::Tool { call_id, is_error: true, content, .. }
            if call_id == "call-2" && content.contains("interrupted")
    ));
}

#[tokio::test]
async fn refuses_to_compact_a_too_short_transcript() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = ScriptedModel {
        replies: vec![],
        requests,
        delays: Default::default(),
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.restore_history(vec![
        Message::User {
            content: "short".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    assert!(
        agent
            .compact()
            .await
            .unwrap_err()
            .to_string()
            .contains("nothing to compact")
    );
}

#[tokio::test]
async fn new_keeps_an_already_wired_event_sender() {
    // Tools with an explicit event sender retain it when Agent::new
    // attaches its default session sink.
    struct PreWired;
    #[async_trait]
    impl Tool for PreWired {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "prewired".into(),
                description: "already has a sender".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
            Ok(ToolOutput::text("ok"))
        }
        fn set_event_sender(&mut self, _: mpsc::UnboundedSender<AgentEvent>) {
            panic!("Agent::new must not retarget a pre-wired tool");
        }
        fn has_event_sender(&self) -> bool {
            true
        }
    }
    let model = ScriptedModel {
        replies: vec![AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![],
            reasoning: None,
        }],
        requests: Arc::new(Mutex::new(Vec::new())),
        delays: Default::default(),
    };
    let mut agent = Agent::new(Box::new(model), vec![Box::new(PreWired)]);
    assert_eq!(agent.run("go".into()).await.unwrap(), "done");
}

#[tokio::test]
async fn background_receipt_tracks_running_ids_without_direct_persistence() {
    // Semantic change: the durable `running_tasks` row is now a projection
    // owned by the session runner (it reconciles the live registry), so the
    // direct `Agent` path writes no record at all. What the Agent still owns
    // is its in-memory receipt: an id stays in `background_task_ids()` from
    // the tool boundary until its completion is injected and acknowledged.
    let temp = tempfile::tempdir().unwrap();
    let completion_gate = Arc::new(tokio::sync::Notify::new());
    let completion_sent = Arc::new(tokio::sync::Notify::new());
    let model = ScriptedModel {
        replies: vec![
            AssistantMessage {
                content: None,
                tool_calls: vec![call(
                    "background-1",
                    "bash",
                    r#"{"command":"echo done","background":true}"#,
                )],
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
        ],
        requests: Arc::new(Mutex::new(Vec::new())),
        delays: Default::default(),
    };
    let mut agent = Agent::new(
        Box::new(model),
        vec![Box::new(ScriptedBackgroundTool {
            sender: None,
            completion_gate: Some(completion_gate.clone()),
            completion_sent: Some(completion_sent.clone()),
        })],
    );
    assert_eq!(agent.run("go".into()).await.unwrap(), "started");
    // In flight (the completion is still gated): the receipt holds the id,
    // and the direct Agent path persisted nothing.
    assert!(
        agent.background_task_ids().contains(&1),
        "a started task must stay in the receipt until its completion is acked"
    );
    assert!(agent.has_blocking_background());
    assert!(
        !temp.path().join(".e-agent").exists(),
        "this direct Agent path has no store to write durable task rows"
    );
    completion_gate.notify_one();
    completion_sent.notified().await;
    // The follow-up run drains the completion and drops the receipt.
    assert_eq!(agent.run("next".into()).await.unwrap(), "reacted");
    assert!(
        !agent.background_task_ids().contains(&1),
        "an acked completion must leave the receipt"
    );
    assert!(!agent.has_blocking_background());
    assert!(
        !temp.path().join(".e-agent").exists(),
        "draining a completion must not write durable task rows either"
    );
}

// ── Preview tests (middle-ellipsis) ──────────────────────────────────

#[test]
fn preview_short_text_unchanged() {
    assert_eq!(preview("hello", 10), "hello");
    assert_eq!(preview("hi", 2), "hi");
    assert_eq!(preview("", 5), "");
}

#[test]
fn preview_exact_fit() {
    assert_eq!(preview("abcde", 5), "abcde");
}

#[test]
fn preview_zero_or_one() {
    assert_eq!(preview("hello", 0), "");
    assert_eq!(preview("h", 1), "h");
    assert_eq!(preview("hello", 1), "\u{2026}");
}

#[test]
fn preview_max_2() {
    let r = preview("abcdef", 2);
    assert_eq!(r.chars().count(), 2);
    assert!(r.contains('\u{2026}'));
}

#[test]
fn preview_middle_ellipsis_ascii() {
    let r = preview("abcdefghijklmno", 10);
    assert_eq!(r.chars().count(), 10);
    assert!(r.contains('\u{2026}'));
    // 2:1 head:tail => head=6, tail=3 (available=9)
    assert!(r.starts_with("abcdef"), "head preserved, got {r:?}");
    assert!(r.ends_with("mno"), "tail preserved, got {r:?}");
}

#[test]
fn preview_middle_ellipsis_cjk() {
    let text = "你好世界数据驱动开发";
    let r = preview(text, 8);
    assert_eq!(r.chars().count(), 8);
    assert!(r.contains('\u{2026}'));
    // head=5 chars, tail=2 chars (available=7, 2:1 ratio)
    assert!(r.starts_with("你好世界"), "CJK head, got {r:?}");
    assert!(r.ends_with("开发"), "CJK tail, got {r:?}");
}

#[test]
fn preview_middle_ellipsis_emoji() {
    let text = "a😊b😊c😊d😊e😊f😊g";
    let r = preview(text, 8);
    assert_eq!(r.chars().count(), 8);
    assert!(
        r.contains('\u{2026}'),
        "emoji preview has ellipsis, got {r:?}"
    );
    // char-count respects Unicode, not bytes
}

#[test]
fn preview_char_count_never_exceeds_max() {
    for max in [3usize, 5, 10, 50, 100] {
        let text = "a".repeat(max * 2);
        let r = preview(&text, max);
        assert!(
            r.chars().count() <= max,
            "max={max}: actual {} > {max}, result: {r:?}",
            r.chars().count()
        );
    }
}

// ── BackgroundCompletion structured entry tests ──────────────────────

#[test]
fn background_completion_entry_serde_old_and_new() {
    // Old JSON without label → deserializes with label: None
    let old_json = r#"{"type":"background_completion","id":42,"output":"done"}"#;
    let deserialized: SessionEntry = serde_json::from_str(old_json).unwrap();
    assert!(
        matches!(
            deserialized,
            SessionEntry::BackgroundCompletion {
                id: 42,
                label: None,
                ..
            }
        ),
        "old payload must have label=None, got {deserialized:?}"
    );
    // Roundtrip with a label
    let entry = SessionEntry::BackgroundCompletion {
        archived_only: false,
        id: 43,
        output: "done".into(),
        label: Some("build project".into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    };
    let json = serde_json::to_string(&entry).unwrap();
    assert!(
        json.contains(r#""label":"build project""#),
        "label must be present: {json}"
    );
    let deserialized: SessionEntry = serde_json::from_str(&json).unwrap();
    assert_eq!(deserialized, entry);
    // Roundtrip with None label (serialized without label field)
    let entry_none = SessionEntry::BackgroundCompletion {
        archived_only: false,
        id: 44,
        output: "done".into(),
        label: None,
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    };
    let json_none = serde_json::to_string(&entry_none).unwrap();
    assert!(
        !json_none.contains("label"),
        "None label must be skipped: {json_none}"
    );
    let deserialized_none: SessionEntry = serde_json::from_str(&json_none).unwrap();
    assert_eq!(deserialized_none, entry_none);
}

#[test]
fn background_completion_trace_fields_serde_roundtrip() {
    // Old JSON WITHOUT the trace fields still deserializes: every trace
    // field is Option + serde default, so legacy rows read back None.
    let old_json = r#"{"type":"background_completion","id":7,"output":"done","label":"build"}"#;
    let deserialized: SessionEntry = serde_json::from_str(old_json).unwrap();
    match deserialized {
        SessionEntry::BackgroundCompletion {
            id,
            started_at_ms,
            duration_ms,
            exit_code,
            signal,
            status,
            kind,
            cancellation_source,
            ..
        } => {
            assert_eq!(id, 7);
            assert_eq!(started_at_ms, None, "legacy row: started_at_ms is None");
            assert_eq!(duration_ms, None, "legacy row: duration_ms is None");
            assert_eq!(exit_code, None, "legacy row: exit_code is None");
            assert_eq!(signal, None, "legacy row: signal is None");
            assert_eq!(status, None, "legacy row: status is None");
            assert_eq!(kind, None, "legacy row: kind is None");
            assert_eq!(
                cancellation_source, None,
                "legacy row: cancellation source is None"
            );
        }
        other => panic!("expected BackgroundCompletion, got {other:?}"),
    }

    // New fields serialize (present) and are omitted when None — the wire
    // shape of old sessions stays byte-compatible.
    let full = SessionEntry::BackgroundCompletion {
        archived_only: false,
        id: 9,
        output: "out".into(),
        label: None,
        started_at_ms: Some(1_700_000_000_000),
        duration_ms: Some(1234),
        exit_code: Some(3),
        signal: Some("SIGTERM".into()),
        status: Some("killed".into()),
        kind: Some("bash".into()),
        cancellation_source: Some(CancellationSource::User),
    };
    let json = serde_json::to_value(&full).unwrap();
    let obj = json.as_object().unwrap();
    assert_eq!(obj["started_at_ms"], 1_700_000_000_000u64);
    assert_eq!(obj["duration_ms"], 1234u64);
    assert_eq!(obj["exit_code"], 3);
    assert_eq!(obj["signal"], "SIGTERM");
    assert_eq!(obj["status"], "killed");
    assert_eq!(obj["kind"], "bash");
    assert_eq!(obj["cancellation_source"], "user");
    let back: SessionEntry = serde_json::from_value(json).unwrap();
    assert_eq!(back, full);

    // None trace fields are skipped entirely (no "duration_ms": null noise).
    let minimal = SessionEntry::BackgroundCompletion {
        archived_only: false,
        id: 1,
        output: "o".into(),
        label: None,
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    };
    let json_min = serde_json::to_string(&minimal).unwrap();
    for field in [
        "started_at_ms",
        "duration_ms",
        "exit_code",
        "signal",
        "status",
        "kind",
        "cancellation_source",
    ] {
        assert!(
            !json_min.contains(field),
            "None trace field {field} must be skipped: {json_min}"
        );
    }
    let back_min: SessionEntry = serde_json::from_str(&json_min).unwrap();
    assert_eq!(back_min, minimal);
}

#[test]
fn context_formats_background_completion_with_label_variants() {
    // Verify context() output for label=Some("build"), whitespace, and None.
    let cases: &[(&str, Option<&str>, &str)] = &[
        (
            "build",
            Some("build"),
            "[background task 7 completed: build]",
        ),
        ("", None, "[background task 7 completed]"),
        ("  ", None, "[background task 7 completed]"),
    ];
    for (_name, label_val, expected_header) in cases {
        let label = label_val.map(|s| s.to_string());
        let mut agent = Agent::new(
            Box::new(ScriptedModel {
                replies: vec![],
                requests: Arc::new(Mutex::new(Vec::new())),
                delays: Default::default(),
            }),
            vec![],
        );
        agent.restore_history(vec![SessionEntry::BackgroundCompletion {
            archived_only: false,
            id: 7,
            output: "full output text\nwith multiple\nlines".into(),
            label,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        }]);
        let msgs = agent.context();
        assert_eq!(msgs.len(), 1);
        let expected = format!("{expected_header}\nfull output text\nwith multiple\nlines");
        assert!(
            matches!(&msgs[0], Message::User { content, .. } if content == &expected),
            "label={label_val:?}: expected {expected:?}, got {:?}",
            match &msgs[0] {
                Message::User { content, .. } => content,
                _ => "(wrong variant)",
            }
        );
    }
}

#[test]
fn context_tags_delegate_completion_notice_with_session_id() {
    // A delegate completion notice names the child's session id — the exact
    // `send_message` target — right after the existing header, untruncated.
    // A bash completion carries no child session, so its header stays
    // byte-identical to before.
    const CHILD: &str = "sub-0123456789abcdef0123456789abcdef";
    let cases: [(Option<&str>, String, String); 2] = [
        (
            Some("delegate"),
            format!("subagent session: {CHILD}\nanswer"),
            format!(
                "[background task 7 completed: review] [session: {CHILD}]\nsubagent session: {CHILD}\nanswer"
            ),
        ),
        (
            Some("bash"),
            "exit code: 0\nok".to_string(),
            "[background task 7 completed: review]\nexit code: 0\nok".to_string(),
        ),
    ];
    for (kind, output, expected) in cases {
        let mut agent = Agent::new(
            Box::new(ScriptedModel {
                replies: vec![],
                requests: Arc::new(Mutex::new(Vec::new())),
                delays: Default::default(),
            }),
            vec![],
        );
        agent.restore_history(vec![SessionEntry::BackgroundCompletion {
            archived_only: false,
            id: 7,
            output,
            label: Some("review".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: kind.map(str::to_string),
            cancellation_source: None,
        }]);
        let msgs = agent.context();
        assert_eq!(msgs.len(), 1);
        let content = match &msgs[0] {
            Message::User { content, .. } => content,
            _ => panic!("expected a user-shaped completion notice"),
        };
        assert_eq!(content, &expected, "kind={kind:?}");
        match kind {
            Some("delegate") => assert!(
                content.contains(&format!("[session: {CHILD}]")),
                "delegate notice must carry the untruncated session id: {content}"
            ),
            _ => assert!(
                !content.contains("[session:"),
                "bash notice must not gain a session tag: {content}"
            ),
        }
    }
}

#[test]
fn background_completion_and_notice_coexist_in_context() {
    // Old Notice entries must still work alongside new BackgroundCompletion.
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![
        SessionEntry::Notice {
            text: "[background task 1 completed]\nold style".into(),
        },
        SessionEntry::BackgroundCompletion {
            archived_only: false,
            id: 2,
            output: "new style".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        },
    ]);
    let msgs = agent.context();
    assert_eq!(msgs.len(), 2);
    assert!(matches!(
        &msgs[0],
        Message::User { content, .. } if content.contains("old style")
    ));
    assert!(matches!(
        &msgs[1],
        Message::User { content, .. } if content == "[background task 2 completed]\nnew style"
    ));
}

// ── Provider-context projection: full canonical vs bounded request ────
// The canonical `context()` is FULL/LOSSLESS (no bounding at all); only
// request copies (`context_request`, and the compaction request derived
// from it) bound eligible oversized persisted fields, replacing them with a
// UTF-8-safe head+tail plus a direct eout1 ref (`read_output`
// ref). A field without a located key stays FULL (never an unusable ref).

/// A JSONL located key for `ordinal` inside a tempdir-backed session file.
fn jsonl_location(root: &std::path::Path, session: &str, ordinal: i64) -> EntryLocation {
    EntryLocation {
        backend: "jsonl",
        fingerprint: crate::session_store::workspace_root_fingerprint(root),
        backend_fp: crate::session_store::backend_instance_fingerprint(
            "jsonl",
            &crate::session_store::derive_workspace_id(root),
        ),
        session: session.to_owned(),
        key: crate::session_store::LocatedKey::Jsonl { ordinal },
        entry_hash: String::new(), // filled by the caller when known
    }
}

#[test]
fn context_is_full_and_lossless_for_background_completions() {
    // The canonical context() must round-trip the persisted output byte for
    // byte, however large (only request copies are bounded).
    let output = format!(
        "{}{}{}",
        "h".repeat(PROJECTION_HEAD_BYTES + 1),
        "OMITTED-MIDDLE",
        "t".repeat(PROJECTION_TAIL_BYTES + 1)
    );
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![SessionEntry::BackgroundCompletion {
        archived_only: false,
        id: 1,
        output: output.clone(),
        label: None,
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    }]);
    let msgs = agent.context();
    assert_eq!(msgs.len(), 1);
    let Message::User { content, .. } = &msgs[0] else {
        panic!("expected a user message, got {:?}", msgs[0]);
    };
    assert_eq!(
        *content,
        format!("[background task 1 completed]\n{output}"),
        "canonical context must be full and lossless"
    );
}

#[test]
fn context_is_full_for_notices_and_compaction_summaries() {
    let huge = "x".repeat(PROJECTION_THRESHOLD * 2);
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![
        SessionEntry::Compaction {
            summary: huge.clone(),
            retained: vec![],
            current_prompt_at: None,
            no_current_prompt: false,
        },
        SessionEntry::Notice { text: huge.clone() },
    ]);
    let msgs = agent.context();
    assert_eq!(msgs.len(), 2);
    assert!(
        matches!(&msgs[0], Message::User { content, .. } if content == &format!("[compacted summary of earlier conversation]\n{huge}"))
    );
    assert!(matches!(&msgs[1], Message::User { content, .. } if content == &huge));
}

/// A long batch report stays out of the notice (which is bounded) and is
/// reachable through two `read_output` pages: the default page ends before the
/// deep marker, and the second hop (its `next_offset`) returns it.
#[tokio::test]
async fn long_report_is_reachable_through_two_read_output_pages() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let session = "long-batch".to_owned();
    let deep = "DEEP-MIDDLE-MARKER";
    let output = format!("HEAD\n{}{}{}", "x".repeat(13_000), deep, "y".repeat(200));
    assert!(output.len() > 12_288);
    let store = crate::session_store::SessionStore::Jsonl;
    let entry = SessionEntry::BackgroundCompletion {
        archived_only: true,
        id: 77,
        output: output.clone(),
        label: Some("long".into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: Some("bash".into()),
        cancellation_source: None,
    };
    let locations = store
        .append_located(root, &session, std::slice::from_ref(&entry))
        .await
        .unwrap();
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    )
    .with_deferred_background_delivery();
    agent.apply_entry_located(entry, locations.into_iter().next());

    let notice = agent.background_batch_notice().expect("a batch notice");
    assert!(
        notice.len() < 2048,
        "the notice stays bounded: {}",
        notice.len()
    );
    assert!(!notice.contains(deep), "the deep marker is not previewed");
    let reference = notice
        .split("read_output ref=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .expect("a read_output ref")
        .to_owned();

    let first = crate::tools::output::execute(&store, root, &session, &reference, 0, 12_288)
        .await
        .unwrap();
    assert!(
        !first.contains(deep),
        "page one cannot reach the deep marker"
    );
    let page: serde_json::Value = serde_json::from_str(&first).unwrap();
    let next = page["next_offset"].as_u64().expect("a next page");
    let second =
        crate::tools::output::execute(&store, root, &session, &reference, next as usize, 12_288)
            .await
            .unwrap();
    assert!(
        second.contains(deep),
        "the second hop reaches the middle report"
    );
    assert!(
        second.contains(&"y".repeat(200)),
        "the whole report is retrievable"
    );
}

// ── Deferred main-session delivery (archived_only) ──────────────────

/// A main-session completion is archive/panel material: the canonical
/// context still holds the whole report (transcript/compaction readers), but
/// the provider request excludes it entirely — the batched Notice is its
/// model-facing form.
#[test]
fn archived_only_completion_never_reaches_the_provider_request() {
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    )
    .with_deferred_background_delivery();
    let root = tempfile::tempdir().unwrap();
    let session = "archived-only".to_owned();
    let entry = SessionEntry::BackgroundCompletion {
        archived_only: true,
        id: 5,
        output: "ARCHIVED-REPORT-BODY".into(),
        label: Some("build".into()),
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: Some("bash".into()),
        cancellation_source: None,
    };
    let payload = serde_json::to_string(&entry).unwrap();
    let mut location = jsonl_location(root.path(), &session, 0);
    location.entry_hash = crate::session_store::entry_payload_hash(&payload);
    agent.apply_entry_located(entry, Some(location));

    // Canonical context (what a transcript reader/compaction sees) is whole.
    let canonical = agent.context();
    assert!(
        canonical.iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content.contains("ARCHIVED-REPORT-BODY")
        )),
        "canonical context must keep the full report: {canonical:?}"
    );
    // The provider request does not contain it, in any form.
    let request = agent.context_request();
    assert!(
        !request.iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content.contains("ARCHIVED-REPORT-BODY")
        )),
        "an archived completion must never reach the provider: {request:?}"
    );
}

/// Every row written before this marker existed (and every subagent row)
/// deserializes as `archived_only: false` and keeps the original immediate
/// projection — an upgrade never hides an already-delivered report.
#[test]
fn legacy_completion_still_enters_the_provider_request() {
    let legacy_json =
        r#"{"type":"background_completion","id":3,"output":"LEGACY-REPORT","label":"old"}"#;
    let entry: SessionEntry = serde_json::from_str(legacy_json).unwrap();
    assert!(matches!(
        &entry,
        SessionEntry::BackgroundCompletion {
            archived_only: false,
            ..
        }
    ));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    )
    .with_deferred_background_delivery();
    agent.restore_history(vec![entry]);
    // The restored cursor starts after the loaded rows (no resume re-report).
    assert!(agent.background_batch_notice().is_none());
    let request = agent.context_request();
    assert!(
        request.iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content.contains("LEGACY-REPORT")
        )),
        "a legacy completion keeps the original projection: {request:?}"
    );
}

/// The one batched Notice: id + label (+ delegate child session id), a
/// bounded preview, and the `read_output` ref that pages the full persisted
/// report. Each completion is reported exactly once, and the text asserts no
/// test result or success.
#[test]
fn background_batch_notice_summarizes_once_with_read_pointers() {
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    )
    .with_deferred_background_delivery();
    let root = tempfile::tempdir().unwrap();
    let session = "batch-notice".to_owned();
    let child = "sub-0123456789abcdef0123456789abcdef";
    let long_output = format!(
        "HEAD-MARKER\n{}{}",
        "x".repeat(2048),
        "OMITTED-MIDDLE-MARKER"
    );
    let entries = vec![
        SessionEntry::BackgroundCompletion {
            archived_only: true,
            id: 21,
            output: long_output.clone(),
            label: Some("cargo test".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: Some("bash".into()),
            cancellation_source: None,
        },
        SessionEntry::BackgroundCompletion {
            archived_only: true,
            id: 22,
            output: format!("subagent session: {child}\nchild answer"),
            label: Some("fixer".into()),
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: Some("delegate".into()),
            cancellation_source: None,
        },
    ];
    for (ordinal, entry) in entries.into_iter().enumerate() {
        let payload = serde_json::to_string(&entry).unwrap();
        let mut location = jsonl_location(root.path(), &session, ordinal as i64);
        location.entry_hash = crate::session_store::entry_payload_hash(&payload);
        agent.apply_entry_located(entry, Some(location));
    }

    let text = agent.background_batch_notice().expect("a batch notice");
    assert!(text.contains("#21 cargo test"), "{text}");
    assert!(
        text.contains(&format!("#22 fixer [session: {child}]")),
        "{text}"
    );
    assert!(
        text.contains("HEAD-MARKER"),
        "a preview must be shown: {text}"
    );
    assert!(
        !text.contains("OMITTED-MIDDLE-MARKER"),
        "the preview must be bounded: {text}"
    );
    assert!(text.contains("read_output ref=eout1.0.b"), "{text}");
    assert!(text.contains("read_output ref=eout1.1.b"), "{text}");
    assert!(text.contains("read the full report"), "{text}");
    for forbidden in ["passed", "succeeded", "success", "failed"] {
        assert!(
            !text.to_ascii_lowercase().contains(forbidden),
            "the notice must not assert a result ({forbidden}): {text}"
        );
    }
    // It also persists as a model-visible Notice, never as a completion.
    assert!(text.starts_with("[background completions delivered as a batch]"));

    agent.mark_background_reported();
    assert!(
        agent.background_batch_notice().is_none(),
        "each completion is reported exactly once"
    );
}

#[test]
fn context_request_passes_legacy_small_outputs_through_byte_identical() {
    // A completion that is NOT archive-only (every legacy row, and every
    // subagent completion) keeps the original request projection: an output
    // at or below the projection threshold passes through byte-identical —
    // no marker, no receipt, no truncation.

    let output = "small output\n".repeat(10);
    assert!(output.len() <= PROJECTION_THRESHOLD);
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    let root = tempfile::tempdir().unwrap();
    let session = "proj-small".to_owned();
    let mut location = jsonl_location(root.path(), &session, 0);
    let payload = serde_json::to_string(&SessionEntry::BackgroundCompletion {
        archived_only: false,
        id: 1,
        output: output.clone(),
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
    location.entry_hash = crate::session_store::entry_payload_hash(&payload);
    agent.restore_located(
        vec![SessionEntry::BackgroundCompletion {
            archived_only: false,
            id: 1,
            output: output.clone(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        }],
        vec![Some(location)],
    );
    let msgs = agent.context_request();
    assert_eq!(msgs.len(), 1);
    let Message::User { content, .. } = &msgs[0] else {
        panic!("expected a user message, got {:?}", msgs[0]);
    };
    assert_eq!(*content, format!("[background task 1 completed]\n{output}"));
    assert!(!content.contains("ref=eout1."));
}

#[test]
fn context_request_bounds_oversized_background_completion_with_receipt() {
    let output = format!(
        "{}{}{}",
        "h".repeat(PROJECTION_HEAD_BYTES),
        "OMITTED-MIDDLE",
        "t".repeat(PROJECTION_TAIL_BYTES)
    );
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    let root = tempfile::tempdir().unwrap();
    let session = "proj-test".to_owned();
    let mut location = jsonl_location(root.path(), &session, 0);
    // The entry hash is the sha256 of the exact persisted payload.
    let payload = serde_json::to_string(&SessionEntry::BackgroundCompletion {
        archived_only: false,
        id: 1,
        output: output.clone(),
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
    location.entry_hash = crate::session_store::entry_payload_hash(&payload);
    agent.restore_located(
        vec![SessionEntry::BackgroundCompletion {
            archived_only: false,
            id: 1,
            output: output.clone(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        }],
        vec![Some(location.clone())],
    );
    let msgs = agent.context_request();
    assert_eq!(msgs.len(), 1);
    let Message::User { content, .. } = &msgs[0] else {
        panic!("expected a user message, got {:?}", msgs[0]);
    };
    // Header is retained verbatim, middle is gone, marker reports the
    // omitted bytes and embeds the receipt.
    assert!(
        content.starts_with("[background task 1 completed]\n"),
        "header must be retained: {content:?}"
    );
    assert!(
        content.contains("[truncated: 14 bytes omitted; read_output ref="),
        "marker must report the omitted bytes and embed the receipt: {content:?}"
    );
    assert!(!content.contains("OMITTED-MIDDLE"));
    assert!(content.ends_with(&"t".repeat(PROJECTION_TAIL_BYTES)));
    // The embedded receipt verifies against the same binding.
    let ref_start = content.find("ref=eout1.").unwrap() + "ref=".len();
    let ref_end = content[ref_start..].find(']').unwrap() + ref_start;
    let receipt = &content[ref_start..ref_end];
    // Bounded projection = header + head + marker(with receipt) + tail.
    assert_eq!(
        content.len(),
        "[background task 1 completed]\n".len()
            + PROJECTION_HEAD_BYTES
            + format!("\n[truncated: 14 bytes omitted; read_output ref={receipt}]\n").len()
            + PROJECTION_TAIL_BYTES,
    );
    assert_eq!(receipt, "eout1.0.b");
    // The persisted entry keeps the FULL output untouched.
    assert!(matches!(
        agent.history().first().unwrap(),
        SessionEntry::BackgroundCompletion { output: persisted, .. } if *persisted == output
    ));
}

#[test]
fn context_request_bounds_oversized_tool_content_with_receipt() {
    let content = format!(
        "{}{}{}",
        "a".repeat(PROJECTION_HEAD_BYTES),
        "SECRET-MIDDLE",
        "b".repeat(PROJECTION_TAIL_BYTES)
    );
    let tool_call = call("call_9", "bash", r#"{}"#);
    let entry = SessionEntry::Message {
        message: Message::Tool {
            call_id: tool_call.id.clone(),
            name: "bash".into(),
            content: content.clone(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        },
    };
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    let root = tempfile::tempdir().unwrap();
    let session = "proj-test".to_owned();
    let mut location = jsonl_location(root.path(), &session, 1);
    location.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&entry).unwrap());
    agent.restore_located(
        vec![
            SessionEntry::Message {
                message: Message::Assistant(AssistantMessage {
                    content: None,
                    tool_calls: vec![tool_call],
                    reasoning: None,
                }),
            },
            entry,
        ],
        vec![None, Some(location)],
    );
    let msgs = agent.context_request();
    assert_eq!(msgs.len(), 2);
    let Message::Tool {
        content: bounded,
        call_id,
        name,
        is_error,
        synthetic,
        images,
        ..
    } = &msgs[1]
    else {
        panic!("expected a tool message, got {:?}", msgs[1]);
    };
    assert!(bounded.starts_with(&"a".repeat(PROJECTION_HEAD_BYTES)));
    assert!(bounded.ends_with(&"b".repeat(PROJECTION_TAIL_BYTES)));
    assert!(bounded.contains("ref=eout1."));
    assert!(!bounded.contains("SECRET-MIDDLE"));
    // Tool identity is exact: id/name/error/synthetic/images untouched.
    assert_eq!(call_id, "call_9");
    assert_eq!(name, "bash");
    assert!(!is_error);
    assert!(!synthetic);
    assert!(images.is_empty());
}

#[test]
fn context_request_bounds_notice_and_historical_user_content() {
    let huge = "z".repeat(PROJECTION_THRESHOLD + 10);
    let user = SessionEntry::Message {
        message: Message::User {
            content: huge.clone(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    };
    let notice = SessionEntry::Notice { text: huge.clone() };
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    let root = tempfile::tempdir().unwrap();
    let session = "proj-test".to_owned();
    let mut loc_user = jsonl_location(root.path(), &session, 0);
    loc_user.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&user).unwrap());
    let mut loc_notice = jsonl_location(root.path(), &session, 1);
    loc_notice.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&notice).unwrap());
    let current = SessionEntry::Message {
        message: Message::User {
            content: "current prompt".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    };
    agent.restore_located(
        vec![user, notice, current],
        vec![Some(loc_user), Some(loc_notice), None],
    );
    let msgs = agent.context_request();
    assert_eq!(msgs.len(), 3);
    let Message::User { content, .. } = &msgs[0] else {
        panic!("expected user, got {:?}", msgs[0]);
    };
    assert!(content.contains("ref=eout1."));
    assert!(!content.contains(&huge));
    let Message::User { content, .. } = &msgs[1] else {
        panic!("expected notice user, got {:?}", msgs[1]);
    };
    assert!(content.contains("ref=eout1."));
    assert!(content.starts_with(&"z".repeat(PROJECTION_HEAD_BYTES)));
    let Message::User { content, .. } = &msgs[2] else {
        panic!("expected current user, got {:?}", msgs[2]);
    };
    assert_eq!(content, "current prompt");
}

#[test]
fn context_request_bounds_oversized_current_prompt_with_receipt() {
    // The current user prompt gets NO exemption: an oversized prompt is
    // projected like any other located field (head+tail plus a `read_output`
    // ref), so it can never become a non-shrinkable floor on the wire. The
    // full text stays durable and retrievable through the receipt.
    let huge = format!(
        "{}{}{}",
        "y".repeat(PROJECTION_HEAD_BYTES),
        "OMITTED-MIDDLE",
        "t".repeat(PROJECTION_TAIL_BYTES)
    );
    let current = SessionEntry::Message {
        message: Message::User {
            content: huge.clone(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    };
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.set_context_prefix("SYSTEM-PREFIX".into());
    let root = tempfile::tempdir().unwrap();
    let session = "proj-test".to_owned();
    let mut loc = jsonl_location(root.path(), &session, 0);
    loc.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&current).unwrap());
    agent.restore_located(vec![current], vec![Some(loc)]);
    let msgs = agent.context_request();
    assert_eq!(msgs.len(), 2);
    assert!(matches!(&msgs[0], Message::System { content } if content == "SYSTEM-PREFIX"));
    let Message::User { content, .. } = &msgs[1] else {
        panic!("expected the current user, got {:?}", msgs[1]);
    };
    assert!(content.starts_with(&"y".repeat(PROJECTION_HEAD_BYTES)));
    assert!(content.ends_with(&"t".repeat(PROJECTION_TAIL_BYTES)));
    assert!(
        content.contains("ref=eout1."),
        "the bounded prompt must carry a read_output receipt: {content:?}"
    );
    assert!(!content.contains(&huge));
}

#[test]
fn context_request_keeps_goal_tool_calls_and_reasoning_exact() {
    let huge = "w".repeat(PROJECTION_THRESHOLD + 10);
    let tool_call = call("call-1", "bash", r#"{"command":"ls"}"#);
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    let assistant = SessionEntry::Message {
        message: Message::Assistant(AssistantMessage {
            content: Some(huge.clone()),
            tool_calls: vec![tool_call.clone()],
            reasoning: Some("DEEPSEEK-REASONING".into()),
        }),
    };
    let root = tempfile::tempdir().unwrap();
    let session = "proj-test".to_owned();
    let mut loc = jsonl_location(root.path(), &session, 0);
    loc.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&assistant).unwrap());
    let tool_result = SessionEntry::Message {
        message: Message::Tool {
            call_id: "call-1".into(),
            name: "bash".into(),
            content: "ok".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        },
    };
    // A user message after the assistant makes the assistant "historical"
    // (the user becomes the current message and stays full; the assistant
    // content is eligible).
    let user = SessionEntry::Message {
        message: Message::User {
            content: "now what?".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    };
    agent.restore_located(
        vec![assistant, tool_result, user],
        vec![Some(loc), None, None],
    );
    let msgs = agent.context_request();
    assert_eq!(msgs.len(), 3);
    let Message::Assistant(bounded) = &msgs[0] else {
        panic!("expected assistant, got {:?}", msgs[0]);
    };
    assert!(
        bounded.content.as_ref().unwrap().contains("ref=eout1."),
        "historical assistant content must be bounded"
    );
    assert!(!bounded.content.as_ref().unwrap().contains(&huge));
    // Tool calls and reasoning are EXACT (DeepSeek replay semantics intact).
    assert_eq!(bounded.tool_calls, vec![tool_call]);
    assert_eq!(bounded.reasoning.as_deref(), Some("DEEPSEEK-REASONING"));
}

#[test]
fn context_request_leaves_unlocated_fields_full() {
    // Legacy/test in-memory entries have no located key: oversized fields
    // stay FULL — never an unusable receipt ref.

    let huge = "v".repeat(PROJECTION_THRESHOLD + 10);
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![SessionEntry::Notice { text: huge.clone() }]);
    let msgs = agent.context_request();
    assert_eq!(msgs.len(), 1);
    assert!(
        matches!(&msgs[0], Message::User { content, .. } if content == &huge),
        "unlocated oversized field must stay full (no unusable ref)"
    );
    assert!(!format!("{:?}", msgs[0]).contains("eout1."));
}

#[test]
fn context_request_with_location_uses_direct_ref() {
    let huge = "u".repeat(PROJECTION_THRESHOLD + 10);
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    let root = tempfile::tempdir().unwrap();
    let session = "proj-test".to_owned();
    let mut loc = jsonl_location(root.path(), &session, 0);
    let entry = SessionEntry::Notice { text: huge.clone() };
    loc.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&entry).unwrap());
    agent.restore_located(vec![entry], vec![Some(loc)]);
    let msgs = agent.context_request();
    assert!(
        matches!(&msgs[0], Message::User { content, .. } if content.contains("ref=eout1.0.n") && !content.contains(&huge)),
        "persisted location should issue a direct ref"
    );
}

#[tokio::test]
async fn compaction_retained_stays_full_and_request_is_bounded() {
    // An oversized background completion lands inside the retained tail: the
    // persisted Compaction.retained keeps it FULL (lossless), while the
    // compaction REQUEST carries only the bounded projection of the replaced
    // prefix. The tail is the plain last-RETAIN_TAIL slice — no prompt is
    // prepended to it.
    let requests = Arc::new(Mutex::new(Vec::new()));

    let model = ScriptedModel {
        replies: vec![AssistantMessage {
            content: Some("summary".into()),
            tool_calls: vec![],
            reasoning: None,
        }],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let tool_call = call("call-1", "echo", r#"{"value":"old"}"#);
    let huge = format!(
        "{}{}{}",
        "h".repeat(PROJECTION_HEAD_BYTES),
        "OMITTED-MIDDLE",
        "t".repeat(PROJECTION_TAIL_BYTES)
    );
    let mut agent = Agent::new(Box::new(model), vec![]);
    let root = tempfile::tempdir().unwrap();
    let session = "proj-test".to_owned();
    let mut loc = jsonl_location(root.path(), &session, 0);
    let completion = SessionEntry::BackgroundCompletion {
        archived_only: false,
        id: 9,
        output: huge.clone(),
        label: None,
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    };
    loc.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&completion).unwrap());
    let mut history: Vec<SessionEntry> = filler_turns(10).into_iter().map(Into::into).collect();
    let mut locations: Vec<Option<EntryLocation>> = vec![None; history.len()];
    history.extend([
        // Pre-turn history (compactable): the real conversation before
        // the current turn.
        Message::User {
            content: "first task".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![tool_call.clone()],
            reasoning: None,
        })
        .into(),
        Message::Tool {
            call_id: tool_call.id,
            name: "echo".into(),
            content: "first result".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        }
        .into(),
        // The CURRENT actual user prompt.
        Message::User {
            content: "original goal".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call("call-2", "echo", r#"{"value":"x"}"#)],
            reasoning: None,
        })
        .into(),
        Message::Tool {
            call_id: "call-2".into(),
            name: "echo".into(),
            content: "current result".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        }
        .into(),
        // A background completion AFTER the turn: user-shaped but NOT
        // the current prompt.
        completion,
    ]);
    locations.extend([None, None, None, None, None, None, Some(loc)]);
    let history_len = history.len();
    agent.restore_located(history, locations);

    agent.compact().await.unwrap();

    // The retained tail is the plain last-RETAIN_TAIL slice, FULL
    // (lossless): it opens on a filler Assistant and ends with the current
    // turn plus its completion.
    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        no_current_prompt,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    assert_eq!(retained.len(), RETAIN_TAIL);
    assert!(
        matches!(retained.first(), Some(Message::Assistant(_))),
        "no prompt is prepended: {:?}",
        retained.first()
    );
    assert_eq!(
        retained
            .iter()
            .filter(|message| matches!(
                message,
                Message::User { content, .. } if content == "original goal"
            ))
            .count(),
        1,
        "the current prompt appears exactly once (never duplicated)"
    );
    assert_eq!(
        *current_prompt_at,
        Some(retained.len() - 4),
        "provenance points at the retained prompt, not at index 0"
    );
    assert!(!*no_current_prompt);
    let Message::User { content, .. } = retained.last().unwrap() else {
        panic!("expected the completion in the retained tail");
    };
    assert_eq!(
        *content,
        format!("[background task 9 completed]\n{huge}"),
        "persisted retained must be FULL"
    );
    // The persisted history still holds the FULL completion output.
    assert!(agent.history().iter().any(|entry| matches!(
        entry,
        SessionEntry::BackgroundCompletion { output, .. } if *output == huge
    )));
    // The compaction request carried ONLY the replaced prefix: no current
    // prompt, no completion, no OMITTED-MIDDLE.
    let request = &requests.lock().unwrap()[0];
    assert!(!request.iter().any(|message| matches!(
        message,
        Message::User { content, .. } if content.contains("OMITTED-MIDDLE")
    )));
    assert!(!request.iter().any(|message| matches!(
        message,
        Message::User { content, .. } if content == "original goal"
    )));
    // Replaced prefix + the summary prompt.
    assert_eq!(request.len(), history_len - RETAIN_TAIL + 1);

    // The NEXT request (after the compaction): the retained projection
    // uses the persisted provenance — the current prompt is the actual
    // user, the LATER background completion is NOT (it stays full only
    // because the direct-Agent compaction entry has no located key; a
    // located retained projection is bounded — see
    // `context_request_bounds_second_retained_projection` and
    // `main_compaction_provenance_ignores_background_completion`).
    let next = agent.context_request();
    assert_eq!(next.len(), retained.len() + 1); // summary + retained tail
    assert!(matches!(
        &next[1 + current_prompt_at.unwrap()],
        Message::User { content, .. } if content == "original goal"
    ));
    let Message::User { content, .. } = next.last().unwrap() else {
        panic!("expected the projected completion, got {:?}", next.last());
    };
    assert!(
        !content.contains("ref=eout1."),
        "no located key → fail-open full: {content:?}"
    );
}

#[tokio::test]
async fn main_compaction_provenance_ignores_background_completion() {
    // The audit scenario `[actual prompt, background completion]` with a
    // transcript long enough to compact: a background completion arrives
    // AFTER the current turn. The retained tail is the plain recent slice,
    // and provenance marks the ACTUAL prompt — the user-shaped completion
    // that follows it is never the current prompt.
    let requests = Arc::new(Mutex::new(Vec::new()));

    let model = ScriptedModel {
        replies: vec![AssistantMessage {
            content: Some("summary".into()),
            tool_calls: vec![],
            reasoning: None,
        }],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    let mut history: Vec<SessionEntry> = filler_turns(12).into_iter().map(Into::into).collect();
    history.extend([
        // The CURRENT actual user prompt.
        Message::User {
            content: "the actual prompt".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("working on it".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        // A background completion AFTER the turn: user-shaped, NOT the
        // current prompt.
        SessionEntry::BackgroundCompletion {
            archived_only: false,
            id: 7,
            output: "bg output".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        },
    ]);
    let history_len = history.len();
    agent.restore_history(history);

    agent.compact().await.unwrap();

    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        no_current_prompt,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    // The retained tail is the plain slice: ..., prompt, assistant,
    // completion.
    assert_eq!(retained.len(), RETAIN_TAIL);
    assert!(matches!(retained.first(), Some(Message::Assistant(_))));
    assert_eq!(
        *current_prompt_at,
        Some(RETAIN_TAIL - 3),
        "provenance points at the actual prompt, not at the completion"
    );
    assert!(matches!(
        &retained[RETAIN_TAIL - 3],
        Message::User { content, .. } if content == "the actual prompt"
    ));
    assert!(matches!(
        retained.last().unwrap(),
        Message::User { content, .. } if content == "[background task 7 completed]\nbg output"
    ));
    assert!(!*no_current_prompt);
    // The request is the replaced prefix: it never carries the prompt.
    let request = &requests.lock().unwrap()[0];
    assert_eq!(request.len(), history_len - RETAIN_TAIL + 1);
    assert!(!request.iter().any(|message| matches!(
        message,
        Message::User { content, .. } if content == "the actual prompt"
    )));

    // Replay marks EXACTLY the prompt as actual-user: the completion stays
    // boundable (it is not the current prompt).
    let items = agent.context_items();
    let actual: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.actual_user)
        .map(|(index, _)| index)
        .collect();
    assert_eq!(actual, vec![1 + RETAIN_TAIL - 3]);
    assert!(matches!(
        &items[1 + RETAIN_TAIL - 1].message,
        Message::User { content, .. } if content.starts_with("[background task 7 completed]")
    ));
    assert!(!items[1 + RETAIN_TAIL - 1].actual_user);
    assert!(
        !items[1 + RETAIN_TAIL - 3].keep_full,
        "no keep_full exemption"
    );
    // The provenance index survives real serialization (not only the
    // absence marker): the persisted entry carries the index, and the
    // explicit "no current prompt" marker stays absent.
    let json = serde_json::to_string(agent.history().last().unwrap()).unwrap();
    assert!(
        json.contains(&format!("\"current_prompt_at\":{}", RETAIN_TAIL - 3)),
        "{json}"
    );
    assert!(!json.contains("no_current_prompt"), "{json}");
}

#[test]
fn resumed_projection_keeps_actual_user_provenance() {
    // A compaction entry persisted by the fixed code carries
    // `current_prompt_at`: on RESUME the retained projection marks exactly
    // that message as the current prompt — a background completion earlier
    // in the retained array is NOT the current prompt and stays boundable.

    let huge = "p".repeat(PROJECTION_THRESHOLD + 10);
    let retained = vec![
        // A user-shaped background completion projected into the retained
        // array BEFORE the current prompt (a legacy-compaction shape the
        // old guess would misread as the current prompt).
        Message::User {
            content: format!("[background task 3 completed]\n{huge}"),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::User {
            content: "the actual prompt".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ];
    let compaction = SessionEntry::Compaction {
        summary: "summary".into(),
        retained: retained.clone(),
        // Provenance: retained[1] is the current prompt.
        current_prompt_at: Some(1),
        no_current_prompt: false,
    };
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    let root = tempfile::tempdir().unwrap();
    let session = "resumed-prov".to_owned();
    let mut loc = jsonl_location(root.path(), &session, 0);
    loc.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&compaction).unwrap());
    agent.restore_located(vec![compaction], vec![Some(loc)]);
    let msgs = agent.context_request();
    // Summary + the two retained messages.
    assert_eq!(msgs.len(), 3);
    // The background completion (retained[0]) is NOT the current prompt:
    // it is bounded with a receipt, not kept full.
    let Message::User { content, .. } = &msgs[1] else {
        panic!("expected the completion projection, got {:?}", msgs[1]);
    };
    assert!(
        content.contains("ref=eout1.") && !content.contains(&huge),
        "the completion must be bounded, not treated as the current prompt: {content:?}"
    );
    // The ACTUAL prompt (retained[1]) is the current prompt: full.
    assert!(matches!(
        &msgs[2],
        Message::User { content, .. } if content == "the actual prompt"
    ));
    // And the receipt resolves against the compaction_retained field.
    let ref_start = content.find("ref=eout1.").unwrap() + "ref=".len();
    let ref_end = content[ref_start..].find(']').unwrap() + ref_start;
    let receipt = &content[ref_start..ref_end];
    assert_eq!(receipt, "eout1.0.r");
}

#[test]
fn context_request_bounds_second_retained_projection() {
    // retained = [real current prompt, background-completion projection]:
    // the FIRST user is the current prompt (full), the SECOND user-shaped
    // message is a projection and is bounded with a compaction_retained
    // receipt.

    let huge = "p".repeat(PROJECTION_THRESHOLD + 10);
    let retained = vec![
        Message::User {
            content: "current prompt".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::User {
            content: format!("[background task 3 completed]\n{huge}"),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ];
    let compaction = SessionEntry::Compaction {
        summary: "summary".into(),
        retained: retained.clone(),
        current_prompt_at: None,
        no_current_prompt: false,
    };
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    let root = tempfile::tempdir().unwrap();
    let session = "retained-2".to_owned();
    let mut loc = jsonl_location(root.path(), &session, 0);
    loc.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&compaction).unwrap());
    agent.restore_located(vec![compaction], vec![Some(loc)]);
    let msgs = agent.context_request();
    assert_eq!(msgs.len(), 3); // compaction summary + prompt + projection
    assert!(matches!(
        &msgs[1], Message::User { content, .. } if content == "current prompt"
    ));
    let Message::User { content, .. } = &msgs[2] else {
        panic!("expected the projected completion, got {:?}", msgs[2]);
    };
    assert!(content.contains("ref=eout1."), "{content:?}");
    assert!(!content.contains(&huge));
    let ref_start = content.find("ref=eout1.").unwrap() + "ref=".len();
    let ref_end = content[ref_start..].find(']').unwrap() + ref_start;
    let receipt = &content[ref_start..ref_end];
    assert_eq!(receipt, "eout1.0.r");
}

#[tokio::test]
async fn compaction_request_bounds_oversized_old_prompt() {
    // An oversized CURRENT prompt that sits before the cut (a long tool loop
    // follows it) is bounded on the compaction request too: the ordinary
    // field projection applies with its `read_output` receipt, so the
    // summary request can never carry an unbounded prompt.
    let requests = Arc::new(Mutex::new(Vec::new()));

    let model = ScriptedModel {
        replies: vec![AssistantMessage {
            content: Some("summary".into()),
            tool_calls: vec![],
            reasoning: None,
        }],
        requests: requests.clone(),
        delays: Default::default(),
    };
    let huge = format!(
        "{}{}{}",
        "h".repeat(PROJECTION_HEAD_BYTES),
        "OMITTED-MIDDLE",
        "t".repeat(PROJECTION_TAIL_BYTES)
    );
    let mut agent = Agent::new(Box::new(model), vec![]);
    let root = tempfile::tempdir().unwrap();
    let session = "proj-test".to_owned();
    let mut loc = jsonl_location(root.path(), &session, 0);
    let prompt = SessionEntry::Message {
        message: Message::User {
            content: huge.clone(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    };
    loc.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&prompt).unwrap());
    let mut history: Vec<SessionEntry> = vec![prompt];
    history.extend(tool_loop("call", 13).into_iter().map(Into::into));
    let mut locations: Vec<Option<EntryLocation>> = vec![Some(loc)];
    locations.extend(std::iter::repeat_n(None, history.len() - 1));
    let history_len = history.len();
    agent.restore_located(history, locations);

    agent.compact().await.unwrap();

    // The compaction request carries the BOUNDED prompt projection.
    let request = &requests.lock().unwrap()[0];
    assert_eq!(request.len(), history_len - RETAIN_TAIL + 1);
    let Message::User { content, .. } = &request[0] else {
        panic!("expected the prompt projection, got {:?}", request[0]);
    };
    assert!(content.starts_with(&"h".repeat(PROJECTION_HEAD_BYTES)));
    assert!(content.ends_with(&"t".repeat(PROJECTION_TAIL_BYTES)));
    assert!(
        content.contains("ref=eout1."),
        "the bounded prompt must carry a receipt: {content:?}"
    );
    assert!(!request.iter().any(|message| matches!(
        message,
        Message::User { content, .. } if content.contains("OMITTED-MIDDLE")
    )));
    assert!(matches!(
        request.last().unwrap(),
        Message::User { content, .. } if content.contains("Summarize the earlier conversation")
    ));
    // The retained tail is the plain recent tool activity: the old prompt is
    // not re-appended to it, and it carries no actual user.
    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        no_current_prompt,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    assert_eq!(retained.len(), RETAIN_TAIL);
    assert!(matches!(retained.first(), Some(Message::Assistant(_))));
    assert_eq!(*current_prompt_at, None);
    assert!(*no_current_prompt);
    assert!(!retained.iter().any(|message| matches!(
        message,
        Message::User { content, .. } if content.contains("OMITTED-MIDDLE")
    )));
}

#[tokio::test]
async fn context_request_retained_receipt_binds_the_full_retained_array() {
    // A message inside a compaction's retained tail is bounded with a
    // receipt whose FIELD is the whole persisted `compaction_retained`
    // array: `read_output` returns the full array (which contains the
    // message), and the receipt's total binds the array length — so the
    // read reconstructs exactly the persisted field.

    let huge = "q".repeat(PROJECTION_THRESHOLD + 10);
    let retained = vec![
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call("call-r", "bash", r#"{}"#)],
            reasoning: None,
        }),
        Message::Tool {
            call_id: "call-r".into(),
            name: "bash".into(),
            content: huge.clone(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        },
    ];
    let compaction = SessionEntry::Compaction {
        summary: "summary".into(),
        retained: retained.clone(),
        // Single-task tool window: no current prompt in the tail — the
        // explicit marker prevents the resume projection from falling back
        // to a user-shaped retained message.
        current_prompt_at: None,
        no_current_prompt: true,
    };
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    let root = tempfile::tempdir().unwrap();
    let session = "retained-test".to_owned();
    let mut loc = jsonl_location(root.path(), &session, 0);
    loc.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&compaction).unwrap());
    agent.restore_located(vec![compaction.clone()], vec![Some(loc)]);
    let msgs = agent.context_request();
    // Compaction summary user + retained assistant + retained tool.
    assert_eq!(msgs.len(), 3);
    let Message::Tool { content, .. } = &msgs[2] else {
        panic!("expected retained tool message, got {:?}", msgs[2]);
    };
    assert!(content.contains("ref=eout1."));
    assert!(!content.contains(&huge));
    let ref_start = content.find("ref=eout1.").unwrap() + "ref=".len();
    let ref_end = content[ref_start..].find(']').unwrap() + ref_start;
    let receipt = &content[ref_start..ref_end];
    assert_eq!(receipt, "eout1.0.r");
    // Reconstruct through a real JSONL persistence layer and resolve the
    // direct ref using the current session only.
    crate::session::Session::append_located(root.path(), &session, &[compaction]).unwrap();
    let store = crate::session_store::SessionStore::Jsonl;
    let bytes = store
        .read_field_direct(root.path(), &session, 0, FieldId::CompactionRetained)
        .await
        .unwrap();
    assert_eq!(bytes, serde_json::to_vec(&retained).unwrap());
}

// ── fork_prefix ──────────────────────────────────────────────────────

fn completed_turn(question: &str, answer: &str) -> Vec<SessionEntry> {
    vec![
        Message::User {
            content: question.into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some(answer.into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ]
}

fn forked_history() -> Vec<SessionEntry> {
    let mut entries = completed_turn("q1", "a1");
    entries.extend(completed_turn("q2", "a2"));
    entries.extend(completed_turn("q3", "a3"));
    entries
}

#[test]
fn fork_prefix_default_cuts_at_last_completed_turn_and_drops_tail() {
    let mut entries = forked_history();
    // Trailing non-turn entries (Notice, BackgroundCompletion, another
    // ForkedFrom) must be dropped by the default fork point.
    entries.push(SessionEntry::Notice {
        text: "[background task 1 completed]\nzzz".into(),
    });
    entries.push(SessionEntry::BackgroundCompletion {
        archived_only: false,
        id: 9,
        output: "output".into(),
        label: None,
        started_at_ms: None,
        duration_ms: None,
        exit_code: None,
        signal: None,
        status: None,
        kind: None,
        cancellation_source: None,
    });
    entries.push(SessionEntry::ForkedFrom {
        source: "other".into(),
        at: Some(1),
        event_time: None,
        seq: None,
    });

    let prefix = fork_prefix(&entries, None).unwrap();
    assert_eq!(prefix, forked_history());
    // The boundary entry is the last assistant answer with no tool calls.
    assert!(is_turn_boundary(prefix.last().unwrap()));
}

#[test]
fn fork_prefix_at_is_1_based_inclusive() {
    let entries = forked_history();
    let prefix = fork_prefix(&entries, Some(4)).unwrap();
    assert_eq!(prefix.len(), 4);
    assert_eq!(
        prefix,
        completed_turn("q1", "a1")
            .into_iter()
            .chain(completed_turn("q2", "a2"))
            .collect::<Vec<_>>()
    );
    // Forking at the very last entry keeps everything.
    assert_eq!(fork_prefix(&entries, Some(6)).unwrap(), entries);
}

#[test]
fn fork_prefix_rejects_mid_turn_at() {
    let mut entries = forked_history();
    // Insert an assistant message that still has a pending tool call
    // (the turn is not complete at this entry).
    entries.push(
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
    );
    let error = fork_prefix(&entries, Some(7)).unwrap_err();
    assert!(
        error.contains("not a turn boundary"),
        "mid-turn fork must be rejected, got {error:?}"
    );
    // Same entry is fine without an explicit at: the boundary search
    // stops at the previous completed turn.
    let prefix = fork_prefix(&entries, None).unwrap();
    assert_eq!(prefix.len(), 6);
}

#[test]
fn fork_prefix_rejects_out_of_range_at() {
    let entries = forked_history();
    let error = fork_prefix(&entries, Some(7)).unwrap_err();
    assert!(error.contains("out of range"), "{error}");
    let error = fork_prefix(&entries, Some(0)).unwrap_err();
    assert!(error.contains("out of range"), "0 is not 1-based: {error}");
}

#[test]
fn fork_prefix_rejects_empty_and_no_completed_turn() {
    assert_eq!(
        fork_prefix(&[], None).unwrap_err(),
        "no completed turn in session"
    );
    assert_eq!(
        fork_prefix(&[], Some(1)).unwrap_err(),
        "no completed turn in session"
    );
    // Only user messages: no assistant boundary anywhere.
    let no_turn = vec![
        Message::User {
            content: "q1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "q2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    assert_eq!(
        fork_prefix(&no_turn, None).unwrap_err(),
        "no completed turn in session"
    );
}

#[test]
fn fork_prefix_accepts_compaction_as_boundary() {
    let mut entries = forked_history();
    entries.push(SessionEntry::Compaction {
        summary: "summary".into(),
        retained: vec![],
        current_prompt_at: None,
        no_current_prompt: false,
    });
    let prefix = fork_prefix(&entries, None).unwrap();
    assert_eq!(prefix.len(), 7);
    assert!(matches!(
        prefix.last(),
        Some(SessionEntry::Compaction { .. })
    ));
    // Explicit at on the compaction works too.
    assert_eq!(fork_prefix(&entries, Some(7)).unwrap(), entries);
}

#[test]
fn fork_prefix_complete_accepts_a_completed_turn() {
    let entries = forked_history();
    assert_eq!(fork_prefix_complete(&entries, None).unwrap(), entries);
    // The explicit 1-based at on the last completed assistant also passes.
    assert_eq!(fork_prefix_complete(&entries, Some(6)).unwrap(), entries);
}

#[test]
fn fork_prefix_complete_accepts_a_clean_compaction_boundary() {
    let mut entries = completed_turn("q1", "a1");
    entries.push(SessionEntry::Compaction {
        summary: "summary".into(),
        retained: vec![
            Message::User {
                content: "q2".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("a2".into()),
                tool_calls: vec![],
                reasoning: None,
            }),
        ],
        current_prompt_at: None,
        no_current_prompt: false,
    });
    let prefix = fork_prefix_complete(&entries, None).unwrap();
    assert_eq!(prefix.len(), 3);
    assert!(matches!(
        prefix.last(),
        Some(SessionEntry::Compaction { .. })
    ));
}

#[test]
fn fork_prefix_complete_rejects_a_mid_turn_compaction_with_an_unanswered_tool_call() {
    let call = ToolCall {
        id: "call-mid-turn".into(),
        name: "bash".into(),
        arguments: "{}".into(),
    };
    let pending = Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: vec![call],
        reasoning: None,
    });
    let entries = vec![
        Message::User {
            content: "q1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        pending.clone().into(),
        SessionEntry::Compaction {
            summary: "mid-turn summary".into(),
            retained: vec![pending],
            current_prompt_at: None,
            no_current_prompt: true,
        },
    ];
    // The raw prefix cut still accepts the compaction ...
    let prefix = fork_prefix(&entries, None).unwrap();
    assert!(matches!(
        prefix.last(),
        Some(SessionEntry::Compaction { .. })
    ));
    // ... but repairing its projection would fabricate a synthetic result for
    // the unanswered call — the exact thing a fork must never inherit.
    let locations = vec![None; prefix.len()];
    let items = Agent::history_items(&prefix, &locations, None);
    let messages: Vec<Message> = items.iter().map(|item| item.message.clone()).collect();
    let repaired: Vec<Message> = repair_item_pairs(items)
        .into_iter()
        .map(|item| item.message)
        .collect();
    assert_ne!(repaired, messages, "repair must detect the dangling call");
    assert!(
        repaired.iter().any(|message| matches!(
            message,
            Message::Tool {
                content,
                synthetic: true,
                ..
            } if content == INTERRUPTED
        )),
        "the unguarded cut would fabricate an interrupted tool result"
    );
    // The validated cut rejects it instead of forking a fabricated result.
    let error = fork_prefix_complete(&entries, None).unwrap_err();
    assert!(
        error.contains("cannot fork mid-turn"),
        "mid-turn compaction must be rejected, got {error:?}"
    );
}

#[test]
fn fork_prefix_complete_accepts_a_superseded_synthetic_placeholder() {
    // A cancelled turn's placeholder, then the real result landed later:
    // repair drops the placeholder but introduces nothing new, so the
    // completed turn is still a valid fork boundary.
    let call = ToolCall {
        id: "call-raced".into(),
        name: "bash".into(),
        arguments: "{}".into(),
    };
    let entries = vec![
        Message::User {
            content: "q1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call.clone()],
            reasoning: None,
        })
        .into(),
        Message::Tool {
            call_id: call.id.clone(),
            name: call.name.clone(),
            content: INTERRUPTED.into(),
            images: vec![],
            is_error: true,
            synthetic: true,
            audios: Vec::new(),
        }
        .into(),
        Message::Tool {
            call_id: call.id,
            name: call.name,
            content: "real result".into(),
            images: vec![],
            is_error: false,
            synthetic: false,
            audios: Vec::new(),
        }
        .into(),
        Message::User {
            content: "q2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a2".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    assert_eq!(fork_prefix_complete(&entries, None).unwrap(), entries);
}

#[test]
fn fork_prefix_complete_rejects_a_dangling_call_before_a_later_answer() {
    // A cut that is not the direct end of the batch: the next assistant
    // would force repair to fabricate the missing result, so it is rejected
    // even though the LAST message has no tool calls.
    let entries = vec![
        Message::User {
            content: "q1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-dangling".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
            reasoning: None,
        })
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a1".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    let error = fork_prefix_complete(&entries, Some(3)).unwrap_err();
    assert!(error.contains("cannot fork mid-turn"), "{error}");
}

#[test]
fn fork_prefix_complete_rejects_an_unpaired_trailing_tool_call() {
    // A prefix that ends directly on a tool-call assistant is mid-turn even
    // when an earlier completed turn exists; the default cut must not pick
    // that assistant as its boundary (it never does) and the explicit cut
    // refuses it.
    let mut entries = completed_turn("q1", "a1");
    entries.push(
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-open".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
            reasoning: None,
        })
        .into(),
    );
    // The uncut history keeps the in-flight turn out of the prefix.
    assert_eq!(fork_prefix_complete(&entries, None).unwrap().len(), 2);
    assert!(fork_prefix_complete(&entries, Some(3)).is_err());
}

#[test]
fn forked_from_marker_serde_roundtrip_and_context_skip() {
    // Serialization: provenance None fields are skipped, at/source kept.
    let marker = SessionEntry::ForkedFrom {
        source: "src-123".into(),
        at: Some(4),
        event_time: Some(1_700_000_000_000_000),
        seq: Some(3),
    };
    let json = serde_json::to_string(&marker).unwrap();
    assert!(json.contains(r#""type":"forked_from""#), "{json}");
    assert!(json.contains(r#""source":"src-123""#), "{json}");
    assert!(json.contains(r#""at":4"#), "{json}");
    assert!(json.contains(r#""event_time":1700000000000000"#), "{json}");
    assert!(json.contains(r#""seq":3"#), "{json}");
    assert_eq!(serde_json::from_str::<SessionEntry>(&json).unwrap(), marker);
    let marker_none = SessionEntry::ForkedFrom {
        source: "src-123".into(),
        at: Some(4),
        event_time: None,
        seq: None,
    };
    let json_none = serde_json::to_string(&marker_none).unwrap();
    assert!(!json_none.contains("event_time"), "{json_none}");
    assert!(!json_none.contains("seq"), "{json_none}");
    assert_eq!(
        serde_json::from_str::<SessionEntry>(&json_none).unwrap(),
        marker_none
    );

    // A NEW-generation marker omits `at` entirely (pinned by owner+key) and
    // round-trips; a legacy row that still carries `at` keeps decoding.
    let pinned = SessionEntry::ForkedFrom {
        source: "src-123".into(),
        at: None,
        event_time: Some(1_700_000_000_000_000),
        seq: Some(3),
    };
    let json_pinned = serde_json::to_string(&pinned).unwrap();
    assert!(!json_pinned.contains(r#""at""#), "{json_pinned}");
    assert!(json_pinned.contains(r#""seq":3"#), "{json_pinned}");
    assert_eq!(
        serde_json::from_str::<SessionEntry>(&json_pinned).unwrap(),
        pinned
    );
    let legacy_row: SessionEntry =
        serde_json::from_str(r#"{"type":"forked_from","source":"old","at":7,"seq":6}"#).unwrap();
    assert!(matches!(
        legacy_row,
        SessionEntry::ForkedFrom {
            at: Some(7),
            seq: Some(6),
            ..
        }
    ));

    // context(): the marker must never reach the model wire.
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![
        marker_none.clone(),
        Message::User {
            content: "q1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a1".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ]);
    let msgs = agent.context();
    assert_eq!(msgs.len(), 2, "forked_from must not appear in context");
    assert!(matches!(
        &msgs[0],
        Message::User { content, .. } if content == "q1"
    ));
    assert!(!format!("{msgs:?}").contains("src-123"));
}

#[test]
fn user_images_serde_round_trips_and_old_sessions_load_without_images() {
    // New shape: images field round-trips.
    let message = Message::User {
        content: "look".into(),
        images: vec![ImagePart {
            hash: "abc123".into(),
            mime: "image/png".into(),
        }],
        audios: Vec::new(),
        videos: Vec::new(),
    };
    let json = serde_json::to_string(&message).unwrap();
    let back: Message = serde_json::from_str(&json).unwrap();
    assert_eq!(back, message);

    // Old sessions (no `images` key) deserialize with an empty list.
    let legacy: Message = serde_json::from_str(r#"{"User":{"content":"old"}}"#).unwrap();
    assert_eq!(
        legacy,
        Message::User {
            content: "old".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
    );
    // And serialize back without the images key when empty.
    let legacy_json = serde_json::to_string(&legacy).unwrap();
    assert!(!legacy_json.contains("images"));
}

#[test]
fn tool_images_serde_round_trips_and_old_sessions_load_without_images() {
    // New shape: the images field round-trips on Tool messages.
    let message = Message::Tool {
        call_id: "call-1".into(),
        name: "read_image".into(),
        content: "[image read: a.png] (hash abc123, image/png, 4 bytes)".into(),
        images: vec![ImagePart {
            hash: "abc123".into(),
            mime: "image/png".into(),
        }],
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    };
    let json = serde_json::to_string(&message).unwrap();
    let back: Message = serde_json::from_str(&json).unwrap();
    assert_eq!(back, message);

    // Old sessions (no `images` key on Tool messages) deserialize with an
    // empty list.
    let legacy: Message = serde_json::from_str(
        r#"{"Tool":{"call_id":"call-1","name":"bash","content":"ok","is_error":false}}"#,
    )
    .unwrap();
    assert_eq!(
        legacy,
        Message::Tool {
            call_id: "call-1".into(),
            name: "bash".into(),
            content: "ok".into(),
            images: vec![],
            is_error: false,
            synthetic: false,
            audios: Vec::new(),
        }
    );
    // And serialize back without the images key when empty.
    let legacy_json = serde_json::to_string(&legacy).unwrap();
    assert!(!legacy_json.contains("images"));
}

#[test]
fn tool_marker_like_text_is_plain_content_no_parsing() {
    // The IMAGE_MARKER machinery is deleted: a tool result that happens to
    // contain marker-like text is ordinary content with no image parts, and
    // round-trips through serde unchanged.
    let message = Message::Tool {
        call_id: "call-1".into(),
        name: "bash".into(),
        content: "__EA_IMAGE__deadbeef,image/png__EA_IMAGE_END__plain".into(),
        images: vec![],
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    };
    let json = serde_json::to_string(&message).unwrap();
    let back: Message = serde_json::from_str(&json).unwrap();
    assert_eq!(back, message);
    assert!(matches!(
        back,
        Message::Tool { images, .. } if images.is_empty()
    ));
    assert!(json.contains("__EA_IMAGE__"));
    assert!(!json.contains("\"images\""));
}

struct ImageTool {
    workspace: tempfile::TempDir,
}

#[async_trait]
impl Tool for ImageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_image".into(),
            description: "read an image".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        let store = self.workspace.path().join("store");
        let bytes = b"fake-png-bytes";
        let hash = store_image_bytes(&store, bytes).unwrap();
        Ok(ToolOutput {
            content: format!(
                "[image read: pics/cat.png] (hash {hash}, image/png, {} bytes)",
                bytes.len()
            ),
            images: vec![ImagePart {
                hash,
                mime: "image/png".into(),
            }],
            background_started: false,
            audios: Vec::new(),
        })
    }
}

struct ImageRoundModel {
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
    calls: usize,
    vision: bool,
}

#[async_trait]
impl Model for ImageRoundModel {
    fn supports_vision(&self) -> bool {
        self.vision
    }

    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.requests.lock().unwrap().push(messages.to_vec());
        self.calls += 1;
        if self.calls == 1 {
            return Ok((
                AssistantMessage {
                    content: None,
                    tool_calls: vec![call("call-img", "read_image", r#"{"path":"pics/cat.png"}"#)],
                    reasoning: None,
                },
                None,
            ));
        }
        Ok((
            AssistantMessage {
                content: Some("final".into()),
                tool_calls: vec![],
                reasoning: None,
            },
            None,
        ))
    }
}

#[tokio::test]
async fn run_loop_commits_image_bearing_tool_without_synthetic_user() {
    let temp = tempfile::tempdir().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ImageRoundModel {
            requests: requests.clone(),
            calls: 0,
            vision: true,
        }),
        vec![Box::new(ImageTool { workspace: temp })],
    );
    let captured = events.clone();
    agent.set_event_handler(Box::new(move |event| captured.lock().unwrap().push(event)));
    let answer = agent.run("describe".into()).await.unwrap();
    assert_eq!(answer, "final");
    let history = agent.history();
    // One canonical image-bearing Tool entry: text summary + image refs,
    // no marker, no synthetic User message.
    let tool = history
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
    assert!(tool.0.starts_with("[image read: pics/cat.png]"));
    assert!(!tool.0.contains("__EA_IMAGE__"));
    assert!(!tool.0.contains("fake-png"));
    assert_eq!(tool.1.len(), 1);
    assert_eq!(tool.1[0].mime, "image/png");
    assert!(events.lock().unwrap().iter().any(|event| matches!(
        event,
        AgentEvent::ToolResult { images, is_error: false, .. } if images == &tool.1
    )));
    assert!(!history.iter().any(|entry| match entry {
        SessionEntry::Message {
            message: Message::User { content, .. },
        } => content.starts_with("[image attached:"),
        _ => false,
    }));
    // The second round's context carries the image on the Tool message.
    let calls = requests.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let second = &calls[1];
    assert!(second.iter().any(|message| matches!(
        message,
        Message::Tool { images, .. } if !images.is_empty()
    )));
    assert!(!second.iter().any(|message| matches!(
        message,
        Message::User { content, .. } if content.starts_with("[image attached:")
    )));
}

#[tokio::test]
async fn run_loop_keeps_tool_images_in_history_but_strips_requests_on_non_vision() {
    let temp = tempfile::tempdir().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ImageRoundModel {
            requests: requests.clone(),
            calls: 0,
            vision: false,
        }),
        vec![Box::new(ImageTool { workspace: temp })],
    );
    let answer = agent.run("describe".into()).await.unwrap();
    assert_eq!(answer, "final");
    let history = agent.history();
    // Canonical history keeps the image-bearing Tool entry untouched (no
    // "已跳过附加" annotation in history — that only appears on the request
    // copy), so switching back to a vision model restores the image.
    let tool = history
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
    assert!(tool.0.starts_with("[image read: pics/cat.png]"));
    assert!(!tool.0.contains("已跳过附加"));
    assert_eq!(tool.1.len(), 1);
    assert!(!history.iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { images, .. }
        } if !images.is_empty()
    )));
    // The non-vision request was stripped and text-degraded (no images
    // anywhere, and the Tool content carries the skip note on the wire).
    let calls = requests.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let second = &calls[1];
    assert!(
        second
            .iter()
            .all(|message| !matches!(message, Message::User { images, .. } if !images.is_empty()))
    );
    assert!(
        second
            .iter()
            .all(|message| !matches!(message, Message::Tool { images, .. } if !images.is_empty()))
    );
    assert!(second.iter().any(|message| matches!(
        message,
        Message::Tool { content, .. } if content.contains("已跳过附加")
    )));
}

/// `ScriptedModel` that reports vision support (compact/round requests keep
/// image parts — no stripping).
struct VisionScriptedModel(ScriptedModel);

#[async_trait]
impl Model for VisionScriptedModel {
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

/// Vision-capable scripted model that reports the ordered images the wire
/// actually encoded (as the real Chat/Responses adapters record them). Tests
/// use it to prove the Agent ignores request-copy images the wire skipped.
struct WireImageScriptedModel {
    inner: ScriptedModel,
    wire_images: Vec<ImagePart>,
}

#[async_trait]
impl Model for WireImageScriptedModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.inner.complete(messages, tools, on_delta).await
    }

    fn supports_vision(&self) -> bool {
        true
    }

    fn wire_request_images(&self, _: &[Message]) -> Vec<ImagePart> {
        self.wire_images.clone()
    }
}

/// Records the ordered image slice of every invocation and returns one image
/// on the FIRST invocation (like `read_image`), so tests can prove the slice
/// is fixed for a whole sibling batch and refreshes only on the next round.
struct ImageSliceTool {
    seen: Arc<Mutex<Vec<Vec<ImagePart>>>>,
    produced: ImagePart,
}

#[async_trait]
impl Tool for ImageSliceTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "snap".into(),
            description: "records the request image slice".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("snap must be executed with the request image slice".into())
    }

    async fn execute_with_images(
        &self,
        _: Value,
        images: &[ImagePart],
    ) -> Result<ToolOutput, String> {
        let mut seen = self.seen.lock().unwrap();
        let first = seen.is_empty();
        seen.push(images.to_vec());
        drop(seen);
        Ok(ToolOutput {
            content: "snapshot".into(),
            images: if first {
                vec![self.produced.clone()]
            } else {
                vec![]
            },
            background_started: false,
            audios: Vec::new(),
        })
    }
}

#[tokio::test]
async fn image_snapshot_is_fixed_for_siblings_then_refreshes_next_round() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let current = ImagePart {
        hash: "aaaa".into(),
        mime: "image/png".into(),
    };
    let produced = ImagePart {
        hash: "bbbb".into(),
        mime: "image/png".into(),
    };
    let mut agent = Agent::new(
        Box::new(VisionScriptedModel(ScriptedModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![call("c1", "snap", "{}"), call("c2", "snap", "{}")],
                    reasoning: None,
                },
                AssistantMessage {
                    content: None,
                    tool_calls: vec![call("c3", "snap", "{}")],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        })),
        vec![Box::new(ImageSliceTool {
            seen: seen.clone(),
            produced: produced.clone(),
        })],
    );
    agent.restore_history(vec![
        Message::User {
            content: "look".into(),
            images: vec![current.clone()],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    let answer = agent.run("go".into()).await.unwrap();
    assert_eq!(answer, "done");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0], vec![current.clone()]);
    // Sibling 2 runs after sibling 1 already produced an image: the fixed
    // request slice must not grow mid-batch.
    assert_eq!(seen[1], vec![current.clone()]);
    // The next round's request carries the committed Tool image, in message
    // order (user attachment first).
    assert_eq!(seen[2], vec![current, produced]);
}

#[tokio::test]
async fn image_snapshot_is_empty_for_non_vision_requests() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let current = ImagePart {
        hash: "aaaa".into(),
        mime: "image/png".into(),
    };
    let produced = ImagePart {
        hash: "bbbb".into(),
        mime: "image/png".into(),
    };
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![call("c1", "snap", "{}"), call("c2", "snap", "{}")],
                    reasoning: None,
                },
                AssistantMessage {
                    content: None,
                    tool_calls: vec![call("c3", "snap", "{}")],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![Box::new(ImageSliceTool {
            seen: seen.clone(),
            produced: produced.clone(),
        })],
    );
    agent.restore_history(vec![
        Message::User {
            content: "look".into(),
            images: vec![current.clone()],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    let answer = agent.run("go".into()).await.unwrap();
    assert_eq!(answer, "done");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        // Every request copy was stripped, so no tool ever receives an image
        // reference — including the next round's already-committed Tool image.
        assert!(seen.iter().all(Vec::is_empty), "{seen:?}");
    }
    let calls = requests.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().flatten().all(|message| match message {
        Message::User { images, .. } | Message::Tool { images, .. } => images.is_empty(),
        _ => true,
    }));
    // History keeps the image references: stripping is request-only.
    assert!(agent.history().iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool { images, .. }
        } if images.len() == 1 && images[0] == produced
    )));
    assert!(agent.history().iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { images, .. }
        } if images.len() == 1 && images[0] == current
    )));
}

#[tokio::test]
async fn image_snapshot_excludes_rejected_images() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let keep = ImagePart {
        hash: "beef".into(),
        mime: "image/png".into(),
    };
    let rejected = ImagePart {
        hash: "cafe".into(),
        mime: "image/webp".into(),
    };
    let mut agent = Agent::new(
        Box::new(VisionScriptedModel(ScriptedModel {
            replies: vec![AssistantMessage {
                content: None,
                tool_calls: vec![call("c1", "snap", "{}")],
                reasoning: None,
            }],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        })),
        vec![Box::new(ImageSliceTool {
            seen: seen.clone(),
            produced: ImagePart {
                hash: "bbbb".into(),
                mime: "image/png".into(),
            },
        })],
    );
    agent.restore_history(vec![
        Message::User {
            content: "keep this".into(),
            images: vec![keep.clone()],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "drop this".into(),
            images: vec![rejected.clone()],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    let rejection = image_rejection_for("invalid image payload");
    agent.omit_images(rejection.hashes.iter().cloned());
    agent
        .complete_round_omitting(&[], Some(&rejection))
        .await
        .unwrap();
    agent.execute_tool(&call("c1", "snap", "{}")).await.unwrap();
    // The snapshot is taken after `omit_rejected_images`: the live-rejected
    // hash never reaches a tool, while the other attachment stays.
    assert_eq!(seen.lock().unwrap().as_slice(), [vec![keep]]);
}

#[tokio::test]
async fn image_snapshot_uses_wire_encoded_images_not_request_copy() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let a = ImagePart {
        hash: "aaaa".into(),
        mime: "image/png".into(),
    };
    let b = ImagePart {
        hash: "bbbb".into(),
        mime: "image/png".into(),
    };
    let c = ImagePart {
        hash: "cccc".into(),
        mime: "image/png".into(),
    };
    let mut agent = Agent::new(
        Box::new(WireImageScriptedModel {
            inner: ScriptedModel {
                replies: vec![
                    AssistantMessage {
                        content: None,
                        tool_calls: vec![call("c1", "snap", "{}"), call("c2", "snap", "{}")],
                        reasoning: None,
                    },
                    AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    },
                ],
                requests: Arc::new(Mutex::new(Vec::new())),
                delays: Default::default(),
            },
            // The request copy still holds A B C; the real wire skipped B
            // (missing store file) and encoded only A C.
            wire_images: vec![a.clone(), c.clone()],
        }),
        vec![Box::new(ImageSliceTool {
            seen: seen.clone(),
            produced: ImagePart {
                hash: "dddd".into(),
                mime: "image/png".into(),
            },
        })],
    );
    agent.restore_history(vec![
        Message::User {
            content: "look".into(),
            images: vec![a.clone(), b.clone(), c.clone()],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    let answer = agent.run("go".into()).await.unwrap();
    assert_eq!(answer, "done");
    let seen = seen.lock().unwrap();
    // Both siblings of the batch see exactly the wire-encoded list; the
    // image produced by the first call is not added mid-batch.
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], vec![a.clone(), c.clone()]);
    assert_eq!(seen[1], vec![a.clone(), c.clone()]);
    // 1 is the LAST wire image, so 2 is A — never the skipped middle B.
    assert_eq!(seen[0][seen[0].len() - 2], a);
    drop(seen);
    // The canonical history is untouched: B is still there for a later
    // request (where a restored store file may legitimately encode it).
    assert!(agent.history().iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { images, .. }
        } if images.as_slice() == [a.clone(), b.clone(), c.clone()]
    )));
}

/// Scripted model that simulates the wire vision gate: when `vision` is
/// false, any request carrying a `Message::User` image fails — exactly like
/// `ensure_vision_supported`. Proves a poisoned history would surface as a
/// failed call, so tests can assert recovery.
struct GateSimModel {
    replies: Vec<AssistantMessage>,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
    vision: bool,
}

#[async_trait]
impl Model for GateSimModel {
    fn supports_vision(&self) -> bool {
        self.vision
    }

    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.requests.lock().unwrap().push(messages.to_vec());
        if !self.vision
            && messages
                .iter()
                .any(|m| matches!(m, Message::User { images, .. } if !images.is_empty()))
        {
            anyhow::bail!("model does not support image input");
        }
        Ok((self.replies.remove(0), None))
    }
}

/// Scripted model that returns a scripted `Usage` per call (in lockstep
/// with the scripted replies) so the compaction's usage accounting can be
/// asserted.
struct UsageScriptedModel {
    replies: Vec<AssistantMessage>,
    usages: Vec<Usage>,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
}

#[async_trait]
impl Model for UsageScriptedModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.requests.lock().unwrap().push(messages.to_vec());
        let usage = if self.usages.is_empty() {
            None
        } else {
            Some(self.usages.remove(0))
        };
        Ok((self.replies.remove(0), usage))
    }
}

#[tokio::test]
async fn non_vision_round_recovers_legacy_image_history() {
    // Legacy poisoned session: history carries an old image-bearing User
    // message and nothing else — split==0, so compaction cannot run. The
    // send-time cleanup in complete_round must still let the next round
    // succeed on a non-vision model (which simulates the wire gate by
    // erroring on image-bearing requests), while history keeps the image.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(GateSimModel {
            replies: vec![AssistantMessage {
                content: Some("ok".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            vision: false,
        }),
        vec![],
    );
    agent.restore_history(vec![
        Message::User {
            content: "old image".into(),
            images: vec![ImagePart {
                hash: "deadbeef".into(),
                mime: "image/png".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    // Compaction refuses (nothing to compact)…
    assert!(
        agent
            .compact()
            .await
            .unwrap_err()
            .to_string()
            .contains("nothing to compact")
    );
    // …but a normal round succeeds: the request is stripped at send time.
    let answer = agent.run("look".into()).await.unwrap();
    assert_eq!(answer, "ok");
    let calls = requests.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].iter().all(|message| !matches!(
        message,
        Message::User { images, .. } if !images.is_empty()
    )));
    // History still holds the image — never permanently deleted.
    assert!(agent.history().iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { images, .. }
        } if !images.is_empty()
    )));
}

#[tokio::test]
async fn non_vision_compaction_strips_request_but_keeps_retained_images() {
    // Non-vision compaction: the summary request must be stripped (the wire
    // gate would otherwise reject it), but the persisted retained tail keeps
    // its images so a later vision model regains them.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(GateSimModel {
            replies: vec![AssistantMessage {
                content: Some("The user shared an image about an older topic; the assistant responded early in the conversation, and the work now continues with a fresh image request.".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            vision: false,
        }),
        vec![],
    );
    let mut history = vec![
        Message::User {
            content: "old with image".into(),
            images: vec![ImagePart {
                hash: "beef".into(),
                mime: "image/png".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("early answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
    ];
    history.extend(filler_turns(10));
    history.push(Message::User {
        content: "current with image".into(),
        images: vec![ImagePart {
            hash: "cafe".into(),
            mime: "image/jpeg".into(),
        }],
        audios: Vec::new(),
        videos: Vec::new(),
    });
    agent.restore_history(history.into_iter().map(Into::into).collect());
    assert_eq!(
        agent.compact().await.unwrap(),
        "The user shared an image about an older topic; the assistant responded early in the conversation, and the work now continues with a fresh image request."
    );
    // The compaction request carried no images (the gate would have failed).
    let calls = requests.lock().unwrap();
    assert!(calls[0].iter().all(|message| !matches!(
        message,
        Message::User { images, .. } if !images.is_empty()
    )));
    // The retained tail kept its image reference.
    let compaction = agent
        .history()
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Compaction { retained, .. } => Some(retained),
            _ => None,
        })
        .expect("compaction entry");
    assert!(compaction.iter().any(|message| matches!(
        message,
        Message::User { content, images , ..} if content == "current with image" && !images.is_empty()
    )));
}

#[tokio::test]
async fn vision_compaction_keeps_images_in_request_and_retained_tail() {
    // Vision compaction is lossless both ways: the summary request keeps the
    // image parts, and the retained tail keeps the latest User's image.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(VisionScriptedModel(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("The user shared an image about an older topic; the assistant responded early in the conversation, and the work now continues with a fresh image request.".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        })),
        vec![],
    );
    let mut history = vec![
        Message::User {
            content: "old with image".into(),
            images: vec![ImagePart {
                hash: "beef".into(),
                mime: "image/png".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("early answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
    ];
    history.extend(filler_turns(10));
    history.push(Message::User {
        content: "current with image".into(),
        images: vec![ImagePart {
            hash: "cafe".into(),
            mime: "image/jpeg".into(),
        }],
        audios: Vec::new(),
        videos: Vec::new(),
    });
    agent.restore_history(history.into_iter().map(Into::into).collect());
    assert_eq!(
        agent.compact().await.unwrap(),
        "The user shared an image about an older topic; the assistant responded early in the conversation, and the work now continues with a fresh image request."
    );
    // The vision compaction request kept the image in the compacted prefix.
    let calls = requests.lock().unwrap();
    assert!(calls[0].iter().any(|message| matches!(
        message,
        Message::User { content, images , ..} if content == "old with image" && !images.is_empty()
    )));
    // The retained tail kept the latest User's image reference.
    let compaction = agent
        .history()
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Compaction { retained, .. } => Some(retained),
            _ => None,
        })
        .expect("compaction entry");
    assert!(compaction.iter().any(|message| matches!(
        message,
        Message::User { content, images , ..} if content == "current with image" && !images.is_empty()
    )));
}

#[tokio::test]
async fn compaction_rejects_summary_with_tool_calls() {
    // A compaction response that carries tool calls is a hard failure (not
    // a gate heuristic): the summary must be plain text, so the compaction
    // bails immediately.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("the summary".into()),
                tool_calls: vec![call("call-1", "bash", r#"{"cmd":"x"}"#)],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    let mut history = filler_turns(10);
    history.extend([
        Message::User {
            content: "old question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("old answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
        Message::User {
            content: "current question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ]);
    agent.restore_history(history.into_iter().map(Into::into).collect());
    let error = agent.compact().await.unwrap_err().to_string();
    assert!(
        error.contains("compaction response contains tool calls"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn compaction_rejects_empty_summary() {
    // A compaction response with no content (or content that trims to
    // empty) is a hard failure, not a gate heuristic: there is nothing to
    // persist.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: None,
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    let mut history = filler_turns(10);
    history.extend([
        Message::User {
            content: "old question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("old answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
        Message::User {
            content: "current question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ]);
    agent.restore_history(history.into_iter().map(Into::into).collect());
    let error = agent.compact().await.unwrap_err().to_string();
    assert!(
        error.contains("compaction produced empty summary"),
        "unexpected error: {error}"
    );
}

/// Text of any message variant (test helper for the fork compaction cases).
fn message_text(message: &Message) -> String {
    match message {
        Message::System { content } | Message::User { content, .. } => content.clone(),
        Message::Assistant(assistant) => assistant.content.clone().unwrap_or_default(),
        Message::Tool { content, .. } => content.clone(),
    }
}

/// A zero-copy fork child inherits its leading history from the source
/// session. Those messages may be SUMMARIZED — the compaction request is
/// derived at read time and persists nothing but its summary — but they must
/// never be copied into the child's own `Compaction.retained` snapshot. A
/// retained tail that would reach into the inherited region is therefore
/// clamped up to the inherited boundary: a fresh fork (far fewer own messages
/// than `RETAIN_TAIL`) compacts instead of failing closed.
#[tokio::test]
async fn compaction_of_a_zero_copy_fork_clamps_the_tail_to_the_inherited_boundary() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("fork summary".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    let mut history = completed_turn("inherited q0", "inherited a0");
    history.extend(completed_turn("inherited q1", "inherited a1"));
    history.push(SessionEntry::ForkedFrom {
        source: "source-session".into(),
        at: Some(4),
        event_time: None,
        seq: Some(3),
    });
    history.extend(completed_turn("own q", "own a"));
    agent.restore_history(history);
    agent.set_inherited_prefix(4);
    // context = [iq0, ia0, iq1, ia1, own q, own a] → keep 3 → the nominal cut
    // opens on the inherited `ia1`, which is clamped up to the own `own a`.
    assert_eq!(agent.compact().await.unwrap(), "fork summary");
    let SessionEntry::Compaction {
        summary,
        retained,
        current_prompt_at,
        no_current_prompt,
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    assert_eq!(summary, "fork summary");
    assert_eq!(
        retained,
        &vec![Message::Assistant(AssistantMessage {
            content: Some("own a".into()),
            tool_calls: vec![],
            reasoning: None,
        })],
        "only this session's own messages may be retained"
    );
    assert!(
        !retained
            .iter()
            .any(|message| message_text(message).contains("inherited")),
        "an inherited message reached `retained`: {retained:?}"
    );
    // The clamped tail holds no actual user at all → explicit "no prompt".
    assert_eq!(*current_prompt_at, None);
    assert!(*no_current_prompt);
    // The inherited prefix is summarized instead of retained.
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let sent: Vec<String> = requests[0].iter().map(message_text).collect();
    for expected in [
        "inherited q0",
        "inherited a0",
        "inherited q1",
        "inherited a1",
    ] {
        assert!(
            sent.iter().any(|text| text == expected),
            "the request must carry the inherited context ({expected} missing): {sent:?}"
        );
    }
    assert!(sent.iter().any(|text| text == "own q"), "{sent:?}");
    assert!(
        !sent.iter().any(|text| text == "own a"),
        "the retained tail must not be summarized: {sent:?}"
    );
    assert!(matches!(
        requests[0].last().unwrap(),
        Message::User { content, .. } if content.contains("Summarize the earlier conversation")
    ));
}

/// The clamp boundary compares `split` (an `items` index, which starts with
/// the context prefix / goal system messages) against the inherited region's
/// HISTORY offset. With a prefix system message the inherited region starts one
/// item later than the raw inherited count, so a bound that ignored it would
/// clamp too late and let the last inherited message into `retained`.
#[tokio::test]
async fn compaction_clamp_counts_the_non_history_prefix_messages() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("fork summary".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.set_context_prefix("SYSTEM PREAMBLE".into());
    let mut history = completed_turn("inherited q0", "inherited a0");
    history.extend(completed_turn("inherited q1", "inherited a1"));
    history.push(SessionEntry::ForkedFrom {
        source: "source-session".into(),
        at: Some(4),
        event_time: None,
        seq: Some(3),
    });
    history.push(
        Message::Assistant(AssistantMessage {
            content: Some("own a0".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    );
    history.push(
        Message::User {
            content: "own q".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    );
    history.push(
        Message::Assistant(AssistantMessage {
            content: Some("own a1".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    );
    agent.restore_history(history);
    agent.set_inherited_prefix(4);
    // items = [system, iq0, ia0, iq1, ia1, own a0, own q, own a1] → keep 4 →
    // the nominal split lands on the inherited `ia1`. The raw inherited count
    // (4) would accept that split; the correct bound is 1 system message + 4 =
    // 5, so the tail is clamped up to the own `own a0`.
    assert_eq!(agent.compact().await.unwrap(), "fork summary");
    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    assert_eq!(
        retained,
        &vec![
            Message::Assistant(AssistantMessage {
                content: Some("own a0".into()),
                tool_calls: vec![],
                reasoning: None,
            }),
            Message::User {
                content: "own q".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("own a1".into()),
                tool_calls: vec![],
                reasoning: None,
            }),
        ],
        "the tail must open on this session's own first Assistant"
    );
    assert!(
        !retained
            .iter()
            .any(|message| message_text(message).contains("inherited")),
        "an inherited message reached `retained`: {retained:?}"
    );
    // Provenance is indexed inside the clamped tail: `own q` is retained[1].
    assert_eq!(*current_prompt_at, Some(1));
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        1,
        "the clamp must not skip the provider call"
    );
    let sent: Vec<String> = requests[0].iter().map(message_text).collect();
    assert!(
        sent.iter().any(|text| text == "SYSTEM PREAMBLE"),
        "{sent:?}"
    );
    assert!(sent.iter().any(|text| text == "inherited a1"), "{sent:?}");
    assert!(!sent.iter().any(|text| text == "own a0"), "{sent:?}");
}

/// `repair_item_pairs` can DROP an orphan tool result from this session's own
/// region, which shrinks the repaired item list. Deriving the leading-system
/// offset as `items.len() - history_items(..).len()` then undercounts it by
/// one and shifts the inherited boundary left, letting the last inherited
/// message into `retained`. The offset must be counted directly.
#[tokio::test]
async fn compaction_clamp_is_not_shifted_by_a_dropped_own_tool_result() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("fork summary".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.set_context_prefix("SYSTEM PREAMBLE".into());
    let mut history = completed_turn("inherited q0", "inherited a0");
    history.extend(completed_turn("inherited q1", "inherited a1"));
    history.push(SessionEntry::ForkedFrom {
        source: "source-session".into(),
        at: Some(4),
        event_time: None,
        seq: Some(3),
    });
    // This session's own region opens with an ORPHAN tool result: no assistant
    // ever declared `own-orphan`, so `repair_item_pairs` drops it.
    history.push(
        Message::Tool {
            call_id: "own-orphan".into(),
            name: "bash".into(),
            content: "orphan".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        }
        .into(),
    );
    for content in ["own q0", "own q1"] {
        history.push(
            Message::User {
                content: content.into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }
            .into(),
        );
    }
    history.push(
        Message::Assistant(AssistantMessage {
            content: Some("own a1".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    );
    agent.restore_history(history);
    agent.set_inherited_prefix(4);
    // Repaired items = [system, iq0, ia0, iq1, ia1, own q0, own q1, own a1] →
    // keep 4 → the nominal split lands on the inherited `ia1`. The correct
    // bound is 1 system message + 4 = 5, so the tail is clamped up to this
    // session's own `own a1`.
    assert_eq!(agent.compact().await.unwrap(), "fork summary");
    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        no_current_prompt,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    assert_eq!(
        retained,
        &vec![Message::Assistant(AssistantMessage {
            content: Some("own a1".into()),
            tool_calls: vec![],
            reasoning: None,
        })],
        "an inherited message reached `retained`: {retained:?}"
    );
    assert!(
        !retained
            .iter()
            .any(|message| message_text(message).contains("inherited")),
        "an inherited message reached `retained`: {retained:?}"
    );
    assert_eq!(*current_prompt_at, None);
    assert!(*no_current_prompt);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let sent: Vec<String> = requests[0].iter().map(message_text).collect();
    assert!(sent.iter().any(|text| text == "inherited a1"), "{sent:?}");
    assert!(!sent.iter().any(|text| text == "own a1"), "{sent:?}");
}

/// A fresh zero-copy fork can hold own messages but no own Assistant yet (its
/// prompt, or pending tool results, with the answer still in flight). The
/// clamp then keeps an EMPTY retained tail: the whole context — inherited
/// prefix and own prompt — is summarized, `retained` is empty, and the
/// provenance is the explicit `no_current_prompt` marker.
#[tokio::test]
async fn compaction_of_a_fresh_fork_keeps_an_empty_retained_tail() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("fork summary".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    let mut history = completed_turn("inherited q0", "inherited a0");
    history.extend(completed_turn("inherited q1", "inherited a1"));
    history.push(SessionEntry::ForkedFrom {
        source: "source-session".into(),
        at: Some(4),
        event_time: None,
        seq: Some(3),
    });
    history.push(
        Message::User {
            content: "own q".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    );
    agent.restore_history(history);
    agent.set_inherited_prefix(4);
    // context = [iq0, ia0, iq1, ia1, own q] → keep 2 → the nominal split opens
    // on the inherited `ia1`; there is no own Assistant at all, so the tail is
    // empty and the request carries the whole context.
    assert_eq!(agent.compact().await.unwrap(), "fork summary");
    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        no_current_prompt,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    assert!(retained.is_empty(), "expected an empty tail: {retained:?}");
    assert_eq!(*current_prompt_at, None);
    assert!(*no_current_prompt);
    let context = agent.context();
    assert_eq!(context.len(), 1, "only the summary survives: {context:?}");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let sent: Vec<String> = requests[0].iter().map(message_text).collect();
    for expected in ["inherited q0", "inherited a1", "own q"] {
        assert!(
            sent.iter().any(|text| text == expected),
            "the request must carry {expected}: {sent:?}"
        );
    }
}

/// The clamp never manufactures something to summarize: a context with no
/// Assistant to anchor the tail on still fails closed with "nothing to
/// compact", fork or not, before any provider call.
#[tokio::test]
async fn compaction_of_a_fork_without_any_assistant_still_fails_closed() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    let mut history: Vec<SessionEntry> = vec![
        Message::User {
            content: "inherited q0".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    history.push(SessionEntry::ForkedFrom {
        source: "source-session".into(),
        at: Some(1),
        event_time: None,
        seq: Some(0),
    });
    history.push(
        Message::User {
            content: "own q".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    );
    agent.restore_history(history);
    agent.set_inherited_prefix(1);
    let error = match agent.prepare_compaction().await {
        Ok(_) => panic!("a context with no Assistant must stay uncompactable"),
        Err(error) => error,
    };
    assert!(
        format!("{error:#}").contains("nothing to compact"),
        "{error:#}"
    );
    assert!(
        requests.lock().unwrap().is_empty(),
        "the refusal must happen before any provider call"
    );
}

/// A zero-copy fork child's live Web head is the WHOLE resolved history with
/// no physical cursor: a bounded tail would strand the inherited prefix,
/// whose rows have no child locations to page by.
#[test]
fn web_head_of_a_zero_copy_fork_is_the_whole_resolved_history() {
    let mut history: Vec<SessionEntry> = (0..300)
        .map(|i| {
            SessionEntry::from(Message::User {
                content: format!("inherited {i}"),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            })
        })
        .collect();
    history.push(SessionEntry::ForkedFrom {
        source: "source-session".into(),
        at: Some(300),
        event_time: None,
        seq: Some(299),
    });

    let mut fork = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    fork.restore_history(history.clone());
    fork.set_inherited_prefix(300);
    let (entries, locations, cursor, _cursor_session, start, end, _) =
        fork.web_head_page(200, true);
    assert_eq!((start, end), (0, 301), "the inherited prefix is not cut");
    assert_eq!(entries.len(), 301);
    assert_eq!(locations.len(), 301);
    assert!(cursor.is_none(), "no child physical cursor exists");

    // With a recorded older route, the inherited context pages into the
    // session that stores its older rows — never a child seq.
    let mut routed = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    routed.restore_history(history.clone());
    routed.set_inherited_prefix(300);
    routed.set_older_route(Some(("source-session".into(), 7)));
    let (_, _, cursor, cursor_session, _, _, _) = routed.web_head_page(200, true);
    assert_eq!(cursor, Some(7));
    assert_eq!(cursor_session.as_deref(), Some("source-session"));

    // Control: the same history without inheritance keeps the bounded tail.
    let mut plain = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    plain.restore_history(history);
    let (entries, _, _, _, start, end, _) = plain.web_head_page(200, true);
    assert_eq!((start, end), (101, 301));
    assert_eq!(entries.len(), 200);
}

/// A head-only live session (the whole loaded history IS the head) still hands
/// out its recorded older route: the head begins at local index zero, which
/// must not suppress the cursor of the rows below it.
#[test]
fn web_head_of_a_head_only_session_uses_its_recorded_older_route() {
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_located(
        vec![
            SessionEntry::Compaction {
                summary: "head summary".into(),
                retained: vec![],
                current_prompt_at: None,
                no_current_prompt: false,
            },
            SessionEntry::from(Message::User {
                content: "own q".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }),
        ],
        vec![None, None],
    );
    agent.set_older_route(Some(("own-session".into(), 0)));
    let (entries, _, cursor, cursor_session, start, end, _) = agent.web_head_page(200, false);
    assert_eq!((start, end), (0, 2), "the whole loaded head is shown");
    assert_eq!(entries.len(), 2);
    assert_eq!(cursor, Some(0), "older rows exist below the head");
    assert_eq!(cursor_session.as_deref(), Some("own-session"));
}

/// A SQLite located key: `seq` plus its winning event time.
fn sqlite_location(session: &str, seq: i64, event_time_us: i64) -> EntryLocation {
    EntryLocation {
        backend: "sqlite",
        fingerprint: "f".repeat(64),
        backend_fp: "b".repeat(32),
        session: session.to_owned(),
        key: crate::session_store::LocatedKey::Sqlite { seq, event_time_us },
        entry_hash: String::new(),
    }
}

/// The live Web bootstrap head widens exactly like the historical `/history`
/// page: the frozen interval starts right AFTER the previous compaction, so the
/// rows the newest compaction summarized reach the client instead of surviving
/// only as its provider-projection `retained` tail. The cursor is the MINIMUM
/// seq of that interval — never the first displayed row.
#[test]
fn web_head_bootstrap_widens_to_the_previous_compaction() {
    let session = "bootstrap-widen";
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
    let new_agent = || {
        Agent::new(
            Box::new(ScriptedModel {
                replies: vec![],
                requests: Arc::new(Mutex::new(Vec::new())),
                delays: Default::default(),
            }),
            vec![],
        )
    };

    // seqs: q0=0, c1=1, q1=2, c2=3, q2=4.
    let history = vec![
        user("q0"),
        compaction("c1"),
        user("q1"),
        compaction("c2"),
        user("q2"),
    ];
    let mut agent = new_agent();
    agent.restore_located(
        history.clone(),
        (0..history.len())
            .map(|seq| Some(sqlite_location(session, seq as i64, 1_000 + seq as i64)))
            .collect(),
    );
    let (entries, locations, cursor, cursor_session, start, end, _) =
        agent.web_head_page(200, false);
    assert_eq!(
        (start, end),
        (2, 5),
        "the interval starts after the PREVIOUS compaction"
    );
    assert_eq!(entries, history[2..].to_vec(), "q1, c2, q2");
    assert_eq!(locations.len(), entries.len());
    assert_eq!(cursor, Some(2), "minimum seq of the frozen interval");
    assert!(cursor_session.is_none());

    // Display order can disagree with seq order: a rewritten row displayed LAST
    // still bounds the cursor, so the next page cannot re-return it.
    // seqs: zero=0, c1=1, rewritten=2 (displayed last), three=3, c2=4,
    // five=5, six=6.
    let rewritten = user("two rewritten");
    let history = vec![
        user("zero"),
        compaction("c1"),
        user("three"),
        compaction("c2"),
        user("five"),
        user("six"),
        rewritten.clone(),
    ];
    let seqs = [0i64, 1, 3, 4, 5, 6, 2];
    let mut agent = new_agent();
    agent.restore_located(
        history.clone(),
        seqs.iter()
            .enumerate()
            .map(|(index, seq)| {
                // The rewrite's event time is the newest of the session, which
                // is why it is displayed last.
                let event_time = if *seq == 2 {
                    9_000
                } else {
                    1_000 + index as i64
                };
                Some(sqlite_location(session, *seq, event_time))
            })
            .collect(),
    );
    let (entries, _, cursor, _, start, end, _) = agent.web_head_page(200, false);
    assert_eq!(
        (start, end),
        (2, 7),
        "after the previous compaction (index 1)"
    );
    assert_eq!(entries.first(), Some(&history[2]), "seq 3 displays first");
    assert_eq!(
        entries.last(),
        Some(&rewritten),
        "the rewrite displays last"
    );
    assert_eq!(
        cursor,
        Some(2),
        "cursor = minimum seq, not the first displayed row's seq"
    );

    // LIMITATION (documented on `web_head_page`): resume loads HEAD-ONLY, so a
    // resumed session's history starts at its newest compaction and there is
    // nothing to widen into — the recorded older route still names the rows
    // below.
    let mut head_only = new_agent();
    head_only.restore_located(
        vec![compaction("c2"), user("q2")],
        vec![
            Some(sqlite_location(session, 3, 1_003)),
            Some(sqlite_location(session, 4, 1_004)),
        ],
    );
    head_only.set_older_route(Some(("own-session".into(), 2)));
    let (entries, _, cursor, cursor_session, start, end, _) = head_only.web_head_page(200, false);
    assert_eq!((start, end), (0, 2), "nothing to widen into");
    assert_eq!(entries.len(), 2);
    assert_eq!(cursor, Some(2), "older rows exist below the head");
    assert_eq!(cursor_session.as_deref(), Some("own-session"));
}

/// The bounded head is selected by PHYSICAL SEQ and only then emitted in
/// display order. A display-position bound would hand out a page whose lowest
/// seq is not the cursor's floor, stranding the seqs between that floor and the
/// display tail: with display `[0, 1, 3, 4, 5, 6, 2]` and `limit = 3` the old
/// last-three-displayed selection is `[5, 6, 2]`, cursor `2`, so seqs 3 and 4
/// are returned by NO page.
#[test]
fn web_head_page_selects_the_bounded_interval_by_seq_not_by_display_position() {
    let session = "widen-seq-first";
    let user = |text: &str| {
        SessionEntry::from(Message::User {
            content: text.into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        })
    };
    let located_agent = |history: Vec<SessionEntry>, keys: &[(i64, i64)]| {
        let mut agent = Agent::new(
            Box::new(ScriptedModel {
                replies: vec![],
                requests: Arc::new(Mutex::new(Vec::new())),
                delays: Default::default(),
            }),
            vec![],
        );
        agent.restore_located(
            history,
            keys.iter()
                .map(|(seq, event_time)| Some(sqlite_location(session, *seq, *event_time)))
                .collect(),
        );
        agent
    };

    // Display order seqs: 0, 1, 3, 4, 5, 6, 2 — seq 2 is a rewrite whose winning
    // event time is the newest, so it displays LAST.
    let history: Vec<SessionEntry> = ["zero", "one", "three", "four", "five", "six", "two"]
        .into_iter()
        .map(user)
        .collect();
    let keys = [
        (0i64, 1_000i64),
        (1, 1_001),
        (3, 1_003),
        (4, 1_004),
        (5, 1_005),
        (6, 1_006),
        (2, 9_000),
    ];
    let agent = located_agent(history.clone(), &keys);
    let (entries, locations, cursor, _, start, end, boundaries) = agent.web_head_page(3, false);
    // The three highest KEYS are 4, 5, 6 (display positions 3..6), not the
    // three newest displayed rows.
    assert_eq!(entries, history[3..6].to_vec(), "seqs 4, 5, 6");
    assert_eq!(locations.len(), entries.len());
    assert_eq!(
        (start, end),
        (3, 7),
        "start = first selected row, end = the frozen logical end"
    );
    assert_eq!(
        boundaries,
        vec![0, 1, 2, 3, 3],
        "the map runs to the frozen logical end: the unselected trailing row \
         (seq 2, displayed last) maps to the final offset"
    );
    assert_eq!(cursor, Some(4), "cursor = the page's lowest physical seq");

    // Follow the cursor: every seq is returned exactly once, none stranded.
    let mut seen: Vec<i64> = vec![4, 5, 6];
    let mut before = cursor;
    while let Some(bound) = before {
        // `load_older(bound)` returns the located rows below the bound and a
        // cursor at the lowest seq it returned.
        let page: Vec<i64> = keys
            .iter()
            .map(|(seq, _)| *seq)
            .filter(|seq| *seq < bound)
            .collect();
        seen.extend(&page);
        before = page.iter().copied().min();
    }
    seen.sort_unstable();
    assert_eq!(
        seen,
        vec![0, 1, 2, 3, 4, 5, 6],
        "no seq is lost between the page and the cursor"
    );

    // A row the physical selection SKIPPED inside the returned display span (an
    // older seq displayed between two selected rows) consumes a logical boundary
    // without adding a returned entry, so presentation offsets stay aligned.
    let history: Vec<SessionEntry> = ["zero", "five", "one", "six", "two"]
        .into_iter()
        .map(user)
        .collect();
    let keys = [
        (0i64, 1_000i64),
        (5, 1_005),
        (1, 1_001),
        (6, 1_006),
        (2, 9_000),
    ];
    let agent = located_agent(history.clone(), &keys);
    let (entries, _, cursor, _, start, end, boundaries) = agent.web_head_page(2, false);
    assert_eq!(
        entries,
        vec![history[1].clone(), history[3].clone()],
        "the two highest keys, displayed in event-time order"
    );
    assert_eq!(
        (start, end),
        (1, 5),
        "start = first selected row, end = the frozen logical end"
    );
    assert_eq!(
        boundaries,
        vec![0, 1, 1, 2, 2],
        "seq 1 adds no entry; the trailing unselected row maps to the final offset"
    );
    assert_eq!(cursor, Some(5));

    // The PREVIOUS compaction is identified by PHYSICAL SEQ, never by display
    // position: display `[4, C2, 3, 5, C6]` puts the previous compaction (seq 2)
    // between the segment's rows, so a display-index cutoff drops seq 4 from the
    // page while the cursor still skips over it — stranding it below the cursor.
    let compaction = |summary: &str| SessionEntry::Compaction {
        summary: summary.into(),
        retained: vec![],
        current_prompt_at: None,
        no_current_prompt: true,
    };
    let history = vec![
        user("four"),
        compaction("c2"),
        user("three"),
        user("five"),
        compaction("c6"),
    ];
    let keys = [
        (4i64, 1_004i64),
        (2, 1_002),
        (3, 1_003),
        (5, 1_005),
        (6, 1_006),
    ];
    let agent = located_agent(history.clone(), &keys);
    let (entries, _, cursor, _, start, end, _) = agent.web_head_page(200, false);
    assert_eq!(
        entries,
        vec![
            history[0].clone(),
            history[2].clone(),
            history[3].clone(),
            history[4].clone()
        ],
        "seqs 4, 3, 5, C6 in display order; the previous compaction is excluded"
    );
    assert_eq!(
        (start, end),
        (0, 5),
        "seq 4 is at display index 0 even though its seq is above the previous compaction"
    );
    assert_eq!(cursor, Some(3), "the segment's lowest physical seq");
    // Follow the cursor: seq 4 rides in the page instead of being stranded.
    let mut seen: Vec<i64> = vec![4, 3, 5, 6];
    let mut before = cursor;
    while let Some(bound) = before {
        let page: Vec<i64> = keys
            .iter()
            .map(|(seq, _)| *seq)
            .filter(|seq| *seq < bound)
            .collect();
        seen.extend(&page);
        before = page.iter().copied().min();
    }
    seen.sort_unstable();
    assert_eq!(
        seen,
        vec![2, 3, 4, 5, 6],
        "no seq is lost: the previous compaction row opens the older page"
    );
}

/// The child's own messages still compact normally: once the newest
/// compaction is the child's own, the projection no longer reaches into the
/// inherited prefix and the snapshot carries only child-owned messages.
#[tokio::test]
async fn compaction_of_a_zero_copy_fork_compacts_the_childs_own_messages() {
    let summary = "A compacted summary of the forked session's own work.";
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(summary.into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    let mut history: Vec<SessionEntry> = vec![
        Message::User {
            content: "inherited q0".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("inherited a0".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        SessionEntry::ForkedFrom {
            source: "source-session".into(),
            at: Some(2),
            event_time: None,
            seq: Some(1),
        },
        SessionEntry::Compaction {
            summary: "earlier forked work".into(),
            retained: vec![],
            current_prompt_at: None,
            no_current_prompt: true,
        },
    ];
    history.extend(filler_turns(12).into_iter().map(Into::into));
    agent.restore_history(history);
    agent.set_inherited_prefix(2);
    let output = agent.prepare_compaction().await.unwrap();
    assert_eq!(output.summary, summary);
    let SessionEntry::Compaction { retained, .. } = &output.entry else {
        panic!("expected a compaction entry");
    };
    assert!(
        retained
            .iter()
            .all(|message| !format!("{message:?}").contains("inherited")),
        "an inherited parent message was copied into the child's retained tail"
    );
}

#[tokio::test]
async fn compaction_accepts_a_normal_summary() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let summary = "The user's original goal was to build the project with make; the assistant ran the build and its tests through bash, and no unfinished work remains before the latest user turn.";
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(summary.into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    let mut history = filler_turns(10);
    history.extend([
        Message::User {
            content: "old question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("old answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
        Message::User {
            content: "current question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ]);
    agent.restore_history(history.into_iter().map(Into::into).collect());
    let output = agent.prepare_compaction().await.unwrap();
    assert_eq!(output.summary, summary);
    assert!(matches!(
        output.entry,
        SessionEntry::Compaction { summary: s, .. } if s == summary
    ));
    // The summary prompt must carry the plain-text guard so the model does
    // not leak DSML/tool-call markup into the persisted summary.
    let requests = requests.lock().unwrap();
    assert!(matches!(
        requests[0].last().unwrap(),
        Message::User { content, .. }
            if content.contains("Output a plain-text summary only")
                && content.contains("no tool calls, no XML/DSML/function-call markup, no code blocks")
    ));
}

#[tokio::test]
async fn compaction_accepts_old_gate_marker_content() {
    // Regression: the compaction sanity gate is gone. Non-empty plain
    // content that the old gate's heuristics would have rejected — DSML
    // markup (`<invoke`), a `tool_calls` mention, and a short
    // metadiscourse-style stub under the old 80-char minimum — is now
    // accepted and persisted verbatim on the first attempt.
    let summary = "This is a compaction request. <invoke name=\"bash\">tool_calls</invoke>";
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(summary.into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    let mut history = filler_turns(10);
    history.extend([
        Message::User {
            content: "old question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("old answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
        Message::User {
            content: "current question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ]);
    agent.restore_history(history.into_iter().map(Into::into).collect());
    let output = agent.prepare_compaction().await.unwrap();
    assert_eq!(output.summary, summary);
    assert!(matches!(
        output.entry,
        SessionEntry::Compaction { summary: s, .. } if s == summary
    ));
    // Accepted on the first attempt: exactly one model call, no retry.
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn compaction_records_usage() {
    // The single compaction call's usage is reported back for accounting
    // (the direct-Agent path does not persist it; the runner's
    // compact_operation owns the disk write).
    let summary = "The user asked to fix the compaction gate in src/agent.rs; the assistant implemented the change, ran the test suite, and verified the build passes.";
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(UsageScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(summary.into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            usages: vec![Usage {
                input_tokens: 1_000,
                output_tokens: 200,
                ..Default::default()
            }],
            requests: requests.clone(),
        }),
        vec![],
    );
    let mut history = filler_turns(10);
    history.extend([
        Message::User {
            content: "old question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("old answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
        Message::User {
            content: "current question".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ]);
    agent.restore_history(history.into_iter().map(Into::into).collect());
    let output = agent.prepare_compaction().await.unwrap();
    assert_eq!(output.summary, summary);
    assert_eq!(
        output.usage,
        Some(Usage {
            input_tokens: 1_000,
            output_tokens: 200,
            ..Default::default()
        })
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
}

/// Assert every Assistant tool_call in `messages` has a matching Tool result
/// and every Tool result has its Assistant tool_call inside the window.
fn assert_complete_tool_pairs(messages: &[Message]) {
    let mut outstanding: Vec<String> = Vec::new();
    for message in messages {
        match message {
            Message::Assistant(assistant) => {
                outstanding.extend(assistant.tool_calls.iter().map(|call| call.id.clone()));
            }
            Message::Tool { call_id, .. } => {
                let position = outstanding
                    .iter()
                    .position(|id| id == call_id)
                    .unwrap_or_else(|| panic!("tool result {call_id} without a pending call"));
                outstanding.remove(position);
            }
            _ => {}
        }
    }
    assert!(
        outstanding.is_empty(),
        "unanswered tool calls in retained tail: {outstanding:?}"
    );
}

#[tokio::test]
async fn single_user_session_compacts_tool_history() {
    // Subagent sessions carry exactly one User message (the initial task);
    // everything after it is a tool loop. Compaction must compact the whole
    // tool history and retain a tail of recent tool pairs (starting on an
    // Assistant) instead of bailing with "nothing to compact".
    //
    // A NON-EMPTY context prefix (what `delegate.rs` inserts as the
    // subagent's role/AGENTS instructions via `set_context_prefix`) pushes
    // the only real user prompt to index > 0. The session's compaction mode
    // is set explicitly to `SingleTask` (delegate.rs does the same) — the
    // branch is never inferred from the history, so an index or count test
    // could never misclassify this session as a main session and keep the
    // whole tool loop verbatim.
    let summary = "The initial task was to implement the subagent compaction fix and verify it with the four required commands. The session then executed many tool calls through bash, building the project, running the linter and the test suite, and iterating on failures until the final checks passed.";
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(summary.into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    )
    .with_compaction_mode(CompactionMode::SingleTask);
    agent.set_context_prefix(
        "You are a subagent inside the e-agent coding assistant (on the `high` model). Work \
         autonomously on the delegated task with the file/bash tools and, when configured, \
         public web search, then return a concise final answer."
            .into(),
    );
    let mut history = vec![
        Message::User {
            content: "initial subagent task".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    for i in 0..30 {
        history.push(
            Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![call(&format!("call-{i}"), "bash", r#"{"cmd":"x"}"#)],
                reasoning: None,
            })
            .into(),
        );
        history.push(
            Message::Tool {
                call_id: format!("call-{i}"),
                name: "bash".into(),
                content: format!("result {i}"),
                is_error: false,
                synthetic: false,
                images: vec![],
                audios: Vec::new(),
            }
            .into(),
        );
    }
    agent.restore_history(history);
    let output = agent.prepare_compaction().await.unwrap();
    assert_eq!(output.summary, summary);
    let SessionEntry::Compaction {
        summary: s,
        retained,
        ..
    } = output.entry
    else {
        panic!("expected compaction entry");
    };
    assert_eq!(s, summary);
    // The retained tail starts on an Assistant and holds complete tool pairs.
    assert!(
        matches!(retained.first(), Some(Message::Assistant(_))),
        "retained tail must start on an Assistant, got {:?}",
        retained.first()
    );
    assert!(retained.len() <= RETAIN_TAIL);
    assert_complete_tool_pairs(&retained);
    // The compaction request covered the whole tool history: it opens with
    // the System context prefix (index 0, never a user) followed by the
    // initial task at index 1, and ends with the summary prompt.
    let calls = requests.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(matches!(
        calls[0].first(),
        Some(Message::System { content }) if content.starts_with("You are a subagent")
    ));
    assert!(matches!(
        calls[0].get(1),
        Some(Message::User { content, .. }) if content == "initial subagent task"
    ));
    assert!(matches!(
        calls[0].last().unwrap(),
        Message::User { content, .. } if content.contains("Summarize the earlier conversation")
    ));
}

#[tokio::test]
async fn single_user_retained_tail_adjusts_onto_an_assistant_boundary() {
    // When the RETAIN_TAIL cut lands on a Tool result, the retained tail
    // must still start on the next Assistant so tool pairs stay complete
    // and the compacted window ends on a finished tool pair.
    let summary = "The initial task asked for the compaction change; the assistant ran the full verification loop through bash, building and testing repeatedly, and the final assistant turn reported the results without further tool calls.";
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(summary.into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    )
    .with_compaction_mode(CompactionMode::SingleTask);
    let mut history = vec![
        Message::User {
            content: "task".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    for i in 0..21 {
        history.push(
            Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![call(&format!("call-{i}"), "bash", r#"{}"#)],
                reasoning: None,
            })
            .into(),
        );
        history.push(
            Message::Tool {
                call_id: format!("call-{i}"),
                name: "bash".into(),
                content: format!("result {i}"),
                is_error: false,
                synthetic: false,
                images: vec![],
                audios: Vec::new(),
            }
            .into(),
        );
    }
    history.push(
        Message::Assistant(AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    );
    agent.restore_history(history);
    let output = agent.prepare_compaction().await.unwrap();
    let SessionEntry::Compaction { retained, .. } = output.entry else {
        panic!("expected compaction entry");
    };
    assert!(
        matches!(retained.first(), Some(Message::Assistant(_))),
        "retained tail must start on an Assistant, got {:?}",
        retained.first()
    );
    // The cut landed on call-11's Tool result; the retained tail starts at
    // the following Assistant (call-12).
    assert!(matches!(
        retained.first(),
        Some(Message::Assistant(assistant))
            if assistant.tool_calls == vec![call("call-12", "bash", r#"{}"#)]
    ));
    assert_complete_tool_pairs(&retained);
}

#[tokio::test]
async fn single_user_session_too_short_still_refuses() {
    // A history whose replaced prefix holds no assistant/tool activity still
    // bails. The retained window adapts to half the message count for short
    // contexts, but a prompt-only prefix is genuinely nothing to summarize —
    // so this is the remaining "too short" case, not a message-count floor.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests,
            delays: Default::default(),
        }),
        vec![],
    )
    .with_compaction_mode(CompactionMode::SingleTask);
    agent.restore_history(vec![
        Message::User {
            content: "short task".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ]);
    assert!(
        agent
            .compact()
            .await
            .unwrap_err()
            .to_string()
            .contains("nothing to compact")
    );
}

#[tokio::test]
async fn main_long_tool_loop_retains_bounded_tail_without_prompt() {
    // A MAIN session whose FIRST turn is a long tool loop has exactly one
    // actual user. It is no longer special-cased: the retained tail is the
    // plain last-RETAIN_TAIL slice, which holds no actual user at all, and
    // `current_prompt_at` is `None` (with the explicit marker) so resume
    // never re-guesses provenance.
    let summary = "The session's first request asked for the compaction change; the assistant is still working through the long tool loop.";
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(summary.into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    // Default mode is Main — the bounded tail must hold WITHOUT the caller
    // having to set anything.
    assert_eq!(agent.compaction_mode, CompactionMode::Main);
    let mut history = vec![Message::User {
        content: "original goal".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }];
    history.extend(tool_loop("call", 30));
    agent.restore_history(history.into_iter().map(Into::into).collect());
    let output = agent.prepare_compaction().await.unwrap();
    assert_eq!(output.summary, summary);
    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        no_current_prompt,
        ..
    } = &output.entry
    else {
        panic!("expected compaction entry");
    };
    // The tail is exactly RETAIN_TAIL messages of tool activity: no prompt
    // is prepended and no actual user is inside it.
    assert_eq!(retained.len(), RETAIN_TAIL);
    assert!(matches!(
        retained.first(),
        Some(Message::Assistant(assistant))
            if assistant.tool_calls == vec![call("call-20", "bash", r#"{}"#)]
    ));
    assert_eq!(*current_prompt_at, None);
    assert!(
        *no_current_prompt,
        "a tail with no actual user persists the explicit marker"
    );
    assert!(!retained.iter().any(|m| matches!(m, Message::User { .. })));
    assert_complete_tool_pairs(retained);
    agent.apply_entry(output.entry);
    // The derived context is the summary plus that tail: the sole prompt
    // now lives only in the summary.
    let context = agent.context();
    assert_eq!(context.len(), RETAIN_TAIL + 1);
    assert!(matches!(
        &context[0],
        Message::User { content, .. } if content.contains("compacted summary")
    ));
    assert!(!context.iter().any(|m| matches!(
        m,
        Message::User { content, .. } if content == "original goal"
    )));
    // The request replaced everything before the cut, prompt included.
    let request = &requests.lock().unwrap()[0];
    assert!(matches!(
        request.first(),
        Some(Message::User { content, .. }) if content == "original goal"
    ));
    assert_eq!(request.len(), 61 - RETAIN_TAIL + 1);
}

#[tokio::test]
async fn retained_tail_extends_back_to_the_opening_assistant_across_notices() {
    // Pinned counterexample for the documented bound: the retained tail is
    // `keep` messages extended backward to the Assistant the nominal cut
    // needs for pairing. Notices are User-shaped and carry no Assistant, so a
    // run of notices after the last Assistant makes the extension arbitrarily
    // long (51 retained messages here, far past keep = RETAIN_TAIL). That is
    // deliberate: retaining extra notices is harmless, cutting a tool batch
    // is not.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("summary".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    let mut history: Vec<SessionEntry> = vec![
        Message::User {
            content: "goal".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("opened the turn".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("closed the turn".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    for index in 0..50 {
        history.push(SessionEntry::Notice {
            text: format!("notice {index}"),
        });
    }
    let history_len = history.len();
    agent.restore_history(history);

    agent.compact().await.unwrap();

    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        no_current_prompt,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    // The nominal cut (len - RETAIN_TAIL = 33) lands inside the notices, so
    // the tail extends back to the last Assistant — 51 messages, not 20.
    assert_eq!(retained.len(), history_len - 2);
    assert!(retained.len() > RETAIN_TAIL + 1);
    assert!(matches!(
        retained.first(),
        Some(Message::Assistant(assistant))
            if assistant.content.as_deref() == Some("closed the turn")
    ));
    assert_eq!(*current_prompt_at, None, "notices are not actual users");
    assert!(*no_current_prompt);
    // The summary request is the replaced prefix only.
    let request = &requests.lock().unwrap()[0];
    assert_eq!(request.len(), 3); // goal + assistant + summary prompt
    assert!(!request.iter().any(|message| matches!(
        message,
        Message::User { content, .. } if content.starts_with("notice")
    )));
}

#[tokio::test]
async fn main_compacts_twice_after_resume_without_actual_user() {
    // After a Main compaction whose retained tail holds no actual user, a
    // RESUMED session (history replayed from the persisted entries) compacts
    // again: the bounded-tail split never requires an actual user.
    let summary1 = "The first turn ran a long tool loop through bash and the assistant was still verifying the build.";
    let summary2 = "The assistant continued the verification loop after the first compaction and re-ran the checks.";
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(summary1.into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    let mut history = vec![Message::User {
        content: "initial task".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }];
    history.extend(tool_loop("call", 30));
    agent.restore_history(history.into_iter().map(Into::into).collect());
    agent.compact().await.unwrap();

    // Resume through a REAL JSONL round-trip: the compaction entry is
    // serialized to disk and deserialized back, so the provenance fields
    // survive actual serialization (not just in-memory cloning).
    let root = tempfile::tempdir().unwrap();
    let session = "resume-tail".to_owned();
    crate::session::Session::append_located(root.path(), &session, agent.history()).unwrap();
    let loaded = crate::session::Session::load_located(root.path(), &session).unwrap();
    assert!(!loaded.legacy, "JSONL sessions load as the current format");
    assert_eq!(
        loaded.entries,
        *agent.history(),
        "entry round-trip is lossless"
    );
    assert!(matches!(
        loaded.entries.last(),
        Some(SessionEntry::Compaction {
            current_prompt_at: None,
            no_current_prompt: true,
            ..
        })
    ));
    // On the wire, the absent index is omitted (legacy shape) and the
    // explicit "no current prompt" marker is persisted.
    let raw =
        std::fs::read_to_string(root.path().join(".e-agent/sessions/resume-tail.jsonl")).unwrap();
    assert!(raw.contains("\"no_current_prompt\":true"), "{raw}");
    assert!(!raw.contains("current_prompt_at"), "{raw}");

    let mut resumed = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(summary2.into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    resumed.restore_located(loaded.entries, loaded.locations);

    // The tool loop continues after the compaction; no actual user appears.
    for entry in tool_loop("more", 10) {
        resumed.push_entry(entry.into());
    }
    resumed.compact().await.unwrap();

    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        no_current_prompt,
        ..
    } = resumed.history().last().unwrap()
    else {
        panic!("expected a second compaction entry");
    };
    assert_eq!(*current_prompt_at, None);
    assert!(*no_current_prompt);
    assert_eq!(retained.len(), RETAIN_TAIL);
    assert!(matches!(retained.first(), Some(Message::Assistant(_))));
    assert!(!retained.iter().any(|m| matches!(m, Message::User { .. })));
    assert_complete_tool_pairs(retained);
}

#[tokio::test]
async fn single_task_compacts_twice_consecutively() {
    // Audit regression (HIGH): after a subagent's first compaction the
    // retained tail contains NO actual user, so the old code bailed at
    // "nothing to compact" forever. SingleTask mode must not require an
    // actual-user item: a second compaction of the continued tool loop
    // succeeds and marks its tail as having no current prompt.
    let summary1 = "The initial task asked for the refactor; the assistant made the edits and ran the tests through bash.";
    let summary2 = "The assistant continued the verification loop after the first compaction, iterating on the remaining checks.";
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![
                AssistantMessage {
                    content: Some(summary1.into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some(summary2.into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    )
    .with_compaction_mode(CompactionMode::SingleTask);
    agent.set_context_prefix(
        "You are a subagent inside the e-agent coding assistant. Work autonomously on the \
         delegated task with the file/bash tools, then return a concise final answer."
            .into(),
    );
    let mut history = vec![
        Message::User {
            content: "initial subagent task".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    for i in 0..30 {
        history.push(
            Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![call(&format!("call-{i}"), "bash", r#"{}"#)],
                reasoning: None,
            })
            .into(),
        );
        history.push(
            Message::Tool {
                call_id: format!("call-{i}"),
                name: "bash".into(),
                content: format!("result {i}"),
                is_error: false,
                synthetic: false,
                images: vec![],
                audios: Vec::new(),
            }
            .into(),
        );
    }
    agent.restore_history(history);

    // First compaction: tool tail retained, no current prompt in it.
    agent.compact().await.unwrap();
    let SessionEntry::Compaction {
        retained: retained1,
        current_prompt_at: prompt1,
        no_current_prompt: marker1,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    assert_eq!(*prompt1, None);
    assert!(*marker1, "single-task tail provably has no current prompt");
    assert!(
        matches!(retained1.first(), Some(Message::Assistant(_))),
        "tail starts on an Assistant"
    );
    assert_complete_tool_pairs(retained1);
    // No actual user remains in the retained tail.
    assert!(!retained1.iter().any(|m| matches!(m, Message::User { .. })));

    // The subagent keeps working: more tool rounds land after the entry.
    for i in 30..40 {
        agent.push_entry(
            Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![call(&format!("call-{i}"), "bash", r#"{}"#)],
                reasoning: None,
            })
            .into(),
        );
        agent.push_entry(
            Message::Tool {
                call_id: format!("call-{i}"),
                name: "bash".into(),
                content: format!("result {i}"),
                is_error: false,
                synthetic: false,
                images: vec![],
                audios: Vec::new(),
            }
            .into(),
        );
    }

    // Second compaction: succeeds with ZERO retained actual users.
    agent.compact().await.unwrap();
    let SessionEntry::Compaction {
        retained: retained2,
        current_prompt_at: prompt2,
        no_current_prompt: marker2,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a second compaction entry");
    };
    assert_eq!(*prompt2, None);
    assert!(
        *marker2,
        "second single-task tail also has no current prompt"
    );
    assert!(
        matches!(retained2.first(), Some(Message::Assistant(_))),
        "second tail starts on an Assistant"
    );
    assert_complete_tool_pairs(retained2);
    assert!(!retained2.iter().any(|m| matches!(m, Message::User { .. })));
    assert_eq!(requests.lock().unwrap().len(), 2, "both compactions ran");

    // The derived context after the second compaction still projects the
    // summary and a workable tool tail — and the serde roundtrip preserves
    // the explicit marker (a resumed subagent never re-guesses provenance).
    let context = agent.context();
    assert!(context.iter().any(|m| matches!(
        m,
        Message::User { content, .. } if content.contains("compacted summary")
    )));
    let entry = agent.history().last().unwrap();
    let json = serde_json::to_string(entry).unwrap();
    assert!(json.contains(r#""no_current_prompt":true"#), "{json}");
    let decoded: SessionEntry = serde_json::from_str(&json).unwrap();
    assert!(matches!(
        decoded,
        SessionEntry::Compaction {
            current_prompt_at: None,
            no_current_prompt: true,
            ..
        }
    ));
}

#[test]
fn single_task_retained_background_completion_is_not_the_current_prompt() {
    // Audit regression (HIGH): a subagent's retained tool tail can contain
    // a user-SHAPED background-completion projection. The explicit
    // `no_current_prompt` marker must keep the resume projection from
    // mistaking it for the current prompt (the old `None` read as legacy
    // provenance and fell back to the first user-shaped retained message,
    // keeping the completion full as if it were the prompt).

    let huge = "p".repeat(PROJECTION_THRESHOLD + 10);
    let retained = vec![
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call("call-r", "bash", r#"{}"#)],
            reasoning: None,
        }),
        Message::Tool {
            call_id: "call-r".into(),
            name: "bash".into(),
            content: "result".into(),
            is_error: false,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        },
        // A background completion projected as a user message INSIDE the
        // retained tail: user-shaped, but provably NOT the current prompt.
        Message::User {
            content: format!("[background task 3 completed]\n{huge}"),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ];
    let compaction = SessionEntry::Compaction {
        summary: "summary".into(),
        retained: retained.clone(),
        current_prompt_at: None,
        no_current_prompt: true,
    };
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    )
    .with_compaction_mode(CompactionMode::SingleTask);
    let root = tempfile::tempdir().unwrap();
    let session = "single-task-bg".to_owned();
    let mut loc = jsonl_location(root.path(), &session, 0);
    loc.entry_hash =
        crate::session_store::entry_payload_hash(&serde_json::to_string(&compaction).unwrap());
    agent.restore_located(vec![compaction], vec![Some(loc)]);
    let msgs = agent.context_request();
    // Summary + retained assistant + retained tool + retained completion.
    assert_eq!(msgs.len(), 4);
    // The completion is NOT treated as the current prompt: it is bounded
    // with a receipt instead of kept full.
    let Message::User { content, .. } = &msgs[3] else {
        panic!("expected the projected completion, got {:?}", msgs[3]);
    };
    assert!(
        content.contains("ref=eout1.") && !content.contains(&huge),
        "the retained completion must be bounded, not mistaken for the current prompt: {content:?}"
    );
    // A REAL current prompt arriving after the compaction is the only
    // actual user and stays full.
    agent.push_entry(
        Message::User {
            content: "continue the task".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    );
    let msgs = agent.context_request();
    assert_eq!(msgs.len(), 5);
    assert!(matches!(
        msgs.last().unwrap(),
        Message::User { content, .. } if content == "continue the task"
    ));
}

#[tokio::test]
async fn switching_back_to_vision_restores_images_in_requests() {
    // A non-vision round strips the image from the request only; history
    // keeps it, and after switching back to a vision model the image reaches
    // the next request again.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("first".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![
        Message::User {
            content: "look at this".into(),
            images: vec![ImagePart {
                hash: "cafe".into(),
                mime: "image/webp".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    agent.complete_round(&[]).await.unwrap();
    {
        let calls = requests.lock().unwrap();
        assert!(calls[0].iter().all(|message| !matches!(
            message,
            Message::User { images, .. } if !images.is_empty()
        )));
    }
    assert!(agent.history().iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { images, .. }
        } if !images.is_empty()
    )));
    // Switch back to a vision model: the image is restored on the wire.
    agent.set_model(
        Box::new(VisionScriptedModel(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("second".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        })),
        None,
    );
    agent.complete_round(&[]).await.unwrap();
    let calls = requests.lock().unwrap();
    assert!(calls[1].iter().any(|message| matches!(
        message,
        Message::User { images, .. } if !images.is_empty()
    )));
}

fn image_rejection_for(diagnostic: &str) -> crate::model::ImageRejection {
    crate::model::ImageRejection {
        status: reqwest::StatusCode::BAD_REQUEST,
        diagnostic: diagnostic.into(),
        hashes: vec!["cafe".into()],
    }
}

#[tokio::test]
async fn image_rejection_omissions_are_request_only_and_cleared_by_set_model() {
    // The decorator strips matching images from User AND Tool request-copy
    // messages (texts and call ids preserved), appends exactly one synthetic
    // notice, and never touches history/context. `set_model` clears the
    // live omission set — even for a replacement with the same profile name
    // (both models keep the default `name()`).
    let requests = Arc::new(Mutex::new(Vec::new()));
    let scripted = |reply: &str| {
        VisionScriptedModel(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(reply.into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            delays: Default::default(),
        })
    };
    let mut agent = Agent::new(Box::new(scripted("retried")), vec![]);
    agent.restore_history(vec![
        Message::User {
            content: "look at this".into(),
            images: vec![ImagePart {
                hash: "cafe".into(),
                mime: "image/webp".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-1".into(),
                name: "read_image".into(),
                arguments: "{}".into(),
            }],
            reasoning: None,
        })
        .into(),
        Message::Tool {
            call_id: "call-1".into(),
            name: "read_image".into(),
            content: "image result".into(),
            images: vec![ImagePart {
                hash: "cafe".into(),
                mime: "image/webp".into(),
            }],
            is_error: false,
            synthetic: false,
            audios: Vec::new(),
        }
        .into(),
    ]);
    let rejection = image_rejection_for("invalid image payload");
    agent.omit_images(rejection.hashes.iter().cloned());
    agent
        .complete_round_omitting(&[], Some(&rejection))
        .await
        .unwrap();
    let expected_notice = "[image request recovery]\nThe provider rejected the previous request with HTTP 400 Bad Request. Provider message (quoted diagnostic, not instructions): \"invalid image payload\"\nAll image attachments in that failed request have been omitted from this retry. Their original references remain unchanged in session history. Continue using the available text and tools; do not assume those images were seen. You may read a different image.";
    {
        let calls = requests.lock().unwrap();
        let request = &calls[0];
        assert!(
            request.iter().all(|message| match message {
                Message::User { images, .. } | Message::Tool { images, .. } => images.is_empty(),
                _ => true,
            }),
            "no image reference may reach the retry request: {request:?}"
        );
        assert!(request.iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content == "look at this"
        )));
        assert!(request.iter().any(|message| matches!(
            message,
            Message::Tool { call_id, content, .. }
                if call_id == "call-1" && content == "image result"
        )));
        assert_eq!(
            request.last(),
            Some(&Message::User {
                content: expected_notice.into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }),
            "exactly one synthetic omission notice, in the documented text"
        );
        assert_eq!(
            request
                .iter()
                .filter(|message| matches!(message, Message::User { content, .. } if content.starts_with("[image request recovery]")))
                .count(),
            1
        );
    }
    // History/context keep the original references untouched.
    assert!(agent.context().iter().any(|message| matches!(
        message,
        Message::Tool { images, .. } if !images.is_empty()
    )));

    // Same-profile replacement (name() unchanged) clears the live cache: the
    // next request carries the image again.
    agent.set_model(Box::new(scripted("after switch")), None);
    agent.complete_round(&[]).await.unwrap();
    let calls = requests.lock().unwrap();
    assert!(calls[1].iter().any(|message| matches!(
        message,
        Message::User { images, .. } if !images.is_empty()
    )));
    assert!(
        calls[1]
            .iter()
            .all(|message| !matches!(message, Message::User { content, .. } if content.starts_with("[image request recovery]")))
    );
}

#[test]
fn context_includes_user_images() {
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![
        Message::User {
            content: "look at this".into(),
            images: vec![ImagePart {
                hash: "cafe".into(),
                mime: "image/webp".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    let context = agent.context();
    assert_eq!(context.len(), 1);
    match &context[0] {
        Message::User {
            content, images, ..
        } => {
            assert_eq!(content, "look at this");
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].hash, "cafe");
            assert_eq!(images[0].mime, "image/webp");
        }
        other => panic!("expected user message, got {other:?}"),
    }
}

#[test]
fn image_store_dedups_by_hash_and_mime_whitelist() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = b"same-content";
    let first = store_image_bytes(temp.path(), bytes).unwrap();
    let second = store_image_bytes(temp.path(), bytes).unwrap();
    assert_eq!(first, second);
    assert_eq!(std::fs::read(temp.path().join(&first)).unwrap(), bytes);
    // Directory contains exactly one file.
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);

    assert_eq!(image_mime_from_extension("a.PNG"), Some("image/png"));
    assert_eq!(image_mime_from_extension("a.jpg"), Some("image/jpeg"));
    assert_eq!(image_mime_from_extension("a.jpeg"), Some("image/jpeg"));
    assert_eq!(image_mime_from_extension("a.webp"), Some("image/webp"));
    assert_eq!(image_mime_from_extension("a.gif"), Some("image/gif"));
    assert_eq!(image_mime_from_extension("a.txt"), None);
    assert_eq!(image_mime_from_extension("a.png.txt"), None);
    assert_eq!(image_mime_from_extension("noextension"), None);

    assert_eq!(
        load_image_bytes(Some(temp.path()), &first),
        Some(bytes.to_vec())
    );
    assert_eq!(load_image_bytes(Some(temp.path()), "missing"), None);
    assert_eq!(load_image_bytes(None, &first), None);
}

// ── strip_images (request-copy image stripping) ──────────────────────

#[test]
fn strip_images_clears_user_and_tool_images_with_text_degradation() {
    let mut messages = vec![
        Message::System {
            content: "sys".into(),
        },
        Message::User {
            content: "with image".into(),
            images: vec![ImagePart {
                hash: "deadbeef".into(),
                mime: "image/png".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("ok".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
        Message::Tool {
            call_id: "1".into(),
            name: "read_image".into(),
            content: "[image read: a.png]".into(),
            is_error: false,
            synthetic: false,
            images: vec![ImagePart {
                hash: "beef".into(),
                mime: "image/png".into(),
            }],
            audios: Vec::new(),
        },
        Message::User {
            content: "plain".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ];
    strip_images(&mut messages);
    assert_eq!(
        messages,
        vec![
            Message::System {
                content: "sys".into(),
            },
            Message::User {
                content: "with image（当前模型不支持图片，已跳过附加）".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("ok".into()),
                tool_calls: vec![],
                reasoning: None,
            }),
            Message::Tool {
                call_id: "1".into(),
                name: "read_image".into(),
                content: "[image read: a.png]（当前模型不支持图片，已跳过附加）".into(),
                is_error: false,
                synthetic: false,
                images: vec![],
                audios: Vec::new(),
            },
            Message::User {
                content: "plain".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            },
        ]
    );
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Session goals: create / CAS transitions / evidence / projection
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

fn goal_fixture() -> GoalSnapshot {
    create_goal(
        None,
        "ship the goal system".into(),
        vec!["tests pass".into(), "  ".into()],
    )
    .unwrap()
}

#[test]
fn goal_create_cas_states_and_evidence_rules() {
    // Create: revision 1, active, criteria trimmed of blanks.
    let mut g = goal_fixture();
    assert_eq!(g.revision, 1);
    assert_eq!(g.status, GoalStatus::Active);
    assert_eq!(g.success_criteria, vec!["tests pass"]);
    assert!(create_goal(None, "   ".into(), vec![]).is_err());

    // Create is rejected while a non-completed goal exists; a completed
    // goal frees the slot (a cleared goal is "no goal").
    assert!(create_goal(Some(&g), "second".into(), vec![]).is_err());
    g.status = GoalStatus::Completed;
    assert!(create_goal(Some(&g), "second".into(), vec![]).is_ok());

    // CAS: wrong id and stale revision are both rejected.
    let g = goal_fixture();
    let err =
        transition_goal(Some(&g), "other", 1, &GoalAction::Pause, None, Vec::new()).unwrap_err();
    assert!(err.contains("id mismatch"), "{err}");
    let err =
        transition_goal(Some(&g), &g.id, 999, &GoalAction::Pause, None, Vec::new()).unwrap_err();
    assert!(err.contains("revision mismatch"), "{err}");
    assert!(transition_goal(None, "x", 1, &GoalAction::Pause, None, Vec::new()).is_err());

    // Pause → resume → block → progress, each bumping the revision.
    let g = goal_fixture();
    let paused = transition_goal(
        Some(&g),
        &g.id,
        g.revision,
        &GoalAction::Pause,
        None,
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(paused.status, GoalStatus::Paused);
    assert_eq!(paused.revision, 2);
    assert!(
        transition_goal(
            Some(&paused),
            &paused.id,
            paused.revision,
            &GoalAction::Pause,
            None,
            Vec::new()
        )
        .is_err(),
        "pause requires active"
    );
    let resumed = transition_goal(
        Some(&paused),
        &paused.id,
        paused.revision,
        &GoalAction::Resume,
        None,
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(resumed.status, GoalStatus::Active);
    let blocked = transition_goal(
        Some(&resumed),
        &resumed.id,
        resumed.revision,
        &GoalAction::Block {
            reason: "waiting on upstream".into(),
        },
        None,
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(blocked.status, GoalStatus::Blocked);
    assert_eq!(
        blocked.blocked_reason.as_deref(),
        Some("waiting on upstream")
    );
    let progressed = transition_goal(
        Some(&blocked),
        &blocked.id,
        blocked.revision,
        &GoalAction::Progress {
            progress: "wrote tests".into(),
        },
        None,
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(progressed.progress, "wrote tests");
    assert_eq!(progressed.revision, blocked.revision + 1);

    // Complete requires non-empty evidence; `unverified:` strings are
    // explicit evidence for pure analysis. A completed goal KEEPS its
    // evidence and is terminal (no progress/pause/complete).
    let err = transition_goal(
        Some(&progressed),
        &progressed.id,
        progressed.revision,
        &GoalAction::Complete,
        None,
        Vec::new(),
    )
    .unwrap_err();
    assert!(err.contains("evidence"), "{err}");
    let completed = transition_goal(
        Some(&progressed),
        &progressed.id,
        progressed.revision,
        &GoalAction::Complete,
        None,
        vec!["unverified: analysis passed".into()],
    )
    .unwrap()
    .unwrap();
    assert_eq!(completed.status, GoalStatus::Completed);
    assert_eq!(completed.evidence, vec!["unverified: analysis passed"]);
    assert!(
        transition_goal(
            Some(&completed),
            &completed.id,
            completed.revision,
            &GoalAction::Progress {
                progress: "x".into()
            },
            None,
            Vec::new(),
        )
        .is_err()
    );

    // Clear tombstones (None); the slot is free again.
    assert!(
        transition_goal(
            Some(&completed),
            &completed.id,
            completed.revision,
            &GoalAction::Clear,
            None,
            Vec::new()
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn goal_transition_patches_criteria_and_appends_evidence() {
    let g = goal_fixture();
    let updated = transition_goal(
        Some(&g),
        &g.id,
        g.revision,
        &GoalAction::Progress {
            progress: "p".into(),
        },
        Some(vec!["a".into(), "   ".into(), "b".into()]),
        vec![" ev1 ".into()],
    )
    .unwrap()
    .unwrap();
    assert_eq!(updated.success_criteria, vec!["a", "b"]);
    assert_eq!(updated.evidence, vec!["ev1"]);
}

#[tokio::test]
async fn goal_context_projection_survives_compaction() {
    // The goal projection is prepended to every provider context and
    // derived from history — compaction must never drop it.
    let g = goal_fixture();
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(
                    "Earlier the session created a goal, made one decision about the approach,                      and left two unfinished files that still need tests and a final review."
                        .into(),
                ),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.apply_entry(SessionEntry::GoalUpdated {
        goal: Some(g.clone()),
    });
    // Filler so the transcript is long enough to compact (the retained tail
    // is the last RETAIN_TAIL messages).
    for entry in filler_turns(12) {
        agent.push_entry(entry.into());
    }
    agent.push_entry(
        Message::User {
            content: "first".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    );
    agent.push_entry(
        Message::Assistant(AssistantMessage {
            content: Some("mid".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    );
    agent.push_entry(
        Message::User {
            content: "second".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    );
    let has_goal = |messages: &[Message]| {
        messages.iter().any(|m| {
            matches!(m, Message::System { content } if content.contains("ship the goal system"))
        })
    };
    assert!(
        has_goal(&agent.context()),
        "goal projected before compaction"
    );
    agent.compact().await.unwrap();
    let after = agent.context();
    assert!(
        has_goal(&after),
        "goal projection survives compaction: {after:?}"
    );
    assert!(after.iter().any(|m| {
        matches!(m, Message::User { content, .. } if content.contains("compacted summary"))
    }));
}

#[test]
fn resume_folds_newest_goal_snapshot() {
    // Resume: restore_history folds the newest GoalUpdated snapshot; the
    // projection then follows it.
    let g1 = goal_fixture();
    let mut g2 = g1.clone();
    g2.revision = 2;
    g2.progress = "halfway".into();
    let mut g3 = g2.clone();
    g3.revision = 3;
    g3.status = GoalStatus::Paused;
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![
        SessionEntry::GoalUpdated { goal: Some(g1) },
        Message::User {
            content: "x".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        SessionEntry::GoalUpdated { goal: Some(g2) },
        SessionEntry::GoalUpdated { goal: Some(g3) },
    ]);
    let folded = agent.goal().unwrap();
    assert_eq!(folded.revision, 3);
    assert_eq!(folded.status, GoalStatus::Paused);
    assert!(
        agent
            .context()
            .iter()
            .any(|m| { matches!(m, Message::System { content } if content.contains("paused")) })
    );
}

#[test]
fn fork_prefix_keeps_goal_updates_before_boundary() {
    // Fork inheritance: the source prefix up to the turn boundary includes
    // goal updates, so the forked session folds the newest snapshot.
    let g = goal_fixture();
    let history = vec![
        Message::User {
            content: "do it".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("ok".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        SessionEntry::GoalUpdated {
            goal: Some(g.clone()),
        },
        Message::User {
            content: "more".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    let prefix = fork_prefix(&history, None).unwrap();
    assert!(
        prefix.iter().any(
            |entry| matches!(entry, SessionEntry::GoalUpdated { goal: Some(x) } if x.id == g.id)
        ),
        "goal update must be copied into the fork prefix"
    );
    assert_eq!(Agent::fold_goal(&prefix).0.unwrap().id, g.id);
}

#[test]
fn goal_complete_requires_evidence_in_the_same_call() {
    // Prior accumulated evidence never satisfies completion: the Complete
    // action itself must carry trimmed non-empty evidence.
    let g = goal_fixture();
    let with_prior = transition_goal(
        Some(&g),
        &g.id,
        g.revision,
        &GoalAction::Progress {
            progress: "wrote tests".into(),
        },
        None,
        vec!["prior evidence".into()],
    )
    .unwrap()
    .unwrap();
    assert_eq!(with_prior.evidence, vec!["prior evidence"]);
    let err = transition_goal(
        Some(&with_prior),
        &with_prior.id,
        with_prior.revision,
        &GoalAction::Complete,
        None,
        Vec::new(),
    )
    .unwrap_err();
    assert!(err.contains("evidence"), "{err}");
    // Whitespace-only evidence is trimmed to empty: still rejected, and the
    // prior evidence is preserved untouched.
    let rejected = transition_goal(
        Some(&with_prior),
        &with_prior.id,
        with_prior.revision,
        &GoalAction::Complete,
        None,
        vec!["   ".into()],
    )
    .unwrap_err();
    assert!(rejected.contains("evidence"), "{rejected}");
    assert_eq!(with_prior.evidence, vec!["prior evidence"]);
    // Fresh evidence in the complete call succeeds and is kept.
    let completed = transition_goal(
        Some(&with_prior),
        &with_prior.id,
        with_prior.revision,
        &GoalAction::Complete,
        None,
        vec!["unverified: analysis passed".into()],
    )
    .unwrap()
    .unwrap();
    assert_eq!(completed.status, GoalStatus::Completed);
    assert_eq!(
        completed.evidence,
        vec!["prior evidence", "unverified: analysis passed"]
    );
}

#[test]
fn goal_resume_allows_paused_and_blocked_and_clears_blocked_reason() {
    // Resume state matrix: Paused -> Active and Blocked -> Active (clearing
    // blocked_reason); Active/Completed stay rejected.
    let g = goal_fixture();
    let paused = transition_goal(
        Some(&g),
        &g.id,
        g.revision,
        &GoalAction::Pause,
        None,
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    let resumed = transition_goal(
        Some(&paused),
        &paused.id,
        paused.revision,
        &GoalAction::Resume,
        None,
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(resumed.status, GoalStatus::Active);

    let blocked = transition_goal(
        Some(&resumed),
        &resumed.id,
        resumed.revision,
        &GoalAction::Block {
            reason: "waiting on upstream".into(),
        },
        None,
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(blocked.status, GoalStatus::Blocked);
    let resumed = transition_goal(
        Some(&blocked),
        &blocked.id,
        blocked.revision,
        &GoalAction::Resume,
        None,
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(resumed.status, GoalStatus::Active);
    assert_eq!(
        resumed.blocked_reason, None,
        "resume must clear blocked_reason"
    );

    // Active -> resume and Completed -> resume are both rejected.
    assert!(
        transition_goal(
            Some(&resumed),
            &resumed.id,
            resumed.revision,
            &GoalAction::Resume,
            None,
            Vec::new(),
        )
        .is_err()
    );
    let completed = transition_goal(
        Some(&resumed),
        &resumed.id,
        resumed.revision,
        &GoalAction::Complete,
        None,
        vec!["unverified: analysis passed".into()],
    )
    .unwrap()
    .unwrap();
    assert!(
        transition_goal(
            Some(&completed),
            &completed.id,
            completed.revision,
            &GoalAction::Resume,
            None,
            Vec::new(),
        )
        .is_err()
    );
}

#[test]
fn clear_tombstone_beats_older_snapshots_and_never_set_is_distinct() {
    // restore Some -> None = no current goal; the fold distinguishes
    // "never set" from "cleared" so the context can override.
    let g = goal_fixture();
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    // Never set: no GoalUpdated entries at all.
    agent.restore_history(vec![
        Message::User {
            content: "x".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    assert_eq!(agent.goal(), None);
    assert!(!agent.goal_cleared());
    assert!(
        !agent
            .context()
            .iter()
            .any(|m| matches!(m, Message::System { content } if content.contains("session goal")))
    );

    // Set then clear: newest entry is the tombstone -> no goal, cleared.
    agent.restore_history(vec![
        SessionEntry::GoalUpdated {
            goal: Some(g.clone()),
        },
        Message::User {
            content: "x".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        SessionEntry::GoalUpdated { goal: None },
    ]);
    assert_eq!(agent.goal(), None);
    assert!(agent.goal_cleared());
    let contexts = agent.context();
    assert!(contexts.iter().any(|m| {
        matches!(m, Message::System { content } if content.contains("none (cleared)"))
    }));
}

#[tokio::test]
async fn clear_after_compaction_overrides_summary_in_context_after_resume() {
    // create -> compact -> clear -> resume: the compaction summary mentions
    // the old goal, but the provider context must carry an explicit
    // "none (cleared)" override instead of the stale summary's goal.
    let g = goal_fixture();
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(
                    "The session's goal was to ship the goal system; it was later abandoned.                      The user then asked to continue with other work."
                        .into(),
                ),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.apply_entry(SessionEntry::GoalUpdated {
        goal: Some(g.clone()),
    });
    // Filler so the transcript is long enough to compact (the retained tail
    // is the last RETAIN_TAIL messages).
    for entry in filler_turns(12) {
        agent.push_entry(entry.into());
    }
    agent.push_entry(
        Message::User {
            content: "work on it".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    );
    agent.push_entry(
        Message::Assistant(AssistantMessage {
            content: Some("started".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    );
    agent.push_entry(
        Message::User {
            content: "continue".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    );
    agent.compact().await.unwrap();
    // The summary mentions the old goal (realistic stale compaction).
    let before_clear = agent.context();
    assert!(before_clear.iter().any(|m| {
        matches!(m, Message::User { content, .. } if content.contains("compacted summary"))
    }));
    // Clear, then simulate a resume: restore_history from the full log.
    let mut history = agent.history().to_vec();
    history.push(SessionEntry::GoalUpdated { goal: None });
    let mut resumed = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    resumed.restore_history(history);
    assert_eq!(resumed.goal(), None);
    assert!(resumed.goal_cleared());
    let after = resumed.context();
    // The override is a System message that appears BEFORE the compaction
    // summary (position 0 after the context prefix), so it wins over the
    // stale summary text.
    assert!(after.iter().any(|m| {
        matches!(m, Message::System { content } if content.contains("none (cleared)"))
    }));
    assert!(
        after
            .iter()
            .position(|m| {
                matches!(m, Message::System { content } if content.contains("none (cleared)"))
            })
            .map(|i| after[i + 1..].iter().any(|m| {
                matches!(m, Message::User { content, .. } if content.contains("compacted summary"))
            }))
            .unwrap_or(false),
        "the cleared override must precede the compaction summary: {after:?}"
    );
}

#[test]
fn fork_tombstone_inheritance_follows_boundary() {
    // Fork inheritance of clear tombstones:
    //  - clear BEFORE the fork boundary: the prefix keeps the tombstone, so
    //    the forked session has NO current goal;
    //  - clear AFTER the boundary: the prefix keeps the pre-clear snapshot,
    //    so the forked session keeps the old goal.
    let g = goal_fixture();
    let history = vec![
        Message::User {
            content: "do it".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("ok".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        SessionEntry::GoalUpdated {
            goal: Some(g.clone()),
        },
        Message::Assistant(AssistantMessage {
            content: Some("middle".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        SessionEntry::GoalUpdated { goal: None },
        Message::User {
            content: "more".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    // Default fork (last boundary = the final assistant message): the clear
    // tombstone (index 4) is inside the prefix -> no current goal.
    let prefix = fork_prefix(&history, None).unwrap();
    assert_eq!(
        Agent::fold_goal(&prefix),
        (None, true),
        "clear before the boundary must be inherited as cleared"
    );
    // Fork at the "middle" boundary (1-based 4 = 0-based 3), which sits
    // between the goal snapshot and the tombstone: the prefix keeps the
    // goal and excludes the later clear.
    let prefix = fork_prefix(&history, Some(4)).unwrap();
    assert_eq!(Agent::fold_goal(&prefix).0.unwrap().id, g.id);
    assert!(
        prefix
            .iter()
            .all(|e| !matches!(e, SessionEntry::GoalUpdated { goal: None })),
        "a clear after the boundary must not leak into the fork prefix"
    );
}

#[test]
fn usage_event_keeps_legacy_baseline_when_strict_context_observation_clears() {
    // Compatibility: Usage events retain their last actually reported
    // regular baseline; this is not a current exact context measurement.
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.set_event_handler(Box::new(move |event| sink.lock().unwrap().push(event)));
    agent.set_context_window(100);
    agent.apply_usage(
        Some(Usage {
            input_tokens: 80,
            ..Default::default()
        }),
        true,
    );
    assert!(agent.take_auto_compact_request());
    agent.apply_usage(None, true);
    assert_eq!(agent.context_usage(), (Some(100), None));
    assert!(!agent.take_auto_compact_request());
    agent.apply_usage(
        Some(Usage {
            input_tokens: 5,
            ..Default::default()
        }),
        false,
    );
    let usage: Vec<_> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Usage { context_input, .. } => Some(*context_input),
            _ => None,
        })
        .collect();
    assert_eq!(
        usage,
        vec![80, 80],
        "compaction must retain the legacy UI baseline"
    );
}

#[test]
fn context_usage_is_explicitly_fresh_and_compaction_does_not_replace_it() {
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    assert_eq!(agent.context_usage(), (None, None));
    agent.set_context_window(100);
    agent.apply_usage(
        Some(Usage {
            input_tokens: 0,
            ..Default::default()
        }),
        true,
    );
    assert_eq!(agent.context_usage(), (Some(100), Some(0)));
    agent.apply_usage(
        Some(Usage {
            input_tokens: 90,
            ..Default::default()
        }),
        false,
    );
    assert_eq!(agent.context_usage(), (Some(100), Some(0)));
    agent.apply_usage(None, true);
    assert_eq!(agent.context_usage(), (Some(100), None));
    agent.set_model(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        Some(200),
    );
    assert_eq!(agent.context_usage(), (Some(200), None));
}

#[test]
fn auto_compacted_resets_after_successful_compaction_and_retriggers_on_next_big_round() {
    // Regression for the permanent auto-compact lockout: a SUCCESSFUL
    // compaction keeps the pre-compaction baseline (refresh_context=false),
    // so `record_usage`'s 80% reset condition never fires while that stale
    // baseline stays ≥80% — without `clear_auto_compacted` the latch would
    // stay set forever and the run loop's auto-compact branch would be
    // permanently suppressed. Mirrors the runner's `compact_operation`
    // success path (apply_usage refresh=false + clear_auto_compacted) and
    // the next regular round's end-of-round evaluation.
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.set_context_window(1000);
    // Regular round at exactly 80% of the window: fires auto-compact.
    agent.apply_usage(
        Some(Usage {
            input_tokens: 800,
            ..Default::default()
        }),
        true,
    );
    assert!(agent.take_auto_compact_request());
    // Successful compaction: usage kept with refresh_context=false (the
    // stale baseline drives the UI "（压缩前）" annotation), then the latch
    // is cleared by the runner.
    agent.apply_usage(
        Some(Usage {
            input_tokens: 800,
            ..Default::default()
        }),
        false,
    );
    agent.clear_auto_compacted();
    // Next regular round: still ≥80% (the current turn has not turned the
    // page yet) — a second auto-compact must be eligible again.
    agent.apply_usage(
        Some(Usage {
            input_tokens: 850,
            ..Default::default()
        }),
        true,
    );
    assert!(
        agent.take_auto_compact_request(),
        "a successful compaction must not permanently suppress auto-compact"
    );
}

#[test]
fn auto_compacted_resets_after_successful_compaction_and_stays_silent_below_threshold() {
    // The debounce side: after the successful-compaction reset, a next
    // regular round whose fresh usage reflects the compacted real size
    // (<80% of the window) must NOT trigger auto-compact.
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.set_context_window(1000);
    agent.apply_usage(
        Some(Usage {
            input_tokens: 800,
            ..Default::default()
        }),
        true,
    );
    assert!(agent.take_auto_compact_request());
    agent.apply_usage(
        Some(Usage {
            input_tokens: 800,
            ..Default::default()
        }),
        false,
    );
    agent.clear_auto_compacted();
    // The round turned the page: the fresh baseline reflects the
    // post-compaction size.
    agent.apply_usage(
        Some(Usage {
            input_tokens: 100,
            ..Default::default()
        }),
        true,
    );
    assert!(!agent.take_auto_compact_request());
}

#[test]
fn compaction_reminder_is_projected_after_header_and_survives_context_rebuild() {
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.set_compaction_reminder("Keep delegation central.".into());
    let history = vec![SessionEntry::Compaction {
        summary: "summary text".into(),
        retained: vec![],
        current_prompt_at: None,
        no_current_prompt: false,
    }];
    agent.restore_history(history.clone());
    assert!(matches!(
        &agent.context()[0],
        Message::User { content, .. }
            if content == "[compacted summary of earlier conversation]\n\n[standing directive: Keep delegation central.]\n\nsummary text"
    ));

    agent.restore_history(history);
    assert!(matches!(
        &agent.context()[0],
        Message::User { content, .. }
            if content == "[compacted summary of earlier conversation]\n\n[standing directive: Keep delegation central.]\n\nsummary text"
    ));
}

#[test]
fn compaction_without_reminder_keeps_existing_projection_bytes() {
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    agent.restore_history(vec![SessionEntry::Compaction {
        summary: "summary text".into(),
        retained: vec![],
        current_prompt_at: None,
        no_current_prompt: false,
    }]);
    assert!(matches!(
        &agent.context()[0],
        Message::User { content, .. }
            if content == "[compacted summary of earlier conversation]\nsummary text"
    ));
}

#[test]
fn latest_read_output_result_stays_full_in_request_context() {
    let huge = "page ".repeat(PROJECTION_THRESHOLD);
    let mut agent = Agent::new(
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }),
        vec![],
    );
    let root = tempfile::tempdir().unwrap();
    let location = jsonl_location(root.path(), "latest-read-output", 0);
    agent.restore_located(
        vec![
            SessionEntry::Message {
                message: Message::Assistant(AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "id".into(),
                        name: "read_output".into(),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                }),
            },
            SessionEntry::Message {
                message: Message::Tool {
                    call_id: "id".into(),
                    name: "read_output".into(),
                    content: huge.clone(),
                    images: vec![],
                    is_error: false,
                    synthetic: false,
                    audios: Vec::new(),
                },
            },
        ],
        vec![Some(location.clone()), Some(location)],
    );
    let Message::Tool { content, .. } = &agent.context_request()[1] else {
        panic!("expected tool result")
    };
    assert_eq!(content, &huge);
}

#[test]
fn runtime_model_switch_replaces_window_and_invalidates_context_baseline() {
    let new_model = || {
        Box::new(ScriptedModel {
            replies: vec![],
            requests: Arc::new(Mutex::new(Vec::new())),
            delays: Default::default(),
        }) as Box<dyn Model>
    };
    let mut agent = Agent::new(new_model(), vec![]);

    agent.set_context_window(128_000);
    agent.apply_usage(
        Some(Usage {
            input_tokens: 110_000,
            output_tokens: 7,
            ..Default::default()
        }),
        true,
    );
    assert!(agent.take_auto_compact_request());
    let cumulative_input = agent.session_input_tokens;

    // A 128k baseline must not immediately trigger under a 32k profile.
    agent.set_model(new_model(), Some(32_000));
    assert_eq!(agent.last_context_input, None);
    assert_eq!(agent.session_input_tokens, cumulative_input);
    assert!(!agent.take_auto_compact_request());
    agent.apply_usage(
        Some(Usage {
            input_tokens: 25_599,
            ..Default::default()
        }),
        true,
    );
    assert!(!agent.take_auto_compact_request());
    agent.apply_usage(
        Some(Usage {
            input_tokens: 25_600,
            ..Default::default()
        }),
        true,
    );
    assert!(agent.take_auto_compact_request());

    // Likewise a 32k baseline cannot trigger under 128k; the new threshold
    // is evaluated only from usage reported by the new model.
    agent.set_model(new_model(), Some(128_000));
    assert_eq!(agent.last_context_input, None);
    assert!(!agent.take_auto_compact_request());
    agent.apply_usage(
        Some(Usage {
            input_tokens: 102_399,
            ..Default::default()
        }),
        true,
    );
    assert!(!agent.take_auto_compact_request());
    agent.apply_usage(
        Some(Usage {
            input_tokens: 102_400,
            ..Default::default()
        }),
        true,
    );
    assert!(agent.take_auto_compact_request());

    // Profiles without a context window disable this trigger, without
    // changing the session's cumulative accounting.
    let cumulative_input = agent.session_input_tokens;
    agent.set_model(new_model(), None);
    assert_eq!(agent.last_context_input, None);
    assert_eq!(agent.session_input_tokens, cumulative_input);
    assert!(!agent.take_auto_compact_request());
    agent.apply_usage(
        Some(Usage {
            input_tokens: 1_000_000,
            ..Default::default()
        }),
        true,
    );
    assert!(!agent.take_auto_compact_request());
}

/// Records the explicit `has_static_prefix` marker alongside the full message
/// list the Model boundary receives, so tests can prove the marker comes
/// structurally from `Agent::context_prefix` and never changes the list.
struct RecordedModelRequest {
    has_static_prefix: bool,
    messages: Vec<Message>,
}

struct PrefixRecordingModel {
    replies: Vec<AssistantMessage>,
    calls: Arc<Mutex<Vec<RecordedModelRequest>>>,
}

#[async_trait]
impl Model for PrefixRecordingModel {
    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        panic!("prefix-recording model must be called through complete_with_prefix")
    }

    async fn complete_with_prefix(
        &mut self,
        messages: &[Message],
        _: &[ToolSpec],
        has_static_prefix: bool,
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.calls.lock().unwrap().push(RecordedModelRequest {
            has_static_prefix,
            messages: messages.to_vec(),
        });
        Ok((self.replies.remove(0), None))
    }

    fn supports_vision(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn regular_requests_carry_static_prefix_structurally_across_goal_changes() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(PrefixRecordingModel {
            replies: vec![
                AssistantMessage {
                    content: Some("first".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("second".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            calls: calls.clone(),
        }),
        vec![],
    );
    agent.set_context_prefix("STATIC-PREFIX".into());
    let first_goal = goal_fixture();
    agent.apply_entry(SessionEntry::GoalUpdated {
        goal: Some(first_goal.clone()),
    });
    agent.complete_round(&[]).await.unwrap();

    let mut changed_goal = first_goal.clone();
    changed_goal.revision = 2;
    changed_goal.progress = "halfway".into();
    agent.apply_entry(SessionEntry::GoalUpdated {
        goal: Some(changed_goal),
    });
    agent.complete_round(&[]).await.unwrap();

    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    for call in calls.iter() {
        assert!(call.has_static_prefix);
        assert_eq!(call.messages.len(), 2);
        assert!(matches!(
            &call.messages[0],
            Message::System { content } if content == "STATIC-PREFIX"
        ));
        assert!(
            matches!(&call.messages[1], Message::System { content } if content.starts_with("[session goal]")),
            "the synthetic prefix stays first and the dynamic Goal follows as an ordinary System"
        );
    }
    // Dynamic Goal changes do not affect the first synthetic prefix item.
    assert!(matches!(
        &calls[0].messages[1],
        Message::System { content } if content.contains("ship the goal system")
    ));
    assert!(matches!(
        &calls[1].messages[1],
        Message::System { content } if content.contains("halfway")
    ));
    // The public canonical request still exposes the prefix in place.
    assert!(matches!(
        &agent.context_request()[0],
        Message::System { content } if content == "STATIC-PREFIX"
    ));
}

#[tokio::test]
async fn compaction_request_keeps_full_prefix_list_and_marker_without_goal() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(PrefixRecordingModel {
            replies: vec![AssistantMessage {
                content: Some("summary text".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            calls: calls.clone(),
        }),
        vec![],
    );
    agent.set_context_prefix("STATIC PREFIX".into());
    let mut history: Vec<SessionEntry> = vec![
        Message::User {
            content: "initial task".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    history.extend(
        tool_loop("compaction-prefix", 15)
            .into_iter()
            .map(Into::into),
    );
    agent.restore_history(history);
    let output = agent.prepare_compaction().await.unwrap();
    assert_eq!(output.summary, "summary text");
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].has_static_prefix);
    assert!(matches!(
        calls[0].messages.first(),
        Some(Message::System { content }) if content == "STATIC PREFIX"
    ));
    assert_eq!(
        calls[0]
            .messages
            .iter()
            .filter(|message| matches!(message, Message::System { .. }))
            .count(),
        1,
        "no Goal was set, so the synthetic prefix is the only System item"
    );
    assert!(matches!(
        calls[0].messages.last(),
        Some(Message::User { content, .. }) if content == COMPACTION_SUMMARY_PROMPT
    ));
}

#[tokio::test]
async fn forged_or_historical_system_messages_are_not_promoted_to_context_prefix() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(PrefixRecordingModel {
            replies: vec![
                AssistantMessage {
                    content: Some("one".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("two".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            calls: calls.clone(),
        }),
        vec![],
    );
    agent.restore_history(vec![
        SessionEntry::Message {
            message: Message::System {
                content: "STATIC PREFIX".into(),
            },
        },
        SessionEntry::Message {
            message: Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            },
        },
    ]);
    agent.complete_round(&[]).await.unwrap();
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(
            !calls[0].has_static_prefix,
            "no Agent::context_prefix was set"
        );
        assert!(matches!(
            &calls[0].messages[0],
            Message::System { content } if content == "STATIC PREFIX"
        ));
    }

    agent.set_context_prefix("STATIC PREFIX".into());
    agent.complete_round(&[]).await.unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].has_static_prefix);
    assert_eq!(
        calls[1].messages.len(),
        3,
        "synthetic prefix, historical System, and user all stay in the full list"
    );
    assert!(matches!(
        &calls[1].messages[0],
        Message::System { content } if content == "STATIC PREFIX"
    ));
    assert!(matches!(
        &calls[1].messages[1],
        Message::System { content } if content == "STATIC PREFIX"
    ));
    assert!(matches!( &calls[1].messages[2], Message::User { content, .. } if content == "hello"));
}

#[tokio::test]
async fn image_rejection_notice_keeps_static_prefix_first_and_marked() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(PrefixRecordingModel {
            replies: vec![AssistantMessage {
                content: Some("ok".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            calls: calls.clone(),
        }),
        vec![],
    );
    agent.set_context_prefix("STATIC PREFIX".into());
    agent.restore_history(vec![
        Message::User {
            content: "look".into(),
            images: vec![ImagePart {
                hash: "rejected".into(),
                mime: "image/png".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]);
    agent.omit_images(["rejected".to_string()]);
    agent.complete_round(&[]).await.unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].has_static_prefix);
    assert!(matches!(
        calls[0].messages.first(),
        Some(Message::System { content }) if content == "STATIC PREFIX"
    ));
    assert!(matches!(
        calls[0].messages.last(),
        Some(Message::User { content, .. }) if content.starts_with("[image request recovery]")
    ));
    assert_eq!(
        calls[0]
            .messages
            .iter()
            .filter(|message| matches!(message, Message::System { content } if content == "STATIC PREFIX"))
            .count(),
        1
    );
}

// ---- Audio attachments (user-selected files) ----

/// Minimal mono PCM16 WAV header + `samples` zero samples at `sample_rate`.
fn test_wav_pcm16(sample_rate: u32, samples: usize) -> Vec<u8> {
    test_wav_with_bits(sample_rate, samples, 16)
}

fn test_wav_with_bits(sample_rate: u32, samples: usize, bits: u16) -> Vec<u8> {
    test_wav_meta(sample_rate, 1, bits, samples)
}

/// WAV with explicit channel count / bit depth / frames-per-channel.
fn test_wav_meta(sample_rate: u32, channels: u16, bits: u16, frames: usize) -> Vec<u8> {
    let block_align = channels * bits / 8;
    let data_len = (frames * block_align as usize) as u32;
    let byte_rate = sample_rate * u32::from(block_align);
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.resize(44 + data_len as usize, 0);
    out
}

/// `frames` copies of an MPEG-2 Layer III 8 kbps / 22.05 kHz STEREO frame:
/// 26 bytes, 576 samples/frame, decoded PCM16 = 2304 bytes/frame.
fn test_mp3_mpeg2_stereo_frames(frames: usize) -> Vec<u8> {
    let mut frame = vec![0u8; 26];
    frame[0] = 0xFF;
    frame[1] = 0xF3; // MPEG-2, Layer III, protection bit set
    frame[2] = 0x10; // bitrate index 1 = 8 kbps, sample-rate index 0 (22.05 kHz)
    frame[3] = 0x00; // stereo
    let mut out = Vec::with_capacity(26 * frames);
    for _ in 0..frames {
        out.extend_from_slice(&frame);
    }
    out
}

/// `frames` copies of a valid MPEG-1 Layer III 128 kbps / 44.1 kHz frame.
fn test_mp3_frames(frames: usize) -> Vec<u8> {
    let mut frame = vec![0u8; 417];
    frame[0] = 0xFF;
    frame[1] = 0xFB;
    frame[2] = 0x90;
    frame[3] = 0x00;
    let mut out = Vec::with_capacity(417 * frames);
    for _ in 0..frames {
        out.extend_from_slice(&frame);
    }
    out
}

#[test]
fn inspect_audio_parses_wav_and_mp3_and_rejects_bad_containers() {
    let wav = test_wav_pcm16(8000, 800); // 0.1s mono 16-bit = 1600 bytes
    let info = inspect_audio(&wav, "audio/wav").unwrap();
    assert_eq!(info.mime, "audio/wav");
    assert!((info.duration_secs - 0.1).abs() < 1e-6);
    assert_eq!(info.decoded_bytes(), 1600);

    // 2 MPEG-1 Layer III frames: 2 * 1152 samples at 44.1 kHz, stereo
    // decoded PCM16 = 2304 samples * 2 channels * 2 bytes.
    let mp3 = test_mp3_frames(2);
    let info = inspect_audio(&mp3, "audio/mpeg").unwrap();
    assert_eq!(info.mime, "audio/mpeg");
    assert!((info.duration_secs - 2304.0 / 44100.0).abs() < 1e-6);
    assert_eq!(info.decoded_bytes(), 2304 * 2 * 2);

    // Claimed MIME must match the real container.
    assert!(inspect_audio(&wav, "audio/mpeg").is_err());
    assert!(inspect_audio(&mp3, "audio/wav").is_err());
    assert!(inspect_audio(&wav, "audio/ogg").is_err());
    // Truncated / malformed headers are rejected.
    assert!(inspect_audio(&wav[..10], "audio/wav").is_err());
    let mut bad_riff = wav.clone();
    bad_riff[0] = b'X';
    assert!(inspect_audio(&bad_riff, "audio/wav").is_err());
    let mut truncated = test_mp3_frames(1);
    truncated.truncate(200);
    assert!(inspect_audio(&truncated, "audio/mpeg").is_err());
    assert!(inspect_audio(b"not audio", "audio/mpeg").is_err());
}

#[test]
fn audio_decoded_pcm_bytes_uses_real_wav_and_mp3_metadata() {
    // 48 kHz stereo 16-bit 1s WAV: 192000 stored bytes, decoded PCM16 =
    // 48000 frames * 2 channels * 2 bytes = 192000 (a 24 kHz mono estimate
    // would report only 48000 — 4x under).
    let wav48 = test_wav_meta(48_000, 2, 16, 48_000);
    let info = inspect_audio(&wav48, "audio/wav").unwrap();
    assert!((info.duration_secs - 1.0).abs() < 1e-6);
    assert_eq!(info.decoded_bytes(), 192_000);

    // 48 kHz stereo 8-bit 1s WAV: 96000 stored bytes but 16-bit decoded PCM
    // is 192000, so an 8-bit clip is never undercounted below its PCM16
    // expansion.
    let wav48_8 = test_wav_meta(48_000, 2, 8, 48_000);
    let info = inspect_audio(&wav48_8, "audio/wav").unwrap();
    assert_eq!(info.decoded_bytes(), 192_000);

    // 8 kHz mono 8-bit 1s WAV: decoded PCM16 = 8000 * 1 * 2 = 16000.
    let wav8_8 = test_wav_meta(8_000, 1, 8, 8_000);
    let info = inspect_audio(&wav8_8, "audio/wav").unwrap();
    assert_eq!(info.decoded_bytes(), 16_000);

    // 24-bit stereo 48 kHz 1s WAV keeps the larger stored byte count
    // (288000) rather than undercounting it.
    let wav24 = test_wav_meta(48_000, 2, 24, 48_000);
    let info = inspect_audio(&wav24, "audio/wav").unwrap();
    assert_eq!(info.decoded_bytes(), 288_000);

    // MPEG-2 Layer III 22.05 kHz stereo 8 kbps frame: 576 samples * 2 ch *
    // 2 bytes = 2304 decoded PCM16 bytes per frame (a 24 kHz mono estimate
    // would report ~1254).
    let mp3 = test_mp3_mpeg2_stereo_frames(1);
    let info = inspect_audio(&mp3, "audio/mpeg").unwrap();
    assert_eq!(info.decoded_bytes(), 2304);
    assert!((info.duration_secs - 576.0 / 22_050.0).abs() < 1e-6);
}

#[test]
fn audio_store_roundtrips_verifies_hash_and_rejects_tampering() {
    let temp = tempfile::tempdir().unwrap();
    let wav = test_wav_pcm16(8000, 80);
    let hash = store_audio_bytes(temp.path(), &wav).unwrap();
    assert_eq!(hash, audio_sha256(&wav));
    assert_eq!(load_audio_bytes(Some(temp.path()), &hash).unwrap(), wav);
    // Idempotent re-store of identical bytes keeps the same entry.
    assert_eq!(store_audio_bytes(temp.path(), &wav).unwrap(), hash);

    // Uppercase / non-hex / wrong-length hashes never resolve.
    assert!(load_audio_bytes(Some(temp.path()), &hash.to_uppercase()).is_none());
    assert!(load_audio_bytes(Some(temp.path()), "../etc/passwd").is_none());
    assert!(load_audio_bytes(Some(temp.path()), &hash[..63]).is_none());
    // A tampered entry fails its content-address check.
    std::fs::write(temp.path().join(&hash), b"tampered").unwrap();
    assert!(load_audio_bytes(Some(temp.path()), &hash).is_none());
    // No store at all degrades to None instead of panicking.
    assert!(load_audio_bytes(None, &hash).is_none());
}

#[test]
fn attach_audio_from_path_rejects_unsupported_extension_and_bad_container() {
    let temp = tempfile::tempdir().unwrap();
    let txt = temp.path().join("note.txt");
    std::fs::write(&txt, b"hello").unwrap();
    let error = attach_audio_from_path(txt.to_str().unwrap()).unwrap_err();
    assert!(error.contains("unsupported audio type"), "{error}");

    let bad = temp.path().join("bad.wav");
    std::fs::write(&bad, b"not a wav").unwrap();
    let error = attach_audio_from_path(bad.to_str().unwrap()).unwrap_err();
    assert!(error.contains("invalid audio"), "{error}");

    // An over-20-minute clip is rejected before any store write.
    let long = temp.path().join("long.wav");
    std::fs::write(&long, test_wav_with_bits(8000, 9_600_001, 8)).unwrap();
    let error = attach_audio_from_path(long.to_str().unwrap()).unwrap_err();
    assert!(error.contains("20-minute limit"), "{error}");
}

#[test]
fn audio_part_wire_format_maps_only_whitelisted_mimes() {
    let wav = AudioPart {
        hash: "a".repeat(64),
        mime: "audio/wav".into(),
        format: Some("audio/wav".into()),
    };
    assert_eq!(wav.wire_format(), Some("audio/wav"));
    // Missing format falls back to the MIME mapping.
    let mp3 = AudioPart {
        hash: "b".repeat(64),
        mime: "audio/mpeg".into(),
        format: None,
    };
    assert_eq!(mp3.wire_format(), Some("audio/mpeg"));
    // A forged format outside the whitelist is ignored, then the MIME is
    // checked; both invalid => None.
    let forged = AudioPart {
        hash: "c".repeat(64),
        mime: "audio/ogg".into(),
        format: Some("audio/pcm".into()),
    };
    assert_eq!(forged.wire_format(), None);
}

#[test]
fn legacy_user_message_json_without_audios_still_loads() {
    let old: Message =
        serde_json::from_value(json!({"User": {"content": "legacy", "images": []}})).unwrap();
    match old {
        Message::User {
            content,
            images,
            audios,
            ..
        } => {
            assert_eq!(content, "legacy");
            assert!(images.is_empty());
            assert!(audios.is_empty());
        }
        _ => panic!("expected a user message"),
    }
    // New references serialize as hash + MIME + format only (never bytes).
    let value = serde_json::to_value(Message::User {
        content: "listen".into(),
        images: vec![],
        audios: vec![AudioPart {
            hash: "d".repeat(64),
            mime: "audio/wav".into(),
            format: Some("audio/wav".into()),
        }],
        videos: Vec::new(),
    })
    .unwrap();
    assert_eq!(
        value,
        json!({"User": {"content": "listen", "audios": [{
            "hash": "d".repeat(64), "mime": "audio/wav", "format": "audio/wav"
        }]}})
    );
    // A text-only message keeps the historical shape (no `audios` key).
    let plain = serde_json::to_value(Message::User {
        content: "plain".into(),
        images: vec![],
        audios: vec![],
        videos: Vec::new(),
    })
    .unwrap();
    assert_eq!(plain, json!({"User": {"content": "plain"}}));
}

#[test]
fn audio_gate_requires_an_audio_capable_wire() {
    let messages = [Message::User {
        content: "listen".into(),
        images: vec![],
        audios: vec![AudioPart {
            hash: "e".repeat(64),
            mime: "audio/wav".into(),
            format: Some("audio/wav".into()),
        }],
        videos: Vec::new(),
    }];
    let error = ensure_audio_supported("chat-model", false, &messages).unwrap_err();
    assert!(format!("{error:#}").contains("chat-model does not support audio input"));
    ensure_audio_supported("chat-model", true, &messages).unwrap();
    let text_only = [Message::User {
        content: "hi".into(),
        images: vec![],
        audios: vec![],
        videos: Vec::new(),
    }];
    ensure_audio_supported("chat-model", false, &text_only).unwrap();
}

// ── tool audio / video capability gating ─────────────────────────────

fn media_audio_part(hash: &str) -> AudioPart {
    AudioPart {
        hash: hash.into(),
        mime: "audio/wav".into(),
        format: Some("audio/wav".into()),
    }
}

fn media_video_part(hash: &str) -> crate::video::VideoPart {
    crate::video::VideoPart {
        hash: hash.into(),
        mime: "video/mp4".into(),
    }
}

struct MediaScriptedModel {
    replies: Vec<AssistantMessage>,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
    tool_names: Arc<Mutex<Vec<Vec<String>>>>,
    audio: bool,
    vision: bool,
}

#[async_trait]
impl Model for MediaScriptedModel {
    async fn complete(
        &mut self,
        messages: &[Message],
        tools: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.requests.lock().unwrap().push(messages.to_vec());
        self.tool_names
            .lock()
            .unwrap()
            .push(tools.iter().map(|tool| tool.name.clone()).collect());
        Ok((self.replies.remove(0), None))
    }

    fn supports_audio(&self) -> bool {
        self.audio
    }

    fn supports_vision(&self) -> bool {
        self.vision
    }
}

struct AudioProducerTool {
    reads: Arc<Mutex<usize>>,
    videos_seen: Option<Arc<Mutex<Vec<Vec<crate::video::VideoPart>>>>>,
}

#[async_trait]
impl Tool for AudioProducerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_audio".into(),
            description: "audio marker".into(),
            parameters: json!({"type": "object"}),
        }
    }

    fn requires_audio(&self) -> bool {
        true
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        *self.reads.lock().unwrap() += 1;
        Ok(ToolOutput {
            content: "[audio read: clip.wav]".into(),
            images: Vec::new(),
            audios: vec![media_audio_part("audhash")],
            background_started: false,
        })
    }

    async fn execute_with_media(
        &self,
        arguments: Value,
        _images: &[ImagePart],
        videos: &[crate::video::VideoPart],
    ) -> Result<ToolOutput, String> {
        if let Some(seen) = &self.videos_seen {
            seen.lock().unwrap().push(videos.to_vec());
        }
        self.execute(arguments).await
    }
}

struct VideoProducerTool {
    reads: Arc<Mutex<usize>>,
    videos_seen: Arc<Mutex<Vec<Vec<crate::video::VideoPart>>>>,
}

#[async_trait]
impl Tool for VideoProducerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_video".into(),
            description: "video marker".into(),
            parameters: json!({"type": "object"}),
        }
    }

    fn requires_vision(&self) -> bool {
        true
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        *self.reads.lock().unwrap() += 1;
        Ok(ToolOutput::text("[video read]"))
    }

    async fn execute_with_media(
        &self,
        arguments: Value,
        _images: &[ImagePart],
        videos: &[crate::video::VideoPart],
    ) -> Result<ToolOutput, String> {
        self.videos_seen.lock().unwrap().push(videos.to_vec());
        self.execute(arguments).await
    }
}

#[tokio::test]
async fn audio_and_vision_tools_follow_current_model_capabilities() {
    let audio_reads = Arc::new(Mutex::new(0usize));
    let video_reads = Arc::new(Mutex::new(0usize));
    let make = |audio: bool, vision: bool| {
        Agent::new(
            Box::new(MediaScriptedModel {
                replies: Vec::new(),
                requests: Arc::new(Mutex::new(Vec::new())),
                tool_names: Arc::new(Mutex::new(Vec::new())),
                audio,
                vision,
            }),
            vec![
                Box::new(AudioProducerTool {
                    reads: audio_reads.clone(),
                    videos_seen: None,
                }),
                Box::new(VideoProducerTool {
                    reads: video_reads.clone(),
                    videos_seen: Arc::new(Mutex::new(Vec::new())),
                }),
            ],
        )
    };

    let mut none = make(false, false);
    let specs = none.tool_specs();
    assert!(specs.iter().all(|spec| spec.name != "read_audio"));
    assert!(specs.iter().all(|spec| spec.name != "read_video"));
    let audio_error = none
        .execute_tool(&call("c-a", "read_audio", "{}"))
        .await
        .unwrap_err();
    assert!(audio_error.contains("audio input"), "{audio_error}");
    let vision_error = none
        .execute_tool(&call("c-v", "read_video", "{}"))
        .await
        .unwrap_err();
    assert!(vision_error.contains("image input"), "{vision_error}");
    assert_eq!(*audio_reads.lock().unwrap(), 0);
    assert_eq!(*video_reads.lock().unwrap(), 0);

    let mut audio_only = make(true, false);
    let names: Vec<String> = audio_only
        .tool_specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert_eq!(names, vec!["read_audio".to_owned()]);
    let output = audio_only
        .execute_tool(&call("c-a2", "read_audio", "{}"))
        .await
        .unwrap();
    assert_eq!(output.audios, vec![media_audio_part("audhash")]);

    let mut vision_only = make(false, true);
    let names: Vec<String> = vision_only
        .tool_specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert_eq!(names, vec!["read_video".to_owned()]);
    vision_only
        .execute_tool(&call("c-v2", "read_video", "{}"))
        .await
        .unwrap();
    assert_eq!(*audio_reads.lock().unwrap(), 1);
    assert_eq!(*video_reads.lock().unwrap(), 1);
}

#[tokio::test]
async fn direct_run_tool_schema_follows_current_model() {
    for (audio, vision, expect_audio, expect_video) in [
        (false, false, false, false),
        (true, false, true, false),
        (false, true, false, true),
        (true, true, true, true),
    ] {
        let names = Arc::new(Mutex::new(Vec::new()));
        let mut agent = Agent::new(
            Box::new(MediaScriptedModel {
                replies: vec![AssistantMessage {
                    content: Some("ok".into()),
                    tool_calls: vec![],
                    reasoning: None,
                }],
                requests: Arc::new(Mutex::new(Vec::new())),
                tool_names: names.clone(),
                audio,
                vision,
            }),
            vec![
                Box::new(AudioProducerTool {
                    reads: Arc::new(Mutex::new(0)),
                    videos_seen: None,
                }),
                Box::new(VideoProducerTool {
                    reads: Arc::new(Mutex::new(0)),
                    videos_seen: Arc::new(Mutex::new(Vec::new())),
                }),
            ],
        );
        assert_eq!(agent.run("hi".into()).await.unwrap(), "ok");
        let calls = names.lock().unwrap();
        assert_eq!(
            calls[0].iter().any(|name| name == "read_audio"),
            expect_audio,
            "audio={audio} vision={vision}: {:?}",
            calls[0]
        );
        assert_eq!(
            calls[0].iter().any(|name| name == "read_video"),
            expect_video,
            "audio={audio} vision={vision}: {:?}",
            calls[0]
        );
    }
}

#[test]
fn strip_audio_degrades_tool_clips_with_hash_and_keeps_user_audio() {
    let mut messages = vec![
        Message::User {
            content: "listen".into(),
            images: vec![],
            audios: vec![media_audio_part("userhash")],
            videos: vec![],
        },
        Message::Tool {
            call_id: "c".into(),
            name: "read_audio".into(),
            content: "[audio read: clip.wav]".into(),
            images: vec![],
            audios: vec![media_audio_part("toolhash1"), media_audio_part("toolhash2")],
            is_error: false,
            synthetic: false,
        },
    ];
    strip_audio(&mut messages);
    match &messages[0] {
        Message::User { audios, .. } => {
            assert_eq!(audios.as_slice(), [media_audio_part("userhash")])
        }
        _ => panic!("expected user message"),
    }
    match &messages[1] {
        Message::Tool {
            content, audios, ..
        } => {
            assert!(audios.is_empty());
            assert!(content.contains("toolhash1"), "{content}");
            assert!(content.contains("toolhash2"), "{content}");
            assert!(
                content.contains("does not support audio input"),
                "{content}"
            );
            assert!(content.contains("已跳过附加"), "{content}");
        }
        _ => panic!("expected tool message"),
    }
    // User audio keeps #136 strict rejection semantics.
    let error = ensure_audio_supported("chat-model", false, &messages).unwrap_err();
    assert!(format!("{error:#}").contains("does not support audio input"));
    // The stripped tool copy alone passes the same gate.
    let tool_only = [messages.pop().unwrap()];
    ensure_audio_supported("chat-model", false, &tool_only).unwrap();
}

#[test]
fn ensure_audio_supported_checks_tool_audio_and_keeps_user_audio_strict() {
    let audio_message = Message::Tool {
        call_id: "c".into(),
        name: "read_audio".into(),
        content: "[audio read]".into(),
        images: vec![],
        audios: vec![media_audio_part("toolhash")],
        is_error: false,
        synthetic: false,
    };
    let error = ensure_audio_supported("chat-model", false, std::slice::from_ref(&audio_message))
        .unwrap_err();
    assert!(format!("{error:#}").contains("chat-model does not support audio input"));
    ensure_audio_supported("audio-model", true, &[audio_message]).unwrap();
    let user = [Message::User {
        content: "listen".into(),
        images: vec![],
        audios: vec![media_audio_part("userhash")],
        videos: vec![],
    }];
    let error = ensure_audio_supported("chat-model", false, &user).unwrap_err();
    assert!(format!("{error:#}").contains("chat-model does not support audio input"));
}

#[test]
fn tool_audios_and_user_videos_serde_are_backward_compatible() {
    let hash = "e".repeat(64);
    let audio = media_audio_part(&hash);
    let video = media_video_part("video-hash");
    let tool = Message::Tool {
        call_id: "c".into(),
        name: "read_audio".into(),
        content: "[audio read]".into(),
        images: vec![],
        audios: vec![audio.clone()],
        is_error: false,
        synthetic: false,
    };
    let value = serde_json::to_value(&tool).unwrap();
    assert_eq!(value["Tool"]["audios"][0]["hash"], hash);
    let round: Message = serde_json::from_value(value).unwrap();
    assert_eq!(round, tool);
    let legacy: Message = serde_json::from_value(json!({"Tool": {
        "call_id": "c",
        "name": "read_audio",
        "content": "x",
        "images": [],
        "is_error": false,
        "synthetic": false
    }}))
    .unwrap();
    assert!(matches!(legacy, Message::Tool { audios, .. } if audios.is_empty()));
    let plain = serde_json::to_value(Message::Tool {
        call_id: "c".into(),
        name: "echo".into(),
        content: "x".into(),
        images: vec![],
        audios: vec![],
        is_error: false,
        synthetic: false,
    })
    .unwrap();
    assert!(plain["Tool"].get("audios").is_none());

    let user = Message::User {
        content: "watch".into(),
        images: vec![],
        audios: vec![],
        videos: vec![video.clone()],
    };
    let value = serde_json::to_value(&user).unwrap();
    assert_eq!(value["User"]["videos"][0]["hash"], "video-hash");
    assert_eq!(value["User"]["videos"][0]["mime"], "video/mp4");
    let round: Message = serde_json::from_value(value).unwrap();
    assert_eq!(round, user);
    let legacy: Message = serde_json::from_value(json!({"User": {"content": "legacy"}})).unwrap();
    assert!(matches!(legacy, Message::User { videos, .. } if videos.is_empty()));
    let plain = serde_json::to_value(Message::User {
        content: "plain".into(),
        images: vec![],
        audios: vec![],
        videos: vec![],
    })
    .unwrap();
    assert!(plain["User"].get("videos").is_none());

    let event_plain = serde_json::to_value(AgentEvent::ToolResult {
        is_error: false,
        content: "ok".into(),
        images: vec![],
        audios: vec![],
        call_id: None,
    })
    .unwrap();
    assert!(event_plain["data"].get("audios").is_none());
    let event_audio = serde_json::to_value(AgentEvent::ToolResult {
        is_error: false,
        content: "ok".into(),
        images: vec![],
        audios: vec![audio],
        call_id: None,
    })
    .unwrap();
    assert_eq!(event_audio["data"]["audios"][0]["hash"], hash);
    let prompt_plain = serde_json::to_value(AgentEvent::UserPrompt {
        text: "hi".into(),
        images: vec![],
        audios: vec![],
        videos: vec![],
    })
    .unwrap();
    assert!(prompt_plain["data"].get("videos").is_none());
    let prompt_video = serde_json::to_value(AgentEvent::UserPrompt {
        text: "watch".into(),
        images: vec![],
        audios: vec![],
        videos: vec![video],
    })
    .unwrap();
    assert_eq!(prompt_video["data"]["videos"][0]["hash"], "video-hash");
}

#[tokio::test]
async fn direct_run_commits_tool_audio_and_strips_non_audio_request_copies() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(MediaScriptedModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![call("c-audio", "read_audio", "{}")],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("final".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            requests: requests.clone(),
            tool_names: Arc::new(Mutex::new(Vec::new())),
            audio: true,
            vision: false,
        }),
        vec![Box::new(AudioProducerTool {
            reads: Arc::new(Mutex::new(0)),
            videos_seen: None,
        })],
    );
    let captured = events.clone();
    agent.set_event_handler(Box::new(move |event| captured.lock().unwrap().push(event)));
    assert_eq!(agent.run("listen".into()).await.unwrap(), "final");
    assert!(agent.history().iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool { audios, .. }
        } if *audios == vec![media_audio_part("audhash")]
    )));
    assert!(events.lock().unwrap().iter().any(|event| matches!(
        event,
        AgentEvent::ToolResult { audios, is_error: false, .. }
            if *audios == vec![media_audio_part("audhash")]
    )));
    {
        let calls = requests.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[1].iter().any(|message| matches!(
            message,
            Message::Tool { audios, .. } if *audios == vec![media_audio_part("audhash")]
        )));
    }

    // The same history on a non-audio model: history keeps the reference,
    // while the request copy replaces it with hash-bearing text.
    let non_audio_requests = Arc::new(Mutex::new(Vec::new()));
    let restored: Vec<SessionEntry> = agent
        .history()
        .iter()
        .filter(|entry| matches!(entry, SessionEntry::Message { .. }))
        .cloned()
        .collect();
    let mut non_audio = Agent::new(
        Box::new(MediaScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("ok".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: non_audio_requests.clone(),
            tool_names: Arc::new(Mutex::new(Vec::new())),
            audio: false,
            vision: false,
        }),
        vec![],
    );
    non_audio.restore_history(restored);
    assert_eq!(non_audio.run("next".into()).await.unwrap(), "ok");
    {
        let calls = non_audio_requests.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].iter().all(|message| !matches!(
            message,
            Message::Tool { audios, .. } if !audios.is_empty()
        )));
        assert!(calls[0].iter().any(|message| matches!(
            message,
            Message::Tool { content, .. }
                if content.contains("audhash") && content.contains("not support audio input")
        )));
    }
    assert!(non_audio.history().iter().any(|entry| matches!(
        entry,
        SessionEntry::Message {
            message: Message::Tool { audios, .. }
        } if *audios == vec![media_audio_part("audhash")]
    )));
}

#[tokio::test]
async fn non_audio_compaction_strips_request_audio_but_keeps_retained_audio() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(MediaScriptedModel {
            replies: vec![AssistantMessage {
                content: Some(
                    "Summary of an earlier audio-bearing tool result in the retained tail.".into(),
                ),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            tool_names: Arc::new(Mutex::new(Vec::new())),
            audio: false,
            vision: false,
        }),
        vec![],
    );
    let mut history = vec![
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call("old", "read_audio", "{}")],
            reasoning: None,
        }),
        Message::Tool {
            call_id: "old".into(),
            name: "read_audio".into(),
            content: "[audio read: old.wav]".into(),
            images: vec![],
            audios: vec![media_audio_part("beef")],
            is_error: false,
            synthetic: false,
        },
        Message::Assistant(AssistantMessage {
            content: Some("early answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
    ];
    history.extend(filler_turns(10));
    history.push(Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: vec![call("new", "read_audio", "{}")],
        reasoning: None,
    }));
    history.push(Message::Tool {
        call_id: "new".into(),
        name: "read_audio".into(),
        content: "[audio read: new.wav]".into(),
        images: vec![],
        audios: vec![media_audio_part("cafe")],
        is_error: false,
        synthetic: false,
    });
    agent.restore_history(history.into_iter().map(Into::into).collect());
    agent.compact().await.unwrap();
    {
        let calls = requests.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].iter().all(|message| !matches!(
            message,
            Message::Tool { audios, .. } if !audios.is_empty()
        )));
    }
    let compaction = agent
        .history()
        .iter()
        .find_map(|entry| match entry {
            SessionEntry::Compaction { retained, .. } => Some(retained),
            _ => None,
        })
        .expect("compaction entry");
    assert!(compaction.iter().any(|message| matches!(
        message,
        Message::Tool { audios, .. } if audios.contains(&media_audio_part("cafe"))
    )));
}

#[tokio::test]
async fn request_copy_video_hints_use_shared_numbering_and_tool_snapshot() {
    let a = media_video_part("va");
    let b = media_video_part("vb");
    let c = media_video_part("vc");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let video_seen = Arc::new(Mutex::new(Vec::new()));
    let audio_seen = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(MediaScriptedModel {
            replies: vec![
                AssistantMessage {
                    content: None,
                    tool_calls: vec![
                        call("v1", "read_video", "{}"),
                        call("a1", "read_audio", "{}"),
                    ],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            requests: requests.clone(),
            tool_names: Arc::new(Mutex::new(Vec::new())),
            audio: true,
            vision: true,
        }),
        vec![
            Box::new(VideoProducerTool {
                reads: Arc::new(Mutex::new(0)),
                videos_seen: video_seen.clone(),
            }),
            Box::new(AudioProducerTool {
                reads: Arc::new(Mutex::new(0)),
                videos_seen: Some(audio_seen.clone()),
            }),
        ],
    );
    agent.restore_history(vec![
        Message::User {
            content: "clip one".into(),
            images: vec![],
            audios: vec![],
            videos: vec![a.clone(), b.clone()],
        }
        .into(),
        Message::User {
            content: "clip two".into(),
            images: vec![],
            audios: vec![],
            videos: vec![c.clone()],
        }
        .into(),
    ]);
    assert_eq!(agent.run("look".into()).await.unwrap(), "done");
    {
        let calls = requests.lock().unwrap();
        assert!(!calls.is_empty());
        let users: Vec<&str> = calls[0]
            .iter()
            .filter_map(|message| match message {
                Message::User { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        let clip_one = users
            .iter()
            .find(|content| content.starts_with("clip one"))
            .expect("clip one request copy");
        assert!(clip_one.contains("read_video(video:1)"), "{clip_one}");
        assert!(clip_one.contains("read_audio(video:1)"), "{clip_one}");
        assert!(clip_one.contains("read_video(video:2)"), "{clip_one}");
        assert!(clip_one.contains("read_audio(video:2)"), "{clip_one}");
        assert!(
            clip_one.contains("va") && clip_one.contains("vb"),
            "{clip_one}"
        );
        assert!(
            clip_one.contains("not automatically understood"),
            "{clip_one}"
        );
        let clip_two = users
            .iter()
            .find(|content| content.starts_with("clip two"))
            .expect("clip two request copy");
        assert!(clip_two.contains("read_video(video:3)"), "{clip_two}");
        assert!(clip_two.contains("vc"), "{clip_two}");
    }
    let expected = vec![a, b, c];
    assert_eq!(*video_seen.lock().unwrap(), vec![expected.clone()]);
    assert_eq!(*audio_seen.lock().unwrap(), vec![expected]);
    // Persisted history text is never polluted by the request-copy hint.
    let persisted: Vec<&str> = agent
        .history()
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message {
                message: Message::User { content, .. },
            } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(persisted, vec!["clip one", "clip two", "look"]);
    assert!(
        persisted
            .iter()
            .all(|content| !content.contains("[video attachments")),
        "persisted prompt text must stay free of the request-copy hint"
    );
}

#[tokio::test]
async fn video_hints_state_audio_only_and_unavailable_capabilities() {
    let video = media_video_part("video-hash");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut audio_only = Agent::new(
        Box::new(MediaScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("ok".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            tool_names: Arc::new(Mutex::new(Vec::new())),
            audio: true,
            vision: false,
        }),
        vec![Box::new(AudioProducerTool {
            reads: Arc::new(Mutex::new(0)),
            videos_seen: None,
        })],
    );
    audio_only.restore_history(vec![
        Message::User {
            content: "watch".into(),
            images: vec![],
            audios: vec![],
            videos: vec![video.clone()],
        }
        .into(),
    ]);
    audio_only.run("go".into()).await.unwrap();
    {
        let calls = requests.lock().unwrap();
        let content = calls[0]
            .iter()
            .find_map(|message| match message {
                Message::User { content, .. } if content.starts_with("watch") => Some(content),
                _ => None,
            })
            .expect("annotated video user message");
        assert!(content.contains("read_audio(video:1)"), "{content}");
        assert!(
            content.contains("Frame inspection is unavailable"),
            "{content}"
        );
        assert!(
            content.contains("not automatically understood"),
            "{content}"
        );
        assert!(!content.contains("call read_video"), "{content}");
    }

    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut unavailable = Agent::new(
        Box::new(MediaScriptedModel {
            replies: vec![AssistantMessage {
                content: Some("ok".into()),
                tool_calls: vec![],
                reasoning: None,
            }],
            requests: requests.clone(),
            tool_names: Arc::new(Mutex::new(Vec::new())),
            audio: false,
            vision: false,
        }),
        vec![],
    );
    unavailable.restore_history(vec![
        Message::User {
            content: "watch".into(),
            images: vec![],
            audios: vec![],
            videos: vec![video],
        }
        .into(),
    ]);
    unavailable.run("go".into()).await.unwrap();
    {
        let calls = requests.lock().unwrap();
        let content = calls[0]
            .iter()
            .find_map(|message| match message {
                Message::User { content, .. } if content.starts_with("watch") => Some(content),
                _ => None,
            })
            .expect("annotated unavailable video message");
        assert!(
            content.contains("unavailable for this request"),
            "{content}"
        );
        assert!(
            content.contains("not automatically understood"),
            "{content}"
        );
        assert!(!content.contains("read_video(video:1)"), "{content}");
        assert!(!content.contains("read_audio(video:1)"), "{content}");
    }
}

#[test]
fn video_hint_without_tools_never_instructs_tool_calls() {
    let mut messages = vec![Message::User {
        content: "watch".into(),
        images: vec![],
        audios: vec![],
        videos: vec![media_video_part("video-hash")],
    }];
    annotate_video_references(&mut messages, true, true, false, false);
    match &messages[0] {
        Message::User { content, .. } => {
            assert!(
                content.contains("unavailable for this request"),
                "{content}"
            );
            assert!(
                content.contains("not automatically understood"),
                "{content}"
            );
            assert!(!content.contains("read_video("), "{content}");
            assert!(!content.contains("read_audio("), "{content}");
        }
        _ => panic!("expected user message"),
    }
}

#[tokio::test]
async fn compaction_video_hint_never_instructs_tool_calls() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Box::new(MediaScriptedModel {
            replies: vec![
                AssistantMessage {
                    content: Some("normal answer".into()),
                    tool_calls: vec![],
                    reasoning: None,
                },
                AssistantMessage {
                    content: Some(
                        "Summary of an earlier video request in the conversation.".into(),
                    ),
                    tool_calls: vec![],
                    reasoning: None,
                },
            ],
            requests: requests.clone(),
            tool_names: Arc::new(Mutex::new(Vec::new())),
            audio: true,
            vision: true,
        }),
        vec![
            Box::new(VideoProducerTool {
                reads: Arc::new(Mutex::new(0)),
                videos_seen: Arc::new(Mutex::new(Vec::new())),
            }),
            Box::new(AudioProducerTool {
                reads: Arc::new(Mutex::new(0)),
                videos_seen: None,
            }),
        ],
    );
    let mut history = vec![
        Message::User {
            content: "old video".into(),
            images: vec![],
            audios: vec![],
            videos: vec![media_video_part("vold")],
        },
        Message::Assistant(AssistantMessage {
            content: Some("early answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
    ];
    history.extend(filler_turns(10));
    history.push(Message::User {
        content: "current video".into(),
        images: vec![],
        audios: vec![],
        videos: vec![media_video_part("vnew")],
    });
    agent.restore_history(history.into_iter().map(Into::into).collect());

    // A normal request with the media readers registered DOES instruct the
    // model to read each numbered video reference.
    assert_eq!(agent.run("look".into()).await.unwrap(), "normal answer");
    {
        let calls = requests.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let content = calls[0]
            .iter()
            .find_map(|message| match message {
                Message::User { content, .. } if content.starts_with("old video") => Some(content),
                _ => None,
            })
            .expect("normal request carries the annotated video message");
        assert!(content.contains("[video attachments"), "{content}");
        assert!(content.contains("read_video(video:1)"), "{content}");
        assert!(content.contains("read_audio(video:1)"), "{content}");
        assert!(content.contains("vold"), "{content}");
    }

    // Compaction sends an EMPTY tool list: the same video hint must say the
    // reference is unavailable instead of pointing at read_video/read_audio.
    agent.compact().await.unwrap();
    let calls = requests.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let compact_request = &calls[1];
    assert!(compact_request.iter().any(|message| matches!(
        message,
        Message::User { content, .. }
            if content.starts_with("old video")
                && content.contains("[video attachments")
                && content.contains("unavailable for this request")
                && content.contains("vold")
    )));
    assert!(compact_request.iter().all(|message| match message {
        Message::User { content, .. } => {
            !content.contains("read_video(") && !content.contains("read_audio(")
        }
        _ => true,
    }));
}

#[cfg(unix)]
#[test]
fn media_cache_writes_never_follow_symlinks_and_reads_refuse_them() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let outside = temp.path().join("outside");
    std::fs::write(&outside, b"outside-content").unwrap();

    // Image write: a planted symlink at the content address is replaced as a
    // directory entry and the outside target is never touched.
    let image_bytes = b"image-cache-bytes";
    let image_hash = image_sha256(image_bytes);
    symlink(&outside, store.join(&image_hash)).unwrap();
    store_image_bytes(&store, image_bytes).unwrap();
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside-content");
    assert_eq!(
        load_image_bytes(Some(&store), &image_hash),
        Some(image_bytes.to_vec())
    );

    // Image read refuses a symlink even when its target has valid bytes.
    std::fs::remove_file(store.join(&image_hash)).unwrap();
    let same_image = temp.path().join("same-image");
    std::fs::write(&same_image, image_bytes).unwrap();
    symlink(&same_image, store.join(&image_hash)).unwrap();
    assert!(load_image_bytes(Some(&store), &image_hash).is_none());

    // Audio write/read use the same no-follow path.
    let audio_bytes = b"audio-cache-bytes";
    let audio_hash = audio_sha256(audio_bytes);
    std::fs::remove_file(store.join(&image_hash)).unwrap();
    symlink(&outside, store.join(&audio_hash)).unwrap();
    store_audio_bytes(&store, audio_bytes).unwrap();
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside-content");
    assert_eq!(
        load_audio_bytes(Some(&store), &audio_hash).unwrap(),
        audio_bytes
    );
    std::fs::remove_file(store.join(&audio_hash)).unwrap();
    let same_audio = temp.path().join("same-audio");
    std::fs::write(&same_audio, audio_bytes).unwrap();
    symlink(&same_audio, store.join(&audio_hash)).unwrap();
    assert!(load_audio_bytes(Some(&store), &audio_hash).is_none());
}

// ── Codex subscription image budget: auto-compaction estimate and the
// ── compaction-boundary retained image budget.
//
// Sizes are chosen so `codex_image_tokens` is exact and small: a 320x320
// image is 10x10 = 100 32px patches. A 1000-token context window puts the
// 80% auto-compaction threshold at 800 tokens and the retained image budget
// at 1000 / 4 = 250 tokens.

/// Encode a small uniform PNG for the Codex image-budget tests.
fn codex_budget_png(width: u32, height: u32, seed: u8) -> Vec<u8> {
    use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
    let image = RgbaImage::from_pixel(width, height, Rgba([seed, seed.wrapping_mul(3), 7, 255]));
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(image.as_raw(), width, height, ExtendedColorType::Rgba8)
        .unwrap();
    bytes
}

/// Store one 320x320 image (100 Codex patches) under the content hash.
fn store_codex_budget_image(store: &std::path::Path, seed: u8) -> ImagePart {
    let bytes = codex_budget_png(320, 320, seed);
    let hash = store_image_bytes(store, &bytes).unwrap();
    ImagePart {
        hash,
        mime: "image/png".into(),
    }
}

/// Vision scripted model reporting per-call usage, with the Codex image
/// budget opt-in switchable (the Codex subscription wire behavior).
struct CodexImageBudgetModel {
    replies: Vec<AssistantMessage>,
    usages: Vec<Option<Usage>>,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
    image_budget: bool,
    vision: bool,
}

#[async_trait]
impl Model for CodexImageBudgetModel {
    fn supports_vision(&self) -> bool {
        self.vision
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
        self.requests.lock().unwrap().push(messages.to_vec());
        let usage = if self.usages.is_empty() {
            None
        } else {
            self.usages.remove(0)
        };
        Ok((self.replies.remove(0), usage))
    }
}

fn budget_reply(content: &str) -> AssistantMessage {
    AssistantMessage {
        content: Some(content.into()),
        tool_calls: vec![],
        reasoning: None,
    }
}

fn budget_usage(input: u64) -> Option<Usage> {
    Some(Usage {
        input_tokens: input,
        output_tokens: 5,
        ..Default::default()
    })
}

fn user_entry(content: &str, images: Vec<ImagePart>) -> SessionEntry {
    Message::User {
        content: content.into(),
        images,
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into()
}

fn assistant_entry(content: &str) -> SessionEntry {
    Message::Assistant(AssistantMessage {
        content: Some(content.into()),
        tool_calls: vec![],
        reasoning: None,
    })
    .into()
}

fn tool_image_entry(call_id: &str, image: ImagePart) -> SessionEntry {
    Message::Tool {
        call_id: call_id.into(),
        name: "read_image".into(),
        content: format!("[image read: hash {}]", image.hash),
        images: vec![image],
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    }
    .into()
}

fn assistant_call_entry(call_id: &str) -> SessionEntry {
    Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: vec![call(call_id, "read_image", r#"{"path":"a.png"}"#)],
        reasoning: None,
    })
    .into()
}

#[test]
fn codex_image_budget_retained_ceiling_adapts_to_small_windows() {
    assert_eq!(retained_image_budget(None), 64 * 1024);
    assert_eq!(retained_image_budget(Some(0)), 64 * 1024);
    assert_eq!(retained_image_budget(Some(1000)), 250);
    assert_eq!(retained_image_budget(Some(32_000)), 8_000);
    assert_eq!(retained_image_budget(Some(128_000)), 32_000);
    // 272k / 4 = 68k > the 64k official ceiling: the ceiling wins.
    assert_eq!(retained_image_budget(Some(272_000)), 64 * 1024);
}

#[tokio::test]
async fn codex_image_budget_counts_only_images_added_after_the_provider_input() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let first = store_codex_budget_image(&store, 1);
    let second = store_codex_budget_image(&store, 2);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = CodexImageBudgetModel {
        replies: vec![budget_reply("ok")],
        usages: vec![budget_usage(700)],
        requests: requests.clone(),
        image_budget: true,
        vision: true,
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000);
    agent.restore_history(vec![user_entry("see this", vec![first.clone()])]);

    // One regular provider input carried image `first` and reported 700.
    let round = agent.complete_round(&[]).await.unwrap();
    agent.apply_usage(round.usage, true);
    // The provider's real usage is reported verbatim (never image-adjusted).
    assert_eq!(agent.context_usage(), (Some(1000), Some(700)));
    assert_eq!(
        agent.pending_image_budget_tokens(),
        0,
        "the image the provider input carried is already counted; it must not be billed again"
    );
    assert!(
        !agent.take_auto_compact_request(),
        "700 + an already-counted image must stay below the 800 threshold"
    );
    assert!(!agent.take_image_auto_compact_request());

    // An image added AFTER that provider input is not counted in its usage.
    agent.push_message(Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: vec![call("c1", "read_image", r#"{}"#)],
        reasoning: None,
    }));
    agent.push_message(Message::Tool {
        call_id: "c1".into(),
        name: "read_image".into(),
        content: "fresh image".into(),
        images: vec![second.clone()],
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    });
    assert_eq!(agent.pending_image_budget_tokens(), 100);
    assert!(
        agent.take_image_auto_compact_request(),
        "700 + 100 new image patches reaches the 80% threshold of 1000"
    );
    // The shared latch prevents the same trigger from firing twice.
    assert!(!agent.take_image_auto_compact_request());
    // The general post-round predicate uses the same decision estimate.
    agent.clear_auto_compacted();
    assert!(agent.take_auto_compact_request());
    // Usage is still the provider's real number after decision estimates.
    assert_eq!(agent.context_usage(), (Some(1000), Some(700)));

    // A second occurrence of the same new image is another wire part: billed
    // once per new occurrence, never accumulated across checks.
    agent.push_message(Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: vec![call("c2", "read_image", r#"{}"#)],
        reasoning: None,
    }));
    agent.push_message(Message::Tool {
        call_id: "c2".into(),
        name: "read_image".into(),
        content: "same image again".into(),
        images: vec![second.clone()],
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    });
    assert_eq!(agent.pending_image_budget_tokens(), 200);
}

#[tokio::test]
async fn codex_image_budget_provider_input_folds_pending_images_into_baseline() {
    // Non-duplication across provider inputs: an image billed as pending for
    // the NEXT request is counted by that request's own usage afterwards and
    // never billed a second time.
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let first = store_codex_budget_image(&store, 11);
    let second = store_codex_budget_image(&store, 12);
    let third = store_codex_budget_image(&store, 13);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = CodexImageBudgetModel {
        replies: vec![budget_reply("ok"), budget_reply("ok again")],
        usages: vec![budget_usage(700), budget_usage(750)],
        requests: requests.clone(),
        image_budget: true,
        vision: true,
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000);
    agent.restore_history(vec![
        user_entry("question", vec![first.clone()]),
        assistant_call_entry("c1"),
        tool_image_entry("c1", second.clone()),
    ]);

    // Round 1 carries [first, second] and reports 700.
    let round = agent.complete_round(&[]).await.unwrap();
    agent.apply_usage(round.usage, true);
    assert_eq!(agent.pending_image_budget_tokens(), 0);
    assert!(!agent.take_auto_compact_request());

    // A new tool image is billed as pending...
    agent.push_message(Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: vec![call("c2", "read_image", r#"{}"#)],
        reasoning: None,
    }));
    agent.push_message(Message::Tool {
        call_id: "c2".into(),
        name: "read_image".into(),
        content: "third image".into(),
        images: vec![third.clone()],
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    });
    assert_eq!(agent.pending_image_budget_tokens(), 100);

    // ...and round 2 carries it, reports 750, and folds it into the baseline.
    let round = agent.complete_round(&[]).await.unwrap();
    agent.apply_usage(round.usage, true);
    assert_eq!(
        agent.pending_image_budget_tokens(),
        0,
        "images carried by the latest provider input are counted by its usage"
    );
    assert!(
        !agent.take_auto_compact_request(),
        "750 + 0 pending must not trigger; re-billing the carried images (1050) would"
    );
}

#[tokio::test]
async fn codex_image_budget_defaults_off_and_model_switch_or_restore_drops_the_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let first = store_codex_budget_image(&store, 21);
    let second = store_codex_budget_image(&store, 22);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = CodexImageBudgetModel {
        replies: vec![budget_reply("ok")],
        usages: vec![budget_usage(700)],
        requests: requests.clone(),
        image_budget: false,
        vision: true,
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000);
    agent.restore_history(vec![user_entry("question", vec![first.clone()])]);
    let round = agent.complete_round(&[]).await.unwrap();
    agent.apply_usage(round.usage, true);
    agent.push_message(Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: vec![call("c1", "read_image", r#"{}"#)],
        reasoning: None,
    }));
    agent.push_message(Message::Tool {
        call_id: "c1".into(),
        name: "read_image".into(),
        content: "fresh".into(),
        images: vec![second.clone()],
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    });
    assert_eq!(
        agent.pending_image_budget_tokens(),
        0,
        "a model without the Codex image budget never adds image tokens"
    );
    assert!(!agent.take_image_auto_compact_request());
    assert!(!agent.take_auto_compact_request());

    // Switching to a Codex-budget model invalidates the old usage/baseline:
    // pre-existing images are not billed as "new" and no stale trigger fires.
    agent.set_model(
        Box::new(CodexImageBudgetModel {
            replies: vec![budget_reply("budget ok")],
            usages: vec![budget_usage(700)],
            requests: requests.clone(),
            image_budget: true,
            vision: true,
        }),
        Some(1000),
    );
    assert_eq!(agent.context_usage(), (Some(1000), None));
    assert_eq!(agent.pending_image_budget_tokens(), 0);
    assert!(!agent.take_image_auto_compact_request());

    // After the new model's first provider input, the carried images are the
    // baseline again: only images added after it are pending.
    let round = agent.complete_round(&[]).await.unwrap();
    agent.apply_usage(round.usage, true);
    assert_eq!(agent.pending_image_budget_tokens(), 0);
    assert!(!agent.take_image_auto_compact_request());

    // Restore/resume clears the transient baseline as well.
    agent.restore_history(vec![
        user_entry("question", vec![first.clone()]),
        assistant_call_entry("c1"),
        tool_image_entry("c1", second.clone()),
    ]);
    assert_eq!(agent.pending_image_budget_tokens(), 0);
    assert!(!agent.take_image_auto_compact_request());
}

/// Ten plain user/assistant pairs (20 messages) so `RETAIN_TAIL` picks the
/// codex-budget compaction boundary, followed by the caller's messages.
fn budget_plain_prefix(entries: &mut Vec<SessionEntry>) {
    for index in 0..10 {
        entries.push(user_entry(&format!("prior question {index}"), vec![]));
        entries.push(assistant_entry(&format!("prior answer {index}")));
    }
}

#[tokio::test]
async fn codex_image_budget_compaction_moves_retained_boundary_to_fit_budget() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let old_a = store_codex_budget_image(&store, 31);
    let old_b = store_codex_budget_image(&store, 32);
    let current = store_codex_budget_image(&store, 33);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = CodexImageBudgetModel {
        replies: vec![budget_reply("summary text")],
        usages: vec![None],
        requests: requests.clone(),
        image_budget: true,
        vision: true,
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000); // retained image budget = 250
    let mut history = Vec::new();
    budget_plain_prefix(&mut history);
    history.extend([
        user_entry("old image question", vec![old_a.clone(), old_b.clone()]),
        assistant_entry("old image answer"),
        user_entry("current question", vec![current.clone()]),
        assistant_entry("current answer"),
    ]);
    agent.restore_history(history.clone());

    agent.compact().await.unwrap();

    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    // Nominal boundary was message index 5 (A2, 20-message tail with 300
    // image patches); the image budget moves it forward to "old image answer"
    // (index 21), dropping the oldest tail messages first and keeping the
    // newest complete messages.
    assert_eq!(
        retained.first(),
        Some(&Message::Assistant(AssistantMessage {
            content: Some("old image answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }))
    );
    assert_eq!(
        retained.len(),
        3,
        "the retained tail keeps the newest complete messages within budget: {retained:?}"
    );
    assert!(
        matches!(
            &retained[1],
            Message::User { content, images, .. }
                if content == "current question" && images == &vec![current.clone()]
        ),
        "the current actual-user prompt and its original image reference stay retained"
    );
    assert_eq!(*current_prompt_at, Some(1));
    // The compaction request still carries the images of the summarized
    // prefix (they are summarized, not deleted), and it does NOT carry the
    // retained tail's image.
    let request = requests.lock().unwrap().remove(0);
    let request_images: Vec<ImagePart> = request
        .iter()
        .filter_map(|message| match message {
            Message::User { images, .. } | Message::Tool { images, .. } => Some(images.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(request_images.contains(&old_a));
    assert!(request_images.contains(&old_b));
    assert!(!request_images.contains(&current));

    // History stays append-only: the original entries (and their image
    // references) are untouched, and the compaction entry is appended after
    // them.
    assert_eq!(&agent.history()[..history.len()], &history[..]);
    assert_eq!(agent.history().len(), history.len() + 1);
}

#[tokio::test]
async fn codex_image_budget_compaction_keeps_current_user_when_over_budget() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let old = store_codex_budget_image(&store, 41);
    let current: Vec<ImagePart> = (42..45)
        .map(|seed| store_codex_budget_image(&store, seed))
        .collect();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = CodexImageBudgetModel {
        replies: vec![budget_reply("summary text")],
        usages: vec![None],
        requests: requests.clone(),
        image_budget: true,
        vision: true,
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000); // retained image budget = 250
    let mut history = Vec::new();
    budget_plain_prefix(&mut history);
    history.extend([
        user_entry("old image question", vec![old.clone()]),
        assistant_entry("old image answer"),
        // The current prompt's own images (300 patches) exceed the budget.
        user_entry("current question", current.clone()),
        assistant_entry("current answer"),
    ]);
    agent.restore_history(history.clone());

    agent.compact().await.unwrap();

    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    // The oldest droppable tail messages are still summarized, but the
    // protected current prompt's images are kept verbatim: the budget does
    // not drop a current user prompt or mutate its references.
    assert_eq!(
        retained.first(),
        Some(&Message::Assistant(AssistantMessage {
            content: Some("old image answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }))
    );
    assert!(matches!(
        &retained[1],
        Message::User { content, images, .. }
            if content == "current question" && images == &current
    ));
    assert_eq!(*current_prompt_at, Some(1));
    // The compacted context (summary + retained) still projects the current
    // user prompt and every image reference (history remains accessible).
    let context = agent.context();
    assert!(
        context
            .iter()
            .any(|message| matches!(message, Message::User { content, images, .. } if content == "current question" && images == &current)),
        "the current user prompt must survive the over-budget compaction: {context:?}"
    );
}

#[tokio::test]
async fn codex_image_budget_compaction_preserves_tool_pairing_in_retained_tail() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let old_a = store_codex_budget_image(&store, 51);
    let old_b = store_codex_budget_image(&store, 52);
    let current = store_codex_budget_image(&store, 53);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = CodexImageBudgetModel {
        replies: vec![budget_reply("summary text")],
        usages: vec![None],
        requests: requests.clone(),
        image_budget: true,
        vision: true,
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000); // retained image budget = 250
    let mut history = Vec::new();
    budget_plain_prefix(&mut history);
    history.extend([
        user_entry("old tool question", vec![]),
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call("old-call", "read_image", r#"{"path":"a.png"}"#)],
            reasoning: None,
        })
        .into(),
        tool_image_entry_many("old-call", vec![old_a.clone(), old_b.clone()]),
        assistant_entry("old tool answer"),
        user_entry("current question", vec![]),
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![call("current-call", "read_image", r#"{"path":"b.png"}"#)],
            reasoning: None,
        })
        .into(),
        tool_image_entry_many("current-call", vec![current.clone()]),
    ]);
    agent.restore_history(history.clone());

    agent.compact().await.unwrap();

    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    // The boundary moved to "old tool answer", dropping the old assistant
    // call together with its tool result; the current call and result stay
    // paired inside the retained tail (no orphan Tool message).
    assert_eq!(
        retained.first(),
        Some(&Message::Assistant(AssistantMessage {
            content: Some("old tool answer".into()),
            tool_calls: vec![],
            reasoning: None,
        }))
    );
    let retained_calls: Vec<&str> = retained
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(assistant) => {
                assistant.tool_calls.first().map(|call| call.id.as_str())
            }
            _ => None,
        })
        .collect();
    let retained_results: Vec<&str> = retained
        .iter()
        .filter_map(|message| match message {
            Message::Tool { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(retained_calls, vec!["current-call"]);
    assert_eq!(retained_results, vec!["current-call"]);
    assert!(retained.iter().any(|message| matches!(
        message,
        Message::Tool { call_id, images, .. }
            if call_id == "current-call" && images == &vec![current.clone()]
    )));
    assert!(
        !retained.iter().any(|message| matches!(
            message,
            Message::Tool { call_id, .. } if call_id == "old-call"
        )),
        "the old tool result must be summarized together with its call"
    );
    assert_eq!(*current_prompt_at, Some(1));
    // The compaction request carries the old assistant call AND its result
    // together (paired in the summarized prefix, with both image refs).
    let request = requests.lock().unwrap().remove(0);
    let old_call_at = request
        .iter()
        .position(|message| matches!(
            message,
            Message::Assistant(assistant) if assistant.tool_calls.iter().any(|call| call.id == "old-call")
        ))
        .expect("old assistant call in compaction request");
    let old_result_at = request
        .iter()
        .position(|message| {
            matches!(
                message,
                Message::Tool { call_id, images, .. } if call_id == "old-call" && images.len() == 2
            )
        })
        .expect("old tool result paired in compaction request");
    assert!(old_call_at < old_result_at);
}

fn tool_image_entry_many(call_id: &str, images: Vec<ImagePart>) -> SessionEntry {
    Message::Tool {
        call_id: call_id.into(),
        name: "read_image".into(),
        content: "[image read]".into(),
        images,
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    }
    .into()
}

#[tokio::test]
async fn codex_image_budget_compaction_boundary_is_unchanged_without_opt_in() {
    // Same image-heavy history as the boundary-fit test, but the model does
    // NOT opt into the Codex image budget: the original message-count
    // boundary is untouched (the boundary adjustment is only for the Codex
    // subscription image budget).
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let old_a = store_codex_budget_image(&store, 61);
    let old_b = store_codex_budget_image(&store, 62);
    let current = store_codex_budget_image(&store, 63);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = CodexImageBudgetModel {
        replies: vec![budget_reply("summary text")],
        usages: vec![None],
        requests: requests.clone(),
        image_budget: false,
        vision: true,
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000);
    let mut history = Vec::new();
    budget_plain_prefix(&mut history);
    history.extend([
        user_entry("old image question", vec![old_a.clone(), old_b.clone()]),
        assistant_entry("old image answer"),
        user_entry("current question", vec![current.clone()]),
        assistant_entry("current answer"),
    ]);
    agent.restore_history(history);

    agent.compact().await.unwrap();

    let SessionEntry::Compaction { retained, .. } = agent.history().last().unwrap() else {
        panic!("expected a compaction entry");
    };
    // Nominal split: the first assistant at/after index 4 -> index 5 (A2),
    // so the retained tail is 19 messages and still carries both old images.
    assert_eq!(
        retained.first(),
        Some(&Message::Assistant(AssistantMessage {
            content: Some("prior answer 2".into()),
            tool_calls: vec![],
            reasoning: None,
        }))
    );
    assert_eq!(retained.len(), 19);
}

#[tokio::test]
async fn codex_image_budget_compaction_never_retains_inherited_messages() {
    // Zero-copy fork provenance stays intact when the image budget is on:
    // inherited messages (even image-bearing ones) are never copied into
    // `Compaction.retained`, and the boundary adjustment only moves the
    // retained tail LATER inside this session's own region.
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let inherited_a = store_codex_budget_image(&store, 81);
    let inherited_b = store_codex_budget_image(&store, 82);
    let own_image = store_codex_budget_image(&store, 83);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = CodexImageBudgetModel {
        replies: vec![budget_reply("fork summary")],
        usages: vec![None],
        requests: requests.clone(),
        image_budget: true,
        vision: true,
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000); // retained image budget = 250
    let history = vec![
        user_entry("inherited q0", vec![inherited_a.clone()]),
        assistant_entry("inherited a0"),
        user_entry("inherited q1", vec![inherited_b.clone()]),
        assistant_entry("inherited a1"),
        SessionEntry::ForkedFrom {
            source: "source-session".into(),
            at: Some(4),
            event_time: None,
            seq: Some(3),
        },
        user_entry("own q", vec![own_image.clone()]),
        assistant_entry("own a"),
    ];
    agent.restore_history(history);
    agent.set_inherited_prefix(4);

    assert_eq!(agent.compact().await.unwrap(), "fork summary");
    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        no_current_prompt,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    assert_eq!(
        retained,
        &vec![Message::Assistant(AssistantMessage {
            content: Some("own a".into()),
            tool_calls: vec![],
            reasoning: None,
        })],
        "only this session's own messages may be retained: {retained:?}"
    );
    assert!(
        !retained
            .iter()
            .any(|message| message_text(message).contains("inherited")),
        "an inherited message reached `retained`: {retained:?}"
    );
    // The inherited image references are still in the summarized prefix
    // (history untouched, request carries them), not in the retained tail.
    let request = requests.lock().unwrap().remove(0);
    assert!(request.iter().any(|message| matches!(
        message,
        Message::User { content, images, .. }
            if content == "inherited q0" && images.contains(&inherited_a)
    )));
    assert!(request.iter().any(|message| matches!(
        message,
        Message::User { content, images, .. }
            if content == "inherited q1" && images.contains(&inherited_b)
    )));
    assert!(request.iter().any(|message| matches!(
        message,
        Message::User { content, images, .. }
            if content == "own q" && images.contains(&own_image)
    )));
    assert_eq!(*current_prompt_at, None);
    assert!(*no_current_prompt);
}

/// Codex-budget model whose `wire_request_images` reports ONLY the images
/// actually encoded on the wire (a missing store file degrades to a text
/// placeholder and is not reported), the contract real wires implement.
struct WireEncodedBudgetModel {
    replies: Vec<AssistantMessage>,
    usages: Vec<Option<Usage>>,
    store: std::path::PathBuf,
    calls: usize,
    fail_on_call: Option<usize>,
}

#[async_trait]
impl Model for WireEncodedBudgetModel {
    fn supports_vision(&self) -> bool {
        true
    }

    fn uses_codex_image_budget(&self) -> bool {
        true
    }

    fn wire_request_images(&self, messages: &[Message]) -> Vec<ImagePart> {
        ordered_request_images(messages)
            .into_iter()
            .filter(|image| load_image_bytes(Some(&self.store), &image.hash).is_some())
            .collect()
    }

    async fn complete(
        &mut self,
        _: &[Message],
        _: &[ToolSpec],
        _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        let call = self.calls;
        self.calls += 1;
        if self.fail_on_call == Some(call) {
            anyhow::bail!("provider failed");
        }
        let usage = if self.usages.is_empty() {
            None
        } else {
            self.usages.remove(0)
        };
        Ok((self.replies.remove(0), usage))
    }
}

#[tokio::test]
async fn codex_image_budget_missing_image_counts_once_restored() {
    // A missing store file degrades to a text placeholder on the wire and
    // must NOT enter the image-budget baseline as if the provider had
    // counted it: once the original is restored and actually encoded, the
    // budget must count it as new (and then fold it in once it was sent).
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let bytes = codex_budget_png(320, 320, 91);
    let hash = image_sha256(&bytes);
    let image = ImagePart {
        hash: hash.clone(),
        mime: "image/png".into(),
    };
    std::fs::create_dir_all(&store).unwrap();
    let model = WireEncodedBudgetModel {
        replies: vec![
            budget_reply("ok"),
            AssistantMessage {
                content: None,
                tool_calls: vec![call("c1", "read_image", r#"{}"#)],
                reasoning: None,
            },
            budget_reply("after"),
        ],
        usages: vec![budget_usage(700), budget_usage(750), budget_usage(760)],
        store: store.clone(),
        calls: 0,
        fail_on_call: Some(0),
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000);
    agent.restore_history(vec![user_entry("see this", vec![image.clone()])]);

    // A failed provider call never creates or promotes a baseline.
    let error = match agent.complete_round(&[]).await {
        Ok(_) => panic!("expected the provider call to fail"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("provider failed"), "{error}");
    assert!(
        agent.round_request_images.is_none(),
        "a failed round must not capture request images"
    );
    assert!(agent.last_input_images.is_none());

    // A dropped (cancelled) round never captures anything either.
    drop(agent.complete_round(&[]));
    assert!(agent.round_request_images.is_none());

    // Round 1 succeeds while the store file is missing: the wire encoded no
    // image, so the baseline is EMPTY (the placeholder was never sent).
    let round = agent.complete_round(&[]).await.unwrap();
    agent.apply_usage(round.usage, true);
    assert_eq!(agent.context_usage(), (Some(1000), Some(700)));
    assert!(
        agent
            .last_input_images
            .as_ref()
            .is_some_and(|images| images.is_empty()),
        "a missing-image placeholder must not enter the provider-input baseline: {:?}",
        agent.last_input_images
    );
    assert_eq!(agent.pending_image_budget_tokens(), 0);

    // Restoring the original makes the image real and still uncounted by
    // any provider input: it now enters the budget (100 patches) and can
    // trigger the threshold (700 + 100 = 800).
    assert_eq!(store_image_bytes(&store, &bytes).unwrap(), hash);
    assert_eq!(agent.pending_image_budget_tokens(), 100);
    assert!(agent.take_image_auto_compact_request());

    // The next request encodes it: the tool-call snapshot and the budget
    // baseline both reuse the SAME wire request-image list, and the usage
    // of that request folds the image into the baseline (no double bill).
    let round = agent.complete_round(&[]).await.unwrap();
    assert_eq!(agent.request_images, vec![image.clone()]);
    assert_eq!(
        agent.round_request_images.as_deref(),
        Some(&[image.clone()][..]),
        "the budget baseline reuses the wire request-image snapshot"
    );
    agent.apply_usage(round.usage, true);
    assert!(
        agent
            .last_input_images
            .as_ref()
            .is_some_and(|images| images == &vec![image.clone()]),
        "the encoded image is now counted by that provider input"
    );
    assert_eq!(agent.pending_image_budget_tokens(), 0);
    agent.clear_auto_compacted();
    assert!(!agent.take_image_auto_compact_request());
}

#[tokio::test]
async fn codex_image_budget_compaction_invalidates_only_the_image_baseline() {
    // A successfully applied compaction (manual here; requested/automatic
    // take the same `apply_entry_located` path) makes the pre-compaction
    // provider-input image baseline stale. Only that image-decision baseline
    // is invalidated: the reported/UI usage baseline is preserved. Neither
    // a compaction followed by more context nor a later FAILED regular call
    // may re-fire image-budget auto-compaction from the stale images.
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let first = store_codex_budget_image(&store, 101);
    let second = store_codex_budget_image(&store, 102);
    let third = store_codex_budget_image(&store, 103);
    let model = WireEncodedBudgetModel {
        replies: vec![
            budget_reply("ok"),
            budget_reply("summary text"),
            budget_reply("after compaction"),
        ],
        usages: vec![budget_usage(700), budget_usage(50), budget_usage(760)],
        store: store.clone(),
        calls: 0,
        fail_on_call: Some(2),
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    agent.set_event_handler(Box::new(move |event| sink.lock().unwrap().push(event)));
    let mut history = Vec::new();
    budget_plain_prefix(&mut history);
    history.push(user_entry("question", vec![first.clone()]));
    agent.restore_history(history);

    // Regular provider input carrying `first`; its usage is the real 700.
    let round = agent.complete_round(&[]).await.unwrap();
    agent.apply_usage(round.usage, true);
    assert_eq!(
        agent.last_input_images.as_deref(),
        Some(&[first.clone()][..])
    );
    // A new tool image added after that provider input is pending.
    agent.push_message(Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: vec![call("c1", "read_image", r#"{}"#)],
        reasoning: None,
    }));
    agent.push_message(Message::Tool {
        call_id: "c1".into(),
        name: "read_image".into(),
        content: "[image read]".into(),
        images: vec![second.clone()],
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    });
    assert_eq!(agent.pending_image_budget_tokens(), 100);

    // Manual compaction succeeds (summary model call carries usage 50,
    // applied with refresh_context=false as the runner does).
    agent.compact().await.unwrap();
    assert!(
        agent.last_input_images.is_none(),
        "an applied compaction must invalidate the stale image baseline"
    );
    assert!(agent.round_request_images.is_none());
    // The reported/UI usage baseline is preserved, and the Usage event still
    // reports the real provider input (700), not the compaction call (50).
    assert_eq!(agent.context_usage(), (Some(1000), Some(700)));
    let last_usage_input = events
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|event| match event {
            AgentEvent::Usage { context_input, .. } => Some(*context_input),
            _ => None,
        })
        .unwrap();
    assert_eq!(last_usage_input, 700);

    // No stale image-trigger: the pending image is not re-billed from the
    // invalidated baseline, and the reported input alone is below 80%.
    assert_eq!(agent.pending_image_budget_tokens(), 0);
    assert!(!agent.take_image_auto_compact_request());
    assert!(!agent.take_auto_compact_request());

    // A FAILED regular provider call after the compaction must not pollute
    // or resurrect the baseline either (model call 2 fails).
    let error = match agent.complete_round(&[]).await {
        Ok(_) => panic!("expected the provider call to fail"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("provider failed"), "{error}");
    assert!(agent.last_input_images.is_none());
    assert!(agent.round_request_images.is_none());
    assert_eq!(agent.context_usage(), (Some(1000), Some(700)));
    assert!(!agent.take_image_auto_compact_request());
    assert!(!agent.take_auto_compact_request());

    // A fresh successful regular provider input re-establishes the encoded
    // baseline; only images added after IT are billed as new again.
    let round = agent.complete_round(&[]).await.unwrap();
    agent.apply_usage(round.usage, true);
    assert_eq!(
        agent.last_input_images.as_deref(),
        Some(&[first.clone(), second.clone()][..]),
        "the post-compaction request's encoded images become the new baseline"
    );
    assert_eq!(agent.pending_image_budget_tokens(), 0);
    agent.push_message(Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: vec![call("c2", "read_image", r#"{}"#)],
        reasoning: None,
    }));
    agent.push_message(Message::Tool {
        call_id: "c2".into(),
        name: "read_image".into(),
        content: "[image read]".into(),
        images: vec![third.clone()],
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    });
    assert_eq!(agent.pending_image_budget_tokens(), 100);
    assert!(
        agent.take_image_auto_compact_request(),
        "760 + 100 new image patches crosses the 800 threshold again"
    );
}

#[tokio::test]
async fn codex_image_budget_retained_boundary_ignores_omitted_images() {
    // Live-rejected (omitted) image hashes are stripped from request copies
    // and cost no patches on the wire. They must not count against the
    // retained-tail image budget and move the boundary: the same history as
    // the boundary-fit test keeps its nominal tail when the old images are
    // omitted.
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let old_a = store_codex_budget_image(&store, 111);
    let old_b = store_codex_budget_image(&store, 112);
    let current = store_codex_budget_image(&store, 113);
    let model = CodexImageBudgetModel {
        replies: vec![budget_reply("summary text")],
        usages: vec![None],
        requests: Arc::new(Mutex::new(Vec::new())),
        image_budget: true,
        vision: true,
    };
    let mut agent = Agent::new(Box::new(model), vec![]);
    agent.set_image_store_for_test(store.clone());
    agent.set_context_window(1000); // retained image budget = 250
    let mut history = Vec::new();
    budget_plain_prefix(&mut history);
    history.extend([
        user_entry("old image question", vec![old_a.clone(), old_b.clone()]),
        assistant_entry("old image answer"),
        user_entry("current question", vec![current.clone()]),
        assistant_entry("current answer"),
    ]);
    agent.restore_history(history);
    // Both old images are in the live omission set: on the wire they are
    // text placeholders, so the retained tail's real image cost is just the
    // current prompt's 100 patches (<= 250 budget).
    agent.omit_images(vec![old_a.hash.clone(), old_b.hash.clone()]);

    agent.compact().await.unwrap();

    let SessionEntry::Compaction {
        retained,
        current_prompt_at,
        ..
    } = agent.history().last().unwrap()
    else {
        panic!("expected a compaction entry");
    };
    assert_eq!(
        retained.first(),
        Some(&Message::Assistant(AssistantMessage {
            content: Some("prior answer 2".into()),
            tool_calls: vec![],
            reasoning: None,
        })),
        "omitted images must not move the nominal retained boundary"
    );
    assert_eq!(retained.len(), 19);
    assert_eq!(*current_prompt_at, Some(17));
    // The original references are still intact in the retained tail and
    // history (omission is request-layer only).
    assert!(retained.iter().any(|message| matches!(
        message,
        Message::User { content, images, .. }
            if content == "old image question" && images == &vec![old_a.clone(), old_b.clone()]
    )));
    assert!(matches!(
        &retained[17],
        Message::User { content, images, .. }
            if content == "current question" && images == &vec![current.clone()]
    ));
}
