//! An external ACP agent as the [`Model`] of a DELEGATED session.
//!
//! ACP agents are stateful conversations: the agent owns the history, so one
//! turn sends only the newest user text and the returned [`AssistantMessage`]
//! is the text streamed during that turn. That is exactly the shape the runner
//! already consumes, so a delegated subagent can run on an external agent
//! (`[acp]` in the config, `delegate` with `model = "acp"`) and appear in the
//! sidebar, keep a transcript, accept `send_message` and be answered through
//! the ordinary question frontends — with no second UI path.
//!
//! This module adds NO transport: [`crate::tools::acp::Client`] owns the
//! process, the reader task, the request table and the whole session
//! lifecycle (including forwarding `session/request_permission` to the human
//! through the session's own `SessionHandle`). The model only decides
//! *which* ACP session a turn belongs to — `session/load` the id persisted for
//! this session, else `session/new` and persist the fresh id — and turns one
//! `complete` into `session/prompt` plus the `session/update` progress the
//! client streams.

use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use tokio::sync::{mpsc, oneshot};

use crate::agent::{AgentEvent, AssistantMessage, Message, Model, ModelDeltaKind, ToolSpec, Usage};
use crate::config::AcpConfig;
use crate::runner::SessionHandle;
use crate::session_store::SessionStore;
use crate::tools::acp::{Client, Open, Plan};

/// One conversation with an external ACP agent process, owned by one
/// delegated session.
///
/// The child is spawned lazily on the first [`Model::complete`] and then kept
/// alive for the session's lifetime; dropping the model (the session ended)
/// kills and reaps it. A turn that finds no live child — the first turn, a turn
/// after the agent died, or a turn after it exited between turns (the reader's
/// `gone` state is checked BEFORE prompting) — reopens the SAME ACP
/// conversation with `session/load`, so a subagent resumed in a new process
/// continues where it left off.
///
/// **An ACP conversation is bound to its cwd.** The durable row records the
/// id TOGETHER with the canonical workspace it was opened in
/// (`sessions.acp_session_id` + `sessions.acp_workspace`, one snapshot row), so
/// a resume that resolves to a different workspace is refused BEFORE
/// `session/load` is sent — the error names both paths and says what to do.
/// A row written before that column existed carries no workspace: the load is
/// then attempted and the agent's own refusal surfaces as the visible
/// `session/load` fallback, never a silent attach. Inside one model instance a
/// cwd change is refused outright too (see [`Self::bind`]).
pub struct AcpModel {
    /// The `[acp]` agent to run (`binary` + `args`), taken from the config at
    /// resolution time so a hot reload applies to the next spawned child.
    config: AcpConfig,
    /// Working directory of the child. Rebound to the delegated session's own
    /// workspace (with its store and id) when the child is spawned.
    cwd: PathBuf,
    /// The live transport, if a child is running.
    client: Option<Client>,
    /// The durable half of continuation: this session's row in
    /// `sessions.acp_session_id`, read when a child must be (re)spawned and
    /// written after every handshake.
    store: Option<SessionStore>,
    root: Option<PathBuf>,
    session: String,
    /// The session this model belongs to: the frontend that answers the
    /// agent's permission requests, and the source of nothing else. `None`
    /// (a model built outside a runner) keeps the kind-based policy.
    handle: Option<SessionHandle>,
    /// Where progress lines go (`AgentEvent::Display`). `None` (a model built
    /// outside a runner) streams nothing.
    display: Option<mpsc::UnboundedSender<AgentEvent>>,
    /// Resolved once the parent has written this session's `sessions` row.
    /// The parent starts the child FIRST and creates that row from the task
    /// spawn hook, so the first turn must not race it: the binding write
    /// requires the row (`set_acp_binding` fails without it), and a turn that
    /// ran before the row existed would report a conversation it never
    /// recorded.
    metadata_ready: Option<oneshot::Receiver<()>>,
    /// Ceiling for one `session/prompt` (production: [`PROMPT_TIMEOUT`]).
    timeout: std::time::Duration,
    /// The workspace the live conversation was opened in. `None` until a
    /// handshake succeeds; a later cwd change is then a provable mismatch.
    opened_in: Option<PathBuf>,
}

impl AcpModel {
    /// A model for the configured `[acp]` agent, not yet bound to a session.
    pub fn new(config: AcpConfig, cwd: PathBuf) -> Self {
        Self {
            config,
            cwd,
            client: None,
            store: None,
            root: None,
            session: String::new(),
            handle: None,
            display: None,
            metadata_ready: None,
            timeout: PROMPT_TIMEOUT,
            opened_in: None,
        }
    }

    /// Bind the delegated session this model runs for: its workspace (the
    /// agent's `cwd`, and the `workspace_id` of the store row), its store (the
    /// durable `acp_session_id`) and its id. The session's own handle and
    /// display sink arrive separately, through [`Model::set_session_handle`]
    /// and [`Model::set_event_sender`] — the runner binds them when it exists.
    ///
    /// Re-binding an ALREADY OPEN conversation to another cwd is refused: an
    /// ACP session is bound to the directory the agent opened it in, and
    /// loading it elsewhere would attach a conversation whose files nobody in
    /// this workspace can see. (The durable row does not record the cwd, so a
    /// cold restart cannot prove the mismatch; the agent's own refusal then
    /// surfaces as the visible `session/load` fallback.)
    pub(crate) fn bind(
        &mut self,
        cwd: PathBuf,
        store: SessionStore,
        root: PathBuf,
        session: &str,
    ) -> anyhow::Result<()> {
        if let Some(opened_in) = &self.opened_in
            && *opened_in != cwd
        {
            bail!(
                "the ACP conversation {} was opened in {} but this session runs in {}: \
                 an ACP session is bound to its working directory, so it is not reused \
                 across workspaces — pass the original workspace, or start a fresh \
                 subagent",
                self.client
                    .as_ref()
                    .map(Client::session_id)
                    .unwrap_or("(unknown)"),
                opened_in.display(),
                cwd.display(),
            );
        }
        self.cwd = cwd;
        self.store = Some(store);
        self.root = Some(root);
        self.session = session.to_owned();
        Ok(())
    }

    /// Wait for this signal before the first turn: it resolves once the parent's
    /// `sessions` row exists, which is what makes the binding write durable.
    /// A dropped sender (no runtime, spawn refused) resolves it too, so the
    /// turn then fails on the binding write instead of hanging.
    pub(crate) fn await_metadata_row(&mut self, ready: oneshot::Receiver<()>) {
        self.metadata_ready = Some(ready);
    }

    /// The ACP session this model is bound to, once a handshake ran. Test-only
    /// (and diagnostic) view of the continuation the model chose.
    #[cfg(test)]
    pub(crate) fn session_id(&self) -> Option<&str> {
        self.client.as_ref().map(Client::session_id)
    }

    /// Test-only: drop the live child without rebuilding the model, which is
    /// what a wedged or crashed agent looks like from the turn's side.
    #[cfg(test)]
    pub(crate) fn forget_child_for_test(&mut self) {
        self.client = None;
    }

    /// Test-only: replace the prompt ceiling so the timeout path is testable
    /// without waiting the production thirty minutes.
    #[cfg(test)]
    pub(crate) fn with_prompt_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Test-only: whether the live child has been observed exiting.
    #[cfg(test)]
    pub(crate) fn child_gone_for_test(&self) -> bool {
        self.client
            .as_ref()
            .is_some_and(crate::tools::acp::Client::child_gone)
    }

    /// Open the agent process and this turn's ACP session: `session/load` the
    /// id this e-agent session last used (the agent's own capabilities decide;
    /// the client falls back visibly to `session/new`), or `session/new` when
    /// there is none.
    async fn connect(&mut self) -> anyhow::Result<()> {
        // The first turn waits for the parent's metadata row (see
        // `await_metadata_row`): opening the conversation before that row
        // exists would leave the binding unwritable.
        if let Some(ready) = self.metadata_ready.take() {
            let _ = ready.await;
        }
        if self.client.is_some() {
            // A child that exited between turns is DEAD, not reusable: the
            // next prompt would just fail. Detect it here (the reader flips
            // `gone` when the agent's stdout closes) so this turn reopens the
            // conversation with `session/load` instead of burning a turn.
            match self.client.as_ref() {
                Some(client) if !client.child_gone() => return Ok(()),
                Some(_) => trace_child_replaced(),
                None => return Ok(()),
            }
            self.client = None;
        }
        let stored = match (&self.store, &self.root) {
            (Some(store), Some(root)) if !self.session.is_empty() => store
                .acp_binding(root, &self.session)
                .await
                .context("cannot read the stored ACP conversation")?,
            _ => None,
        };
        // An ACP session belongs to the directory the agent opened it in. The
        // durable binding records that directory, so a resume into a different
        // workspace must be refused HERE — sending `session/load` would attach
        // a conversation whose files this workspace cannot see (and on an agent
        // that accepts the load, do it silently).
        if let Some(binding) = &stored
            && let Some(opened_in) = &binding.workspace
        {
            let here = canonical(&self.cwd);
            if Path::new(opened_in) != here {
                bail!(
                    "the ACP conversation {} was opened in {opened_in}, but this session runs in \
                     {}: an ACP session is bound to its working directory, so it is not resumed \
                     across workspaces — delegate with the original `workspace`, or start a \
                     fresh subagent",
                    binding.session_id,
                    here.display(),
                );
            }
        }
        let plan = match stored
            .map(|binding| binding.session_id)
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
        {
            Some(id) => Plan {
                open: Open::Load(id),
                notice: None,
            },
            // A fresh conversation is the normal first turn of a child: no
            // notice, no display line.
            None => Plan {
                open: Open::New,
                notice: None,
            },
        };
        let client = Client::connect(
            &self.config,
            &self.cwd,
            &plan,
            self.handle.clone(),
            self.display.as_ref(),
        )
        .await
        .map_err(|error| anyhow!("{error}"))?;
        // A handshake that fell back to a new session (an unnegotiated or
        // failed `session/load`) must be visible: the caller was told the
        // conversation continues, and it does not.
        for notice in client.notices() {
            self.show(notice.as_str());
        }
        self.remember(client.session_id()).await?;
        self.opened_in = Some(self.cwd.clone());
        self.client = Some(client);
        Ok(())
    }

    /// Persist the ACP conversation this subagent now continues: the id AND
    /// the canonical workspace it was opened in, in ONE row update. Required,
    /// not best effort — a stale row would make the NEXT process resume a
    /// different conversation while the answer claims this one, and a missing
    /// workspace would make a cross-workspace resume undetectable.
    async fn remember(&self, session_id: &str) -> anyhow::Result<()> {
        let (Some(store), Some(root)) = (&self.store, &self.root) else {
            return Ok(());
        };
        if self.session.is_empty() {
            return Ok(());
        }
        let workspace = canonical(&self.cwd);
        store
            .set_acp_binding(
                root,
                &self.session,
                Some(session_id),
                Some(&workspace.to_string_lossy()),
            )
            .await
            .with_context(|| {
                format!(
                    "cannot persist ACP conversation {session_id} ({}) for session {}",
                    workspace.display(),
                    self.session
                )
            })
    }

    /// One display line to the session's UI (best effort: no sink, or a
    /// closed channel, is not a turn failure).
    fn show(&self, line: &str) {
        if let Some(display) = &self.display {
            let _ = display.send(AgentEvent::Display(line.to_owned()));
        }
    }

    async fn turn(&mut self, messages: &[Message]) -> anyhow::Result<(String, Option<Usage>)> {
        self.connect().await?;
        let text = newest_user_text(messages)?;
        let response = {
            let client = self
                .client
                .as_ref()
                .ok_or_else(|| anyhow!("the ACP agent is not running"))?;
            // One accumulation window per turn: the previous turn's text must
            // not leak into this answer.
            client.reset_turn();
            let session_id = client.session_id().to_owned();
            client
                .request(
                    "session/prompt",
                    serde_json::json!({
                        "sessionId": session_id,
                        "prompt": [{"type": "text", "text": text}],
                    }),
                    self.timeout,
                )
                .await
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                // The child is gone or wedged: drop it (kill + reap) so the
                // next turn reopens the SAME ACP session with `session/load`
                // instead of prompting a corpse.
                let described = match self.client.take() {
                    Some(client) => client.describe(error),
                    None => error,
                };
                return Err(anyhow!("{described}"));
            }
        };
        // Assistant text wins; thought text is the fallback when the agent
        // streamed no answer text at all (the `acp_prompt` rule).
        let (assistant, thought) = self
            .client
            .as_ref()
            .map(Client::accumulated)
            .unwrap_or_default();
        let content = if assistant.trim().is_empty() {
            thought
        } else {
            assistant
        };
        let finish_reason = response
            .get("stopReason")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        Ok((content, usage_from(&response, finish_reason)))
    }
}

impl Clone for AcpModel {
    /// A fresh, unspawned conversation: the session factory clones models, and
    /// two sessions must never share one child.
    fn clone(&self) -> Self {
        Self::new(self.config.clone(), self.cwd.clone())
    }
}

#[async_trait::async_trait]
impl Model for AcpModel {
    fn set_request_session_id(&mut self, id: &str) {
        self.session = id.to_owned();
    }

    fn set_session_handle(&mut self, session_id: &str, handle: SessionHandle) {
        self.session = session_id.to_owned();
        self.handle = Some(handle);
    }

    fn set_event_sender(&mut self, sender: mpsc::UnboundedSender<AgentEvent>) {
        self.display = Some(sender);
    }

    /// One ACP turn. The answer is the text the agent streamed, committed as
    /// one assistant message; the live view shows the `[acp] …` progress lines
    /// the client sends to the display sink while the prompt runs (a delta
    /// callback cannot cross the reader task, and ACP's own `session/update`
    /// chunks ARE that progress).
    async fn complete(
        &mut self,
        messages: &[Message],
        _tools: &[ToolSpec],
        _on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        let (content, usage) = self.turn(messages).await?;
        let content = content.trim_end().to_owned();
        Ok((
            AssistantMessage {
                content: (!content.is_empty()).then_some(content),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            usage,
        ))
    }

    fn name(&self) -> &str {
        &self.config.binary
    }
}

/// One line when a turn finds its agent process gone: the child died while no
/// turn was running, so this turn reopens the same ACP session.
fn trace_child_replaced() {
    tracing::info!(
        target: "e_agent",
        "ACP agent exited between turns; reopening its session with `session/load`"
    );
}

/// The canonical form of a workspace path, used for BOTH sides of the cwd
/// comparison (what gets persisted, and what a later turn resolves). A path
/// that no longer exists falls back to itself: the comparison then simply
/// fails closed.
fn canonical(path: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// ACP is stateful: the agent holds the conversation, so a turn sends only the
/// newest user text instead of replaying history.
fn newest_user_text(messages: &[Message]) -> anyhow::Result<String> {
    messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::User { content, .. } => Some(content.clone()),
            _ => None,
        })
        .ok_or_else(|| anyhow!("ACP model requires a user message to prompt the agent"))
}

/// One `session/prompt` may legitimately take minutes, so this only breaks a
/// wedged child (the same ceiling `acp_prompt` uses); cancelling the turn is
/// the real escape hatch.
const PROMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Map an ACP prompt-response `usage` object onto e-agent's token accounting.
/// Both the ACP wire casing and snake_case are accepted; `None` when the agent
/// reports no counts at all.
fn usage_from(usage: &serde_json::Value, finish_reason: Option<String>) -> Option<Usage> {
    let number = |camel: &str, snake: &str| {
        usage
            .get(camel)
            .or_else(|| usage.get(snake))
            .and_then(serde_json::Value::as_u64)
    };
    let input = number("inputTokens", "input_tokens");
    let output = number("outputTokens", "output_tokens");
    if input.is_none() && output.is_none() {
        return None;
    }
    Some(Usage {
        input_tokens: input.unwrap_or(0),
        output_tokens: output.unwrap_or(0),
        cache_hit_tokens: number("cachedReadTokens", "cached_read_tokens"),
        cache_miss_tokens: None,
        reasoning_tokens: number("thoughtTokens", "thought_tokens"),
        finish_reason,
    })
}

#[cfg(test)]
mod tests;
