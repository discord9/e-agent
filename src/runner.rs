//! Durable, single-writer session runner built on the Agent step API.

use crate::{
    agent::{
        Agent, AgentEvent, AudioPart, BACKGROUND_REMINDER, CancellationSource, CompactionOutput,
        GoalStatus, ImagePart, Message, Model, POLL_GUARD_TERMINATION_NOTICE, RoundOutput,
        SessionEntry, ToolCall, ToolOutput, ToolSpec, is_poll_guard_terminate, poll_guard_fired,
        tool_error_content,
    },
    model::{ImageRejection, image_rejection},
    poll_score::{Notice, PollWatch},
    session_store::{LocatedKey, SessionStore},
};

use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
};
use tokio::{
    sync::{
        broadcast,
        mpsc::{self, WeakUnboundedSender},
        oneshot, watch,
    },
    task::JoinHandle,
};

/// One fixed choice of a `request_user_input` question. The answer the user
/// submits is the option's `id`; `label` is the human-facing text the model
/// gets back alongside it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct UserOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One question. Empty `options` is the original free-text question and
/// serializes exactly as before (no `options` key at all).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct UserQuestion {
    pub id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<UserOption>,
    /// Whether `options` are suggestions the human may answer past in their own
    /// words. Decided by the question's PRODUCER, never inferred from the shape
    /// of `options`: `request_user_input` accepts free text (options are hints),
    /// while an ACP permission question rejects anything but an offered id
    /// because a non-option answer is a protocol error there. `false` is the
    /// strict, options-only question and serializes exactly as before (no
    /// `free_text` key at all).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub free_text: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct UserInputRequest {
    pub call_id: String,
    pub questions: Vec<UserQuestion>,
}

/// A process-local question registered by `request_user_input` with
/// `async: true`. Pure memory: it is never persisted, so a restart drops every
/// unanswered question (the model's receipt stays in history). `claimed` is
/// set by the first `submit_prompt_with_call_id` that answers it, under the
/// same mutex as command admission, so exactly one answer wins.
struct PendingQuestion {
    request: UserInputRequest,
    claimed: bool,
}

/// The process-local asynchronous questions this session still awaits, in
/// call-id order (deterministic for status payloads).
fn pending_questions(shared: &Shared) -> Vec<UserInputRequest> {
    let mut requests: Vec<UserInputRequest> = shared
        .pending_questions
        .values()
        .map(|pending| pending.request.clone())
        .collect();
    requests.sort_by(|a, b| a.call_id.cmp(&b.call_id));
    requests
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptSubmission {
    Answered,
    Queued,
    Conflict,
    Closed,
    /// The submitted text is not a valid answer to the open question (an id
    /// that is not one of its options, or an empty answer). The plain message
    /// names the allowed ids; the question stays answerable.
    Invalid(String),
}

/// Why a tool's mid-call question ([`SessionHandle::ask_user`]) was refused.
/// The reason decides the tool's next step, so it is a type: only
/// [`Self::NoFrontend`] lets a tool apply a policy of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskRefusal {
    /// This session has no user-facing frontend (a delegate / btw / fork
    /// child, or a tool bound outside the runner): nobody could answer, so
    /// the tool keeps its own policy.
    NoFrontend,
    /// Another question is already open. Refuse this request; answering it
    /// from a fallback policy would grant something no human was asked.
    Busy,
    /// The session is no longer live.
    Closed,
}

/// The runner-side half of one admitted mid-call ask, carrying the session's
/// ask-slot reservation for its whole life.
///
/// `SessionHandle::ask_user` only ENQUEUES the question — the runner publishes
/// it later — so the reservation is what makes a second caller refused
/// deterministically instead of being queued behind the first. It lives
/// exactly as long as this sender: queued (nothing answered it yet), parked on
/// a human, or dropped (the runner dismissed it, the caller stopped waiting,
/// or the command never reached the runner). Dropping it therefore frees the
/// slot on every path, with no per-call-site release to forget.
pub struct AskSender {
    sender: Option<oneshot::Sender<Option<String>>>,
    shared: Arc<Mutex<Shared>>,
    /// The `call_id` this reservation belongs to: a later ask may already own
    /// the slot, and then this drop must not clear it.
    call_id: String,
}

impl AskSender {
    /// Deliver the answer (`None` = cancelled / aborted).
    pub fn send(&mut self, answer: Option<String>) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(answer);
        }
    }

    /// Resolves when the caller stopped waiting (its receiver was dropped):
    /// the question can then be dismissed instead of parking the turn on it.
    pub async fn closed(&mut self) {
        if let Some(sender) = self.sender.as_mut() {
            sender.closed().await;
        }
    }
}

impl Drop for AskSender {
    fn drop(&mut self) {
        let mut shared = self.shared.lock().unwrap();
        if shared.ask_reserved.as_deref() == Some(self.call_id.as_str()) {
            shared.ask_reserved = None;
        }
    }
}

/// One accepted answer: what the model reads, plus — for a question with
/// fixed options — the id of the option it names.
struct ResolvedAnswer {
    /// The model-facing text: the submitted answer verbatim for a free-text
    /// question, `Selected option: {id} ({label})` for a fixed-option one.
    value: String,
    /// The chosen option's id. It is carried as a value and never re-derived
    /// from `value`: display text is not an identity (`" x "` and `"x"` both
    /// answer to `"x"`, and two options can render to the same sentence), so
    /// re-parsing it is exactly how a frontend's `"x"` would become a tool's
    /// `" x "`.
    option: Option<String>,
}

/// Resolve one submitted answer against its question — the single acceptance
/// rule shared by the blocking and asynchronous paths.
///
/// * A free-text question (no options) accepts any non-empty answer and keeps
///   its trimmed text: there is no identity to protect, only layout to drop.
/// * A question with options accepts one of those option ids and yields the
///   model-facing `Selected option: {id} ({label})`, so the model never has to
///   remember the id → label mapping. The id is compared byte for byte — no
///   trimming, case folding, or other normalisation: an id is an identity the
///   asking tool sends back verbatim, so `" x "` and `"x"` are two different
///   options and a trimmed match would answer the wrong one.
/// * Only a `free_text` question accepts a non-option answer past its options:
///   its `options` are suggestions, so any other non-empty text is a text answer
///   (`option: None`). Without the flag the list is exhaustive and the
///   submission is rejected — an ACP permission question must never have an
///   approval invented out of arbitrary text.
fn resolve_answer(question: &UserQuestion, submitted: &str) -> Result<ResolvedAnswer, String> {
    // An exact option id wins whatever the question allows: it is an identity
    // the asking tool sent verbatim, so `free_text` only widens what a question
    // accepts — it never turns a listed id into prose.
    if let Some(option) = question
        .options
        .iter()
        .find(|option| option.id == submitted)
    {
        return Ok(ResolvedAnswer {
            value: format!("Selected option: {} ({})", option.id, option.label),
            option: Some(option.id.clone()),
        });
    }
    // Not a listed id: a free-text question (no options at all, or `free_text`
    // ones offered as suggestions) keeps its trimmed text — there is no
    // identity to protect, only layout to drop.
    if question.options.is_empty() || question.free_text {
        let answer = submitted.trim();
        if !answer.is_empty() {
            return Ok(ResolvedAnswer {
                value: answer.to_owned(),
                option: None,
            });
        }
        if question.options.is_empty() {
            return Err("answer must not be empty".into());
        }
    }
    let allowed: Vec<&str> = question
        .options
        .iter()
        .map(|option| option.id.as_str())
        .collect();
    Err(format!(
        "answer {submitted:?} is not an option of this question; allowed ids: {}",
        allowed.join(", ")
    ))
}

/// The question id an [`PromptSubmission::Invalid`] text blames, when it blames
/// one: a batch's answer error STARTS with `question {id}: ` (see
/// [`resolve_answers`]), and only that prefix is authoritative — the message
/// body quotes the submitted text and the allowed option ids, so it can itself
/// contain another question's marker (`answer "question region:" is not an
/// option …`). A frontend re-asks the question named here and never the first
/// marker it finds anywhere in the string.
pub fn invalid_question_id(error: &str) -> Option<&str> {
    let rest = error.strip_prefix("question ")?;
    let (id, _) = rest.split_once(": ")?;
    (!id.is_empty()).then_some(id)
}

/// The accepted answers of one request, laid out in its OWN question order.
/// `Err` names the question that no answer was submitted for — a submission
/// must cover every question, so a caller never answers a subset silently.
fn ordered_answers<'a>(
    questions: &[UserQuestion],
    answers: &'a [(String, String)],
) -> Result<Vec<&'a str>, String> {
    questions
        .iter()
        .map(|question| {
            answers
                .iter()
                .find(|(id, _)| id == &question.id)
                .map(|(_, value)| value.as_str())
                .ok_or_else(|| format!("no answer was submitted for question {}", question.id))
        })
        .collect()
}

/// The `request_user_input` tool result of one accepted blocking answer: one
/// `{id, value}` object per question, in the asking order, so the model can
/// pair every value with the question it answers. A single question yields the
/// same JSON as before the multi-question support.
fn answers_content(
    questions: &[UserQuestion],
    answers: &[(String, String)],
) -> Result<String, String> {
    let values = ordered_answers(questions, answers)?;
    let entries: Vec<serde_json::Value> = questions
        .iter()
        .zip(values)
        .map(|(question, value)| serde_json::json!({"id": question.id, "value": value}))
        .collect();
    Ok(serde_json::json!({"answers": entries}).to_string())
}

/// One validated answer set: the answers in the request's own question order,
/// plus the first question's chosen option id.
type ResolvedAnswers = (Vec<(String, String)>, Option<String>);

/// Resolve and validate a complete answer set for one request: exactly one
/// entry per question, each identifying an actual question exactly once, and
/// every value accepted by [`resolve_answer`]. Answers come back in the
/// request's own question order; the `option` is the FIRST question's chosen
/// option id (the only question an option-carrying ask may have today).
fn resolve_answers(
    request: &UserInputRequest,
    answers: &[(String, String)],
) -> Result<ResolvedAnswers, String> {
    if request.questions.is_empty() {
        return Err("this request has no questions to answer".into());
    }
    for (index, (id, _)) in answers.iter().enumerate() {
        if !request.questions.iter().any(|question| &question.id == id) {
            return Err(format!(
                "answer id {id:?} is not a question of this request; expected: {}",
                request
                    .questions
                    .iter()
                    .map(|question| question.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if answers[..index].iter().any(|(seen, _)| seen == id) {
            return Err(format!("question {id:?} is answered more than once"));
        }
    }
    let missing: Vec<&str> = request
        .questions
        .iter()
        .filter(|question| !answers.iter().any(|(id, _)| id == &question.id))
        .map(|question| question.id.as_str())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "every question must be answered at once; still missing: {}",
            missing.join(", ")
        ));
    }
    let mut resolved = Vec::with_capacity(request.questions.len());
    let mut option = None;
    for (index, question) in request.questions.iter().enumerate() {
        let Some((_, submitted)) = answers.iter().find(|(id, _)| id == &question.id) else {
            unreachable!("coverage was verified above")
        };
        let answer = resolve_answer(question, submitted).map_err(|error| {
            // A single question keeps the bare message the frontends have
            // always shown; a batch names the question the text failed.
            if request.questions.len() == 1 {
                error
            } else {
                format!("question {}: {error}", question.id)
            }
        })?;
        if index == 0 {
            option = answer.option.clone();
        }
        resolved.push((question.id.clone(), answer.value));
    }
    Ok((resolved, option))
}

const EVENT_CAPACITY: usize = 256;

/// Model-facing error committed when a session without a user-facing
/// frontend (delegate, btw, fork) calls `request_user_input`: the tool stays
/// advertised for schema parity, but it must never suspend such a session.
const USER_INPUT_UNAVAILABLE: &str = "this session cannot ask the user questions: no frontend can answer, so continue with the information you already have and report anything still needed in your final answer";

/// Model-facing notice committed once per genuinely new automatic Goal turn
/// (never on a same-turn maintenance resume); replay is audit-only and by
/// itself arms/wakes nothing.
const GOAL_TURN_NOTICE: &str = "[goal continuation] Check the current goal with the `get_goal` tool, assess its status, remaining work, and evidence, then continue the relevant work — or update the goal with `update_goal` so it stays truthful.";

/// Transient display notice published when a qualifying image rejection is
/// recovered by one image-free retry.
const IMAGE_RETRY_NOTICE: &str = "Retrying once without image attachments. Their references remain in history; matching attachments will be skipped until the model is replaced or this session is resumed.";

/// Outcome of polling an in-flight operation against the command channel.
/// A `Cancel` command is a *release*: the in-flight future is dropped
/// (preempted) so queued messages are processed immediately — it never
/// terminates the session by itself.
enum WaitOutcome<T> {
    Completed(T),
    Released,
    Closed,
}

struct WaitResult<T> {
    outcome: WaitOutcome<T>,
    pending: Vec<SessionCommand>,
}

/// Run one model round, with the single conditional image-rejection retry.
/// Steering, cancel, and queued-command semantics are the existing
/// `wait_for_operation` ones: commands collected while the rejected request
/// was in flight are carried into the retry and returned with its outcome.
async fn await_round(
    agent: &mut Agent,
    specs: &[ToolSpec],
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    shared: &Arc<Mutex<Shared>>,
) -> WaitResult<anyhow::Result<RoundOutput>> {
    let mut operation = Box::pin(agent.complete_round(specs));
    let first = wait_for_operation(&mut operation, commands, shared).await;
    // The future holds the agent borrow; release it before retrying.
    drop(operation);
    let Some(rejection) = completed_rejection(&first.outcome) else {
        return first;
    };
    recover_image_rejection(agent, rejection, shared);
    let mut pending = first.pending;
    let mut retry = Box::pin(agent.complete_round_omitting(specs, Some(rejection)));
    let retried = wait_for_operation(&mut retry, commands, shared).await;
    pending.extend(retried.pending);
    WaitResult {
        outcome: label_retry_failure(retried.outcome),
        pending,
    }
}

/// Run one compaction request, with the same single conditional
/// image-rejection retry (the request prefix is filtered; `retained` and
/// provenance are untouched).
async fn await_compaction(
    agent: &mut Agent,
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    shared: &Arc<Mutex<Shared>>,
) -> WaitResult<anyhow::Result<CompactionOutput>> {
    let mut operation = Box::pin(agent.prepare_compaction());
    let first = wait_for_operation(&mut operation, commands, shared).await;
    // The future holds the agent borrow; release it before retrying.
    drop(operation);
    let Some(rejection) = completed_rejection(&first.outcome) else {
        return first;
    };
    recover_image_rejection(agent, rejection, shared);
    let mut pending = first.pending;
    let mut retry = Box::pin(agent.prepare_compaction_omitting(Some(rejection)));
    let retried = wait_for_operation(&mut retry, commands, shared).await;
    pending.extend(retried.pending);
    WaitResult {
        outcome: label_retry_failure(retried.outcome),
        pending,
    }
}

/// Explicit rejection text for an image-bearing prompt on a non-vision
/// model (kept verbatim: existing UIs/tests match this notice).
const IMAGE_INPUT_UNSUPPORTED: &str = "当前模型不支持图片输入";

/// Explicit rejection text for an audio-bearing prompt on a wire that
/// cannot carry audio (the Chat Completions wire).
const AUDIO_INPUT_UNSUPPORTED: &str = "当前模型不支持音频输入";

/// Explicit rejection text for a video-bearing prompt on a non-vision model.
const VIDEO_INPUT_UNSUPPORTED: &str = "当前模型不支持视频输入";

/// Durable notice for a QUEUED audio prompt that cannot be consumed because
/// the currently installed model's wire cannot carry audio: the prompt is
/// kept out of history but retained in the runner's deferred queue (its
/// attachment hashes are named here) and is consumed automatically after a
/// switch to an audio-capable model — never silently consumed and dropped.
fn audio_deferred_text(audios: &[AudioPart]) -> String {
    let hashes = audios
        .iter()
        .map(|audio| audio.hash.as_str())
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{AUDIO_INPUT_UNSUPPORTED}：含音频的排队消息未发送（附件 {hashes} 已保留；切换到支持音频的模型后会自动重试）"
    )
}

/// Durable notice for a HELD (deferred) audio prompt that is discarded at a
/// terminal boundary (session finished/closed/cancelled): it was never sent
/// and the session can no longer retry it. Names the attachment hashes only
/// — never audio bytes — so a deferred prompt can never disappear silently.
fn audio_terminated_text(audios: &[AudioPart], result: &SessionResult) -> String {
    let hashes = audios
        .iter()
        .map(|audio| audio.hash.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let outcome = match result {
        SessionResult::Completed(_) => "会话已结束",
        SessionResult::Failed(_) => "会话已失败结束",
        SessionResult::Cancelled => "会话已取消",
        SessionResult::Closed => "会话连接已关闭",
    };
    format!(
        "{AUDIO_INPUT_UNSUPPORTED}：含音频的排队消息未发送（附件 {hashes} 未发送，{outcome}，无法重试）"
    )
}

/// Durable notice for a QUEUED video prompt that cannot be consumed because
/// the currently installed model has no vision capability: the prompt is
/// kept out of history but retained in the runner's deferred media queue
/// (its attachment hashes are named here) and consumed automatically after
/// a switch back to a vision-capable model.
fn video_deferred_text(videos: &[crate::video::VideoPart]) -> String {
    let hashes = videos
        .iter()
        .map(|video| video.hash.as_str())
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{VIDEO_INPUT_UNSUPPORTED}：含视频的排队消息未发送（附件 {hashes} 已保留；切换到支持视觉的模型后会自动重试）"
    )
}

/// Durable notice for a HELD (deferred) video prompt discarded at a terminal
/// boundary: it was never sent and cannot be retried. Names hashes only.
fn video_terminated_text(videos: &[crate::video::VideoPart], result: &SessionResult) -> String {
    let hashes = videos
        .iter()
        .map(|video| video.hash.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let outcome = match result {
        SessionResult::Completed(_) => "会话已结束",
        SessionResult::Failed(_) => "会话已失败结束",
        SessionResult::Cancelled => "会话已取消",
        SessionResult::Closed => "会话连接已关闭",
    };
    format!(
        "{VIDEO_INPUT_UNSUPPORTED}：含视频的排队消息未发送（附件 {hashes} 未发送，{outcome}，无法重试）"
    )
}

/// Durable notice for a QUEUED image prompt held together with audio/video
/// that cannot be consumed because the current model lacks a required
/// capability. The whole prompt is deferred (never just an image error).
fn image_deferred_text(images: &[ImagePart]) -> String {
    let hashes = images
        .iter()
        .map(|image| image.hash.as_str())
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{IMAGE_INPUT_UNSUPPORTED}：含图片的排队消息未发送（附件 {hashes} 已保留；切换到支持视觉的模型后会自动重试）"
    )
}

enum MediaPromptDecision {
    Commit,
    /// Pure-image prompt on a non-vision model: preserve the historical
    /// rejection behavior (durable error, consumed, not deferred).
    RejectImage,
    /// A mixed/audio/video prompt missing at least one required capability:
    /// hold the WHOLE prompt so a model switch can consume it intact.
    Defer(String),
}

/// Decide what to do with one queued prompt in a media batch. Pure-image
/// prompts keep the legacy non-vision rejection; any prompt that needs a
/// missing capability and is not purely an image prompt (audio, video, or
/// image combined with another medium) is deferred whole with a durable
/// notice naming its retained attachment hashes.
fn classify_media_prompt(
    images: &[ImagePart],
    audios: &[AudioPart],
    videos: &[crate::video::VideoPart],
    vision: bool,
    audio: bool,
) -> MediaPromptDecision {
    let has_images = !images.is_empty();
    let has_audios = !audios.is_empty();
    let has_videos = !videos.is_empty();
    let needs_vision = has_images || has_videos;
    let needs_audio = has_audios;
    let vision_ok = vision || !needs_vision;
    let audio_ok = audio || !needs_audio;
    if vision_ok && audio_ok {
        return MediaPromptDecision::Commit;
    }
    if has_images && !has_audios && !has_videos && !vision {
        return MediaPromptDecision::RejectImage;
    }
    let mut notices = Vec::new();
    if !vision_ok {
        if has_images {
            notices.push(image_deferred_text(images));
        }
        if has_videos {
            notices.push(video_deferred_text(videos));
        }
    }
    if !audio_ok {
        notices.push(audio_deferred_text(audios));
    }
    MediaPromptDecision::Defer(notices.join("\n"))
}

/// Display label for a queued prompt: a media-only prompt has no text, so
/// the queue projection names its attachments instead of rendering a blank
/// row.
fn queued_prompt_text(
    text: &str,
    images: &[ImagePart],
    audios: &[AudioPart],
    videos: &[crate::video::VideoPart],
) -> String {
    if !text.trim().is_empty() || (images.is_empty() && audios.is_empty() && videos.is_empty()) {
        return text.to_owned();
    }
    let mut label = String::new();
    if !images.is_empty() {
        label.push_str(&format!(
            "[{} image{}]",
            images.len(),
            if images.len() == 1 { "" } else { "s" }
        ));
    }
    if !audios.is_empty() {
        if !label.is_empty() {
            label.push(' ');
        }
        label.push_str(&format!(
            "[{} audio clip{}]",
            audios.len(),
            if audios.len() == 1 { "" } else { "s" }
        ));
    }
    if !videos.is_empty() {
        if !label.is_empty() {
            label.push(' ');
        }
        label.push_str(&format!(
            "[{} video{}]",
            videos.len(),
            if videos.len() == 1 { "" } else { "s" }
        ));
    }
    label
}

/// The typed image rejection of a completed-and-failed operation, if any.
fn completed_rejection<T>(outcome: &WaitOutcome<anyhow::Result<T>>) -> Option<&ImageRejection> {
    match outcome {
        WaitOutcome::Completed(Err(error)) => image_rejection(error),
        _ => None,
    }
}

/// Apply a qualifying image rejection: publish the provider diagnostic and
/// the retry notice as TRANSIENT presentation events (never a durable
/// `SessionEntry`, never provider context), then make the failed request's
/// image hashes sticky for the rest of this live session so later request
/// copies skip them too.
fn recover_image_rejection(
    agent: &mut Agent,
    rejection: &ImageRejection,
    shared: &Arc<Mutex<Shared>>,
) {
    {
        let mut shared = shared.lock().unwrap();
        shared.emit_presentation(AgentEvent::Error(rejection.to_string()));
        shared.emit_presentation(AgentEvent::Display(IMAGE_RETRY_NOTICE.into()));
    }
    agent.omit_images(rejection.hashes.iter().cloned());
}

/// The one-shot image-free retry's own failure is labelled; a successful
/// retry keeps the operation's normal outcome (no third attempt).
fn label_retry_failure<T>(
    outcome: WaitOutcome<anyhow::Result<T>>,
) -> WaitOutcome<anyhow::Result<T>> {
    match outcome {
        WaitOutcome::Completed(Err(error)) => {
            WaitOutcome::Completed(Err(anyhow::anyhow!("image-free retry failed: {error:#}")))
        }
        outcome => outcome,
    }
}

async fn await_tool(
    agent: &mut Agent,
    call: &ToolCall,
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    shared: &Arc<Mutex<Shared>>,
) -> WaitResult<Result<crate::agent::ToolOutput, String>> {
    let mut operation = Box::pin(async move { agent.execute_tool(call).await });
    wait_for_operation(&mut operation, commands, shared).await
}

async fn wait_for_operation<F, T>(
    operation: &mut std::pin::Pin<Box<F>>,
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    shared: &Arc<Mutex<Shared>>,
) -> WaitResult<T>
where
    F: std::future::Future<Output = T>,
{
    let mut pending = Vec::new();
    loop {
        tokio::select! {
            biased;
            value = operation.as_mut() => {
                // Drain any command that arrived in the same scheduling turn
                // as the completion: the biased select polls the operation
                // branch first, so a command can still be sitting in the
                // channel even though the operation is already ready.
                // Callers decide what to do with them (the runner must apply
                // a SwitchModel before interpreting a tool result, so the
                // vision guard sees the *new* model).
                while let Ok(command) = commands.try_recv() {
                    pending.push(command);
                }
                return WaitResult { outcome: WaitOutcome::Completed(value), pending };
            }
            command = commands.recv() => match command {
                Some(SessionCommand::WebAttach(reply)) => {
                    // This is the operation cut: the runner froze `web_head`
                    // before polling the future, so bridge deltas already in
                    // Shared.log are coherent with its durable head.
                    respond_web_attach_shared(shared, reply);
                }
                Some(SessionCommand::Cancel) => {
                    return WaitResult { outcome: WaitOutcome::Released, pending };
                }
                Some(SessionCommand::AskUser { request, mut reply }) => {
                    // A tool asked the human mid-call. Surface it as this
                    // session's blocking question — the same `WaitingInput`
                    // state and structured answer every frontend already
                    // renders — while the tool future stays parked on its
                    // receiver.
                    let asked = ask_user_while_waiting(
                        commands,
                        shared,
                        request,
                        &mut reply,
                        operation,
                        &mut pending,
                    )
                    .await;
                    match asked {
                        AskOutcome::Answered(answer) => {
                            reply.send(answer);
                        }
                        AskOutcome::Finished(value) => {
                            // The tool finished while its question was open
                            // (it stopped waiting, so the answer could no
                            // longer be delivered). Take its result and carry
                            // on with the turn instead of parking on a
                            // question nobody can receive.
                            while let Ok(command) = commands.try_recv() {
                                pending.push(command);
                            }
                            return WaitResult { outcome: WaitOutcome::Completed(value), pending };
                        }
                        AskOutcome::Abandoned => {}
                        AskOutcome::Released => {
                            return WaitResult { outcome: WaitOutcome::Released, pending };
                        }
                        AskOutcome::Closed => {
                            return WaitResult { outcome: WaitOutcome::Closed, pending };
                        }
                    }
                }
                Some(command) => pending.push(command),
                None => return WaitResult { outcome: WaitOutcome::Closed, pending },
            }
        }
    }
}

/// How a running tool's mid-call question ended.
enum AskOutcome<T> {
    /// The question closed with (`Some(chosen option id)`) or without
    /// (`None` = cancelled) an answer; the tool is told either way.
    Answered(Option<String>),
    /// The tool that asked is gone: it finished its operation, or it dropped
    /// the answer receiver (a dead agent, a cancelled child). Nothing can use
    /// an answer, so the question is dismissed and the turn keeps going.
    Abandoned,
    /// The tool operation finished while the question was open; its result is
    /// the wait's result and the turn continues with it.
    Finished(T),
    /// The turn was cancelled while the question was open: the in-flight
    /// tool future (and its agent child) is released.
    Released,
    /// The command channel closed: the session is ending.
    Closed,
}

/// Surface one tool's question as this session's blocking request and wait
/// for the structured answer — the same `WaitingInput` state, first-answer
/// claim, and option-id validation the `request_user_input` interception
/// uses, so no frontend needs a second question path. `pending` collects
/// every other command for the caller, exactly like the outer wait.
///
/// The wait is a THREE-way one, because a question is only answerable while
/// the tool that asked is still there: the operation itself is polled (so its
/// own timeout can fire), and a dropped answer receiver means the requester
/// left. Either one dismisses the question instead of parking a turn on it —
/// the reported bug was stdout EOF failing `session/prompt` while the runner
/// waited for a human forever.
async fn ask_user_while_waiting<F, T>(
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    shared: &Arc<Mutex<Shared>>,
    request: UserInputRequest,
    reply: &mut AskSender,
    operation: &mut std::pin::Pin<Box<F>>,
    pending: &mut Vec<SessionCommand>,
) -> AskOutcome<T>
where
    F: std::future::Future<Output = T>,
{
    let call_id = request.call_id.clone();
    let question = request.questions.first().cloned();
    {
        let mut state = shared.lock().unwrap();
        // The ask is published now, so the published question IS the slot:
        // the reservation's job (refusing a second caller before the runner
        // gets here) is done, and `waiting_input` refuses from now on.
        state.ask_reserved = None;
        state.input_claimed = false;
        state.waiting_input = Some(request.clone());
        state.publish_status(SessionStatus::WaitingInput(request.clone()));
    }
    let outcome = loop {
        tokio::select! {
            biased;
            // The tool finished: it can no longer use an answer.
            value = operation.as_mut() => break AskOutcome::Finished(value),
            // The tool dropped the receiver it asked on: same thing, and the
            // only signal when only the ask itself ended (a dead agent makes
            // the ACP tool answer `cancelled` by itself).
            _ = reply.closed() => break AskOutcome::Abandoned,
            command = commands.recv() => match command {
                Some(SessionCommand::Answer {
                    call_id: answered,
                    answers,
                    option,
                }) if answered == call_id => {
                    // A question with options answers with the OPTION ID the
                    // submission named (validated when it was accepted); a
                    // free-text one answers with its text. A request asking
                    // SEVERAL questions (never an ACP one: it asks one) hands
                    // the tool every answer in the asking order, one per line,
                    // and no answer at all if one went missing.
                    let answer = if request.questions.len() > 1 {
                        ordered_answers(&request.questions, &answers)
                            .ok()
                            .map(|values| values.join("\n"))
                    } else {
                        match question.as_ref() {
                            Some(question) if !question.options.is_empty() => option,
                            _ => answers.into_iter().next().map(|(_, value)| value),
                        }
                    };
                    break AskOutcome::Answered(answer);
                }
                Some(SessionCommand::WebAttach(reply)) => {
                    // WaitingInput is a stable runner boundary: answer the
                    // attach from the head frozen before this wait.
                    respond_web_attach_shared(shared, reply)
                }
                Some(SessionCommand::Cancel) => break AskOutcome::Released,
                Some(command) => pending.push(command),
                None => break AskOutcome::Closed,
            },
        }
    };
    {
        let mut state = shared.lock().unwrap();
        state.waiting_input = None;
        state.input_claimed = false;
        state.publish_status(SessionStatus::Busy);
    }
    outcome
}

/// Steering commands accepted by a session's command channel. Not
/// `Clone`/`Debug`/`PartialEq`/`Eq` because `SwitchModel` carries a
/// `Box<dyn Model>`; tests compare via `matches!` instead.
pub enum SessionCommand {
    Prompt(String),
    /// A prompt with one or more image references attached (REPL `/image
    /// <path>` and the Web image upload both ride this queue).
    PromptWithImages {
        text: String,
        images: Vec<ImagePart>,
    },
    /// A prompt with image and/or audio references attached (the Web prompt
    /// body with `images[]` / `audios[]`). Existing image-only callers keep
    /// `PromptWithImages`; this variant carries audio.
    PromptWithMedia {
        text: String,
        images: Vec<ImagePart>,
        audios: Vec<AudioPart>,
    },
    /// A prompt with a video reference attached (alone or together with
    /// image/audio references). Existing media-only callers keep
    /// `PromptWithMedia`; this variant carries videos. The runner preserves
    /// videos across queued model switches.
    PromptWithAttachments {
        text: String,
        images: Vec<ImagePart>,
        audios: Vec<AudioPart>,
        videos: Vec<crate::video::VideoPart>,
    },
    Cancel,
    Compact,
    /// Runtime model switch (web/TUI `/model <profile>`): the caller
    /// resolves the profile to a concrete model and its context window;
    /// the runner installs both on the agent together and remembers the
    /// profile as the session's live routing identity.
    SwitchModel {
        profile: String,
        model: Box<dyn Model>,
        context_window: Option<u64>,
    },
    /// Human-issued goal mutation (`/goal` commands, web API). The model
    /// never creates goals; its `update_goal` tool is intercepted by the
    /// runner with the same transition rules under an id + revision CAS.
    Goal(GoalCommand),
    /// Structured answer to a root input request: a blocking
    /// (`WaitingInput`) question is consumed by `await_input_answer`, while an
    /// asynchronous question is committed as one durable user-shaped Notice.
    Answer {
        call_id: String,
        answers: Vec<(String, String)>,
        /// The option id the answer names, when the question offered options
        /// (see [`ResolvedAnswer::option`]). A tool-facing question is
        /// answered from this id — never by inverting the display text in
        /// `answers`.
        option: Option<String>,
    },
    /// Arm (or replace) the in-memory continuation driver budget.
    Continue(crate::agent::GoalContinuationBudget),
    /// Web-only attach barrier. The runner services it from operation waits
    /// against a head frozen before the model/tool future can mutate Agent.
    WebAttach(oneshot::Sender<WebAttach>),
    /// A direct live agent-to-agent message. It is not a human prompt.
    AgentMessage {
        source: String,
        body: String,
    },
    /// "Check now" for this session's PR/issue watcher. It rides the ordinary
    /// steering channel; the runner forwards it to the watcher it owns and the
    /// watcher answers with what the wake did. Dropping `reply` unanswered is
    /// the answer "this session has no watcher to wake".
    WatchRefs {
        reply: crate::ref_watch::WakeReply,
    },
    /// A tool asking the human mid-call (`SessionHandle::ask_user`). The
    /// runner surfaces `request` as this session's blocking question and
    /// answers `reply` with the chosen option id (`None` = cancelled), so a
    /// tool never fakes a suspension of its own.
    AskUser {
        request: UserInputRequest,
        reply: AskSender,
    },
}

/// Human goal operations (creation is human-only; the model's
/// `update_goal` tool covers the rest with explicit id/revision).
#[derive(Clone, Debug)]
pub enum GoalCommand {
    /// Create the first revision (`/goal set …`, `POST /api/…/goal`).
    /// Rejected by the runner while a non-completed goal exists.
    Create {
        objective: String,
        success_criteria: Vec<String>,
    },
    /// An action against the CURRENT goal (human commands carry no id).
    Action(crate::agent::GoalAction),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdlePolicy {
    WaitForInput,
    FinishWhenIdle,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionStatus {
    Idle,
    Busy,
    /// Root-only process-local request; never persisted or recovered.
    WaitingInput(UserInputRequest),
    Compacting,
    Finished(SessionResult),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionResult {
    Completed(Option<String>),
    Failed(String),
    Cancelled,
    Closed,
}

#[derive(Clone)]
struct LogEvent {
    event: AgentEvent,
    /// Logical Agent history boundary at emission time.
    history_boundary: usize,
    /// Source ownership, not content matching: transient presentation never
    /// has a SessionEntry projection; durable means the runner published it
    /// after committing/applying the corresponding entry.
    transient: bool,
}

#[derive(Clone)]
struct WebHead {
    entries: Vec<SessionEntry>,
    locations: Vec<Option<crate::session_store::EntryLocation>>,
    next_before_seq: Option<i64>,
    next_older_session: Option<String>,
    history_start: usize,
    history_end: usize,
    returned_boundaries: Vec<usize>,
    log_start: usize,
}

pub struct WebAttach {
    pub entries: Vec<SessionEntry>,
    pub locations: Vec<Option<crate::session_store::WebEntryLocation>>,
    pub next_before_seq: Option<i64>,
    pub next_older_session: Option<String>,
    pub replay: Vec<WebReplayEvent>,
    pub status: SessionStatus,
    pub usage: Option<AgentEvent>,
    pub usage_pre_compaction: bool,
    pub live: broadcast::Receiver<AgentEvent>,
    pub status_live: watch::Receiver<SessionStatus>,
}

#[derive(Clone, serde::Serialize)]
pub struct WebReplayEvent {
    pub event: AgentEvent,
    pub after_head: bool,
    pub transient: bool,
    /// Logical insertion point within the returned head entries. `None` is
    /// reserved for the post-head active-stream bridge.
    pub head_boundary: Option<usize>,
}

struct Shared {
    log: Vec<LogEvent>,
    history_boundary: usize,
    web_head: Option<WebHead>,
    events: broadcast::Sender<AgentEvent>,
    status: watch::Sender<SessionStatus>,
    /// Start of the current CONTINUOUS Idle stretch, maintained by
    /// [`Self::publish_status`]: every transition into Idle starts a new
    /// stretch, a repeated Idle publish keeps the existing one, and any other
    /// status clears it. Readers use this instead of sampling the watch
    /// value, so a Busy→Idle pair that the watch coalesces still re-arms the
    /// full wait.
    idle_since: Option<tokio::time::Instant>,
    /// Process-local pending root human-input request. It is claimed under
    /// the same mutex as command admission, so answer/cancel cannot race
    /// into two winners.
    waiting_input: Option<UserInputRequest>,
    input_claimed: bool,
    /// The mid-call ask this session has already admitted but not published
    /// yet: `ask_user` only ENQUEUES the question, so without this reservation
    /// two callers would both be told `Ok` and the runner would surface them
    /// one after the other. Holds the request's `call_id`; the runner consumes
    /// it when it publishes the question (the slot is then `waiting_input`),
    /// and every path that drops an enqueued ask releases it again.
    ask_reserved: Option<String>,
    /// Process-local asynchronous questions (`request_user_input` with
    /// `async: true`), keyed by the tool call id. Nothing here is durable: a
    /// restart drops unanswered questions.
    pending_questions: std::collections::HashMap<String, PendingQuestion>,
    compaction_streaming: bool,
    // Producer-owned web projection state. It is updated where usage is
    // emitted, rather than reconstructed from presentation text on attach.
    latest_usage: Option<AgentEvent>,
    usage_pre_compaction: bool,
    commands_open: bool,
    /// Whether this session may suspend on a question and wait for a human
    /// answer. Only the root/main session installs its single
    /// `WaitingInput` frontend (`with_user_input_allowed`); delegate, btw and
    /// fork runners keep `false`, so `request_user_input` fails back to their
    /// model and a tool's mid-call ask (`SessionHandle::ask_user`) refuses
    /// instead of parking a turn nobody can answer.
    user_input_allowed: bool,
    /// Latest goal snapshot, mirrored from the runner for UI reads
    /// (REPL `/goal`, TUI GoalBar, web `GET /api/sessions/{id}/goal`).
    goal: Option<crate::agent::GoalSnapshot>,
    /// Live Goal continuation projection mirrored from the runner. Pure
    /// process-local state; never part of the goal revision or model context.
    goal_continuation: crate::agent::GoalContinuation,
    /// The session's live routing identity — `(profile key, context window)`
    /// installed by a runtime `/model` switch — or `None` while the startup
    /// model still applies. Fork admission reads it so a forked child never
    /// inherits the model captured when the parent was built.
    live_model: Option<(String, Option<u64>)>,
    /// Goal-admission state only: ids of this session's own live
    /// `delegate`/btw children whose completion is not durably committed yet.
    /// Registered at spawn (before the wrapper's work runs) and released only
    /// by `commit_backgrounds` after append + owner ack — never by registry
    /// removal, Cancel, or a failed append. It owns no work and gates FRESH
    /// automatic Goal turns only.
    goal_children: std::collections::HashSet<u64>,
    /// Whether the session's current model accepts image input. Kept in sync
    /// at construction and runtime model switches so Web image admission can
    /// reject an image prompt explicitly instead of queueing something the
    /// model would drop.
    supports_vision: bool,
    /// Whether the session's current model's wire can carry user audio.
    /// Mirrors `supports_vision`: kept in sync at construction and runtime
    /// model switches so Web audio admission rejects audio explicitly when
    /// the wire cannot send it.
    supports_audio: bool,
}
impl Shared {
    /// Publish a status transition and maintain [`Self::idle_since`].
    ///
    /// This is the single writer shape for a status change. `send_replace`
    /// always publishes (even an unchanged Idle), so the streak rule lives
    /// here rather than in each caller: a transition INTO Idle starts a new
    /// continuous stretch, a repeated Idle publish keeps it, and any other
    /// status clears it. The streak is updated BEFORE the watch value, under
    /// the same mutex, so a reader that observes Idle can never observe a
    /// stale or cleared streak.
    fn publish_status(&mut self, status: SessionStatus) -> SessionStatus {
        let previous = self.status.borrow().clone();
        match (&status, &previous) {
            (SessionStatus::Idle, SessionStatus::Idle) => {
                self.idle_since
                    .get_or_insert_with(tokio::time::Instant::now);
            }
            (SessionStatus::Idle, _) => {
                self.idle_since = Some(tokio::time::Instant::now());
            }
            _ => self.idle_since = None,
        }
        self.status.send_replace(status);
        previous
    }

    fn set_history_boundary(&mut self, history_boundary: usize) {
        self.history_boundary = history_boundary;
    }

    fn record_web_projection(&mut self, event: &AgentEvent) {
        if matches!(event, AgentEvent::Usage { .. }) {
            self.latest_usage = Some(event.clone());
        }
    }

    fn emit_presentation(&mut self, event: AgentEvent) {
        self.record_web_projection(&event);
        self.log.push(LogEvent {
            event: event.clone(),
            history_boundary: self.history_boundary,
            transient: true,
        });
        let _ = self.events.send(event);
    }

    fn emit_durable(&mut self, event: AgentEvent) {
        self.record_web_projection(&event);
        self.log.push(LogEvent {
            event: event.clone(),
            history_boundary: self.history_boundary,
            transient: false,
        });
        let _ = self.events.send(event);
    }

    fn emit_agent(&mut self, event: AgentEvent) {
        // Agent owns only ephemeral model/provider projections. Runner
        // commit sites explicitly publish durable projections after their
        // SessionEntry append; do not infer ownership from an event variant.
        if self.compaction_streaming
            && matches!(
                event,
                AgentEvent::AssistantDelta(_) | AgentEvent::ReasoningDelta(_)
            )
        {
            let _ = self.events.send(event);
        } else {
            self.emit_presentation(event);
        }
    }

    /// Re-publish the CURRENT status so an `event: status` frame that carries
    /// the pending-question array (process-local state outside `SessionStatus`)
    /// is never stale. The value is unchanged, so no metadata touch happens.
    fn republish_status(&mut self) {
        let current = self.status.borrow().clone();
        self.status.send_replace(current);
    }

    /// Register one asynchronous question (`async: true`). Pure memory: the
    /// model already got its receipt, nothing here is persisted.
    fn register_pending_question(&mut self, request: UserInputRequest) {
        self.pending_questions.insert(
            request.call_id.clone(),
            PendingQuestion {
                request,
                claimed: false,
            },
        );
        self.republish_status();
    }

    /// The user-shaped Notice an accepted answer commits. `None` means the id
    /// is unknown, already answered, not claimed, or carries an empty answer:
    /// such a command is ignored, never turned into a second Notice.
    ///
    /// Asynchronous questions are asked one at a time (`parse_questions`
    /// refuses a batch there), so this always writes the ONE question the id
    /// belongs to. A blocking batch never comes through here: its answers are
    /// consumed from the command queue by the intercepted call itself.
    fn answer_notice(&self, call_id: &str, answers: &[(String, String)]) -> Option<String> {
        let pending = self
            .pending_questions
            .get(call_id)
            .filter(|pending| pending.claimed)?;
        let question = pending.request.questions.first()?;
        let (id, value) = answers.first()?;
        if id != &question.id || value.trim().is_empty() {
            return None;
        }
        Some(format!(
            "[question {}]\nQuestion: {}\n[answer]\n{}",
            pending.request.call_id, question.prompt, value
        ))
    }

    /// Drop a committed answer's registration (one Notice per question) and
    /// refresh the status frame so the question disappears from it.
    fn resolve_pending_question(&mut self, call_id: &str) {
        if self.pending_questions.remove(call_id).is_some() {
            self.republish_status();
        }
    }
}

/// Cloneable frontend end. Dropping every handle closes the runner command channel.
#[derive(Clone)]
pub struct SessionHandle {
    shared: Arc<Mutex<Shared>>,
    commands: mpsc::UnboundedSender<SessionCommand>,
    /// The agent's background ingress — the same channel the PR watcher sends
    /// its `AgentEvent::Notice` into. A server-level watcher (GitHub account
    /// notifications) delivers one automatic Notice here; the runner commits
    /// it as a durable `Notice` at its next safe point and arms one ordinary
    /// turn, never interrupting a busy turn.
    background: mpsc::UnboundedSender<AgentEvent>,
}

/// Non-owning live command endpoint. It cannot keep a runner alive.
#[derive(Clone)]
pub struct WeakSessionHandle {
    shared: Weak<Mutex<Shared>>,
    commands: WeakUnboundedSender<SessionCommand>,
}

impl WeakSessionHandle {
    /// A live subscription to this session's status watch, or `None` once the
    /// runner state is gone. Unlike a [`SessionHandle`], the receiver holds no
    /// strong reference: a watcher parked on `changed()` can never keep the
    /// session alive, and the channel itself closes with the runner.
    pub fn status(&self) -> Option<watch::Receiver<SessionStatus>> {
        Some(self.shared.upgrade()?.lock().unwrap().status.subscribe())
    }

    /// The current status plus the start of its CONTINUOUS Idle stretch, read
    /// under the runner mutex (one consistent value). `None` means the runner
    /// state is gone; the inner `None` means the status is not Idle.
    pub(crate) fn status_and_idle_since(
        &self,
    ) -> Option<(SessionStatus, Option<tokio::time::Instant>)> {
        let shared = self.shared.upgrade()?;
        let shared = shared.lock().unwrap();
        Some((shared.status.borrow().clone(), shared.idle_since))
    }

    /// Run `decide` only while this session is still in the SAME continuous
    /// Idle stretch that began at `idle_since`, with the runner mutex held.
    ///
    /// That makes the status check and the caller's send decision one step:
    /// no Busy/Finished transition can interleave after the check. `decide`
    /// must be synchronous (no await) and must not outlive it; the upgraded
    /// session state is released before this method returns, so a watcher
    /// cannot keep a child alive. When `decide` touches the shared background
    /// registry the lock order is session mutex → registry (never the
    /// reverse).
    pub(crate) fn while_continuously_idle<R>(
        &self,
        idle_since: tokio::time::Instant,
        decide: impl FnOnce() -> R,
    ) -> Option<R> {
        let shared = self.shared.upgrade()?;
        let shared = shared.lock().unwrap();
        if !matches!(*shared.status.borrow(), SessionStatus::Idle)
            || shared.idle_since != Some(idle_since)
        {
            return None;
        }
        Some(decide())
    }

    /// The process-local asynchronous questions this session still awaits
    /// (`call_id` order). Losing the runner state yields an empty list.
    pub fn pending_questions(&self) -> Vec<UserInputRequest> {
        match self.shared.upgrade() {
            Some(shared) => pending_questions(&shared.lock().unwrap()),
            None => Vec::new(),
        }
    }

    /// Queue an agent message only while both the runner state and command
    /// channel still exist. Losing either is a normal live-endpoint failure.
    pub fn send_agent_message(&self, source: String, body: String) -> Result<(), String> {
        let Some(shared) = self.shared.upgrade() else {
            return Err("target session is no longer live".into());
        };
        let Some(commands) = self.commands.upgrade() else {
            return Err("target session is no longer live".into());
        };
        let mut shared = shared.lock().unwrap();
        if !shared.commands_open || commands.is_closed() {
            return Err("target session is no longer live".into());
        }
        commands
            .send(SessionCommand::AgentMessage { source, body })
            .map_err(|_| {
                shared.commands_open = false;
                "target session is no longer live".to_owned()
            })
    }

    /// Register one just-spawned live child (`delegate` / btw fork) as this
    /// session's own outstanding background work for Goal admission. Called
    /// from the spawn path's `on_id` hook, i.e. before the wrapper work is
    /// released; `false` means the session is no longer live (nothing to
    /// gate). The child itself is never affected.
    pub fn register_goal_child(&self, id: u64) -> bool {
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        let mut shared = shared.lock().unwrap();
        if !shared.commands_open {
            return false;
        }
        shared.goal_children.insert(id);
        true
    }

    /// The session's live model identity — `(profile key, context window)`
    /// installed by the last runtime `/model` switch — or `None` while the
    /// startup model still applies. A `fork` delegate reads it so the child
    /// runs and reports the parent's CURRENT model, never the one captured
    /// when the parent was built.
    pub fn live_model(&self) -> Option<(String, Option<u64>)> {
        self.shared.upgrade()?.lock().unwrap().live_model.clone()
    }

    /// Test-only: this session's registered Goal children, so spawn-path
    /// tests can assert the `on_id` registration without driving a full
    /// automatic Goal turn.
    #[cfg(test)]
    pub(crate) fn goal_children(&self) -> Vec<u64> {
        let Some(shared) = self.shared.upgrade() else {
            return Vec::new();
        };
        let mut ids: Vec<u64> = shared
            .lock()
            .unwrap()
            .goal_children
            .iter()
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }
}

impl SessionHandle {
    /// Produce a non-owning endpoint for a child tool. Unlike a handle clone,
    /// this does not keep command intake open or retain the runner state.
    pub fn downgrade(&self) -> WeakSessionHandle {
        WeakSessionHandle {
            shared: Arc::downgrade(&self.shared),
            commands: self.commands.downgrade(),
        }
    }
    /// The one admission gate every prompt/notice submission uses: the
    /// runner has not finalized and its command channel is still open.
    fn admits(&self, shared: &Shared) -> bool {
        shared.commands_open && !self.commands.is_closed()
    }
    /// Whether this live endpoint currently satisfies the same admission
    /// condition a prompt or automatic notice must pass. A finished runner
    /// and a handle whose command receiver is gone both answer `false`.
    pub(crate) fn is_admitting(&self) -> bool {
        let shared = self.shared.lock().unwrap();
        self.admits(&shared)
    }
    /// Deliver one automatic background `Notice` through the session's
    /// existing background ingress (the PR watcher's channel). The runner
    /// commits it at its next safe point as a durable `SessionEntry::Notice`
    /// and arms one ordinary turn; a busy turn is never interrupted or
    /// preempted. `false` means the session is no longer accepting work or
    /// its runner is gone.
    pub fn submit_automatic_notice(&self, text: String) -> bool {
        let shared = self.shared.lock().unwrap();
        if !self.admits(&shared) {
            return false;
        }
        self.background.send(AgentEvent::Notice(text)).is_ok()
    }
    /// Admit an agent message without turning it into a human prompt. The
    /// shared admission lock also serializes against finalization.
    pub fn send_agent_message(&self, source: String, body: String) -> Result<(), String> {
        let mut shared = self.shared.lock().unwrap();
        if !shared.commands_open || self.commands.is_closed() {
            return Err("target session is no longer live".into());
        }
        self.commands
            .send(SessionCommand::AgentMessage { source, body })
            .map_err(|_| {
                shared.commands_open = false;
                "target session is no longer live".to_owned()
            })
    }

    pub fn prompt(&self, prompt: impl Into<String>) {
        self.prompt_inner(prompt.into(), Vec::new(), Vec::new(), Vec::new());
    }

    /// Submit a web prompt atomically. While waiting for root user input the
    /// prompt is claimed as that answer; otherwise it is queued normally.
    pub fn submit_prompt(&self, prompt: String) -> PromptSubmission {
        self.submit_prompt_with_call_id(None, prompt)
    }

    /// Submit a plain prompt carrying image references. Images are only valid
    /// on an ordinary prompt: they never answer a waiting question, never
    /// ride a `call_id`, and a non-vision model refuses them explicitly
    /// instead of silently dropping them.
    pub fn submit_prompt_with_images(
        &self,
        prompt: String,
        images: Vec<ImagePart>,
    ) -> PromptSubmission {
        self.submit_prompt_with_media(prompt, images, Vec::new())
    }

    /// Submit a plain prompt carrying image and/or audio references. Media
    /// is only valid on an ordinary prompt: it never answers a waiting
    /// question, never rides a `call_id`, and a model whose wire cannot
    /// carry that medium refuses it explicitly instead of silently dropping
    /// it.
    pub fn submit_prompt_with_media(
        &self,
        prompt: String,
        images: Vec<ImagePart>,
        audios: Vec<AudioPart>,
    ) -> PromptSubmission {
        self.submit_prompt_with_attachments(prompt, images, audios, Vec::new())
    }

    /// Submit a plain prompt carrying image, audio, and/or video references.
    /// Video references require a vision-capable model. Attachments are only
    /// valid on an ordinary prompt: they never answer a waiting question,
    /// never ride a `call_id`, and a model that cannot consume the medium
    /// refuses them explicitly instead of silently dropping them.
    pub fn submit_prompt_with_attachments(
        &self,
        prompt: String,
        images: Vec<ImagePart>,
        audios: Vec<AudioPart>,
        videos: Vec<crate::video::VideoPart>,
    ) -> PromptSubmission {
        if images.is_empty() && audios.is_empty() && videos.is_empty() {
            return self.submit_prompt_with_call_id(None, prompt);
        }
        let mut shared = self.shared.lock().unwrap();
        if !shared.commands_open || self.commands.is_closed() {
            return PromptSubmission::Closed;
        }
        if shared.waiting_input.is_some() {
            return PromptSubmission::Invalid(
                if audios.is_empty() && videos.is_empty() {
                    "images cannot answer a waiting question"
                } else {
                    "attachments cannot answer a waiting question"
                }
                .to_owned(),
            );
        }
        if !images.is_empty() && !shared.supports_vision {
            return PromptSubmission::Invalid(
                "当前模型不支持图片输入 (model does not support image input)".to_owned(),
            );
        }
        if !videos.is_empty() && !shared.supports_vision {
            return PromptSubmission::Invalid(
                "当前模型不支持视频输入 (model does not support video input; video references require a vision-capable model)".to_owned(),
            );
        }
        if !audios.is_empty() && !shared.supports_audio {
            return PromptSubmission::Invalid(
                "当前模型不支持音频输入 (model does not support audio input)".to_owned(),
            );
        }
        let label = queued_prompt_text(&prompt, &images, &audios, &videos);
        let command = if !videos.is_empty() {
            SessionCommand::PromptWithAttachments {
                text: prompt,
                images,
                audios,
                videos,
            }
        } else if audios.is_empty() {
            SessionCommand::PromptWithImages {
                text: prompt,
                images,
            }
        } else {
            SessionCommand::PromptWithMedia {
                text: prompt,
                images,
                audios,
            }
        };
        if self.commands.send(command).is_err() {
            shared.commands_open = false;
            return PromptSubmission::Closed;
        }
        if matches!(
            *shared.status.borrow(),
            SessionStatus::Busy | SessionStatus::Compacting
        ) {
            shared.emit_presentation(AgentEvent::PromptQueued(label));
        }
        PromptSubmission::Queued
    }

    /// Submit text with an optional call-id binding. A provided id must name
    /// the currently open blocking request or an unanswered asynchronous
    /// question; absence is never allowed to infer a wait.
    pub fn submit_prompt_with_call_id(
        &self,
        call_id: Option<String>,
        prompt: String,
    ) -> PromptSubmission {
        let mut shared = self.shared.lock().unwrap();
        if !shared.commands_open || self.commands.is_closed() {
            return PromptSubmission::Closed;
        }
        if let Some(request) = shared.waiting_input.as_ref() {
            if call_id.as_deref() == Some(request.call_id.as_str()) {
                // The ask is already taken (another frontend answered it and the
                // runner has not retired it yet). That is a lost race, not a
                // malformed body: answer Conflict BEFORE judging the text, or a
                // client that lost would be told its request shape was wrong.
                if shared.input_claimed {
                    return PromptSubmission::Conflict;
                }
                // One text answers a ONE-question ask (the TUI composer and an
                // ACP permission question). A batch of questions needs one
                // answer per id, which only `submit_answers` can carry.
                let single = match request.questions.as_slice() {
                    [question] => vec![(question.id.clone(), prompt.clone())],
                    questions => {
                        return PromptSubmission::Invalid(format!(
                            "this request has {} questions; answer every one of them at once ({})",
                            questions.len(),
                            questions
                                .iter()
                                .map(|question| format!("\"{}\": <answer>", question.id))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                };
                let answer_call_id = request.call_id.clone();
                return self.submit_answers_locked(&mut shared, answer_call_id, single);
            }
            // A blocking question is open, but this id names an asynchronous
            // one: answer that (any order, any time) or reject.
            if let Some(id) = call_id.as_deref()
                && let Some(submission) = self.claim_async_answer(&mut shared, id, prompt)
            {
                return submission;
            }
            return PromptSubmission::Conflict;
        }
        if let Some(id) = call_id {
            // Asynchronous questions are answerable while a turn runs and
            // from an idle session alike; an unknown or already answered id
            // is a conflict, never a prompt.
            return self
                .claim_async_answer(&mut shared, &id, prompt)
                .unwrap_or(PromptSubmission::Conflict);
        }
        let command = SessionCommand::Prompt(prompt.clone());
        if self.commands.send(command).is_err() {
            shared.commands_open = false;
            return PromptSubmission::Closed;
        }
        if matches!(
            *shared.status.borrow(),
            SessionStatus::Busy | SessionStatus::Compacting
        ) {
            shared.emit_presentation(AgentEvent::PromptQueued(prompt));
        }
        PromptSubmission::Queued
    }

    /// Submit a STRUCTURED answer to the open blocking request: one entry per
    /// question, each identified by its question id (this is the multi-question
    /// entrance — one answer per card, submitted together).
    ///
    /// `call_id` must name the currently open blocking request, and `answers`
    /// must cover its questions exactly once each; anything else is a
    /// [`PromptSubmission::Conflict`] (a different ask is open / already
    /// answered) or an [`PromptSubmission::Invalid`] naming what is missing, so
    /// the request stays answerable. Every value goes through the same
    /// `resolve_answer` rule the single-text path uses (an ACP permission
    /// question still refuses text that is not one of its option ids).
    pub fn submit_answers(
        &self,
        call_id: String,
        answers: Vec<(String, String)>,
    ) -> PromptSubmission {
        let mut shared = self.shared.lock().unwrap();
        if !shared.commands_open || self.commands.is_closed() {
            return PromptSubmission::Closed;
        }
        self.submit_answers_locked(&mut shared, call_id, answers)
    }

    /// The body of [`Self::submit_answers`] with the admission lock already
    /// held, so the single-text entrance and the structured one share every
    /// validation rule and every claim.
    fn submit_answers_locked(
        &self,
        shared: &mut Shared,
        call_id: String,
        answers: Vec<(String, String)>,
    ) -> PromptSubmission {
        let Some(request) = shared.waiting_input.as_ref() else {
            return PromptSubmission::Conflict;
        };
        if request.call_id != call_id {
            return PromptSubmission::Conflict;
        }
        if shared.input_claimed {
            return PromptSubmission::Conflict;
        }
        let (resolved, option) = match resolve_answers(request, &answers) {
            Ok(resolved) => resolved,
            Err(error) => return PromptSubmission::Invalid(error),
        };
        if self
            .commands
            .send(SessionCommand::Answer {
                call_id,
                answers: resolved,
                option,
            })
            .is_err()
        {
            shared.commands_open = false;
            return PromptSubmission::Closed;
        }
        shared.input_claimed = true;
        PromptSubmission::Answered
    }

    /// Claim one process-local asynchronous question and send its answer
    /// command. `None` means no such unclaimed question (unknown id, already
    /// answered, or an empty answer that must leave the question answerable).
    /// An answer that is not one of the question's option ids is rejected
    /// (`Invalid`) without claiming it, so it stays answerable.
    fn claim_async_answer(
        &self,
        shared: &mut Shared,
        call_id: &str,
        prompt: String,
    ) -> Option<PromptSubmission> {
        if prompt.trim().is_empty() {
            return None;
        }
        let question = shared
            .pending_questions
            .get(call_id)
            .filter(|pending| !pending.claimed)
            .and_then(|pending| pending.request.questions.first())?;
        let resolved = match resolve_answer(question, &prompt) {
            Ok(resolved) => resolved,
            Err(error) => return Some(PromptSubmission::Invalid(error)),
        };
        if self
            .commands
            .send(SessionCommand::Answer {
                call_id: call_id.to_owned(),
                answers: vec![(question.id.clone(), resolved.value)],
                option: resolved.option,
            })
            .is_err()
        {
            shared.commands_open = false;
            return Some(PromptSubmission::Closed);
        }
        if let Some(pending) = shared.pending_questions.get_mut(call_id) {
            pending.claimed = true;
        }
        Some(PromptSubmission::Answered)
    }

    /// Ask the human ONE question from inside a running tool call.
    ///
    /// Only the runner may suspend a turn, so this sends the question through
    /// the session's own command channel and returns the receiver the tool
    /// awaits: the runner parks the turn exactly like the blocking
    /// `request_user_input` interception (`WaitingInput` + first-answer claims
    /// it, and the answer must name one of the question's option ids). The
    /// reply is the chosen option id; `None` means cancelled — and the
    /// receiver resolves the same way if the session drops the question (its
    /// turn was cancelled, or this tool stopped waiting for it).
    ///
    /// `Err` means this call must NOT wait, and the reason decides what the
    /// caller may do next: only [`AskRefusal::NoFrontend`] licenses a fallback
    /// policy of the tool's own. A refusal because another question is open
    /// must NEVER be answered by such a policy — that is how an unasked
    /// approval would be granted — so it is a distinct variant, not a string.
    ///
    /// The slot is reserved HERE, not when the runner publishes the question:
    /// this call only enqueues it, so two callers would otherwise both be told
    /// `Ok` and be surfaced one after the other. The second caller is refused
    /// `Busy` deterministically until the first question has been published
    /// and answered (or dismissed).
    pub fn ask_user(
        &self,
        request: UserInputRequest,
    ) -> Result<oneshot::Receiver<Option<String>>, AskRefusal> {
        let mut shared = self.shared.lock().unwrap();
        // Liveness first: `NoFrontend` licenses a policy fallback of the
        // caller's own, so it must never be the answer for a handle whose
        // session is already gone — nothing would apply that policy.
        if !shared.commands_open || self.commands.is_closed() {
            return Err(AskRefusal::Closed);
        }
        if !shared.user_input_allowed {
            return Err(AskRefusal::NoFrontend);
        }
        if shared.waiting_input.is_some() || shared.ask_reserved.is_some() {
            return Err(AskRefusal::Busy);
        }
        let call_id = request.call_id.clone();
        let (reply, answer) = oneshot::channel();
        shared.ask_reserved = Some(call_id.clone());
        let reply = AskSender {
            sender: Some(reply),
            shared: Arc::clone(&self.shared),
            call_id,
        };
        // Never hold this mutex across a value whose `Drop` re-locks it.
        drop(shared);
        let closed = self
            .commands
            .send(SessionCommand::AskUser { request, reply })
            .is_err();
        if closed {
            // A failed send drops the command, and with it the reservation, so
            // the second caller of `ask_user` is not blocked by a dead hold.
            self.shared.lock().unwrap().commands_open = false;
            return Err(AskRefusal::Closed);
        }
        Ok(answer)
    }

    /// Queue a prompt with an image attached; the image rides along as a
    /// reference on the resulting `Message::User`.
    pub fn prompt_with_image(&self, prompt: impl Into<String>, image: ImagePart) {
        self.prompt_inner(prompt.into(), vec![image], Vec::new(), Vec::new());
    }

    /// Queue a prompt with audio and/or image references attached.
    pub fn prompt_with_media(
        &self,
        prompt: impl Into<String>,
        images: Vec<ImagePart>,
        audios: Vec<AudioPart>,
    ) {
        self.prompt_inner(prompt.into(), images, audios, Vec::new());
    }

    /// Queue a prompt with image, audio, and/or video references attached.
    /// Video-only prompts are allowed; videos ride on `Message::User.videos`
    /// and survive a queued model switch.
    pub fn prompt_with_attachments(
        &self,
        prompt: impl Into<String>,
        images: Vec<ImagePart>,
        audios: Vec<AudioPart>,
        videos: Vec<crate::video::VideoPart>,
    ) {
        self.prompt_inner(prompt.into(), images, audios, videos);
    }

    fn prompt_inner(
        &self,
        prompt: String,
        images: Vec<ImagePart>,
        audios: Vec<AudioPart>,
        videos: Vec<crate::video::VideoPart>,
    ) {
        let mut shared = self.shared.lock().unwrap();
        // A waiting request is answerable only through the structured Web
        // entrance; never let another frontend turn it into a normal prompt.
        if shared.waiting_input.is_some() {
            return;
        }
        if !shared.commands_open || self.commands.is_closed() {
            return;
        }
        let label = queued_prompt_text(&prompt, &images, &audios, &videos);
        let command = if images.is_empty() && audios.is_empty() && videos.is_empty() {
            SessionCommand::Prompt(prompt)
        } else if !videos.is_empty() {
            SessionCommand::PromptWithAttachments {
                text: prompt,
                images,
                audios,
                videos,
            }
        } else if audios.is_empty() {
            SessionCommand::PromptWithImages {
                text: prompt,
                images,
            }
        } else {
            SessionCommand::PromptWithMedia {
                text: prompt,
                images,
                audios,
            }
        };
        if self.commands.send(command).is_ok() {
            if matches!(
                *shared.status.borrow(),
                SessionStatus::Busy | SessionStatus::Compacting
            ) {
                shared.emit_presentation(AgentEvent::PromptQueued(label));
            }
        } else {
            shared.commands_open = false;
        }
    }
    /// Cancel == release: sends `SessionCommand::Cancel` through the command
    /// channel, consumed at the next operation boundary (round, tool,
    /// compaction, or idle). It preempts the in-flight operation but does
    /// NOT terminate the session. With prompts queued, the outer loop drains
    /// the batch into a fresh turn that ends naturally; with none queued, a
    /// FinishWhenIdle runner finalizes `Cancelled` right here, and a
    /// WaitForInput runner returns to Idle and stays usable.
    ///
    /// To hard-terminate a subagent use the tasks-panel cancel (which aborts
    /// it through its parent's background-task registry); `cancel` never
    /// ends the session itself.
    pub fn cancel(&self) {
        let mut shared = self.shared.lock().unwrap();
        // Claim a waiting request before enqueueing cancel. A concurrent Web
        // answer then deterministically loses (and cannot become a prompt).
        if shared.waiting_input.is_some() {
            shared.input_claimed = true;
        }
        if shared.commands_open
            && !self.commands.is_closed()
            && self.commands.send(SessionCommand::Cancel).is_err()
        {
            shared.commands_open = false;
        }
    }
    pub fn compact(&self) {
        let mut shared = self.shared.lock().unwrap();
        if shared.commands_open
            && !self.commands.is_closed()
            && self.commands.send(SessionCommand::Compact).is_err()
        {
            shared.commands_open = false;
        }
    }
    /// Switch the session's model and context window at runtime. The caller
    /// resolves the profile (web/TUI `/model`); the runner installs both from
    /// its next call on.
    pub fn switch_model(&self, profile: &str, model: Box<dyn Model>, context_window: Option<u64>) {
        let supports_vision = model.supports_vision();
        let supports_audio = model.supports_audio();
        let mut shared = self.shared.lock().unwrap();
        if shared.commands_open
            && !self.commands.is_closed()
            && self
                .commands
                .send(SessionCommand::SwitchModel {
                    profile: profile.to_owned(),
                    model,
                    context_window,
                })
                .is_ok()
        {
            // Admission sees the new model's vision/audio capability before
            // the runner processes the switch (same FIFO channel ordering
            // keeps a following media prompt behind it).
            shared.supports_vision = supports_vision;
            shared.supports_audio = supports_audio;
        } else if shared.commands_open {
            shared.commands_open = false;
        }
    }
    /// Wake this session's PR/issue watcher for one ORDINARY poll ("check
    /// now"). The request rides the existing steering command channel; the
    /// runner forwards it to the watcher it owns and the watcher answers what
    /// the wake did (`None` = no watcher to wake). A closed channel is the
    /// same "no longer live" failure every other steering call reports.
    pub fn watch_refs_now(
        &self,
    ) -> Result<oneshot::Receiver<Option<crate::ref_watch::Wake>>, String> {
        let mut shared = self.shared.lock().unwrap();
        if !shared.commands_open || self.commands.is_closed() {
            return Err("target session is no longer live".into());
        }
        let (reply, answer) = oneshot::channel();
        if self
            .commands
            .send(SessionCommand::WatchRefs { reply })
            .is_err()
        {
            shared.commands_open = false;
            return Err("target session is no longer live".to_owned());
        }
        Ok(answer)
    }

    /// Queue a human goal mutation (create / pause / resume / clear). The
    /// runner applies it at the next safe point and persists a
    /// `GoalUpdated` entry; failures surface as `AgentEvent::Error`.
    /// Returns `true` when the command was accepted for queuing, `false`
    /// when the command channel is closed (session finished or dropped) —
    /// callers must never report a hollow success in that case.
    pub fn goal_command(&self, command: GoalCommand) -> bool {
        let mut shared = self.shared.lock().unwrap();
        if shared.commands_open && !self.commands.is_closed() {
            if self.commands.send(SessionCommand::Goal(command)).is_err() {
                shared.commands_open = false;
                return false;
            }
            return true;
        }
        false
    }
    /// Arm (or replace) the runner-local goal continuation driver. The
    /// budget is converted through `Into`: `None` is unlimited (legacy),
    /// `Some(tokens)` is the net-new token cap, and
    /// [`crate::agent::GoalContinuationBudget`] selects tokens or turns.
    /// Queuing is not applying: the runner answers at its next safe point
    /// with a real armed/error feedback event.
    pub fn continue_goal(&self, budget: impl Into<crate::agent::GoalContinuationBudget>) -> bool {
        let budget = budget.into();
        let mut shared = self.shared.lock().unwrap();
        if shared.commands_open && !self.commands.is_closed() {
            if self
                .commands
                .send(SessionCommand::Continue(budget))
                .is_err()
            {
                shared.commands_open = false;
                return false;
            }
            return true;
        }
        false
    }
    /// The latest committed goal snapshot (`None` = none/cleared). Pure
    /// read for UIs; mutations go through [`Self::goal_command`] or the
    /// model's `update_goal` tool.
    pub fn goal(&self) -> Option<crate::agent::GoalSnapshot> {
        self.shared.lock().unwrap().goal.clone()
    }
    /// The live Goal continuation projection: state, unit, total, current
    /// remaining balance and the last readable stop reason. Pure read shared
    /// by the REPL, TUI (including attached subagents), HTTP GET /goal and
    /// the model's `get_goal` tool.
    pub fn goal_continuation(&self) -> crate::agent::GoalContinuation {
        self.shared.lock().unwrap().goal_continuation.clone()
    }
    pub async fn web_attach(&self) -> anyhow::Result<WebAttach> {
        let (tx, rx) = oneshot::channel();
        {
            let mut shared = self.shared.lock().unwrap();
            if !shared.commands_open || self.commands.is_closed() {
                shared.commands_open = false;
                return Err(anyhow::anyhow!("session command channel is closed"));
            }
            // Status is descriptive, not an attach-readiness signal. The
            // runner command loop answers only at its own safe points.
            if self.commands.send(SessionCommand::WebAttach(tx)).is_err() {
                shared.commands_open = false;
                return Err(anyhow::anyhow!("session command channel is closed"));
            }
        }
        rx.await
            .map_err(|_| anyhow::anyhow!("session attach reply channel is closed"))
    }

    /// The process-local asynchronous questions this session still awaits
    /// (`call_id` order); source of the `pending_questions` status field.
    pub fn pending_questions(&self) -> Vec<UserInputRequest> {
        pending_questions(&self.shared.lock().unwrap())
    }

    pub fn snapshot(&self) -> Vec<AgentEvent> {
        self.shared
            .lock()
            .unwrap()
            .log
            .iter()
            .map(|item| item.event.clone())
            .collect()
    }
    /// Atomically obtains replay, live subscription, and status snapshot (no attach gap).
    pub fn attach(
        &self,
    ) -> (
        Vec<AgentEvent>,
        broadcast::Receiver<AgentEvent>,
        watch::Receiver<SessionStatus>,
    ) {
        let shared = self.shared.lock().unwrap();
        (
            shared.log.iter().map(|item| item.event.clone()).collect(),
            shared.events.subscribe(),
            shared.status.subscribe(),
        )
    }
    pub fn status(&self) -> watch::Receiver<SessionStatus> {
        self.shared.lock().unwrap().status.subscribe()
    }
}

#[cfg(test)]
pub(crate) struct TestSessionEmitter {
    shared: Arc<Mutex<Shared>>,
    /// Keeps the test handle's background ingress open for its lifetime.
    _background: mpsc::UnboundedReceiver<AgentEvent>,
}
#[cfg(test)]
impl TestSessionEmitter {
    pub(crate) fn emit(&self, event: AgentEvent) {
        self.shared.lock().unwrap().emit_durable(event);
    }
    /// Test-only: force the runner's status watch to a specific value so
    /// tests can simulate a Busy/Compacting/Finished subagent handle
    /// without a live runner task.
    pub(crate) fn set_status(&self, status: SessionStatus) {
        let mut shared = self.shared.lock().unwrap();
        shared.waiting_input = match &status {
            SessionStatus::WaitingInput(request) => Some(request.clone()),
            _ => None,
        };
        shared.input_claimed = false;
        shared.publish_status(status);
    }
    /// Test-only: let this ad-hoc handle answer questions exactly like a root
    /// session (the real gate is installed by `with_user_input_allowed`).
    pub(crate) fn allow_user_input(&self) {
        self.shared.lock().unwrap().user_input_allowed = true;
    }
    /// Test-only: register one process-local asynchronous question exactly as
    /// the runner does, so status/answer tests can exercise the map without
    /// driving a full turn.
    pub(crate) fn register_pending_question(&self, request: UserInputRequest) {
        self.shared
            .lock()
            .unwrap()
            .register_pending_question(request);
    }
    /// Test-only: mirror the runner's post-commit removal of an answered
    /// asynchronous question (the runner only removes it after the Notice is
    /// durably appended).
    pub(crate) fn resolve_pending_question(&self, call_id: &str) {
        self.shared
            .lock()
            .unwrap()
            .resolve_pending_question(call_id);
    }
}
#[cfg(test)]
pub(crate) fn session_test_channel() -> (
    SessionHandle,
    TestSessionEmitter,
    mpsc::UnboundedReceiver<SessionCommand>,
) {
    let (events, _) = broadcast::channel(EVENT_CAPACITY);
    let (status, _) = watch::channel(SessionStatus::Idle);
    let shared = Arc::new(Mutex::new(Shared {
        log: Vec::new(),
        history_boundary: 0,
        web_head: None,
        events,
        status,
        idle_since: Some(tokio::time::Instant::now()),
        compaction_streaming: false,
        latest_usage: None,
        usage_pre_compaction: false,
        commands_open: true,
        user_input_allowed: false,
        waiting_input: None,
        input_claimed: false,
        ask_reserved: None,
        pending_questions: std::collections::HashMap::new(),
        goal: None,
        goal_continuation: crate::agent::GoalContinuation::off(),
        live_model: None,
        goal_children: std::collections::HashSet::new(),
        // Test channel has no model; admit image and audio prompts so
        // HTTP/queue tests exercise their transport without a real runner.
        supports_vision: true,
        supports_audio: true,
    }));
    let (commands, receiver) = mpsc::unbounded_channel();
    let (background, background_receiver) = mpsc::unbounded_channel();
    (
        SessionHandle {
            shared: shared.clone(),
            commands,
            background,
        },
        TestSessionEmitter {
            shared,
            _background: background_receiver,
        },
        receiver,
    )
}

pub struct SessionTask {
    task: Option<JoinHandle<()>>,
}
impl SessionTask {
    /// Abort the underlying runner task (idempotent; the `Drop` impl does
    /// the same on normal exit paths).
    pub fn abort(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    pub fn abort_handle(&self) -> tokio::task::AbortHandle {
        self.task
            .as_ref()
            .expect("task already joined")
            .abort_handle()
    }
}
impl Drop for SessionTask {
    fn drop(&mut self) {
        self.abort();
    }
}
impl SessionTask {
    pub async fn join(mut self) -> Result<(), tokio::task::JoinError> {
        let result = self.task.as_mut().expect("task already joined").await;
        self.task = None;
        result
    }
}

#[cfg(test)]
impl SessionTask {
    /// Test-only constructor: wrap a bare join handle so server tests can
    /// build a `LiveSession` without running a real runner.
    pub(crate) fn from_join_handle(task: JoinHandle<()>) -> Self {
        Self { task: Some(task) }
    }
}

#[derive(Clone, Copy)]
enum CompactionSource {
    Manual,
    Auto,
    Requested,
}
impl CompactionSource {
    fn prefix(self) -> &'static str {
        match self {
            Self::Manual | Self::Requested => "",
            Self::Auto => "auto-",
        }
    }
    fn resume_status(self) -> SessionStatus {
        match self {
            Self::Manual => SessionStatus::Idle,
            Self::Auto | Self::Requested => SessionStatus::Busy,
        }
    }
}

/// Local outcome of steering a release (`Cancel` command) — computed at an
/// operation boundary and never stored on the runner across turns. A Cancel
/// preempts the in-flight operation; what happens next is decided right
/// here by whether prompts are queued and by the idle policy. There is no
/// cross-turn "cancelled" state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Steering {
    /// No release happened; continue the turn normally.
    None,
    /// A release happened and prompts are queued: end the current turn so
    /// the outer loop consumes the queued batch immediately; the new turn
    /// decides the session end naturally.
    ReleasedWithPrompts,
    /// A release happened with no prompts queued: WaitForInput returns to
    /// Idle; FinishWhenIdle finalizes `Cancelled` right here (no
    /// "cancelled but waiting forever" intermediate state).
    ReleasedIdle,
}

enum OperationFlow {
    Done(Steering, bool),
    Released(Steering),
    Finished,
}

/// Outcome of the shared post-compaction safe point (pre-request Codex
/// image-budget auto-compaction and model-requested compaction).
enum PostCompactionFlow {
    /// Continue this turn to the next provider request.
    Continue,
    /// End this turn; the outer loop consumes queued FIFO work.
    BreakTurn,
    /// The runner finalized or terminated: return from `run`.
    Return,
}

enum PendingCommand {
    AgentMessage {
        source: String,
        body: String,
    },
    Prompt {
        text: String,
        queued: bool,
        /// Image references attached to this prompt; become
        /// `Message::User.images` on the committed prompt. Only references
        /// (hash + MIME) are queued, never bytes.
        images: Vec<ImagePart>,
        /// Audio references attached to this prompt; become
        /// `Message::User.audios`. Only references (hash + MIME + format)
        /// are queued, never bytes.
        audios: Vec<AudioPart>,
        /// Video references attached to this prompt; become
        /// `Message::User.videos`. Only references (hash + MIME) are queued,
        /// never bytes; preserved across queued model switches.
        videos: Vec<crate::video::VideoPart>,
        /// `None` for a normal queued prompt. On the FIRST actual deferral
        /// this gets the next FIFO sequence number; a released prompt that is
        /// deferred again keeps its original value, so releases across
        /// multiple capability changes cannot reorder deferred prompts.
        deferred_order: Option<u64>,
    },
    Compact,
    Goal(GoalCommand),
    Continue(crate::agent::GoalContinuationBudget),
    /// A human answer to a process-local asynchronous question. It becomes
    /// one durable user-shaped Notice at the next safe point; it is never a
    /// prompt and never resumes a waiting turn (that is the blocking path).
    Answer {
        call_id: String,
        answers: Vec<(String, String)>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunnerTrigger {
    Goal,
    Background,
    /// Resume an ordinary turn after a queued maintenance operation.
    Resume,
}

pub(crate) struct SessionBootstrap {
    pub(crate) recovery_tasks: Vec<crate::session::UnfinishedTask>,
    pub(crate) legacy: bool,
    pub(crate) initial_entries: Vec<SessionEntry>,
}

pub struct SessionRunner {
    agent: Agent,
    store: SessionStore,
    root: PathBuf,
    /// The directory Git is read from for session links. It defaults to
    /// `root` (a main session stores and works in the same workspace), but a
    /// delegate's transcript/rows live under the parent's persistence root
    /// while it works in its own workspace — and only THAT workspace's
    /// `origin` may be resolved for a bare PR/issue number.
    link_workspace: PathBuf,
    /// `[ref_abbr]` in force (see [`crate::config::RefAbbrPolicy`]): live, so
    /// an abbreviation added by a config edit is accepted by the next
    /// `link_ref` call of this same session.
    ref_abbr: crate::config::RefAbbrPolicy,
    session: String,
    shared: Arc<Mutex<Shared>>,
    /// The PR watcher's background-registry id. It is aborted when this
    /// runner goes away, so the watcher never outlives its session.
    ref_watch: Option<u64>,
    /// The "check now" signal for that watcher. It is the ONLY handle a
    /// session has on its watcher (the command channel carries the request),
    /// so a session without a watcher has nothing to wake.
    ref_watch_wake: Option<mpsc::UnboundedSender<crate::ref_watch::WakeReply>>,
    #[cfg(test)]
    ref_watch_program: Option<String>,
    background: Option<crate::tools::BackgroundTasks>,
    projected_background: Option<Vec<crate::session_store::ProjectedBackgroundTask>>,
    bootstrap_projection_pending: bool,
    commands: mpsc::UnboundedReceiver<SessionCommand>,
    pending: VecDeque<PendingCommand>,
    /// Queued prompts carrying audio that the CURRENTLY installed model's
    /// wire cannot send. They are not consumed (a durable error was already
    /// recorded) and stay out of `pending` so no turn spins on them; they
    /// move back to the front of `pending` as soon as an audio-capable model
    /// is installed (see [`Self::release_deferred_media_prompts`]). If the
    /// session terminates while any are still held, the shared terminal
    /// path ([`Self::finalize_when_idle`]) records one durable + live error
    /// per held prompt naming its attachment hashes before publishing
    /// Finished (see [`Self::fail_deferred_media_prompts`]).
    deferred_media_prompts: VecDeque<PendingCommand>,
    /// Next FIFO order assigned on a prompt's FIRST actual deferral.
    next_deferred_order: u64,
    pending_web_attaches: Vec<oneshot::Sender<WebAttach>>,
    policy: IdlePolicy,
    last_answer: Option<String>,
    /// Internal trigger for the next turn; Goal is the in-memory driver mount.
    armed_trigger: Option<RunnerTrigger>,
    /// Arm the runner-local goal continuation driver. It is never
    /// reconstructed as armed: a restart only restores the last persisted
    /// fact as a stopped state.
    goal_continuation_armed: bool,
    /// What the budget counts (None = unlimited / no budget yet).
    goal_continuation_unit: Option<crate::agent::GoalContinuationUnit>,
    /// The budget total chosen by the last `/goal continue` (None = unlimited).
    goal_continuation_total: Option<u64>,
    /// Remaining budget: net-new tokens or fresh Goal turns left.
    goal_continuation_remaining: Option<u64>,
    /// Runner-side estimate of the current history's token mass from the
    /// last provider usage (`input + context credit`). Seeds a fresh
    /// continuation baseline; process-local, never persisted.
    observed_context_tokens: Option<u64>,
    /// Estimated token mass of context already covered by the CURRENT token
    /// budget. Net-new charging subtracts this from each charged request's
    /// input; `None` means the next charged request's input establishes the
    /// baseline (pre-existing history is free). Reset on re-arm and rebased
    /// after a successful compaction (no refund, no re-charge of old history).
    goal_token_baseline: Option<u64>,
    /// Last readable stop reason (Some while stopped; None while armed/off).
    goal_continuation_reason: Option<String>,
    /// A sync cancel path (the command queue) recorded a stopped fact that
    /// still needs its one durable row; the next async safe point flushes it.
    goal_continuation_fact_pending: bool,
    /// A capped token continuation spent a provider call without usage. It
    /// stops automatic calls only after already-required sibling results
    /// commit.
    goal_continuation_usage_unavailable: bool,
    /// A natural turn end is the only mount point for the driver.
    turn_just_ended: bool,
    /// The last committed fresh-turn notice has not reached a provider
    /// request yet (its turn was abandoned). The next admitted fresh turn
    /// reuses it instead of writing a duplicate.
    goal_notice_unconsumed: bool,
    /// FIFO maintenance interrupted a live turn; resume it without resetting
    /// per-turn tool state. The Goal trigger still carries its charge class.
    maintenance_resume: bool,
    /// A freshly durably committed background Notice or Completion needs one
    /// ordinary provider request. This is intentionally separate from the
    /// Goal/Resume driver state: maintenance and a stopped driver must not
    /// consume it, and multiple fresh entries coalesce into one request.
    pending_regular_reaction: bool,
    /// A deferred main-session completion was committed and its batch has
    /// not been presented yet. Independent of `pending_regular_reaction` so a
    /// Notice-armed turn can never consume (or starve) the batch.
    pending_background_delivery: bool,
    /// The next Background turn was armed FOR the batch: only such a turn may
    /// present pending completions. Cleared when the turn starts.
    background_delivery_armed: bool,
    /// A user Cancel paused the pending batch: it keeps its reports and its
    /// eligibility, but no automatic Background turn may start until a normal
    /// USER turn has ended — a cancel must never be revoked by an immediate
    /// delivery turn of its own.
    background_delivery_after_cancel: bool,
    bootstrap: Option<SessionBootstrap>,
    #[cfg(test)]
    before_finalize: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    before_goal_notice_drain: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    before_goal_continuation_persist: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    before_read_only_tool: Option<Box<dyn FnOnce() + Send>>,
    /// Wait-thrash detectors behind the advisory notices: consecutive-call
    /// chains, per-turn wait counters, and the round being cited. Pure session
    /// state — never persisted, never reconstructed from history — and dropped
    /// by [`PollWatch::invalidate`] when the rounds it cites stop existing
    /// (compaction) or the session moves to another model.
    poll_watch: PollWatch,
}

impl Drop for SessionRunner {
    fn drop(&mut self) {
        {
            let mut shared = self.shared.lock().unwrap();
            shared.commands_open = false;
            // Leaving the runner ends its wait. Clear the continuous-idle
            // streak under the SAME lock `while_continuously_idle` checks: an
            // abort keeps a SessionHandle (and therefore Shared) alive, and a
            // stall watcher that already collected a candidate must not publish
            // it after the runner is gone just because status still reads Idle.
            shared.idle_since = None;
        }
        // The PR watcher is a registry task, and the registry outlives one
        // session (it is shared by the whole process). Its lifecycle is tied
        // here: whatever ends the runner also ends the watcher.
        if let (Some(background), Some(id)) = (self.background.as_ref(), self.ref_watch.take()) {
            background.cancel_with_source(id, CancellationSource::System);
        }
    }
}

fn respond_web_attach_shared(shared: &Arc<Mutex<Shared>>, reply: oneshot::Sender<WebAttach>) {
    let shared = shared.lock().unwrap();
    respond_web_attach_locked(&shared, reply);
}

fn respond_web_attach_locked(shared: &Shared, reply: oneshot::Sender<WebAttach>) {
    let Some(head) = shared.web_head.clone() else {
        return;
    };
    let usage = shared.latest_usage.clone();
    let usage_pre_compaction = shared.usage_pre_compaction;
    let _ = reply.send(WebAttach {
        entries: head.entries,
        locations: head
            .locations
            .iter()
            .map(|location| location.as_ref().map(Into::into))
            .collect(),
        next_before_seq: head.next_before_seq,
        next_older_session: head.next_older_session,
        replay: shared
            .log
            .iter()
            .enumerate()
            .filter(|(i, item)| {
                // The frozen head owns everything before its log boundary.
                // Replay only its post-head bridge; presentation state is
                // reduced below instead of replaying the entire process log.
                // Deltas after the frozen head belong to the active
                // operation and must bridge its visible prefix. Completed
                // history before the cut remains owned by `entries`.
                *i >= head.log_start
                    || (item.transient
                        && !matches!(
                            item.event,
                            AgentEvent::PromptQueued(_)
                                | AgentEvent::PromptConsumed
                                | AgentEvent::AssistantDelta(_)
                                | AgentEvent::ReasoningDelta(_)
                                | AgentEvent::Usage { .. }
                        )
                        && item.history_boundary >= head.history_start
                        && item.history_boundary <= head.history_end)
            })
            .map(|(i, item)| WebReplayEvent {
                event: item.event.clone(),
                after_head: i >= head.log_start,
                transient: item.transient,
                head_boundary: (i < head.log_start).then(|| {
                    let logical = item
                        .history_boundary
                        .saturating_sub(head.history_start)
                        .min(head.history_end.saturating_sub(head.history_start));
                    head.returned_boundaries[logical]
                }),
            })
            .collect(),
        status: shared.status.borrow().clone(),
        usage,
        usage_pre_compaction,
        live: shared.events.subscribe(),
        status_live: shared.status.subscribe(),
    });
}

impl SessionRunner {
    /// Bind the workspace Git is read from for session links (see
    /// [`Self::link_workspace`]). Only a delegate — whose persistence root is
    /// not where it works — needs to call this.
    pub(crate) fn with_link_workspace(mut self, workspace: PathBuf) -> Self {
        self.link_workspace = workspace;
        self
    }

    /// Share the factory's `[ref_abbr]` cell, so `link_ref`'s `ref` accepts
    /// `EE#123` / `EE/stack/66` and a config reload reaches a RUNNING session
    /// (a snapshot per tool call, exactly like [`crate::config::SandboxPolicy`]).
    pub(crate) fn with_ref_abbr(mut self, abbr: crate::config::RefAbbrPolicy) -> Self {
        self.ref_abbr = abbr;
        self
    }

    pub(crate) fn with_background_tasks(
        mut self,
        background: crate::tools::BackgroundTasks,
    ) -> Self {
        self.bootstrap_projection_pending = false;
        self.background = Some(background);
        self
    }

    /// Let this session suspend on `request_user_input` (and on a tool's
    /// mid-call ask, `SessionHandle::ask_user`) until a human answers. Only the
    /// root/main session installs this: it owns the single
    /// `WaitingInput`/answer frontend. Delegate, btw and fork runners keep the
    /// `false` default, so the tool fails back to their model instead of
    /// waiting for an answer nobody can give.
    pub(crate) fn with_user_input_allowed(self) -> Self {
        self.shared.lock().unwrap().user_input_allowed = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_ref_watch_program(mut self, program: String) -> Self {
        self.ref_watch_program = Some(program);
        self
    }

    /// Start the PR/issue watcher for this session. Only the root/main
    /// session construction calls it, next to the link tools it pairs with:
    /// a watcher turns an observed change on a linked PR into an automatic
    /// model turn, which is the main session's job. Delegate, btw and fork
    /// runners are built by `delegate` and never call this, so a child is
    /// structurally incapable of subscribing — there is no role check to
    /// repeat, and no default to turn off.
    ///
    /// It starts HERE rather than in [`Self::start`] so the opt-in lives in
    /// one place: `start` knows nothing about links.
    pub(crate) fn with_ref_watch(mut self) -> Self {
        self.start_ref_watch();
        self
    }

    /// Test-only view of the user-input gate above, so a test can assert which
    /// session classes may park in `WaitingInput` without driving the tool.
    #[cfg(test)]
    pub(crate) fn user_input_allowed_for_test(&self) -> bool {
        self.shared.lock().unwrap().user_input_allowed
    }

    /// The live goal projection a resumed session built its request from. A
    /// head-only resume loads no pre-compaction row, so this proves the
    /// separate goal restore reached the agent.
    #[cfg(test)]
    pub(crate) fn goal_projection_for_test(&self) -> (Option<crate::agent::GoalSnapshot>, bool) {
        (self.agent.goal(), self.agent.goal_cleared())
    }

    async fn sync_background_projection(&mut self) -> bool {
        let Some(background) = self.background.clone() else {
            if self.bootstrap_projection_pending {
                let rows = Vec::new();
                let succeeded = match self
                    .store
                    .project_background_tasks(&self.root, &self.session, &rows)
                    .await
                {
                    Ok(()) => {
                        self.projected_background = Some(rows);
                        true
                    }
                    Err(error) => {
                        tracing::warn!("cannot project background tasks: {error:#}");
                        false
                    }
                };
                self.bootstrap_projection_pending = false;
                return succeeded;
            }
            return false;
        };
        let live: HashSet<u64> = self
            .agent
            .background_task_ids()
            .iter()
            .copied()
            .chain(self.shared.lock().unwrap().goal_children.iter().copied())
            .collect();
        let metadata = background.metadata();
        let previous = self.projected_background.clone().unwrap_or_default();
        let mut rows = live
            .into_iter()
            .filter_map(|id| {
                metadata
                    .iter()
                    .find(|task| task.id == id)
                    .map(|task| crate::session_store::ProjectedBackgroundTask {
                        id,
                        label: task.label.clone(),
                        full_command: task.full_command.clone(),
                        subagent_session_id: task.subagent_session_id.clone(),
                    })
                    .or_else(|| previous.iter().find(|task| task.id == id).cloned())
            })
            .collect::<Vec<_>>();
        rows.sort_by_key(|task| task.id);
        if self.projected_background.as_ref() == Some(&rows) {
            return true;
        }
        match self
            .store
            .project_background_tasks(&self.root, &self.session, &rows)
            .await
        {
            Ok(()) => {
                self.projected_background = Some(rows);
                true
            }
            Err(error) => {
                tracing::warn!("cannot project background tasks: {error:#}");
                false
            }
        }
    }

    fn build(
        mut agent: Agent,
        store: SessionStore,
        root: PathBuf,
        session: String,
        policy: IdlePolicy,
    ) -> (Self, SessionHandle) {
        let workspace = crate::session_store::workspace_root_fingerprint(&root);
        let mut identity = sha2::Sha256::new();
        use sha2::Digest;
        identity.update(workspace.as_bytes());
        identity.update([0]);
        identity.update(session.as_bytes());
        let digest = identity.finalize();
        let request_session_id = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        agent.set_request_session_id(request_session_id);
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let (status, _) = watch::channel(SessionStatus::Idle);
        let replay: Vec<LogEvent> = agent
            .history()
            .iter()
            .filter_map(entry_event)
            .map(|event| LogEvent {
                event,
                history_boundary: agent.history().len(),
                transient: false,
            })
            .collect();
        // Mirror the latest goal snapshot so UIs read it without touching
        // the agent (resume fold: newest GoalUpdated wins — reuse the
        // agent's own fold instead of a second reverse scan).
        let goal = agent.goal();
        // Resume has no live producer yet; seed the explicit web projection
        // from durable typed events without interpreting display text.
        let latest_usage = replay.iter().rev().find_map(|item| match &item.event {
            AgentEvent::Usage { .. } => Some(item.event.clone()),
            _ => None,
        });
        let shared = Arc::new(Mutex::new(Shared {
            log: replay,
            history_boundary: agent.history().len(),
            web_head: None,
            events,
            status,
            idle_since: Some(tokio::time::Instant::now()),
            compaction_streaming: false,
            latest_usage,
            usage_pre_compaction: false,
            commands_open: true,
            user_input_allowed: false,
            waiting_input: None,
            input_claimed: false,
            ask_reserved: None,
            pending_questions: std::collections::HashMap::new(),
            goal,
            goal_continuation: crate::agent::GoalContinuation::off(),
            live_model: None,
            goal_children: std::collections::HashSet::new(),
            supports_vision: agent.supports_vision(),
            supports_audio: agent.supports_audio(),
        }));
        let handler_shared = shared.clone();
        agent.set_event_handler(Box::new(move |event| {
            handler_shared.lock().unwrap().emit_agent(event)
        }));
        let (tx, commands) = mpsc::unbounded_channel();
        let handle = SessionHandle {
            shared: shared.clone(),
            commands: tx,
            background: agent.background_sender(),
        };
        agent.set_session_handle(&session, handle.clone());
        (
            Self {
                agent,
                store,
                link_workspace: root.clone(),
                ref_abbr: crate::config::RefAbbrPolicy::default(),
                root,
                session,
                shared,
                ref_watch: None,
                ref_watch_wake: None,
                #[cfg(test)]
                ref_watch_program: None,
                background: None,
                projected_background: None,
                bootstrap_projection_pending: true,
                commands,
                pending: VecDeque::new(),
                deferred_media_prompts: VecDeque::new(),
                next_deferred_order: 0,
                pending_web_attaches: Vec::new(),
                policy,
                last_answer: None,
                armed_trigger: None,
                turn_just_ended: false,
                maintenance_resume: false,
                pending_regular_reaction: false,
                pending_background_delivery: false,
                background_delivery_armed: false,
                background_delivery_after_cancel: false,
                goal_notice_unconsumed: false,
                poll_watch: PollWatch::default(),
                goal_continuation_unit: None,
                goal_continuation_total: None,
                goal_continuation_remaining: None,
                observed_context_tokens: None,
                goal_token_baseline: None,
                goal_continuation_reason: None,
                goal_continuation_fact_pending: false,
                goal_continuation_usage_unavailable: false,
                goal_continuation_armed: false,
                bootstrap: None,
                #[cfg(test)]
                before_finalize: None,
                #[cfg(test)]
                before_goal_notice_drain: None,
                #[cfg(test)]
                before_goal_continuation_persist: None,
                #[cfg(test)]
                before_read_only_tool: None,
            },
            handle,
        )
    }

    pub fn new(
        agent: Agent,
        store: SessionStore,
        root: PathBuf,
        session: String,
        policy: IdlePolicy,
    ) -> (Self, SessionHandle) {
        let (mut runner, handle) = Self::build(agent, store, root, session, policy);
        runner.initialize_goal_continuation();
        (runner, handle)
    }

    pub(crate) async fn new_with_bootstrap(
        agent: Agent,
        store: SessionStore,
        root: PathBuf,
        session: String,
        policy: IdlePolicy,
        bootstrap: SessionBootstrap,
    ) -> anyhow::Result<(Self, SessionHandle)> {
        let (mut runner, handle) = Self::build(agent, store, root, session, policy);
        runner.bootstrap = Some(bootstrap);
        runner.bootstrap().await?;
        // Fold the continuation fact AFTER bootstrap: a fork child's own
        // `ForkedFrom` marker must exist first so an inherited parent row
        // can never be mistaken for this session's continuation permission.
        runner.initialize_goal_continuation();
        Ok((runner, handle))
    }

    /// Fold the last persisted continuation fact from THIS session's own
    /// rows (after its latest `ForkedFrom` marker, so a fork inherits none)
    /// and seed the live projection. An `armed` fact is read as `stopped`
    /// ("interrupted by restart"): a restart never re-executes. Nothing is
    /// written here, and `goal.revision` is never touched.
    fn initialize_goal_continuation(&mut self) {
        // A head-only resume restores the store's own latest fact separately
        // (it may precede the newest compaction); otherwise fold the loaded
        // rows. Both paths only produce a stopped/off display — never armed.
        let initial = match self.agent.goal_continuation_projection() {
            Some(fact) => Self::stopped_goal_continuation(fact),
            None => Self::restored_goal_continuation(self.agent.history()),
        };
        self.goal_continuation_armed = false;
        self.goal_continuation_unit = initial.unit;
        self.goal_continuation_total = initial.total;
        self.goal_continuation_remaining = initial.remaining;
        self.goal_continuation_reason =
            if initial.state == crate::agent::GoalContinuationState::Stopped {
                initial.reason.clone()
            } else {
                None
            };
        self.goal_continuation_usage_unavailable = false;
        self.observed_context_tokens = None;
        self.goal_token_baseline = None;
        let mut shared = self.shared.lock().unwrap();
        shared.goal_continuation = initial.clone();
        if !initial.is_off() {
            shared.log.push(LogEvent {
                event: AgentEvent::GoalContinuation {
                    continuation: initial,
                },
                history_boundary: self.agent.history().len(),
                transient: true,
            });
        }
    }

    fn restored_goal_continuation(history: &[SessionEntry]) -> crate::agent::GoalContinuation {
        use crate::agent::GoalContinuation;
        let own_start = history
            .iter()
            .rposition(|entry| matches!(entry, SessionEntry::ForkedFrom { .. }))
            .map_or(0, |index| index + 1);
        let fact = history[own_start..]
            .iter()
            .rev()
            .find_map(|entry| match entry {
                SessionEntry::GoalContinuation { continuation } => Some(continuation),
                _ => None,
            });
        let Some(fact) = fact else {
            return GoalContinuation::off();
        };
        Self::stopped_goal_continuation(fact)
    }

    /// Map a persisted continuation fact to its restart display: armed or
    /// waiting facts report `stopped: interrupted by restart`, a stopped fact
    /// keeps its reason, and `off` stays off. The restart projection is
    /// display-only and never re-authorizes the driver.
    fn stopped_goal_continuation(
        fact: &crate::agent::GoalContinuation,
    ) -> crate::agent::GoalContinuation {
        use crate::agent::{GoalContinuation, GoalContinuationState};
        let (state, reason) = match fact.state {
            GoalContinuationState::Off => return GoalContinuation::off(),
            GoalContinuationState::Armed | GoalContinuationState::Waiting => (
                GoalContinuationState::Stopped,
                Some("interrupted by restart".to_owned()),
            ),
            GoalContinuationState::Stopped => (
                GoalContinuationState::Stopped,
                Some(fact.reason.clone().unwrap_or_else(|| "stopped".to_owned())),
            ),
        };
        GoalContinuation {
            state,
            unit: fact.unit,
            total: fact.total,
            remaining: fact.remaining,
            reason,
        }
    }

    /// Current public projection of the continuation driver. `waiting` is
    /// derived from this session's own non-detached background work: it
    /// means a NEW automatic Goal turn is suspended until that work's
    /// completion has been handled.
    fn goal_continuation_view(&self) -> crate::agent::GoalContinuation {
        use crate::agent::{GoalContinuation, GoalContinuationState};
        let waiting = self.goal_continuation_armed && self.goal_owned_background_outstanding();
        let state = if self.goal_continuation_armed {
            if waiting {
                GoalContinuationState::Waiting
            } else {
                GoalContinuationState::Armed
            }
        } else if self.goal_continuation_reason.is_some() {
            GoalContinuationState::Stopped
        } else {
            GoalContinuationState::Off
        };
        if state == GoalContinuationState::Off {
            return GoalContinuation::off();
        }
        GoalContinuation {
            state,
            unit: self.goal_continuation_unit,
            total: self.goal_continuation_total,
            remaining: self.goal_continuation_remaining,
            reason: if state == GoalContinuationState::Stopped {
                self.goal_continuation_reason.clone()
            } else {
                None
            },
        }
    }

    /// Mirror the current projection into Shared and fan out one presentation
    /// event when it changed (state, balance or stop reason). The in-memory
    /// shared log keeps it for reconnect replay; it is never persisted here.
    fn publish_goal_continuation(&mut self) {
        let view = self.goal_continuation_view();
        let mut shared = self.shared.lock().unwrap();
        if shared.goal_continuation == view {
            return;
        }
        shared.goal_continuation = view.clone();
        shared.emit_presentation(AgentEvent::GoalContinuation { continuation: view });
    }

    fn goal_continuation_persist_view(&self) -> crate::agent::GoalContinuation {
        use crate::agent::GoalContinuationState;
        let mut view = self.goal_continuation_view();
        if view.state == GoalContinuationState::Waiting {
            view.state = GoalContinuationState::Armed;
        }
        view
    }

    /// Append the minimal durable continuation fact (arming or stopping
    /// transition only — never per provider request). Best-effort for a
    /// stop transition; callers that arm check the result themselves.
    async fn persist_goal_continuation_fact(&mut self) -> anyhow::Result<()> {
        let fact = self.goal_continuation_persist_view();
        self.commit(SessionEntry::GoalContinuation { continuation: fact })
            .await
            .map(|_| ())
    }

    fn goal_continuation_token_exhausted(&self) -> bool {
        self.goal_continuation_unit == Some(crate::agent::GoalContinuationUnit::Tokens)
            && self.goal_continuation_remaining == Some(0)
    }

    fn goal_continuation_turns_exhausted(&self) -> bool {
        self.goal_continuation_unit == Some(crate::agent::GoalContinuationUnit::Turns)
            && self.goal_continuation_remaining == Some(0)
    }

    /// Whether a NEW automatic Goal turn may start (fresh-turn admission).
    fn goal_continuation_can_start_fresh_goal_turn(&self) -> bool {
        self.goal_continuation_armed
            && !self.goal_continuation_usage_unavailable
            && !self.goal_continuation_token_exhausted()
            && !self.goal_continuation_turns_exhausted()
    }

    /// Whether the driver may issue another provider request INSIDE the
    /// Goal turn already running. Only the net-new token cap (and
    /// missing usage) stops mid-turn; a turns cap lets its last turn finish
    /// naturally (tool loops and maintenance resumes are free).
    fn goal_continuation_allows_mid_turn_request(&self) -> bool {
        self.goal_continuation_armed
            && !self.goal_continuation_usage_unavailable
            && !self.goal_continuation_token_exhausted()
    }

    /// Compaction suppression predicate: token exhaustion / missing usage
    /// only. A turns budget never suppresses compaction.
    fn goal_continuation_allows_compaction(&self) -> bool {
        !self.goal_continuation_token_exhausted() && !self.goal_continuation_usage_unavailable
    }

    /// Estimated non-replayed reasoning tokens that must NOT be credited as
    /// already-covered context (that would act like a cache-hit gift for
    /// later fresh input). Providers report `reasoning_tokens` inside
    /// `output_tokens` (or not at all); when absent we cannot separate them
    /// and credit the full output (documented approximation).
    fn goal_context_credit_tokens(usage: &crate::agent::Usage) -> u64 {
        let reasoning = usage.reasoning_tokens.unwrap_or(0).min(usage.output_tokens);
        usage.output_tokens.saturating_sub(reasoning)
    }

    /// Record the current history token-mass estimate from one provider
    /// usage. Used only for seeding a later arm/reset baseline.
    fn observe_context_usage(&mut self, usage: &crate::agent::Usage) {
        self.observed_context_tokens = Some(
            usage
                .input_tokens
                .saturating_add(Self::goal_context_credit_tokens(usage)),
        );
    }

    /// Net-new token accounting for one charged request: charge the input
    /// growth over the covered baseline plus the whole output once; repeated
    /// context and previously charged output re-entering input cost nothing.
    /// Returns true when this charge exhausts the remaining cap.
    fn charge_goal_continuation_tokens(&mut self, usage: &crate::agent::Usage) -> bool {
        let Some(remaining_before) = self.goal_continuation_remaining else {
            self.observe_context_usage(usage);
            return false;
        };
        let baseline = self.goal_token_baseline;
        let fresh_input = baseline.map_or(0, |base| usage.input_tokens.saturating_sub(base));
        let charge = fresh_input.saturating_add(usage.output_tokens);
        let covered = usage
            .input_tokens
            .saturating_add(Self::goal_context_credit_tokens(usage));
        self.goal_token_baseline = Some(match baseline {
            Some(base) => base.max(covered),
            None => covered,
        });
        self.observed_context_tokens = Some(covered);
        let remaining = remaining_before.saturating_sub(charge);
        self.goal_continuation_remaining = Some(remaining);
        remaining == 0
    }

    /// Stop an armed driver with a readable short reason, preserving the
    /// unit/total/remaining balance for terminal display. Writes the minimal
    /// stopped fact (best effort) and publishes the state transition. A
    /// stopped driver keeps its last reason; `off` is never turned into
    /// `stopped` by a no-op.
    async fn stop_goal_continuation(&mut self, reason: &str) {
        if !self.goal_continuation_armed {
            return;
        }
        self.goal_continuation_armed = false;
        self.goal_continuation_reason = Some(reason.to_owned());
        self.goal_continuation_fact_pending = false;
        if let Err(error) = self.persist_goal_continuation_fact().await {
            tracing::warn!("e-agent: cannot persist goal continuation stop: {error:#}");
        }
        self.publish_goal_continuation();
    }

    /// Stop an armed continuation whose hard stop (spent token cap or missing
    /// usage) is already in effect before queued FIFO work is handed off.
    /// Persists the stopped fact before returning.
    async fn stop_goal_continuation_for_hard_stop(&mut self) {
        if !self.goal_continuation_armed {
            return;
        }
        let reason = if self.goal_continuation_usage_unavailable {
            "model usage unavailable"
        } else if self.goal_continuation_token_exhausted() {
            "token budget exhausted"
        } else {
            return;
        };
        self.stop_goal_continuation(reason).await;
        self.armed_trigger = None;
        self.maintenance_resume = false;
        self.turn_just_ended = false;
    }

    async fn bootstrap(&mut self) -> anyhow::Result<()> {
        let Some(bootstrap) = self.bootstrap.take() else {
            return Ok(());
        };
        if bootstrap.legacy {
            self.store
                .rewrite(&self.root, &self.session, self.agent.history())
                .await?;
        }
        for entry in bootstrap.initial_entries {
            self.commit(entry).await?;
        }
        if !bootstrap.recovery_tasks.is_empty() {
            let tasks: Vec<&crate::session::UnfinishedTask> =
                bootstrap.recovery_tasks.iter().collect();
            let text = format!(
                "[e-agent exited with {} background task(s) still running; they were killed with the process. Re-run them if still needed:]\n{}",
                tasks.len(),
                tasks
                    .iter()
                    .map(|t| crate::session::format_unfinished(
                        t.task_id,
                        &t.label,
                        t.subagent_session_id.as_deref()
                    ))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            self.commit(SessionEntry::Notice { text }).await?;
            // This notice was created during this recovery and is now durable,
            // unlike replayed historical entries. Give it one normal request.
            self.pending_regular_reaction = true;
            if !self.sync_background_projection().await
                && let Err(error) = self
                    .store
                    .consume_unfinished_background(
                        &self.root,
                        &self.session,
                        &bootstrap.recovery_tasks,
                    )
                    .await
            {
                tracing::warn!("cannot consume unfinished background tasks: {error:#}");
            }
        }
        Ok(())
    }

    /// Tie one PR/issue watcher to this live runner. It is a normal
    /// background-registry task with no completion event of its own: every
    /// change it observes becomes one `AgentEvent::Notice` on this session's
    /// existing background channel. Called from [`Self::with_ref_watch`] only
    /// — never from a constructor, and never from `start`.
    fn start_ref_watch(&mut self) {
        let Some(background) = self.background.clone() else {
            return;
        };
        if !self.store.supports_session_refs() {
            return;
        }
        #[cfg(test)]
        let program = self
            .ref_watch_program
            .clone()
            .unwrap_or_else(|| "gh".to_owned());
        #[cfg(not(test))]
        let program = "gh".to_owned();
        let sender = self.agent.background_sender();
        match crate::ref_watch::spawn(
            &background,
            self.store.clone(),
            self.root.clone(),
            self.session.clone(),
            program,
            move |text| sender.send(AgentEvent::Notice(text)).is_ok(),
        ) {
            Ok((id, wake)) => {
                self.ref_watch = Some(id);
                self.ref_watch_wake = Some(wake);
            }
            Err(error) => tracing::warn!("cannot start PR watcher: {error}"),
        }
    }

    pub fn start(mut self, initial_prompt: Option<String>) -> SessionTask {
        // A plain `new()` runner has no bootstrap reconciliation to perform.
        // Keep later projection hooks inert when its background registry is absent.
        if self.bootstrap.is_none() {
            self.bootstrap_projection_pending = false;
        }
        if let Some(prompt) = initial_prompt {
            self.pending.push_back(PendingCommand::Prompt {
                text: prompt,
                queued: false,
                images: Vec::new(),
                audios: Vec::new(),
                videos: Vec::new(),
                deferred_order: None,
            });
        }
        SessionTask {
            task: Some(tokio::spawn(async move { self.run().await })),
        }
    }

    async fn commit(&mut self, entry: SessionEntry) -> anyhow::Result<Option<i64>> {
        // Durable append FIRST, then the located key: a receipt emitted by a
        // later provider projection always points at a persisted row
        // (durable-before-ref). The location is `None` only if the backend
        // could not produce one (never on the durable backends).
        let locations = self
            .store
            .append_located(&self.root, &self.session, std::slice::from_ref(&entry))
            .await?;
        let location = locations.into_iter().next();
        // The just-committed entry's real `session_entries.seq` (the ordinal
        // the backend assigned): threaded into `append_usage` so a usage row
        // carries the ACTUAL seq of the assistant/compaction entry it
        // corresponds to. `None` on JSONL, which has no usage table at all —
        // its `append_usage` is a silent no-op, so no usage row is written.
        let committed_seq = location.as_ref().and_then(|loc| match &loc.key {
            LocatedKey::Greptime { seq, .. } | LocatedKey::Sqlite { seq, .. } => Some(*seq),
            LocatedKey::Jsonl { .. } => None,
        });
        let event = match &entry {
            SessionEntry::Message {
                message:
                    Message::User {
                        content,
                        images,
                        audios,
                        videos,
                    },
            } => Some(AgentEvent::UserPrompt {
                text: content.clone(),
                images: images.clone(),
                audios: audios.clone(),
                videos: videos.clone(),
            }),
            SessionEntry::BackgroundCompletion {
                id,
                output,
                label,
                started_at_ms,
                duration_ms,
                exit_code,
                signal,
                status,
                kind,
                cancellation_source,
                archived_only,
            } => Some(AgentEvent::BackgroundCompletionNotice {
                archived_only: *archived_only,
                id: *id,
                output: output.clone(),
                label: label.clone(),
                started_at_ms: *started_at_ms,
                duration_ms: *duration_ms,
                exit_code: *exit_code,
                signal: signal.clone(),
                status: status.clone(),
                kind: kind.clone(),
                cancellation_source: *cancellation_source,
            }),
            SessionEntry::Notice { text } => Some(AgentEvent::Notice(text.clone())),
            // Goal updates fan out as one live event after durable commit
            // (UI Notice line + GoalBar refresh), never as a user prompt.
            SessionEntry::GoalUpdated { goal } => {
                self.shared.lock().unwrap().goal = goal.clone();
                Some(AgentEvent::GoalUpdated { goal: goal.clone() })
            }
            _ => None,
        };
        self.agent.apply_entry_located(entry, location);
        self.shared
            .lock()
            .unwrap()
            .set_history_boundary(self.agent.history().len());
        if let Some(event) = event {
            // Background notices become live only after their durable entry
            // exists; using Agent's normal event path prevents a second UI-only
            // injection and preserves session fanout semantics.
            self.shared.lock().unwrap().emit_durable(event);
        }
        Ok(committed_seq)
    }

    /// Commit one consumed prompt batch. A pure-text batch keeps the
    /// historical merge into one `Message::User`. A batch containing any
    /// image keeps every prompt as its own `Message::User` boundary, in
    /// order, appended in ONE durable `append_located` call so the aligned
    /// locations match the agent history. On a non-vision model only the
    /// image-bearing items are rejected (durable `Error` audit + explicit
    /// error event); adjacent text items are still committed. Returns
    /// whether at least one user message was accepted (an all-rejected batch
    /// must not start an empty model turn). Events are emitted only after the
    /// durable append succeeds.
    async fn commit_user_batch(&mut self, batch: Vec<PendingCommand>) -> anyhow::Result<bool> {
        let vision = self.agent.supports_vision();
        let audio = self.agent.supports_audio();
        let media_batch = batch.iter().any(|command| {
            matches!(command, PendingCommand::Prompt { images, audios, videos, .. }
                if !images.is_empty() || !audios.is_empty() || !videos.is_empty())
        });
        let mut entries = Vec::with_capacity(batch.len());
        let mut accepted_any = false;
        if media_batch {
            for command in &batch {
                let PendingCommand::Prompt {
                    text,
                    images,
                    audios,
                    videos,
                    ..
                } = command
                else {
                    unreachable!("take_prompt_batch yields only Prompt commands")
                };
                match classify_media_prompt(images, audios, videos, vision, audio) {
                    MediaPromptDecision::Commit => {
                        accepted_any = true;
                        entries.push(
                            Message::User {
                                content: text.clone(),
                                images: images.clone(),
                                audios: audios.clone(),
                                videos: videos.clone(),
                            }
                            .into(),
                        );
                    }
                    MediaPromptDecision::RejectImage => {
                        entries.push(SessionEntry::Error {
                            text: IMAGE_INPUT_UNSUPPORTED.to_owned(),
                        });
                    }
                    MediaPromptDecision::Defer(text) => {
                        entries.push(SessionEntry::Error { text });
                    }
                }
            }
        } else {
            let mut prompts = Vec::with_capacity(batch.len());
            for command in &batch {
                let PendingCommand::Prompt { text, .. } = command else {
                    unreachable!("take_prompt_batch yields only Prompt commands")
                };
                prompts.push(text.as_str());
            }
            accepted_any = true;
            entries.push(
                Message::User {
                    content: prompts.join("\n\n"),
                    images: Vec::new(),
                    audios: Vec::new(),
                    videos: Vec::new(),
                }
                .into(),
            );
        }
        let locations = self
            .store
            .append_located(&self.root, &self.session, &entries)
            .await?;
        let mut locations = locations.into_iter();
        for entry in entries {
            self.agent.apply_entry_located(entry, locations.next());
        }
        let mut shared = self.shared.lock().unwrap();
        shared.set_history_boundary(self.agent.history().len());
        for command in batch {
            let PendingCommand::Prompt {
                text,
                queued,
                images,
                audios,
                videos,
                deferred_order,
            } = command
            else {
                unreachable!("take_prompt_batch yields only Prompt commands")
            };
            if queued {
                // Queue state is presentation-only: consuming it must not
                // resurrect a stale queue on a later Web attach. This also
                // clears the placeholder of a rejected image-only prompt.
                shared.emit_presentation(AgentEvent::PromptConsumed);
            }
            if media_batch {
                match classify_media_prompt(&images, &audios, &videos, vision, audio) {
                    MediaPromptDecision::Commit => shared.emit_durable(AgentEvent::UserPrompt {
                        text,
                        images,
                        audios,
                        videos,
                    }),
                    MediaPromptDecision::RejectImage => {
                        shared.emit_durable(AgentEvent::Error(IMAGE_INPUT_UNSUPPORTED.to_owned()))
                    }
                    MediaPromptDecision::Defer(error) => {
                        shared.emit_durable(AgentEvent::Error(error));
                        // Held whole, not consumed: requeued once a model
                        // with every required capability is installed. A
                        // first deferral takes the next FIFO order; a
                        // re-deferred released prompt keeps its original one.
                        let deferred_order = deferred_order.unwrap_or_else(|| {
                            let order = self.next_deferred_order;
                            self.next_deferred_order = self.next_deferred_order.wrapping_add(1);
                            order
                        });
                        self.deferred_media_prompts
                            .push_back(PendingCommand::Prompt {
                                text,
                                queued: false,
                                images,
                                audios,
                                videos,
                                deferred_order: Some(deferred_order),
                            });
                    }
                }
            } else {
                shared.emit_durable(AgentEvent::UserPrompt {
                    text,
                    images,
                    audios,
                    videos,
                });
            }
        }
        Ok(accepted_any)
    }

    /// Move deferred media prompts back to the front of the pending queue
    /// once the installed model can consume every medium the prompt carries
    /// (audio requires `supports_audio`, videos require `supports_vision`).
    /// Their durable error (naming the retained attachment hashes) was
    /// already recorded when they were deferred; consuming them now commits
    /// the normal `Message::User` with the original references.
    fn release_deferred_media_prompts(&mut self) {
        if self.deferred_media_prompts.is_empty() {
            return;
        }
        let vision = self.agent.supports_vision();
        let audio = self.agent.supports_audio();
        let mut remaining = VecDeque::new();
        let mut ready = Vec::new();
        while let Some(command) = self.deferred_media_prompts.pop_front() {
            let PendingCommand::Prompt {
                images,
                audios,
                videos,
                ..
            } = &command
            else {
                unreachable!("only Prompt commands are ever deferred")
            };
            let needs_audio = !audios.is_empty();
            let needs_vision = !videos.is_empty() || !images.is_empty();
            if (audio || !needs_audio) && (vision || !needs_vision) {
                ready.push(command);
            } else {
                remaining.push_back(command);
            }
        }
        self.deferred_media_prompts = remaining;
        if ready.is_empty() {
            return;
        }
        // Only the contiguous released-deferred prefix at the front of
        // `pending` participates; unrelated normal commands are never moved.
        let mut released = Vec::new();
        while matches!(
            self.pending.front(),
            Some(PendingCommand::Prompt {
                deferred_order: Some(_),
                ..
            })
        ) {
            if let Some(command) = self.pending.pop_front() {
                released.push(command);
            }
        }
        released.extend(ready);
        released.sort_by_key(|command| match command {
            PendingCommand::Prompt { deferred_order, .. } => deferred_order.unwrap_or(u64::MAX),
            _ => u64::MAX,
        });
        for command in released.into_iter().rev() {
            self.pending.push_front(command);
        }
    }

    /// Terminal boundary for still-held deferred media prompts (session
    /// finished / closed / cancelled): drain the deferred queue and record
    /// one durable + live `Error` per held prompt naming its attachment
    /// hashes and stating it was never sent and cannot be retried. This is
    /// the single shared terminal point (`finalize_when_idle`), so every
    /// termination variant flushes before publishing `Finished`; nothing is
    /// faked as a committed prompt or a successful model turn, and draining
    /// makes a second finalize attempt a no-op (no duplicate errors).
    async fn fail_deferred_media_prompts(&mut self, result: &SessionResult) {
        while let Some(command) = self.deferred_media_prompts.pop_front() {
            let PendingCommand::Prompt { audios, videos, .. } = command else {
                unreachable!("only Prompt commands are ever deferred")
            };
            let text = match (audios.is_empty(), videos.is_empty()) {
                (false, true) => audio_terminated_text(&audios, result),
                (true, false) => video_terminated_text(&videos, result),
                (false, false) => format!(
                    "{}\n{}",
                    audio_terminated_text(&audios, result),
                    video_terminated_text(&videos, result)
                ),
                (true, true) => continue,
            };
            self.commit_error(text).await;
        }
    }

    /// Commit an accepted live agent message. It becomes visible and model
    /// context only after the notice append succeeds.
    async fn commit_agent_message(&mut self, source: String, body: String) -> anyhow::Result<()> {
        let text = format!("[agent message from {source}]\n{body}");
        self.commit(SessionEntry::Notice { text }).await?;
        // Only a fresh successful append owns a follow-up request. Replayed
        // notices never pass through here.
        self.pending_regular_reaction = true;
        Ok(())
    }

    /// Best-effort durable append of a harness error (provider/model call
    /// failure, compaction failure, image rejection, termination reason).
    /// The entry lands in the session store so a resumed or late-attached
    /// view can audit it, and is fanned out as an `AgentEvent::Error`
    /// through the single shared path — it never enters provider context
    /// (`Agent::context` filters `SessionEntry::Error`). When the append
    /// itself fails, only an eprintln fallback is possible: emit the event
    /// anyway and return. No retry and no recursion: the same root error
    /// is appended at most once.
    async fn commit_error(&mut self, text: String) {
        let entry = SessionEntry::Error { text: text.clone() };
        match self
            .store
            .append_located(&self.root, &self.session, std::slice::from_ref(&entry))
            .await
        {
            Ok(mut locations) => {
                self.agent
                    .apply_entry_located(entry, locations.drain(..).next());
                self.shared
                    .lock()
                    .unwrap()
                    .set_history_boundary(self.agent.history().len());
            }
            Err(error) => {
                tracing::warn!("e-agent: cannot persist session error: {error:#}");
                // No SessionEntry exists on disk: this fallback is a
                // presentation event, never a fake durable projection.
                self.agent.apply_entry(entry);
                self.shared
                    .lock()
                    .unwrap()
                    .set_history_boundary(self.agent.history().len());
                self.shared
                    .lock()
                    .unwrap()
                    .emit_presentation(AgentEvent::Error(text));
                return;
            }
        }
        self.shared
            .lock()
            .unwrap()
            .emit_durable(AgentEvent::Error(text));
    }

    /// Arm (or replace) the runner-local continuation driver. Queuing is not
    /// applying: this runs at a runner safe point and answers with a real
    /// event — an armed display + GoalContinuation state, or a plain Error
    /// when there is no active goal (never a silent drop). The arm is only
    /// durable as one minimal fact so a restart can report why it stopped;
    /// a restart never re-executes it.
    async fn arm_goal_continuation(&mut self, budget: crate::agent::GoalContinuationBudget) {
        use crate::agent::GoalContinuationBudget;
        if !matches!(
            self.agent.goal().as_ref().map(|goal| goal.status),
            Some(GoalStatus::Active)
        ) {
            if self.goal_continuation_armed {
                self.stop_goal_continuation("goal is not active").await;
            } else {
                self.publish_goal_continuation();
            }
            self.shared
                .lock()
                .unwrap()
                .emit_presentation(AgentEvent::Error(
                    "goal continuation requires an active goal: create one with /goal set, or \
                     resume the paused goal, then try again"
                        .into(),
                ));
            // Continue changes only the driver. An accepted input answer
            // remains owned by its interrupted tool turn.
            if self.armed_trigger != Some(RunnerTrigger::Resume) || !self.maintenance_resume {
                self.armed_trigger = None;
            }
            return;
        }
        // Commit the durable prospective ARMED fact FIRST, then install the
        // in-memory budget. The persisted arming view is always Armed (a
        // waiting live display is persisted as Armed), so it derives from the
        // requested budget alone; a failed commit leaves the previous budget
        // and permission untouched without a field-by-field rollback.
        let fact = crate::agent::GoalContinuation {
            state: crate::agent::GoalContinuationState::Armed,
            unit: budget.unit(),
            total: budget.total(),
            remaining: budget.total(),
            reason: None,
        };
        #[cfg(test)]
        if let Some(hook) = self.before_goal_continuation_persist.take() {
            hook();
        }
        if let Err(error) = self
            .commit(SessionEntry::GoalContinuation { continuation: fact })
            .await
        {
            // A failed persist changes nothing: the previous budget, the
            // armed permission, any already-scheduled trigger and a
            // maintenance_resume belonging to an interrupted turn all stay
            // exactly as they were. Only the error is reported.
            self.publish_goal_continuation();
            self.shared
                .lock()
                .unwrap()
                .emit_presentation(AgentEvent::Error(format!(
                    "goal continuation not armed: cannot persist its state: {error:#}"
                )));
            return;
        }
        // Arming again replaces the whole budget (never adds to it).
        self.goal_continuation_armed = true;
        self.goal_continuation_unit = budget.unit();
        self.goal_continuation_total = budget.total();
        self.goal_continuation_remaining = budget.total();
        self.goal_continuation_reason = None;
        self.goal_continuation_usage_unavailable = false;
        // A reset/re-arm treats the whole existing history as the free
        // baseline; if no provider usage was observed yet, the first
        // charged request's input becomes the baseline.
        self.goal_token_baseline =
            if budget.unit() == Some(crate::agent::GoalContinuationUnit::Tokens) {
                self.observed_context_tokens
            } else {
                None
            };
        self.goal_continuation_fact_pending = false;
        self.shared
            .lock()
            .unwrap()
            .emit_presentation(AgentEvent::Display(match budget {
                GoalContinuationBudget::Tokens(budget) => {
                    format!("goal continuation armed (token cap: {budget})")
                }
                GoalContinuationBudget::Turns(budget) => {
                    format!("goal continuation armed (turn cap: {budget})")
                }
                GoalContinuationBudget::Unlimited => "goal continuation armed".into(),
            }));
        // Publish after the durable fact so a late attach sees the same
        // balance; the public state reports `waiting` when owned background
        // work suspends the fresh turn.
        self.publish_goal_continuation();
        if self.armed_trigger == Some(RunnerTrigger::Resume) && self.maintenance_resume {
            // The accepted answer's regular request also consumes pending ingress.
            return;
        }
        if self.pending_regular_reaction || self.deliverable_background_pending() {
            // A fresh durable ingress (or a pending completion batch) gets
            // its ordinary reaction before a continuation can spend another
            // Goal call.
            self.arm_background_turn();
        } else if !self.goal_owned_background_outstanding() {
            // Continue owns FIFO maintenance already queued before the next
            // provider call. Prompt intake still clears this trigger, so a
            // real user message remains a User turn. It cannot replace an
            // accepted input answer's maintenance resume. Owned non-detached
            // work suspends the fresh mount; its completion brings the driver
            // back at the natural end of the ordinary follow-up.
            self.armed_trigger = Some(RunnerTrigger::Goal);
        }
    }

    /// Goal-admission predicate for *fresh* automatic Goal turns: this
    /// session's own non-detached background work is outstanding — bash/pwsh
    /// tasks (the pre-existing gate) or a live `delegate`/btw child without a
    /// durably committed completion. Same-turn maintenance resumes, ordinary
    /// turns, human input and `FinishWhenIdle` never consult the child set.
    /// Goal-admission predicate for a fresh automatic turn: this session's
    /// own live non-detached background work. The last call before a request
    /// is the admission linearization point — work registered after it does
    /// not revoke the request, it only blocks the next fresh turn.
    fn goal_owned_background_outstanding(&self) -> bool {
        self.agent.has_blocking_background()
            || !self.shared.lock().unwrap().goal_children.is_empty()
    }

    /// Cap exhaustion is a runner-local live event: it stays available to
    /// late attaches through Shared's log without becoming a durable entry.
    fn emit_goal_cap_exhausted(&self) {
        self.shared
            .lock()
            .unwrap()
            .emit_presentation(AgentEvent::Display(
                "goal continuation stopped: token cap exhausted".into(),
            ));
    }

    /// Apply + persist one human goal command. Errors are plain strings
    /// (the caller emits them as `AgentEvent::Error`); the model tool path
    /// reuses the same transition rules under an id + revision CAS.
    async fn apply_goal_command(&mut self, command: GoalCommand) -> Result<(), String> {
        let entry = match command {
            GoalCommand::Create {
                objective,
                success_criteria,
            } => {
                let goal = crate::agent::create_goal(
                    self.agent.goal().as_ref(),
                    objective,
                    success_criteria,
                )?;
                SessionEntry::GoalUpdated { goal: Some(goal) }
            }
            GoalCommand::Action(action) => {
                let current = self.agent.goal();
                let Some(goal) = &current else {
                    return Err("no goal is set for this session".into());
                };
                let next = crate::agent::transition_goal(
                    current.as_ref(),
                    &goal.id,
                    goal.revision,
                    &action,
                    None,
                    Vec::new(),
                )?;
                SessionEntry::GoalUpdated { goal: next }
            }
        };
        self.commit(entry).await.map_err(|e| format!("{e:#}"))?;
        // A Goal command is maintenance, never a notification reaction.
        // Preserve an accepted-input Resume: it is already human-required
        // work and its next regular request consumes fresh ingress in
        // context. Other maintenance leaves the independent reaction armed.
        if (self.pending_regular_reaction || self.deliverable_background_pending())
            && !(self.armed_trigger == Some(RunnerTrigger::Resume) && self.maintenance_resume)
        {
            self.arm_background_turn();
        }
        if !matches!(
            self.agent.goal().as_ref().map(|goal| goal.status),
            Some(GoalStatus::Active)
        ) {
            self.stop_goal_continuation("goal is not active").await;
            self.goal_continuation_usage_unavailable = false;
            if self.armed_trigger == Some(RunnerTrigger::Resume) && self.maintenance_resume {
                // FIFO maintenance interrupted a human-required tool turn.
                // It resumes that turn, never the now-disarmed driver.
            } else {
                self.armed_trigger = None;
                self.maintenance_resume = false;
            }
            self.turn_just_ended = false;
        }
        Ok(())
    }

    /// Intercepted `get_goal` / `update_goal` tool execution (the model
    /// never creates goals; updates carry id + revision CAS and the new
    /// snapshot is durably committed here). Both tools are STRICT about
    /// unknown fields: misspelled/extra keys are rejected before any
    /// transition or commit, as a plain model-facing tool error.
    async fn execute_goal_tool(&mut self, call: &ToolCall) -> Result<ToolOutput, String> {
        let arguments: serde_json::Value = serde_json::from_str(&call.arguments)
            .map_err(|error| format!("invalid JSON arguments: {error}"))?;
        // Reject any key outside the tool's allowed set BEFORE anything
        // else: a misspelled field must surface as a plain tool error that
        // names it, never a silent ignore or a half-applied transition.
        fn reject_unknown_goal_fields(
            object: &serde_json::Map<String, serde_json::Value>,
            allowed: &[&str],
            tool: &str,
        ) -> Result<(), String> {
            let unknown: Vec<&str> = object
                .keys()
                .filter(|key| !allowed.contains(&key.as_str()))
                .map(String::as_str)
                .collect();
            if unknown.is_empty() {
                return Ok(());
            }
            Err(format!(
                "{tool} received unknown field(s): {}",
                unknown
                    .iter()
                    .map(|key| format!("`{key}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
        match call.name.as_str() {
            "get_goal" => {
                // get_goal is a read: only the empty object is accepted.
                let object = arguments
                    .as_object()
                    .ok_or("get_goal arguments must be a JSON object")?;
                reject_unknown_goal_fields(object, &[], "get_goal")?;
                Ok(ToolOutput::text(match self.agent.goal() {
                    Some(goal) => crate::agent::goal_snapshot_with_continuation_json(
                        &goal,
                        &self.goal_continuation_view(),
                    ),
                    None => "No goal is set for this session. Goals are created by the user \
                             (/goal set …); you can update an existing one with update_goal."
                        .into(),
                }))
            }
            "update_goal" => {
                let object = arguments
                    .as_object()
                    .ok_or("update_goal arguments must be a JSON object")?;
                reject_unknown_goal_fields(
                    object,
                    &[
                        "id",
                        "revision",
                        "action",
                        "progress",
                        "blocked_reason",
                        "success_criteria",
                        "evidence",
                    ],
                    "update_goal",
                )?;
                let id = object
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .ok_or("update_goal requires `id` (a string)")?
                    .to_owned();
                let revision = object
                    .get("revision")
                    .and_then(serde_json::Value::as_u64)
                    .ok_or("update_goal requires `revision` (an integer)")?;
                let action = match object.get("action").and_then(serde_json::Value::as_str) {
                    Some("progress") => crate::agent::GoalAction::Progress {
                        progress: object
                            .get("progress")
                            .and_then(serde_json::Value::as_str)
                            .ok_or("action `progress` requires `progress`")?
                            .to_owned(),
                    },
                    Some("pause") => crate::agent::GoalAction::Pause,
                    Some("resume") => crate::agent::GoalAction::Resume,
                    Some("block") => crate::agent::GoalAction::Block {
                        reason: object
                            .get("blocked_reason")
                            .and_then(serde_json::Value::as_str)
                            .ok_or("action `block` requires `blocked_reason`")?
                            .to_owned(),
                    },
                    Some("complete") => crate::agent::GoalAction::Complete,
                    Some("clear") => crate::agent::GoalAction::Clear,
                    other => {
                        return Err(format!(
                            "unknown update_goal action `{}` (known: progress, pause, resume, \
                             block, complete, clear)",
                            other.unwrap_or("")
                        ));
                    }
                };
                // Strict string-array validation: a present but non-array
                // (or non-string-item) `success_criteria` / `evidence` is a
                // plain tool error, never silently filtered.
                fn string_array(
                    object: &serde_json::Map<String, serde_json::Value>,
                    key: &str,
                ) -> Result<Option<Vec<String>>, String> {
                    match object.get(key) {
                        None => Ok(None),
                        Some(serde_json::Value::Array(items)) => {
                            let mut out = Vec::with_capacity(items.len());
                            for item in items {
                                match item.as_str() {
                                    Some(text) => out.push(text.to_owned()),
                                    None => {
                                        return Err(format!("`{key}` must be an array of strings"));
                                    }
                                }
                            }
                            Ok(Some(out))
                        }
                        Some(_) => Err(format!("`{key}` must be an array of strings")),
                    }
                }
                let success_criteria = string_array(object, "success_criteria")?;
                let evidence = string_array(object, "evidence")?.unwrap_or_default();
                let next = crate::agent::transition_goal(
                    self.agent.goal().as_ref(),
                    &id,
                    revision,
                    &action,
                    success_criteria,
                    evidence,
                )?;
                self.commit(SessionEntry::GoalUpdated { goal: next.clone() })
                    .await
                    .map_err(|error| format!("{error:#}"))
                    .map(|_| ())?;
                // A successful inactive transition disarms immediately, so
                // a later sibling resume cannot revive this continuation.
                // A hard stop already in force (token cap spent / usage
                // unavailable) keeps its reason: a sibling resume must not
                // launder the stop into a fresh automatic request.
                if !matches!(
                    next.as_ref().map(|goal| goal.status),
                    Some(GoalStatus::Active)
                ) {
                    let reason = if self.goal_continuation_token_exhausted() {
                        "token budget exhausted"
                    } else if self.goal_continuation_usage_unavailable {
                        "model usage unavailable"
                    } else {
                        "goal is not active"
                    };
                    self.stop_goal_continuation(reason).await;
                    self.turn_just_ended = false;
                    if self.armed_trigger != Some(RunnerTrigger::Resume) || !self.maintenance_resume
                    {
                        self.armed_trigger = None;
                        self.maintenance_resume = false;
                    }
                }
                match next {
                    Some(goal) => Ok(ToolOutput::text(format!(
                        "goal updated:\n{}",
                        crate::agent::goal_projection_text(&goal)
                    ))),
                    None => Ok(ToolOutput::text("goal cleared.")),
                }
            }
            other => Err(format!("unknown goal tool: {other}")),
        }
    }

    fn execute_context_usage(&mut self, call: &ToolCall) -> Result<ToolOutput, String> {
        let arguments: serde_json::Value = serde_json::from_str(&call.arguments)
            .map_err(|error| format!("invalid JSON arguments: {error}"))?;
        let object = arguments
            .as_object()
            .ok_or("get_context_usage arguments must be a JSON object")?;
        if !object.is_empty() {
            return Err("get_context_usage accepts no arguments".into());
        }
        let (context_window, input) = self.agent.context_usage();
        let headroom = match (context_window, input) {
            (Some(window), Some(input)) => Some(window.saturating_sub(input)),
            _ => None,
        };
        let utilization = match (context_window, input) {
            (Some(window), Some(input)) if window > 0 => {
                Some(((input as u128 * 100) / window as u128).min(u64::MAX as u128) as u64)
            }
            _ => None,
        };
        Ok(ToolOutput::text(
            serde_json::json!({
                "context_window": context_window,
                "last_reported_input_tokens": input,
                "observed_headroom_tokens": headroom,
                "utilization_percent": utilization,
                "measurement": if input.is_some() { "previous_regular_request" } else { "unavailable" },
                "exact_for_next_request": false,
            })
            .to_string(),
        ))
    }

    async fn execute_request_compaction(
        &mut self,
        call: &ToolCall,
        already_compacted: bool,
        suppressed_for_goal_budget: bool,
    ) -> Result<ToolOutput, String> {
        let arguments: serde_json::Value = serde_json::from_str(&call.arguments)
            .map_err(|error| format!("invalid JSON arguments: {error}"))?;
        match arguments.as_object() {
            Some(object) if object.is_empty() => Ok(ToolOutput::text(if already_compacted {
                "compaction request already satisfied by automatic compaction."
            } else if suppressed_for_goal_budget {
                "compaction request suppressed: goal continuation budget is exhausted or usage is unavailable."
            } else {
                "compaction request accepted for this tool batch."
            })),
            Some(_) => Err("request_compaction accepts no arguments".into()),
            None => Err("request_compaction arguments must be a JSON object".into()),
        }
    }

    /// Commit and publish a runner-intercepted tool result. The same result
    /// path is used by goal tools so their errors retain normal persisted
    /// tool semantics.
    async fn finish_intercepted_tool(
        &mut self,
        call: &ToolCall,
        result: Result<ToolOutput, String>,
        notice: &mut Option<Notice>,
        cite: &mut Option<(String, String)>,
    ) -> anyhow::Result<Steering> {
        let (tool_text, images, audios) = match &result {
            Ok(output) => (
                output.content.clone(),
                output.images.clone(),
                output.audios.clone(),
            ),
            Err(error) => (error.clone(), Vec::new(), Vec::new()),
        };
        let is_error = result.is_err();
        let score_text = tool_text.clone();
        let event_images = images.clone();
        let event_audios = audios.clone();
        let entry = Message::Tool {
            call_id: call.id.clone(),
            name: call.name.clone(),
            content: tool_text.clone(),
            images,
            audios,
            is_error,
            synthetic: false,
        }
        .into();
        self.commit(entry).await?;
        self.score_tool_result(call, &result, &score_text, notice, cite);
        self.shared
            .lock()
            .unwrap()
            .emit_durable(AgentEvent::ToolResult {
                is_error,
                content: tool_text,
                images: event_images,
                audios: event_audios,
                call_id: Some(call.id.clone()),
            });
        let steering = self.intake_after_operation(Vec::new());
        if steering != Steering::None {
            self.shared
                .lock()
                .unwrap()
                .emit_presentation(AgentEvent::Display("turn cancelled".into()));
        }
        Ok(steering)
    }

    /// Score one committed real tool result exactly once. Every path — an
    /// ordinary execution, a guard answer, an intercepted call, and
    /// `finish_intercepted_tool` — goes through here, so the decay and the
    /// detector/G window see the same sequence the model sees.
    fn score_tool_result(
        &mut self,
        call: &ToolCall,
        result: &Result<ToolOutput, String>,
        text: &str,
        notice: &mut Option<Notice>,
        cite: &mut Option<(String, String)>,
    ) {
        if poll_guard_fired(result) {
            // The guard answered: decay like any result, occupy a None window
            // slot, and truncate A/B's adjacency.
            self.poll_watch.note_guard_result(text);
            return;
        }
        let started = result
            .as_ref()
            .is_ok_and(|output| output.background_started);
        if let Some(crossed) = self.poll_watch.note_tool_result(
            &call.name,
            &call.arguments,
            text,
            started,
            result.is_err(),
        ) {
            *notice = Some(crossed);
            *cite = Some((call.name.clone(), call.arguments.clone()));
        }
    }

    fn begin_waiting_input(&mut self, request: UserInputRequest) {
        let mut shared = self.shared.lock().unwrap();
        shared.input_claimed = false;
        shared.waiting_input = Some(request.clone());
        shared.publish_status(SessionStatus::WaitingInput(request));
    }

    fn clear_waiting_input(&mut self, status: SessionStatus) {
        {
            let mut shared = self.shared.lock().unwrap();
            shared.waiting_input = None;
            shared.input_claimed = false;
        }
        // Leaving WaitingInput is a REAL status transition, so publish it
        // through the guarded helper: that notifies subscribers AND, when it
        // lands on Idle, performs the turn-boundary metadata touch. The old
        // direct `send_replace` skipped the touch, and the idle loop's later
        // `status(Idle)` then saw an unchanged value and skipped it too, so a
        // cancelled `request_user_input` turn left `last_active_at` /
        // `entry_count` stale. The waiting-input fields above are cleared
        // unconditionally, independently of the status value.
        self.status(status);
    }

    /// Register an asynchronous question (`request_user_input` with
    /// `async: true`) and keep the turn going. Pure memory: a restart drops
    /// every unanswered question, while the model's receipt stays in history.
    fn register_pending_question(&mut self, request: UserInputRequest) {
        self.shared
            .lock()
            .unwrap()
            .register_pending_question(request);
    }

    /// Commit every queued asynchronous answer as exactly one durable,
    /// user-shaped Notice each:
    ///
    /// ```text
    /// [question {call_id}]
    /// Question: {prompt}
    /// [answer]
    /// {answer}
    /// ```
    ///
    /// The command is only consumed when `Shared` still holds the claimed
    /// question, so an unknown, stale, or repeated answer never writes a
    /// second Notice. A committed answer arms one ordinary provider request
    /// (`pending_regular_reaction`): an idle session starts a new turn, while
    /// a running turn consumes it at its next request boundary with the
    /// Notice already in context.
    async fn commit_answers(&mut self) -> anyhow::Result<bool> {
        let mut committed = false;
        while let Some(index) = self
            .pending
            .iter()
            .position(|command| matches!(command, PendingCommand::Answer { .. }))
        {
            let Some(PendingCommand::Answer { call_id, answers }) = self.pending.remove(index)
            else {
                unreachable!("matched a queued answer")
            };
            let notice = self
                .shared
                .lock()
                .unwrap()
                .answer_notice(&call_id, &answers);
            let Some(text) = notice else {
                // Unknown, already answered, or unclaimed: ignore, do not
                // panic and do not duplicate.
                continue;
            };
            self.commit(SessionEntry::Notice { text }).await?;
            self.shared
                .lock()
                .unwrap()
                .resolve_pending_question(&call_id);
            committed = true;
        }
        if committed {
            self.pending_regular_reaction = true;
        }
        Ok(committed)
    }

    async fn await_input_answer(
        &mut self,
        call: &ToolCall,
    ) -> WaitResult<Result<Vec<(String, String)>, String>> {
        self.prepare_web_attach();
        let mut pending = Vec::new();
        loop {
            match self.commands.recv().await {
                Some(SessionCommand::Answer {
                    call_id, answers, ..
                }) if call_id == call.id => {
                    return WaitResult {
                        outcome: WaitOutcome::Completed(Ok(answers)),
                        pending,
                    };
                }
                Some(SessionCommand::WebAttach(reply)) => {
                    // WaitingInput is a stable runner boundary: answer the
                    // attach immediately from the head frozen before this
                    // wait, without buffering it behind a human answer.
                    respond_web_attach_shared(&self.shared, reply);
                }
                Some(SessionCommand::Cancel) => {
                    return WaitResult {
                        outcome: WaitOutcome::Released,
                        pending,
                    };
                }
                Some(command) => pending.push(command),
                None => {
                    return WaitResult {
                        outcome: WaitOutcome::Closed,
                        pending,
                    };
                }
            }
        }
    }

    fn prepare_web_attach(&self) {
        let (
            entries,
            locations,
            next_before_seq,
            next_older_session,
            history_start,
            history_end,
            returned_boundaries,
        ) = self.agent.web_head_page(200, self.store.is_jsonl());
        // Normalize the page contract at the source: `None` means "this
        // session". A head-only resume whose own compaction opened the head
        // carries a cursor tagged with the session's OWN id (its earlier rows
        // are its own); consumers must not mistake it for a fork ancestor and
        // suppress the child-bound gap fill. A real ancestor stays `Some`.
        let next_older_session = next_older_session.filter(|owner| *owner != self.session);
        let mut shared = self.shared.lock().unwrap();
        let log_start = shared.log.len();
        shared.web_head = Some(WebHead {
            entries,
            locations,
            next_before_seq,
            next_older_session,
            history_start,
            history_end,
            returned_boundaries,
            log_start,
        });
    }

    fn publish_web_attaches(&mut self) {
        if self.pending_web_attaches.is_empty() {
            return;
        }
        self.prepare_web_attach();
        for reply in self.pending_web_attaches.drain(..) {
            respond_web_attach_shared(&self.shared, reply);
        }
    }

    fn status(&self, status: SessionStatus) {
        // Notification is UNCONDITIONAL: `send_replace` always publishes, even
        // for a value the watch already holds, so every subscriber observes
        // exactly what it observed before the metadata gate existed (the
        // idle loop re-enters the turn-end block on every projection tick, and
        // the summary listener relies on seeing those publishes).
        // The store write is never made under the shared mutex.
        let changed = {
            let mut shared = self.shared.lock().unwrap();
            let previous = shared.publish_status(status.clone());
            previous != status
        };
        if !(changed && matches!(status, SessionStatus::Idle)) {
            return;
        }
        // Turn-boundary metadata touch (R4): the sessions audit table is
        // appended once per actual return to Idle — not per event, and not
        // per repeated idle tick (double-write amplification), so an idle
        // session writes one row per turn instead of one per second.
        // Fire-and-forget: the write is spawned and never awaited, so losing
        // the final touch at process exit is acceptable (the audit table keeps
        // the last committed snapshot).
        self.store.touch_meta(&self.root, &self.session);
    }
    fn publish_finished(shared: &mut Shared, result: SessionResult) {
        shared.commands_open = false;
        let _ = shared.publish_status(SessionStatus::Finished(result));
    }

    async fn finalize_when_idle(&mut self, result: SessionResult) -> bool {
        #[cfg(test)]
        if let Some(hook) = self.before_finalize.take() {
            hook();
        }
        let command = {
            let mut shared = self.shared.lock().unwrap();
            match self.commands.try_recv() {
                Ok(command) => Some(command),
                Err(mpsc::error::TryRecvError::Empty)
                | Err(mpsc::error::TryRecvError::Disconnected) => {
                    // Claim the terminal state atomically with the final
                    // no-command check: commands are admitted under this same
                    // lock, so none can slip in while the stop fact is
                    // persisted below (and no lock is held across the await).
                    shared.commands_open = false;
                    None
                }
            }
        };
        if let Some(command) = command {
            if let SessionCommand::WebAttach(reply) = command {
                // The runner received the request at its terminal safe point.
                // No live runner will remain after this response.
                self.prepare_web_attach();
                respond_web_attach_shared(&self.shared, reply);
            } else {
                self.queue(command);
            }
            return false;
        }
        // The final no-command decision is made: stop the continuation and
        // persist its reason (including a sync Cancel's pending stop fact)
        // BEFORE publishing Finished. A Waiting projection must never be
        // reported as Finished while its live child is simply not awaited.
        self.flush_goal_continuation_fact().await;
        let continuation_reason = match &result {
            SessionResult::Completed(_) => "session finished",
            SessionResult::Failed(_) => "session failed",
            SessionResult::Cancelled => "session cancelled",
            SessionResult::Closed => "session closed",
        };
        self.stop_goal_continuation(continuation_reason).await;
        self.goal_continuation_usage_unavailable = false;
        self.armed_trigger = None;
        self.maintenance_resume = false;
        self.turn_just_ended = false;
        // Any audio prompt still held out of history can never be sent once
        // the session finishes: surface a durable + live Error naming the
        // attachment hashes BEFORE publishing Finished (never a silent drop,
        // never a fake UserPrompt/model success).
        self.fail_deferred_media_prompts(&result).await;
        let mut shared = self.shared.lock().unwrap();
        Self::publish_finished(&mut shared, result);
        true
    }

    async fn terminate(&mut self, result: SessionResult, pending: Vec<SessionCommand>) {
        self.flush_goal_continuation_fact().await;
        let continuation_reason = match &result {
            SessionResult::Completed(_) => "session finished",
            SessionResult::Failed(_) => "session failed",
            SessionResult::Cancelled => "session cancelled",
            SessionResult::Closed => "session closed",
        };
        self.stop_goal_continuation(continuation_reason).await;
        self.goal_continuation_usage_unavailable = false;
        self.armed_trigger = None;
        self.maintenance_resume = false;
        self.turn_just_ended = false;
        if let SessionResult::Failed(text) = &result {
            self.commit_error(text.clone()).await;
        }
        self.intake_after_operation(pending);
        // Termination is also an attach safe point: resolve requests already
        // admitted by the preceding operation before closing the runner.
        self.publish_web_attaches();
        loop {
            while self.has_work() {
                match self.pending.front() {
                    Some(PendingCommand::AgentMessage { .. }) => {
                        let Some(PendingCommand::AgentMessage { source, body }) =
                            self.pending.pop_front()
                        else {
                            unreachable!()
                        };
                        if let Err(error) = self.commit_agent_message(source, body).await {
                            self.commit_error(format!(
                                "persisting accepted agent message while terminating: {error:#}"
                            ))
                            .await;
                        }
                    }
                    Some(PendingCommand::Prompt { .. }) => {
                        let batch = self.take_prompt_batch();
                        if !batch.is_empty()
                            && let Err(error) = self.commit_user_batch(batch).await
                        {
                            self.commit_error(format!(
                                "persisting accepted prompt while terminating: {error:#}"
                            ))
                            .await;
                        }
                    }
                    Some(PendingCommand::Compact) => {
                        self.pending.pop_front();
                    }
                    // Goal mutations and continuation resets are dropped
                    // while terminating: the session is ending, nothing will
                    // apply them. An asynchronous answer is dropped for the
                    // same reason: its Notice needs a provider request that
                    // will never come, and nothing was promised durably.
                    Some(PendingCommand::Goal(_))
                    | Some(PendingCommand::Continue(_))
                    | Some(PendingCommand::Answer { .. }) => {
                        self.pending.pop_front();
                    }
                    None => unreachable!(),
                }
            }
            if self.finalize_when_idle(result.clone()).await {
                return;
            }
        }
    }

    /// Queue a steering command, returning the local release outcome (see
    /// `Steering`). `Cancel` is a release: it is not queued, and the result
    /// reflects whether prompts are already pending.
    fn queue(&mut self, command: SessionCommand) -> Steering {
        match command {
            SessionCommand::AgentMessage { source, body } => {
                self.pending
                    .push_back(PendingCommand::AgentMessage { source, body });
                Steering::None
            }
            SessionCommand::Prompt(prompt) => {
                self.armed_trigger = None;
                self.pending.push_back(PendingCommand::Prompt {
                    text: prompt,
                    queued: true,
                    images: Vec::new(),
                    audios: Vec::new(),
                    videos: Vec::new(),
                    deferred_order: None,
                });
                Steering::None
            }
            SessionCommand::PromptWithImages { text, images } => {
                self.armed_trigger = None;
                self.pending.push_back(PendingCommand::Prompt {
                    text,
                    queued: true,
                    images,
                    audios: Vec::new(),
                    videos: Vec::new(),
                    deferred_order: None,
                });
                Steering::None
            }
            SessionCommand::PromptWithMedia {
                text,
                images,
                audios,
            } => {
                self.armed_trigger = None;
                self.pending.push_back(PendingCommand::Prompt {
                    text,
                    queued: true,
                    images,
                    audios,
                    videos: Vec::new(),
                    deferred_order: None,
                });
                Steering::None
            }
            SessionCommand::PromptWithAttachments {
                text,
                images,
                audios,
                videos,
            } => {
                self.armed_trigger = None;
                self.pending.push_back(PendingCommand::Prompt {
                    text,
                    queued: true,
                    images,
                    audios,
                    videos,
                    deferred_order: None,
                });
                Steering::None
            }
            SessionCommand::Compact => {
                self.pending.push_back(PendingCommand::Compact);
                Steering::None
            }
            SessionCommand::Goal(command) => {
                self.pending.push_back(PendingCommand::Goal(command));
                Steering::None
            }
            SessionCommand::Continue(budget) => {
                self.pending.push_back(PendingCommand::Continue(budget));
                Steering::None
            }
            SessionCommand::SwitchModel {
                profile,
                model,
                context_window,
            } => {
                // Instant, not queued: the new model applies to the next
                // model call (a call already in flight keeps its model).
                self.agent.set_model(model, context_window);
                // The live routing identity a fork child must inherit; the
                // request head captured at build time is stale from here on.
                // `shared.supports_vision` is deliberately NOT written here:
                // every entry updates it when the switch is successfully
                // enqueued, and applying an older command must never
                // overwrite a newer enqueued model's capability. Admission /
                // consumption checks use that latest enqueued value, while
                // the commit gate checks the actually installed model.
                self.shared.lock().unwrap().live_model = Some((profile, context_window));
                // A different model sees a different context: the rounds the
                // wait detectors were citing no longer exist for it.
                self.poll_watch.invalidate();
                // Compatibility release happens ONCE per drain / buffered
                // switch batch using the FINAL installed capabilities (see
                // `drain_ready_commands` / `apply_pending_model_switches`):
                // releasing after each individual install could reorder
                // deferred prompts when one drain carries several switches.
                Steering::None
            }
            SessionCommand::Cancel => {
                // Cancel invalidates an already-armed driver and every
                // Continue that was queued before it. A later Continue is
                // queued after this removal and may explicitly re-arm.
                self.pending
                    .retain(|pending| !matches!(pending, PendingCommand::Continue(_)));
                self.disarm_for_cancel();
                self.release_steering()
            }
            SessionCommand::Answer {
                call_id, answers, ..
            } => {
                // A blocking answer never reaches here (`await_input_answer`
                // consumes the matching command); this is an asynchronous
                // answer, committed as a durable Notice at the next safe
                // point instead of becoming a prompt.
                self.pending
                    .push_back(PendingCommand::Answer { call_id, answers });
                Steering::None
            }
            SessionCommand::WebAttach(reply) => {
                self.pending_web_attaches.push(reply);
                Steering::None
            }
            SessionCommand::WatchRefs { reply } => {
                // The watcher is a task this runner owns, so the wake is
                // forwarded straight to it — no second command channel, no
                // scheduler. Dropping `reply` (no watcher, or a watcher
                // already gone) IS the answer; the caller sees a closed
                // reply, never a silent success.
                if let Some(wake) = self.ref_watch_wake.as_ref() {
                    let _ = wake.send(reply);
                }
                Steering::None
            }
            SessionCommand::AskUser { .. } => {
                // A tool question only ever arrives while the runner waits on
                // that tool (`wait_for_operation` answers it inline). One that
                // reaches the queue has no parked tool left: dropping the
                // command resolves the ask as cancelled instead of waiting
                // forever — and its sender releases the ask-slot reservation on
                // the way out, so the next ask is admitted.
                Steering::None
            }
        }
    }

    /// A pending batch may start its own automatic turn unless a Cancel
    /// paused it (a later normal user turn re-enables it).
    fn deliverable_background_pending(&self) -> bool {
        self.pending_background_delivery && !self.background_delivery_after_cancel
    }

    /// Arm the one ordinary Background request. A deferred completion batch
    /// is presented only by a turn armed FOR it: a turn that exists for a
    /// Notice keeps its own reaction and the batch waits for the next truly
    /// idle arm. With nothing to present and nothing to react to, nothing is
    /// armed: a Cancel-paused batch (like one already presented) is
    /// archive-only until a normal user turn, and a request it woke would
    /// carry no new context while revoking the cancel.
    fn arm_background_turn(&mut self) {
        if !self.pending_regular_reaction && !self.deliverable_background_pending() {
            return;
        }
        self.armed_trigger = Some(RunnerTrigger::Background);
        self.background_delivery_armed =
            self.pending_background_delivery && !self.pending_regular_reaction;
    }

    /// Cancel disarms the live continuation without affecting background work.
    /// The stop reason and last balance stay visible (`stopped: cancelled`);
    /// an already-stopped/off driver keeps the reason it had. Pure in-memory
    /// part, shared by the sync command queue and the async operation paths.
    fn disarm_for_cancel(&mut self) {
        if self.goal_continuation_armed {
            self.shared
                .lock()
                .unwrap()
                .emit_presentation(AgentEvent::Display("goal continuation cancelled".into()));
            self.goal_continuation_armed = false;
            self.goal_continuation_reason = Some("cancelled".to_owned());
            self.goal_continuation_fact_pending = true;
            self.publish_goal_continuation();
            self.goal_continuation_usage_unavailable = false;
        }
        self.turn_just_ended = false;
        self.maintenance_resume = false;
        self.armed_trigger = None;
        self.background_delivery_armed = false;
        // A cancel suppresses the pending batch's automatic turn until a
        // normal user turn has ended: the cancel must not be revoked by an
        // immediate delivery turn. The flag is set unconditionally because a
        // completion can still be committed after this point (a tool batch's
        // safe point, a task that was already finishing); those reports stay
        // readable and eligible, they just wait for the user's next turn.
        self.background_delivery_after_cancel = true;
        // An explicit release is the sole non-request consumption path.
        self.pending_regular_reaction = false;
    }

    /// Async cancel path: the in-memory disarm plus the one durable stopped
    /// fact.
    async fn invalidate_trigger_for_cancel(&mut self) {
        self.disarm_for_cancel();
        self.flush_goal_continuation_fact().await;
    }

    /// Flush a stopped fact recorded by a sync cancel path at the next async
    /// safe point (never per provider request).
    async fn flush_goal_continuation_fact(&mut self) {
        if !self.goal_continuation_fact_pending {
            return;
        }
        self.goal_continuation_fact_pending = false;
        if let Err(error) = self.persist_goal_continuation_fact().await {
            tracing::warn!("e-agent: cannot persist goal continuation stop: {error:#}");
        }
    }

    async fn commit_backgrounds(&mut self) -> anyhow::Result<bool> {
        let mut any = false;
        loop {
            // Re-drain on every pass: a completion that arrives while the
            // previous entry's store append is awaiting must not be left in
            // the channel past this flush — it would miss this safety
            // boundary (the next provider call would not see it).
            self.agent.drain_background_ready();
            let Some(entry) = self.agent.peek_background_entry() else {
                return Ok(any);
            };
            // Persist the completion first, then drop the id from the live
            // set and re-project, and only then apply/publish. Ordering is
            // what keeps a real completion from being hidden behind a
            // still-live row. It is NOT atomic: a crash after this append
            // and before the row delete leaves both a committed completion
            // and a leftover row, which the next restart reports as killed
            // with the process (the completion stays in history too).
            let child_id = match &entry {
                SessionEntry::BackgroundCompletion { id, .. } => Some(*id),
                _ => None,
            };
            let archived_only = matches!(
                &entry,
                SessionEntry::BackgroundCompletion {
                    archived_only: true,
                    ..
                }
            );
            let locations = self
                .store
                .append_located(&self.root, &self.session, std::slice::from_ref(&entry))
                .await?;
            let location = locations.into_iter().next();
            self.agent.ack_background_entry();
            if let Some(id) = child_id {
                self.shared.lock().unwrap().goal_children.remove(&id);
            }
            self.sync_background_projection().await;
            let event = match &entry {
                SessionEntry::Notice { text } => AgentEvent::Notice(text.clone()),
                SessionEntry::BackgroundCompletion {
                    id,
                    output,
                    label,
                    started_at_ms,
                    duration_ms,
                    exit_code,
                    signal,
                    status,
                    kind,
                    cancellation_source,
                    archived_only,
                } => AgentEvent::BackgroundCompletionNotice {
                    archived_only: *archived_only,
                    id: *id,
                    output: output.clone(),
                    label: label.clone(),
                    started_at_ms: *started_at_ms,
                    duration_ms: *duration_ms,
                    exit_code: *exit_code,
                    signal: signal.clone(),
                    status: status.clone(),
                    kind: kind.clone(),
                    cancellation_source: *cancellation_source,
                },
                _ => unreachable!("peek_background_entry returns a background entry"),
            };
            let fresh_ingress = matches!(
                &entry,
                SessionEntry::Notice { .. } | SessionEntry::BackgroundCompletion { .. }
            );
            if child_id.is_some() {
                // Waiting produced something: a second sleep/no-op after a
                // completion is legitimate pacing for the NEXT task, so the
                // per-turn wait counters start over (the cross-call chains do
                // not: the calls themselves did not change).
                self.poll_watch.background_completed();
            }
            self.agent.apply_entry_located(entry, location);
            let mut shared = self.shared.lock().unwrap();
            shared.set_history_boundary(self.agent.history().len());
            shared.emit_durable(event);
            if fresh_ingress {
                // Arm only after append + owner acknowledgement + apply. A
                // replayed historical row never passes through this path.
                if archived_only {
                    // Already persisted, fanned out and on the panel. The
                    // provider sees it only through the one batched Notice an
                    // idle turn commits; this latch survives queued user work
                    // and other Notice turns.
                    self.pending_background_delivery = true;
                } else {
                    // Legacy-shaped / subagent completion: enters the very
                    // next request, exactly as before.
                    self.pending_regular_reaction = true;
                }
                any = true;
            }
        }
    }

    fn has_prompt_work(&self) -> bool {
        self.pending.iter().any(|command| {
            matches!(
                command,
                PendingCommand::Prompt { .. } | PendingCommand::AgentMessage { .. }
            )
        })
    }

    fn release_steering(&self) -> Steering {
        if self.has_prompt_work() {
            Steering::ReleasedWithPrompts
        } else {
            Steering::ReleasedIdle
        }
    }

    fn drain_ready_commands(&mut self) -> Steering {
        let mut released = false;
        while let Ok(command) = self.commands.try_recv() {
            released |= matches!(command, SessionCommand::Cancel);
            self.queue(command);
        }
        // A SwitchModel drained above may have restored a capability: release
        // compatible deferred media prompts BEFORE any caller checks has_work,
        // waits for input, or consumes a newly queued prompt in this same turn.
        self.release_deferred_media_prompts();
        if released {
            self.release_steering()
        } else {
            Steering::None
        }
    }

    /// Consume commands buffered behind a Cancel-released operation. The
    /// Cancel itself was consumed by `wait_for_operation`; its happens-before
    /// relation also invalidates every earlier buffered Continue, while later
    /// commands received through the normal queue may explicitly re-arm.
    fn intake_after_cancel(&mut self, pending: Vec<SessionCommand>) -> Steering {
        self.pending
            .retain(|pending| !matches!(pending, PendingCommand::Continue(_)));
        self.intake_after_operation(
            pending
                .into_iter()
                .filter(|command| !matches!(command, SessionCommand::Continue(_)))
                .collect(),
        )
    }

    fn intake_after_operation(&mut self, pending: Vec<SessionCommand>) -> Steering {
        let mut released = false;
        for command in pending {
            released |= matches!(command, SessionCommand::Cancel);
            self.queue(command);
        }
        // Do NOT release between buffered and channel switches: the drain
        // below applies every ready channel command first and releases
        // compatible deferred prompts once with the final capabilities.
        released |= self.drain_ready_commands() != Steering::None;
        if released {
            self.release_steering()
        } else {
            Steering::None
        }
    }

    /// Combine two partial steering results (e.g. a single queued command
    /// plus whatever a subsequent drain picked up): any release wins, and
    /// its classification is recomputed from the final queue state so a
    /// prompt arriving after the cancel is still counted as
    /// `ReleasedWithPrompts`.
    fn merge_steering(&self, a: Steering, b: Steering) -> Steering {
        if a == Steering::None && b == Steering::None {
            Steering::None
        } else {
            self.release_steering()
        }
    }

    /// Apply `SwitchModel` commands cached while an operation was in flight,
    /// returning the remaining commands in their original order for the
    /// regular intake. `wait_for_operation` collects commands received
    /// during e.g. a tool execution into `pending`; the switch applies from
    /// the next model call on (history keeps tool images unconditionally, so
    /// no result interpretation depends on the model — non-vision request
    /// copies are stripped at send time).
    fn apply_pending_model_switches(
        &mut self,
        pending: Vec<SessionCommand>,
    ) -> Vec<SessionCommand> {
        let mut deferred = Vec::with_capacity(pending.len());
        for command in pending {
            match command {
                SessionCommand::SwitchModel {
                    profile,
                    model,
                    context_window,
                } => {
                    self.agent.set_model(model, context_window);
                    // A different model sees a different context: the rounds
                    // the detectors were citing no longer exist for it, so
                    // nothing may be carried across the switch. As in
                    // `queue`, leave `shared.supports_vision` alone: it
                    // already tracks the newest successfully enqueued switch
                    // and an older buffered command must not overwrite it.
                    self.poll_watch.invalidate();
                    self.shared.lock().unwrap().live_model = Some((profile, context_window));
                }
                other => deferred.push(other),
            }
        }
        // Buffered switches all apply together. Deferred prompts are NOT
        // released here: the caller queues the remaining buffered commands
        // and drains channel commands, then the drain releases ONCE against
        // the final installed capabilities (preserving original FIFO).
        deferred
    }

    fn has_work(&self) -> bool {
        !self.pending.is_empty()
    }

    /// FIFO/same-turn handoff after a safe point with queued work: the caller
    /// ends this turn so the outer loop consumes the queue. Preserves an
    /// accepted input answer's same-turn resume, keeps Goal maintenance
    /// inside its interrupted automatic turn (stopping first if maintenance
    /// spent the hard cap), and reopens a blank ordinary turn for queued
    /// maintenance without displacing a real prompt.
    async fn defer_turn_for_queued_work(
        &mut self,
        goal_turn: bool,
        human_required_continuation: bool,
        compaction_completed: bool,
    ) {
        if human_required_continuation {
            // Accepted input remains owned by this tool turn even when FIFO
            // maintenance follows an exhausted Goal driver. Resume without
            // rearming or resetting tools.
            self.armed_trigger = Some(RunnerTrigger::Resume);
            self.maintenance_resume = true;
        } else if goal_turn {
            if self.goal_continuation_allows_mid_turn_request() {
                // Goal commands and compaction are FIFO maintenance within
                // this interrupted Goal turn. A successful pause/clear clears
                // the trigger in apply_goal_command.
                self.armed_trigger = Some(RunnerTrigger::Goal);
                self.maintenance_resume = true;
            } else {
                // A charged compaction may have spent the token cap (or
                // recorded missing usage): stop and persist before handing
                // off FIFO work, never Idle still Armed at remaining 0.
                self.stop_goal_continuation_for_hard_stop().await;
            }
        } else if !self
            .pending
            .iter()
            .any(|command| matches!(command, PendingCommand::Prompt { .. }))
            && self.pending.iter().any(|command| match command {
                PendingCommand::Compact | PendingCommand::AgentMessage { .. } => true,
                // A Goal command or Continue queued while an accepted
                // compaction ran is FIFO maintenance; the ordinary tool turn
                // still owes its final answer, and an effective Continue arms
                // the driver without replacing that turn. Real prompts above
                // always own the next turn.
                PendingCommand::Goal(_) | PendingCommand::Continue(_) => compaction_completed,
                _ => false,
            })
        {
            // Commit queued maintenance before the next round, then resume
            // without resetting tools.
            self.armed_trigger = Some(RunnerTrigger::Resume);
            self.maintenance_resume = true;
        }
    }

    /// Post-compaction safe point shared by the pre-request Codex image-budget
    /// auto-compaction and the model-requested compaction: asynchronous
    /// answers and subagent completions that arrived while the compaction was
    /// in flight are committed here, and a command queued during it is FIFO
    /// work that must run before the old automatic request (`Steering::None`
    /// only means no Cancel arrived). A Goal driver hands a regular reaction
    /// off to a Background turn instead of consuming fresh ingress itself.
    async fn post_compaction_safe_point(
        &mut self,
        goal_turn: bool,
        human_required_continuation: bool,
    ) -> PostCompactionFlow {
        if let Err(error) = self.commit_answers().await {
            self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                .await;
            return PostCompactionFlow::Return;
        }
        if let Err(error) = self.commit_backgrounds().await {
            self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                .await;
            return PostCompactionFlow::Return;
        }
        // A command queued while the compaction was in flight (or during the
        // answer/background safe point) is FIFO work: it must be processed
        // before this old automatic request, exactly like the post-tool-batch
        // safe point.
        let steering = self.drain_ready_commands();
        self.publish_web_attaches();
        if steering != Steering::None {
            self.shared
                .lock()
                .unwrap()
                .emit_presentation(AgentEvent::Display("turn cancelled".into()));
            if self.release_after_preempt(steering).await {
                return PostCompactionFlow::Return;
            }
            return PostCompactionFlow::BreakTurn;
        }
        if self.has_work() {
            self.defer_turn_for_queued_work(goal_turn, human_required_continuation, true)
                .await;
            return PostCompactionFlow::BreakTurn;
        }
        if goal_turn && !human_required_continuation && self.pending_regular_reaction {
            self.arm_background_turn();
            return PostCompactionFlow::BreakTurn;
        }
        PostCompactionFlow::Continue
    }

    /// Pop the contiguous leading Prompt commands as one batch. The commands
    /// themselves are returned (no parallel tuples): `commit_user_batch`
    /// consumes the same `PendingCommand::Prompt { text, queued, images }`
    /// values the queue already holds, preserving each item's text/image
    /// boundary and enqueue order.
    fn take_prompt_batch(&mut self) -> Vec<PendingCommand> {
        let mut batch = Vec::new();
        while matches!(self.pending.front(), Some(PendingCommand::Prompt { .. })) {
            let Some(command) = self.pending.pop_front() else {
                unreachable!()
            };
            batch.push(command);
        }
        batch
    }

    /// Handle a release that preempted an in-flight operation (or arrived at
    /// an idle moment), decided from the local `Steering` — there is no
    /// persistent "cancelled" state to carry across turns.
    ///
    /// Returns `true` when the runner must return (FinishWhenIdle finalized
    /// `Cancelled`); `false` means the caller should end the current turn
    /// (`ReleasedWithPrompts`) or just continue (`ReleasedIdle` under
    /// WaitForInput, which returns to Idle and stays alive for future
    /// input).
    async fn release_after_preempt(&mut self, steering: Steering) -> bool {
        match steering {
            Steering::None => unreachable!("release_after_preempt requires a release"),
            Steering::ReleasedWithPrompts => {
                // The queued batch is consumed by the outer loop on the next
                // iteration; the turn(s) started from it decide the session
                // end naturally.
                self.shared
                    .lock()
                    .unwrap()
                    .emit_presentation(AgentEvent::Display("processing queued prompts".into()));
                false
            }
            Steering::ReleasedIdle => {
                self.publish_web_attaches();
                if self.policy == IdlePolicy::FinishWhenIdle {
                    // Emergency cancel with nothing queued: finalize right
                    // here — no "cancelled but waiting forever" state. The
                    // last `finalize_when_idle` check still gives a
                    // concurrently queued prompt the chance to open a new
                    // turn instead.
                    self.finalize_when_idle(SessionResult::Cancelled).await
                } else {
                    self.status(SessionStatus::Idle);
                    false
                }
            }
        }
    }

    async fn compact_operation(
        &mut self,
        source: CompactionSource,
        goal_owned_compaction: bool,
    ) -> OperationFlow {
        self.status(SessionStatus::Compacting);
        self.prepare_web_attach();
        self.shared.lock().unwrap().compaction_streaming = true;
        let waited = await_compaction(&mut self.agent, &mut self.commands, &self.shared).await;
        self.shared.lock().unwrap().compaction_streaming = false;
        match waited.outcome {
            WaitOutcome::Completed(Ok(out)) => {
                let usage = out.usage;
                let mut token_cap_exhausted = false;
                if goal_owned_compaction
                    && self.goal_continuation_unit
                        == Some(crate::agent::GoalContinuationUnit::Tokens)
                {
                    match usage.as_ref() {
                        Some(usage) => {
                            token_cap_exhausted = self.charge_goal_continuation_tokens(usage);
                            self.publish_goal_continuation();
                            if token_cap_exhausted {
                                self.emit_goal_cap_exhausted();
                                // This maintenance operation cannot resume the
                                // interrupted turn after consuming its cap.
                                self.maintenance_resume = false;
                            }
                        }
                        None => {
                            self.goal_continuation_usage_unavailable = true;
                            self.stop_goal_continuation("model usage unavailable").await;
                            self.armed_trigger = None;
                            // The charged maintenance cannot resume its
                            // interrupted turn after usage is unavailable.
                            self.maintenance_resume = false;
                            self.shared
                                .lock()
                                .unwrap()
                                .emit_presentation(AgentEvent::Display(
                                    "goal continuation stopped: model usage unavailable".into(),
                                ));
                        }
                    }
                }
                let projection = entry_event(&out.entry).expect("compaction has a projection");
                let committed_seq = match self.commit(out.entry).await {
                    Ok(seq) => seq,
                    Err(error) => {
                        self.terminate(SessionResult::Failed(format!("{error:#}")), waited.pending)
                            .await;
                        return OperationFlow::Finished;
                    }
                };
                // The rounds the wait detectors cite were just replaced by the
                // compaction summary: drop the chains, counters and latch so a
                // notice can never refer to rounds that no longer exist in
                // context (nor claim a repeat across a rewritten history).
                self.poll_watch.invalidate();
                // A successful compaction rewrites the context: the next
                // charged request establishes a fresh baseline (old history is
                // neither refunded nor re-charged), and the current token-mass
                // estimate is unknown until that request reports usage.
                self.observed_context_tokens = None;
                if self.goal_continuation_unit == Some(crate::agent::GoalContinuationUnit::Tokens) {
                    self.goal_token_baseline = None;
                }
                // Publish the complete projection only after durable commit. Streaming
                // deltas were sent live-only while the operation was in flight.
                self.shared.lock().unwrap().emit_durable(projection);
                // 成功压缩后复位 auto-compact 锁存（失败/取消路径走
                // reset_auto_compact_request，此处不动）。refresh_context=false
                // 使 last_context_input 保持压缩前基线（UI 借此标注“压缩前”），
                // 若不复位，下一次普通轮结束时 run loop 用旧基线 ≥80% 判断会
                // 永久抑制自动压缩。复位是安全的防抖：run loop 只在普通轮结束
                // 时重新检查 last_context_input —— 该轮翻篇后新基线 <80% 不再
                // 触发；当前轮仍巨大则下一轮结束后再评估一次，同一轮内不会反复
                // 压缩。
                self.agent.clear_auto_compacted();
                // 压缩用量落盘（kind="compact"）。与 agent.rs 的 `Agent::compact`
                // （直接调用路径，无 store 访问权）不是同一事件：runner 走的是
                // `prepare_compaction`，生产环境压缩只经此处落盘，不会重复写入。
                // seq = the compaction entry's ACTUAL session_entries.seq.
                // Successful compaction is a presentation boundary even when
                // the provider omitted usage for this operation.
                self.shared.lock().unwrap().usage_pre_compaction = true;
                if let Some(usage) = usage {
                    self.agent.apply_usage(Some(usage.clone()), false);
                    if let Err(error) = self
                        .store
                        .append_usage(
                            &self.root,
                            &self.session,
                            &self.agent.model_name(),
                            "compact",
                            committed_seq,
                            &usage,
                        )
                        .await
                    {
                        tracing::warn!("e-agent: cannot record compaction usage: {error:#}");
                    }
                }
                if token_cap_exhausted {
                    // Persist the stop fact after the compaction entry (so it
                    // remains the last continuation fact) but before Idle or
                    // queued FIFO handoff can observe an Armed zero balance.
                    self.stop_goal_continuation_for_hard_stop().await;
                }
                let steering = self.intake_after_operation(waited.pending);
                self.publish_web_attaches();
                self.status(source.resume_status());
                OperationFlow::Done(steering, true)
            }
            WaitOutcome::Completed(Err(error)) => {
                self.agent.reset_auto_compact_request();
                if goal_owned_compaction {
                    self.stop_goal_continuation("compaction failed").await;
                    self.goal_continuation_usage_unavailable = false;
                    self.armed_trigger = None;
                    self.maintenance_resume = false;
                    self.turn_just_ended = false;
                }
                let text = format!("{}compaction error: {error:#}", source.prefix());
                // Both manual and auto compaction failures are real harness
                // errors: persisted as an Error entry and fanned out as an
                // `AgentEvent::Error` (audit-visible on resume/late attach).
                // A cancel stays a Display projection and never lands as an Error entry.
                self.commit_error(text).await;
                let steering = self.intake_after_operation(waited.pending);
                self.publish_web_attaches();
                self.status(source.resume_status());
                OperationFlow::Done(steering, false)
            }
            WaitOutcome::Released => {
                self.invalidate_trigger_for_cancel().await;
                // The in-flight compaction future was dropped: no entry, no
                // projection. The release is known (the Cancel was consumed
                // by wait_for_operation); classify from what is now queued.
                self.intake_after_cancel(waited.pending);
                let steering = self.release_steering();
                self.agent.reset_auto_compact_request();
                self.shared
                    .lock()
                    .unwrap()
                    .emit_presentation(AgentEvent::Display(format!(
                        "{}compaction cancelled",
                        source.prefix()
                    )));
                self.status(source.resume_status());
                OperationFlow::Released(steering)
            }
            WaitOutcome::Closed => {
                self.terminate(SessionResult::Closed, waited.pending).await;
                OperationFlow::Finished
            }
        }
    }

    async fn run(&mut self) {
        loop {
            // Deferred media prompts are released by `drain_ready_commands`
            // (after all buffered + channel commands are applied) and never
            // before an await: an intermediate release could later be
            // reordered by a second capability change before consumption.
            self.flush_goal_continuation_fact().await;
            // An armed Goal has a single precedence boundary: commands that
            // are already ready get first refusal. Compact/Goal commands are
            // handled below in FIFO order; only after that queue is clear do
            // newly-ready backgrounds replace the Goal trigger.
            let goal_boundary = self.armed_trigger == Some(RunnerTrigger::Goal);
            if !goal_boundary {
                match self.commit_backgrounds().await {
                    Ok(true)
                        if !(self.has_prompt_work()
                            || self.armed_trigger == Some(RunnerTrigger::Resume)
                                && self.maintenance_resume) =>
                    {
                        // A completion gets exactly one ordinary follow-up even
                        // when maintenance is queued. A later real prompt
                        // clears this marker and consumes the completion in
                        // the User turn instead.
                        self.arm_background_turn();
                    }
                    Ok(_) => {}
                    Err(error) => {
                        self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                            .await;
                        return;
                    }
                }
            }
            // Keep the public continuation projection in step with owned
            // background work (waiting vs armed) after completions commit.
            self.publish_goal_continuation();
            let mut steering = self.drain_ready_commands();
            if goal_boundary && self.armed_trigger != Some(RunnerTrigger::Goal) {
                // The first drain may invalidate an armed Goal with a real
                // prompt or Cancel. Do not release/finalize or start that
                // prompt until every completion already ready at this
                // boundary is durably committed. A real prompt consumes it in
                // the User call; it must not get a separate Background turn.
                match self.commit_backgrounds().await {
                    Ok(committed) => {
                        if committed && !self.has_prompt_work() {
                            self.arm_background_turn();
                        }
                    }
                    Err(error) => {
                        self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                            .await;
                        return;
                    }
                }
                // Store I/O above can give a racing command a chance to
                // arrive. Reclassify after the durable boundary so Cancel
                // cannot finalize early and a prompt cannot miss this User
                // call's completion injection.
                let drained = self.drain_ready_commands();
                steering = self.merge_steering(steering, drained);
            }
            // A release with nothing queued (no prompts) is handled right
            // here by the policy — even if maintenance (Compact) is pending,
            // an emergency cancel on FinishWhenIdle finalizes Cancelled and
            // the queued Compact is dropped without running (cancel = flush
            // applies to queued user messages, not to internal maintenance
            // commands; pinned by
            // steer_release_with_queued_compact_finish_when_idle_drops_the_compact).
            // ReleasedWithPrompts falls through: the queued batch is consumed
            // below and the turn(s) started from it decide the end naturally.
            if steering == Steering::ReleasedIdle && self.release_after_preempt(steering).await {
                return;
            }
            if matches!(
                self.pending.front(),
                Some(PendingCommand::AgentMessage { .. })
            ) {
                let Some(PendingCommand::AgentMessage { source, body }) = self.pending.pop_front()
                else {
                    unreachable!()
                };
                if let Err(error) = self.commit_agent_message(source, body).await {
                    self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                        .await;
                    return;
                }
                continue;
            }
            if matches!(self.pending.front(), Some(PendingCommand::Compact)) {
                self.pending.pop_front();
                // A manual compaction queued while the driver is armed at its
                // Goal boundary belongs to the continuation regardless of the
                // budget unit: its result is charged only for a token budget
                // (guarded inside `compact_operation`), while a failure stops
                // every Goal continuation. At an exhausted boundary the
                // driver is resolved first, so the explicitly requested
                // maintenance is ordinary work rather than a continuation.
                let goal_owned_compaction = self.armed_trigger == Some(RunnerTrigger::Goal)
                    && self.goal_continuation_armed
                    && !self.goal_continuation_token_exhausted();
                if self.goal_continuation_token_exhausted() {
                    self.stop_goal_continuation("token budget exhausted").await;
                    // A human-required continuation may be resuming through
                    // this FIFO compaction; do not discard its genuine
                    // same-turn resume while resolving the exhausted driver.
                    if self.armed_trigger != Some(RunnerTrigger::Resume) {
                        self.maintenance_resume = false;
                        self.armed_trigger = None;
                    }
                }
                match self
                    .compact_operation(CompactionSource::Manual, goal_owned_compaction)
                    .await
                {
                    OperationFlow::Done(steering, _) => {
                        if steering != Steering::None && self.release_after_preempt(steering).await
                        {
                            return;
                        }
                    }
                    OperationFlow::Released(steering) => {
                        if self.release_after_preempt(steering).await {
                            return;
                        }
                        // Queued prompts (if any) are consumed by the outer
                        // loop on the next iteration.
                    }
                    OperationFlow::Finished => return,
                }
                continue;
            }
            // Human goal mutation: apply + persist + fan out, then loop.
            // Must run before take_prompt_batch (an unconsumed Goal at the
            // front would start a turn with an empty prompt).
            if matches!(self.pending.front(), Some(PendingCommand::Goal(_))) {
                let Some(PendingCommand::Goal(command)) = self.pending.pop_front() else {
                    unreachable!()
                };
                if let Err(text) = self.apply_goal_command(command).await {
                    self.shared
                        .lock()
                        .unwrap()
                        .emit_presentation(AgentEvent::Error(text));
                }
                self.publish_web_attaches();
                continue;
            }
            if matches!(self.pending.front(), Some(PendingCommand::Continue(_))) {
                let Some(PendingCommand::Continue(budget)) = self.pending.pop_front() else {
                    unreachable!()
                };
                self.arm_goal_continuation(budget).await;
                continue;
            }
            // A human answer to an asynchronous question is durable ingress,
            // never a prompt: commit it as one user-shaped Notice before any
            // turn decision. The `pending_regular_reaction` it arms below
            // gives an idle session its provider request.
            if self
                .pending
                .iter()
                .any(|command| matches!(command, PendingCommand::Answer { .. }))
            {
                if let Err(error) = self.commit_answers().await {
                    self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                        .await;
                    return;
                }
                self.publish_web_attaches();
                continue;
            }
            // A fresh durable ingress is independent of Goal maintenance.
            // Once FIFO commands ahead of it have run, it owns one ordinary
            // request; an accepted human-answer Resume supplies that request
            // itself, preserving answer priority without a second empty turn.
            if self.pending.is_empty()
                && (self.pending_regular_reaction || self.deliverable_background_pending())
                && !(self.armed_trigger == Some(RunnerTrigger::Resume) && self.maintenance_resume)
            {
                self.arm_background_turn();
            }
            if self.pending.is_empty() && goal_boundary {
                // Finish the Goal precedence boundary exactly once. A
                // committed completion coalesces all ready entries into one
                // Background follow-up and supersedes the Goal charge.
                match self.commit_backgrounds().await {
                    Ok(committed) => {
                        if committed {
                            self.arm_background_turn();
                        }
                    }
                    Err(error) => {
                        self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                            .await;
                        return;
                    }
                };
                let steering = self.drain_ready_commands();
                if self.has_work() || steering != Steering::None {
                    if steering != Steering::None && self.release_after_preempt(steering).await {
                        return;
                    }
                    continue;
                }
            }
            if self.pending.is_empty() && self.armed_trigger == Some(RunnerTrigger::Goal) {
                // Goal mutations at the precedence boundary can make the
                // already-armed continuation ineligible. Drop it before the
                // provider call, without charging or emitting its Display
                // projection. Owned work suspends FRESH automatic turns only:
                // a same-turn maintenance resume continues the interrupted
                // turn (the work this turn started must not gate its own
                // resume); every other eligibility rule applies to both.
                let owned_background_blocks =
                    !self.maintenance_resume && self.goal_owned_background_outstanding();
                let goal_active = matches!(
                    self.agent.goal().as_ref().map(|goal| goal.status),
                    Some(GoalStatus::Active)
                );
                let fresh_goal_turn = !self.maintenance_resume;
                let eligible = self.goal_continuation_armed
                    && goal_active
                    && !owned_background_blocks
                    && !self.goal_continuation_usage_unavailable
                    && !self.goal_continuation_token_exhausted()
                    && (!fresh_goal_turn || !self.goal_continuation_turns_exhausted());
                if !eligible {
                    self.armed_trigger = None;
                    self.turn_just_ended = false;
                    if self.goal_continuation_armed && !goal_active {
                        self.stop_goal_continuation("goal is not active").await;
                    } else if self.goal_continuation_armed
                        && self.goal_continuation_token_exhausted()
                    {
                        self.stop_goal_continuation("token budget exhausted").await;
                    } else if self.goal_continuation_armed
                        && fresh_goal_turn
                        && self.goal_continuation_turns_exhausted()
                    {
                        self.stop_goal_continuation("turn limit reached").await;
                    } else {
                        self.publish_goal_continuation();
                    }
                    continue;
                }
                // Continuation start boundary: commands observed here win
                // without issuing the Goal provider call. After this drain,
                // the provider-call transition is the linearization point for
                // a continuation racing another sender.
                let steering = self.drain_ready_commands();
                if self.has_work() || steering != Steering::None {
                    if steering == Steering::ReleasedIdle
                        && self.release_after_preempt(steering).await
                    {
                        return;
                    }
                    continue;
                }
            }
            if self.pending.is_empty()
                && self.armed_trigger.is_none()
                && self.pending_regular_reaction
            {
                self.arm_background_turn();
                continue;
            }
            if self.pending.is_empty() && self.armed_trigger.is_none() {
                // An operation may complete in the same scheduling turn as a sender
                // queues follow-up work. Drain every command already ready before
                // applying FinishWhenIdle.
                let steering = self.drain_ready_commands();
                if self.has_work() {
                    continue;
                }
                if steering != Steering::None {
                    if self.release_after_preempt(steering).await {
                        return;
                    }
                    continue;
                }
                // The driver mounts only after a natural turn end. An active
                // goal by itself never arms it.
                if self.turn_just_ended && self.goal_continuation_armed {
                    let goal_active = matches!(
                        self.agent.goal().as_ref().map(|goal| goal.status),
                        Some(GoalStatus::Active)
                    );
                    if goal_active && self.goal_continuation_can_start_fresh_goal_turn() {
                        if !self.goal_owned_background_outstanding() {
                            self.armed_trigger = Some(RunnerTrigger::Goal);
                            continue;
                        }
                        // Owned non-detached work suspends the live driver;
                        // its completion gets the ordinary follow-up, whose
                        // natural end mounts this still-armed Goal again.
                        self.publish_goal_continuation();
                    } else {
                        self.armed_trigger = None;
                        if !goal_active {
                            self.stop_goal_continuation("goal is not active").await;
                        } else if self.goal_continuation_token_exhausted() {
                            self.stop_goal_continuation("token budget exhausted").await;
                        } else if self.goal_continuation_turns_exhausted() {
                            self.stop_goal_continuation("turn limit reached").await;
                        } else {
                            self.publish_goal_continuation();
                        }
                    }
                }
                self.status(SessionStatus::Idle);
                if self.policy == IdlePolicy::FinishWhenIdle
                    && !self.agent.has_blocking_background()
                {
                    let result = SessionResult::Completed(self.last_answer.clone());
                    if self.finalize_when_idle(result).await {
                        return;
                    }
                    continue;
                }
                // FinishWhenIdle waits indefinitely for blocking background
                // tasks. Their completion is injected as a follow-up turn.
                self.prepare_web_attach();
                // One-shot idle projection tick: a fresh `interval` would fire
                // its first tick immediately and spin this loop. Sleeping a
                // real second keeps the durable projection fresh while the
                // session waits for a blocking background completion.
                let projection_tick = tokio::time::sleep(std::time::Duration::from_secs(1));
                tokio::select! { biased;
                    _ = projection_tick, if self.background.is_some() => { self.sync_background_projection().await; continue; },
                    command = self.commands.recv() => match command {
                        Some(command) => {
                            let first = self.queue(command);
                            let drained = self.drain_ready_commands();
                            let steering = self.merge_steering(first, drained);
                            self.publish_web_attaches();
                            if steering != Steering::None
                                && !self.has_prompt_work()
                                && self.release_after_preempt(steering).await
                            {
                                return;
                            }
                            continue;
                        }
                        None => {
                            self.terminate(SessionResult::Closed, Vec::new()).await;
                            return;
                        }
                    },
                    ready = self.agent.wait_background_ready() => {
                        if ready { continue; }
                        self.terminate(SessionResult::Closed, Vec::new()).await;
                        return;
                    }
                }
            }
            let batch = self.take_prompt_batch();
            // A trigger classifies only an empty pending batch. A real user
            // batch always starts a User turn, even when maintenance retained
            // the Goal trigger behind it. A user turn never consumes the
            // pending background batch: that latch is cleared only by the
            // batched Notice below.
            let user_batch = !batch.is_empty();
            if user_batch {
                // A real user turn is what re-arms a batch a Cancel had
                // paused. Clearing at the START (not the end) keeps a cancel
                // observed while the previous turn was still finishing from
                // being undone by that turn's natural end; the batch is then
                // delivered once after this user turn.
                self.background_delivery_after_cancel = false;
            }
            let trigger = self.armed_trigger.take();
            // The one delivery turn: an empty prompt batch, the Background
            // trigger, AND the arm that was taken specifically for the pending
            // batch (`arm_background_turn`). A turn armed for a Notice keeps
            // `background_delivery_armed == false`, so a completion that
            // arrives while its tools run can never be consumed by that
            // turn's continuation round — it waits for its own idle turn.
            let delivery_turn = !user_batch
                && trigger == Some(RunnerTrigger::Background)
                && self.background_delivery_armed;
            self.background_delivery_armed = false;
            let mut background_batch_reported = false;
            let goal_turn = batch.is_empty() && trigger == Some(RunnerTrigger::Goal);
            let resume_turn = batch.is_empty()
                && (trigger == Some(RunnerTrigger::Resume) || self.maintenance_resume);
            self.maintenance_resume = false;
            self.turn_just_ended = false;

            self.status(SessionStatus::Busy);
            if user_batch {
                let accepted = match self.commit_user_batch(batch).await {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                            .await;
                        return;
                    }
                };
                if !accepted {
                    // Every item was a rejected image: the durable error was
                    // recorded and queued placeholders were consumed; do not
                    // start an empty model turn.
                    continue;
                }
            }
            // A genuinely NEW automatic Goal turn announces itself once with
            // a durable model-facing notice before its first provider request
            // (without it a continuation re-emits its previous answer).
            // Same-turn maintenance resumes and ordinary/human turns never
            // write it; it does NOT arm `pending_regular_reaction`.
            if goal_turn && !resume_turn && !self.goal_notice_unconsumed {
                if let Err(error) = self
                    .commit(SessionEntry::Notice {
                        text: GOAL_TURN_NOTICE.to_owned(),
                    })
                    .await
                {
                    // No provider request may start from an uncommitted
                    // notice: the session fails and stops.
                    self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                        .await;
                    return;
                }
                self.goal_notice_unconsumed = true;
                #[cfg(test)]
                if let Some(hook) = self.before_goal_notice_drain.take() {
                    hook();
                }
            }
            if goal_turn && !resume_turn {
                // The append is a new await before the request boundary, so
                // revalidate instead of trusting the pre-append gate: a
                // Cancel stops this turn before its request (the notice stays
                // as durable audit), a command channel that closed during the
                // append (the last frontend handle dropped) terminates the
                // session Closed with no provider request, queued work is
                // consumed by the outer loop, and a child registration or
                // fresh ingress that raced the append suspends it. A child
                // registration is not an operation command, so the later
                // operation waits do not observe it: the owned-set check
                // below is this turn's admission linearization point —
                // registrations before it suspend this fresh turn, later ones
                // only gate the NEXT automatic turn instead of revoking an
                // already-admitted request.
                if self.commands.is_closed() {
                    // Terminate through the ordinary Closed path: accepted
                    // queued prompts are still flushed durably by terminate.
                    self.terminate(SessionResult::Closed, Vec::new()).await;
                    return;
                }
                let steering = self.drain_ready_commands();
                if steering != Steering::None {
                    self.shared
                        .lock()
                        .unwrap()
                        .emit_presentation(AgentEvent::Display("turn cancelled".into()));
                    if self.release_after_preempt(steering).await {
                        return;
                    }
                    continue;
                }
                if self.has_work() {
                    // Queued work runs first; the driver keeps its precedence
                    // boundary for afterwards (a real prompt instead starts a
                    // User turn, whose natural end remounts the driver).
                    if !self.has_prompt_work() {
                        self.armed_trigger = Some(RunnerTrigger::Goal);
                    }
                    continue;
                }
                if self.goal_owned_background_outstanding() {
                    // A child registered before this check suspends the fresh
                    // turn; its durably committed completion remounts the
                    // driver. A later registration does not revoke this
                    // admission — it gates the next automatic turn.
                    continue;
                }
                self.agent.drain_background_ready();
                if self.agent.has_pending_model_ingress() {
                    // Fresh durable ingress must not be consumed by an
                    // automatic Goal call: its ordinary reaction goes first.
                    // An inbox completion is not ingress (it never enters the
                    // model context), so it cannot defer this call.
                    self.arm_background_turn();
                    continue;
                }
            }
            // True turn starts here (fresh/queued prompt, or the idle
            // background-completion follow-up turn from an empty prompt
            // batch): reset per-turn tool state (poll guard).
            // Model rounds, mid-tool-batch, and manual/auto compaction
            // never reset it.
            if !resume_turn {
                self.agent.start_turn();
                // A true turn starts the per-turn wait counters and the
                // once-per-turn notice latch over; the cross-call repeat/shape
                // chains deliberately do not reset here.
                self.poll_watch.start_turn();
            }
            // A valid answer is human-owned work required to complete the
            // already-committed tool call. It may make one (or more tool-
            // coupled) model rounds even when the Goal driver's cap stopped.
            // FIFO maintenance resumes that same work through Resume.
            let mut human_required_continuation =
                resume_turn && trigger == Some(RunnerTrigger::Resume);
            // A turns budget charges exactly ONE turn per fresh Goal turn:
            // the first actual provider request, latched here. Tool loops,
            // same-turn maintenance resumes, user/background turns, and a
            // last turn finishing naturally are never charged again.
            let mut goal_turn_counted = false;
            'turn: loop {
                // A capped TOKEN continuation may overshoot on the call that
                // spends its final tokens and must not issue another provider
                // call. A turns budget never cuts its last turn short: that
                // turn finishes naturally (tool loops included) and stops at
                // its natural end.
                if goal_turn
                    && !human_required_continuation
                    && self.goal_continuation_token_exhausted()
                {
                    self.stop_goal_continuation("token budget exhausted").await;
                    self.goal_continuation_usage_unavailable = false;
                    self.armed_trigger = None;
                    break 'turn;
                }
                if goal_turn
                    && !human_required_continuation
                    && self.goal_continuation_usage_unavailable
                {
                    break 'turn;
                }
                // Codex image-budget pre-request safe point: user images
                // from a newly committed prompt and tool images (including
                // video frames) from the last tool batch were added AFTER
                // the most recent provider input, so its reported usage does
                // not cover them. The NEXT provider request will carry them:
                // when their local patch estimate pushes the request over
                // the 80% threshold, compact here — after every sibling tool
                // result / durable ingress is committed and before the
                // request — instead of letting the provider reject it.
                let auto_compaction_allowed = !goal_turn
                    || human_required_continuation
                    || self.goal_continuation_allows_compaction();
                if auto_compaction_allowed && self.agent.take_image_auto_compact_request() {
                    self.shared
                        .lock()
                        .unwrap()
                        .emit_presentation(AgentEvent::Display(
                            "──── auto-compacting… ────".into(),
                        ));
                    match self
                        .compact_operation(
                            CompactionSource::Auto,
                            goal_turn && !human_required_continuation,
                        )
                        .await
                    {
                        OperationFlow::Done(steering, committed) => {
                            if steering != Steering::None {
                                self.shared
                                    .lock()
                                    .unwrap()
                                    .emit_presentation(AgentEvent::Display(
                                        "turn cancelled".into(),
                                    ));
                                if self.release_after_preempt(steering).await {
                                    return;
                                }
                                break 'turn;
                            }
                            // A failed charged auto-compaction ends this
                            // automatic Goal turn; ordinary turns commit the
                            // error and keep working.
                            if !committed && goal_turn && !human_required_continuation {
                                break 'turn;
                            }
                            // Completion, asynchronous-question answers and
                            // queued commands may arrive while the compaction
                            // was in flight; `Steering::None` only means no
                            // Cancel arrived. Reuse the requested-compaction
                            // safe point before the next provider call.
                            match self
                                .post_compaction_safe_point(goal_turn, human_required_continuation)
                                .await
                            {
                                PostCompactionFlow::Continue => {}
                                PostCompactionFlow::BreakTurn => break 'turn,
                                PostCompactionFlow::Return => return,
                            }
                            // The compaction may have spent the last charged
                            // tokens or lost usage, which stops the automatic
                            // driver before the next provider call.
                            if goal_turn && !human_required_continuation {
                                if self.goal_continuation_token_exhausted() {
                                    self.stop_goal_continuation("token budget exhausted").await;
                                    break 'turn;
                                }
                                if self.goal_continuation_usage_unavailable {
                                    break 'turn;
                                }
                            }
                        }
                        OperationFlow::Released(steering) => {
                            if self.release_after_preempt(steering).await {
                                return;
                            }
                            break 'turn;
                        }
                        OperationFlow::Finished => return,
                    }
                }
                // This is the regular-request linearization point. It runs
                // AFTER the pre-request image compaction: that await may
                // commit asynchronous answers/completions, queue FIFO work,
                // or end the turn, so consuming request-boundary state before
                // it would count an abandoned attempt or leave a reaction
                // armed after the request already carried it. A prompt
                // coalesces fresh ingress; Background is its empty request.
                // A resumed accepted answer is ordinary human-required work,
                // not a Goal call, and consumes ingress already committed
                // before it. That preserves answer priority without issuing a
                // second empty Background request afterward.
                // A provider request consumes every notice already in
                // history (an abandoned attempt's, or one already seen by an
                // ordinary turn): the next fresh automatic turn announces
                // itself again.
                self.goal_notice_unconsumed = false;
                // The one batched delivery, and ONLY on the first provider
                // request of the delivery turn: every completion this session
                // has shown becomes ONE durable Notice — summary + read
                // pointers — committed before this request so it is projected
                // exactly once. The completion entries themselves stay
                // panel/archive only. `background_batch_reported` latches the
                // turn so a completion arriving while its tools run can never
                // be folded into a later round of the same turn, and a user
                // turn never reaches here at all.
                if delivery_turn && !background_batch_reported {
                    if self.pending_background_delivery
                        && let Some(text) = self.agent.background_batch_notice()
                    {
                        if let Err(error) = self.commit(SessionEntry::Notice { text }).await {
                            self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                                .await;
                            return;
                        }
                        self.agent.mark_background_reported();
                        self.pending_background_delivery = false;
                    }
                    background_batch_reported = true;
                }
                let reaction_request = self.pending_regular_reaction && !goal_turn;
                // The request boundary, rather than a successful provider
                // response, consumes the already-durable ingress: this call's
                // context includes it even if the provider fails or is later
                // released. Entries that arrive while it is in flight are
                // committed afterward and arm the flag again.
                if reaction_request {
                    self.pending_regular_reaction = false;
                }
                // The first actual provider request of a NEW Goal turn is the
                // only point that consumes a turns-budget unit. This runs
                // after every admission/steering check and immediately before
                // the request: an abandoned attempt does not count.
                if goal_turn && !resume_turn && !human_required_continuation && !goal_turn_counted {
                    goal_turn_counted = true;
                    if self.goal_continuation_armed
                        && self.goal_continuation_unit
                            == Some(crate::agent::GoalContinuationUnit::Turns)
                    {
                        if let Some(remaining) = &mut self.goal_continuation_remaining {
                            *remaining = remaining.saturating_sub(1);
                        }
                        self.publish_goal_continuation();
                    }
                }
                self.prepare_web_attach();
                // Tool schemas follow the CURRENT model for every provider
                // request, so a runtime SwitchModel (including one applied
                // mid-turn, while a tool or the previous round was in
                // flight) changes the exposed tools on the very next round.
                let specs = self.agent.tool_specs();
                // One round per provider request: the index a notice cites.
                let poll_round = self.poll_watch.begin_round();
                let waited =
                    await_round(&mut self.agent, &specs, &mut self.commands, &self.shared).await;
                let round = match waited.outcome {
                    WaitOutcome::Completed(Ok(round)) => round,
                    WaitOutcome::Completed(Err(error)) => {
                        self.stop_goal_continuation("model call failed").await;
                        self.goal_continuation_usage_unavailable = false;
                        self.armed_trigger = None;
                        self.turn_just_ended = false;
                        if self.policy == IdlePolicy::FinishWhenIdle {
                            // 子代理 / 一次性 CLI：无人能继续对话，保持终结失败语义
                            // （delegate.rs 依赖 Finished(Failed) 把失败传回主 agent）。
                            self.terminate(
                                SessionResult::Failed(format!("{error:#}")),
                                waited.pending,
                            )
                            .await;
                            return;
                        }
                        self.intake_after_operation(waited.pending); // 保留排队命令
                        self.commit_error(format!("model call failed: {error:#}"))
                            .await;
                        self.publish_web_attaches();
                        break 'turn; // 外层循环自然回 Idle
                    }
                    WaitOutcome::Released => {
                        self.invalidate_trigger_for_cancel().await;
                        // The in-flight model future was dropped (preempted):
                        // its output is never committed. Queued prompts are
                        // consumed by the outer loop; with none queued the
                        // policy decides right here. (The Cancel itself was
                        // consumed by wait_for_operation, so the release is
                        // known: classify from what is now queued.)
                        self.intake_after_cancel(waited.pending);
                        let steering = self.release_steering();
                        self.shared
                            .lock()
                            .unwrap()
                            .emit_presentation(AgentEvent::Display("turn cancelled".into()));
                        if self.release_after_preempt(steering).await {
                            return;
                        }
                        break 'turn;
                    }
                    WaitOutcome::Closed => {
                        self.terminate(SessionResult::Closed, waited.pending).await;
                        return;
                    }
                };
                let assistant = round.assistant;
                let usage = round.usage;
                let streamed = round.produced_content_delta;
                if goal_turn
                    && !human_required_continuation
                    && self.goal_continuation_armed
                    && self.goal_continuation_unit
                        == Some(crate::agent::GoalContinuationUnit::Tokens)
                {
                    match usage.as_ref() {
                        Some(usage) => {
                            let exhausted = self.charge_goal_continuation_tokens(usage);
                            self.publish_goal_continuation();
                            if exhausted {
                                self.emit_goal_cap_exhausted();
                            }
                        }
                        None if self.goal_continuation_remaining.is_some() => {
                            self.goal_continuation_usage_unavailable = true;
                            self.stop_goal_continuation("model usage unavailable").await;
                            self.armed_trigger = None;
                            self.shared
                                .lock()
                                .unwrap()
                                .emit_presentation(AgentEvent::Display(
                                    "goal continuation stopped: model usage unavailable".into(),
                                ));
                        }
                        None => {}
                    }
                }
                if let Some(usage) = usage.as_ref() {
                    self.observe_context_usage(usage);
                }
                let calls = assistant.tool_calls.clone();
                let content = assistant.content.clone();
                // Detector E needs this round's reasoning; captured before the
                // assistant entry is committed (the message moves into it).
                let reasoning = assistant.reasoning.clone();
                if calls.is_empty() {
                    self.last_answer = content.clone();
                }
                let committed_seq = match self.commit(Message::Assistant(assistant).into()).await {
                    Ok(seq) => seq,
                    Err(error) => {
                        self.terminate(SessionResult::Failed(format!("{error:#}")), waited.pending)
                            .await;
                        return;
                    }
                };
                // 正常轮用量落盘（kind="regular"）；持久化失败只告警，不影响会话。
                // seq = the assistant entry's ACTUAL session_entries.seq.
                if usage.is_some() {
                    self.shared.lock().unwrap().usage_pre_compaction = false;
                }
                self.agent.apply_usage(usage.clone(), true);
                if let Some(usage) = usage
                    && let Err(error) = self
                        .store
                        .append_usage(
                            &self.root,
                            &self.session,
                            &self.agent.model_name(),
                            "regular",
                            committed_seq,
                            &usage,
                        )
                        .await
                {
                    tracing::warn!("e-agent: cannot record usage: {error:#}");
                }
                if !streamed && let Some(text) = content.clone().filter(|text| !text.is_empty()) {
                    self.shared
                        .lock()
                        .unwrap()
                        .emit_durable(AgentEvent::AssistantText(text));
                }
                // Publish this committed assistant message's tool calls BEFORE
                // any auto-compaction projection. History renders `tool_calls`
                // as part of the assistant entry, so its cards belong on the
                // pre-compaction side of the boundary; publishing them later
                // (during execution, i.e. after the compaction) put the live
                // cards after the divider. Projection only — no execution is
                // reordered and the ToolResult pairing contract is unchanged.
                if !calls.is_empty() {
                    let mut shared = self.shared.lock().unwrap();
                    for call in &calls {
                        shared.emit_durable(AgentEvent::ToolCall {
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                            call_id: Some(call.id.clone()),
                        });
                    }
                }
                let steering = self.intake_after_operation(waited.pending);
                self.publish_web_attaches();
                if steering != Steering::None && calls.is_empty() {
                    // Stale release: the round completed naturally (final
                    // answer, no tool calls) and its output is committed —
                    // the committed result wins over the racing cancel
                    // (contract: completed output is never lost). Ignore the
                    // release; the outer loop finalizes normally.
                } else if steering != Steering::None {
                    // The round was committed but the turn still had work
                    // (tool calls / more rounds): the release stops it here.
                    // Queued prompts (if any) are consumed by the outer loop.
                    self.shared
                        .lock()
                        .unwrap()
                        .emit_presentation(AgentEvent::Display("turn cancelled".into()));
                    if self.release_after_preempt(steering).await {
                        return;
                    }
                    break 'turn;
                }
                let mut auto_compacted = false;
                // A failed charged auto-compaction still lets this assistant's
                // complete tool batch commit, but no later automatic or
                // requested compaction may issue another provider call.
                let mut charged_compaction_failed = false;
                let auto_compaction_allowed = !goal_turn
                    || human_required_continuation
                    || self.goal_continuation_allows_compaction();
                if auto_compaction_allowed && self.agent.take_auto_compact_request() {
                    self.shared
                        .lock()
                        .unwrap()
                        .emit_presentation(AgentEvent::Display(
                            "──── auto-compacting… ────".into(),
                        ));
                    match self
                        .compact_operation(
                            CompactionSource::Auto,
                            goal_turn && !human_required_continuation,
                        )
                        .await
                    {
                        OperationFlow::Done(steering, committed) => {
                            auto_compacted = committed;
                            charged_compaction_failed =
                                !committed && goal_turn && !human_required_continuation;
                            if steering != Steering::None {
                                // The compaction completed (its projection was
                                // committed), but the release still stops the
                                // turn here; queued prompts (if any) are
                                // consumed by the outer loop.
                                self.shared
                                    .lock()
                                    .unwrap()
                                    .emit_presentation(AgentEvent::Display(
                                        "turn cancelled".into(),
                                    ));
                                if self.release_after_preempt(steering).await {
                                    return;
                                }
                                break 'turn;
                            }
                        }
                        OperationFlow::Released(steering) => {
                            if self.release_after_preempt(steering).await {
                                return;
                            }
                            break 'turn;
                        }
                        OperationFlow::Finished => return,
                    }
                }
                if calls.is_empty() {
                    // Natural turn end is the only point at which the
                    // armed driver may mount its next Goal turn. This applies
                    // equally after a background follow-up.
                    if steering == Steering::None {
                        self.turn_just_ended = self.goal_continuation_armed;
                    }
                    break 'turn;
                }
                // Poll guard: the terminating unchanged-snapshot
                // get_background_tasks poll (3rd for subagents, 5th for the
                // main agent) returns an internal sentinel.
                // The sentinel never enters history/UI — the committed
                // content is the model-facing POLL_ERROR — and the local
                // latch only fires AFTER the full sibling batch (every call
                // before and after the poll keeps a real ToolResult, so
                // repair_tool_pairs never has to patch a hole) and the
                // commit_backgrounds safe point.
                let mut poll_terminate = false;
                let mut requested_compaction = false;
                // The wait detectors' armed notice for THIS sibling batch. A
                // message with no tool calls ends the turn (checked above), so
                // only rounds that keep working reach here: detector E's
                // wait-talk has something to advise on.
                let mut poll_notice = self.poll_watch.reasoning(reasoning.as_deref());
                // The call a notice cites, when a tool call armed it (detector
                // E cites its round only). Never the result: the notice names
                // the event, it does not paste an excerpt of tool output.
                let mut poll_cite: Option<(String, String)> = None;
                // One do-not-wait reminder per sibling batch, however many
                // calls started background work (coalesced below).
                let mut background_started = false;
                for call in calls {
                    // The ToolCall projection was already published with the
                    // assistant commit above (before any compaction), so this
                    // loop only executes. Publishing again here would duplicate
                    // the card in every live view.
                    // Root-only marker: pause this same model/tool turn for the
                    // Web answer.
                    if call.name == "request_user_input" {
                        // Only the root session has a frontend that can answer
                        // (the Web/TUI WaitingInput prompt). A delegate, btw or
                        // fork session has none: suspending there would park the
                        // turn forever, so the call fails back to the model as a
                        // normal tool error and the loop continues.
                        if !self.shared.lock().unwrap().user_input_allowed {
                            let result = Err(USER_INPUT_UNAVAILABLE.to_owned());
                            match self
                                .finish_intercepted_tool(
                                    &call,
                                    result,
                                    &mut poll_notice,
                                    &mut poll_cite,
                                )
                                .await
                            {
                                Ok(Steering::None) => {}
                                Ok(steering) => {
                                    if self.release_after_preempt(steering).await {
                                        return;
                                    }
                                    break 'turn;
                                }
                                Err(error) => {
                                    self.terminate(
                                        SessionResult::Failed(format!("{error:#}")),
                                        Vec::new(),
                                    )
                                    .await;
                                    return;
                                }
                            }
                            continue;
                        }
                        let parsed = match crate::tools::parse_questions(&call.arguments) {
                            Ok(parsed) => parsed,
                            Err(error) => {
                                let entry = Message::Tool {
                                    call_id: call.id.clone(),
                                    name: call.name.clone(),
                                    content: error.clone(),
                                    images: Vec::new(),
                                    audios: Vec::new(),
                                    is_error: true,
                                    synthetic: false,
                                }
                                .into();
                                if let Err(error) = self.commit(entry).await {
                                    self.terminate(
                                        SessionResult::Failed(format!("{error:#}")),
                                        Vec::new(),
                                    )
                                    .await;
                                    return;
                                }
                                let failed = Err(error.clone());
                                self.score_tool_result(
                                    &call,
                                    &failed,
                                    &error,
                                    &mut poll_notice,
                                    &mut poll_cite,
                                );
                                self.shared
                                    .lock()
                                    .unwrap()
                                    .emit_durable(AgentEvent::ToolResult {
                                        is_error: true,
                                        content: error,
                                        images: Vec::new(),
                                        audios: Vec::new(),
                                        call_id: Some(call.id.clone()),
                                    });
                                continue;
                            }
                        };
                        let questions = parsed.questions;
                        let request = UserInputRequest {
                            call_id: call.id.clone(),
                            questions: questions.clone(),
                        };
                        if parsed.is_async {
                            // Async: register the process-local question and
                            // finish the call with a receipt. No WaitingInput,
                            // no suspension — the answer arrives later as a
                            // user-shaped Notice, and this turn keeps going.
                            self.register_pending_question(request);
                            let receipt = format!(
                                "question {} asked; you may continue. The answer will arrive \
                                 later as a user message with the original question.",
                                call.id
                            );
                            match self
                                .finish_intercepted_tool(
                                    &call,
                                    Ok(ToolOutput::text(receipt)),
                                    &mut poll_notice,
                                    &mut poll_cite,
                                )
                                .await
                            {
                                Ok(Steering::None) => {}
                                Ok(steering) => {
                                    if self.release_after_preempt(steering).await {
                                        return;
                                    }
                                    break 'turn;
                                }
                                Err(error) => {
                                    self.terminate(
                                        SessionResult::Failed(format!("{error:#}")),
                                        Vec::new(),
                                    )
                                    .await;
                                    return;
                                }
                            }
                            continue;
                        }
                        self.begin_waiting_input(request);
                        let waited = self.await_input_answer(&call).await;
                        match waited.outcome {
                            WaitOutcome::Completed(Ok(answers)) => {
                                // One result for the whole call: every question
                                // with its answer, in the asking order. A
                                // question left unanswered (a frontend that
                                // bypassed `submit_answers`) reaches the model
                                // as an error instead of vanishing.
                                let answered =
                                    answers_content(&questions, &answers).map(ToolOutput::text);
                                let is_error = answered.is_err();
                                let content = match &answered {
                                    Ok(output) => output.content.clone(),
                                    Err(error) => error.clone(),
                                };
                                let entry = Message::Tool {
                                    call_id: call.id.clone(),
                                    name: call.name.clone(),
                                    content: content.clone(),
                                    images: Vec::new(),
                                    audios: Vec::new(),
                                    is_error,
                                    synthetic: false,
                                }
                                .into();
                                if let Err(error) = self.commit(entry).await {
                                    self.terminate(
                                        SessionResult::Failed(format!("{error:#}")),
                                        waited.pending,
                                    )
                                    .await;
                                    return;
                                }
                                self.clear_waiting_input(SessionStatus::Busy);
                                if !is_error {
                                    human_required_continuation = true;
                                }
                                self.score_tool_result(
                                    &call,
                                    &answered,
                                    &content,
                                    &mut poll_notice,
                                    &mut poll_cite,
                                );
                                self.shared
                                    .lock()
                                    .unwrap()
                                    .emit_durable(AgentEvent::ToolResult {
                                        is_error,
                                        content,
                                        images: Vec::new(),
                                        audios: Vec::new(),
                                        call_id: Some(call.id.clone()),
                                    });
                                let steering = self.intake_after_operation(waited.pending);
                                if steering != Steering::None {
                                    break 'turn;
                                }
                                continue;
                            }
                            WaitOutcome::Released => {
                                self.clear_waiting_input(SessionStatus::Idle);
                                self.invalidate_trigger_for_cancel().await;
                                self.intake_after_cancel(waited.pending);
                                self.shared
                                    .lock()
                                    .unwrap()
                                    .emit_presentation(AgentEvent::Display(
                                        "turn cancelled".into(),
                                    ));
                                break 'turn;
                            }
                            WaitOutcome::Closed => {
                                self.clear_waiting_input(SessionStatus::Idle);
                                self.terminate(SessionResult::Closed, waited.pending).await;
                                return;
                            }
                            WaitOutcome::Completed(Err(error)) => {
                                self.clear_waiting_input(SessionStatus::Busy);
                                self.shared
                                    .lock()
                                    .unwrap()
                                    .emit_presentation(AgentEvent::Error(error));
                                break 'turn;
                            }
                        }
                    }
                    if call.name == "get_context_usage" {
                        let result = self.execute_context_usage(&call);
                        match self
                            .finish_intercepted_tool(
                                &call,
                                result,
                                &mut poll_notice,
                                &mut poll_cite,
                            )
                            .await
                        {
                            Ok(Steering::None) => {}
                            Ok(steering) => {
                                if self.release_after_preempt(steering).await {
                                    return;
                                }
                                break 'turn;
                            }
                            Err(error) => {
                                self.terminate(
                                    SessionResult::Failed(format!("{error:#}")),
                                    Vec::new(),
                                )
                                .await;
                                return;
                            }
                        }
                        continue;
                    }
                    if call.name == "request_compaction" {
                        let request_compaction_allowed = !charged_compaction_failed
                            && (!goal_turn
                                || human_required_continuation
                                || self.goal_continuation_allows_compaction());
                        let result = self
                            .execute_request_compaction(
                                &call,
                                auto_compacted,
                                !request_compaction_allowed,
                            )
                            .await;
                        if result.is_ok() && request_compaction_allowed {
                            requested_compaction = true;
                        }
                        match self
                            .finish_intercepted_tool(
                                &call,
                                result,
                                &mut poll_notice,
                                &mut poll_cite,
                            )
                            .await
                        {
                            Ok(Steering::None) => {}
                            Ok(steering) => {
                                if self.release_after_preempt(steering).await {
                                    return;
                                }
                                break 'turn;
                            }
                            Err(error) => {
                                self.terminate(
                                    SessionResult::Failed(format!("{error:#}")),
                                    Vec::new(),
                                )
                                .await;
                                return;
                            }
                        }
                        continue;
                    }
                    // Goal tools are intercepted by the runner: they need
                    // the session's goal state + durable commit, which a
                    // plain tool cannot reach. They never create goals.
                    if call.name == "get_goal" || call.name == "update_goal" {
                        let result = self.execute_goal_tool(&call).await;
                        match self
                            .finish_intercepted_tool(
                                &call,
                                result,
                                &mut poll_notice,
                                &mut poll_cite,
                            )
                            .await
                        {
                            Ok(Steering::None) => {}
                            Ok(steering) => {
                                if self.release_after_preempt(steering).await {
                                    return;
                                }
                                break 'turn;
                            }
                            Err(error) => {
                                self.terminate(
                                    SessionResult::Failed(format!("{error:#}")),
                                    Vec::new(),
                                )
                                .await;
                                return;
                            }
                        }
                        continue;
                    }
                    self.prepare_web_attach();
                    let waited = if matches!(
                        call.name.as_str(),
                        "history" | "read_output" | "link_ref" | "unlink_ref" | "list_refs"
                    ) {
                        #[cfg(test)]
                        if let Some(hook) = self.before_read_only_tool.take() {
                            hook();
                        }
                        // These runner-bound tools still use the normal
                        // operation wait so attach/cancel remain live.
                        // Own the binding in the future to avoid borrowing the
                        // runner while its command receiver is mutably borrowed.
                        let store = self.store.clone();
                        let root = self.root.clone();
                        let link_workspace = self.link_workspace.clone();
                        let ref_abbr = self.ref_abbr.snapshot();
                        let session = self.session.clone();
                        // These tools are intercepted BY NAME, so the name
                        // alone would let a provider dispatch one this session
                        // never registered — a read-only session has no
                        // `link_ref` schema, but a call naming it must not
                        // mutate anything either. The registry is the same
                        // authority `execute_on` uses for every other tool.
                        let registered = self.agent.tool_names();
                        let call = &call;
                        let mut operation = Box::pin(async move {
                            if !registered.iter().any(|name| name == &call.name) {
                                return Err(format!("unknown tool: {}", call.name));
                            }
                            let arguments: serde_json::Value =
                                serde_json::from_str(&call.arguments)
                                    .map_err(|error| format!("invalid JSON arguments: {error}"))?;
                            let text = match call.name.as_str() {
                                "history" => {
                                    crate::tools::history::execute(
                                        &store, &root, &session, &arguments,
                                    )
                                    .await?
                                }
                                "link_ref" | "unlink_ref" | "list_refs" => {
                                    crate::tools::link_ref::execute(
                                        &call.name,
                                        &store,
                                        &root,
                                        Some(&link_workspace),
                                        &session,
                                        &arguments,
                                        &ref_abbr,
                                    )
                                    .await?
                                }
                                _ => {
                                    let (reference, offset, limit) =
                                        crate::tools::output::parse_arguments(&arguments)?;
                                    crate::tools::output::execute(
                                        &store, &root, &session, &reference, offset, limit,
                                    )
                                    .await?
                                }
                            };
                            Ok::<ToolOutput, String>(ToolOutput::text(text))
                        });
                        wait_for_operation(&mut operation, &mut self.commands, &self.shared).await
                    } else {
                        await_tool(&mut self.agent, &call, &mut self.commands, &self.shared).await
                    };
                    let result = match waited.outcome {
                        WaitOutcome::Completed(result) => result,
                        WaitOutcome::Released => {
                            self.invalidate_trigger_for_cancel().await;
                            // The in-flight tool future was dropped; the
                            // interrupted tool call is never committed (the
                            // next provider context synthesizes an error
                            // result via repair_tool_pairs). The release is
                            // known (the Cancel was consumed by
                            // wait_for_operation); classify from what is now
                            // queued.
                            self.intake_after_cancel(waited.pending);
                            let steering = self.release_steering();
                            self.shared
                                .lock()
                                .unwrap()
                                .emit_presentation(AgentEvent::Display("turn cancelled".into()));
                            if self.release_after_preempt(steering).await {
                                return;
                            }
                            break 'turn;
                        }
                        WaitOutcome::Closed => {
                            self.terminate(SessionResult::Closed, waited.pending).await;
                            return;
                        }
                    };
                    // A model switch queued while the tool ran is applied
                    // BEFORE the result is committed; the switch takes
                    // effect from the next model call on (history keeps
                    // tool images unconditionally, so the commit itself does
                    // not depend on the model — the request copy is stripped
                    // for non-vision models at send time).
                    let pending = self.apply_pending_model_switches(waited.pending);
                    if call.name == "get_background_tasks" && is_poll_guard_terminate(&result) {
                        poll_terminate = true;
                    }
                    if let Ok(output) = &result {
                        background_started |= output.background_started;
                    }
                    // One canonical image-bearing Tool entry: the text
                    // summary plus the structured image references ride on
                    // the Tool message itself (no marker parsing, no
                    // synthetic User). Non-vision models never see the
                    // images: the request copy is stripped at send time
                    // (strip_images), while history keeps them so a later
                    // vision model regains them. The poll-guard sentinel is
                    // mapped to the model-facing POLL_ERROR text here so it
                    // never enters the durable entry or the UI.
                    let (tool_text, images, audios) = match &result {
                        Ok(output) => (
                            output.content.clone(),
                            output.images.clone(),
                            output.audios.clone(),
                        ),
                        Err(error) => {
                            (tool_error_content(error).to_owned(), Vec::new(), Vec::new())
                        }
                    };
                    let is_error = result.is_err();
                    let entry = Message::Tool {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        content: tool_text.clone(),
                        images: images.clone(),
                        audios: audios.clone(),
                        is_error,
                        synthetic: false,
                    }
                    .into();
                    if let Err(error) = self.commit(entry).await {
                        self.terminate(SessionResult::Failed(format!("{error:#}")), pending)
                            .await;
                        return;
                    }
                    if let Err(error) = self.agent.after_tool_entry(&call, &result).await {
                        self.terminate(SessionResult::Failed(error), pending).await;
                        return;
                    }
                    // Every committed real result is scored exactly once,
                    // through the same entry as intercepted/guard results:
                    // decay + observe, or decay + a None window slot for a
                    // successful side effect / guard answer.
                    self.score_tool_result(
                        &call,
                        &result,
                        &tool_text,
                        &mut poll_notice,
                        &mut poll_cite,
                    );
                    self.sync_background_projection().await;
                    self.shared
                        .lock()
                        .unwrap()
                        .emit_durable(AgentEvent::ToolResult {
                            is_error,
                            content: tool_text,
                            images,
                            audios,
                            call_id: Some(call.id.clone()),
                        });
                    // A release that raced the tool's own completion: the
                    // tool result was committed above (contract: completed
                    // output is never lost), but the release stops the turn
                    // here — the committed result stays in history.
                    let steering = self.intake_after_operation(pending);
                    self.publish_web_attaches();
                    if steering != Steering::None {
                        self.shared
                            .lock()
                            .unwrap()
                            .emit_presentation(AgentEvent::Display("turn cancelled".into()));
                        if self.release_after_preempt(steering).await {
                            return;
                        }
                        break 'turn;
                    }
                }
                // The batch started background work: the do-not-wait
                // guidance is durable NOW, as one user-shaped Notice per
                // batch, so the NEXT provider request carries it right after
                // the real tool results. This is ingress for the turn that is
                // already running — it arms no trigger, forces no turn end,
                // and never duplicates the background-completion channel.
                if background_started
                    && let Err(error) = self
                        .commit(SessionEntry::Notice {
                            text: BACKGROUND_REMINDER.to_owned(),
                        })
                        .await
                {
                    self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                        .await;
                    return;
                }
                // A detector armed ONE advisory for this turn: durable now, so
                // the NEXT provider request of this same turn carries it right
                // after the real tool results. It is a session event on the one
                // fanout path (`commit` -> `emit_durable`), never a side
                // channel, never a tool error, never a turn end. When the
                // shipped poll guard terminated this turn it already answered
                // the repetition, so the detector stays silent.
                if let Some(notice) = poll_notice
                    && !poll_terminate
                {
                    let text = match &poll_cite {
                        Some((tool, arguments)) => {
                            notice.cited_text(poll_round, Some((tool, arguments)))
                        }
                        // Detector E observed the round's reasoning: cite the
                        // round, never a tool result.
                        None => notice.cited_text(poll_round, None),
                    };
                    if let Err(error) = self.commit(SessionEntry::Notice { text }).await {
                        self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                            .await;
                        return;
                    }
                }
                // The assistant's full tool-result batch is durably
                // committed: drain + durably commit any background
                // completions that arrived while this batch executed (or
                // during the provider stream that produced it), so the next
                // provider call within this same turn sees them immediately
                // instead of only after the turn ends. This is the safe
                // point — never between the assistant's tool_calls and a
                // real Tool result of the batch. Pending commands (if any)
                // are unaffected: `commit_backgrounds` only drains the
                // agent's background channel.
                match self.commit_backgrounds().await {
                    Ok(true) => {}
                    Ok(false) => {}
                    Err(error) => {
                        self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                            .await;
                        return;
                    }
                }
                // An answer that arrived while this batch was in flight is
                // committed here too, so the NEXT provider call of this same
                // turn already sees it in context.
                if let Err(error) = self.commit_answers().await {
                    self.terminate(SessionResult::Failed(format!("{error:#}")), Vec::new())
                        .await;
                    return;
                }
                // This full sibling-batch safe point is also the last
                // chance for steering before another automatic Goal call.
                // Defer queued Prompt/Goal/Compact work to the outer FIFO
                // loop only after every real sibling result was committed.
                let steering = self.drain_ready_commands();
                self.publish_web_attaches();
                if steering != Steering::None {
                    self.shared
                        .lock()
                        .unwrap()
                        .emit_presentation(AgentEvent::Display("turn cancelled".into()));
                    if self.release_after_preempt(steering).await {
                        return;
                    }
                    break 'turn;
                }
                // An inactive goal must disarm before FIFO maintenance
                // can hand the turn off. A valid answer may still resume its
                // own tool turn; ordinary Goal work stops after this batch.
                let goal_inactive = !matches!(
                    self.agent.goal().as_ref().map(|goal| goal.status),
                    Some(GoalStatus::Active)
                );
                if goal_inactive && self.goal_continuation_armed {
                    self.stop_goal_continuation("goal is not active").await;
                    self.goal_continuation_usage_unavailable = false;
                    self.turn_just_ended = false;
                    if !human_required_continuation {
                        self.armed_trigger = None;
                        self.maintenance_resume = false;
                    }
                }
                if self.has_work() {
                    // A request_compaction accepted in this sibling batch is
                    // preserved only for direct agent-message handoff. Human
                    // prompts and goal maintenance retain their established
                    // superseding behavior.
                    let message_handoff = self
                        .pending
                        .iter()
                        .any(|command| matches!(command, PendingCommand::AgentMessage { .. }));
                    let human_or_goal_handoff = self.pending.iter().any(|command| {
                        matches!(
                            command,
                            PendingCommand::Prompt { .. } | PendingCommand::Goal(_)
                        )
                    });
                    if requested_compaction
                        && !auto_compacted
                        && message_handoff
                        && !human_or_goal_handoff
                        && !self
                            .pending
                            .iter()
                            .any(|command| matches!(command, PendingCommand::Compact))
                    {
                        self.pending.push_front(PendingCommand::Compact);
                    } else if requested_compaction
                        && !auto_compacted
                        && self.pending.iter().any(|command| {
                            matches!(
                                command,
                                PendingCommand::Prompt { .. } | PendingCommand::Goal(_)
                            )
                        })
                    {
                        self.shared
                            .lock()
                            .unwrap()
                            .emit_presentation(AgentEvent::Display(
                                "compaction request superseded by queued human work".into(),
                            ));
                    }
                    // A queued compact is maintenance inside this existing
                    // turn, not its conclusion. Reopen a blank ordinary or
                    // Goal turn after the FIFO compaction completes.
                    self.defer_turn_for_queued_work(
                        goal_turn,
                        human_required_continuation,
                        auto_compacted,
                    )
                    .await;
                    break 'turn;
                }
                // A goal update in this sibling batch can make the driver
                // ineligible. Stop only after every sibling result and any
                // background completion have been committed.
                if (goal_turn && goal_inactive || charged_compaction_failed)
                    && !human_required_continuation
                {
                    break 'turn;
                }
                // Poll-guard termination: the full sibling batch is durably
                // committed and the safe point ran — only now emit the
                // termination Display and end the current turn. The next
                // turn (fresh/queued prompt, idle background-completion
                // follow-up) starts with the guard reset and can continue
                // normally.
                if poll_terminate {
                    self.turn_just_ended = self.goal_continuation_armed;
                    self.shared
                        .lock()
                        .unwrap()
                        .emit_presentation(AgentEvent::Display(
                            POLL_GUARD_TERMINATION_NOTICE.into(),
                        ));
                    break 'turn;
                }
                // A Goal driver cannot consume fresh ingress. Preserve a
                // model-requested compaction first (it is already accepted
                // for this batch), then hand off to the regular reaction.
                if self.pending_regular_reaction
                    && goal_turn
                    && !human_required_continuation
                    && (!requested_compaction || auto_compacted)
                {
                    self.arm_background_turn();
                    break 'turn;
                }
                if requested_compaction && !auto_compacted {
                    match self
                        .compact_operation(
                            CompactionSource::Requested,
                            goal_turn && !human_required_continuation,
                        )
                        .await
                    {
                        OperationFlow::Done(steering, committed) => {
                            if steering != Steering::None {
                                if self.release_after_preempt(steering).await {
                                    return;
                                }
                                break 'turn;
                            }
                            // A charged Goal compaction error disarms the
                            // automatic driver and ends this automatic turn.
                            // Human-answer work remains exempt above.
                            if !committed && goal_turn && !human_required_continuation {
                                break 'turn;
                            }
                            // Completion and asynchronous-question answers may
                            // arrive while compaction was in flight; commit
                            // both before the next provider call. The manual
                            // requested-compaction path goes straight back to
                            // await_round, so this is its only safe point
                            // between the compaction and that request.
                            match self
                                .post_compaction_safe_point(goal_turn, human_required_continuation)
                                .await
                            {
                                PostCompactionFlow::Continue => {}
                                PostCompactionFlow::BreakTurn => break 'turn,
                                PostCompactionFlow::Return => return,
                            }
                        }
                        OperationFlow::Released(steering) => {
                            if self.release_after_preempt(steering).await {
                                return;
                            }
                            break 'turn;
                        }
                        OperationFlow::Finished => return,
                    }
                }
            }
        }
    }
}
fn entry_event(entry: &SessionEntry) -> Option<AgentEvent> {
    match entry {
        SessionEntry::Message {
            message: Message::System { .. },
        } => None,
        SessionEntry::Message {
            message:
                Message::User {
                    content,
                    images,
                    audios,
                    videos,
                },
        } => Some(AgentEvent::UserPrompt {
            text: content.clone(),
            images: images.clone(),
            audios: audios.clone(),
            videos: videos.clone(),
        }),
        SessionEntry::Message {
            message: Message::Assistant(message),
        } => message.content.clone().map(AgentEvent::AssistantText),
        SessionEntry::Message {
            message:
                Message::Tool {
                    call_id,
                    content,
                    images,
                    audios,
                    is_error,
                    ..
                },
        } => Some(AgentEvent::ToolResult {
            is_error: *is_error,
            content: content.clone(),
            images: images.clone(),
            audios: audios.clone(),
            call_id: Some(call_id.clone()),
        }),
        SessionEntry::Compaction { summary, .. } => {
            Some(AgentEvent::Display(format!("compacted: {summary}")))
        }
        SessionEntry::Notice { text } => Some(AgentEvent::Notice(text.clone())),
        SessionEntry::BackgroundCompletion {
            archived_only,
            id,
            output,
            label,
            started_at_ms,
            duration_ms,
            exit_code,
            signal,
            status,
            kind,
            cancellation_source,
        } => Some(AgentEvent::BackgroundCompletionNotice {
            archived_only: *archived_only,
            id: *id,
            output: output.clone(),
            label: label.clone(),
            started_at_ms: *started_at_ms,
            duration_ms: *duration_ms,
            exit_code: *exit_code,
            signal: signal.clone(),
            status: status.clone(),
            kind: kind.clone(),
            cancellation_source: *cancellation_source,
        }),
        SessionEntry::ForkedFrom { .. } => {
            Some(AgentEvent::Display(entry.forked_from_text().expect(
                "a ForkedFrom entry always projects a provenance line",
            )))
        }
        // Harness errors are durable and replay as Error events, so a
        // resumed or late-attached view sees the audit trail.
        SessionEntry::Error { text } => Some(AgentEvent::Error(text.clone())),
        SessionEntry::GoalUpdated { goal } => Some(AgentEvent::GoalUpdated { goal: goal.clone() }),
        // The persisted continuation fact seeds its own effective (post-
        // restart) projection in Shared; replaying the raw row would show a
        // stale `armed` after a restart.
        SessionEntry::GoalContinuation { .. } => None,
    }
}

#[cfg(test)]
#[path = "runner_tests.rs"]
mod tests;
