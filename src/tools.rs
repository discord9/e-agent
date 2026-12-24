use std::time::Duration;

use serde_json::{Value, json};

use crate::agent::{Tool, ToolOutput, ToolSpec};
use crate::workspace::Workspace;

mod acp;
mod background;
mod bash;
mod file;
pub(crate) mod history;
mod image_generation;
mod images;
pub(crate) mod link_ref;
mod notes;
pub mod output;
#[cfg(target_os = "linux")]
mod rust;
mod tasks;
pub(crate) mod user_input;
mod web;
#[cfg(windows)]
mod windows_sandbox;

// Only the test module builds file tools straight from this module's
// children; production paths use the explicit re-exports below.
#[cfg(test)]
use file::*;
use history::History;
use output::*;
use tasks::*;
use user_input::RequestUserInput;
pub(crate) use user_input::parse_questions;
use web::*;

pub(crate) use acp::acp_tool;
pub use background::{
    BackgroundTaskInfo, BackgroundTasks, ExitSlot, OutputSlot, SpoolWindow, TaskDisplayMeta,
    TaskExit, TaskSpool, new_exit_slot,
};
pub use bash::bash_tool;
pub use file::{file_tools, read_only_file_tools, undo_file_op};
pub(crate) use image_generation::{AuthResolver, generate_image_tool};
#[cfg(target_os = "linux")]
pub(crate) use rust::resolve_rustc;
#[cfg(target_os = "linux")]
pub use rust::run_rust_tool;

// The `#[cfg(test)] mod tests` child re-imports these names via `use super::*`.
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(test)]
use crate::agent::AgentEvent;

#[cfg(test)]
use background::*;

#[cfg(test)]
use bash::*;

/// Serializes tests that record/undo file operations: the undo stack is
/// process-global, so parallel tests would steal each other's snapshots.
/// Async-aware because the tests hold it across tool-execution awaits.
#[cfg(test)]
pub(crate) static UNDO_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Empty the undo stack. Test-only: undo tests outside the tools module
/// (server, TUI) use this to start from a known state.
#[cfg(test)]
pub(crate) fn clear_undo_stack() {
    file::clear_undo_stack();
}

const READ_LIMIT: usize = 64 * 1024;
const DEFAULT_READ_LINES: usize = 2000;
const OUTPUT_LIMIT: usize = 64 * 1024;

/// Resolved web-search backend: the Exa API key, a SearXNG base URL, or a
/// DeepSeek API key (which serves `web_search`).
/// The session factory resolves `[web_search]` once at startup and hands
/// the setting over via the process environment (see
/// [`SEARXNG_BASE_URL_ENV`] and [`DEEPSEEK_API_KEY_ENV`]); the registration
/// helpers below take it explicitly, so every backend stays testable without
/// touching the env.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WebSearchSource {
    /// Exa (the default provider): the API key.
    Exa(String),
    /// SearXNG: the base URL; requests go to `{base_url}/search` and carry
    /// no credential.
    Searxng(String),
    /// DeepSeek: the API key used by `tools/search`.
    Deepseek(String),
}

impl WebSearchSource {
    /// The registered tool, `None` when the configured value is blank (the
    /// tool stays unregistered, exactly like an absent Exa key).
    fn into_tool(self) -> Option<Box<dyn Tool>> {
        match self {
            Self::Exa(key) => {
                let key = key.trim().to_owned();
                (!key.is_empty()).then(|| Box::new(WebSearch::new(key)) as Box<dyn Tool>)
            }
            Self::Searxng(base_url) => {
                let base_url = base_url.trim().to_owned();
                (!base_url.is_empty())
                    .then(|| Box::new(WebSearch::searxng(base_url)) as Box<dyn Tool>)
            }
            Self::Deepseek(key) => {
                let key = key.trim().to_owned();
                (!key.is_empty()).then(|| Box::new(WebSearch::deepseek(key)) as Box<dyn Tool>)
            }
        }
    }
}

/// Resolved `web_fetch` backend, selected independently of the search
/// backend by `[web_search] fetch_provider`: the same section may send
/// searches to SearXNG and fetches to DeepSeek.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WebFetchSource {
    /// The default: this process GETs the URL itself, over its own egress.
    Local,
    /// DeepSeek `tools/fetch` with the resolved API key.
    Deepseek(String),
}

impl WebFetchSource {
    /// The registered tool, `None` when the backend has no usable
    /// credential. The local fetch is registered only alongside a usable
    /// search source ([`web_toolset`]): that pairing is the whole opt-in
    /// boundary, mirrored from `web_search`.
    fn into_tool(self, search_registered: bool) -> Option<Box<dyn Tool>> {
        match self {
            Self::Local => search_registered.then(|| Box::new(WebFetch::local()) as Box<dyn Tool>),
            Self::Deepseek(key) => {
                let key = key.trim().to_owned();
                (!key.is_empty()).then(|| Box::new(WebFetch::deepseek(key)) as Box<dyn Tool>)
            }
        }
    }
}

/// The web tools in registration order: `web_search` (when its source is
/// usable) immediately followed by `web_fetch` (when it has a backend). The
/// local fetch needs a usable search source; a DeepSeek fetch carries its own
/// credential and can register on its own.
fn web_toolset(
    search: Option<WebSearchSource>,
    fetch: Option<WebFetchSource>,
) -> Vec<Box<dyn Tool>> {
    let search = search.and_then(WebSearchSource::into_tool);
    let search_registered = search.is_some();
    search
        .into_iter()
        .chain(fetch.and_then(|fetch| fetch.into_tool(search_registered)))
        .collect()
}

/// Internal transport for a config-selected SearXNG backend: the session
/// factory sets this variable once at startup (single-threaded, like
/// `EXA_API_KEY`) so subagent sessions, which load no global config, see the
/// same backend. It is internal plumbing, never a user-facing knob.
pub(crate) const SEARXNG_BASE_URL_ENV: &str = "E_AGENT_SEARXNG_BASE_URL";

/// Internal transport for a config-selected DeepSeek backend: the session
/// factory sets this variable once at startup (single-threaded, like
/// `EXA_API_KEY`) so subagent sessions, which load no global config, see the
/// same backend. It is internal plumbing, never a user-facing knob: users
/// configure `[web_search] provider = "deepseek"` plus a key file/env.
pub(crate) const DEEPSEEK_API_KEY_ENV: &str = "E_AGENT_DEEPSEEK_API_KEY";

/// Environment variables stripped from sandboxed child processes on every
/// platform; the agent reads credentials directly, bash never needs them.
/// Every internal credential transport (like [`DEEPSEEK_API_KEY_ENV`]) must be
/// listed here too, or a sandboxed `env` prints it.
pub(crate) const SANDBOX_SECRET_ENV: &[&str] = &[
    "EXA_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "DEEPSEEK_API_KEY",
    "MOONSHOT_API_KEY",
    "KIMI_API_KEY",
    DEEPSEEK_API_KEY_ENV,
];

/// Internal transport for the config-selected `web_search` provider: the
/// session factory sets it to `exa`, `searxng` or `deepseek` so the backend
/// is explicit instead of inferred from whichever credential happens to be
/// present (`provider = "searxng"` with a DeepSeek credential for the fetch
/// would otherwise capture the search backend too). Internal plumbing, never
/// a user-facing knob; the value is a selector, not a credential, so it is
/// not in [`SANDBOX_SECRET_ENV`].
pub(crate) const WEB_SEARCH_PROVIDER_ENV: &str = "E_AGENT_WEB_SEARCH";

/// Internal transport for the config-selected `web_fetch` backend: `deepseek`
/// when `[web_search] fetch_provider = "deepseek"`, absent otherwise (the
/// local fetch this process performs itself). Also a selector, never a
/// credential.
pub(crate) const WEB_FETCH_PROVIDER_ENV: &str = "E_AGENT_WEB_FETCH";

/// The resolved web-search backend from the process environment: the
/// explicit `[web_search] provider` selector when the config set one, else
/// credential presence (the legacy rule).
fn web_search_source_from_env() -> Option<WebSearchSource> {
    web_search_source_from(
        std::env::var(WEB_SEARCH_PROVIDER_ENV).ok(),
        std::env::var(DEEPSEEK_API_KEY_ENV).ok(),
        std::env::var(SEARXNG_BASE_URL_ENV).ok(),
        std::env::var("EXA_API_KEY").ok(),
    )
}

/// With no selector, precedence is deepseek > searxng > exa, so an
/// `EXA_API_KEY`-only setup (or any pre-selector config) keeps working.
/// Blank values are ignored on both paths. A selector naming a backend whose
/// credential is missing resolves to nothing rather than falling back to a
/// different provider: the choice was explicit.
fn web_search_source_from(
    provider: Option<String>,
    deepseek_key: Option<String>,
    searxng_base_url: Option<String>,
    exa_key: Option<String>,
) -> Option<WebSearchSource> {
    let usable = |value: Option<String>| {
        value
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    match usable(provider).as_deref() {
        Some("exa") => return usable(exa_key).map(WebSearchSource::Exa),
        Some("searxng") => return usable(searxng_base_url).map(WebSearchSource::Searxng),
        Some("deepseek") => return usable(deepseek_key).map(WebSearchSource::Deepseek),
        // Absent, blank or unknown (config validation owns the values).
        _ => {}
    }
    usable(deepseek_key)
        .map(WebSearchSource::Deepseek)
        .or_else(|| usable(searxng_base_url).map(WebSearchSource::Searxng))
        .or_else(|| usable(exa_key).map(WebSearchSource::Exa))
}

/// The resolved fetch backend from the process environment: DeepSeek when the
/// config selected it (the key then comes from [`DEEPSEEK_API_KEY_ENV`]),
/// else the local fetch. Registration still gates the local fetch on a usable
/// search source; this only reports the choice.
fn web_fetch_source_from_env() -> Option<WebFetchSource> {
    web_fetch_source_from(
        std::env::var(WEB_FETCH_PROVIDER_ENV).ok(),
        std::env::var(DEEPSEEK_API_KEY_ENV).ok(),
    )
}

fn web_fetch_source_from(
    provider: Option<String>,
    deepseek_key: Option<String>,
) -> Option<WebFetchSource> {
    let usable = |value: Option<String>| {
        value
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    match usable(provider).as_deref() {
        Some("deepseek") => usable(deepseek_key).map(WebFetchSource::Deepseek),
        // Absent/blank/`local`/unknown: the process fetches the page itself.
        _ => Some(WebFetchSource::Local),
    }
}

/// Check whether bwrap is installed and user namespaces work.
/// Used at startup and by sandbox tests to skip when unavailable.
pub fn bwrap_available() -> bool {
    std::process::Command::new("bwrap")
        .args(["--unshare-all", "--ro-bind", "/", "/", "/bin/true"])
        .status()
        .ok()
        .is_some_and(|status| status.success())
}

/// Built-in tools plus the shared background-task registry, exposed so that
/// other tools (e.g. delegate) can schedule background work too.
///
/// `read_only` (the main session's `--read-only` policy): file tools shrink
/// to `read_file`, bash runs in a narrowed read-only sandbox with network
/// disabled, and — fail closed — there is no bash at all when the sandbox is
/// not enabled.
///
/// `background_timeout` is the background bash timeout
/// (`Some(Duration)` = timeout, `None` = no timeout / run forever).
///
/// The foreground bash timeout is resolved from the workspace's
/// `<workspace>/.e-agent/config.toml` `[bash]` override plus the 30s default
/// (no global config is available here). The main session factory passes the
/// full global + workspace policy via [`builtins_with_bash_timeout`].
pub fn builtins(
    workspace: Workspace,
    sandbox: crate::config::SandboxPolicy,
    read_only: bool,
    background_timeout: Option<Duration>,
) -> (Vec<Box<dyn Tool>>, BackgroundTasks) {
    let bash_timeout = crate::config::resolve_bash_timeout(None, workspace.root()).unwrap_or(None);
    builtins_with_bash_timeout(
        workspace,
        sandbox,
        read_only,
        background_timeout,
        bash_timeout,
    )
}

/// Like [`builtins`], with the foreground bash timeout passed explicitly.
/// The main session resolves it from the full config (`[bash]` global +
/// workspace override) via [`crate::config::resolve_bash_timeout`].
pub fn builtins_with_bash_timeout(
    workspace: Workspace,
    sandbox: crate::config::SandboxPolicy,
    read_only: bool,
    background_timeout: Option<Duration>,
    bash_timeout: Option<Duration>,
) -> (Vec<Box<dyn Tool>>, BackgroundTasks) {
    builtins_with_web_search(
        workspace,
        web_search_source_from_env(),
        web_fetch_source_from_env(),
        sandbox,
        read_only,
        background_timeout,
        bash_timeout,
    )
}

/// Builtin tools bound to an existing background-task registry.
///
/// Subagents use this path to share global task visibility while their bash
/// facade is independently bound to the subagent Agent's completion sink.
/// `read_only` applies the read-only role policy (see [`builtins`]).
/// `protect_git` comes from the role's frontmatter (default true): when true,
/// bash binds `<workspace>/.git` read-only on non-Windows; the Windows
/// write-sandbox MVP rejects the mode before execution, so a role with
/// `protect_git = false` is how a fixer/subagent gets a working shell under
/// the Windows sandbox.
///
/// `self_session_id` identifies the calling subagent's ownership scope
/// (`Some` for subagents, `None` otherwise) for background-task visibility
/// and cancellation.
pub fn builtins_with_background(
    workspace: Workspace,
    background: BackgroundTasks,
    sandbox: crate::config::SandboxPolicy,
    read_only: bool,
    protect_git: bool,
    self_session_id: Option<String>,
) -> Vec<Box<dyn Tool>> {
    // Subagents have no loaded global Config; apply the workspace `[bash]`
    // override plus the default (mirrors `builtins`).
    let bash_timeout = crate::config::resolve_bash_timeout(None, workspace.root()).unwrap_or(None);
    // Subagent / fixer: protect_git defaults to true so .git is read-only;
    // a role frontmatter `protect_git = false` opts out (needed under the
    // Windows sandbox, whose MVP cannot enforce the protection).
    tools_with_background_and_web_search(
        workspace,
        background,
        web_search_source_from_env(),
        web_fetch_source_from_env(),
        sandbox,
        protect_git,
        read_only,
        bash_timeout,
        self_session_id,
        // Subagents: enable the unchanged-snapshot poll guard on
        // get_background_tasks with a 3rd-poll termination threshold (each
        // subagent instance owns its tools, so guards are independent per
        // instance; the main agent gets its softer 5th-poll threshold via
        // `builtins`).
        Some(SUBAGENT_POLL_GUARD_THRESHOLD),
    )
}

fn builtins_with_web_search(
    workspace: Workspace,
    web_search: Option<WebSearchSource>,
    web_fetch: Option<WebFetchSource>,
    sandbox: crate::config::SandboxPolicy,
    read_only: bool,
    background_timeout: Option<Duration>,
    bash_timeout: Option<Duration>,
) -> (Vec<Box<dyn Tool>>, BackgroundTasks) {
    let background = BackgroundTasks::new(background_timeout, sandbox.clone());
    // Main agent: protect_git = false so git worktree/add/commit work.
    let tools = tools_with_background_and_web_search(
        workspace,
        background.clone(),
        web_search,
        web_fetch,
        sandbox,
        false,
        read_only,
        bash_timeout,
        // The main agent has no own session id to annotate.
        None,
        // Main builtins carry the unchanged-snapshot poll guard with a
        // 5th-poll termination threshold: the 3rd and 4th consecutive
        // unchanged polls return the reminder, the 5th ends the turn
        // (softer than the subagent 3rd-poll threshold, but repeated
        // get_background_tasks calls never poll forever).
        Some(MAIN_POLL_GUARD_THRESHOLD),
    );
    (tools, background)
}

/// Narrow a resolved sandbox policy for read-only roles: the workspace is
/// mounted read-only and extra writable roots are dropped, while the network
/// follows the main `[sandbox]` configuration (default true) so read-only
/// network operations (curl GET, git fetch) stay possible. Readable roots are
/// kept — reads stay possible. To disable networking for read-only roles too,
/// set `[sandbox] network = false`.
pub(crate) fn read_only_sandbox(sandbox: &crate::config::Sandbox) -> crate::config::Sandbox {
    crate::config::Sandbox {
        enabled: true,
        network: sandbox.network,
        workspace_writable: false,
        gpu: sandbox.gpu,
        writable_paths: Vec::new(),
        readable_paths: sandbox.readable_paths.clone(),
        writable_mounts: Vec::new(),
        readable_mounts: sandbox.readable_mounts.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn tools_with_background_and_web_search(
    workspace: Workspace,
    background: BackgroundTasks,
    web_search: Option<WebSearchSource>,
    web_fetch: Option<WebFetchSource>,
    sandbox: crate::config::SandboxPolicy,
    protect_git: bool,
    read_only: bool,
    bash_timeout: Option<Duration>,
    self_session_id: Option<String>,
    poll_guard: Option<u8>,
) -> Vec<Box<dyn Tool>> {
    let mut tools = if read_only {
        // Read-only roles get no write/edit tools at all; the two image
        // readers stay (they only write the global image cache).
        read_only_file_tools(&workspace)
    } else {
        file_tools(&workspace)
    };
    tools.push(notes::notes_tool(&workspace, read_only));
    tools.push(Box::new(GetBackgroundTasks::new(
        background.clone(),
        self_session_id.clone(),
        poll_guard,
    )));
    tools.push(Box::new(CancelBackgroundTask {
        background: background.clone(),
        self_session_id: self_session_id.clone(),
    }));
    // Bash for read-only roles only exists inside a bwrap policy; without one
    // (sandbox disabled / bwrap unavailable) there is no bash — fail closed
    // rather than an unsandboxed shell. A later reload that drops the policy
    // is caught per dispatch by the tool itself.
    if (!read_only || sandbox.snapshot().is_some())
        && let Ok(tool) = bash_tool(
            workspace,
            background,
            sandbox,
            protect_git,
            read_only,
            bash_timeout,
            // 发起者会话：subagent 传自己的 session id（None = 主会话/未知），
            // bash 后台任务在共享 registry 里标注真正的发起者。GetBackgroundTasks
            // 后面还要用 self_session_id，这里 clone。
            self_session_id.clone(),
        )
    {
        tools.push(tool);
    }
    // Web tools: `web_search` for a usable source, immediately followed by
    // `web_fetch` for its own backend (local by default, DeepSeek when
    // `[web_search] fetch_provider = "deepseek"`).
    tools.extend(web_toolset(web_search, web_fetch));
    // Goal tools ride on every session (main + subagents): each session's
    // runner executes them against ITS OWN goal state, so a subagent can
    // never touch its parent's goal.
    tools.extend(goal_tools());
    // Model-requested compaction is runner-intercepted, but is available in
    // every builtin set so main and subagent sessions share the same contract.
    tools.push(Box::new(RequestCompaction));
    tools.push(Box::new(GetContextUsage));
    // The always-on, read-only `read_output` tool (every session: main,
    // read-only main, ordinary/read-only subagents, btw forks). The runner
    // intercepts it by name with the session's store.
    tools.push(Box::new(ReadOutput));
    // History is runner-intercepted so it cannot select another workspace or
    // session; the runner binds the current store/root/session.
    tools.push(Box::new(History));
    tools
}

/// Root-session-only human input marker. The runner supplies the answer;
/// subagents and btw forks intentionally use the common builtins above.
pub fn add_root_user_input_tool(tools: &mut Vec<Box<dyn Tool>>) {
    tools.push(Box::new(RequestUserInput));
}

/// Root-session-only session links: `link_ref`, `unlink_ref`, `list_refs`.
///
/// They are deliberately NOT in the common builtins. A link is what feeds the
/// PR/issue watcher, and the watcher turns an observed change into a model
/// turn: a writable subagent that could link a PR would be able to schedule
/// automatic turns for a session whose job is one delegated task. Both halves
/// are installed together, by the root session construction (this and
/// `SessionRunner::with_ref_watch`), so the child path has nothing to disable.
/// Inside a read-only role only the read verb exists — the same rule notes
/// writes follow (nothing mutating is registered at all, rather than
/// registered-then-refused).
pub fn add_root_ref_tools(tools: &mut Vec<Box<dyn Tool>>, read_only: bool) {
    if !read_only {
        tools.push(Box::new(link_ref::LinkRef));
        tools.push(Box::new(link_ref::UnlinkRef));
    }
    tools.push(Box::new(link_ref::ListRefs));
}

fn spec(name: &str, description: &str, properties: Value, required: &[&str]) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters: json!({"type": "object", "properties": properties, "required": required}),
    }
}

/// Closed-schema builder for runner-intercepted zero-argument/context tools
/// and Goal tools. Unknown fields are rejected by provider validation and
/// by the runner where arguments are parsed.
fn goal_spec(name: &str, description: &str, properties: Value, required: &[&str]) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters: json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        }),
    }
}

fn required_string<'a>(arguments: &'a Value, name: &str) -> Result<&'a str, String> {
    arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("`{name}` must be a string"))
}

fn optional_usize(arguments: &Value, name: &str) -> Result<Option<usize>, String> {
    arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?
        .get(name)
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| format!("`{name}` must be a non-negative integer"))
        })
        .transpose()
}

fn optional_bool(arguments: &Value, name: &str) -> Result<bool, String> {
    arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?
        .get(name)
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| format!("`{name}` must be a boolean"))
        })
        .transpose()
        .map(|value| value.unwrap_or(false))
}

/// `get_goal` / `update_goal`: the RUNNER intercepts their execution by
/// name (the session's goal state + durable commit live in the runner);
/// the fallback `execute` only fires on direct `Agent::run` paths (tests).
pub struct GetGoal;
pub struct UpdateGoal;
pub struct RequestCompaction;
pub struct GetContextUsage;

pub fn goal_tools() -> Vec<Box<dyn Tool>> {
    vec![Box::new(GetGoal), Box::new(UpdateGoal)]
}

#[async_trait::async_trait]
impl Tool for GetContextUsage {
    fn spec(&self) -> ToolSpec {
        goal_spec(
            "get_context_usage",
            "Report the most recent successfully completed regular provider request's context input and configured context window to inform compaction timing. This is historical, not an exact next-request forecast.",
            json!({}),
            &[],
        )
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("get_context_usage is executed by the session runner".into())
    }
}

#[async_trait::async_trait]
impl Tool for RequestCompaction {
    fn spec(&self) -> ToolSpec {
        goal_spec(
            "request_compaction",
            "Request compaction only at a meaningful semantic phase boundary (for example after investigation, implementation, or verification is complete and before moving to the next phase), when earlier detailed context can safely be summarized. Do not call mechanically every round or promise exact remaining tokens. Existing 80% auto-compaction remains a fallback.",
            json!({}),
            &[],
        )
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("request_compaction is executed by the session runner".into())
    }
}

#[async_trait::async_trait]
impl Tool for GetGoal {
    fn spec(&self) -> ToolSpec {
        goal_spec(
            "get_goal",
            "Read the session's current goal (a living document): id, revision, objective, success criteria, status, progress, blocked reason and the live `continuation` ({state, unit, total, remaining, reason}) driver. Evidence is OMITTED by default: `evidence_total` reports how many items exist and `evidence_hint` explains how to read them. Pass `fields` to select a subset; to read evidence, include `\"evidence\"` and page it in original order with `evidence_offset` / `evidence_limit` (default 20, max 100), following `evidence_next_offset` until it is null. Goals are created by the user (/goal set …), never by the model.",
            json!({
                "fields": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "enum": ["id", "revision", "objective", "success_criteria", "status", "progress", "evidence", "evidence_total", "blocked_reason", "continuation"]
                    },
                    "description": "subset of goal fields to return; omitted = compact view without evidence contents"
                },
                "evidence_offset": {"type": "integer", "minimum": 0, "description": "0-based evidence offset; requires fields including \"evidence\""},
                "evidence_limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "evidence items per page (default 20); requires fields including \"evidence\""}
            }),
            &[],
        )
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("get_goal is executed by the session runner".into())
    }
}

#[async_trait::async_trait]
impl Tool for UpdateGoal {
    fn spec(&self) -> ToolSpec {
        goal_spec(
            "update_goal",
            "Update the session's goal under an id + revision CAS (revision from get_goal or the previous non-clear update_goal receipt, which returns the committed revision; `clear` returns no revision). Actions: progress (replace the whole `progress` text), edit (exact literal replacement inside `progress`: set `field:\"progress\"` plus either `old`+`new` or `edits:[{old,new}]`, applied in order against one temporary copy; every `old` must match exactly once, `new` may be empty to delete, and any failure leaves no partial edit; the revision bumps once), pause, resume, block (set `blocked_reason`), complete (requires non-empty `evidence` in the SAME call; pure analysis may use an explicit `unverified: <analysis>` string), clear. `evidence` (string array) appends evidence. Never creates a goal.",
            json!({
                "id": {"type": "string", "description": "goal id from get_goal"},
                "revision": {"type": "integer", "description": "current revision from get_goal or the previous non-clear update_goal receipt (CAS)"},
                "action": {"type": "string", "enum": ["progress", "edit", "pause", "resume", "block", "complete", "clear"]},
                "progress": {"type": "string", "description": "required for action=progress; not accepted for action=edit"},
                "field": {"type": "string", "enum": ["progress"], "description": "action=edit: document field to edit (only progress)"},
                "old": {"type": "string", "description": "action=edit: exact existing text, must match exactly once; mutually exclusive with edits"},
                "new": {"type": "string", "description": "action=edit: replacement text, may be empty to delete; mutually exclusive with edits"},
                "edits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old": {"type": "string"},
                            "new": {"type": "string"}
                        },
                        "required": ["old", "new"],
                        "additionalProperties": false
                    },
                    "description": "action=edit: ordered exact replacements, mutually exclusive with old/new"
                },
                "blocked_reason": {"type": "string", "description": "required for action=block; not accepted for action=edit"},
                "success_criteria": {"type": "array", "items": {"type": "string"}, "description": "replaces the goal's success criteria"},
                "evidence": {"type": "array", "items": {"type": "string"}, "description": "appends evidence (required non-empty for complete)"}
            }),
            &["id", "revision", "action"],
        )
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("update_goal is executed by the session runner".into())
    }
}

#[cfg(test)]
#[path = "tools_tests.rs"]
mod tests;

/// Windows restricted-token sandbox tests: `#[cfg(all(test, windows))]`
/// (compiled only when running the test suite on Windows, where the
/// write-restriction code paths are real).
#[cfg(all(test, target_os = "linux"))]
#[path = "tools/rust_tests.rs"]
mod rust_tests;

#[cfg(all(test, windows))]
#[path = "tools/windows_sandbox_tests.rs"]
mod windows_sandbox_tests;
