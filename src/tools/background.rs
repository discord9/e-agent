use super::*;

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::Duration;

use crate::agent::{AgentEvent, BackgroundTrace, CancellationSource, preview};

use super::bash::{Shell, run_bash_with_stall_state};

#[derive(Clone)]
pub struct BackgroundTasks {
    registry: Arc<BackgroundRegistry>,
    /// Compatibility sender for callers which schedule directly on a registry
    /// (delegates do this). Bash deliberately does not use this field.
    /// Wrapped in `Arc<Mutex<Option<_>>>` so that `Agent::new`'s
    /// `set_event_sender` on one clone (the Delegate tool's) is visible to
    /// every other clone (e.g. the LiveSession's), which share the registry.
    pub(crate) sender:
        Arc<std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<AgentEvent>>>>,
    /// Background bash timeout; `None` = no timeout (run forever). Explicit
    /// background/detached tasks count from spawn, a promoted foreground
    /// command from its promotion.
    timeout: Option<Duration>,
    /// `[sandbox]` cell for registry-origin spawns ([`BackgroundTasks::start`]);
    /// bash facades pass their own per-dispatch snapshot.
    sandbox: crate::config::SandboxPolicy,
    /// Test hook: the silence threshold a spawned command's monitor uses, so a
    /// monitoring decision is observable without waiting the real five minutes.
    #[cfg(test)]
    stall_threshold: Duration,
}

struct BackgroundRegistry {
    next_id: AtomicU64,
    running: std::sync::Mutex<Vec<RunningTask>>,
}

type Completion =
    Arc<std::sync::Mutex<Option<Box<dyn FnOnce(u64, String, BackgroundTrace) + Send>>>>;
type ForegroundResult = Arc<std::sync::Mutex<Option<Result<String, String>>>>;

enum ForegroundRoute {
    Open(tokio::sync::oneshot::Sender<Result<String, String>>),
    Adopted,
    Delivered,
}

struct ForegroundWaitGuard {
    background: BackgroundTasks,
    id: Arc<AtomicU64>,
    route: Arc<std::sync::Mutex<ForegroundRoute>>,
}

impl Drop for ForegroundWaitGuard {
    fn drop(&mut self) {
        if matches!(*self.route.lock().unwrap(), ForegroundRoute::Open(_)) {
            let id = self.id.load(Ordering::Acquire);
            if id != 0 {
                self.background
                    .cancel_with_source(id, CancellationSource::User);
            }
        }
    }
}

pub(crate) enum ForegroundOutcome {
    Done(Result<String, String>),
    Adopted(String),
}

/// Structured exit metadata of a finished background task's underlying run,
/// written by the task's own work through an out-slot (bash: `run_bash`
/// records code/signal/status; delegate: the subagent result's success
/// flag). `spawn_inner` merges it with the task's start/duration timing
/// into the completion [`BackgroundTrace`] passed to the widened
/// `on_complete` callback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskExit {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    /// "completed" | "failed" | "killed".
    pub status: Option<String>,
    /// Explicit cancellation source recorded by work-owned termination paths
    /// such as a configured background timeout.
    pub cancellation_source: Option<CancellationSource>,
}

/// Shared out-slot for a task's exit metadata, following the
/// `process_group_slot` pattern: the work closure writes it, `spawn_inner`
/// reads it at finish time.
pub type ExitSlot = Arc<std::sync::Mutex<TaskExit>>;

/// A fresh, empty exit slot for callers that record no structured exit
/// metadata (their trace still carries start/duration/kind).
pub fn new_exit_slot() -> ExitSlot {
    Arc::new(std::sync::Mutex::new(TaskExit::default()))
}

/// Fill a task's exit slot with a truthful `failed` status when it is still
/// empty. Shell spawn/IO failures return from `run_bash` BEFORE the slot is
/// populated, which would otherwise leave the completion trace with
/// start/duration/kind but no status. Explicit metadata already written by
/// the timeout/cancel paths (`killed`/SIGKILL) is preserved.
pub(super) fn foreground_cancel_result(
    output: String,
    trace: &BackgroundTrace,
    result: Option<Result<String, String>>,
) -> Result<String, String> {
    if trace.status.as_deref() == Some("killed") && output.contains("background task cancelled") {
        Err(output)
    } else {
        result.unwrap_or(Err(output))
    }
}

pub(super) fn mark_failed_if_empty(exit: &mut TaskExit) {
    if exit.status.is_none() {
        exit.exit_code = None;
        exit.signal = None;
        exit.status = Some("failed".into());
    }
}

impl RunningTask {
    /// The completion trace at finish time: start/duration timing from the
    /// registry push, exit fields from the task's own work out-slot, and
    /// the kind derived from the shell (`None` shell = delegate).
    fn completion_trace(&self) -> BackgroundTrace {
        let exit = self.exit.lock().unwrap();
        BackgroundTrace {
            started_at_ms: self.started_at_ms,
            duration_ms: Some(self.started_at.elapsed().as_millis() as u64),
            exit_code: exit.exit_code,
            signal: exit.signal.clone(),
            status: exit.status.clone(),
            kind: self
                .shell_name
                .clone()
                .map(|name| name.to_ascii_lowercase())
                .or_else(|| Some("delegate".to_owned())),
            cancellation_source: self.cancellation_source.or(exit.cancellation_source),
        }
    }
}

/// A live, read-only snapshot of a background task's combined stdout+stderr
/// tail (capped at 16KB), shared between the running `bash` capture and the
/// TUI panel. Only `BackgroundTasks::start` attaches one.
pub type OutputSlot = Arc<std::sync::Mutex<Vec<u8>>>;

const SLOT_LIMIT: usize = 16 * 1024;

/// State for the one task kind that is monitored: a bash shell owned by a
/// session and carrying a live completion channel — a subagent's
/// `background: true` task, or a foreground command of that session that
/// overran its residence threshold (adoption does not change the in-flight
/// task, so the monitor is armed at spawn). A main-session task
/// (`owner_session = None`) is not monitored on either path, and a detached
/// task has no completion channel and no monitor. Activity and warning
/// eligibility share one mutex so the final deadline check and send are
/// linearized with exit and cancellation.
pub(super) struct MonitoredTaskState {
    pub(super) last_output: tokio::time::Instant,
    pub(super) eligible: bool,
    #[cfg(test)]
    deadline_hook: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
}

fn new_monitored_state() -> Arc<std::sync::Mutex<MonitoredTaskState>> {
    Arc::new(std::sync::Mutex::new(MonitoredTaskState {
        last_output: tokio::time::Instant::now(),
        eligible: true,
        #[cfg(test)]
        deadline_hook: None,
    }))
}

pub(super) fn slot_append(slot: &OutputSlot, chunk: &[u8]) {
    let mut output = slot.lock().unwrap();
    output.extend_from_slice(chunk);
    if output.len() > SLOT_LIMIT {
        let excess = output.len() - SLOT_LIMIT;
        output.drain(..excess);
    }
}

/// Full combined stdout+stderr of a background bash task, keep-first capped
/// at [`FULL_SPOOL_LIMIT`]. The 16 KiB tail slot (panel preview, model-facing
/// output) is untouched; the TUI detail view reads the full output
/// exclusively through [`TaskSpool::window`]. The Arc in [`RunningTask`]
/// keeps the data alive after the task leaves the registry, so a finished
/// task's output stays paged in the detail view.
pub struct TaskSpool {
    state: std::sync::Mutex<SpoolState>,
    activity: Option<Arc<std::sync::Mutex<MonitoredTaskState>>>,
}

pub(super) const FULL_SPOOL_LIMIT: usize = 16 * 1024 * 1024; // 16 MiB keep-first
pub(super) const CHECKPOINT_INTERVAL: usize = 256; // one (line_no, byte_offset) per 256 lines
pub(super) const LINE_TRUNCATED_MARKER: &str = " [line truncated]";

struct SpoolState {
    /// Append-only bytes; stops growing (and sets `truncated`) at the cap.
    bytes: Vec<u8>,
    /// Completed lines (`\n` count), maintained incrementally on append.
    line_count: usize,
    /// Sparse index: line `line_no` (0-based) starts at `byte_offset`.
    checkpoints: Vec<(usize, usize)>,
    /// Whether the keep-first cap was hit (tail is missing).
    truncated: bool,
}

impl Default for TaskSpool {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskSpool {
    pub fn new() -> Self {
        Self::with_monitor(None)
    }

    fn with_monitor(activity: Option<Arc<std::sync::Mutex<MonitoredTaskState>>>) -> Self {
        Self {
            state: std::sync::Mutex::new(SpoolState {
                bytes: Vec::new(),
                line_count: 0,
                checkpoints: Vec::new(),
                truncated: false,
            }),
            activity,
        }
    }

    /// Append a chunk, maintaining the line count and sparse checkpoints.
    /// Once the cap is reached further bytes are discarded.
    pub fn append(&self, chunk: &[u8]) {
        self.append_with_slot(None, chunk);
    }

    /// Capture output and update the private activity state and public tail as
    /// one serialized operation. Both stdout and stderr of a task use this.
    pub(super) fn append_with_slot(&self, slot: Option<&OutputSlot>, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if let Some(activity) = &self.activity {
            let mut activity = activity.lock().unwrap();
            activity.last_output = tokio::time::Instant::now();
        }
        if let Some(slot) = slot {
            let mut output = slot.lock().unwrap();
            output.extend_from_slice(chunk);
            if output.len() > SLOT_LIMIT {
                let excess = output.len() - SLOT_LIMIT;
                output.drain(..excess);
            }
        }
        let mut state = self.state.lock().unwrap();
        if !state.truncated {
            let room = FULL_SPOOL_LIMIT.saturating_sub(state.bytes.len());
            let take = chunk.len().min(room);
            if take < chunk.len() {
                state.truncated = true;
            }
            let base = state.bytes.len();
            state.bytes.extend_from_slice(&chunk[..take]);
            let mut line = state.line_count;
            for (index, byte) in chunk[..take].iter().enumerate() {
                if *byte == b'\n' {
                    line += 1;
                    if line.is_multiple_of(CHECKPOINT_INTERVAL) {
                        state.checkpoints.push((line, base + index + 1));
                    }
                }
            }
            state.line_count = line;
        }
        drop(state);
    }

    /// Update a task's private activity state and its optional public slot.
    /// Unmonitored callers retain the old slot-only behavior when no spool is
    /// supplied.
    pub(super) fn capture_append(
        slot: Option<&OutputSlot>,
        spool: Option<&Arc<TaskSpool>>,
        chunk: &[u8],
    ) {
        if let Some(spool) = spool {
            spool.append_with_slot(slot, chunk);
        } else if let Some(slot) = slot {
            slot_append(slot, chunk);
        }
    }

    /// Total recorded bytes (never exceeds [`FULL_SPOOL_LIMIT`]).
    pub fn len(&self) -> usize {
        self.state.lock().unwrap().bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total lines: completed lines plus a final unterminated line.
    pub fn line_count(&self) -> usize {
        let state = self.state.lock().unwrap();
        state.line_count + usize::from(has_partial_tail(&state))
    }

    /// Whether the keep-first cap was hit.
    pub fn truncated(&self) -> bool {
        self.state.lock().unwrap().truncated
    }

    /// Full spool contents (keep-first capped at [`FULL_SPOOL_LIMIT`]),
    /// cloned under the lock. The web `/output` endpoint serves these raw
    /// bytes; lossy UTF-8 decoding happens at the wire boundary.
    pub fn bytes(&self) -> Vec<u8> {
        self.state.lock().unwrap().bytes.clone()
    }

    /// A line-aligned window starting at 0-based spool line `start_line`,
    /// at most `max_lines` lines and `max_bytes` bytes of content. Line
    /// content is UTF-8-lossy decoded (matching the panel preview); a
    /// partial trailing character on the final unterminated line is clamped
    /// away until the character completes. A single line that exceeds the
    /// byte budget keeps its tail plus a truncation marker. Returns `None`
    /// when `start_line` is past the end of the spool.
    pub fn window(
        &self,
        start_line: usize,
        max_lines: usize,
        max_bytes: usize,
    ) -> Option<SpoolWindow> {
        let state = self.state.lock().unwrap();
        let total = state.line_count + usize::from(has_partial_tail(&state));
        if start_line >= total {
            return None;
        }
        let max_lines = max_lines.max(1);
        let max_bytes = max_bytes.max(1);
        let mut cursor = line_offset(&state, start_line);
        let mut lines = Vec::new();
        let mut used = 0usize;
        while lines.len() < max_lines && cursor < state.bytes.len() && used < max_bytes {
            let line_end = state.bytes[cursor..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(state.bytes.len(), |pos| cursor + pos);
            // The final unterminated line clamps a partial trailing char;
            // terminated lines decode lossy like the panel preview.
            let content_end = if line_end < state.bytes.len() {
                line_end
            } else {
                utf8_floor(&state.bytes, line_end)
            };
            let content_len = content_end - cursor;
            if used + content_len > max_bytes {
                // Single line exceeds the remaining budget: keep its tail.
                // Skip it entirely when even the marker would not fit.
                let budget = max_bytes - used;
                if budget >= LINE_TRUNCATED_MARKER.len() {
                    lines.push(truncated_tail_line(
                        &state.bytes,
                        cursor,
                        content_end,
                        budget,
                    ));
                }
                break;
            }
            lines.push(String::from_utf8_lossy(&state.bytes[cursor..content_end]).into_owned());
            used += content_len;
            if line_end >= state.bytes.len() {
                break;
            }
            cursor = line_end + 1;
        }
        Some(SpoolWindow {
            lines,
            first_line: start_line,
            line_count: total,
            truncated: state.truncated,
        })
    }
}

/// A line-aligned slice of a [`TaskSpool`], for the TUI detail view.
pub struct SpoolWindow {
    /// Line contents (no trailing newlines), lossy-decoded.
    pub lines: Vec<String>,
    /// 0-based spool line number of `lines[0]`.
    pub first_line: usize,
    /// Total lines in the spool (completed plus a final unterminated line).
    pub line_count: usize,
    /// Whether the spool hit its keep-first cap (tail is missing).
    pub truncated: bool,
}

/// Whether the spool ends in a line without a trailing newline.
fn has_partial_tail(state: &SpoolState) -> bool {
    state.bytes.last().is_some_and(|byte| *byte != b'\n')
}

/// Byte offset where 0-based `line` starts: binary-search the sparse
/// checkpoints, then scan forward at most [`CHECKPOINT_INTERVAL`] newlines.
fn line_offset(state: &SpoolState, line: usize) -> usize {
    let (mut cp_line, mut offset) = (0usize, 0usize);
    match state.checkpoints.binary_search_by_key(&line, |&(l, _)| l) {
        Ok(index) => {
            cp_line = state.checkpoints[index].0;
            offset = state.checkpoints[index].1;
        }
        Err(index) if index > 0 => {
            cp_line = state.checkpoints[index - 1].0;
            offset = state.checkpoints[index - 1].1;
        }
        Err(_) => {}
    }
    while cp_line < line && offset < state.bytes.len() {
        if state.bytes[offset] == b'\n' {
            cp_line += 1;
        }
        offset += 1;
    }
    offset
}

/// Round a byte offset down to a UTF-8 boundary: a partial trailing
/// multi-byte character is dropped until it completes. (tui.rs has its own
/// `&str`-based helpers; this one works on raw bytes.)
fn utf8_floor(bytes: &[u8], end: usize) -> usize {
    let end = end.min(bytes.len());
    match std::str::from_utf8(&bytes[..end]) {
        Ok(_) => end,
        Err(error) => error.valid_up_to(),
    }
}

/// Tail of a single over-long line within `budget` bytes, plus a marker.
/// The cut never splits a multi-byte character.
fn truncated_tail_line(bytes: &[u8], start: usize, end: usize, budget: usize) -> String {
    let mut tail_start = end.saturating_sub(budget.saturating_sub(LINE_TRUNCATED_MARKER.len()));
    if tail_start > start {
        while tail_start < end && (bytes[tail_start] & 0xC0) == 0x80 {
            tail_start += 1;
        }
    }
    let mut text = String::from_utf8_lossy(&bytes[tail_start..end]).into_owned();
    if tail_start > start {
        text.push_str(LINE_TRUNCATED_MARKER);
    }
    text
}

/// Bytes of a task's output quoted in a parent-facing stall Notice. Smaller
/// than the 16 KiB panel tail: a Notice is a nudge to go look, not a log.
pub(super) const QUIET_TAIL_LIMIT: usize = 1024;

/// The LAST [`QUIET_TAIL_LIMIT`] bytes of a task's output as lossy text,
/// starting on a character boundary (an empty tail means "no output").
fn limited_tail(bytes: &[u8]) -> String {
    let mut start = bytes.len().saturating_sub(QUIET_TAIL_LIMIT);
    while start < bytes.len() && (bytes[start] & 0xC0) == 0x80 {
        start += 1;
    }
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

struct RunningTask {
    id: u64,
    label: String,
    /// Hidden foreground residence tasks become visible only after adoption.
    visible: bool,
    /// Full untruncated command for bash tasks (`None` for delegate tasks).
    /// The label is preview-truncated at spawn time, so the detail view
    /// reads this field to show the complete command.
    full_command: Option<String>,
    role: Option<String>,
    process_group: Arc<AtomicI32>,
    handle: tokio::task::JoinHandle<()>,
    /// Delegate-only cancellation target; cancelling the registry entry aborts
    /// this child runner while leaving the wrapper entry alive.
    cancel_target: Option<tokio::task::AbortHandle>,
    /// Tool name of the shell that ran this task ("bash"/"pwsh"); `None`
    /// for delegate tasks. Drives the `kind` shown in task lists.
    shell_name: Option<String>,
    output: Option<OutputSlot>,
    spool: Option<Arc<TaskSpool>>,
    display_meta: Option<TaskDisplayMeta>,
    /// The session that started this task (`Some` for subagent bash tasks,
    /// `None` = unknown / main session). The registry is shared across
    /// sessions, so the listing session id is not the initiator.
    owner_session: Option<String>,
    completion: Completion,
    monitored: Option<Arc<std::sync::Mutex<MonitoredTaskState>>>,
    /// When the task was pushed to the registry (wall clock, epoch ms).
    started_at_ms: Option<u64>,
    /// Monotonic start instant; `elapsed()` at finish yields the duration.
    /// Tokio's clock, not `std`'s: a stall decision ("running for 15 minutes")
    /// then follows the same clock as `MonitoredTaskState::last_output`, and a
    /// paused test clock can advance both together.
    started_at: tokio::time::Instant,
    /// The command timeout this task runs under (`None` = unlimited), for
    /// the parent-side stall diagnostic. A foreground task arms it only when
    /// promoted; the command's own run applies the deadline.
    timeout: Option<Duration>,
    /// Exit metadata out-slot written by the work closure (bash:
    /// `run_bash`'s out-slot; delegate: the subagent result success flag).
    exit: ExitSlot,
    /// Set only by an explicit background-task cancellation path.
    cancellation_source: Option<CancellationSource>,
}

/// Structured metadata for delegate-task display in the F2 task panel.
/// Avoids label/string re-parsing. Only populated for delegate tasks.
#[derive(Clone, Debug, Default)]
pub struct TaskDisplayMeta {
    /// Effective delegate execution mode (`true` for background).
    pub background: bool,
    /// Explicit user-provided workspace path (trimmed, non-empty); `None`
    /// means the parent's default workspace was inherited.
    pub workspace: Option<String>,
    /// The subagent's session id (delegate tasks only); lets the web task
    /// panel jump straight to the subagent's transcript without label matching.
    pub subagent_session_id: Option<String>,
    /// The resumed subagent session id (`delegate resume: "<id>"`); `None`
    /// otherwise. Lets the task panel show that the subagent is a continuation.
    pub resume: Option<String>,
}

/// A snapshot of one running background task, for display.
#[derive(Clone, Debug)]
pub struct BackgroundTaskInfo {
    pub id: u64,
    pub label: String,
    /// Full untruncated command for bash tasks; `None` for delegate tasks.
    /// The detail view renders this instead of the truncated label.
    pub full_command: Option<String>,
    pub role: Option<String>,
    /// "bash" for background shell commands, "delegate" for subagent tasks.
    pub kind: String,
    /// Combined stdout/stderr tail so far; empty for non-bash tasks.
    pub output: Vec<u8>,
    /// Delegate-specific display metadata; `None` for non-delegate tasks.
    pub display_meta: Option<TaskDisplayMeta>,
    /// The session that started this task (`Some` for subagent bash tasks,
    /// `None` = unknown / main session). Differs from the listing
    /// `session_id` (the registry owner) when a subagent ran the command.
    pub owner_session: Option<String>,
    /// Epoch milliseconds at task start (`None` when the clock read failed
    /// or the row predates the field).
    pub started_at_ms: Option<u64>,
}

pub(crate) struct BackgroundTaskMetadata {
    pub id: u64,
    pub label: String,
    pub full_command: Option<String>,
    pub subagent_session_id: Option<String>,
}

/// One candidate from [`BackgroundTasks::quiet_owned_bash`]: identity plus the
/// silent-stretch token. Command, run/silence, and output tail are built only
/// by the final decision, so a candidate that goes stale never reads (or
/// acts on) data the Notice would no longer quote.
pub struct QuietBashCandidate {
    pub id: u64,
    /// Identity of THIS silent stretch: it changes exactly when new output
    /// arrives, so a caller can report one stretch once and only once.
    pub quiet_since: tokio::time::Instant,
}

/// The final, revalidated view of a silent task used to build a stall Notice
/// (see [`BackgroundTasks::if_still_quiet`]).
pub struct QuietBashTask {
    pub id: u64,
    /// Bounded single-line preview of the real command (`full_command`),
    /// falling back to the registry label only when no full command exists.
    /// The label is a caller-supplied title, not necessarily the command.
    pub command: String,
    /// How long the command has been running.
    pub run: Duration,
    /// How long since its last byte of output (from the start when it has
    /// never printed anything).
    pub silence: Duration,
    /// Limited tail of the combined stdout+stderr (empty = no output yet).
    pub tail: String,
    /// The command timeout the task was started with, when it has one.
    pub timeout: Option<Duration>,
}

/// Bound on the command preview quoted in a stall Notice: a nudge to go look,
/// not the task panel's full command.
const QUIET_COMMAND_PREVIEW: usize = 200;

/// The command a stall Notice quotes. `label` is a caller-supplied title, not
/// necessarily the command, so prefer the full command and flatten it onto one
/// bounded line.
fn quiet_command(task: &RunningTask) -> String {
    let command = task.full_command.as_deref().unwrap_or(&task.label);
    let one_line = command.split_whitespace().collect::<Vec<_>>().join(" ");
    preview(&one_line, QUIET_COMMAND_PREVIEW)
}

/// Build a reportable silent-task snapshot. The caller holds the registry
/// lock and this task's monitored-state lock; the tail slot is read under the
/// same registry → monitor → output order used everywhere else.
fn quiet_snapshot(
    task: &RunningTask,
    state: &MonitoredTaskState,
    now: tokio::time::Instant,
    min_run: Duration,
    min_silence: Duration,
) -> Option<QuietBashTask> {
    if !state.eligible {
        return None;
    }
    let silence = now.saturating_duration_since(state.last_output);
    let run = now.saturating_duration_since(task.started_at);
    if silence < min_silence || run < min_run {
        return None;
    }
    let tail = task
        .output
        .as_ref()
        .map(|slot| slot.lock().unwrap().clone())
        .unwrap_or_default();
    Some(QuietBashTask {
        id: task.id,
        command: quiet_command(task),
        run,
        silence,
        tail: limited_tail(&tail),
        timeout: task.timeout,
    })
}

impl BackgroundTasks {
    pub(crate) fn metadata(&self) -> Vec<BackgroundTaskMetadata> {
        self.registry
            .running
            .lock()
            .unwrap()
            .iter()
            .filter(|task| task.visible)
            .map(|task| BackgroundTaskMetadata {
                id: task.id,
                label: task.label.clone(),
                full_command: task.full_command.clone(),
                subagent_session_id: task
                    .display_meta
                    .as_ref()
                    .and_then(|meta| meta.subagent_session_id.clone()),
            })
            .collect()
    }

    pub(super) fn new(timeout: Option<Duration>, sandbox: crate::config::SandboxPolicy) -> Self {
        Self {
            registry: Arc::new(BackgroundRegistry {
                next_id: AtomicU64::new(1),
                running: std::sync::Mutex::new(Vec::new()),
            }),
            sender: Arc::new(std::sync::Mutex::new(None)),
            timeout,
            sandbox,
            #[cfg(test)]
            stall_threshold: STALL_THRESHOLD,
        }
    }

    /// Test hook: shorten the stall threshold of commands spawned from now on
    /// (default [`STALL_THRESHOLD`]), so a test can observe the five-minute
    /// silence warning without waiting five minutes of wall clock.
    #[cfg(test)]
    pub(super) fn set_stall_threshold(&mut self, threshold: Duration) {
        self.stall_threshold = threshold;
    }

    /// Set the channel used to deliver background completions. Called by the
    /// agent for tools that hold a shared clone of this registry.
    pub fn set_event_sender(&mut self, sender: tokio::sync::mpsc::UnboundedSender<AgentEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }

    /// Whether background completion delivery is currently usable.
    ///
    /// This is a read-only preflight; spawning still performs its own final
    /// sender check to guard against the receiver closing in the meantime.
    pub fn completion_delivery_available(&self) -> bool {
        self.sender
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|sender| !sender.is_closed())
    }

    /// Test hook: the process-group id of a live background task — the
    /// sandboxed command's `bwrap` pid, whose `/proc/<pid>/cmdline` shows the
    /// policy snapshot it was dispatched with.
    #[cfg(test)]
    pub(super) fn process_group_of(&self, id: u64) -> Option<i32> {
        self.registry
            .running
            .lock()
            .unwrap()
            .iter()
            .find(|task| task.id == id)
            .map(|task| task.process_group.load(Ordering::Acquire))
            .filter(|pid| *pid != 0)
    }

    #[cfg(test)]
    pub(crate) fn all_running_ids(&self) -> Vec<u64> {
        self.registry
            .running
            .lock()
            .unwrap()
            .iter()
            .map(|task| task.id)
            .collect()
    }

    /// Snapshot of currently running background tasks, for the TUI panel.
    pub fn running(&self) -> Vec<BackgroundTaskInfo> {
        self.registry
            .running
            .lock()
            .unwrap()
            .iter()
            .filter(|task| task.visible)
            .map(|task| BackgroundTaskInfo {
                id: task.id,
                label: task.label.clone(),
                full_command: task.full_command.clone(),
                role: task.role.clone(),
                kind: task.shell_name.clone().unwrap_or_else(|| "delegate".into()),
                output: task
                    .output
                    .as_ref()
                    .map(|slot| slot.lock().unwrap().clone())
                    .unwrap_or_default(),
                display_meta: task.display_meta.clone(),
                owner_session: task.owner_session.clone(),
                started_at_ms: task.started_at_ms,
            })
            .collect()
    }

    /// Full-output spool of a running bash task; `None` for delegate tasks
    /// and tasks without an output spool. The returned Arc keeps the data
    /// alive after the task finishes, so the TUI detail view can keep
    /// paging through a completed task's output.
    pub fn spool(&self, id: u64) -> Option<Arc<TaskSpool>> {
        self.registry
            .running
            .lock()
            .unwrap()
            .iter()
            .find(|task| task.id == id)
            .and_then(|task| task.spool.clone())
    }

    /// Full combined stdout+stderr of a running bash task (keep-first
    /// capped at [`FULL_SPOOL_LIMIT`]); `None` for unknown task ids and
    /// delegate tasks (which have no output spool). Unlike
    /// [`Self::running`]'s 16 KiB output tail this is the untruncated full
    /// output — the web frontend polls it via
    /// `GET /api/sessions/{id}/tasks/{task_id}/output`.
    pub fn output(&self, id: u64) -> Option<Vec<u8>> {
        self.registry
            .running
            .lock()
            .unwrap()
            .iter()
            .find(|task| task.id == id)
            .and_then(|task| task.spool.as_ref().map(|spool| spool.bytes()))
    }

    /// The `owner_session`'s own live bash tasks that have been running for at
    /// least `min_run` and have produced no output for at least `min_silence`
    /// (silence is measured from the start, so a command that never printed
    /// anything counts from its spawn).
    ///
    /// This is a second READER of the state `monitor_stalls` guards, never a
    /// second monitor: a task only matches while its [`MonitoredTaskState`] is
    /// still `eligible`, and eligibility is cleared under the same mutex that
    /// finishes, times out, or cancels a task — so a task that just exited can
    /// never be reported. Main-session tasks (`owner_session = None`) and
    /// detached tasks (no completion channel, hence no monitored state) never
    /// match, exactly like the five-minute bash warning.
    pub fn quiet_owned_bash(
        &self,
        owner_session: &str,
        min_run: Duration,
        min_silence: Duration,
    ) -> Vec<QuietBashCandidate> {
        let now = tokio::time::Instant::now();
        let running = self.registry.running.lock().unwrap();
        let mut quiet: Vec<QuietBashCandidate> = running
            .iter()
            .filter(|task| task.owner_session.as_deref() == Some(owner_session))
            .filter(|task| task.shell_name.is_some())
            .filter_map(|task| {
                let state = task.monitored.as_ref()?.lock().unwrap();
                if !state.eligible {
                    return None;
                }
                let silence = now.saturating_duration_since(state.last_output);
                let run = now.saturating_duration_since(task.started_at);
                (silence >= min_silence && run >= min_run).then_some(QuietBashCandidate {
                    id: task.id,
                    quiet_since: state.last_output,
                })
            })
            .collect();
        // Stable notice order, independent of registry insertion timing.
        quiet.sort_by_key(|task| task.id);
        quiet
    }

    /// Whether this child's parent delegate/fork wrapper was already
    /// cancelled. The wrapper is the registry entry carrying the child session
    /// id in its display metadata; `cancel_matching` records the accepted
    /// cancellation in `cancellation_source` under the SAME registry lock that
    /// [`Self::if_still_quiet`] holds, before it aborts the child runner. So a
    /// cancellation that won before this read suppresses the candidate, and
    /// one accepted after the read is ordered after the Notice.
    fn parent_delegate_cancelled(running: &[RunningTask], child_session: &str) -> bool {
        running.iter().any(|task| {
            task.cancel_target.is_some()
                && task.cancellation_source.is_some()
                && task
                    .display_meta
                    .as_ref()
                    .and_then(|meta| meta.subagent_session_id.as_deref())
                    == Some(child_session)
        })
    }

    /// The final send decision for one [`Self::quiet_owned_bash`] candidate.
    ///
    /// The list above is a snapshot; output, exit, cancellation, and owned
    /// teardown all mutate the same fields under the registry/monitor locks,
    /// so they can land between "candidate" and "send". This re-reads the
    /// EXACT candidate (same task id, owner, and silent stretch represented by
    /// `quiet_since`), verifies its parent delegate/fork wrapper was not
    /// already cancelled, and — only while the task is still eligible and over
    /// both thresholds — runs `publish` synchronously under those locks. No
    /// await may happen inside `publish`; a Notice send is an unbounded
    /// enqueue. `None` means the candidate is stale and nothing must be sent.
    pub(crate) fn if_still_quiet<R>(
        &self,
        owner_session: &str,
        id: u64,
        quiet_since: tokio::time::Instant,
        min_run: Duration,
        min_silence: Duration,
        publish: impl FnOnce(&QuietBashTask) -> R,
    ) -> Option<R> {
        let now = tokio::time::Instant::now();
        let running = self.registry.running.lock().unwrap();
        if Self::parent_delegate_cancelled(&running, owner_session) {
            return None;
        }
        let task = running.iter().find(|task| {
            task.id == id
                && task.owner_session.as_deref() == Some(owner_session)
                && task.shell_name.is_some()
        })?;
        let state = task.monitored.as_ref()?.lock().unwrap();
        if state.last_output != quiet_since {
            return None;
        }
        let snapshot = quiet_snapshot(task, &state, now, min_run, min_silence)?;
        Some(publish(&snapshot))
    }

    /// Test hook: feed `chunk` to a running bash task exactly as the work
    /// observer does (activity clock, 16 KiB panel tail, full spool), so a
    /// test can end a silence period on demand instead of waiting for a real
    /// command to print again.
    #[cfg(test)]
    pub(crate) fn push_output_for_test(&self, id: u64, chunk: &[u8]) {
        let tasks = self.registry.running.lock().unwrap();
        let Some(task) = tasks.iter().find(|task| task.id == id) else {
            return;
        };
        TaskSpool::capture_append(task.output.as_ref(), task.spool.as_ref(), chunk);
    }

    /// Cancel a task with the source of the explicit cancellation request.
    pub fn cancel_with_source(&self, id: u64, source: CancellationSource) -> Option<String> {
        self.cancel_matching(id, source, |_| true)
    }

    /// Cancel a task only when its owner matches the calling subagent. The
    /// ownership check and removal share the registry mutex, so a task cannot
    /// change from visible to cancelled between separate operations.
    pub fn cancel_owned_with_source(
        &self,
        id: u64,
        owner_session: &str,
        source: CancellationSource,
    ) -> Option<String> {
        self.cancel_matching(id, source, |task| {
            task.owner_session.as_deref() == Some(owner_session)
        })
    }

    fn cancel_matching(
        &self,
        id: u64,
        source: CancellationSource,
        matches: impl Fn(&RunningTask) -> bool,
    ) -> Option<String> {
        let (label, target, task) = {
            let mut running = self.registry.running.lock().unwrap();
            let index = running
                .iter()
                .position(|task| task.id == id && matches(task))?;
            // Mark completion while the registry lock is held, before removing
            // the row. This closes the warning-vs-cancellation gap: a monitor
            // may never validate or publish after cancellation wins.
            if let Some(state) = &running[index].monitored {
                state.lock().unwrap().eligible = false;
            }
            // A cancel-target wrapper stays in the registry until its work
            // exits, so later accepted requests can observe it too. Preserve
            // the first accepted source; it is the cancellation that won.
            running[index].cancellation_source.get_or_insert(source);
            if let Some(target) = running[index].cancel_target.clone() {
                (running[index].label.clone(), Some(target), None)
            } else {
                let task = running.remove(index);
                (task.label.clone(), None, Some(task))
            }
        };
        if let Some(target) = target {
            target.abort();
            return Some(label);
        }
        let task = task.expect("ordinary task was removed");
        task.handle.abort();
        if let Some(done) = task.completion.lock().unwrap().take() {
            let mut exit = task.exit.lock().unwrap();
            // The process was aborted: no exit code was observed. The work
            // may already have written completed/failed into the slot
            // (run_bash records the slot, then its wrapper removes the task
            // from the registry) — but the accepted cancel wins: once the
            // task is removed here, the delivered trace MUST read
            // killed/SIGKILL, never a stale completed/failed from the race.
            exit.exit_code = None;
            exit.signal = Some("SIGKILL".into());
            exit.status = Some("killed".into());
            let trace = BackgroundTrace {
                started_at_ms: task.started_at_ms,
                duration_ms: Some(task.started_at.elapsed().as_millis() as u64),
                exit_code: exit.exit_code,
                signal: exit.signal.clone(),
                status: exit.status.clone(),
                kind: task
                    .shell_name
                    .clone()
                    .map(|name| name.to_ascii_lowercase())
                    .or_else(|| Some("delegate".to_owned())),
                cancellation_source: task.cancellation_source.or(exit.cancellation_source),
            };
            drop(exit);
            done(id, "background task cancelled".into(), trace);
        }
        Some(task.label)
    }

    /// Start a background bash command. Returns a human-readable "started"
    /// message containing the task id.
    /// `protect_git` controls whether `<workspace>/.git` is bound read-only
    /// inside the sandbox (subagent = true, main agent = false).
    pub fn start(
        &self,
        workspace: Workspace,
        command: String,
        protect_git: bool,
    ) -> Result<String, String> {
        self.start_with_sender(
            workspace,
            command,
            protect_git,
            self.sender.lock().unwrap().clone(),
            // One snapshot per dispatch; a running command keeps it.
            self.sandbox.snapshot(),
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_foreground_or_adopt(
        &self,
        workspace: Workspace,
        command: String,
        protect_git: bool,
        sender: Option<tokio::sync::mpsc::UnboundedSender<AgentEvent>>,
        sandbox: Option<crate::config::Sandbox>,
        owner_session: Option<String>,
        title: Option<String>,
        threshold: Option<Duration>,
        shell: Shell,
    ) -> Result<ForegroundOutcome, String> {
        let sender = sender.filter(|sender| !sender.is_closed());
        // Without a live completion channel, adoption would lose the result, so
        // this invocation remains foreground even when a threshold is set.
        let threshold = threshold.filter(|_| sender.is_some());
        // Stall monitoring takes the SAME source and rule as
        // `start_with_sender`: the stall warn goes to the completion channel of
        // a session-owned task, and only a session-owned task is monitored (the
        // main session passes `owner_session = None` and is not monitored on
        // either path). This invocation runs in the shared registry from the
        // start, so an overrun that is later adopted is already watched: an
        // adopted foreground command gets the same five-minute silence Notice
        // as an explicit `background: true` task instead of going silent.
        let stall_sender = owner_session.as_ref().and_then(|_| sender.clone());
        let sender = sender.unwrap_or_else(|| {
            let (fallback, _receiver) = tokio::sync::mpsc::unbounded_channel();
            fallback
        });
        let label = title.unwrap_or_else(|| preview(&command, 100));
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        // Fires with the promotion instant: that is when `[background]`'s
        // timeout starts.
        let (adopt_tx, adopt_rx) = tokio::sync::oneshot::channel();
        let route = Arc::new(std::sync::Mutex::new(ForegroundRoute::Open(tx)));
        let registered_id = Arc::new(AtomicU64::new(0));
        let registered_id_for_hook = registered_id.clone();
        let _wait_guard = ForegroundWaitGuard {
            background: self.clone(),
            id: registered_id.clone(),
            route: route.clone(),
        };
        let result_slot = Arc::new(std::sync::Mutex::new(None));
        let route_done = route.clone();
        let result_done = result_slot.clone();
        let completion_label = label.clone();
        let receipt = self.spawn_bash_command(
            Some(shell),
            label,
            workspace,
            command,
            protect_git,
            sandbox,
            owner_session,
            stall_sender,
            Some(result_slot),
            Some(adopt_rx),
            move |id| registered_id_for_hook.store(id, Ordering::Release),
            move |id, output, trace| match std::mem::replace(
                &mut *route_done.lock().unwrap(),
                ForegroundRoute::Delivered,
            ) {
                ForegroundRoute::Open(tx) => {
                    let result = foreground_cancel_result(
                        output.clone(),
                        &trace,
                        result_done.lock().unwrap().take(),
                    );
                    let _ = tx.send(result);
                }
                ForegroundRoute::Adopted => {
                    let _ = sender.send(AgentEvent::BackgroundCompleted {
                        archived_only: false,
                        id,
                        output,
                        label: Some(completion_label),
                        started_at_ms: trace.started_at_ms,
                        duration_ms: trace.duration_ms,
                        exit_code: trace.exit_code,
                        signal: trace.signal,
                        status: trace.status,
                        kind: trace.kind,
                        cancellation_source: trace.cancellation_source,
                    });
                }
                ForegroundRoute::Delivered => {}
            },
        )?;
        match threshold {
            None => Ok(ForegroundOutcome::Done(rx.await.unwrap_or_else(|_| {
                Err("foreground command was cancelled".into())
            }))),
            Some(duration) => match tokio::time::timeout(duration, &mut rx).await {
                Ok(Ok(result)) => Ok(ForegroundOutcome::Done(result)),
                Ok(Err(_)) => Err("foreground command result channel closed".into()),
                Err(_) => {
                    let adopted = {
                        let mut route = route.lock().unwrap();
                        match std::mem::replace(&mut *route, ForegroundRoute::Adopted) {
                            ForegroundRoute::Open(_tx) => true,
                            ForegroundRoute::Delivered => false,
                            ForegroundRoute::Adopted => unreachable!(),
                        }
                    };
                    if adopted {
                        // The exact promotion instant, so the deadline is
                        // `promotion + timeout` rather than a timer that starts
                        // whenever the signal is polled.
                        let _ = adopt_tx.send(tokio::time::Instant::now());
                        let id = registered_id.load(Ordering::Acquire);
                        if let Some(task) = self
                            .registry
                            .running
                            .lock()
                            .unwrap()
                            .iter_mut()
                            .find(|task| task.id == id)
                        {
                            task.visible = true;
                            // The effective timeout is armed now, not at spawn.
                            task.timeout = self.timeout;
                        }
                        Ok(ForegroundOutcome::Adopted(receipt))
                    } else {
                        Ok(ForegroundOutcome::Done(rx.await.unwrap_or_else(|_| {
                            Err("foreground command result channel closed".into())
                        })))
                    }
                }
            },
        }
    }

    /// Start a background bash command with an explicit completion sender and
    /// sandbox policy.
    ///
    /// `sandbox` is the POLICY OF THE CALLING BASH FACADE, not the shared
    /// registry's: a subagent's Bash tool passes its own (possibly read-only
    /// narrowed) sandbox so background commands cannot escape into the
    /// parent's wider policy. `start()` passes the registry's default.
    ///
    /// `owner_session` is the session that started the task (`Some` for a
    /// subagent's bash, `None` for the main session / unknown): the registry
    /// is shared, so the task panel needs it to show the true initiator
    /// instead of the registry owner.
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_sender(
        &self,
        workspace: Workspace,
        command: String,
        protect_git: bool,
        sender: Option<tokio::sync::mpsc::UnboundedSender<AgentEvent>>,
        sandbox: Option<crate::config::Sandbox>,
        owner_session: Option<String>,
        title: Option<String>,
    ) -> Result<String, String> {
        let sender = sender
            .filter(|sender| !sender.is_closed())
            .ok_or("background task delivery is unavailable")?;
        let label = title.clone().unwrap_or_else(|| preview(&command, 100));
        let completion_label = label.clone();
        self.spawn_bash_command(
            None,
            label,
            workspace,
            command,
            protect_git,
            sandbox,
            owner_session.clone(),
            owner_session.as_ref().map(|_| sender.clone()),
            None,
            // Explicit background: no deferred deadline, the timeout applies
            // from spawn.
            None,
            |_| {},
            move |id, output, trace| {
                let _ = sender.send(AgentEvent::BackgroundCompleted {
                    archived_only: false,
                    id,
                    output,
                    label: Some(completion_label.clone()),
                    started_at_ms: trace.started_at_ms,
                    duration_ms: trace.duration_ms,
                    exit_code: trace.exit_code,
                    signal: trace.signal,
                    status: trace.status,
                    kind: trace.kind,
                    cancellation_source: trace.cancellation_source,
                });
            },
        )
    }

    /// Start a background bash command as a detached daemon / long-lived
    /// service / watcher. The task runs in the shared registry and stays
    /// visible in the task panel, but never delivers a completion event:
    /// it must not block the spawning session from finishing
    /// (FinishWhenIdle ignores it), and no completion is promised to a
    /// session that may already have ended. The task leaves the registry
    /// when it finishes on its own.
    ///
    /// `owner_session` is the session that started the task (`Some` for a
    /// subagent's bash, `None` for the main session / unknown), see
    /// [`Self::start_with_sender`].
    pub fn start_detached(
        &self,
        workspace: Workspace,
        command: String,
        title: Option<String>,
        protect_git: bool,
        sandbox: Option<crate::config::Sandbox>,
        owner_session: Option<String>,
    ) -> Result<String, String> {
        let label = title.unwrap_or_else(|| preview(&command, 100));
        self.spawn_bash_command(
            None,
            label,
            workspace,
            command,
            protect_git,
            sandbox,
            owner_session,
            None,
            None,
            // Detached tasks keep the explicit-spawn rule: the timeout is
            // armed at spawn.
            None,
            |_| {},
            // Detached: on_complete is a no-op, so no completion entry is
            // ever produced for this task.
            |_, _, _| {},
        )
    }

    /// Shared bash background spawn: register the task, run the command
    /// under the facade's sandbox policy, and remove it from the registry
    /// when it completes. `on_complete` decides what happens at completion
    /// (deliver a `BackgroundCompleted` event, or nothing for detached
    /// tasks).
    #[allow(clippy::too_many_arguments)]
    fn spawn_bash_command(
        &self,
        shell_override: Option<Shell>,
        label: String,
        workspace: Workspace,
        command: String,
        protect_git: bool,
        sandbox: Option<crate::config::Sandbox>,
        owner_session: Option<String>,
        stall_sender: Option<tokio::sync::mpsc::UnboundedSender<AgentEvent>>,
        foreground_result: Option<ForegroundResult>,
        // `Some` for the foreground path: this resolves with the promotion
        // instant, which is when `[background]`'s timeout starts counting.
        adopt: Option<tokio::sync::oneshot::Receiver<tokio::time::Instant>>,
        on_id: impl FnOnce(u64) + Send + 'static,
        on_complete: impl FnOnce(u64, String, BackgroundTrace) + Send + 'static,
    ) -> Result<String, String> {
        let shell = match shell_override {
            Some(shell) => shell,
            None => Shell::detect()?,
        };
        let process_group = Arc::new(AtomicI32::new(0));
        let task_started = std::time::Instant::now();
        let task_id = Arc::new(AtomicU64::new(0));
        let output: OutputSlot = Arc::new(std::sync::Mutex::new(Vec::new()));
        let monitored = owner_session
            .as_ref()
            .zip(stall_sender.as_ref())
            .map(|_| new_monitored_state());
        let spool: Arc<TaskSpool> = Arc::new(TaskSpool::with_monitor(monitored.clone()));
        let output_state = monitored.clone();
        let exit_slot = new_exit_slot();
        let pg = process_group.clone();
        let slot = output.clone();
        let full = spool.clone();
        let command_for_detail = command.clone();
        let timeout = self.timeout;
        // A foreground task has no armed deadline before promotion, so its
        // diagnostic stays empty until adoption records the same value.
        let registered_timeout = if foreground_result.is_some() {
            None
        } else {
            timeout
        };

        let running = self.registry.clone();
        let running_for_id = running.clone();
        let task_id_for_monitor = task_id.clone();
        let command_for_monitor = command.clone();
        let task_started_for_monitor = task_started;
        let output_state_for_id = output_state.clone();
        let slot_for_monitor = output.clone();
        #[cfg(test)]
        let stall_threshold = self.stall_threshold;
        #[cfg(not(test))]
        let stall_threshold = STALL_THRESHOLD;
        let shell_name = shell.tool_name.to_owned();
        self.spawn_inner(
            label,
            None,
            Some(process_group),
            None,
            owner_session,
            exit_slot.clone(),
            None,
            foreground_result.is_none(),
            move |id| {
                on_id(id);
                task_id.store(id, Ordering::Release);
                let mut running = running_for_id.running.lock().unwrap();
                if let Some(task) = running.iter_mut().find(|task| task.id == id) {
                    task.output = Some(output);
                    task.spool = Some(spool);
                    task.full_command = Some(command_for_detail);
                    task.shell_name = Some(shell_name.clone());
                    task.monitored = output_state_for_id.clone();
                    // Diagnostic: an explicit background task was armed at
                    // spawn; a foreground one arms at promotion.
                    task.timeout = registered_timeout;
                }
            },
            move || async move {
                let run = run_bash_with_stall_state(
                    &shell,
                    &workspace,
                    &command,
                    timeout,
                    protect_git,
                    Some(pg),
                    Some(slot.clone()),
                    Some(full),
                    sandbox.as_ref(),
                    Some(exit_slot.clone()),
                    output_state.clone(),
                    adopt,
                );
                let result = if let Some(sender) = stall_sender {
                    tokio::pin!(run);
                    let monitor = monitor_stalls(
                        slot_for_monitor,
                        task_id_for_monitor,
                        command_for_monitor,
                        task_started_for_monitor,
                        stall_threshold,
                        output_state.expect("monitored state for stall monitor"),
                        sender,
                    );
                    tokio::pin!(monitor);
                    tokio::select! {
                        result = run.as_mut() => result,
                        _ = monitor.as_mut() => run.as_mut().await,
                    }
                } else {
                    run.await
                };
                if let Some(result_slot) = foreground_result {
                    *result_slot.lock().unwrap() = Some(result.clone());
                }
                match result {
                    Ok(output) => output,
                    Err(output) => {
                        mark_failed_if_empty(&mut exit_slot.lock().unwrap());
                        output
                    }
                }
            },
            on_complete,
        )
    }

    /// Register and spawn a background future. Completion is delivered as
    /// [`AgentEvent::BackgroundCompleted`]. `process_group` is only used for
    /// kill-on-drop cleanup; pass `None` for non-process tasks.
    pub fn spawn<F, Fut>(
        &self,
        label: String,
        role: Option<String>,
        process_group: Option<Arc<AtomicI32>>,
        work: F,
    ) -> Result<String, String>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = String> + Send + 'static,
    {
        self.spawn_with_id(
            label,
            role,
            process_group,
            None,
            new_exit_slot(),
            |_| {},
            work,
        )
    }

    /// Like [`Self::spawn`], but invokes `on_id` with the allocated task id
    /// before the work starts (so callers can register per-task state under
    /// the same id). `exit_slot` is the out-slot the work closure writes
    /// its structured exit metadata into (bash: `run_bash`'s out-slot;
    /// delegate: the subagent result's success flag); callers that produce
    /// no trace metadata pass a default slot.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_id<F, Fut>(
        &self,
        label: String,
        role: Option<String>,
        process_group: Option<Arc<AtomicI32>>,
        display_meta: Option<TaskDisplayMeta>,
        exit_slot: ExitSlot,
        on_id: impl FnOnce(u64),
        work: F,
    ) -> Result<String, String>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = String> + Send + 'static,
    {
        self.spawn_with_id_target(
            self.sender.lock().unwrap().clone(),
            label,
            role,
            process_group,
            display_meta,
            exit_slot,
            None,
            on_id,
            work,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_id_to<F, Fut>(
        &self,
        sender: Option<tokio::sync::mpsc::UnboundedSender<AgentEvent>>,
        label: String,
        role: Option<String>,
        process_group: Option<Arc<AtomicI32>>,
        display_meta: Option<TaskDisplayMeta>,
        exit_slot: ExitSlot,
        on_id: impl FnOnce(u64),
        work: F,
    ) -> Result<String, String>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = String> + Send + 'static,
    {
        self.spawn_with_id_target(
            sender,
            label,
            role,
            process_group,
            display_meta,
            exit_slot,
            None,
            on_id,
            work,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with_id_target<F, Fut>(
        &self,
        sender: Option<tokio::sync::mpsc::UnboundedSender<AgentEvent>>,
        label: String,
        role: Option<String>,
        process_group: Option<Arc<AtomicI32>>,
        display_meta: Option<TaskDisplayMeta>,
        exit_slot: ExitSlot,
        cancel_target: Option<tokio::task::AbortHandle>,
        on_id: impl FnOnce(u64),
        work: F,
    ) -> Result<String, String>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = String> + Send + 'static,
    {
        let sender = sender
            .filter(|sender| !sender.is_closed())
            .ok_or("background task delivery is unavailable")?;
        let completion_label = label.clone();
        self.spawn_inner(
            label,
            role,
            process_group,
            display_meta,
            None,
            exit_slot,
            cancel_target,
            true,
            on_id,
            work,
            move |id, output, trace| {
                let _ = sender.send(AgentEvent::BackgroundCompleted {
                    archived_only: false,
                    id,
                    output,
                    label: Some(completion_label.clone()),
                    started_at_ms: trace.started_at_ms,
                    duration_ms: trace.duration_ms,
                    exit_code: trace.exit_code,
                    signal: trace.signal,
                    status: trace.status,
                    kind: trace.kind,
                    cancellation_source: trace.cancellation_source,
                });
            },
        )
    }

    /// Register a long-lived background task that never delivers a
    /// completion event and never blocks `FinishWhenIdle`: the PR watcher's
    /// only output is the automatic turn it enqueues itself. The task is a
    /// normal registry entry, so a session teardown aborts it exactly like a
    /// cancelled bash task; it is hidden from the task panel because
    /// it has no command/output to inspect.
    pub(crate) fn spawn_silent<F, Fut>(&self, label: String, work: F) -> Result<u64, String>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = String> + Send + 'static,
    {
        let id = Arc::new(AtomicU64::new(0));
        let allocated = id.clone();
        self.spawn_inner(
            label,
            None,
            None,
            None,
            None,
            crate::tools::new_exit_slot(),
            None,
            false,
            move |task_id| allocated.store(task_id, Ordering::Release),
            work,
            |_, _, _| {},
        )?;
        Ok(id.load(Ordering::Acquire))
    }

    /// Abort and join every task registered by exactly `owner`.
    pub async fn abort_owned_and_join(&self, owner: &str) -> Vec<u64> {
        let tasks = {
            let mut running = self.registry.running.lock().unwrap();
            let mut tasks = Vec::new();
            let mut index = 0;
            while index < running.len() {
                if running[index].owner_session.as_deref() == Some(owner) {
                    // Completion is part of the same registry transition as
                    // removal, so a monitor cannot publish a late warning
                    // after owned-task teardown wins the race.
                    if let Some(state) = &running[index].monitored {
                        state.lock().unwrap().eligible = false;
                    }
                    tasks.push(running.remove(index));
                } else {
                    index += 1;
                }
            }
            tasks
        };
        let ids = tasks.iter().map(|task| task.id).collect::<Vec<_>>();
        for task in tasks {
            task.handle.abort();
            let _ = task.handle.await;
        }
        ids
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_inner<F, Fut>(
        &self,
        label: String,
        role: Option<String>,
        process_group: Option<Arc<AtomicI32>>,
        display_meta: Option<TaskDisplayMeta>,
        owner_session: Option<String>,
        exit_slot: ExitSlot,
        cancel_target: Option<tokio::task::AbortHandle>,
        visible: bool,
        on_id: impl FnOnce(u64),
        work: F,
        on_complete: impl FnOnce(u64, String, BackgroundTrace) + Send + 'static,
    ) -> Result<String, String>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = String> + Send + 'static,
    {
        let id = self.registry.next_id.fetch_add(1, Ordering::Relaxed);
        let started = format!("started background task {id}: {label}");
        let started_at = tokio::time::Instant::now();
        let started_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_millis() as u64);
        let (work_tx, work_rx) = tokio::sync::oneshot::channel::<F>();
        // The task holds only a weak registry reference. Therefore dropping
        // the final BackgroundTasks owner tears down the registry and kills
        // its process groups, while dropping an ordinary shared clone does not.
        let running = Arc::downgrade(&self.registry);
        let completion: Completion = Arc::new(std::sync::Mutex::new(Some(Box::new(on_complete))));
        let task_completion = completion.clone();
        let handle = tokio::spawn(async move {
            let Ok(work) = work_rx.await else {
                if let Some(running) = running.upgrade() {
                    running.running.lock().unwrap().retain(|task| task.id != id);
                }
                return;
            };
            let output = work().await;
            // Remove the task from the registry and read its start timing +
            // the exit metadata its own work recorded (the out-slot shared
            // with the caller's work closure), then deliver the completion
            // with the merged trace. `completed` is false when the task was
            // cancelled (removed from the registry) while the work was
            // still in flight — the cancel path owns the completion then.
            let trace = if let Some(running) = running.upgrade() {
                let mut running = running.running.lock().unwrap();
                if let Some(index) = running.iter().position(|task| task.id == id) {
                    let task = running.remove(index);
                    if let Some(state) = &task.monitored {
                        state.lock().unwrap().eligible = false;
                    }
                    Some(task.completion_trace())
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(trace) = trace
                && let Some(done) = task_completion.lock().unwrap().take()
            {
                done(id, output, trace);
            }
        });
        self.registry.running.lock().unwrap().push(RunningTask {
            id,
            label,
            visible,
            full_command: None,
            role,
            process_group: process_group.unwrap_or_else(|| Arc::new(AtomicI32::new(0))),
            handle,
            cancel_target,
            shell_name: None,
            output: None,
            spool: None,
            display_meta,
            owner_session,
            completion,
            monitored: None,
            started_at_ms,
            started_at,
            timeout: None,
            exit: exit_slot,
            cancellation_source: None,
        });
        on_id(id);
        if let Err(work) = work_tx.send(work) {
            drop(work);
        }
        Ok(started)
    }
}

const STALL_THRESHOLD: Duration = Duration::from_secs(5 * 60);
async fn monitor_stalls(
    output: OutputSlot,
    task_id: Arc<AtomicU64>,
    command: String,
    started: std::time::Instant,
    threshold: Duration,
    state: Arc<std::sync::Mutex<MonitoredTaskState>>,
    sender: tokio::sync::mpsc::UnboundedSender<AgentEvent>,
) {
    let mut deadline = state.lock().unwrap().last_output + threshold;
    let mut warned_last_output = None;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {}
            _ = sender.closed() => {
                state.lock().unwrap().eligible = false;
                return;
            }
        }
        #[cfg(test)]
        let hook = state.lock().unwrap().deadline_hook.clone();
        #[cfg(test)]
        if let Some((ready, release)) = hook {
            ready.notify_one();
            release.notified().await;
        }
        let mut state = state.lock().unwrap();
        if !state.eligible {
            return;
        }
        let now = tokio::time::Instant::now();
        if state.last_output + threshold > now {
            deadline = state.last_output + threshold;
            continue;
        }
        if warned_last_output == Some(state.last_output) {
            // The current silence period has already produced its one Notice.
            // Wake once per threshold without using a past deadline.
            deadline = now + threshold;
            continue;
        }
        let tail = output.lock().unwrap().clone();
        let tail = if tail.is_empty() {
            "no output".to_owned()
        } else {
            String::from_utf8_lossy(&tail).into_owned()
        };
        if sender
            .send(AgentEvent::Notice(format!(
                "background task {} has had no output for five minutes; runtime {:?}; silence duration {:?}; full command: {}; current latest output tail: {}",
                task_id.load(Ordering::Acquire),
                started.elapsed(),
                now.duration_since(state.last_output),
                command,
                tail,
            )))
            .is_err()
        {
            state.eligible = false;
            return;
        }
        warned_last_output = Some(state.last_output);
        deadline = now + threshold;
    }
}

impl Drop for BackgroundRegistry {
    fn drop(&mut self) {
        // Keep the registry transition lock while closing every gate, before
        // any process-group kill or handle drop. This preserves registry →
        // gate → activity ordering for monitor teardown.
        let running = self.running.lock().unwrap();
        for task in running.iter() {
            if let Some(state) = &task.monitored {
                state.lock().unwrap().eligible = false;
            }
        }
        #[cfg(unix)]
        for task in running.iter() {
            if let Some(process_group) =
                rustix::process::Pid::from_raw(task.process_group.load(Ordering::Acquire))
            {
                let _ = rustix::process::kill_process_group(
                    process_group,
                    rustix::process::Signal::KILL,
                );
            }
        }
        #[cfg(windows)]
        for task in running.iter() {
            // Degraded kill: terminate the top-level process only. The
            // process tree is not enumerated (no Job Object yet — that is a
            // later milestone), so grandchildren may survive.
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_TERMINATE, TerminateProcess,
            };
            let pid = task.process_group.load(Ordering::Acquire) as u32;
            if pid != 0 {
                unsafe {
                    let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
                    if !handle.is_null() {
                        let _ = TerminateProcess(handle, 1);
                        CloseHandle(handle);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SandboxPolicy;

    #[test]
    fn foreground_cancellation_overrides_stored_success() {
        let trace = BackgroundTrace {
            status: Some("killed".into()),
            ..BackgroundTrace::default()
        };
        let result = foreground_cancel_result(
            "background task cancelled".into(),
            &trace,
            Some(Ok("command succeeded".into())),
        );
        assert_eq!(result, Err("background task cancelled".into()));
    }

    #[tokio::test]
    async fn silent_task_warns_once_and_output_resets_cadence() {
        let state = new_monitored_state();
        let spool = Arc::new(TaskSpool::with_monitor(Some(state.clone())));
        let slot: OutputSlot = Arc::new(std::sync::Mutex::new(vec![b'x'; SLOT_LIMIT]));
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let (ready, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        state.lock().unwrap().deadline_hook = Some((ready.clone(), release.clone()));
        let cadence = Duration::from_secs(1);
        let command = format!(
            "printf {}",
            "command-marker-beyond-preview-length".repeat(5)
        );
        let task = tokio::spawn(monitor_stalls(
            slot.clone(),
            Arc::new(AtomicU64::new(43)),
            command,
            std::time::Instant::now(),
            cadence,
            state.clone(),
            sender,
        ));
        // The test hook pauses each deadline after the timer fires but before
        // validation. This drives real Tokio time without wall-clock sleeps or
        // a runtime-wide paused clock, and makes each boundary explicit.
        // First warning marks this silence period as already reported.
        ready.notified().await;
        release.notify_one();
        let event = receiver.recv().await.unwrap();
        let AgentEvent::Notice(text) = event else {
            panic!("expected stall Notice");
        };
        assert!(text.contains("background task 43 has had no output for five minutes"));
        let runtime = text
            .split("runtime ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        let silence = text
            .split("silence duration ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert!(!runtime.trim().is_empty());
        assert!(!silence.trim().is_empty());
        assert!(text.contains("command-marker-beyond-preview-length"));
        assert!(text.contains("current latest output tail: "));
        assert!(text.ends_with(&"x".repeat(SLOT_LIMIT)));
        // The next threshold is still part of the same silence period, so it
        // must not produce a second Notice.
        ready.notified().await;
        release.notify_one();
        tokio::task::yield_now().await;
        assert!(receiver.try_recv().is_err());
        // Pause at a later unchanged-silence deadline, update output before
        // validation, and release the monitor. It must suppress that warning
        // and re-arm for a full cadence from the output update.
        ready.notified().await;
        TaskSpool::capture_append(Some(&slot), Some(&spool), &vec![b'x'; SLOT_LIMIT]);
        release.notify_one();
        tokio::task::yield_now().await;
        assert!(receiver.try_recv().is_err());
        // Only the reset deadline may produce the next Notice.
        ready.notified().await;
        release.notify_one();
        let event = receiver.recv().await.unwrap();
        assert!(
            matches!(event, AgentEvent::Notice(text) if text.contains("background task 43 has had no output for five minutes") && text.contains("runtime ") && text.contains("silence duration ") && text.contains("command-marker-beyond-preview-length") && text.contains("current latest output tail: "))
        );
        task.abort();
    }

    /// A session-owned foreground command that overruns its residence
    /// threshold is adopted into the background. From the moment it is
    /// spawned it lives in the shared registry, so the SAME five-minute
    /// silence warning an explicit `background: true` task gets must reach
    /// the owning session's completion channel — otherwise an adopted command
    /// can hang for hours in silence (the incident this covers: a subagent's
    /// read-only `sed` overran 30s, was adopted, and was never reported).
    #[cfg(unix)]
    #[tokio::test]
    async fn adopted_foreground_command_warns_when_it_stays_silent() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
        let mut background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
        // Silence threshold above the residence threshold, so the adopted
        // state is reached before the warning can fire.
        background.set_stall_threshold(Duration::from_millis(200));
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let outcome = background
            .run_foreground_or_adopt(
                workspace,
                "sleep 30".into(),
                false,
                Some(sender),
                None,
                Some("sub-adopt".into()),
                None,
                Some(Duration::from_millis(20)),
                Shell::detect().unwrap(),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, ForegroundOutcome::Adopted(_)));
        let event = tokio::time::timeout(Duration::from_secs(10), receiver.recv())
            .await
            .expect("an adopted foreground command must report its silence")
            .expect("completion channel closed");
        match event {
            AgentEvent::Notice(text) => assert!(
                text.contains("has had no output for five minutes") && text.contains("sleep 30"),
                "{text}"
            ),
            other => panic!("expected a stall Notice, got {other:?}"),
        }
    }

    /// The monitoring rule is the one `start_with_sender` already applies: a
    /// task without `owner_session` (the main session) is not monitored. An
    /// adopted main-session command therefore stays silent, exactly like a
    /// main-session `background: true` task — this change must not widen
    /// monitoring to a path whose explicit-background twin is unmonitored.
    #[cfg(unix)]
    #[tokio::test]
    async fn adopted_main_session_command_is_not_monitored() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
        let mut background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
        background.set_stall_threshold(Duration::from_millis(20));
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let outcome = background
            .run_foreground_or_adopt(
                workspace,
                "sleep 30".into(),
                false,
                Some(sender),
                None,
                None,
                None,
                Some(Duration::from_millis(10)),
                Shell::detect().unwrap(),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, ForegroundOutcome::Adopted(_)));
        // Ten times the (shortened) silence threshold: a monitor would have
        // warned well inside this window.
        assert!(
            tokio::time::timeout(Duration::from_millis(200), receiver.recv())
                .await
                .is_err(),
            "a main-session task must not be monitored"
        );
    }

    /// The residence threshold is LONGER than the background timeout: a
    /// spawn-based clock would kill the command before adoption, so reaching
    /// `Adopted` proves it was not killed while still foreground. The
    /// released command must then finish normally.
    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_promotion_defers_background_timeout_to_promotion() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
        let gate = temp.path().join("gate");
        let background =
            BackgroundTasks::new(Some(Duration::from_millis(300)), SandboxPolicy::fixed(None));
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let command = format!(
            "printf before; while [ ! -f '{}' ]; do sleep 0.01; done; printf after",
            gate.display()
        );
        let outcome = background
            .run_foreground_or_adopt(
                workspace,
                command,
                false,
                Some(sender),
                None,
                Some("sub-adopt-clock".into()),
                None,
                Some(Duration::from_millis(500)),
                Shell::detect().unwrap(),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, ForegroundOutcome::Adopted(_)));
        // Promoted, not killed: the task is visible and carries the timeout
        // that was just armed.
        assert_eq!(background.running().len(), 1);
        assert_eq!(
            background.registry.running.lock().unwrap()[0].timeout,
            Some(Duration::from_millis(300))
        );
        // Release the parked command well inside the post-promotion deadline:
        // it must finish normally, with its output intact.
        std::fs::write(&gate, "").unwrap();
        let event = tokio::time::timeout(Duration::from_secs(10), receiver.recv())
            .await
            .expect("a promoted command must complete")
            .expect("completion channel closed");
        let AgentEvent::BackgroundCompleted {
            output,
            status,
            exit_code,
            ..
        } = event
        else {
            panic!("expected a background completion");
        };
        assert_eq!(status.as_deref(), Some("completed"), "{output}");
        assert_eq!(exit_code, Some(0));
        assert!(output.contains("before"), "{output}");
        assert!(output.contains("after"), "{output}");
        assert!(background.running().is_empty());
    }

    /// Once promoted, `[background]`'s timeout kills the command, and the
    /// completion still shows what each stream printed before the deadline —
    /// including a stream that already hit EOF (fd 1 closed) while the other
    /// was still open.
    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_promotion_then_background_timeout_kills() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
        let background =
            BackgroundTasks::new(Some(Duration::from_millis(100)), SandboxPolicy::fixed(None));
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let outcome = background
            .run_foreground_or_adopt(
                workspace,
                "printf before; exec 1>&-; printf err >&2; sleep 30".into(),
                false,
                Some(sender),
                None,
                Some("sub-adopt-timeout".into()),
                None,
                // Longer than the background timeout: a spawn-based clock
                // would kill the command while still foreground.
                Some(Duration::from_millis(300)),
                Shell::detect().unwrap(),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, ForegroundOutcome::Adopted(_)));
        let id = background.running()[0].id;
        let spool = background.spool(id).expect("bash task has a full spool");
        let promoted = std::time::Instant::now();
        let event = tokio::time::timeout(Duration::from_secs(10), receiver.recv())
            .await
            .expect("the promoted command was never killed by the background timeout")
            .expect("completion channel closed");
        let AgentEvent::BackgroundCompleted {
            output,
            status,
            signal,
            cancellation_source,
            ..
        } = event
        else {
            panic!("expected a background completion");
        };
        assert!(
            output.contains("stdout:\nbefore"),
            "captured stdout missing: {output}"
        );
        assert!(
            output.contains("stderr:\nerr"),
            "captured stderr missing: {output}"
        );
        assert!(output.contains("command timed out"), "{output}");
        assert_eq!(status.as_deref(), Some("killed"), "{output}");
        assert_eq!(signal.as_deref(), Some("SIGKILL"));
        assert_eq!(cancellation_source, Some(CancellationSource::System));
        // The full spool keeps the pre-timeout output after the task is gone.
        assert!(
            String::from_utf8_lossy(&spool.bytes()).contains("before"),
            "the full spool must keep the pre-timeout output"
        );
        // The deadline is `promotion + timeout`, not a timer started on signal
        // receipt, so it cannot have expired at the promotion itself.
        assert!(
            promoted.elapsed() >= Duration::from_millis(50),
            "the deadline must count from the promotion, elapsed {:?}",
            promoted.elapsed()
        );
        assert!(background.running().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_closes_stall_warning_gate() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
        let shell = Shell::detect().unwrap();
        for _ in 0..10 {
            let state = new_monitored_state();
            let ready = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            state.lock().unwrap().deadline_hook = Some((ready.clone(), release.clone()));
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let monitor = tokio::spawn(monitor_stalls(
                Arc::new(std::sync::Mutex::new(Vec::new())),
                Arc::new(AtomicU64::new(101)),
                "sleep 1".into(),
                std::time::Instant::now(),
                Duration::ZERO,
                state.clone(),
                sender,
            ));
            let run_shell = shell.clone();
            let run_workspace = workspace.clone();
            let run = tokio::spawn(async move {
                super::bash::run_bash_with_stall_state(
                    &run_shell,
                    &run_workspace,
                    "sleep 1",
                    Some(Duration::from_millis(20)),
                    false,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(state),
                    // Not a foreground adoption: the timeout is armed at spawn.
                    None,
                )
                .await
            });
            ready.notified().await;
            let result = run.await.unwrap();
            assert!(result.is_err());
            release.notify_one();
            monitor.await.unwrap();
            assert!(receiver.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn process_exit_wins_at_final_warning_validation() {
        let state = new_monitored_state();
        let ready = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        state.lock().unwrap().deadline_hook = Some((ready.clone(), release.clone()));
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let monitor = tokio::spawn(monitor_stalls(
            Arc::new(std::sync::Mutex::new(Vec::new())),
            Arc::new(AtomicU64::new(45)),
            "completed".into(),
            std::time::Instant::now(),
            Duration::ZERO,
            state.clone(),
            sender,
        ));
        ready.notified().await;
        state.lock().unwrap().eligible = false;
        release.notify_one();
        monitor.await.unwrap();
        assert!(receiver.try_recv().is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_exit_wins_while_inherited_pipe_drains() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
        let state = new_monitored_state();
        let spool = Arc::new(TaskSpool::with_monitor(Some(state.clone())));
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let shell = Shell::detect().unwrap();
        let run = super::bash::run_bash_with_stall_state(
            &shell,
            &workspace,
            "(sleep 0.05; printf retained) & exit 0",
            None,
            false,
            None,
            None,
            Some(spool),
            None,
            None,
            Some(state.clone()),
            // Not a foreground adoption: no timeout is configured here.
            None,
        );
        let monitor = monitor_stalls(
            Arc::new(std::sync::Mutex::new(Vec::new())),
            Arc::new(AtomicU64::new(44)),
            "(sleep 0.05; printf retained) & exit 0".into(),
            std::time::Instant::now(),
            Duration::from_millis(500),
            state,
            sender,
        );
        let (result, _) = tokio::join!(run, monitor);
        assert!(result.unwrap().contains("retained"));
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn receiver_close_does_not_stop_command() {
        let background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        background
            .start_with_sender(
                workspace,
                "sleep 0.05".into(),
                false,
                Some(sender),
                None,
                Some("closed".into()),
                None,
            )
            .unwrap();
        drop(receiver);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !background.running().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}
