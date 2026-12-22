use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

use crate::model::ImageRejection;
use crate::output_receipt::{FieldId, bound_field};
use crate::poll_score;
use crate::session_store::EntryLocation;

/// Content of the synthetic error result inserted for every tool call left
/// unanswered by an interrupted turn (cancel, provider error, crash). Also
/// the legacy marker: sessions written before the `synthetic` flag existed
/// (commit 92159c7) recognized these placeholders by this literal text.
const INTERRUPTED: &str = "[turn interrupted before a tool result was produced]";

/// Model-facing content of a poll-guard error: a consecutive
/// `get_background_tasks` call with an unchanged running-task snapshot
/// within one turn, at or above the configured reminder threshold but below
/// the termination threshold (the 2nd for subagents, the 3rd and 4th for
/// the main agent).
pub(crate) const POLL_GUARD_ERROR: &str = "poll guard: get_background_tasks was already called with this exact task list this turn; end the turn and wait for the automatic [background task N completed] injection instead of polling again";

/// Legacy internal termination sentinel retained for recognizing results
/// from older in-process callers. New poll-guard results carry their complete
/// human-readable snapshot and warning instead.
pub(crate) const POLL_GUARD_SENTINEL: &str = "\u{0}poll-guard-terminate";

/// Termination notice emitted after the full tool batch (and, in the runner
/// path, the `commit_backgrounds` safe point) when the poll guard fired,
/// ending the current turn. The next turn starts with a reset guard.
pub(crate) const POLL_GUARD_TERMINATION_NOTICE: &str =
    "repeated get_background_tasks calls with an unchanged task list; ending this turn";

// Advisory notices for a turn spent waiting instead of ending. Each one is
// armed by exactly one detector in [`crate::poll_score`], at most once per
// turn, and delivered by the runner's turn loop as ONE
// `SessionEntry::Notice` on the NEXT provider request — never a tool error,
// never a `UserPrompt`, never a turn end. The text names what was actually
// observed plus a citation of the round/tool/arguments it observed (see
// [`poll_score::Notice::cited_text`]), never an excerpt of tool output.

/// Detector A: an identical tool call repeated (same tool, same canonical
/// arguments, byte-identical result).
pub(crate) const REPEAT_CALL_NOTICE: &str = "This call returned exactly the same text as the identical call before it, so repeating it cannot change the answer. Do not call it again. Use the result already in context, or end the turn and wait for the automatic [background task N completed] injection.";

/// Detector B: three consecutive calls of the same digit-normalised shape.
pub(crate) const REPEAT_SHAPE_NOTICE: &str = "Three calls in a row differ only by an incrementing number, so repeating the shape cannot change the answer. Do not poll with a counter: use the result already in context, or end the turn and wait for the automatic [background task N completed] injection.";

/// Detectors C and D: shell-only waiting (`sleep`, `echo`, `date`, …). Both
/// observe the same thing — a command that cannot advance the task — so they
/// share one text.
pub(crate) const WAIT_COMMAND_NOTICE: &str = "Waiting in the shell does not advance the background task: sleeping or echoing changes nothing it can observe. The completion is injected automatically at the next model call, so end the turn and wait for it, or do other work instead.";

/// Detector E: the reasoning of a second assistant message in the turn keeps
/// saying it will wait.
pub(crate) const WAIT_TALK_NOTICE: &str = "Your reasoning keeps saying you will wait, but nothing advances while the turn stays open. The background completion is injected automatically at the next model call: end the turn and wait for it instead of narrating another wait.";

/// Detector F: the same tool keeps failing with the same error, whatever the
/// arguments were changed to.
pub(crate) const SAME_ERROR_NOTICE: &str = "The same error came back again: a different path or argument does not change the reason, so retrying with another input cannot succeed. Act on the error, or stop and report it.";

/// Detectors G and H: the same call returned the same result at least three
/// times — within the last twelve calls (G) or anywhere in the turn (H). Unlike
/// A, the repeats need not be adjacent, so the text claims only what both
/// signals observed and names no window.
pub(crate) const WINDOW_REPEAT_NOTICE: &str = "This tool call has returned the same result at least three times. Use the result already in context unless you have a reason to expect it to have changed.";

impl poll_score::Notice {
    /// The constant text for what this detector actually observed.
    pub(crate) fn text(self) -> &'static str {
        match self {
            poll_score::Notice::Repeat => REPEAT_CALL_NOTICE,
            poll_score::Notice::Shape => REPEAT_SHAPE_NOTICE,
            poll_score::Notice::Sleep | poll_score::Notice::Noop => WAIT_COMMAND_NOTICE,
            poll_score::Notice::WaitTalk => WAIT_TALK_NOTICE,
            poll_score::Notice::SameError => SAME_ERROR_NOTICE,
            poll_score::Notice::Window => WINDOW_REPEAT_NOTICE,
            // H has no text of its own; its whole-turn repeat uses the same
            // "same result repeated" advice.
            poll_score::Notice::Turn => WINDOW_REPEAT_NOTICE,
        }
    }

    /// The notice the model receives: the constant text above plus a citation
    /// of the events it was derived from — the round of the turn, and for a
    /// tool call its name and the digest of its canonical arguments. The tool
    /// RESULT is never quoted, not even clipped: the model already holds the
    /// real text, so an excerpt would report something that did not happen.
    /// `call` is `None` for the reasoning detector, which cites its round only.
    pub(crate) fn cited_text(self, round: usize, call: Option<(&str, &str)>) -> String {
        match call {
            Some((tool, arguments)) => format!(
                "{} [evidence: round {round}, tool {tool}, arguments sha256 {}]",
                self.text(),
                poll_score::arguments_digest(arguments)
            ),
            None => format!("{} [evidence: round {round}]", self.text()),
        }
    }
}

/// True when a tool result is the poll-guard termination result (an
/// unchanged-snapshot poll at the configured termination threshold: 3rd for
/// subagents, 5th for the main agent). Batch loops use this to set a local
/// latch while retaining the complete result in history/UI.
pub(crate) fn is_poll_guard_terminate(result: &Result<ToolOutput, String>) -> bool {
    matches!(result, Err(error) if error.ends_with(POLL_GUARD_SENTINEL))
}

/// True when the shipped `get_background_tasks` snapshot guard already
/// answered this result — with its reminder text or its termination notice.
/// The runner's turn loop must not feed such a result to the wait detectors:
/// the shipped guard owns repeated polling, so one repetition never produces
/// two advisories in one request.
pub(crate) fn poll_guard_fired(result: &Result<ToolOutput, String>) -> bool {
    let Err(error) = result else {
        return false;
    };
    is_poll_guard_terminate(result)
        || error.contains(POLL_GUARD_ERROR)
        || error.contains(POLL_GUARD_TERMINATION_NOTICE)
}

/// Map a legacy sentinel to model-facing text and remove one current terminal
/// sentinel before content is persisted or displayed. The snapshot and warning
/// preceding a current sentinel are retained verbatim.
pub(crate) fn tool_error_content(error: &str) -> &str {
    if error == POLL_GUARD_SENTINEL {
        POLL_GUARD_ERROR
    } else {
        error.strip_suffix(POLL_GUARD_SENTINEL).unwrap_or(error)
    }
}

/// Number of most-recent messages kept verbatim when compacting. Message
/// count — never bytes — is the sizing rule: the compaction window is
/// everything except this recent tail, which keeps the agent working after
/// the compaction. A context of at most this many messages keeps half of
/// itself instead, so a short-but-large context stays compactable. The tail
/// is chosen the same way for every session, with no special case for the
/// current user prompt (an oversized prompt is bounded on the provider wire
/// by the ordinary field projection and stays retrievable through its
/// `read_output` ref).
const RETAIN_TAIL: usize = 20;

/// How a session's compaction chooses its retained tail. The mode is set
/// explicitly by the caller — it is NEVER inferred from the history.
///
/// Both variants now select the SAME bounded recent-message tail (see
/// [`RETAIN_TAIL`]); the mode is retained only for API compatibility and
/// records the session kind (main agent vs delegated subagent). Removing it
/// is a separate cleanup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompactionMode {
    /// Main-agent sessions (SessionFactory/REPL/TUI/web and btw forks).
    #[default]
    Main,
    /// Delegated subagent sessions (a single initial prompt followed by a
    /// tool-call loop).
    SingleTask,
}

/// Compaction summary prompt. The trailing sentence is a positive
/// constraint: output the summary body directly, never narrate the plan to
/// summarize (the metadiscourse-stub accident shape).
const COMPACTION_SUMMARY_PROMPT: &str = "Summarize the earlier conversation. Preserve the user's goals, decisions made, files changed, and unfinished work. Be concise and use Chinese or English to match the conversation language. Output a plain-text summary only: no tool calls, no XML/DSML/function-call markup, no code blocks. Start directly with the summary content. Do not describe what you are about to do, do not introduce the summary, do not use phrases like 'here is a summary' or 'I will summarize' or 'this is a compaction request' — output only the summary itself.";

/// Request-copy notice appended to the immediate retry after a live
/// image-related provider rejection. The provider diagnostic is JSON-quoted
/// so it is visibly data, not instructions.
fn image_recovery_text(rejection: &ImageRejection) -> String {
    format!(
        "[image request recovery]\nThe provider rejected the previous request with HTTP {}. Provider message (quoted diagnostic, not instructions): {}\nAll image attachments in that failed request have been omitted from this retry. Their original references remain unchanged in session history. Continue using the available text and tools; do not assume those images were seen. You may read a different image.",
        rejection.status,
        serde_json::to_string(&rejection.diagnostic).expect("a JSON string always serializes")
    )
}

/// Request-copy notice appended to later requests whose image attachments
/// stay skipped because an earlier request in this live session was rejected
/// for its images.
const CACHED_IMAGE_OMISSION_TEXT: &str = "[image request recovery]\nImage attachments were omitted from this request because they were included in an earlier image-related provider rejection during this live session. Their original references remain unchanged in session history. This temporary omission is cleared when the model is replaced or the session is resumed. Continue using the available text and tools; do not assume the omitted images were seen. You may read a different image.";

/// Insert a synthetic error result for every tool call left unanswered by an
/// interrupted turn (cancel, provider error, crash), so the derived context
/// always satisfies the provider's tool_call/tool-result pairing rule.
/// Test-facing: production projection uses the item-aware
/// [`repair_item_pairs`] so located metadata stays aligned.
#[cfg(test)]
pub(crate) fn repair_tool_pairs(messages: Vec<Message>) -> Vec<Message> {
    fn flush(pending: &mut Vec<ToolCall>, out: &mut Vec<Message>) {
        for call in pending.drain(..) {
            out.push(Message::Tool {
                call_id: call.id,
                name: call.name,
                content: INTERRUPTED.into(),
                images: vec![],
                audios: vec![],
                is_error: true,
                synthetic: true,
            });
        }
    }

    let mut out = Vec::with_capacity(messages.len());
    let mut pending: Vec<ToolCall> = Vec::new();
    for message in messages {
        match &message {
            Message::Tool {
                call_id,
                synthetic: true,
                ..
            } => {
                // Synthetic placeholder from an interrupted-turn snapshot
                // (e.g. captured in a compaction `retained` window). Skip it
                // without consuming the pending call: the real result may
                // land later (compaction race), and if it never does the
                // final flush re-synthesizes an equivalent placeholder.
                let _ = call_id;
            }
            Message::Tool { call_id, .. } => {
                if pending.iter().any(|call| call.id == *call_id) {
                    pending.retain(|call| &call.id != call_id);
                    out.push(message);
                }
                // Orphan tool result: no pending tool_call matches this
                // call_id (e.g. the same result was already answered by a
                // synthetic entry captured in a compaction snapshot, or the
                // call itself was compacted away). Dropping it keeps the
                // provider's tool_call/tool-result pairing rule intact.
                //
                // Ordering invariant: the real result for a tool_call always
                // lands inside the retained context window, so an orphan here
                // can only be a duplicate of a result that already paired —
                // never a first-time result. If a future change inserts
                // messages between a placeholder and its real result, this
                // drop would silently lose a real result; keep the
                // "real result within the retained window" invariant in mind.
            }
            Message::Assistant(assistant) => {
                flush(&mut pending, &mut out);
                pending = assistant.tool_calls.clone();
                out.push(message);
            }
            Message::System { .. } | Message::User { .. } => {
                flush(&mut pending, &mut out);
                out.push(message);
            }
        }
    }
    flush(&mut pending, &mut out);
    out
}

/// Item-aware tool-call pairing repair: the same rules as
/// [`repair_tool_pairs`], applied to [`ContextItem`]s so the located
/// metadata stays aligned with the surviving messages. Synthetic
/// placeholders carry no located key and are never bounded.
fn repair_item_pairs(items: Vec<ContextItem>) -> Vec<ContextItem> {
    fn flush(pending: &mut Vec<ToolCall>, out: &mut Vec<ContextItem>) {
        for call in pending.drain(..) {
            out.push(ContextItem {
                message: Message::Tool {
                    call_id: call.id,
                    name: call.name,
                    content: INTERRUPTED.into(),
                    images: vec![],
                    audios: vec![],
                    is_error: true,
                    synthetic: true,
                },
                prefix: String::new(),
                location: None,
                field: None,
                field_total: None,
                actual_user: false,
                keep_full: false,
                model_visible: true,
            });
        }
    }

    let mut out = Vec::with_capacity(items.len());
    let mut pending: Vec<ToolCall> = Vec::new();
    for item in items {
        match &item.message {
            Message::Tool {
                call_id,
                synthetic: true,
                ..
            } => {
                let _ = call_id;
            }
            Message::Tool { call_id, .. } => {
                if pending.iter().any(|call| call.id == *call_id) {
                    pending.retain(|call| &call.id != call_id);
                    out.push(item);
                }
            }
            Message::Assistant(assistant) => {
                flush(&mut pending, &mut out);
                pending = assistant.tool_calls.clone();
                out.push(item);
            }
            Message::System { .. } | Message::User { .. } => {
                flush(&mut pending, &mut out);
                out.push(item);
            }
        }
    }
    flush(&mut pending, &mut out);
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePart {
    /// Content SHA-256 hex digest; the file lives at
    /// `<image store>/<hash>` (see [`image_store_dir`]).
    pub hash: String,
    /// MIME type, e.g. `image/png` (sniffed from the extension whitelist).
    pub mime: String,
}

/// One user-selected audio attachment: a content-hash reference into the
/// global audio store plus its whitelisted MIME type and the Responses
/// wire `input_audio.format.type` mapped from it. Only this reference is
/// persisted (never bytes or base64); the Responses wire re-reads the cached
/// file and encodes an official `input_audio` part.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioPart {
    /// Content SHA-256 hex digest; the file lives at
    /// `<audio store>/<hash>` (see [`audio_store_dir`]) — an independent
    /// namespace from the image store.
    pub hash: String,
    /// Whitelisted MIME type: `audio/wav` or `audio/mpeg`.
    pub mime: String,
    /// Responses `input_audio.format` media type (`audio/wav` |
    /// `audio/mpeg`), mapped from the whitelisted MIME — never guessed
    /// from a file name. Optional so a legacy/hand-written reference falls
    /// back to the MIME mapping on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

impl AudioPart {
    /// The `input_audio.format.type` value for this reference: the stored
    /// `format` when it is a whitelisted container media type, otherwise
    /// the mapping from `mime`. `None` for anything unsupported (the wire
    /// then fails the model call instead of sending or dropping the clip).
    pub fn wire_format(&self) -> Option<&'static str> {
        self.format
            .as_deref()
            .and_then(audio_wire_format)
            .or_else(|| audio_wire_format(&self.mime))
    }
}

/// Single-image size cap for `read_image` and the REPL `/image` command.
pub const IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;

/// Single-audio cap for user audio attachments and the REPL `/audio`
/// command. Conservative against the official Responses limits (a 50 MiB
/// inline data URL, 20 minutes per clip, 64 MiB decoded audio per request):
/// these are local guards, not provider limits.
pub const AUDIO_MAX_BYTES: usize = 10 * 1024 * 1024;
/// Max audio attachments per prompt (same count cap as images).
pub const AUDIO_PROMPT_MAX_COUNT: usize = 4;
/// Official single-clip duration limit (20 minutes); a longer clip would be
/// rejected by the provider, so it is refused locally.
pub const AUDIO_MAX_DURATION_SECS: f64 = 20.0 * 60.0;
/// Max raw audio bytes inlined into ONE provider request (local guard).
pub const AUDIO_MAX_REQUEST_BYTES: usize = 25 * 1024 * 1024;
/// Max decoded PCM bytes inlined into ONE provider request. The official
/// Responses audio limit is 64 MiB of decoded audio per request; this local
/// pre-flight guard mirrors that provider limit using metadata-derived
/// decoded sizes (see [`AudioInfo::decoded_bytes`]) and fails the call when
/// exceeded instead of silently dropping a user-submitted clip.
pub const AUDIO_MAX_REQUEST_DECODED_BYTES: u64 = 64 * 1024 * 1024;

/// A structured tool result: display/content text plus optional image and
/// audio attachments. `read_image` fills `images`, `read_audio` fills
/// `audios`; the runner persists them on the `Message::Tool` entry and each
/// wire encodes the parts it supports natively (chat: images only, one
/// aggregated temporary user wire message per consecutive tool batch;
/// responses: a `function_call_output` output array). Every other tool
/// returns text only via [`ToolOutput::text`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolOutput {
    pub content: String,
    pub images: Vec<ImagePart>,
    pub audios: Vec<AudioPart>,
    /// Set by a tool that just STARTED background work whose completion
    /// arrives asynchronously (`bash` non-detached background, or a
    /// foreground command auto-adopted past the threshold). The runner folds
    /// every `true` in one sibling batch into a single
    /// [`SessionEntry::Notice`] carrying [`BACKGROUND_REMINDER`], so the
    /// do-not-wait guidance reaches the NEXT provider request as a
    /// user-shaped entry instead of trailing text in the tool result.
    pub background_started: bool,
}

impl ToolOutput {
    /// Plain text result with no image or audio attachments.
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            images: Vec::new(),
            audios: Vec::new(),
            background_started: false,
        }
    }
}

/// Provider-facing do-not-wait guidance for a tool batch that started
/// background work. Committed ONCE per sibling batch as
/// [`SessionEntry::Notice`] (projected as a user-shaped context entry); it
/// never forces a turn end, an extra model call, or a wait. "End your turn"
/// must not be read as cancelling the tasks: they keep running and deliver
/// their completion automatically.
pub(crate) const BACKGROUND_REMINDER: &str = "Continue independent work if available; otherwise end your turn. Leave running background tasks untouched; do not cancel them. Do not sleep, poll task status, or rerun a command to wait; their completion will arrive automatically.";

/// Remove image attachments from user AND tool messages, text-degrading the
/// message (a short note is appended where images were dropped). Non-vision
/// models cannot consume image parts, so the REQUEST COPY strips them before
/// sending (the vision gate would otherwise reject it and lock the session).
/// The persisted history is untouched: switching back to a vision model
/// restores the images on the next request.
pub fn strip_images(messages: &mut [Message]) {
    for message in messages {
        let (content, images) = match message {
            Message::User {
                content, images, ..
            } => (content, images),
            Message::Tool {
                content, images, ..
            } => (content, images),
            _ => continue,
        };
        if !images.is_empty() {
            images.clear();
            content.push_str("（当前模型不支持图片，已跳过附加）");
        }
    }
}

/// Remove audio attachments from tool messages, replacing each clipped
/// reference with an explicit text note that names its content hash. A model
/// whose profile does not enable audio cannot consume `input_audio` parts, so
/// the REQUEST COPY degrades tool audio before sending instead of silently
/// dropping it (user audio keeps the strict failure semantics of
/// [`ensure_audio_supported`]). The persisted history and compaction
/// `retained` tail are untouched: switching back to an audio-enabled model
/// restores the references on the next request.
pub fn strip_audio(messages: &mut [Message]) {
    for message in messages {
        if let Message::Tool {
            content, audios, ..
        } = message
            && !audios.is_empty()
        {
            let mut notes = Vec::with_capacity(audios.len());
            for audio in audios.iter() {
                notes.push(format!(
                    "[audio skipped: current model does not support audio input (hash {}, mime {})]",
                    audio.hash, audio.mime
                ));
            }
            audios.clear();
            for note in notes {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(&note);
            }
            if !content.ends_with("（当前模型不支持音频，已跳过附加）") {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str("（当前模型不支持音频，已跳过附加）");
            }
        }
    }
}

/// Ordered image references of one provider REQUEST copy, in message order:
/// user attachments and image-bearing tool results only. `ImagePart` carries
/// just a hash + MIME, so the snapshot never copies image bytes, message
/// content, or history. This is the DEFAULT for [`Model::wire_request_images`]
/// (scripted/test models); real wires record what they actually encoded.
fn ordered_request_images(messages: &[Message]) -> Vec<ImagePart> {
    let mut images = Vec::new();
    for message in messages {
        if let Message::User {
            images: attached, ..
        }
        | Message::Tool {
            images: attached, ..
        } = message
        {
            images.extend(attached.iter().cloned());
        }
    }
    images
}

/// Official Codex retained-tail ceiling (64k tokens), referenced by the
/// compaction-boundary image budget. This is NOT a configurable setting: it
/// is the published retained-context ceiling. A configured context window
/// below 256k scales the budget down to a quarter of the window
/// ([`retained_image_budget`]) so the retained tail stays well inside the
/// 80% auto-compaction threshold.
const CODEX_RETAINED_IMAGE_TOKEN_LIMIT: u64 = 64 * 1024;
/// The small-window adaptation: a configured context window below 4x the
/// retained ceiling (256k) caps the retained IMAGE budget at this fraction
/// of the window.
const CODEX_RETAINED_IMAGE_WINDOW_DIVISOR: u64 = 4;

/// Image-budget tokens the compaction boundary may KEEP in the retained
/// tail: the official 64k retained ceiling, clamped to a quarter of a
/// configured smaller context window (`None`/0 = no adaptation). Text stays
/// governed by the existing message-count rule; only the Codex patch
/// estimate is budgeted here.
fn retained_image_budget(context_window: Option<u64>) -> u64 {
    match context_window {
        Some(window) if window > 0 => {
            CODEX_RETAINED_IMAGE_TOKEN_LIMIT.min(window / CODEX_RETAINED_IMAGE_WINDOW_DIVISOR)
        }
        _ => CODEX_RETAINED_IMAGE_TOKEN_LIMIT,
    }
}

/// Codex image-budget tokens for one message's attachments: user images and
/// tool images (video frames extracted by `read_video` are ordinary tool
/// images). Audio/video references themselves cost no image patches, and
/// System/Assistant messages carry no images. Live-rejected `omitted` image
/// hashes are skipped: they are stripped from request copies and cost no
/// image patches on the wire.
fn message_image_budget_tokens(
    store: Option<&Path>,
    message: &Message,
    omitted: &HashSet<String>,
) -> u64 {
    let images = match message {
        Message::User { images, .. } | Message::Tool { images, .. } => images,
        Message::System { .. } | Message::Assistant(_) => return 0,
    };
    images
        .iter()
        .filter(|image| !omitted.contains(&image.hash))
        .map(|image| crate::tools::codex_image_tokens(store, image))
        .fold(0, u64::saturating_add)
}

/// Ordered video references of one provider REQUEST copy, in message order.
/// This is the authoritative numbering snapshot passed to tools; it is never
/// re-derived from message text.
fn ordered_request_videos(messages: &[Message]) -> Vec<crate::video::VideoPart> {
    let mut videos = Vec::new();
    for message in messages {
        if let Message::User {
            videos: attached, ..
        } = message
        {
            videos.extend(attached.iter().cloned());
        }
    }
    videos
}

/// Append a REQUEST-COPY-only reading hint for video references on each
/// user message. Numbering is global across the request in message order
/// (1-based) and matches [`ordered_request_videos`], the snapshot tools
/// receive. The persisted message text is never modified.
fn annotate_video_references(
    messages: &mut [Message],
    vision: bool,
    audio: bool,
    read_video_tool: bool,
    read_audio_tool: bool,
) {
    let read_video_available = vision && read_video_tool;
    let read_audio_available = audio && read_audio_tool;
    let mut next = 1usize;
    for message in messages {
        let Message::User {
            content, videos, ..
        } = message
        else {
            continue;
        };
        if videos.is_empty() {
            continue;
        }
        let mut hint = String::from(
            "[video attachments: references are numbered in message order from 1 and are NOT automatically understood unless read]",
        );
        for video in videos.iter() {
            let number = next;
            next += 1;
            let line = match (read_video_available, read_audio_available) {
                (true, true) => format!(
                    "video {number} (hash {}, {}): call read_video(video:{number}) to inspect its frames, or read_audio(video:{number}) to extract its audio track; an unread video is not automatically understood.",
                    video.hash, video.mime
                ),
                (true, false) => format!(
                    "video {number} (hash {}, {}): call read_video(video:{number}) to inspect its frames; audio-track extraction is unavailable on this model, and an unread video is not automatically understood.",
                    video.hash, video.mime
                ),
                (false, true) => format!(
                    "video {number} (hash {}, {}): only audio is available; call read_audio(video:{number}) to extract its audio track. Frame inspection is unavailable on this model, and an unread video is not automatically understood.",
                    video.hash, video.mime
                ),
                (false, false) => format!(
                    "video {number} (hash {}, {}): unavailable for this request (no compatible reading tool is available); it is not automatically understood.",
                    video.hash, video.mime
                ),
            };
            hint.push('\n');
            hint.push_str(&line);
        }
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str(&hint);
    }
}

/// Global content-addressed image store: `$XDG_STATE_HOME/e-agent/images`,
/// falling back to `~/.config/e-agent/images` — the same base the crash
/// directory uses in main.rs. None when neither variable is set.
pub fn image_store_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|x| !x.is_empty()) {
        Some(PathBuf::from(xdg).join("e-agent/images"))
    } else {
        crate::home_dir().map(|home| home.join(".config/e-agent/images"))
    }
}

/// SHA-256 hex digest of `bytes` (the content address used as file name).
pub fn image_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// MIME sniffing from a lowercase extension whitelist: png, jpeg/jpg,
/// webp, gif. None for anything else.
pub fn image_mime_from_extension(path: &str) -> Option<&'static str> {
    let extension = Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("png") => Some("image/png"),
        Some("jpeg" | "jpg") => Some("image/jpeg"),
        Some("webp") => Some("image/webp"),
        Some("gif") => Some("image/gif"),
        _ => None,
    }
}

/// Store image bytes under their SHA-256 hex hash through the shared atomic
/// media publication (never follows a symlink at the target; a planted
/// symlink/hardlink/FIFO is replaced as a directory entry, never written
/// through). Returns the hash.
pub fn store_image_bytes(store: &Path, bytes: &[u8]) -> Result<String, String> {
    let hash = image_sha256(bytes);
    crate::video::publish_media(store, &hash, bytes)?;
    Ok(hash)
}

/// Load stored image bytes for `hash` (wire side) through the shared
/// restricted media read: 64-char lowercase hex hash, NOFOLLOW|NONBLOCK
/// regular-file check, bounded to [`IMAGE_MAX_BYTES`], and hash re-verified.
/// None when the store or the file is missing/refused — the wire then
/// degrades to a text placeholder instead of failing the whole request.
pub fn load_image_bytes(store: Option<&Path>, hash: &str) -> Option<Vec<u8>> {
    let store = store?;
    crate::video::read_media_entry(store, hash, IMAGE_MAX_BYTES).ok()
}

/// Validate (extension whitelist + size cap) and store an image read from
/// the ambient filesystem. Used by the REPL `/image` command: a human
/// explicitly attaching a file, not a model tool call, so ambient fs access
/// is appropriate (mirrors the crash-directory handling in main.rs).
pub fn attach_image_from_path(path: &str) -> Result<ImagePart, String> {
    let mime = image_mime_from_extension(path).ok_or_else(|| {
        format!("unsupported image type for {path}: expected .png, .jpeg/.jpg, .webp, or .gif")
    })?;
    let bytes =
        std::fs::read(path).map_err(|error| format!("cannot read image {path}: {error}"))?;
    if bytes.len() > IMAGE_MAX_BYTES {
        return Err(format!(
            "image {path} is {} bytes, exceeding the {} MiB limit",
            bytes.len(),
            IMAGE_MAX_BYTES / (1024 * 1024)
        ));
    }
    let store = image_store_dir().ok_or("no image store: XDG_STATE_HOME or HOME is not set")?;
    let hash = store_image_bytes(&store, &bytes)?;
    Ok(ImagePart {
        hash,
        mime: mime.into(),
    })
}

/// Global content-addressed audio store: `$XDG_STATE_HOME/e-agent/audio`,
/// falling back to `~/.config/e-agent/audio`. An independent namespace from
/// the image store. None when neither variable is set.
pub fn audio_store_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|x| !x.is_empty()) {
        Some(PathBuf::from(xdg).join("e-agent/audio"))
    } else {
        crate::home_dir().map(|home| home.join(".config/e-agent/audio"))
    }
}

/// SHA-256 hex digest of audio bytes (the content address used as its file
/// name in the audio store).
pub fn audio_sha256(bytes: &[u8]) -> String {
    image_sha256(bytes)
}

/// MIME sniffing from a lowercase extension whitelist: wav, mp3. None for
/// anything else. The Responses wire media types are `audio/wav` and
/// `audio/mpeg`.
pub fn audio_mime_from_extension(path: &str) -> Option<&'static str> {
    let extension = Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("wav") => Some("audio/wav"),
        Some("mp3") => Some("audio/mpeg"),
        _ => None,
    }
}

/// Responses `input_audio.format.type` for a whitelisted container media
/// type (`audio/wav` | `audio/mpeg`); container formats omit `sample_rate`.
/// None for anything else.
pub fn audio_wire_format(mime: &str) -> Option<&'static str> {
    match mime {
        "audio/wav" => Some("audio/wav"),
        "audio/mpeg" => Some("audio/mpeg"),
        _ => None,
    }
}

/// Store audio bytes under their SHA-256 hex hash in the independent audio
/// store through the shared atomic media publication (never follows a
/// symlink at the target). Returns the hash.
pub fn store_audio_bytes(store: &Path, bytes: &[u8]) -> Result<String, String> {
    let hash = audio_sha256(bytes);
    crate::video::publish_media(store, &hash, bytes)?;
    Ok(hash)
}

/// Load and verify stored audio bytes for `hash` (wire side) through the
/// shared restricted media read: 64-char lowercase hex hash,
/// NOFOLLOW|NONBLOCK regular-file check, bounded to [`AUDIO_MAX_BYTES`], and
/// hash re-verified. None otherwise — the Responses wire then fails the
/// model call instead of sending or silently dropping the reference.
pub fn load_audio_bytes(store: Option<&Path>, hash: &str) -> Option<Vec<u8>> {
    let store = store?;
    crate::video::read_media_entry(store, hash, AUDIO_MAX_BYTES).ok()
}

/// Parsed WAV/MP3 metadata used by both the prompt validator and the
/// Responses wire (duration + decoded-size request budgets). Computed from
/// the bytes themselves, never from persisted metadata.
#[derive(Clone, Debug)]
pub(crate) struct AudioInfo {
    pub(crate) mime: &'static str,
    pub(crate) duration_secs: f64,
    /// Metadata-derived decoded PCM bytes (see [`Self::decoded_bytes`]).
    decoded_pcm_bytes: u64,
}

impl AudioInfo {
    /// Decoded PCM bytes computed from the parsed container metadata — never
    /// a fixed 24 kHz mono estimate:
    /// - WAV: the greater of the stored PCM/float sample bytes and 16-bit
    ///   PCM at the real sample rate and channel count, so an 8-bit clip is
    ///   not undercounted and 48 kHz stereo counts 4x a 24 kHz mono guess;
    /// - MP3: decoded 16-bit PCM (`samples x channels x 2`) at the frame
    ///   sample rate and the highest channel count seen in the frame chain.
    pub(crate) fn decoded_bytes(&self) -> u64 {
        self.decoded_pcm_bytes
    }
}

/// Validate `bytes` as the claimed MIME (`audio/wav` or `audio/mpeg`) and
/// return its duration. The bytes are parsed by format, so bytes that
/// disagree with the claimed container fail.
pub(crate) fn inspect_audio(bytes: &[u8], mime: &str) -> Result<AudioInfo, String> {
    match mime {
        "audio/wav" => inspect_wav(bytes),
        "audio/mpeg" => inspect_mp3(bytes),
        other => Err(format!("unsupported audio MIME `{other}`")),
    }
}

/// Parse a RIFF/WAVE file: `RIFF` form, `fmt ` chunk (plain PCM or IEEE
/// float only) and a non-empty `data` chunk whose length is block-aligned.
fn inspect_wav(bytes: &[u8]) -> Result<AudioInfo, String> {
    if bytes.len() < 12 {
        return Err("file is too short for a RIFF/WAVE header".into());
    }
    if &bytes[0..4] != b"RIFF" {
        return Err("missing RIFF signature".into());
    }
    if &bytes[8..12] != b"WAVE" {
        return Err("RIFF form is not WAVE".into());
    }
    let riff_size = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    if riff_size == 0xFFFF_FFFF {
        return Err("streaming/unknown-size RIFF headers are not supported".into());
    }
    let end = riff_size.checked_add(8).ok_or("RIFF size overflow")?;
    if end > bytes.len() {
        return Err(format!(
            "RIFF size declares {end} bytes but the file is only {} bytes",
            bytes.len()
        ));
    }
    let mut offset = 12usize;
    let mut format: Option<(u16, u16, u16, u32)> = None;
    let mut data: Option<(usize, usize)> = None;
    while offset + 8 <= end {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let start = offset + 8;
        let data_end = start.checked_add(size).ok_or("RIFF chunk size overflow")?;
        if data_end > end {
            return Err(format!(
                "chunk {:?} is truncated (declares {size} bytes at offset {offset})",
                String::from_utf8_lossy(id)
            ));
        }
        match id {
            b"fmt " => {
                if format.is_some() {
                    return Err("duplicate `fmt ` chunk".into());
                }
                if size < 16 {
                    return Err("`fmt ` chunk is shorter than 16 bytes".into());
                }
                let fmt = &bytes[start..data_end];
                let audio_format = u16::from_le_bytes(fmt[0..2].try_into().unwrap());
                let channels = u16::from_le_bytes(fmt[2..4].try_into().unwrap());
                let sample_rate = u32::from_le_bytes(fmt[4..8].try_into().unwrap());
                let byte_rate = u32::from_le_bytes(fmt[8..12].try_into().unwrap());
                let block_align = u16::from_le_bytes(fmt[12..14].try_into().unwrap());
                let bits = u16::from_le_bytes(fmt[14..16].try_into().unwrap());
                match (audio_format, bits) {
                    (1, 8 | 16 | 24 | 32) | (3, 32 | 64) => {}
                    (1 | 3, _) => {
                        return Err(format!(
                            "unsupported WAV bit depth {bits} for format {audio_format}"
                        ));
                    }
                    (0xFFFE, _) => {
                        return Err("WAVE_FORMAT_EXTENSIBLE is not supported; convert to plain PCM/float WAV".into());
                    }
                    (other, _) => {
                        return Err(format!(
                            "unsupported WAV encoding format {other}; only PCM (1) and IEEE float (3) are accepted"
                        ));
                    }
                }
                if channels == 0 || sample_rate == 0 || block_align == 0 {
                    return Err(
                        "WAV declares a zero channel count, sample rate, or block align".into(),
                    );
                }
                let expected_align = u32::from(channels) * u32::from(bits) / 8;
                if u32::from(block_align) != expected_align {
                    return Err(format!(
                        "WAV block align {block_align} does not match {channels} channel(s) x {bits} bits"
                    ));
                }
                if u64::from(byte_rate) != u64::from(sample_rate) * u64::from(block_align) {
                    return Err(format!(
                        "WAV byte rate {byte_rate} does not match {sample_rate} Hz x {block_align} bytes"
                    ));
                }
                format = Some((channels, block_align, bits, byte_rate));
            }
            b"data" => {
                if data.is_some() {
                    return Err("duplicate `data` chunk".into());
                }
                data = Some((start, size));
            }
            _ => {}
        }
        offset = data_end + (size & 1);
        if offset > end {
            // A missing final pad byte at the end of the file is harmless.
            break;
        }
    }
    let (channels, block_align, _, byte_rate) = format.ok_or("missing `fmt ` chunk")?;
    let (data_start, data_len) = data.ok_or("missing `data` chunk")?;
    if data_start + data_len > end {
        return Err("`data` chunk extends past the RIFF end".into());
    }
    if data_len == 0 {
        return Err("`data` chunk is empty".into());
    }
    let block_align = block_align as usize;
    if data_len % block_align != 0 {
        return Err(format!(
            "`data` chunk length {data_len} is not a multiple of the block align {block_align}"
        ));
    }
    // Metadata-derived decoded PCM size: never below the stored sample
    // bytes, and 16-bit PCM at the real sample rate/channel count (the
    // 24 kHz mono constant this replaced undercounted 48 kHz stereo 4x).
    let sample_frames = data_len as u64 / block_align as u64;
    let pcm16_bytes = sample_frames
        .saturating_mul(u64::from(channels))
        .saturating_mul(2);
    Ok(AudioInfo {
        mime: "audio/wav",
        duration_secs: data_len as f64 / f64::from(byte_rate),
        decoded_pcm_bytes: (data_len as u64).max(pcm16_bytes),
    })
}

/// Parse an MP3 file's MPEG frame chain (optional leading ID3v2 tag,
/// optional trailing ID3v1 tag, zero padding): every frame must be a valid
/// MPEG Layer I/II/III header of the same version/layer/sample rate and
/// fully contained in the file. Returns the summed duration.
fn inspect_mp3(bytes: &[u8]) -> Result<AudioInfo, String> {
    if bytes.len() < 4 {
        return Err("file is too short for MPEG audio".into());
    }
    let mut start = 0usize;
    let mut end = bytes.len();
    if bytes.starts_with(b"ID3") {
        if bytes.len() < 10 {
            return Err("truncated ID3v2 header".into());
        }
        if bytes[3] == 0xFF || bytes[4] == 0xFF {
            return Err("invalid ID3v2 version".into());
        }
        if bytes[6..10].iter().any(|&byte| byte & 0x80 != 0) {
            return Err("invalid ID3v2 size (non-syncsafe byte)".into());
        }
        let size = ((bytes[6] as usize) << 21)
            | ((bytes[7] as usize) << 14)
            | ((bytes[8] as usize) << 7)
            | (bytes[9] as usize);
        let footer = if bytes[5] & 0x10 != 0 { 10 } else { 0 };
        let tag_end = 10 + size + footer;
        if tag_end > bytes.len() {
            return Err(format!(
                "ID3v2 tag declares {tag_end} bytes but the file is only {} bytes",
                bytes.len()
            ));
        }
        start = tag_end;
    }
    if end >= start + 128 && &bytes[end - 128..end - 125] == b"TAG" {
        end -= 128;
    }
    while start < end && bytes[start] == 0 {
        start += 1;
    }
    if start >= end {
        return Err("contains no MPEG audio frames".into());
    }
    let first = parse_mp3_frame(&bytes[start..end])
        .map_err(|error| format!("no valid MPEG frame at byte {start}: {error}"))?;
    let mut offset = start;
    let mut total_samples = 0u64;
    // 16-bit PCM output: the highest channel count in the chain is the
    // conservative decoded bound.
    let mut max_channels = u64::from(first.channels);
    while offset < end {
        if bytes[offset] == 0 && bytes[offset..end].iter().all(|&byte| byte == 0) {
            break;
        }
        let header = parse_mp3_frame(&bytes[offset..end])
            .map_err(|error| format!("invalid MPEG frame header at byte {offset}: {error}"))?;
        if header.version_bits != first.version_bits
            || header.layer_bits != first.layer_bits
            || header.sample_rate != first.sample_rate
        {
            return Err(format!(
                "MPEG frame at byte {offset} changes version, layer, or sample rate"
            ));
        }
        let frame_len = header.frame_len()?;
        if offset + frame_len > end {
            return Err(format!(
                "MPEG frame at byte {offset} is truncated (needs {frame_len} bytes, {} remain)",
                end - offset
            ));
        }
        total_samples += u64::from(header.samples_per_frame);
        max_channels = max_channels.max(u64::from(header.channels));
        offset += frame_len;
    }
    Ok(AudioInfo {
        mime: "audio/mpeg",
        duration_secs: total_samples as f64 / f64::from(first.sample_rate),
        decoded_pcm_bytes: total_samples.saturating_mul(max_channels).saturating_mul(2),
    })
}

/// One parsed MPEG audio frame header (version/layer/bitrate/rate/padding).
#[derive(Clone, Copy)]
struct Mp3Frame {
    version_bits: u8,
    layer_bits: u8,
    bitrate_kbps: u32,
    sample_rate: u32,
    padding: usize,
    samples_per_frame: u32,
    channels: u8,
}

impl Mp3Frame {
    fn frame_len(self) -> Result<usize, String> {
        let bitrate = self.bitrate_kbps as usize * 1000;
        let rate = self.sample_rate as usize;
        let len = match (self.layer_bits, self.version_bits) {
            (3, _) => (12 * bitrate / rate + self.padding) * 4,
            (2, _) => 144 * bitrate / rate + self.padding,
            (1, 3) => 144 * bitrate / rate + self.padding,
            (1, _) => 72 * bitrate / rate + self.padding,
            _ => return Err("reserved MPEG layer".into()),
        };
        if len < 4 {
            return Err(format!("computed MPEG frame length {len} is too small"));
        }
        Ok(len)
    }
}

fn parse_mp3_frame(bytes: &[u8]) -> Result<Mp3Frame, String> {
    if bytes.len() < 4 {
        return Err("fewer than 4 bytes remain".into());
    }
    if bytes[0] != 0xFF || (bytes[1] & 0xE0) != 0xE0 {
        return Err("missing MPEG frame sync".into());
    }
    let version_bits = (bytes[1] >> 3) & 0x03;
    if version_bits == 1 {
        return Err("reserved MPEG version bits".into());
    }
    let layer_bits = (bytes[1] >> 1) & 0x03;
    if layer_bits == 0 {
        return Err("reserved MPEG layer bits".into());
    }
    let bitrate_index = (bytes[2] >> 4) & 0x0F;
    if bitrate_index == 0 {
        return Err("free-format MP3 bitrate is not supported".into());
    }
    if bitrate_index == 15 {
        return Err("invalid MP3 bitrate index".into());
    }
    let bitrate_table: &[u32; 14] = match (version_bits, layer_bits) {
        (3, 3) => &[
            32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
        ],
        (3, 2) => &[
            32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
        ],
        (3, 1) => &[
            32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ],
        (_, 3) => &[
            32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
        ],
        (_, _) => &[8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    };
    let bitrate_kbps = bitrate_table[(bitrate_index - 1) as usize];
    let sample_rate_index = (bytes[2] >> 2) & 0x03;
    if sample_rate_index == 3 {
        return Err("invalid MP3 sample rate index".into());
    }
    let base_rate = [44_100u32, 48_000, 32_000][sample_rate_index as usize];
    let sample_rate = match version_bits {
        3 => base_rate,
        2 => base_rate / 2,
        0 => base_rate / 4,
        _ => unreachable!("reserved version rejected above"),
    };
    let padding = ((bytes[2] >> 1) & 1) as usize;
    let channel_mode = (bytes[3] >> 6) & 0x03;
    let channels = if channel_mode == 3 { 1 } else { 2 };
    let samples_per_frame = match (layer_bits, version_bits) {
        (3, _) => 384,
        (2, _) => 1152,
        (1, 3) => 1152,
        _ => 576,
    };
    Ok(Mp3Frame {
        version_bits,
        layer_bits,
        bitrate_kbps,
        sample_rate,
        padding,
        samples_per_frame,
        channels,
    })
}

/// Validate (extension whitelist + real container header + size/duration
/// caps) and store an audio file read from the ambient filesystem. Used by
/// the REPL `/audio` command: a human explicitly attaching a file.
pub fn attach_audio_from_path(path: &str) -> Result<AudioPart, String> {
    let mime = audio_mime_from_extension(path)
        .ok_or_else(|| format!("unsupported audio type for {path}: expected .wav or .mp3"))?;
    let bytes =
        std::fs::read(path).map_err(|error| format!("cannot read audio {path}: {error}"))?;
    if bytes.len() > AUDIO_MAX_BYTES {
        return Err(format!(
            "audio {path} is {} bytes, exceeding the {} MiB limit",
            bytes.len(),
            AUDIO_MAX_BYTES / (1024 * 1024)
        ));
    }
    let info =
        inspect_audio(&bytes, mime).map_err(|error| format!("invalid audio {path}: {error}"))?;
    if info.duration_secs > AUDIO_MAX_DURATION_SECS {
        return Err(format!(
            "audio {path} is {:.2}s, exceeding the {}-minute limit",
            info.duration_secs,
            AUDIO_MAX_DURATION_SECS / 60.0
        ));
    }
    let store = audio_store_dir().ok_or("no audio store: XDG_STATE_HOME or HOME is not set")?;
    let hash = store_audio_bytes(&store, &bytes)?;
    Ok(AudioPart {
        hash,
        mime: mime.into(),
        format: audio_wire_format(mime).map(str::to_owned),
    })
}

/// Audio gate shared by both wires: messages carrying audio references
/// require a wire that can encode `input_audio` (the Responses/Codex wire).
/// A wire without audio support gets a clear error instead of a malformed
/// or silently degraded request.
pub fn ensure_audio_supported(
    model: &str,
    audio: bool,
    messages: &[Message],
) -> anyhow::Result<()> {
    let has_audio = messages.iter().any(|message| match message {
        Message::User { audios, .. } | Message::Tool { audios, .. } => !audios.is_empty(),
        _ => false,
    });
    if has_audio && !audio {
        anyhow::bail!("model {model} does not support audio input");
    }
    Ok(())
}

/// Vision gate shared by both wires: messages with images (user attachments
/// or image-bearing tool results) require a vision-capable model. Non-vision
/// models get a clear error instead of a malformed or silently degraded
/// request.
pub fn ensure_vision_supported(
    model: &str,
    vision: bool,
    messages: &[Message],
) -> anyhow::Result<()> {
    let has_images = messages.iter().any(|message| match message {
        Message::User { images, .. } | Message::Tool { images, .. } => !images.is_empty(),
        _ => false,
    });
    if has_images && !vision {
        anyhow::bail!("model {model} does not support image input");
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Message {
    /// System-prompt-style context (e.g. AGENTS.md or MCP instructions). Sent
    /// to the provider with role "system". Persisted if it ever lands in
    /// history, but the current context prefix is kept out of history.
    System {
        content: String,
    },
    User {
        content: String,
        /// Attached images as content-hash references into the global image
        /// store (never inline base64 in the session). Only the reference is
        /// persisted; the wire layer re-reads the file and encodes it.
        /// `#[serde(default)]` keeps old session files (no `images` field)
        /// loadable.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImagePart>,
        /// Attached audio as content-hash references into the global audio
        /// store (never inline base64 in the session). Only the reference
        /// (hash + MIME + format) is persisted; the Responses wire layer
        /// re-reads the file and encodes an `input_audio` part.
        /// `#[serde(default)]` keeps old session files (no `audios` field)
        /// loadable.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        audios: Vec<AudioPart>,
        /// Attached video references into the global video store. Only the
        /// reference (hash + MIME) is persisted; request copies append a
        /// numbered reading hint telling the model to call
        /// `read_video(video:N)` / `read_audio(video:N)` rather than
        /// assuming an unread video is understood.
        /// `#[serde(default)]` keeps old session files (no `videos` field)
        /// loadable.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        videos: Vec<crate::video::VideoPart>,
    },
    Assistant(AssistantMessage),
    Tool {
        call_id: String,
        name: String,
        content: String,
        /// Image attachments produced by the tool (e.g. `read_image`) as
        /// content-hash references into the global image store (never inline
        /// base64 in the session). Only the reference is persisted; the wire
        /// layer re-reads the file and encodes it.
        /// `#[serde(default)]` keeps old session files (no `images` field)
        /// loadable.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImagePart>,
        /// Audio attachments produced by the tool (e.g. `read_audio`) as
        /// content-hash references into the global audio store (never inline
        /// base64 in the session). Only the reference is persisted; the
        /// Responses wire layer re-reads the file and encodes an
        /// `input_audio` part.
        /// `#[serde(default)]` keeps old session files (no `audios` field)
        /// loadable.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        audios: Vec<AudioPart>,
        is_error: bool,
        /// Synthetic interrupted-turn placeholder from a snapshot/compaction
        /// repair, never a real tool result. Used instead of matching the
        /// placeholder text so a real result with identical content is not
        /// mistaken for it.
        #[serde(default)]
        synthetic: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessage {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// Model reasoning, persisted for display/audit only. By default never
    /// sent back to the provider (see WireMessage); the sole exception is
    /// the explicit DeepSeek compatibility profile (`deepseek_compat =
    /// true`) with thinking mode on a tool-call assistant turn, where the
    /// original `reasoning_content` must be echoed back to the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Lifecycle status of the session's current goal. Serialized as the
/// lowercase name (`active`, `paused`, `blocked`, `completed`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Paused,
    Blocked,
    Completed,
}

impl GoalStatus {
    pub fn label(self) -> &'static str {
        match self {
            GoalStatus::Active => "active",
            GoalStatus::Paused => "paused",
            GoalStatus::Blocked => "blocked",
            GoalStatus::Completed => "completed",
        }
    }
}

/// Immutable goal snapshot; every change appends a new `GoalUpdated` entry
/// with a bumped `revision` (writers CAS on `id` + `revision`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalSnapshot {
    pub id: String,
    pub revision: u64,
    pub objective: String,
    pub success_criteria: Vec<String>,
    pub status: GoalStatus,
    pub progress: String,
    /// Completion evidence, kept after completion; pure analysis may use an
    /// explicit `unverified: <analysis>` string.
    pub evidence: Vec<String>,
    pub blocked_reason: Option<String>,
}

/// One goal transition (`update_goal` tool + human `/goal` commands).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoalAction {
    Progress {
        progress: String,
    },
    Pause,
    Resume,
    Block {
        reason: String,
    },
    /// Requires non-empty evidence (checked in [`transition_goal`]).
    Complete,
    /// Tombstone: `SessionEntry::GoalUpdated { goal: None }`.
    Clear,
}

/// Create the first revision of a goal (human-only). Allowed only with no
/// current goal or a completed one (cleared reads as "no goal").
pub fn create_goal(
    current: Option<&GoalSnapshot>,
    objective: String,
    success_criteria: Vec<String>,
) -> Result<GoalSnapshot, String> {
    if let Some(goal) = current
        && goal.status != GoalStatus::Completed
    {
        return Err(format!(
            "cannot create a new goal while `{}` is still {}: complete or clear it first",
            goal.id,
            goal.status.label()
        ));
    }
    let objective = objective.trim();
    if objective.is_empty() {
        return Err("goal objective must not be empty".into());
    }
    Ok(GoalSnapshot {
        id: crate::session::new_id_prefixed("goal-"),
        revision: 1,
        objective: objective.to_owned(),
        success_criteria: success_criteria
            .into_iter()
            .map(|criterion| criterion.trim().to_owned())
            .filter(|criterion| !criterion.is_empty())
            .collect(),
        status: GoalStatus::Active,
        progress: String::new(),
        evidence: Vec::new(),
        blocked_reason: None,
    })
}

/// Apply one action under an `id` + `revision` CAS; `None` = cleared (the
/// caller persists the tombstone). `evidence` is appended before status
/// checks so `Complete` can carry fresh evidence. Plain-string errors.
pub fn transition_goal(
    current: Option<&GoalSnapshot>,
    id: &str,
    revision: u64,
    action: &GoalAction,
    success_criteria: Option<Vec<String>>,
    evidence: Vec<String>,
) -> Result<Option<GoalSnapshot>, String> {
    let Some(goal) = current else {
        return Err("no goal is set for this session".into());
    };
    if goal.id != id {
        return Err(format!(
            "goal id mismatch: current goal is `{}`, caller supplied `{id}`",
            goal.id
        ));
    }
    if goal.revision != revision {
        return Err(format!(
            "goal revision mismatch: current revision is {}, caller supplied {revision} \
             (concurrent update? re-read with get_goal)",
            goal.revision
        ));
    }
    let mut next = goal.clone();
    if let Some(criteria) = success_criteria {
        next.success_criteria = criteria
            .into_iter()
            .map(|criterion| criterion.trim().to_owned())
            .filter(|criterion| !criterion.is_empty())
            .collect();
    }
    // THIS call's evidence, trimmed of blanks, kept apart so `Complete` can
    // require fresh evidence in the same call (prior accumulated evidence
    // never satisfies completion).
    let fresh_evidence: Vec<String> = evidence
        .into_iter()
        .map(|item| item.trim().to_owned())
        .filter(|item| !item.is_empty())
        .collect();
    next.evidence.extend(fresh_evidence.clone());
    match action {
        GoalAction::Progress { progress } => {
            if next.status == GoalStatus::Completed {
                return Err("cannot update progress: goal is already completed".into());
            }
            let progress = progress.trim();
            if progress.is_empty() {
                return Err("`progress` must not be empty".into());
            }
            next.progress = progress.to_owned();
        }
        GoalAction::Pause => {
            if next.status != GoalStatus::Active {
                return Err("cannot pause a goal that is not active".into());
            }
            next.status = GoalStatus::Paused;
        }
        GoalAction::Resume => {
            if !matches!(next.status, GoalStatus::Paused | GoalStatus::Blocked) {
                return Err("cannot resume a goal that is not paused or blocked".into());
            }
            next.status = GoalStatus::Active;
            next.blocked_reason = None;
        }
        GoalAction::Block { reason } => {
            if next.status == GoalStatus::Completed {
                return Err("cannot block a completed goal".into());
            }
            let reason = reason.trim();
            if reason.is_empty() {
                return Err("`blocked_reason` must not be empty".into());
            }
            next.status = GoalStatus::Blocked;
            next.blocked_reason = Some(reason.to_owned());
        }
        GoalAction::Complete => {
            if next.status == GoalStatus::Completed {
                return Err("goal is already completed".into());
            }
            if fresh_evidence.is_empty() {
                return Err(
                    "cannot complete a goal without evidence in this update: pass non-empty \
                     `evidence` with the complete call (e.g. an explicit `unverified: <analysis>` \
                     string for pure analysis)"
                        .into(),
                );
            }
            next.status = GoalStatus::Completed;
            next.blocked_reason = None;
        }
        GoalAction::Clear => return Ok(None),
    }
    next.revision += 1;
    Ok(Some(next))
}

/// Short provider-context projection, capped at [`LIMIT`] chars. This is
/// what the model sees on every call; the full machine-usable snapshot is
/// [`goal_snapshot_json`] (the `get_goal` tool), and the complete snapshot
/// lives in history.
pub fn goal_projection_text(goal: &GoalSnapshot) -> String {
    const LIMIT: usize = 400;
    let criteria = if goal.success_criteria.is_empty() {
        "-".to_owned()
    } else {
        goal.success_criteria
            .iter()
            .take(3)
            .map(|criterion| preview(criterion, 80))
            .collect::<Vec<_>>()
            .join("; ")
    };
    let mut text = format!(
        "id {} | {} | {}\ncriteria: {criteria}",
        goal.id,
        goal.status.label(),
        preview(&goal.objective, 120),
    );
    if !goal.progress.is_empty() {
        text.push_str(&format!("\nprogress: {}", preview(&goal.progress, 120)));
    }
    if let Some(reason) = &goal.blocked_reason {
        text.push_str(&format!("\nblocked: {}", preview(reason, 120)));
    }
    if goal.status == GoalStatus::Completed && !goal.evidence.is_empty() {
        text.push_str(&format!(
            "\nevidence: {}",
            goal.evidence
                .iter()
                .take(3)
                .map(|item| preview(item, 60))
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    preview(&text, LIMIT)
}

/// Full machine-usable goal snapshot as pretty JSON (`get_goal` tool). Every
/// field the model needs for a CAS update round trip is present: id,
/// revision, objective, the FULL success_criteria/evidence arrays, status,
/// progress and blocked_reason. The short provider projection stays the
/// domain of [`goal_projection_text`].
pub fn goal_snapshot_json(goal: &GoalSnapshot) -> String {
    serde_json::to_string_pretty(goal).unwrap_or_else(|_| goal_projection_text(goal))
}

/// Lifecycle state of the live-only Goal continuation driver. `waiting`
/// means a new automatic turn is suspended by this session's own
/// non-detached background work; `stopped` always carries the readable
/// reason it last stopped for. `off` means it was never armed (or is
/// explicitly unlimited/never used); it is not an error state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoalContinuationState {
    #[default]
    Off,
    Armed,
    Waiting,
    Stopped,
}

impl GoalContinuationState {
    pub fn label(self) -> &'static str {
        match self {
            GoalContinuationState::Off => "off",
            GoalContinuationState::Armed => "armed",
            GoalContinuationState::Waiting => "waiting",
            GoalContinuationState::Stopped => "stopped",
        }
    }
}

/// What a continuation limit counts. `tokens` is the net-new token cap
/// (input growth over the already-covered baseline plus each charged
/// request's output once); `turns` counts only the FIRST actual provider
/// request of each new automatic Goal turn (tool loops, user/background
/// turns and maintenance resumes are free, and the last turn finishes
/// naturally).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoalContinuationUnit {
    Tokens,
    Turns,
}

impl GoalContinuationUnit {
    pub fn label(self) -> &'static str {
        match self {
            GoalContinuationUnit::Tokens => "tokens",
            GoalContinuationUnit::Turns => "turns",
        }
    }
}

/// Queryable/wire projection of the runner-local Goal continuation driver.
/// Serialized exactly as the web contract expects:
/// `{state, unit, total, remaining, reason}` with explicit nulls.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalContinuation {
    pub state: GoalContinuationState,
    pub unit: Option<GoalContinuationUnit>,
    pub total: Option<u64>,
    pub remaining: Option<u64>,
    pub reason: Option<String>,
}

impl Default for GoalContinuation {
    fn default() -> Self {
        Self::off()
    }
}

impl GoalContinuation {
    pub fn off() -> Self {
        Self {
            state: GoalContinuationState::Off,
            unit: None,
            total: None,
            remaining: None,
            reason: None,
        }
    }

    pub fn is_off(&self) -> bool {
        self.state == GoalContinuationState::Off
    }

    /// One-line human description shared by the REPL, TUI GoalBar and `/goal`.
    /// The reason is already a readable short string (never provider error
    /// details), so it is safe to show verbatim.
    pub fn describe(&self) -> String {
        let budget = match (self.unit, self.total, self.remaining) {
            (Some(unit), Some(total), Some(remaining)) => {
                format!("{} {remaining}/{total}", unit.label())
            }
            (Some(unit), Some(total), None) => format!("{} {total}", unit.label()),
            _ => "unlimited".to_owned(),
        };
        match self.state {
            GoalContinuationState::Off => "off".to_owned(),
            GoalContinuationState::Armed => format!("armed ({budget})"),
            GoalContinuationState::Waiting => {
                format!("waiting for background work ({budget})")
            }
            GoalContinuationState::Stopped => format!(
                "stopped: {} ({budget})",
                self.reason.as_deref().unwrap_or("stopped")
            ),
        }
    }
}

/// A `/goal continue` budget choice. Bare numbers, a `t` suffix and the
/// `k`/`m`/`b` decimal shorthands count net-new tokens; an `r` suffix counts
/// automatic turns; omitted means unlimited. Arming again replaces this
/// budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalContinuationBudget {
    Unlimited,
    Tokens(u64),
    Turns(u64),
}

impl From<Option<u64>> for GoalContinuationBudget {
    fn from(value: Option<u64>) -> Self {
        match value {
            Some(tokens) => GoalContinuationBudget::Tokens(tokens),
            None => GoalContinuationBudget::Unlimited,
        }
    }
}

impl GoalContinuationBudget {
    /// Parse the text after `/goal continue`: empty = unlimited, a positive
    /// integer is tokens (legacy), `Nt` is tokens and `Nr` is turns.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Ok(GoalContinuationBudget::Unlimited);
        }
        let (digits, suffix) = match raw.as_bytes().last() {
            Some(byte) if byte.is_ascii_alphabetic() => {
                (&raw[..raw.len() - 1], Some(byte.to_ascii_lowercase()))
            }
            _ => (raw, None),
        };
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(Self::usage());
        }
        let value: u64 = digits.parse().map_err(|_| Self::usage())?;
        if value == 0 {
            return Err(Self::usage());
        }
        match suffix {
            Some(b'r') => Ok(GoalContinuationBudget::Turns(value)),
            Some(b't') | None => Ok(GoalContinuationBudget::Tokens(value)),
            // Decimal shorthand for token counts: k/m/b (case-insensitive).
            // checked_mul fails closed on overflow; zero was rejected above.
            Some(b'k' | b'm' | b'b') => {
                let multiplier: u64 = match suffix {
                    Some(b'k') => 1_000,
                    Some(b'm') => 1_000_000,
                    Some(b'b') => 1_000_000_000,
                    _ => unreachable!(),
                };
                value
                    .checked_mul(multiplier)
                    .map(GoalContinuationBudget::Tokens)
                    .ok_or_else(Self::usage)
            }
            Some(_) => Err(Self::usage()),
        }
    }

    pub fn unit(self) -> Option<GoalContinuationUnit> {
        match self {
            GoalContinuationBudget::Unlimited => None,
            GoalContinuationBudget::Tokens(_) => Some(GoalContinuationUnit::Tokens),
            GoalContinuationBudget::Turns(_) => Some(GoalContinuationUnit::Turns),
        }
    }

    pub fn total(self) -> Option<u64> {
        match self {
            GoalContinuationBudget::Unlimited => None,
            GoalContinuationBudget::Tokens(value) | GoalContinuationBudget::Turns(value) => {
                Some(value)
            }
        }
    }

    fn usage() -> String {
        "goal continuation budget must be a positive integer (tokens) with optional k/m/b shorthand or t suffix, or `<n>r` (automatic turns), e.g. 100000, 100000t, 500m, 2b, or 10r".to_owned()
    }
}

/// `get_goal` output: every existing snapshot field unchanged, plus the
/// live continuation projection as one extra `continuation` key. CAS and
/// the no-goal message semantics are untouched.
pub fn goal_snapshot_with_continuation_json(
    goal: &GoalSnapshot,
    continuation: &GoalContinuation,
) -> String {
    let mut value = match serde_json::to_value(goal) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => return goal_snapshot_json(goal),
    };
    value.insert(
        "continuation".into(),
        serde_json::to_value(continuation).unwrap_or(serde_json::Value::Null),
    );
    serde_json::to_string_pretty(&serde_json::Value::Object(value))
        .unwrap_or_else(|_| goal_projection_text(goal))
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum AgentEvent {
    /// A prompt accepted while the runner is busy. Transient UI projection;
    /// kept in the in-memory event log for attach replay, but never persisted
    /// as a `SessionEntry`.
    PromptQueued(String),
    /// The runner consumed the oldest queued prompt. Transient UI projection.
    PromptConsumed,
    /// A committed user prompt. `images` carries only content-hash references
    /// (`ImagePart`), never bytes; it is omitted when empty so text-only
    /// payloads stay byte-identical to the historical shape.
    UserPrompt {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImagePart>,
        /// Audio attachments as content-hash references (`AudioPart`), never
        /// bytes; omitted when empty like `images`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        audios: Vec<AudioPart>,
        /// Video references (`VideoPart`), omitted when empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        videos: Vec<crate::video::VideoPart>,
    },
    AssistantText(String),
    AssistantDelta(String),
    ReasoningDelta(String),
    ToolCall {
        name: String,
        arguments: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
    },
    ToolResult {
        is_error: bool,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImagePart>,
        /// Audio attachments as content-hash references (`AudioPart`), never
        /// bytes; omitted when empty so text/image-only payloads keep their
        /// historical shape.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        audios: Vec<AudioPart>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
    },
    /// A durable, model-facing system notice (background completion or task
    /// report). Fresh background ingress commits it as a `SessionEntry::Notice`,
    /// puts it in provider context, and requests one regular runner reaction.
    /// Replayed entries only rebuild the display and never wake a model turn.
    Notice(String),
    /// Non-persisted UI projection, retained only in the in-memory event log
    /// for same-process late attach and never added to model context.
    Display(String),
    /// A turn failed. Recorded even when no frontend is attached.
    Error(String),
    /// Emitted on the turn boundary when a background task's completion is
    /// folded into the model context as a `[background task N completed]`
    /// message. Not part of the session event log.
    BackgroundCompleted {
        id: u64,
        output: String,
        label: Option<String>,
        /// Trace metadata (start/duration/exit/status/kind); all `None` on
        /// legacy events.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancellation_source: Option<CancellationSource>,
        /// See [`SessionEntry::BackgroundCompletion::archived_only`]: the
        /// frontends use it to keep a main-session report out of the chat
        /// while still updating the panel; `false` renders as before.
        #[serde(default, skip_serializing_if = "is_false")]
        archived_only: bool,
    },
    /// A structured background completion notice for TUI scrollback display.
    /// Unlike `BackgroundCompleted` (the transient arrival/drain signal),
    /// this is fanned out to observers and persisted as a
    /// `SessionEntry::BackgroundCompletion`. The TUI renders it once as a
    /// dim line; the model sees the full text via `context()`.
    BackgroundCompletionNotice {
        id: u64,
        output: String,
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancellation_source: Option<CancellationSource>,
        /// See [`SessionEntry::BackgroundCompletion::archived_only`].
        #[serde(default, skip_serializing_if = "is_false")]
        archived_only: bool,
    },
    Usage {
        /// Input tokens of the most recent regular turn, approximating the
        /// context window currently in use. Compaction calls do not refresh
        /// this (their input is the pre-compaction context).
        context_input: u64,
        /// Configured model context window in tokens (`None` when the model
        /// profile did not set one); lets clients render a usage percentage.
        context_window: Option<u64>,
        /// Cumulative tokens for this process.
        session: Usage,
    },
    /// A goal snapshot update was durably committed (`None` = cleared).
    /// Rendered by the TUI/web as a Notice line + GoalBar refresh; not a
    /// user prompt.
    GoalUpdated {
        goal: Option<GoalSnapshot>,
    },
    /// The live Goal continuation driver changed state, remaining balance
    /// or stop reason. Presentation only (in-memory log + live subscribers);
    /// the web SSE payload is the continuation object itself.
    GoalContinuation {
        continuation: GoalContinuation,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelDeltaKind {
    Content,
    Reasoning,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Provider-reported cache-hit prompt tokens (DeepSeek
    /// `prompt_cache_hit_tokens` / OpenAI `input_tokens_details.cached_tokens`);
    /// `None` on providers that don't report them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_tokens: Option<u64>,
    /// Provider-reported cache-miss prompt tokens (DeepSeek
    /// `prompt_cache_miss_tokens`); `None` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_miss_tokens: Option<u64>,
    /// Provider-reported reasoning token count (DeepSeek/OpenAI
    /// `completion_tokens_details.reasoning_tokens`). Only the COUNT is
    /// kept — reasoning text is never persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Provider finish reason (enum string, e.g. "stop" | "length" |
    /// "tool_calls"); absent when the provider stream doesn't carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

/// Structured trace metadata of a finished background task, carried
/// end-to-end from the registry completion through the transient
/// [`AgentEvent::BackgroundCompleted`] (and the durable-commit notice
/// [`AgentEvent::BackgroundCompletionNotice`]) to the persisted
/// [`SessionEntry::BackgroundCompletion`]. All fields optional: legacy rows
/// and providers that don't report a field stay `None`, and serialization
/// omits them (serde default + skip), so old persisted JSON and the SSE
/// wire stay valid.
/// Who explicitly cancelled a background task. Absent means the task did not
/// have a recorded explicit cancellation (including all legacy entries).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationSource {
    User,
    Agent,
    System,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTrace {
    /// Epoch milliseconds at task start (`None` on legacy events/rows).
    pub started_at_ms: Option<u64>,
    /// Wall duration in milliseconds.
    pub duration_ms: Option<u64>,
    /// Process exit code (`None` for delegates and signal-killed tasks).
    pub exit_code: Option<i32>,
    /// Terminating signal (bash tasks killed by a signal, e.g. "SIGTERM").
    pub signal: Option<String>,
    /// "completed" | "failed" | "killed".
    pub status: Option<String>,
    /// "bash" | "delegate".
    pub kind: Option<String>,
    /// Who explicitly cancelled the task; absent for normal exits, startup
    /// failures, and legacy persisted entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation_source: Option<CancellationSource>,
}

/// One entry in the append-only session history. The model context is
/// derived from the history: the latest compaction summary plus everything
/// after it. Older entries stay persisted for display/audit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEntry {
    Message {
        message: Message,
    },
    Compaction {
        summary: String,
        /// The recent tail kept verbatim for the model context; not rendered
        /// again in the TUI (it duplicates messages already before this
        /// entry).
        retained: Vec<Message>,
        /// Provenance of the current prompt inside `retained`: the index of
        /// the LAST actual user message in the retained tail, or `None` when
        /// that tail holds no actual user at all (a long tool loop, a
        /// prompt-only prefix, a subagent window), or for compactions
        /// persisted before this field existed (the projection then falls
        /// back to the first user-shaped retained message unless
        /// `no_current_prompt` forbids it). Written by
        /// `prepare_compaction` from the context items' actual-user
        /// provenance and read back on resume, so the retained projection
        /// never has to guess which retained message is the current prompt.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_prompt_at: Option<usize>,
        /// Distinguishes "known to contain NO current prompt" from "legacy
        /// provenance absent": set true whenever the retained tail carries no
        /// actual user (always alongside `current_prompt_at: None`), so the
        /// resume projection never falls back to the first user-shaped
        /// retained message — a retained background completion must not be
        /// misread as the current prompt. `false` (legacy compactions
        /// persisted before this field existed) keeps the user-shaped
        /// fallback.
        #[serde(default, skip_serializing_if = "is_false")]
        no_current_prompt: bool,
    },
    /// A system-injected notice (background completion, task-kill report)
    /// rendered in the TUI as a dim line and surfaced to the model as a
    /// user message.
    Notice {
        text: String,
    },
    /// A structured background completion entry. Persisted in the session
    /// log with the full output. The TUI renders a truncated preview; the
    /// provider REQUEST copy bounds the output (UTF-8-safe head+tail plus a
    /// session-local `read_output` ref, see
    /// [`crate::output_receipt`]) so an oversized completion can never
    /// blow up the provider context — the persisted entry stays full.
    /// Backwards-compatible: old `Notice` entries are read without guessing
    /// string prefixes.
    BackgroundCompletion {
        id: u64,
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Trace metadata (epoch-ms start, wall duration, exit code,
        /// terminating signal, "completed"|"failed"|"killed", and
        /// "bash"|"delegate"). All optional: legacy rows persisted before
        /// these fields existed deserialize with them `None` (serde
        /// default) and serialize without them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        /// Who explicitly cancelled the task; absent for normal exits and
        /// entries persisted before cancellation provenance existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancellation_source: Option<CancellationSource>,
        /// INTERNAL delivery marker (never a caller parameter): `true` means
        /// this completion is archive/panel material only — the main
        /// session's model learns about it through the one batched Notice an
        /// idle turn commits, never through the report itself. `false`
        /// (default, and every legacy row) keeps the original behavior: the
        /// report enters the next provider request. It is per-ENTRY, so an
        /// upgrade never retroactively hides reports that were already
        /// delivered, and subagents are simply never marked.
        #[serde(default, skip_serializing_if = "is_false")]
        archived_only: bool,
    },
    /// A new session forked from an existing one (provenance only; never
    /// sent to the provider). Two marker generations share this shape:
    ///
    /// - **Legacy** (`at: Some(n)`): `source` is the logical parent session
    ///   and `n` is the 1-based count of its RESOLVED entries the child
    ///   inherits positionally. Kept for old rows and for decoding; the
    ///   loader selects it by the presence of `at`.
    /// - **Pinned** (`at: None`): `source` is the session that PHYSICALLY
    ///   stores the cut entry (an ancestor when the cut lies in an inherited
    ///   prefix) and `seq`/`event_time` pin that exact row. The loader
    ///   selects it by the absence of `at`; a missing `seq` fails closed.
    ForkedFrom {
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event_time: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<i64>,
    },
    /// A harness error (provider/model call failure, compaction failure,
    /// image rejection, termination reason). Durable for resume / late
    /// attach audit only: `Agent::context` filters this variant, so it
    /// never reaches the provider. Old sessions without this variant load
    /// naturally (serde payload is additive).
    Error {
        text: String,
    },
    /// A goal snapshot update: the COMPLETE latest snapshot (`goal: None`
    /// is the clear tombstone). Append-only; every update bumps
    /// `goal.revision`, and the latest entry wins on resume/fork.
    GoalUpdated {
        goal: Option<GoalSnapshot>,
    },
    /// Minimal persisted fact of the live-only Goal continuation driver.
    /// Never projected into model context, never bumps the goal revision,
    /// and a fork only folds its OWN rows (after its `ForkedFrom` marker),
    /// so a child never inherits a parent's continuation permission. The
    /// runner appends it only on arming/stopping transitions — never per
    /// provider request. After a restart an `armed` row is read as
    /// `stopped` ("interrupted by restart"): a restart never re-executes.
    GoalContinuation {
        continuation: GoalContinuation,
    },
}

impl From<Message> for SessionEntry {
    fn from(message: Message) -> Self {
        Self::Message { message }
    }
}

impl SessionEntry {
    /// The dim provenance line a `ForkedFrom` marker replays as (TUI
    /// scrollback and the replayed `AgentEvent::Display`), so the two
    /// projections can never drift. `None` for every other variant.
    pub(crate) fn forked_from_text(&self) -> Option<String> {
        let Self::ForkedFrom {
            source, at, seq, ..
        } = self
        else {
            return None;
        };
        Some(match (at, seq) {
            (Some(at), _) => format!("forked from {source} at entry {at}"),
            (None, Some(seq)) => format!("forked from {source} at seq {seq}"),
            (None, None) => format!("forked from {source}"),
        })
    }
}

/// `skip_serializing_if` helper for the `no_current_prompt` marker: false
/// (legacy) compactions keep the old wire shape (no field), so persisted
/// sessions and the history-response JSON are unchanged.
fn is_false(value: &bool) -> bool {
    !*value
}

/// True for entries that end a completed turn: an assistant message with no
/// pending tool calls, or a compaction. Forking may only cut the history at
/// such a boundary, so the forked session never starts mid-turn.
/// `pub(crate)` because the Web fork-candidates endpoint (`src/server.rs`)
/// lists exactly these positions so the frontend only ever forks at a
/// boundary.
pub(crate) fn is_turn_boundary(entry: &SessionEntry) -> bool {
    matches!(entry, SessionEntry::Compaction { .. })
        || matches!(
            entry,
            SessionEntry::Message {
                message: Message::Assistant(assistant),
            } if assistant.tool_calls.is_empty()
        )
}

/// The history prefix a fork keeps: `entries[0..=boundary]`, where
/// `boundary` is the last completed-turn boundary when `at` is None, or
/// exactly `at - 1` (1-based, inclusive) when `at` is given. Trailing
/// `Notice` / `BackgroundCompletion` / `ForkedFrom` entries after the
/// boundary are dropped.
///
/// Errors (returned as plain strings, model-facing style):
/// - empty session, or no completed turn to fork at;
/// - `at` out of range (1-based, so 0 is rejected too);
/// - `at` pointing at an entry that is not a turn boundary.
pub fn fork_prefix(
    entries: &[SessionEntry],
    at: Option<usize>,
) -> Result<Vec<SessionEntry>, String> {
    if entries.is_empty() {
        return Err("no completed turn in session".into());
    }
    let boundary = match at {
        Some(n) => {
            if n == 0 || n > entries.len() {
                return Err(format!(
                    "fork point {n} is out of range: session has {} entries",
                    entries.len()
                ));
            }
            n - 1
        }
        None => match entries.iter().rposition(is_turn_boundary) {
            Some(index) => index,
            None => return Err("no completed turn in session".into()),
        },
    };
    if at.is_some() && !is_turn_boundary(&entries[boundary]) {
        return Err(format!(
            "fork point {} is not a turn boundary \
             (an assistant message with no pending tool calls, or a compaction)",
            at.unwrap_or(0)
        ));
    }
    Ok(entries[..=boundary].to_vec())
}

/// [`fork_prefix`] plus the completed-turn proof a delegate fork requires:
/// the prefix's provider projection must end with an assistant message that
/// has no pending tool calls, and repairing its tool-call pairing must not
/// introduce a synthetic `[turn interrupted …]` result the parent never had.
/// A compaction is only accepted as the cut when its retained projection
/// proves the same thing.
pub(crate) fn fork_prefix_complete(
    entries: &[SessionEntry],
    at: Option<usize>,
) -> Result<Vec<SessionEntry>, String> {
    const MID_TURN: &str = "cannot fork mid-turn; wait for the current turn to finish";
    let prefix = fork_prefix(entries, at)?;
    let locations = vec![None; prefix.len()];
    let items = Agent::history_items(&prefix, &locations, None);
    let messages: Vec<Message> = items.iter().map(|item| item.message.clone()).collect();
    let repaired: Vec<Message> = repair_item_pairs(items)
        .into_iter()
        .map(|item| item.message)
        .collect();
    // Repairing must never INTRODUCE a synthetic `[turn interrupted …]`
    // result the parent never had. A synthetic placeholder already present in
    // the prefix may be dropped when its real result landed later (the
    // compaction race `repair_item_pairs` documents); that is not a fabricated
    // result and keeps the child's request identical to the parent's.
    let synthetic = |message: &Message| {
        matches!(
            message,
            Message::Tool {
                synthetic: true,
                ..
            }
        )
    };
    let mut original_synthetic: Vec<&Message> = messages
        .iter()
        .filter(|message| synthetic(message))
        .collect();
    for message in repaired.iter().filter(|message| synthetic(message)) {
        match original_synthetic
            .iter()
            .position(|candidate| *candidate == message)
        {
            Some(index) => {
                original_synthetic.remove(index);
            }
            None => return Err(MID_TURN.into()),
        }
    }
    if !matches!(
        messages.last(),
        Some(Message::Assistant(assistant)) if assistant.tool_calls.is_empty()
    ) {
        return Err(MID_TURN.into());
    }
    Ok(prefix)
}

/// Token accounting for one provider call, if the provider reports it.

#[async_trait]
pub trait Model: Send {
    /// Bind a stable routing identity for requests belonging to one session.
    fn set_request_session_id(&mut self, _id: &str) {}

    #[must_use = "model completion results must be handled"]
    async fn complete(
        &mut self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)>;

    /// Complete one provider request carrying the Agent's structured
    /// `has_static_prefix` marker (`Agent::context_prefix.is_some()`). The
    /// full message list is passed unchanged to `complete` by default, so
    /// Chat and scripted/test models keep the exact existing stream; only a
    /// transport with an explicit static-prefix slot overrides this.
    #[must_use = "model completion results must be handled"]
    async fn complete_with_prefix(
        &mut self,
        messages: &[Message],
        tools: &[ToolSpec],
        _has_static_prefix: bool,
        on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.complete(messages, tools, on_delta).await
    }

    /// Display name for the UI (e.g. input-box label). Defaults to "?".
    fn name(&self) -> &str {
        "?"
    }

    /// Whether the model accepts image input. Used to gate read_image's
    /// image attachment before it enters history.
    fn supports_vision(&self) -> bool {
        false
    }

    /// Whether this model's wire can carry user `input_audio` parts. True
    /// only for the Responses/Codex wire; the Chat Completions wire has no
    /// audio support here. This is a protocol property, never inferred from
    /// a model or profile name.
    fn supports_audio(&self) -> bool {
        false
    }

    /// Ordered image references the provider wire ACTUALLY carried for the
    /// last successful [`Self::complete`] made with `messages`: only images
    /// whose store file loaded and were encoded as image parts, in wire
    /// order. A missing file degrades to a text placeholder on the wire and
    /// is not listed. The agent hands this list to tools as the request's
    /// fixed image numbering. Default: the ordered request copy, correct for
    /// scripted/test models that do not assemble a wire; real wires override
    /// it with the list recorded during assembly.
    fn wire_request_images(&self, messages: &[Message]) -> Vec<ImagePart> {
        ordered_request_images(messages)
    }

    /// Whether this model's wire opts into the LOCAL Codex image budget in
    /// the auto-compaction decision. True only for the ChatGPT Codex
    /// subscription wire (an explicit per-wire opt-in, never inferred from a
    /// model or profile name): its prompt images are prepared/downscaled
    /// into 32px patches, and the reported `input_tokens` of a request does
    /// not cover images added AFTER it. Default: false — provider usage
    /// alone drives the 80% auto-compaction threshold. Provider-reported
    /// usage is never modified by this flag; it only adds an estimate on
    /// top of the decision threshold.
    fn uses_codex_image_budget(&self) -> bool {
        false
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    #[must_use = "tool execution results must be handled"]
    async fn execute(&self, arguments: Value) -> Result<ToolOutput, String>;
    /// [`Self::execute`] plus the ordered image references ([`ImagePart`]:
    /// hash + MIME only, no bytes or message content) of the provider request
    /// that produced this call, in message order. The slice is fixed for the
    /// whole sibling batch: it never grows with images produced by sibling
    /// tool results in the current round. Default: ignore the images and call
    /// [`Self::execute`], so tools that do not consume images need no change.
    #[must_use = "tool execution results must be handled"]
    async fn execute_with_images(
        &self,
        arguments: Value,
        _images: &[ImagePart],
    ) -> Result<ToolOutput, String> {
        self.execute(arguments).await
    }
    /// [`Self::execute_with_images`] plus the ordered video references of the
    /// provider request that produced this call, in the SAME 1-based
    /// numbering as the request-copy video hint (an immutable snapshot fixed
    /// for the whole sibling batch). Tools must authorize a `video:N`
    /// argument against this slice, never by re-parsing message text.
    /// Default: ignore videos and call [`Self::execute_with_images`].
    #[must_use = "tool execution results must be handled"]
    async fn execute_with_media(
        &self,
        arguments: Value,
        images: &[ImagePart],
        _videos: &[crate::video::VideoPart],
    ) -> Result<ToolOutput, String> {
        self.execute_with_images(arguments, images).await
    }
    /// Whether this tool produces image attachments and is therefore only
    /// available when the current model accepts image input.
    /// `Agent::tool_specs` hides such tools from unsupported models and
    /// tool execution rejects a call before the tool body can run.
    fn requires_vision(&self) -> bool {
        false
    }
    /// Whether this tool produces native audio attachments and is therefore
    /// only available when the current model profile enables audio input.
    /// `Agent::tool_specs` hides such tools from unsupported models and
    /// tool execution rejects a call before the tool body can read anything.
    fn requires_audio(&self) -> bool {
        false
    }
    fn set_event_sender(&mut self, _sender: mpsc::UnboundedSender<AgentEvent>) {}
    /// Bind this tool to the live session that owns the agent. Tools that
    /// route live work may retain this endpoint; normal tools ignore it.
    fn set_session_handle(&mut self, _session_id: &str, _handle: crate::runner::SessionHandle) {}
    /// True when the tool already delivers background completions through a
    /// channel of its own (e.g. bound to a shared registry); Agent::new
    /// leaves such tools alone.
    fn has_event_sender(&self) -> bool {
        false
    }
    /// Called once at the start of each true turn (fresh/queued user prompt,
    /// idle background-completion follow-up, direct `Agent::run` call) so
    /// per-turn tool state can reset. Never called mid-model-round,
    /// mid-tool-batch, or around manual/auto compaction. Default: no-op.
    fn on_turn_start(&mut self) {}
}

pub(crate) struct RoundOutput {
    pub(crate) assistant: AssistantMessage,
    pub(crate) usage: Option<Usage>,
    pub(crate) produced_content_delta: bool,
}

pub(crate) struct CompactionOutput {
    pub(crate) entry: SessionEntry,
    pub(crate) summary: String,
    pub(crate) usage: Option<Usage>,
}

/// One provider-context message plus the metadata the bounded projection
/// needs: the source entry's located key (when one exists), the eligible
/// field, the never-bounded message prefix, and whether the message is an
/// actual user message (the CURRENT one is always kept full).
struct ContextItem {
    message: Message,
    /// Leading text of `message` that is never bounded (e.g. the
    /// `[background task N completed]` header); the field starts at
    /// `message.content[prefix.len()..]`. Empty for plain messages.
    prefix: String,
    /// Located key of the persisted source entry (`None` for legacy/
    /// test in-memory entries and synthesized messages — such fields stay
    /// full).
    location: Option<EntryLocation>,
    /// The field to bound; `None` derives from the message kind (user /
    /// assistant / tool content). System messages are never bounded.
    field: Option<FieldId>,
    /// The FULL field byte length the receipt must bind. `None` = the
    /// field is exactly this message's own content (`text.len()`); for a
    /// message inside a compaction's retained tail, the receipt binds the
    /// whole persisted `compaction_retained` array length (what
    /// `read_output` returns).
    field_total: Option<usize>,
    /// True for real `Message::User` history entries (NOT background
    /// completion / notice projections). Used as compaction provenance: the
    /// last actual-user item inside the retained tail is the current prompt.
    actual_user: bool,
    /// Never bound (the newest `read_output` page the model asked for).
    keep_full: bool,
    /// Whether the provider REQUEST copy may contain this item yet. False
    /// only for a deferred background completion that no batch marker proves
    /// delivered; the canonical context (compaction input, transcript) keeps
    /// the item regardless.
    model_visible: bool,
}

impl ContextItem {
    fn system(message: Message) -> Self {
        Self {
            message,
            prefix: String::new(),
            location: None,
            field: None,
            field_total: None,
            actual_user: false,
            keep_full: false,
            model_visible: true,
        }
    }
}

/// `(entries, locations, next_before_seq, next_older_session, history_start,
/// history_end, returned_boundaries)`: `next_older_session` names the session
/// that owns the cursor when the older AUDIT rows live in a fork ANCESTOR
/// (`None` = this session). `history_start` is the first DISPLAY index of the
/// selection and `history_end` the frozen logical end (`history.len()`, not the
/// last selected row), so `returned_boundaries` maps every logical boundary in
/// `history_start..=history_end` — trailing unselected rows included.
type WebHeadPage = (
    Vec<SessionEntry>,
    Vec<Option<EntryLocation>>,
    Option<i64>,
    Option<String>,
    usize,
    usize,
    Vec<usize>,
);

pub struct Agent {
    model: Box<dyn Model>,
    request_session_id: Option<String>,
    tools: Vec<Box<dyn Tool>>,
    history: Vec<SessionEntry>,
    event_handler: Option<Box<dyn FnMut(AgentEvent) + Send>>,
    max_tool_rounds: Option<usize>,
    background_receiver: mpsc::UnboundedReceiver<AgentEvent>,
    /// The ingress half of `background_receiver`, kept so a runner-owned
    /// producer (the PR watcher) can deliver an `AgentEvent::Notice` through
    /// the existing background path instead of a separate command channel.
    background_sender: mpsc::UnboundedSender<AgentEvent>,
    pending_background: VecDeque<SessionEntry>,
    subscriber: Option<mpsc::UnboundedSender<AgentEvent>>,
    /// Long-lived session sinks (e.g. a TUI view). Unlike
    /// `event_handler` and `subscriber` (per-turn), these survive across
    /// turns and receive every emitted event. Sinks are dropped once their
    /// session handle is gone.
    running_background: HashSet<u64>,
    session_input_tokens: u64,
    session_output_tokens: u64,
    /// Input tokens reported by the most recent successfully completed
    /// regular provider request. `None` is distinct from a real zero.
    last_context_input: Option<u64>,
    /// Legacy/UI baseline for Usage events. Unlike the strict observation,
    /// a missing regular usage report does not erase the displayed baseline.
    last_observed_context_input: u64,
    /// Maximum context window in tokens. When set, triggers auto-compaction
    /// whenever the known regular context input exceeds 80% of this value.
    context_window: Option<u64>,
    /// Set to true when auto-compact fires. Reset to false when
    /// record_usage reports context below 80% of the window.
    auto_compacted: bool,
    /// Workspace and server instructions prepended to every model call.
    /// Not persisted in sessions.
    context_prefix: Option<String>,
    /// Role-derived directive injected into compacted summary projections.
    /// Not persisted in sessions.
    compaction_reminder: Option<String>,
    /// Latest goal snapshot, folded from the append-only history
    /// (GoalUpdated entries). Projected into every provider context, so it
    /// survives compaction and resume.
    goal: Option<GoalSnapshot>,
    /// Whether the NEWEST GoalUpdated entry is a clear tombstone. Distinguishes
    /// "never set" from "cleared", so the provider context can override a
    /// stale compaction summary that still mentions the old goal.
    goal_cleared: bool,
    /// Goal continuation fact restored from the store for a head-only resume
    /// (it may precede the newest compaction and be absent from the loaded
    /// head). Stop-display state only: the runner never derives permission
    /// from it, so a restart can never re-authorize the driver. `Some(off)`
    /// means "restored, no own persisted fact"; `None` = no projection was
    /// supplied and the runner folds its own history rows instead.
    goal_continuation_projection: Option<GoalContinuation>,
    /// Exact physical located keys of the persisted history, aligned 1:1
    /// with `history` (`None` = the entry has no located key: legacy/test
    /// in-memory entries, entries pushed without a location).
    entry_locations: Vec<Option<EntryLocation>>,
    /// Number of LEADING history entries inherited read-only from a
    /// zero-copy fork source ([`crate::session_store::SessionStore::load_fork_located`]).
    /// They are never persisted in this session, so compaction must not copy
    /// them into a `Compaction.retained` snapshot (see
    /// [`Self::set_inherited_prefix`]). Zero for every ordinary session and
    /// for the copy-based forks written by older builds.
    inherited: usize,
    /// Where the OLDER audit rows of that inherited prefix live
    /// ([`Self::set_older_route`]): the owning session and its paging
    /// position. Kept separate from the model context, which never replays
    /// them alongside their compaction summary.
    older_route: Option<(String, i64)>,
    /// The session kind for compaction (see [`CompactionMode`]). Set by the
    /// caller — never inferred from the history. Both variants now select
    /// the same bounded tail; the field is kept for API compatibility.
    compaction_mode: CompactionMode,
    /// Image hashes omitted from provider REQUEST COPIES after a live
    /// image-related rejection (see [`Self::omit_rejected_images`]).
    /// Transient request-layer state: never persisted, never reconstructed
    /// from history, and cleared only when the model is replaced
    /// ([`Self::set_model`]).
    omitted_images: HashSet<String>,
    /// Ordered image references of the request that produced the current
    /// tool-call batch: the images [`Model::wire_request_images`] reports the
    /// provider wire actually carried, or the ordered request copy for
    /// scripted/test models. A fixed snapshot for the whole sibling batch:
    /// refreshed only after a successful model response carrying tool calls —
    /// never from history and never grown by this batch's own tool results.
    /// Transient request-layer state, never persisted.
    request_images: Vec<ImagePart>,
    /// Ordered video references of the request that produced the current
    /// tool-call batch: the SAME numbering snapshot the request-copy hint
    /// named (1-based, message order). Fixed for the whole sibling batch,
    /// never grown by this batch's tool results and never parsed from text.
    request_videos: Vec<crate::video::VideoPart>,
    /// Main-session deferred background delivery: an ordinary completion is
    /// persisted and shown immediately (task panel / transcript / archive)
    /// but NEVER enters the provider context — the model reads it through
    /// the one batched `Notice` summary an idle turn commits. Subagents and
    /// btw forks keep the immediate behavior and never set this.
    deferred_background_delivery: bool,
    /// In-memory cursor over the completions already summarized by a batch
    /// Notice (never persisted: a restart does not re-report, and the full
    /// text stays readable through `history`/`read_output`).
    background_reported_upto: usize,
    /// Ordered image references (`ImagePart` refs only, never bytes) carried
    /// by the last regular provider request whose usage is
    /// `last_context_input` — the baseline of the Codex image budget.
    /// `None` = no provider-input baseline exists yet (fresh, restored,
    /// model switched, or that request reported no usage), so the local
    /// image estimate contributes 0 rather than guessing. Transient,
    /// never persisted.
    last_input_images: Option<Vec<ImagePart>>,
    /// Images of the in-flight regular request, captured by
    /// [`Self::complete_round_omitting`] right before the model call (i.e.
    /// after the request-copy transforms that decide which images are
    /// actually sent). Promoted to `last_input_images` when the round's
    /// usage is recorded with `refresh_context = true`. Transient.
    round_request_images: Option<Vec<ImagePart>>,
    /// Test-only image-store override for the Codex image budget.
    /// Production resolves the global content-addressed image cache lazily
    /// through [`image_store_dir`] — the same default the Codex wire uses.
    #[cfg(test)]
    image_store_override: Option<PathBuf>,
}

impl Agent {
    pub fn new(model: Box<dyn Model>, mut tools: Vec<Box<dyn Tool>>) -> Self {
        let (background_sender, background_receiver) = mpsc::unbounded_channel();
        for tool in &mut tools {
            // A tool may own an explicit sink (notably a Bash facade). Such
            // completions retain the session that spawned them.
            if !tool.has_event_sender() {
                tool.set_event_sender(background_sender.clone());
            }
        }
        Self {
            model,
            request_session_id: None,
            tools,
            history: Vec::new(),
            event_handler: None,
            max_tool_rounds: None,
            background_receiver,
            background_sender,
            pending_background: VecDeque::new(),
            subscriber: None,
            running_background: HashSet::new(),
            session_input_tokens: 0,
            session_output_tokens: 0,
            last_context_input: None,
            last_observed_context_input: 0,
            context_window: None,
            auto_compacted: false,
            context_prefix: None,
            compaction_reminder: None,
            goal: None,
            goal_cleared: false,
            goal_continuation_projection: None,
            entry_locations: Vec::new(),
            inherited: 0,
            older_route: None,
            compaction_mode: CompactionMode::Main,
            omitted_images: HashSet::new(),
            request_images: Vec::new(),
            request_videos: Vec::new(),
            deferred_background_delivery: false,
            background_reported_upto: 0,
            last_input_images: None,
            round_request_images: None,
            #[cfg(test)]
            image_store_override: None,
        }
    }

    /// Enable main-session deferred background delivery (see the field docs).
    /// The session factory sets it for the main agent only: delegated
    /// subagents, btw forks and one-shot children keep the immediate
    /// behavior their `FinishWhenIdle` contract depends on.
    pub fn with_deferred_background_delivery(mut self) -> Self {
        self.deferred_background_delivery = true;
        self.reset_background_reporting();
        self
    }

    /// Forget the batch cursor on (re)load: a restarted session does not
    /// re-report old completions — their full text stays readable through
    /// `history`/`read_output`.
    fn reset_background_reporting(&mut self) {
        self.background_reported_upto = self.history.len();
    }

    /// The one batched, model-facing summary of every completion this session
    /// has shown but not yet reported: id + label (+ delegate child session
    /// id), a short preview, and the `read_output` ref that pages the FULL
    /// persisted report. It never claims a test result or a success.
    pub(crate) fn background_batch_notice(&self) -> Option<String> {
        if !self.deferred_background_delivery {
            return None;
        }
        let mut lines: Vec<String> = Vec::new();
        for (offset, entry) in self.history[self.background_reported_upto.min(self.history.len())..]
            .iter()
            .enumerate()
        {
            let SessionEntry::BackgroundCompletion {
                id,
                output,
                label,
                kind,
                archived_only: true,
                ..
            } = entry
            else {
                continue;
            };
            if lines.is_empty() {
                lines.push("[background completions delivered as a batch]".to_owned());
                lines.push(
                    "Full reports are persisted in this session (panel + transcript); read one \
                     with the `read_output` ref below or with the `history` tool."
                        .to_owned(),
                );
            }
            let tag = background_session_tag(kind.as_deref(), output).unwrap_or_default();
            let title = match label.as_ref().map(|l| l.trim()).filter(|l| !l.is_empty()) {
                Some(label) => format!(" #{id} {label}{tag}"),
                None => format!(" #{id}{tag}"),
            };
            lines.push(format!("-{title}"));
            let index = self.background_reported_upto + offset;
            match self
                .entry_locations
                .get(index)
                .and_then(|location| location.as_ref())
            {
                Some(location) => {
                    let receipt = crate::output_receipt::issue_direct(location, FieldId::BgOutput);
                    lines.push(
                        "  preview (bounded; read the full report before judging the outcome):"
                            .to_string(),
                    );
                    lines.push(format!("  {}", bounded_preview(output)));
                    lines.push(format!("  full report: read_output ref={receipt}"));
                }
                // No located key (legacy/in-memory): nothing pages the report,
                // so say where the text lives instead of pointing nowhere.
                None => lines.push(format!(
                    "  full report: {} bytes persisted in this session (history entry)",
                    output.len()
                )),
            }
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// The batch Notice was committed: those completions are reported.
    pub(crate) fn mark_background_reported(&mut self) {
        self.background_reported_upto = self.history.len();
    }

    /// A clone of the ingress this agent's tools use for background events.
    /// A runner-owned producer (the PR watcher) uses it to deliver a durable
    /// `AgentEvent::Notice` through the existing background path: the agent
    /// persists one `SessionEntry::Notice` and arms one reaction turn.
    pub(crate) fn background_sender(&self) -> mpsc::UnboundedSender<AgentEvent> {
        self.background_sender.clone()
    }

    /// Set the compaction mode explicitly (see [`CompactionMode`]). Main by
    /// default; delegated subagents call this with `SingleTask`. The mode
    /// must come from the caller's session kind, never from a heuristic on
    /// the history contents.
    pub fn with_compaction_mode(mut self, mode: CompactionMode) -> Self {
        self.compaction_mode = mode;
        self
    }

    /// Extra system context prepended to every model call. Not persisted in
    /// sessions.
    pub fn set_context_prefix(&mut self, prefix: String) {
        self.context_prefix = Some(prefix);
    }

    pub(crate) fn context_prefix(&self) -> Option<&str> {
        self.context_prefix.as_deref()
    }

    pub(crate) fn compaction_reminder_text(&self) -> Option<&str> {
        self.compaction_reminder.as_deref()
    }

    /// Install a role-derived directive for compacted summary projections.
    /// Not persisted in sessions.
    pub fn set_compaction_reminder(&mut self, text: String) {
        self.compaction_reminder = Some(text);
    }

    /// Cap the number of tool-call rounds per turn. None (the default) means
    /// unlimited: a turn runs until the model stops calling tools.
    pub fn max_tool_rounds(mut self, rounds: usize) -> Self {
        self.max_tool_rounds = Some(rounds);
        self
    }

    /// Set the context window (token count). When set, the agent
    /// auto-compacts when usage exceeds 80% of this value.
    pub fn set_context_window(&mut self, window: u64) {
        self.context_window = Some(window);
    }

    /// Bind the stable request identity for this agent's session.
    pub fn set_request_session_id(&mut self, id: String) {
        self.model.set_request_session_id(&id);
        self.request_session_id = Some(id);
    }

    /// Switch the session's model and context window at runtime (web/TUI
    /// `/model`). The replacement applies from the next model call on.
    /// Usage from the prior model is not a baseline for the new profile.
    pub fn set_model(&mut self, mut model: Box<dyn Model>, context_window: Option<u64>) {
        if let Some(id) = &self.request_session_id {
            model.set_request_session_id(id);
        }
        self.model = model;
        self.context_window = context_window;
        self.last_context_input = None;
        self.last_observed_context_input = 0;
        self.auto_compacted = false;
        // The Codex image-budget baseline belongs to the OLD model's wire:
        // a switch (to or from a `uses_codex_image_budget` model) starts
        // with no counted images, exactly like the usage baseline above.
        self.last_input_images = None;
        self.round_request_images = None;
        // A replacement model gets the untouched request again — including a
        // same-profile replacement. The omission set is live-session state,
        // never derived from history.
        self.omitted_images.clear();
    }

    /// Union the image hashes of a failed request into the live omission set
    /// (see [`Self::omit_rejected_images`]). Called by the runner after a
    /// qualifying image rejection; transient request-layer state only.
    pub(crate) fn omit_images(&mut self, hashes: impl IntoIterator<Item = String>) {
        self.omitted_images.extend(hashes);
    }

    /// Remove image references whose hash a live image rejection omitted from
    /// REQUEST COPIES (`Message::User` and `Message::Tool` alike), preserving
    /// text, tool call ids, and tool-result pairing. When anything was
    /// removed, exactly one synthetic user message explains the omission:
    /// `rejection` is the failure this request is the immediate retry of
    /// (its diagnostic is quoted), `None` means an ordinary request carrying
    /// cached omissions from an earlier rejection in this live session.
    ///
    /// The canonical [`Self::context`], history, `ContextItem` provenance,
    /// and persisted `retained` are never touched.
    fn omit_rejected_images(
        &self,
        messages: &mut Vec<Message>,
        rejection: Option<&ImageRejection>,
    ) -> bool {
        let mut removed = false;
        for message in messages.iter_mut() {
            let images = match message {
                Message::User { images, .. } | Message::Tool { images, .. } => images,
                Message::System { .. } | Message::Assistant(_) => continue,
            };
            let before = images.len();
            images.retain(|image| !self.omitted_images.contains(&image.hash));
            removed |= images.len() != before;
        }
        if !removed {
            return false;
        }
        let content = match rejection {
            Some(rejection) => image_recovery_text(rejection),
            None => CACHED_IMAGE_OMISSION_TEXT.into(),
        };
        messages.push(Message::User {
            content,
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        });
        true
    }

    /// Context usage from the most recent completed regular provider request.
    /// This is intentionally transient: resume begins unknown.
    pub(crate) fn context_usage(&self) -> (Option<u64>, Option<u64>) {
        (self.context_window, self.last_context_input)
    }

    /// Store used by the Codex image-budget estimate (the patch count reads
    /// the same content-addressed image cache the Codex wire prepares from).
    fn image_budget_store(&self) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(store) = &self.image_store_override {
            return Some(store.clone());
        }
        image_store_dir()
    }

    /// Pin a test image store for the Codex image-budget estimate (never
    /// called in production: the global `image_store_dir()` is used).
    #[cfg(test)]
    pub(crate) fn set_image_store_for_test(&mut self, store: PathBuf) {
        self.image_store_override = Some(store);
    }

    /// Ordered user/tool image references the NEXT provider request copy
    /// would carry: mirrors the request-copy transforms that decide which
    /// images are actually sent (a non-vision model strips every image;
    /// live-rejected omission hashes are skipped; undelivered items never
    /// reach the request; the output-receipt projection never bounds
    /// images).
    fn request_copy_images(&self) -> Vec<ImagePart> {
        if !self.model.supports_vision() {
            return Vec::new();
        }
        let mut images = Vec::new();
        for item in self.repaired_items() {
            if !item.model_visible {
                continue;
            }
            if let Message::User {
                images: attached, ..
            }
            | Message::Tool {
                images: attached, ..
            } = &item.message
            {
                images.extend(
                    attached
                        .iter()
                        .filter(|image| !self.omitted_images.contains(&image.hash))
                        .cloned(),
                );
            }
        }
        images
    }

    /// Codex image-budget tokens for user/tool images (including video
    /// frames) added AFTER the most recent provider input and therefore not
    /// covered by its reported `input_tokens`: the current request-image
    /// multiset minus the multiset that provider input carried. An image
    /// already counted in the baseline is never billed again, and a new
    /// occurrence is billed exactly once. Zero for a model without the local
    /// Codex image budget, and zero without a provider-input baseline
    /// (fresh/restored/model switched).
    fn pending_image_budget_tokens(&self) -> u64 {
        if !self.model.uses_codex_image_budget() {
            return 0;
        }
        let Some(counted) = self.last_input_images.as_deref() else {
            return 0;
        };
        let mut remaining: Vec<&ImagePart> = counted.iter().collect();
        let store = self.image_budget_store();
        let mut tokens = 0u64;
        for image in self.request_copy_images() {
            if let Some(index) = remaining.iter().position(|counted| **counted == image) {
                remaining.swap_remove(index);
            } else {
                tokens = tokens
                    .saturating_add(crate::tools::codex_image_tokens(store.as_deref(), &image));
            }
        }
        tokens
    }

    /// Context input used ONLY for the auto-compaction threshold decision:
    /// the provider-reported `last_context_input` (never altered — Usage
    /// events, persisted usage, and `context_usage()` keep the real number)
    /// plus, for a wire that opts into the local Codex image budget, the
    /// estimated patches of images added after that provider input. `None`
    /// while no regular provider usage is known.
    fn auto_compact_input(&self) -> Option<u64> {
        let input = self.last_context_input?;
        if !self.model.uses_codex_image_budget() {
            return Some(input);
        }
        Some(input.saturating_add(self.pending_image_budget_tokens()))
    }

    /// The current model's wire name ([`Model::name`]; the display name is
    /// only reachable on the concrete `ConfiguredModel` wrapper, not
    /// through the `dyn Model` seam). Used for token-usage accounting.
    pub(crate) fn model_name(&self) -> String {
        self.model.name().to_owned()
    }

    /// Whether the session's current model accepts image input. Non-vision
    /// models cannot consume image parts — the vision gate
    /// (`ensure_vision_supported`) would reject every later model call and
    /// lock the session — so the runner strips them from request copies
    /// (history keeps them) and rejects explicit `/image` prompts on such
    /// models.
    pub(crate) fn supports_vision(&self) -> bool {
        self.model.supports_vision()
    }

    /// Whether the session's current model's wire can carry user audio.
    /// Models without audio support get audio stripped from request copies
    /// (history keeps the references) and refuse explicit audio prompts.
    pub(crate) fn supports_audio(&self) -> bool {
        self.model.supports_audio()
    }

    /// Bind tools to the runner endpoint after that endpoint exists.
    pub fn set_session_handle(&mut self, session_id: &str, handle: crate::runner::SessionHandle) {
        for tool in &mut self.tools {
            tool.set_session_handle(session_id, handle.clone());
        }
    }

    pub fn set_event_handler(&mut self, handler: Box<dyn FnMut(AgentEvent) + Send>) {
        self.event_handler = Some(handler);
    }

    /// Per-true-turn tool hook: every tool's `on_turn_start` runs once at
    /// the start of a true turn (fresh user prompt, queued prompt, idle
    /// background-completion follow-up, direct `Agent::run` call) so
    /// per-turn tool state (e.g. the poll guard) resets. Never
    /// called mid-model-round, mid-tool-batch, or around manual/auto
    /// compaction.
    pub(crate) fn start_turn(&mut self) {
        for tool in &mut self.tools {
            tool.on_turn_start();
        }
    }

    /// Full append-only history (what is persisted and shown in the TUI).
    pub fn history(&self) -> &[SessionEntry] {
        &self.history
    }

    /// Bounded authoritative head projection for a live Web attach.  The
    /// runner owns this projection; it is derived from the same located
    /// history that it just committed, never from the presentation log.
    ///
    /// The frozen interval ends at the newest row and starts just after the
    /// PREVIOUS compaction (never crossing it), so the original rows the newest
    /// compaction summarized are part of the head instead of only its
    /// provider-projection `retained` tail. LIMITATION: resume loads HEAD-ONLY
    /// (`SessionFactory` restores `load_fork_head_located`), so a resumed
    /// session's in-memory history starts at its newest compaction and there is
    /// nothing to widen into; those rows stay reachable through
    /// `next_before_seq` (the `older_route`), and a historical session's
    /// `/history` page widens in the store instead.
    ///
    /// The bound is chosen by PHYSICAL SEQ and the selected rows are then
    /// emitted in display order: the cursor is a physical lower bound, so a
    /// display-position bound would leave rows below the cursor that the page
    /// never returned.
    pub(crate) fn web_head_page(&self, limit: usize, jsonl: bool) -> WebHeadPage {
        let total = self.history.len();
        let seq_of = |location: &EntryLocation| match &location.key {
            crate::session_store::LocatedKey::Jsonl { ordinal } => *ordinal,
            crate::session_store::LocatedKey::Sqlite { seq, .. }
            | crate::session_store::LocatedKey::Greptime { seq, .. } => *seq,
        };
        // A zero-copy fork child's inherited prefix has no child physical rows,
        // so neither a bounded tail nor a physical cursor can address it: the
        // whole resolved history is the authoritative head, exactly like
        // `SessionStore::load_head_page_located` (no cursor, no older page). A
        // bounded tail here would strand the inherited prefix. `jsonl` has no
        // seq paging, so it keeps the whole loaded history as well.
        //
        // Contiguous interval widening (same rule as
        // `SessionStore::widen_head_page`): the head segment starts right AFTER
        // the PREVIOUS compaction, never crossing it, so the original rows the
        // newest compaction summarized stay in the head instead of surviving
        // only as its provider-projection `retained` tail.
        //
        // Compactions are ordered by PHYSICAL SEQ, never by display position:
        // display is event-time order, so the previous compaction can sit
        // anywhere in the history (a rewritten compaction even displays last),
        // and a display-index cutoff would exclude rows whose seqs belong to the
        // segment — stranding every one of them below the cursor. The floor is
        // therefore an exclusive PHYSICAL bound applied to all located rows.
        // A row with no key can only be bounded by display position.
        let (display_floor, seq_floor) = if self.inherited > 0 || jsonl {
            (0, None)
        } else {
            let mut compaction_seqs: Vec<i64> = self
                .history
                .iter()
                .zip(&self.entry_locations)
                .filter(|(entry, _)| matches!(entry, SessionEntry::Compaction { .. }))
                .filter_map(|(_, location)| location.as_ref().map(seq_of))
                .collect();
            compaction_seqs.sort_unstable();
            let seq_floor = compaction_seqs
                .len()
                .checked_sub(2)
                .map(|previous| compaction_seqs[previous]);
            let display_floor = match self
                .history
                .iter()
                .rposition(|entry| matches!(entry, SessionEntry::Compaction { .. }))
            {
                Some(latest) => self.history[..latest]
                    .iter()
                    .rposition(|entry| matches!(entry, SessionEntry::Compaction { .. }))
                    .map_or(0, |previous| previous + 1),
                None => 0,
            };
            (display_floor, seq_floor)
        };
        // Rank by the PHYSICAL key: a row without one has no seq to bound by,
        // and its only stable order is its display position (which IS the JSONL
        // cursor space) — a no-op for a fully located session.
        let head_key = |index: usize| {
            self.entry_locations[index]
                .as_ref()
                .map_or(index as i64, seq_of)
        };
        // Select the bounded interval by physical seq FIRST: display order can
        // disagree with seq order (a rewritten same-seq winner, a sparse seq), so
        // a display-position bound hands out a page whose lowest seq is NOT the
        // cursor's floor — the rows between that floor and the display tail are
        // then unreachable from either side. The page is therefore the top
        // `limit` KEYS of the segment, ordered for display afterwards.
        let in_segment = |index: usize| match self.entry_locations[index].as_ref() {
            Some(location) => seq_floor.is_none_or(|floor| seq_of(location) > floor),
            None => index >= display_floor,
        };
        let mut selected = vec![false; total];
        if self.inherited > 0 {
            selected.fill(true);
        } else {
            let mut ranked: Vec<(i64, usize)> = (0..total)
                .filter(|&index| in_segment(index))
                .map(|index| (head_key(index), index))
                .collect();
            // Newest keys first; `max(1)` keeps at least the segment's lowest row
            // so the cursor can never strand it.
            ranked.sort_unstable_by_key(|&(key, _)| std::cmp::Reverse(key));
            for &(_, index) in ranked.iter().take(limit.max(1)) {
                selected[index] = true;
            }
        }
        let history_start = selected.iter().position(|&slot| slot).unwrap_or(total);
        // The map below always runs to the FROZEN LOGICAL END (`total`), not to
        // the last selected row: a presentation event emitted after the selected
        // rows (its logical boundary is past them) must still replay once, at the
        // final returned-entry offset, instead of being dropped as out of range.
        let history_end = total;
        // A fork context has no child physical row below its first entry: its
        // older AUDIT rows live in the session that stores them, so the cursor
        // is that owner's position (never a child seq). An ordinary session
        // keeps the historical child-space cursor: the lowest physical row the
        // page returned (an unlocated fallback Error must not move it).
        let selected_min = selected
            .iter()
            .enumerate()
            .filter(|(_, slot)| **slot)
            .filter_map(|(index, _)| self.entry_locations[index].as_ref().map(seq_of))
            .min();
        let located_min = self.entry_locations.iter().flatten().map(seq_of).min();
        let (cursor, cursor_session) = if self.inherited > 0 || selected_min == located_min {
            // A fork context has no child physical row below its first entry, and
            // a page that already reaches the lowest located row this history
            // holds has no row of its own to point at: both use the route
            // recorded when the session was loaded.
            match &self.older_route {
                Some((owner, seq)) => (Some(*seq), Some(owner.clone())),
                None => (None, None),
            }
        } else {
            (selected_min, None)
        };
        let mut entries = Vec::new();
        let mut locations = Vec::new();
        // Map every logical insertion boundary in `history_start..total` to the
        // returned physical-entry offset. A row the physical selection skipped
        // (or an unlocated fallback Error) consumes a logical boundary but does
        // not shift returned entry indices, so trailing unselected rows all map
        // to the final offset.
        let mut returned_boundaries = Vec::with_capacity(history_end - history_start + 1);
        returned_boundaries.push(0);
        for (&slot, (entry, location)) in selected[history_start..history_end].iter().zip(
            self.history[history_start..history_end]
                .iter()
                .zip(&self.entry_locations[history_start..history_end]),
        ) {
            if slot {
                let entry = entry.clone();
                let location = location.clone();
                if !matches!(entry, SessionEntry::Error { .. }) || location.is_some() {
                    entries.push(entry);
                    locations.push(location);
                }
            }
            returned_boundaries.push(entries.len());
        }
        (
            entries,
            locations,
            cursor,
            cursor_session,
            history_start,
            history_end,
            returned_boundaries,
        )
    }

    /// Replace the whole history (session resume). To ADD one entry to an
    /// already-loaded history, use [`Self::push_entry`] — calling this again
    /// would wipe the restored entries. Resets the located metadata to
    /// "no located keys" (call [`Self::restore_locations`] right after when
    /// the locations are known).
    pub fn restore_history(&mut self, history: Vec<SessionEntry>) {
        let history = Self::migrate_legacy_placeholders(history);
        let (goal, cleared) = Self::fold_goal(&history);
        self.goal = goal;
        self.goal_cleared = cleared;
        self.goal_continuation_projection = None;
        self.entry_locations = vec![None; history.len()];
        self.inherited = 0;
        self.older_route = None;
        self.history = history;
        // A restored/resumed history has no live provider input to bill
        // against: the Codex image budget starts unbased (resume also
        // begins with `last_context_input = None`).
        self.last_input_images = None;
        self.round_request_images = None;
        self.reset_background_reporting();
    }

    /// Mark the leading history entries inherited read-only from a zero-copy
    /// fork source (the loader's [`crate::session_store::LoadedLocated::inherited`]).
    /// Call right after [`Self::restore_located`] on a fork-resolved load:
    /// those entries live in the source session and must never be copied into
    /// this session's store, which is exactly what a `Compaction.retained`
    /// snapshot would do.
    pub fn set_inherited_prefix(&mut self, inherited: usize) {
        self.inherited = inherited.min(self.history.len());
    }

    /// Record where this session's OLDER audit rows live when its history is a
    /// zero-copy fork's materialized context: `(owning session, that session's
    /// paging position immediately below the context)`. The position belongs
    /// to the named session's physical space and is never a child seq.
    pub fn set_older_route(&mut self, route: Option<(String, i64)>) {
        self.older_route = route;
    }

    /// Restore the goal PROJECTION for a head-only load: the newest goal at or
    /// before the loaded rows is not necessarily IN them (a `GoalUpdated` is
    /// never embedded in a compaction summary), so a caller that loaded only
    /// the head supplies it here.
    ///
    /// Projection state only — no history entry is fabricated. `None` means the
    /// ancestry carries no goal update at all, so the folded state stands.
    pub fn restore_goal_projection(&mut self, goal: Option<Option<crate::agent::GoalSnapshot>>) {
        if let Some(goal) = goal {
            self.goal_cleared = goal.is_none();
            self.goal = goal;
        }
    }

    /// Restore the Goal continuation stop display from a persisted store
    /// fact for a head-only resume (the fact may sit before the newest
    /// compaction, outside the loaded head). Projection state only: no
    /// history entry is fabricated and it never re-authorizes the live
    /// driver. `None` means the store found no own fact, which restores as
    /// `off` (distinct from never calling this method, which lets the runner
    /// fold the continuation rows it did load).
    pub fn restore_goal_continuation_projection(&mut self, fact: Option<GoalContinuation>) {
        self.goal_continuation_projection = Some(fact.unwrap_or_else(GoalContinuation::off));
    }

    /// The store-restored continuation fact for a head-only resume, when one
    /// was supplied (`None` = fold the loaded history rows instead).
    pub(crate) fn goal_continuation_projection(&self) -> Option<&GoalContinuation> {
        self.goal_continuation_projection.as_ref()
    }

    /// Restore the exact physical located keys aligned with the history
    /// restored by [`Self::restore_history`]. Must be called with a vector
    /// of the same length; defensive truncation keeps the alignment
    /// invariant when a caller passes a mismatched length (missing/extra
    /// entries then read as unlocated, which only disables receipts).
    pub fn restore_locations(&mut self, locations: Vec<Option<EntryLocation>>) {
        self.entry_locations = locations;
        self.entry_locations.resize(self.history.len(), None);
    }

    /// Restore history + locations in one call (the session-resume path).
    pub fn restore_located(
        &mut self,
        history: Vec<SessionEntry>,
        locations: Vec<Option<EntryLocation>>,
    ) {
        self.restore_history(history);
        self.restore_locations(locations);
    }

    /// Latest goal snapshot folded from the history (`None` = none/cleared).
    pub fn goal(&self) -> Option<GoalSnapshot> {
        self.goal.clone()
    }

    /// Whether the newest goal update was a clear tombstone — distinct from
    /// never having set a goal. Drives the provider-context override.
    pub(crate) fn goal_cleared(&self) -> bool {
        self.goal_cleared
    }

    /// Fold the NEWEST `GoalUpdated` entry out of a history slice. A clear
    /// tombstone (`goal: None`) wins like any other update; the returned
    /// bool is true exactly when the newest update is a tombstone (so a
    /// "cleared" goal is distinguishable from "never set").
    pub(crate) fn fold_goal(history: &[SessionEntry]) -> (Option<GoalSnapshot>, bool) {
        match history
            .iter()
            .rev()
            .find(|entry| matches!(entry, SessionEntry::GoalUpdated { .. }))
        {
            Some(SessionEntry::GoalUpdated { goal: Some(goal) }) => (Some(goal.clone()), false),
            Some(SessionEntry::GoalUpdated { goal: None }) => (None, true),
            _ => (None, false),
        }
    }

    /// Append a single entry to the history (e.g. a startup notice injected
    /// after resume). The entry has no located key: its oversized fields
    /// stay FULL in provider projections (the total-budget stage will fail
    /// closed later). When the entry IS persisted, prefer
    /// [`Self::apply_entry_located`] so receipts can be issued.
    pub fn push_entry(&mut self, entry: SessionEntry) {
        self.entry_locations.push(None);
        self.history.push(entry);
    }

    /// Apply one entry with its exact physical located key (the runner's
    /// durable-append path: the store's `append_located` resolved before
    /// this, so a receipt emitted later always points at a persisted row).
    pub(crate) fn apply_entry_located(
        &mut self,
        entry: SessionEntry,
        location: Option<EntryLocation>,
    ) {
        match &entry {
            SessionEntry::GoalUpdated { goal } => {
                self.goal = goal.clone();
                self.goal_cleared = goal.is_none();
            }
            SessionEntry::Compaction { .. } => {
                // A successful compaction rewrites the provider context
                // (summarized prefix + new retained tail), so the
                // image-decision baseline of the PRE-compaction provider
                // input no longer describes what the next request carries.
                // Invalidate ONLY that baseline — the reported usage / UI
                // baseline (`last_context_input`,
                // `last_observed_context_input`) is preserved untouched.
                // Every applied Compaction entry (automatic, requested, or
                // manual) passes here, so neither a compaction followed by
                // another trigger nor a later failed regular provider call
                // can re-fire image-budget auto-compaction from stale
                // images. The next successful regular provider input
                // re-establishes the baseline.
                self.last_input_images = None;
                self.round_request_images = None;
            }
            _ => {}
        }
        self.entry_locations.push(location);
        self.history.push(entry);
    }

    /// One-time migration for sessions written before the `synthetic` flag
    /// existed (commit 92159c7). Back then the interrupted-turn placeholder
    /// was recognized only by its literal text, and placeholders captured in
    /// compaction `retained` snapshots persist WITHOUT the flag — they
    /// deserialize as `synthetic: false`, so `repair_tool_pairs` would
    /// consume them like real results and the real result arriving later
    /// would become a silently dropped orphan (the model would never see
    /// it). Mark legacy placeholders here at load time so the structured
    /// field alone decides from now on.
    fn migrate_legacy_placeholders(history: Vec<SessionEntry>) -> Vec<SessionEntry> {
        let mut history = history;
        for entry in &mut history {
            match entry {
                SessionEntry::Message { message } => Self::mark_legacy_placeholder(message),
                SessionEntry::Compaction { retained, .. } => {
                    for message in retained {
                        Self::mark_legacy_placeholder(message);
                    }
                }
                SessionEntry::Notice { .. }
                | SessionEntry::BackgroundCompletion { .. }
                | SessionEntry::ForkedFrom { .. }
                | SessionEntry::Error { .. }
                | SessionEntry::GoalUpdated { .. }
                | SessionEntry::GoalContinuation { .. } => {}
            }
        }
        history
    }

    /// Flag a placeholder written before the `synthetic` field existed:
    /// exactly the interrupted-turn text, an error result, and no flag yet.
    /// A real result with identical text but `is_error: false` is left
    /// untouched.
    fn mark_legacy_placeholder(message: &mut Message) {
        if let Message::Tool {
            content,
            is_error: true,
            synthetic,
            ..
        } = message
            && !*synthetic
            && content == INTERRUPTED
        {
            *synthetic = true;
        }
    }

    /// Messages sent to the provider: the latest compaction summary plus
    /// everything after it. This is the canonical, FULL/LOSSLESS projection
    /// (the session goal is folded in first; oversized persisted fields are
    /// NOT bounded here). Provider request copies are bounded by
    /// [`Self::context_request`]; `prepare_compaction` keeps this full view
    /// for its retained tail and slices the bounded copy for the request.
    pub fn context(&self) -> Vec<Message> {
        self.repaired_items()
            .into_iter()
            .map(|item| item.message)
            .collect()
    }

    /// The bounded provider request copy: identical to [`Self::context`]
    /// except that eligible oversized persisted fields (background
    /// completion output, tool content, notice text, historical
    /// user/assistant content, compaction summary/retained) are projected
    /// as a UTF-8-safe head+tail plus a session-local `eout1` ref
    /// (`read_output` ref). System messages, the session goal, the newest
    /// `read_output` page the model asked for, tool call
    /// ids/names/arguments, reasoning, and images are kept exact. A field is
    /// left full when no located key exists for its entry or when no
    /// registry is installed — never an unusable ref. The current user
    /// prompt gets no exemption: it is bounded like any other located field
    /// (the full text stays durable and retrievable via `read_output`).
    pub fn context_request(&self) -> Vec<Message> {
        self.repaired_items()
            .into_iter()
            // An undelivered completion is persisted and displayed, but the
            // provider request must not contain it before its batch turn.
            .filter(|item| item.model_visible)
            .map(|item| self.project_item(&item))
            .collect()
    }

    /// [`Self::context_items`] with tool-call pairing repaired (the same
    /// `repair_tool_pairs` pass, item-aware so the located metadata stays
    /// aligned with the surviving messages).
    fn repaired_items(&self) -> Vec<ContextItem> {
        repair_item_pairs(self.context_items())
    }

    /// One item per provider message, in context order, carrying the
    /// located key of the source entry (when one exists), the eligible
    /// field, the never-bounded message prefix, and the actual-user flag
    /// that marks real user prompts (compaction provenance).
    fn context_items(&self) -> Vec<ContextItem> {
        let mut items = Vec::new();
        if let Some(prefix) = &self.context_prefix {
            items.push(ContextItem::system(Message::System {
                content: prefix.clone(),
            }));
        }
        // The session goal is projected into EVERY provider call (before
        // compaction summaries, so it survives compaction and resume). It
        // is not a user prompt and never lands in history as a message.
        // After a clear, an explicit "none (cleared)" override is injected
        // so a stale compaction summary can never re-introduce the old goal.
        if let Some(goal) = &self.goal {
            items.push(ContextItem::system(Message::System {
                content: format!("[session goal]\n{}", goal_projection_text(goal)),
            }));
        } else if self.goal_cleared {
            items.push(ContextItem::system(Message::System {
                content: "[session goal]\nnone (cleared)".into(),
            }));
        }
        items.extend(Self::history_items(
            &self.history,
            &self.entry_locations,
            self.compaction_reminder.as_deref(),
        ));
        // The newest pager result must be complete in the next provider
        // request: it is precisely the page the model asked to inspect.
        if let Some(last) = items.iter().rposition(
            |item| matches!(&item.message, Message::Tool { name, .. } if name == "read_output"),
        ) {
            items[last].keep_full = true;
        }
        items
    }

    /// The provider-message projection of a persisted history slice: the
    /// latest compaction summary plus its retained tail, then every entry
    /// after it. This is the pairing-relevant part of [`Self::context_items`]
    /// (no context prefix, goal, or receipt-field metadata), shared by the
    /// live agent and the fork-boundary check so both see the exact same
    /// messages.
    fn history_items(
        history: &[SessionEntry],
        entry_locations: &[Option<EntryLocation>],
        compaction_reminder: Option<&str>,
    ) -> Vec<ContextItem> {
        let mut items = Vec::new();
        let mut start = 0;
        if let Some(index) = history
            .iter()
            .rposition(|entry| matches!(entry, SessionEntry::Compaction { .. }))
        {
            let SessionEntry::Compaction {
                summary,
                retained,
                current_prompt_at,
                no_current_prompt,
            } = &history[index]
            else {
                unreachable!()
            };
            let location = entry_locations
                .get(index)
                .and_then(|location| location.clone());
            let header = "[compacted summary of earlier conversation]\n";
            let prefix = match compaction_reminder {
                Some(reminder) => format!("{header}\n[standing directive: {reminder}]\n\n"),
                None => header.to_owned(),
            };
            items.push(ContextItem {
                message: Message::User {
                    content: format!("{prefix}{summary}"),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                },
                prefix,
                location: location.clone(),
                field: Some(FieldId::CompactionSummary),
                field_total: None,
                actual_user: false,
                keep_full: false,
                model_visible: true,
            });
            // The compaction's retained tail is persisted inside the
            // compaction entry: its located key is the compaction entry's,
            // and the paged field is the FULL retained array
            // (`compaction_retained`). The receipt for any bounded retained
            // message binds the whole array's byte length (what read_output
            // returns), not the single message's content length.
            let retained_total = serde_json::to_vec(retained)
                .map(|bytes| bytes.len())
                .unwrap_or(0);
            // The actual-user provenance of the retained tail is persisted
            // in the compaction entry (`current_prompt_at`: the index of the
            // last actual user inside `retained`). For legacy compactions
            // persisted before the field existed, fall back to the first
            // user-shaped retained message (those tails opened with the
            // current prompt). A tail with no actual user at all persists the
            // explicit `no_current_prompt` marker, which keeps the projection
            // from falling back — a retained background completion is
            // user-shaped but is never the current prompt.
            let current_prompt_at = match (current_prompt_at, no_current_prompt) {
                (Some(index), _) => Some(*index),
                (None, true) => None,
                (None, false) => retained
                    .iter()
                    .position(|message| matches!(message, Message::User { .. })),
            };
            for (i, message) in retained.iter().enumerate() {
                let is_user = matches!(message, Message::User { .. });
                items.push(ContextItem {
                    message: message.clone(),
                    prefix: String::new(),
                    location: location.clone(),
                    field: Some(FieldId::CompactionRetained),
                    field_total: Some(retained_total),
                    actual_user: is_user && Some(i) == current_prompt_at,
                    keep_full: false,
                    model_visible: true,
                });
            }
            start = index + 1;
        }
        for (i, entry) in history[start..].iter().enumerate() {
            let i = start + i;
            let location = entry_locations.get(i).and_then(|location| location.clone());
            match entry {
                SessionEntry::Message { message } => items.push(ContextItem {
                    message: message.clone(),
                    prefix: String::new(),
                    location,
                    field: None,
                    field_total: None,
                    actual_user: matches!(message, Message::User { .. }),
                    keep_full: false,
                    model_visible: true,
                }),
                // Notices are system-injected events; surface them to the
                // model as user messages so the model reacts to background
                // completions and task-death notices. Arbitrary
                // user/session Notices pass through the same projection
                // (field = the whole text).
                SessionEntry::Notice { text } => items.push(ContextItem {
                    message: Message::User {
                        content: text.clone(),
                        images: vec![],
                        audios: Vec::new(),
                        videos: Vec::new(),
                    },
                    prefix: String::new(),
                    location,
                    field: Some(FieldId::NoticeText),
                    field_total: None,
                    actual_user: false,
                    keep_full: false,
                    model_visible: true,
                }),
                // Structured background completion. The canonical context
                // keeps the full report; the REQUEST copy may carry it only
                // when it is NOT archive-only (the main session's completions
                // are reported by the batched Notice instead).
                SessionEntry::BackgroundCompletion {
                    id,
                    output,
                    label,
                    kind,
                    archived_only,
                    ..
                } => {
                    // Delegate completions also name the child's session id
                    // (the `send_message` target); bash stays unchanged.
                    let tag = background_session_tag(kind.as_deref(), output).unwrap_or_default();
                    let header = match label.as_ref().map(|l| l.trim()).filter(|l| !l.is_empty()) {
                        Some(l) => format!("[background task {id} completed: {l}]{tag}"),
                        None => format!("[background task {id} completed]{tag}"),
                    };
                    items.push(ContextItem {
                        message: Message::User {
                            content: format!("{header}\n{output}"),
                            images: vec![],
                            audios: Vec::new(),
                            videos: Vec::new(),
                        },
                        prefix: format!("{header}\n"),
                        location,
                        field: Some(FieldId::BgOutput),
                        field_total: None,
                        actual_user: false,
                        keep_full: false,
                        // Archive-only completions never reach the provider;
                        // their batched Notice is the model-facing form.
                        // Legacy and subagent rows (`false`) project exactly
                        // as before.
                        model_visible: !archived_only,
                    });
                }
                // Fork provenance is audit/display only; never put it on
                // the provider wire.
                SessionEntry::ForkedFrom { .. } => {}
                // Compactions other than the newest one cannot appear after
                // `start` (rposition found the last); defensive no-op.
                SessionEntry::Compaction { .. } => {}
                // Harness errors are audit-only: they never enter the
                // provider context (a failed call must not leak its own
                // error text into the next call).
                SessionEntry::Error { .. } => {}
                // Goal updates are projected at the front of context();
                // replaying them here would duplicate the projection.
                SessionEntry::GoalUpdated { .. } => {}
                // Continuation facts are runner audit state, never provider
                // input (and never part of the model dialogue).
                SessionEntry::GoalContinuation { .. } => {}
            }
        }
        items
    }

    /// Project one context item to its bounded request copy (see
    /// [`Self::context_request`] for the rules).
    fn project_item(&self, item: &ContextItem) -> Message {
        if item.keep_full {
            return item.message.clone();
        }
        let field = match item.field {
            Some(field) => field,
            None => match &item.message {
                Message::User { .. } => FieldId::UserContent,
                Message::Assistant(_) => FieldId::AssistantContent,
                Message::Tool { .. } => FieldId::ToolContent,
                Message::System { .. } => return item.message.clone(),
            },
        };
        // Receipt only when a persisted location exists; legacy/test in-memory
        // entries stay full.
        let Some(location) = &item.location else {
            return item.message.clone();
        };
        let field_total = |text_len: usize| item.field_total.unwrap_or(text_len);
        match &item.message {
            Message::User {
                content,
                images,
                audios,
                videos,
            } => {
                let rest = &content[item.prefix.len()..];
                let bounded = bound_field(rest, location, field, field_total(rest.len()));
                Message::User {
                    content: format!("{}{}", item.prefix, bounded),
                    images: images.clone(),
                    audios: audios.clone(),
                    videos: videos.clone(),
                }
            }
            Message::Assistant(assistant) => {
                debug_assert!(item.prefix.is_empty());
                let mut assistant = assistant.clone();
                if let Some(content) = &assistant.content {
                    assistant.content = Some(bound_field(
                        content,
                        location,
                        field,
                        field_total(content.len()),
                    ));
                }
                Message::Assistant(assistant)
            }
            Message::Tool {
                call_id,
                name,
                content,
                images,
                audios,
                is_error,
                synthetic,
            } => {
                debug_assert!(item.prefix.is_empty());
                Message::Tool {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    content: bound_field(content, location, field, field_total(content.len())),
                    images: images.clone(),
                    audios: audios.clone(),
                    is_error: *is_error,
                    synthetic: *synthetic,
                }
            }
            Message::System { .. } => item.message.clone(),
        }
    }

    pub fn subscribe(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        self.subscriber = Some(sender);
    }

    pub fn background_task_ids(&self) -> &HashSet<u64> {
        &self.running_background
    }
    /// Whether this session tracks any background task that must complete
    /// before the session may finalize. Only non-detached background bash
    /// tasks are tracked: a detached daemon runs in the shared registry but
    /// never blocks its spawning session from finishing.
    pub(crate) fn has_blocking_background(&self) -> bool {
        !self.running_background.is_empty()
    }

    /// Names of the registered tools (for tests and diagnostics).
    pub fn tool_names(&self) -> Vec<String> {
        self.tools.iter().map(|tool| tool.spec().name).collect()
    }

    /// Wait for the next background task completion. Used by the TUI to
    /// wake an idle agent. The event is also queued for injection into the
    /// next model call.
    pub async fn next_background_completion(
        &mut self,
    ) -> Option<(u64, String, Option<String>, BackgroundTrace)> {
        loop {
            match self.background_receiver.recv().await {
                Some(event @ AgentEvent::Notice(_))
                | Some(event @ AgentEvent::BackgroundCompleted { .. }) => {
                    if let Some(completion) = self.apply_background_event(event, false) {
                        return Some(completion);
                    }
                }
                Some(_) => {}
                None => return None,
            }
        }
    }

    /// Run turns until the model has reacted to every background
    /// completion: completions arriving mid-turn are folded into the
    /// history at the turn's end, and this loop immediately starts a
    /// follow-up turn so the model reacts instead of waiting for the next
    /// user prompt. Returns the last turn's answer.
    pub async fn run(&mut self, prompt: String) -> anyhow::Result<String> {
        let mut prompt = prompt;
        loop {
            let (answer, injected_at_end) = self.run_turn(std::mem::take(&mut prompt)).await?;
            if !injected_at_end {
                self.subscriber = None;
                return Ok(answer);
            }
        }
    }

    /// One turn. The returned bool is true when completions that arrived
    /// mid-turn were folded into the history at the turn's end without the
    /// model reacting to them yet — run() uses it to start a follow-up turn.
    async fn run_turn(&mut self, prompt: String) -> anyhow::Result<(String, bool)> {
        // A true turn starts here: fresh/queued user prompt, idle
        // background-completion follow-up, or a direct Agent::run call.
        // Per-turn tool state (poll guard) resets; model rounds,
        // mid-tool-batch, and manual/auto compaction never do.
        self.start_turn();
        self.drain_background();
        self.inject_pending_background().await?;
        // Reset the auto-compact latch at the start of each new user turn so
        // a failed compaction doesn't permanently prevent future attempts.
        self.auto_compacted = false;
        if !prompt.is_empty() {
            // Direct-Agent path (tests / Agent::run): no durable store, so
            // no located key — and unlocated entries have no receipt target,
            // so this prompt stays full. A persisted session bounds it like
            // any other field; there is no current-user exemption.
            self.apply_entry_located(
                Message::User {
                    content: prompt,
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                }
                .into(),
                None,
            );
        }
        let specs = self.tool_specs();

        let result = self.run_loop(&specs).await;
        self.drain_background();
        // Completions that arrived during this turn were drained into
        // pending but the loop ended before injecting them; fold them into
        // the history now so the finished line renders immediately instead
        // of waiting for the next prompt. run() then loops so the model
        // reacts to them right away.
        let injected_at_end = self
            .pending_background
            .iter()
            .any(|pending| matches!(pending, SessionEntry::BackgroundCompletion { .. }));
        self.inject_pending_background().await?;
        result.map(|answer| (answer, injected_at_end))
    }

    /// Summarize the replaced history and append a compaction entry. Every
    /// session keeps a bounded tail of recent messages (see [`RETAIN_TAIL`]);
    /// the full history stays append-only.
    pub async fn compact(&mut self) -> anyhow::Result<String> {
        let prepared = self.prepare_compaction().await?;
        let summary = prepared.summary;
        self.apply_entry(prepared.entry);
        // 直接调用 Agent 的路径（测试/直连 API 使用者）没有 store 访问权，
        // 这里不落盘 usage；生产路径的压缩统一走 runner 的 compact_operation
        // （runner.rs 的 apply_usage 落盘点，kind="compact"），与该处不是
        // 同一事件，不会重复写入。
        self.apply_usage(prepared.usage, false);
        Ok(summary)
    }

    pub(crate) async fn prepare_compaction(&mut self) -> anyhow::Result<CompactionOutput> {
        self.prepare_compaction_omitting(None).await
    }

    /// Move a retained-tail boundary forward (later in the context) so the
    /// kept tail's Codex patch estimate fits [`retained_image_budget`].
    ///
    /// Rules, in priority order:
    /// - The tail still opens on an Assistant: an assistant/tool batch is
    ///   never cut, and moving only to later Assistants keeps every retained
    ///   tool result paired with the call in its batch.
    /// - The newest complete messages are preferred: only the oldest tail
    ///   messages are dropped, and the first boundary that fits wins.
    /// - A current actual-user prompt the nominal tail kept stays retained
    ///   (`split <=` its index): the user's unanswered prompt is never
    ///   summarized away by the image budget alone.
    /// - Over budget with no legal boundary left (the protected tail alone
    ///   exceeds the budget): the latest legal boundary is kept, which never
    ///   drops the protected suffix; the caller proceeds normally.
    ///
    /// Message content (image references, audio, video, text) is never
    /// modified and history stays append-only; only which messages live in
    /// `retained` vs. the summarized prefix changes.
    fn adjust_retained_split_for_image_budget(
        &self,
        items: &[ContextItem],
        context: &[Message],
        split: usize,
    ) -> usize {
        let store = self.image_budget_store();
        let budget = retained_image_budget(self.context_window);
        // ONE backward accumulation from the tail: `suffix[i]` is the
        // budget of `context[i..]`, computed with a single read of every
        // image's patch estimate. Candidate boundaries then cost O(1) —
        // never re-read (decompress) the retained images per candidate.
        // Live-rejected `omitted_images` hashes are never sent on the wire
        // and cost no patches, so they are ignored here too.
        let mut suffix = vec![0u64; context.len() + 1];
        for index in (split..context.len()).rev() {
            let tokens = message_image_budget_tokens(
                store.as_deref(),
                &context[index],
                &self.omitted_images,
            );
            suffix[index] = suffix[index + 1].saturating_add(tokens);
        }
        if suffix[split] <= budget {
            return split;
        }
        // Keep the last actual-user prompt the nominal tail carries: the new
        // boundary must stay at or before it so the current prompt remains
        // retained (an Assistant index is always strictly before a User one).
        let max_split = items[split..]
            .iter()
            .rposition(|item| item.actual_user)
            .map_or(context.len(), |offset| split + offset);
        let mut chosen = split;
        let mut index = split + 1;
        while index < context.len() && index <= max_split {
            if matches!(context[index], Message::Assistant(_)) {
                chosen = index;
                if suffix[index] <= budget {
                    return index;
                }
            }
            index += 1;
        }
        chosen
    }

    /// [`Self::prepare_compaction`] with the diagnostic of the image
    /// rejection this summarization request is the immediate retry of
    /// (`None` for every ordinary compaction). Only the REQUEST prefix is
    /// filtered; `retained`, provenance, and history stay untouched.
    pub(crate) async fn prepare_compaction_omitting(
        &mut self,
        rejection: Option<&ImageRejection>,
    ) -> anyhow::Result<CompactionOutput> {
        // The canonical FULL context (lossless; never bounded here) and its
        // item metadata. The bounded compaction REQUEST is derived from the
        // same items below; the retained projection is reconstructed below.
        // Undelivered completions are NOT part of the compaction input: they
        // are preserved outside the summary (`history_items` re-appends them
        // after it) and delivered later by their own batch turn. Compaction
        // is never blocked by a pending report.
        let items: Vec<ContextItem> = self
            .repaired_items()
            .into_iter()
            .filter(|item| item.model_visible)
            .collect();
        let context: Vec<Message> = items.iter().map(|item| item.message.clone()).collect();
        // Every session — main agent or delegated subagent — selects the SAME
        // bounded tail: the last RETAIN_TAIL messages, with no special case
        // for the current user prompt. A context of at most RETAIN_TAIL
        // messages keeps half of itself instead (count only, never bytes), so
        // a short-but-large context stays compactable — tool-call arguments
        // are never projected, so a handful of messages can still be huge.
        // `CompactionMode` no longer branches here (kept for API
        // compatibility; see its doc comment).
        let _ = self.compaction_mode;
        let keep = if context.len() > RETAIN_TAIL {
            RETAIN_TAIL
        } else {
            (context.len() / 2).max(1)
        };
        let start = context.len().saturating_sub(keep);
        if start == 0 {
            anyhow::bail!("nothing to compact");
        }
        // The tail must open on an Assistant so an assistant/tool batch is
        // never cut in half: prefer the first Assistant at or after the
        // nominal cut, and fall back to the last Assistant before it (a long
        // pending batch can push the cut into its own synthetic results).
        //
        // The resulting bound is NOT "keep messages plus one batch": notices
        // are User-shaped and carry no Assistant, so a run of notices after
        // the last Assistant gives the fallback nothing to align on and the
        // tail extends back to that Assistant — potentially far past `keep`.
        // The message count is the sizing rule, but pairing wins over size:
        // retaining extra notices is harmless, cutting a batch is not.
        let mut split = match context[start..]
            .iter()
            .position(|message| matches!(message, Message::Assistant(_)))
        {
            Some(offset) => start + offset,
            None => match context[..start]
                .iter()
                .rposition(|message| matches!(message, Message::Assistant(_)))
            {
                Some(index) => index,
                None => anyhow::bail!("nothing to compact"),
            },
        };
        // A zero-copy fork inherits its LEADING history from the source
        // session: those messages live only there and must never be COPIED
        // into a `Compaction.retained` snapshot (there is no reference form
        // yet). They may be SUMMARIZED: the compaction request is derived at
        // read time and persists nothing but its summary. So a retained tail
        // that would reach into the inherited region is clamped up to the
        // inherited boundary instead of failing closed — a fresh fork has far
        // fewer own messages than `RETAIN_TAIL` and could otherwise never
        // compact at all.
        if self.inherited > 0 {
            let boundary = self.inherited.min(self.history.len());
            let own_compaction = self.history[boundary..]
                .iter()
                .any(|entry| matches!(entry, SessionEntry::Compaction { .. }));
            let inherited_items = if own_compaction {
                // The newest compaction is this session's own, so the
                // projection starts after it: no inherited message reaches
                // `items` at all.
                0
            } else {
                // The inherited messages are a contiguous leading run of the
                // REPAIRED projection (the newest compaction, if any, is
                // inside the prefix). Repair matters: the inherited prefix
                // ends at a completed turn, so a dropped orphan/synthetic
                // result inside it must shrink the boundary with it — the
                // unrepaired count would overstate where this session's own
                // messages begin.
                repair_item_pairs(Self::history_items(
                    &self.history[..boundary],
                    self.entry_locations.get(..boundary).unwrap_or_default(),
                    None,
                ))
                .len()
            };
            // `split` indexes the REPAIRED `items`, which does NOT include the
            // history alone: the context prefix and the goal (or its cleared
            // override) are prepended as system messages. Count those
            // directly — deriving the offset as
            // `items.len() - history_items(..).len()` is wrong whenever
            // `repair_item_pairs` drops (or inserts) a tool result, which
            // silently shifts the inherited boundary and lets a parent message
            // into `retained`.
            let non_history = usize::from(self.context_prefix.is_some())
                + usize::from(self.goal.is_some() || self.goal_cleared);
            // First item this session OWNS (`items` and `context` align 1:1).
            // Clamped defensively: repairing the inherited prefix alone can
            // insert a synthetic result the whole-context repair does not, so
            // the repaired prefix count can overstate the inherited region —
            // never understate it, which is the safe direction here.
            let own_start = (non_history + inherited_items).min(context.len());
            if split < own_start {
                // Keep the tail opening on an Assistant so an assistant/tool
                // batch is never cut in half; when this session's own region
                // holds no Assistant at all (a fresh fork whose only own
                // messages are its prompt and pending tool results), the tail
                // is EMPTY: `split` is the end of the context, hence
                // `retained` is empty and the provenance is `None` with
                // `no_current_prompt` set. The whole context — inherited
                // prefix and this session's own prompt — is then summarized
                // and nothing inherited is copied. A context with no
                // Assistant anywhere to anchor the tail on still fails closed
                // above with "nothing to compact".
                split = match context[own_start..]
                    .iter()
                    .position(|message| matches!(message, Message::Assistant(_)))
                {
                    Some(offset) => own_start + offset,
                    None => context.len(),
                };
            }
        }
        // Do not call the model unless the portion actually replaced by the
        // compaction contains assistant/tool activity: a prompt-only (or
        // summary-only) context is correctly a no-op.
        if !items[..split]
            .iter()
            .any(|item| matches!(item.message, Message::Assistant(_) | Message::Tool { .. }))
        {
            anyhow::bail!("nothing to compact");
        }
        // Compaction-boundary-only Codex image budget: images are never
        // stripped from history, request copies, or the retained tail. Only
        // the retained-tail BOUNDARY moves (later, never earlier) so the
        // kept tail's patch estimate fits the official retained ceiling
        // adapted to a small window. Moving later only enlarges the
        // replaced prefix, so the activity check above stays valid and no
        // inherited (zero-copy fork) message can enter `retained`.
        if self.model.uses_codex_image_budget() {
            split = self.adjust_retained_split_for_image_budget(&items, &context, split);
        }
        // Request and retained tail are complementary halves of the full
        // context: the replaced prefix (bounded projection) and the tail
        // (verbatim).
        let mut request: Vec<Message> = items[..split]
            .iter()
            .map(|item| self.project_item(item))
            .collect();
        // Only non-vision models need image stripping on the compaction
        // request itself (the wire gate would otherwise reject it). The
        // persisted history and the retained tail keep images untouched:
        // `complete_round` strips them from the request at send time under
        // a non-vision model, and a vision model regains them on switch
        // back — stripping retained here would be lossy for vision models.
        if !self.model.supports_vision() {
            strip_images(&mut request);
        }
        if !self.model.supports_audio() {
            strip_audio(&mut request);
        }
        // Request-prefix only: the summarization instruction is appended
        // after the synthetic omission notice.
        self.omit_rejected_images(&mut request, rejection);
        // Compaction sends an EMPTY tool list: never instruct the summarizer
        // to call read_video/read_audio; state that no reading tool is
        // available for this request instead.
        let vision = self.model.supports_vision();
        let audio = self.model.supports_audio();
        annotate_video_references(&mut request, vision, audio, false, false);
        request.push(Message::User {
            content: COMPACTION_SUMMARY_PROMPT.into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        });
        let retained = context[split..].to_vec();
        // Provenance: the LAST actual-user item inside the retained tail — if
        // the tail holds one at all (a long tool loop can leave it with none).
        // `None` plus the explicit marker keeps resume from mistaking a
        // user-shaped background completion for the current prompt.
        let current_prompt_at = items[split..].iter().rposition(|item| item.actual_user);
        let has_static_prefix = self.context_prefix.is_some();
        let model = &mut self.model;
        let event_handler = &mut self.event_handler;
        let mut on_delta = |kind: ModelDeltaKind, delta: &str| {
            let event = match kind {
                ModelDeltaKind::Content => AgentEvent::AssistantDelta(delta.into()),
                ModelDeltaKind::Reasoning => AgentEvent::ReasoningDelta(delta.into()),
            };
            if let Some(handler) = event_handler {
                handler(event.clone());
            }
        };
        // Single model call, no sanity gate: any non-empty summary without
        // tool calls is accepted and persisted as-is.
        let (response, usage) = model
            .complete_with_prefix(&request, &[], has_static_prefix, Some(&mut on_delta))
            .await?;
        if !response.tool_calls.is_empty() {
            anyhow::bail!("compaction response contains tool calls");
        }
        let summary = response
            .content
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("compaction produced empty summary"))?;
        Ok(CompactionOutput {
            entry: SessionEntry::Compaction {
                summary: summary.clone(),
                retained,
                current_prompt_at,
                no_current_prompt: current_prompt_at.is_none(),
            },
            summary,
            usage,
        })
    }

    pub(crate) fn tool_specs(&self) -> Vec<ToolSpec> {
        let audio = self.model.supports_audio();
        let vision = self.model.supports_vision();
        self.tools
            .iter()
            .filter(|tool| (audio || !tool.requires_audio()) && (vision || !tool.requires_vision()))
            .map(|tool| tool.spec())
            .collect()
    }

    pub(crate) async fn execute_tool(&mut self, call: &ToolCall) -> Result<ToolOutput, String> {
        Self::execute_on(
            &self.tools,
            call,
            &self.request_images,
            &self.request_videos,
            self.model.supports_audio(),
            self.model.supports_vision(),
        )
        .await
    }

    pub(crate) fn apply_entry(&mut self, entry: SessionEntry) {
        self.apply_entry_located(entry, None);
    }

    pub(crate) fn apply_usage(&mut self, usage: Option<Usage>, refresh_context: bool) {
        self.record_usage(usage, refresh_context);
    }

    pub(crate) async fn after_tool_entry(
        &mut self,
        call: &ToolCall,
        result: &Result<ToolOutput, String>,
    ) -> Result<(), String> {
        if result.is_ok()
            && (call.name == "bash" || call.name == "pwsh")
            && !is_detached_background_call(call)
            && let Some(id) = started_task_id(
                result
                    .as_ref()
                    .map(|output| output.content.as_str())
                    .unwrap_or_default(),
            )
        {
            self.running_background.insert(id);
        }
        Ok(())
    }

    fn push_message(&mut self, message: Message) {
        // Direct-Agent paths (tests / compact()): the entry is not tracked
        // by a durable store here, so it has no located key — oversized
        // fields stay FULL in projections (never an unusable receipt ref).
        self.apply_entry_located(message.into(), None);
    }

    fn record_usage(&mut self, usage: Option<Usage>, refresh_context: bool) {
        if refresh_context {
            self.last_context_input = usage.as_ref().map(|usage| usage.input_tokens);
            if let Some(usage) = &usage {
                self.last_observed_context_input = usage.input_tokens;
            }
            // The regular request whose usage this is becomes the Codex
            // image-budget baseline: its images are now counted by the
            // provider-reported input and must not be billed again as new.
            // A missing usage report leaves no baseline to bill against.
            let captured = self.round_request_images.take();
            self.last_input_images = usage.as_ref().map(|_| match captured {
                Some(images) => images,
                // Direct `apply_usage` callers (tests) have no captured
                // request: the current request copy stands in. Only a
                // budget-using model needs the list at all.
                None if self.model.uses_codex_image_budget() => self.request_copy_images(),
                None => Vec::new(),
            });
        }
        if let Some(usage) = usage {
            self.session_input_tokens += usage.input_tokens;
            self.session_output_tokens += usage.output_tokens;
            // Reset auto-compacted flag when a known regular context drops
            // below 80% of the window. Unknown usage never triggers a reset.
            // The decision estimate (not the reported usage) includes the
            // local Codex image budget when the wire opted in.
            if self.auto_compacted
                && let (Some(window), Some(input)) =
                    (self.context_window, self.auto_compact_input())
                && window > 0
                && (input as u128) * 100 < (window as u128) * 80
            {
                self.auto_compacted = false;
            }
            self.emit(AgentEvent::Usage {
                context_input: self.last_observed_context_input,
                context_window: self.context_window,
                session: Usage {
                    input_tokens: self.session_input_tokens,
                    output_tokens: self.session_output_tokens,
                    ..Usage::default()
                },
            });
        }
    }

    pub(crate) async fn complete_round(
        &mut self,
        specs: &[ToolSpec],
    ) -> anyhow::Result<RoundOutput> {
        self.complete_round_omitting(specs, None).await
    }

    /// [`Self::complete_round`] with the diagnostic of the image rejection
    /// this request is the immediate retry of (`None` for every ordinary
    /// request). Cached live-session omissions are stripped from the request
    /// copy either way; only the synthetic notice text differs.
    pub(crate) async fn complete_round_omitting(
        &mut self,
        specs: &[ToolSpec],
        rejection: Option<&ImageRejection>,
    ) -> anyhow::Result<RoundOutput> {
        let mut produced_content_delta = false;
        // The BOUNDED request copy: canonical `context()` stays full and
        // lossless; oversized eligible persisted fields are projected as
        // head+tail + a session-local `read_output` ref.
        let has_static_prefix = self.context_prefix.is_some();
        let mut context = self.context_request();
        // Non-vision models cannot consume image parts. Strip them from the
        // *request* only, so the wire gate never rejects the whole history
        // and the session is not locked (this is the fallback that lets
        // sessions with legacy image-bearing history — e.g. short
        // single-task histories where compaction cannot run — keep
        // working). The persisted history is untouched: switching back to a
        // vision model restores the images on the next request.
        if !self.model.supports_vision() {
            strip_images(&mut context);
        }
        if !self.model.supports_audio() {
            strip_audio(&mut context);
        }
        self.omit_rejected_images(&mut context, rejection);
        let vision = self.model.supports_vision();
        let audio = self.model.supports_audio();
        let read_video_tool = specs.iter().any(|tool| tool.name == "read_video");
        let read_audio_tool = specs.iter().any(|tool| tool.name == "read_audio");
        annotate_video_references(
            &mut context,
            vision,
            audio,
            read_video_tool,
            read_audio_tool,
        );
        // Nothing is captured before the provider call: a failed or
        // cancelled (dropped) round must never leave a stale baseline.
        self.round_request_images = None;
        let response = {
            let model = &mut self.model;
            let event_handler = &mut self.event_handler;
            let mut on_delta = |kind: ModelDeltaKind, delta: &str| {
                if kind == ModelDeltaKind::Content {
                    produced_content_delta = true;
                }
                let event = match kind {
                    ModelDeltaKind::Content => AgentEvent::AssistantDelta(delta.into()),
                    ModelDeltaKind::Reasoning => AgentEvent::ReasoningDelta(delta.into()),
                };
                if let Some(handler) = event_handler {
                    handler(event.clone());
                }
            };
            model
                .complete_with_prefix(&context, specs, has_static_prefix, Some(&mut on_delta))
                .await
        };
        let (assistant, usage) = match response {
            Ok(response) => response,
            Err(error) => {
                // A failed call carries no usage: never promote its images.
                self.round_request_images = None;
                return Err(error);
            }
        };
        // Images this successful request ACTUALLY encoded: real wires
        // report the images the wire carried (a missing store file degraded
        // to a text placeholder was never sent and must NOT enter the
        // baseline); scripted/test models fall back to the ordered request
        // copy. One read is reused by both consumers below:
        // - the tool-call snapshot (images of the request that produced the
        //   calls, fixed for the whole sibling batch), and
        // - the Codex image-budget baseline promoted by `record_usage`
        //   (refresh_context=true), including a tool-free round.
        // A non-opt-in model without tool calls reads no extra copy.
        let mut encoded_images =
            if !assistant.tool_calls.is_empty() || self.model.uses_codex_image_budget() {
                Some(self.model.wire_request_images(&context))
            } else {
                None
            };
        if !assistant.tool_calls.is_empty() {
            self.request_videos = ordered_request_videos(&context);
        }
        if self.model.uses_codex_image_budget() {
            self.round_request_images = if assistant.tool_calls.is_empty() {
                encoded_images.take()
            } else {
                encoded_images.clone()
            };
        } else {
            self.round_request_images = None;
        }
        if !assistant.tool_calls.is_empty() {
            self.request_images = encoded_images.unwrap_or_default();
        }
        Ok(RoundOutput {
            assistant,
            usage,
            produced_content_delta,
        })
    }

    async fn run_loop(&mut self, specs: &[ToolSpec]) -> anyhow::Result<String> {
        let mut rounds = 0usize;
        loop {
            if let Some(limit) = self.max_tool_rounds
                && rounds >= limit
            {
                anyhow::bail!("tool call limit ({limit}) reached");
            }
            rounds += 1;
            self.drain_background();
            self.inject_pending_background().await?;
            // Codex image-budget pre-request safe point: user/tool images
            // committed since the last provider input are not in its
            // reported `input_tokens`, yet this request will carry them.
            // When their estimate alone crosses the 80% threshold, compact
            // before sending them instead of after the provider saw them.
            if self.take_image_auto_compact_request() {
                self.emit(AgentEvent::Display("──── auto-compacting… ────".into()));
                if let Err(error) = self.compact().await {
                    self.auto_compacted = false;
                    self.emit(AgentEvent::Display(format!(
                        "auto-compaction error: {error:#}"
                    )));
                }
                self.emit(AgentEvent::Display("──── auto-compaction ────".into()));
            }
            let round = self.complete_round(specs).await?;
            let RoundOutput {
                assistant,
                usage,
                produced_content_delta: produced_delta,
            } = round;
            self.record_usage(usage, true);
            // Auto-compact when usage exceeds 80% of the configured context
            // window (the decision estimate includes the local Codex image
            // budget on wires that opt in; the reported usage stays real).
            if let (Some(window), Some(input)) = (self.context_window, self.auto_compact_input())
                && window > 0
                && !self.auto_compacted
                && (input as u128) * 100 >= (window as u128) * 80
            {
                self.auto_compacted = true;
                self.emit(AgentEvent::Display("──── auto-compacting… ────".into()));
                if let Err(error) = self.compact().await {
                    self.auto_compacted = false;
                    self.emit(AgentEvent::Display(format!(
                        "auto-compaction error: {error:#}"
                    )));
                }
                self.emit(AgentEvent::Display("──── auto-compaction ────".into()));
            }
            if assistant.tool_calls.is_empty() {
                let answer = assistant.content.clone().unwrap_or_default();
                self.push_message(Message::Assistant(assistant));
                return Ok(answer);
            }

            if !produced_delta
                && let Some(content) = assistant
                    .content
                    .as_deref()
                    .filter(|content| !content.is_empty())
            {
                self.emit(AgentEvent::AssistantText(content.into()));
            }
            // Detector E lives in the runner's turn loop (the one path main and
            // subagent sessions take), not here: this direct-`run` path is
            // only used by tests.
            self.push_message(Message::Assistant(assistant.clone()));
            // Poll guard: the terminating unchanged-snapshot
            // get_background_tasks poll (3rd for subagents, 5th for the
            // main agent) returns an internal sentinel. The sentinel must
            // never enter history/UI — the committed content is the
            // model-facing POLL_ERROR — and the local latch only ends the
            // turn AFTER the full sibling batch, so every call in this
            // assistant batch gets a real ToolResult (no repair_tool_pairs
            // hole).
            let mut poll_terminate = false;
            // One reminder per sibling batch, however many calls started
            // background work (coalesced below).
            let mut background_started = false;
            for call in &assistant.tool_calls {
                self.emit(AgentEvent::ToolCall {
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                    call_id: Some(call.id.clone()),
                });
                let result = Self::execute_on(
                    &self.tools,
                    call,
                    &self.request_images,
                    &self.request_videos,
                    self.model.supports_audio(),
                    self.model.supports_vision(),
                )
                .await;
                if call.name == "get_background_tasks" && is_poll_guard_terminate(&result) {
                    poll_terminate = true;
                }
                if let Ok(output) = &result {
                    background_started |= output.background_started;
                }
                self.after_tool_entry(call, &result)
                    .await
                    .map_err(anyhow::Error::msg)?;
                // One canonical image-bearing Tool entry: the text summary
                // plus the structured image references ride on the Tool
                // message itself (no marker parsing, no synthetic User).
                // Non-vision models never see the images: the request copy
                // is stripped at send time (strip_images), while history
                // keeps them so a later vision model regains them.
                let (content, images, audios) = match &result {
                    Ok(output) => (
                        output.content.clone(),
                        output.images.clone(),
                        output.audios.clone(),
                    ),
                    Err(error) => (tool_error_content(error).to_owned(), Vec::new(), Vec::new()),
                };
                let is_error = result.is_err();
                self.emit(AgentEvent::ToolResult {
                    is_error,
                    content: content.clone(),
                    images: images.clone(),
                    audios: audios.clone(),
                    call_id: Some(call.id.clone()),
                });
                self.push_message(Message::Tool {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    content,
                    images,
                    audios,
                    is_error,
                    synthetic: false,
                });
            }
            if background_started {
                // The full sibling batch is recorded; the do-not-wait
                // guidance rides as a user-shaped Notice on the NEXT request
                // through the normal entry path (no UserPrompt, no extra
                // model call, no turn end).
                self.apply_entry(SessionEntry::Notice {
                    text: BACKGROUND_REMINDER.to_owned(),
                });
            }
            if poll_terminate {
                // The full batch is committed; emit the termination notice
                // and end the turn. A follow-up turn (queued prompt or a
                // background completion folded at turn end) starts with the
                // guard reset.
                self.emit(AgentEvent::Display(POLL_GUARD_TERMINATION_NOTICE.into()));
                return Ok(String::new());
            }
        }
    }

    /// Execute a tool call against a tool list and the fixed image slice of
    /// the request that produced the batch. Associated function (not a
    /// method) so the returned future does not borrow `&self`, keeping
    /// `Agent::run` futures `Send` for use in `tokio::spawn`.
    async fn execute_on(
        tools: &[Box<dyn Tool>],
        call: &ToolCall,
        images: &[ImagePart],
        videos: &[crate::video::VideoPart],
        audio: bool,
        vision: bool,
    ) -> Result<ToolOutput, String> {
        let arguments = serde_json::from_str(&call.arguments)
            .map_err(|error| format!("invalid JSON arguments: {error}"))?;
        let Some(tool) = tools.iter().find(|tool| tool.spec().name == call.name) else {
            return Err(format!("unknown tool: {}", call.name));
        };
        if tool.requires_audio() && !audio {
            return Err(format!(
                "{} is unavailable: the current model profile does not enable audio input (set `audio = true` on a Responses profile)",
                call.name
            ));
        }
        if tool.requires_vision() && !vision {
            return Err(format!(
                "{} is unavailable: the current model does not support image input",
                call.name
            ));
        }
        tool.execute_with_media(arguments, images, videos).await
    }

    fn emit(&mut self, event: AgentEvent) {
        if let Some(handler) = &mut self.event_handler {
            handler(event.clone());
        }
    }

    async fn inject_pending_background(&mut self) -> anyhow::Result<()> {
        while !self.pending_background.is_empty() {
            let entry = self.peek_background_entry().expect("pending entry");
            self.apply_entry(entry);
            self.ack_background_entry();
        }
        Ok(())
    }

    pub(crate) fn drain_background_ready(&mut self) {
        while let Ok(event) = self.background_receiver.try_recv() {
            let _ = self.apply_background_event(event, true);
        }
    }

    fn apply_background_event(
        &mut self,
        event: AgentEvent,
        fanout: bool,
    ) -> Option<(u64, String, Option<String>, BackgroundTrace)> {
        match event {
            AgentEvent::Notice(text) => {
                self.pending_background
                    .push_back(SessionEntry::Notice { text });
                None
            }
            AgentEvent::BackgroundCompleted {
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
                archived_only: _,
            } => {
                // The session's own policy decides the delivery marker; the
                // tool only ever sends `false`.
                let archived_only = self.deferred_background_delivery;
                self.pending_background
                    .push_back(SessionEntry::BackgroundCompletion {
                        id,
                        output: output.clone(),
                        label: label.clone(),
                        started_at_ms,
                        duration_ms,
                        exit_code,
                        signal: signal.clone(),
                        status: status.clone(),
                        kind: kind.clone(),
                        cancellation_source,
                        archived_only,
                    });
                if fanout && let Some(subscriber) = &self.subscriber {
                    let _ = subscriber.send(AgentEvent::BackgroundCompleted {
                        id,
                        output: output.clone(),
                        label: label.clone(),
                        started_at_ms,
                        duration_ms,
                        exit_code,
                        signal: signal.clone(),
                        status: status.clone(),
                        kind: kind.clone(),
                        cancellation_source,
                        archived_only,
                    });
                }
                Some((
                    id,
                    output,
                    label,
                    BackgroundTrace {
                        started_at_ms,
                        duration_ms,
                        exit_code,
                        signal,
                        status,
                        kind,
                        cancellation_source,
                    },
                ))
            }
            _ => None,
        }
    }

    pub(crate) async fn wait_background_ready(&mut self) -> bool {
        loop {
            match self.background_receiver.recv().await {
                Some(event @ AgentEvent::Notice(_))
                | Some(event @ AgentEvent::BackgroundCompleted { .. }) => {
                    let _ = self.apply_background_event(event, false);
                    return true;
                }
                Some(_) => {}
                None => return false,
            }
        }
    }

    pub(crate) fn peek_background_entry(&self) -> Option<SessionEntry> {
        self.pending_background.front().cloned()
    }

    /// Whether any queued background ingress must be seen by the model.
    pub(crate) fn has_pending_model_ingress(&self) -> bool {
        self.pending_background.iter().any(|entry| {
            matches!(
                entry,
                SessionEntry::Notice { .. } | SessionEntry::BackgroundCompletion { .. }
            )
        })
    }

    pub(crate) fn ack_background_entry(&mut self) {
        let Some(_) = self.pending_background.front() else {
            return;
        };
        if let Some(entry) = self.pending_background.pop_front()
            && let SessionEntry::BackgroundCompletion { id, .. } = entry
        {
            self.running_background.remove(&id);
        }
    }

    pub(crate) fn take_auto_compact_request(&mut self) -> bool {
        let requested = matches!(
            (self.context_window, self.auto_compact_input()),
            (Some(window), Some(input))
                if window > 0
                    && !self.auto_compacted
                    && (input as u128) * 100 >= (window as u128) * 80
        );
        if requested {
            self.auto_compacted = true;
        }
        requested
    }

    /// Pre-request trigger for the Codex image budget: user/tool images
    /// (including video frames) committed AFTER the most recent provider
    /// input are not covered by its reported `input_tokens`, yet the NEXT
    /// provider request will carry them. When that local estimate is what
    /// pushes the request over the 80% threshold — the reported input
    /// itself is still below it, because a text-driven overage belongs to
    /// the ordinary post-round trigger — request an auto-compaction before
    /// the request is sent.
    ///
    /// Loop safety: it never fires without an uncounted image budget (> 0),
    /// and the first provider input after the compaction folds those images
    /// into the baseline, so the same images can never trigger twice. The
    /// latch is the same `auto_compacted` flag every other trigger shares.
    pub(crate) fn take_image_auto_compact_request(&mut self) -> bool {
        let requested = match (self.context_window, self.last_context_input) {
            (Some(window), Some(input))
                if window > 0 && !self.auto_compacted && self.model.uses_codex_image_budget() =>
            {
                let images = self.pending_image_budget_tokens();
                images > 0
                    && (input as u128) * 100 < (window as u128) * 80
                    && (input.saturating_add(images) as u128) * 100 >= (window as u128) * 80
            }
            _ => false,
        };
        if requested {
            self.auto_compacted = true;
        }
        requested
    }

    pub(crate) fn reset_auto_compact_request(&mut self) {
        self.auto_compacted = false;
    }

    /// Successful-compaction latch reset (runner's `compact_operation`
    /// success path). Unlike `reset_auto_compact_request` (the failure /
    /// cancel path, whose semantics must stay untouched), this only clears
    /// the latch: `last_context_input` keeps its pre-compaction baseline
    /// (refresh_context=false), so the next regular round re-evaluates it
    /// against the window in the run loop.
    ///
    /// Debounce: this is safe because the run loop re-checks
    /// `last_context_input` only at the END of a regular round. If that
    /// round turned the page on the still-large current turn, the fresh
    /// `last_context_input` reflects the post-compaction real size — below
    /// 80% it stays silent. If the current turn is still huge (didn't turn
    /// the page), the end of the NEXT round evaluates it once more — never
    /// twice within the same round.
    pub(crate) fn clear_auto_compacted(&mut self) {
        self.auto_compacted = false;
    }

    fn drain_background(&mut self) {
        self.drain_background_ready();
    }
}

fn is_detached_background_call(call: &ToolCall) -> bool {
    serde_json::from_str::<Value>(&call.arguments)
        .ok()
        .and_then(|value| value.get("detached").and_then(Value::as_bool))
        .unwrap_or(false)
}

fn started_task_id(output: &str) -> Option<u64> {
    output
        .strip_prefix("started background task ")?
        .split_once(':')?
        .0
        .parse()
        .ok()
}

/// The trailing `[session: <id>]` tag a delegate completion notice carries:
/// the child subagent's own session id, exactly what `send_message`'s
/// `target` expects. The id is the one the delegate wrapper already writes on
/// the completion output's first line (`subagent session: …` on a fresh
/// spawn/continuation, `fork session: …` on a fork), so no extra event field
/// has to be threaded through the session schema. `kind` gates the tag to
/// delegate tasks: bash completions have a shell `kind`, so their notice text
/// stays byte-identical. The id is returned verbatim (never truncated) — it
/// must stay copy-pasteable.
pub(crate) fn background_session_tag(kind: Option<&str>, output: &str) -> Option<String> {
    if kind != Some("delegate") {
        return None;
    }
    let first = output.lines().next()?;
    let id = first
        .strip_prefix("subagent session: ")
        .or_else(|| first.strip_prefix("fork session: "))?
        .trim();
    (!id.is_empty()).then(|| format!(" [session: {id}]"))
}

/// Bytes of a completion's output shown verbatim in the batched Notice. The
/// Notice is a SIGNAL with a pointer, never a stand-in for the report: a long
/// build log must not swallow the turn's context, and no preview may be read
/// as a verdict.
const BACKGROUND_NOTICE_PREVIEW_BYTES: usize = 512;

/// A short, UTF-8-safe preview of one completion's output for the batch
/// Notice. It states how much it shows and never asserts a result.
fn bounded_preview(output: &str) -> String {
    if output.len() <= BACKGROUND_NOTICE_PREVIEW_BYTES {
        return output.to_owned();
    }
    let shown = crate::output_receipt::utf8_back_boundary(
        output.as_bytes(),
        BACKGROUND_NOTICE_PREVIEW_BYTES,
    );
    format!(
        "{}\n  … ({} of {} bytes shown)",
        &output[..shown],
        shown,
        output.len()
    )
}

pub fn preview(text: &str, max_chars: usize) -> String {
    let total: Vec<char> = text.chars().collect();
    if total.len() <= max_chars || max_chars <= 1 {
        // max_chars 0 → empty; max_chars 1 → a single ellipsis only
        if max_chars == 0 {
            return String::new();
        }
        if total.len() <= max_chars {
            return text.to_owned();
        }
        // max_chars == 1 and text longer than 1: show just "…"
        return "\u{2026}".to_owned();
    }
    // Keep a 2:1 head-to-tail ratio within a budget of max_chars (including "…").
    let marker_len = 1; // "…"
    let available = max_chars - marker_len;
    let head_count = (available * 2 / 3).max(1);
    let tail_count = available - head_count;
    let head: String = total[..head_count].iter().collect();
    let tail: String = total[total.len() - tail_count..].iter().collect();
    format!("{head}\u{2026}{tail}")
}

#[cfg(test)]
mod tests;
