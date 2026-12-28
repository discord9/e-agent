//! Headless HTTP server (`e-agent --serve`): axum 0.8 + SSE + SessionRegistry.
//!
//! Serves a single-file web UI at `/` (compiled in via `include_str!` once
//! `src/ui/index.html` exists; a minimal placeholder page before that) and a
//! token-authenticated `/api/*` surface for managing live sessions:
//!
//! | Method | Path                              | Semantics                          |
//! |--------|-----------------------------------|------------------------------------|
//! | GET    | `/api/sessions`                   | list sessions (`?exclude=archived_children` = sidebar default set) |
//! | POST   | `/api/sessions`                   | create a session                   |
//! | GET    | `/api/sessions/{id}/events`       | SSE: snapshot, then live events    |
//! | GET    | `/api/sessions/{id}/history`      | segmented history (head or older)  |
//! | GET    | `/api/sessions/{id}/summary`     | per-turn summary cache (desktop pet) |
//! | GET    | `/api/sessions/{id}/usage`        | persisted token usage (session + subagents) |
//! | POST   | `/api/sessions/{id}/prompt`       | queue a prompt                     |
//! | POST   | `/api/sessions/{id}/btw`          | fork into a persistent subagent    |
//! | GET    | `/api/sessions/{id}/fork-candidates` | turn boundaries to fork at (at/seq/preview) |
//! | POST   | `/api/sessions/{id}/fork`          | fork at a turn boundary into a `fork-…` session |
//! | POST   | `/api/sessions/{id}/cancel`       | cancel the in-flight turn          |
//! | POST   | `/api/sessions/{id}/compact`      | request compaction                 |
//! | GET    | `/api/models`                     | switchable model profile names (web `/model` autocomplete) |
//! | GET    | `/api/providers`                  | configured providers + `discoverable` (no credentials) |
//! | GET    | `/api/providers/{name}/models`    | one explicit `{base_url}/models` discovery (fixed notes, no redirects) |
//! | GET    | `/api/pet/config`                 | live desktop pet sprite settings |
//! | GET    | `/api/pet/sprite`                 | configured local sprite-sheet bytes |
//! | POST   | `/api/sessions/{id}/model`        | switch model: `{profile,...}` or temporary `{provider,model,...}` |
//! | POST   | `/api/sessions/{id}/undo`         | undo the most recent file operation |
//! | GET    | `/api/sessions/{id}/goal`         | current goal snapshot (or null)     |
//! | POST   | `/api/sessions/{id}/goal`         | create / pause / resume / clear / continue the goal |
//! | PUT    | `/api/sessions/{id}/title`        | rename a session                  |
//! | GET    | `/api/sessions/{id}/refs`         | PR/issue links (`supported: false` on JSONL) |
//! | POST   | `/api/sessions/{id}/refs`         | add one PR/issue link             |
//! | DELETE | `/api/sessions/{id}/refs`         | remove one PR/issue link          |
//! | GET    | `/api/sessions/{id}/refs/status`  | chip states + detail lines, cache-only unless explicit `?refresh=1`; `cache_only=1` wins |
//! | POST   | `/api/sessions/{id}/refs/watch`   | "check now": wake the PR watcher for one ordinary poll |
//! | GET    | `/api/refs/search`                | sessions of this workspace linking PR/issue `number` (sidebar filter) |
//! | GET/POST | `/api/github/notifications`     | GitHub notifications (on by default; global `[github] notifications = false` or startup `E_AGENT_GITHUB_NOTIFICATIONS=0` disables it; one cached, coalesced `gh` window walk shared with the automatic linked-session notice watcher) |
//! | PUT    | `/api/github/notifications`       | Explicit manual mark-all-read (no body; server-chosen UTC cutoff; `205` clears the cache, `202` stays `read_pending: true` until a later normal walk confirms) |
//! | GET    | `/api/tasks`                        | running background tasks, all sessions |
//! | DELETE | `/api/sessions/{id}/tasks/{task_id}` | cancel one background task          |
//! | GET    | `/api/sessions/{id}/tasks/{task_id}/output` | full output of a running bash task |
//! | GET    | `/api/images/{hash}`               | content-addressed image bytes for `<img>` rendering |
//!
//! Authentication: a random token generated at startup (written to
//! `$XDG_STATE_HOME/e-agent/server.token` or `~/.local/state/e-agent/server.token`,
//! mode 0600) is required on every `/api/*` request as
//! `Authorization: Bearer <token>` or `?token=<token>`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};

use anyhow::{Context as AnyhowContext, anyhow};
use axum::body::{Body, Bytes};
use axum::extract::{
    DefaultBodyLimit, Path, Query, State,
    rejection::{BytesRejection, JsonRejection},
};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Error, Json, Router};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc, watch};

use crate::agent::{AgentEvent, CancellationSource, Message, Model, SessionEntry, preview};
use crate::config::SessionBackend;
use crate::delegate::Sessions;
use crate::runner::{
    IdlePolicy, PromptSubmission, SessionHandle, SessionStatus, SessionTask, UserInputRequest,
    WeakSessionHandle,
};
use crate::session_factory::{
    EffortOverride, SessionAlreadyLive, SessionBuild, SessionFactory, UnfinishedPolicy,
};
use crate::session_store::{
    FinishedTask, ListMetaDiagnostics, SessionStore, UsageDashboardMetadata, UsageDashboardRow,
};
use crate::tools::{BackgroundTaskInfo, BackgroundTasks};

pub(crate) mod github_notifications;
mod provider_models;

/// Heartbeat interval for SSE connections (comment line `: ping`).
const HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(15);

/// Bounded per-connection SSE queue. A stalled TCP peer cannot grow an
/// unbounded buffer (ToolResult payloads can be MB-sized): when the queue
/// fills, `forward_events` drops the connection and the frontend's 3s
/// reconnect logic re-establishes it.
const SSE_CHANNEL_CAPACITY: usize = 256;

/// Cap for the `snapshot` / `resync` event arrays. The in-memory event log
/// grows without bound on a long session; the initial snapshot is only a
/// fallback when the history route fails, and a resync only needs to cover
/// the broadcast gap (256) with margin, so the newest `SNAPSHOT_MAX` events
/// are enough to re-render a client.
const SNAPSHOT_MAX: usize = 1000;

/// Keep only the newest `SNAPSHOT_MAX` events of a log snapshot (drop the
/// oldest). Bounds the per-connection snapshot/resync frame size on long
/// sessions.
fn tail_snapshot(mut events: Vec<AgentEvent>) -> Vec<AgentEvent> {
    let len = events.len();
    if len > SNAPSHOT_MAX {
        events.drain(..len - SNAPSHOT_MAX);
    }
    events
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Startup
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

#[cfg(test)]
fn killed_notice_text(own: &[String], killed_subagents: &[(String, usize)]) -> Option<String> {
    if own.is_empty() && killed_subagents.is_empty() {
        return None;
    }
    let n = own.len() + killed_subagents.iter().map(|(_, n)| n).sum::<usize>();
    let mut text = format!(
        "[e-agent exited with {n} background task(s) still running; they were killed with the process. Re-run them if still needed:]"
    );
    if !own.is_empty() {
        text.push('\n');
        text.push_str(&own.join("\n"));
    }
    if !killed_subagents.is_empty() {
        text.push('\n');
        text.push_str("被杀子会话: ");
        text.push_str(
            &killed_subagents
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>()
                .join("、"),
        );
    }
    Some(text)
}

/// The startup GitHub notifications cache: the global `[github] notifications`
/// switch from the already-loaded config (default true when no config) is
/// combined with the released `E_AGENT_GITHUB_NOTIFICATIONS=0` forced-off env
/// value. Both are read once here; changing either requires a server restart,
/// and no config file is read again.
fn startup_github_notifications(
    factory: &SessionFactory,
) -> Arc<github_notifications::GithubNotifications> {
    let config_enabled = factory
        .current_config()
        .map(|config| config.github_notifications_enabled())
        .unwrap_or(true);
    github_notifications::GithubNotifications::production(
        github_notifications::enabled_from_config_and_env(config_enabled),
    )
}

/// Owner guard for the server-lifetime GitHub notification tasks. Dropping it
/// aborts the tasks (`JoinSet` drop) AND fires the owner-cancel watch so an
/// independently spawned shared fetch stops even while other `AppState` arcs
/// remain alive. Individual HTTP waiters still never cancel the shared fetch.
struct NotificationTasks {
    tasks: tokio::task::JoinSet<()>,
    cancel: Option<watch::Sender<()>>,
}

impl NotificationTasks {
    #[cfg(test)]
    fn len(&self) -> usize {
        self.tasks.len()
    }
}

impl Drop for NotificationTasks {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        self.tasks.abort_all();
    }
}

/// Spawn the server-lifetime GitHub notification tasks into one owner guard.
/// Both cancellation watches are subscribed synchronously BEFORE spawning, so
/// a shutdown sent immediately afterwards is observed; dropping the guard
/// aborts the tasks and cancels an in-flight shared fetch. Called only after
/// the listener is bound.
fn spawn_notification_tasks(state: &Arc<AppState>) -> NotificationTasks {
    let mut tasks = tokio::task::JoinSet::new();
    let mut cancel = None;
    if state.github_notifications.is_enabled() {
        let (deliveries, batches) = mpsc::unbounded_channel();
        state.github_notifications.set_delivery_sink(deliveries);
        let shutdown = state.shutdown.subscribe();
        state.github_notifications.set_shutdown(shutdown.clone());
        let (owner_tx, owner_rx) = watch::channel(());
        state.github_notifications.set_owner_cancel(owner_rx);
        cancel = Some(owner_tx);
        tasks.spawn(github_notifications::run_delivery(
            state.clone(),
            batches,
            shutdown.clone(),
        ));
        tasks.spawn(github_notifications::run_watcher(state.clone(), shutdown));
    }
    NotificationTasks { tasks, cancel }
}

/// Resolve the listen hosts once at startup: an explicit `--host` wins over
/// the global `[web]` listen list, which in turn replaces the historical
/// single loopback default. The config is global-only (`[web]` is ignored by
/// the project layer), and a bad global list refuses startup here.
fn listen_hosts(factory: &SessionFactory, host: Option<&str>) -> anyhow::Result<Vec<String>> {
    // Validate the global `[web] listen` config first: `--host` overrides the
    // list, but never bypasses an invalid global config.
    let configured = factory
        .current_config()
        .map(|config| config.web_listen())
        .transpose()?;
    if let Some(host) = host {
        return Ok(vec![host.to_owned()]);
    }
    match configured {
        Some(Some(addresses)) => Ok(addresses.into_iter().map(|ip| ip.to_string()).collect()),
        _ => Ok(vec![Ipv4Addr::LOCALHOST.to_string()]),
    }
}

/// A bound listener plus its HTTP authority (`host:port`, IPv6 bracketed).
/// All listeners are bound BEFORE the server reports readiness or starts any
/// background task, so a single failure closes the already-bound sockets and
/// exits with no partial service or side effects.
struct BoundListener {
    listener: tokio::net::TcpListener,
    authority: String,
}

/// Format a listen host as an HTTP authority: an IPv6 literal gets brackets;
/// a hostname or IPv4 stays as passed, preserving the old single-address
/// output for `--host`. Accepts a non-IPv6 hostname unchanged.
fn format_host_authority(host: &str, port: u16) -> String {
    if host.parse::<Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Bind every listen host. All addresses share the single configured port;
/// when that port is `0`, the first successful bind chooses the ephemeral port
/// and every following host is bound to that same actual port. Any failure
/// returns an error naming the failing address; callers have not started
/// serving or any background task yet, so dropping the returned listeners
/// leaves no partial service.
async fn bind_listeners(hosts: Vec<String>, port: u16) -> anyhow::Result<Vec<BoundListener>> {
    if hosts.is_empty() {
        anyhow::bail!("no listen addresses configured");
    }
    let mut bound = Vec::with_capacity(hosts.len());
    let mut port = port;
    for host in hosts {
        let requested = format_host_authority(&host, port);
        let listener = tokio::net::TcpListener::bind((host.as_str(), port))
            .await
            .with_context(|| format!("cannot bind {requested}"))?;
        // Port 0: the first listener chooses the ephemeral port every
        // following listener must share.
        if port == 0 {
            port = listener
                .local_addr()
                .with_context(|| format!("cannot inspect bound address {requested}"))?
                .port();
        }
        bound.push(BoundListener {
            listener,
            authority: format_host_authority(&host, port),
        });
    }
    Ok(bound)
}

/// Serve one shared router/state on every bound listener with a linked
/// lifecycle: one Ctrl-C starts graceful shutdown on all of them, and one
/// hard drain deadline bounds the aggregate.
async fn serve_listeners(
    listeners: Vec<BoundListener>,
    state: Arc<AppState>,
) -> anyhow::Result<()> {
    let app = router(state.clone());
    // Subscribe to the shared shutdown watch synchronously while building the
    // futures, so a Ctrl-C racing construction cannot be missed.
    let servers = listeners.into_iter().map(|BoundListener { listener, .. }| {
        let app = app.clone();
        let mut shutdown = state.shutdown.subscribe();
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown.changed().await;
            })
            .into_future()
    });
    let serve = futures_util::future::try_join_all(servers);
    tokio::pin!(serve);
    let shutdown = async {
        shutdown_signal().await;
        let _ = state.shutdown.send(());
    };
    tokio::pin!(shutdown);
    tokio::select! {
        // Any listener error aborts the aggregate (and drops every other
        // listener with it); graceful completion happens only after shutdown.
        result = &mut serve => {
            result?;
            Ok(())
        }
        _ = &mut shutdown => {
            match tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, &mut serve).await {
                Ok(result) => {
                    result?;
                    Ok(())
                }
                Err(_elapsed) => Ok(()), // 到期：强制退出
            }
        }
    }
}

/// Bind, authenticate, and serve until Ctrl-C. The factory is resolved once
/// here and reused by every session `build()`.
pub async fn run(factory: SessionFactory, host: &str, port: u16) -> anyhow::Result<()> {
    run_with_config(factory, Some(host), port).await
}

/// Configuration-aware server entry point used by the CLI.
pub async fn run_with_config(
    factory: SessionFactory,
    host: Option<&str>,
    port: u16,
) -> anyhow::Result<()> {
    // Resolve the server-scoped GitHub notifications cache before any config
    // hot reload: this switch is startup-only.
    let github_notifications = startup_github_notifications(&factory);
    // Resolve and bind the startup listen set BEFORE the config watcher, token
    // file, or any server-lifetime task exists: a bind failure has no partial
    // service and no background side effects. The resolved set is startup-only
    // (a hot-reloaded `[web] listen` edit still needs a restart).
    let hosts = listen_hosts(&factory, host)?;
    let listeners = bind_listeners(hosts, port).await?;
    // Config hot reload: a background task polls the config files and, on a
    // valid change, atomically swaps the factory's config so new sessions
    // and `/model` switches pick up edited `[models]`/`[providers]`/`[roles]`
    // without restarting the server.
    factory.spawn_config_watcher();
    let token = load_or_create_token()?;
    // Metadata storage is opened lazily by request handlers. Startup must be
    // storage-free: connecting SQLite/Greptime can run migrations/DDL.
    let state = Arc::new(AppState {
        factory,
        registry: Arc::new(SessionRegistry::default()),
        token,
        #[cfg(test)]
        meta_store: SessionStore::Jsonl,
        summaries: Arc::new(Mutex::new(HashMap::new())),
        summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
        github_notifications,
        #[cfg(feature = "sqlite")]
        list_read_store: tokio::sync::OnceCell::new(),
        shutdown: watch::channel(()).0,
    });
    let urls = listeners
        .iter()
        .map(|bound| format!("http://{}", bound.authority))
        .collect::<Vec<_>>()
        .join(", ");
    eprintln!(
        "e-agent: serving on {urls} (token: {}; also at {})",
        state.token,
        token_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<no state dir>".to_owned())
    );
    // GitHub 通知自动检测与 UI 共用同一个服务级缓存。Start exactly ONE set of
    // server-lifetime tasks after all listeners are bound; the owner guard
    // aborts them on every later exit or if this future is dropped.
    let _notification_tasks = spawn_notification_tasks(&state);
    // Ctrl-C 触发 graceful shutdown：所有 listener 同时停 accept，放行 in-flight
    // 请求收尾（持久化写入在 handler 响应前已同步落盘，drain 截断不影响数据安全）。
    // 方案 B：Ctrl-C 同时通知 SSE 流自关闭（见 AppState 的 shutdown watch），
    // 让 drain 毫秒级完成，2s 截止线退化为纯兜底。
    serve_listeners(listeners, state).await
}

/// Ctrl-C 后允许 drain 的硬上限：graceful shutdown 开始后，in-flight 请求
/// 至多再享有这么多时间收尾，到期进程强制退出。持久化在 handler 响应前已
/// 同步落盘，所以这只覆盖一个卡住的 handler / 挂着的 SSE 流，不涉及数据
/// 持久性。
const SHUTDOWN_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

async fn shutdown_signal() {
    // Ctrl-C only.
    let _ = tokio::signal::ctrl_c().await;
}

/// One cached session summary: the two-line Chinese reply generated at the
/// end of the most recent turn with real activity, plus the time it was
/// generated. Written by the per-session turn-end listener, read by the
/// desktop pet and the sidebar. Entries are never evicted: a live session has
/// at most one, and a stale-but-bounded cache is fine for a click-time display.
#[derive(Clone)]
pub struct SummaryEntry {
    /// Sidebar line: one complete short phrase (≤[`SUMMARY_SHORT_MAX_CHARS`]).
    pub short: String,
    /// Desktop-pet summary (≤[`SUMMARY_TEXT_MAX_CHARS`]).
    pub text: String,
    pub at: std::time::SystemTime,
}

/// Per-session "summary generation in flight" set: the desktop pet's
/// on-demand path triggers one background generation when the cache is
/// cold; this set prevents a click storm from piling up duplicate
/// generation calls.
pub struct SummaryPending(pub std::sync::Mutex<std::collections::HashSet<String>>);

/// Everything the handlers need: the shared factory, the live-session
/// registry, the startup token, and the per-session summary cache.
pub struct AppState {
    pub factory: SessionFactory,
    pub registry: Arc<SessionRegistry>,
    pub token: String,
    /// Test-only compatibility field for direct router unit fixtures. Production
    /// handlers always obtain the configured backend through `meta_store()` (and
    /// the list request's read phases through `list_store()`).
    #[cfg(test)]
    pub meta_store: SessionStore,
    /// session_id -> (总结文本, 生成时间戳): written at the end of every
    /// turn with real activity, read by the desktop pet via
    /// `GET /api/sessions/{id}/summary`. Read-mostly, so a plain
    /// `Mutex<HashMap>` suffices.
    pub summaries: Arc<Mutex<HashMap<String, SummaryEntry>>>,
    /// session_id -> in-flight on-demand generation (desktop pet click on a
    /// cold cache): prevents duplicate generation calls.
    pub summary_pending: Arc<SummaryPending>,
    /// Server-scoped GitHub notifications cache shared by the automatic
    /// watcher and `GET`/`POST /api/github/notifications`. On by default;
    /// disabled by global `[github] notifications = false` or startup
    /// `E_AGENT_GITHUB_NOTIFICATIONS=0`, and disabled instances never spawn
    /// `gh`. Concurrent reads coalesce onto one account-level incremental `gh`
    /// window walk since startup and keep the last result across failures;
    /// only an explicit `PUT /api/github/notifications` writes GitHub.
    pub(crate) github_notifications: Arc<github_notifications::GithubNotifications>,
    /// The store `GET /api/sessions` reads through, opened on the first list
    /// poll and reused for the rest of the server's life. SQLite's `connect`
    /// is not a cheap handle — it runs the DDL/migrations and folds every
    /// stored link URL of the WHOLE database (no workspace predicate) onto its
    /// canonical form — so the 2 s sidebar poll must not pay it for each of its
    /// three read phases (historical list, subagent labels, links). ONLY the
    /// list request's read phase uses this; every other handler keeps
    /// [`meta_store`]'s per-request connect.
    #[cfg(feature = "sqlite")]
    pub list_read_store: tokio::sync::OnceCell<SessionStore>,
    /// 服务器 shutdown 信号（方案 B）：Ctrl-C 时 `send(())`，SSE 流
    /// (`forward_events`) 收到后立即自关闭，连接随之关闭，graceful drain
    /// 毫秒级完成——`SHUTDOWN_DRAIN_TIMEOUT` 硬截止线因此只是兜底。
    /// 每个 SSE 连接通过 `subscribe()` 取自己的接收端。
    pub shutdown: watch::Sender<()>,
}

/// The store the configured backend is reached through, opened fresh for every
/// call that asks for it. Callers that must not pay that open per read (the
/// session LIST's read phases) go through [`list_store`] instead.
async fn meta_store(state: &AppState) -> anyhow::Result<SessionStore> {
    match state.factory.backend() {
        crate::config::SessionBackend::Jsonl => Ok(SessionStore::Jsonl),
        _ => SessionStore::connect_meta(state.factory.backend(), state.factory.root()).await,
    }
}

/// The store a session LIST request reads through: the server's ONE lazily
/// opened, workspace-bound store for backends whose `connect` is expensive.
///
/// SQLite's `connect` runs the DDL/migrations and folds every stored link URL
/// of the WHOLE database (no workspace predicate) onto its canonical form, so
/// a 2 s sidebar poll that connected per read phase (historical list, subagent
/// labels, links) put a whole-database `session_refs` scan on the hot path.
/// The list request opens it once and reuses it.
///
/// JSONL is a stateless marker and Greptime keeps its per-request ephemeral
/// client (a shared one reintroduces the head-of-line queue `list_sessions`
/// deliberately avoids), so both answer exactly what `meta_store` answers.
async fn list_store(state: &AppState) -> anyhow::Result<SessionStore> {
    match state.factory.backend() {
        crate::config::SessionBackend::Jsonl => Ok(SessionStore::Jsonl),
        #[cfg(feature = "sqlite")]
        crate::config::SessionBackend::Sqlite { .. } => Ok(state
            .list_read_store
            .get_or_try_init(|| async {
                SessionStore::connect_meta(state.factory.backend(), state.factory.root()).await
            })
            .await?
            .clone()),
        _ => meta_store(state).await,
    }
}

fn router(state: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route("/api/sessions/{id}/events", get(session_events))
        .route("/api/sessions/{id}/history", get(session_history))
        .route("/api/sessions/{id}/summary", get(session_summary))
        .route("/api/sessions/{id}/usage", get(session_usage))
        .route(
            "/api/sessions/{id}/prompt",
            post(session_prompt).layer(DefaultBodyLimit::max(PROMPT_BODY_LIMIT)),
        )
        .route("/api/sessions/{id}/btw", post(session_btw))
        .route("/api/sessions/{id}/fork-candidates", get(fork_candidates))
        .route("/api/sessions/{id}/fork", post(session_fork))
        .route("/api/sessions/{id}/cancel", post(session_cancel))
        .route("/api/sessions/{id}/compact", post(session_compact))
        .route("/api/models", get(list_models))
        .route("/api/providers", get(list_providers))
        .route("/api/providers/{name}/models", get(list_provider_models))
        .route("/api/provider-quotas", get(provider_quotas))
        .route("/api/pet/config", get(pet_config))
        .route("/api/pet/sprite", get(serve_pet_sprite))
        .route("/api/sessions/{id}/model", post(session_model))
        .route("/api/sessions/{id}/undo", post(session_undo))
        .route(
            "/api/sessions/{id}/goal",
            get(session_goal_get).post(session_goal_post),
        )
        .route("/api/sessions/{id}/title", put(session_title))
        .route(
            "/api/sessions/{id}/refs",
            get(session_links)
                .post(add_session_link)
                .delete(remove_session_link),
        )
        .route("/api/sessions/{id}/refs/status", get(session_link_statuses))
        .route("/api/sessions/{id}/refs/watch", post(wake_session_refs))
        .route("/api/refs/search", get(refs_search))
        .route(
            "/api/github/notifications",
            get(github_notifications_query)
                .post(github_notifications_query)
                .put(github_notifications_mark_read),
        )
        .route("/api/sessions/{id}/pin", put(session_pin))
        .route("/api/sessions/{id}/archive", put(session_archive))
        .route("/api/tasks", get(list_tasks))
        .route("/api/tasks/finished", get(finished_tasks))
        .route("/api/sessions/{id}/tasks/{task_id}", delete(cancel_task))
        .route(
            "/api/sessions/{id}/tasks/{task_id}/output",
            get(task_output),
        )
        .route("/api/images/{hash}", get(serve_image))
        .route_layer(from_fn_with_state(state.clone(), require_auth))
        .layer(from_fn(cache_control_middleware));
    let public_usage = Router::new()
        .route(
            "/api/usage/dashboard",
            get(usage_dashboard).head(usage_dashboard_head),
        )
        .layer(from_fn(cache_control_middleware));
    Router::new()
        .route("/", get(index))
        .merge(public_usage)
        .route("/fonts/{name}", get(serve_font))
        .merge(api)
        .with_state(state)
        .layer(from_fn(cors_middleware))
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// CORS
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// CORS middleware: lets the browser UI served by one server reach the API
/// of another server (multi-workspace mode). `*` origin is acceptable here
/// because the API token is never auto-attached cross-origin by the browser
/// (fetch defaults to same-origin credentials) — only a client that
/// presents the Bearer token can read a response, and that gate is
/// untouched. Preflight (`OPTIONS`) is answered with the headers the
/// frontend needs (`Authorization` / `Content-Type`); all other requests
/// pass through and get `Access-Control-Allow-Origin` on their response so
/// the browser surfaces real status codes (401 etc.) instead of a generic
/// CORS failure.
async fn cors_middleware(request: Request<Body>, next: Next) -> Response {
    if request.method() == Method::OPTIONS {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NO_CONTENT;
        let headers = response.headers_mut();
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            header::HeaderValue::from_static("*"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            header::HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            header::HeaderValue::from_static("Authorization, Content-Type"),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            header::HeaderValue::from_static("86400"),
        );
        return response;
    }
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        header::HeaderValue::from_static("*"),
    );
    response
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Cache control
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// Cache-control middleware for every dynamic `/api/*` response. `no-store`
/// forbids the browser from serving a stale API response out of its HTTP
/// cache — the exact class of bug that mislabeled pinned sessions across
/// workspaces (a browser-held response from an old instance / old connection
/// kept being re-read after the instance died). The static UI already sends
/// its own `no-store`; this only touches the API sub-router. Preflight
/// (`OPTIONS`) is answered by `cors_middleware` before reaching here and
/// carries no data, so it needs no cache header.
async fn cache_control_middleware(request: Request<Body>, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Token
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// `$XDG_STATE_HOME/e-agent` or `~/.local/state/e-agent`, mirroring the
/// XDG resolution used by `config::config_dir()` for the config tree.
pub fn state_dir_inner(
    xdg: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg
        && !xdg.is_empty()
    {
        Some(PathBuf::from(xdg).join("e-agent"))
    } else {
        home.map(|home| PathBuf::from(home).join(".local/state/e-agent"))
    }
}

fn state_dir() -> Option<PathBuf> {
    state_dir_inner(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        crate::home_dir().as_deref().map(std::path::Path::as_os_str),
    )
}

fn token_path() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join("server.token"))
}

/// Load the server token, generating and persisting one only when absent.
/// The token is reused across restarts so clients (browser localStorage)
/// keep working; it is written with mode 0600 on Unix.
pub fn load_or_create_token() -> anyhow::Result<String> {
    let path = token_path()
        .ok_or_else(|| anyhow!("cannot resolve server token path: no XDG_STATE_HOME or HOME"))?;
    load_or_create_token_at(path)
}

fn load_or_create_token_at(path: PathBuf) -> anyhow::Result<String> {
    let dir = path.parent().expect("token path always has a parent");
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    // Reuse an existing token across restarts; generate only when absent
    // or empty (a previous server's clients stay valid).
    if let Ok(contents) = std::fs::read_to_string(&path) {
        let token = contents.trim();
        if !token.is_empty() {
            return Ok(token.to_string());
        }
    }
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
    let token = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .with_context(|| format!("create {}", path.display()))?;
    std::io::Write::write_all(&mut file, token.as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    Ok(token)
}

/// Accepts `Authorization: Bearer <token>` or `?token=<token>` (the query
/// fallback exists for EventSource-style clients that cannot set headers).
fn authorized(token: &str, request: &axum::extract::Request) -> bool {
    if let Some(value) = request.headers().get(header::AUTHORIZATION)
        && let Ok(value) = value.to_str()
        && let Some(bearer) = value.strip_prefix("Bearer ")
        && bearer == token
    {
        return true;
    }
    if let Some(query) = request.uri().query() {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if key == "token" && value == token {
                return true;
            }
        }
    }
    false
}

async fn require_auth(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if authorized(&state.token, &request) {
        next.run(request).await
    } else {
        (StatusCode::UNAUTHORIZED, "missing or invalid bearer token").into_response()
    }
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Session registry
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// How the session's current model was selected. `Profile` names a
/// configured `[models]` / `[roles]` profile; `Temporary` is a provider/model
/// pair bound to this one session by `POST /api/sessions/{id}/model` without
/// writing config.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
    #[default]
    Profile,
    Temporary,
}

/// One live web session: the runner handle + task and everything the frontend
/// needs to render metadata. The registry key (the session id) is the source
/// of truth for the id; it is not duplicated here.
pub struct LiveSession {
    pub handle: SessionHandle,
    pub local_permit: Option<crate::session_factory::LocalSessionPermit>,
    /// `runner.start(None)` task; dropped (aborting the runner) when the
    /// process exits.
    pub task: SessionTask,
    pub store: SessionStore,
    pub background: BackgroundTasks,
    /// Live subagent session registry (background delegates).
    pub sessions: Sessions,
    /// Startup display model installed at build time. Runtime switches are
    /// NOT mirrored here: the runner's `handle.admitted_model()` is the one
    /// source of truth shared by the session list and the POST handlers.
    model_name: String,
    pub role_name: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl LiveSession {
    /// Startup display name only (the build-time model), used as the list
    /// fallback until a runtime switch is admitted by the runner.
    pub fn model_name(&self) -> String {
        self.model_name.clone()
    }
}

/// Active-session registry, keyed by session id. Observers are not tracked
/// here: the runner's broadcast channel already gives every SSE subscriber
/// an atomic `attach()` (snapshot + live + status with no gap), so a shared
/// fanout list would duplicate that mechanism ("one adapter, no seam").
#[derive(Default)]
struct RegistryInner {
    live: HashMap<String, Arc<LiveSession>>,
}

#[derive(Default)]
pub struct SessionRegistry {
    inner: Mutex<RegistryInner>,
}

impl SessionRegistry {
    pub fn insert(&self, id: String, session: Arc<LiveSession>) {
        self.inner.lock().unwrap().live.insert(id, session);
    }

    pub fn get(&self, id: &str) -> Option<Arc<LiveSession>> {
        self.inner.lock().unwrap().live.get(id).cloned()
    }

    pub fn remove(&self, id: &str) -> Option<Arc<LiveSession>> {
        self.inner.lock().unwrap().live.remove(id)
    }

    /// Snapshot of live `(id, session)` pairs.
    pub fn list(&self) -> Vec<(String, Arc<LiveSession>)> {
        self.inner
            .lock()
            .unwrap()
            .live
            .iter()
            .map(|(id, session)| (id.clone(), session.clone()))
            .collect()
    }
}

/// A session the web can address by id: either a live registry session or a
/// live subagent session (delegate/btw) registered in some parent's
/// [`Sessions`] registry. Subagents are keyed by background-task id there,
/// not by session id, so they never land in the main registry — `live()`
/// resolves both so every session endpoint (history/SSE/prompt/cancel/
/// compact) works on a subagent exactly as it does on a main session.
///
/// Design choice (vs. wrapping a `SessionEntry` into an `Arc<LiveSession>`):
/// the web-facing surface of a subagent is just its handle + session-bound
/// store + display fields; `LiveSession` additionally carries a runner task,
/// a `BackgroundTasks` registry and a `Sessions` registry that a subagent
/// does not own, so padding it would be dead weight and would invite
/// pretending a subagent has a background-task registry it does not have
/// (task cancellation stays addressed to the *parent* session).
pub enum SessionRef {
    /// A session in the main `SessionRegistry` (key = session id).
    Live(Arc<LiveSession>),
    /// A subagent registered in a parent's `Sessions` registry
    /// (key = background-task id, `entry.session_id` is the address).
    Subagent {
        entry: Arc<crate::delegate::SessionEntry>,
    },
}

impl SessionRef {
    /// The runner handle both variants carry. Prompt/cancel/compact/SSE
    /// attach all go through it; history additionally needs the
    /// session-bound store (`LiveSession.store` / `SessionEntry.store`).
    fn handle(&self) -> SessionHandle {
        match self {
            SessionRef::Live(session) => session.handle.clone(),
            SessionRef::Subagent { entry, .. } => entry.handle.clone(),
        }
    }
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Wire DTOs
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// Frontend status string: CamelCase, exactly the values the UI compares
/// against (`statusLabel` / `statusChipClass` / `applyStatus` compare
/// `=== "Busy"` etc.). Finished details are intentionally omitted: the
/// frontend renders the Finished chip from the bare string and never reads
/// the result payload.
fn status_string(status: &SessionStatus) -> &'static str {
    match status {
        SessionStatus::Idle => "Idle",
        SessionStatus::Busy => "Busy",
        SessionStatus::WaitingInput(_) => "WaitingInput",
        SessionStatus::Compacting => "Compacting",
        SessionStatus::Finished(_) => "Finished",
    }
}

/// Wire payload of `event: status` SSE frames. The frontend does
/// `applyStatus(JSON.parse(data).status)`, so the frame must be an object
/// with a `status` key carrying the CamelCase string (not a bare string).
///
/// `pending_questions` mirrors the session's process-local asynchronous
/// questions (`request_user_input` with `async: true`) in `call_id` order, so
/// a client can answer them through `POST /api/sessions/{id}/prompt` with the
/// corresponding `call_id`. The `WaitingInput` fields keep their existing
/// shape (that is the blocking request, not an asynchronous one).
fn status_json(
    status: &SessionStatus,
    pending_questions: &[UserInputRequest],
) -> serde_json::Value {
    let mut frame = match status {
        SessionStatus::WaitingInput(UserInputRequest { call_id, questions }) => {
            serde_json::json!({"status": "WaitingInput", "call_id": call_id, "questions": questions})
        }
        _ => serde_json::json!({ "status": status_string(status) }),
    };
    frame["pending_questions"] = serde_json::json!(pending_questions);
    frame
}

/// Session metadata for `GET /api/sessions` and `POST /api/sessions`.
#[derive(Clone, Serialize, serde::Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub model: String,
    /// How `model` was selected: `"profile"` (configured `[models]` /
    /// `[roles]`) or `"temporary"` (a provider/model bound by
    /// `POST /api/sessions/{id}/model` without writing config). Historical
    /// rows default to `"profile"`: their persisted name is the creation
    /// profile, and a temporary binding is deliberately not persisted.
    #[serde(default)]
    pub model_kind: ModelKind,
    pub role: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Last activity time (session start / last tool call / last message);
    /// the session list sorts by this descending within the pinned group so
    /// the most recently active session renders first (pinned sessions sort
    /// ahead of unpinned ones).
    pub last_active_at: chrono::DateTime<chrono::Utc>,
    /// CamelCase frontend status string (`"Idle" | "Busy" | "Compacting" |
    /// "Finished"`); the UI's `statusLabel`/`statusChipClass`/`applyStatus`
    /// compare against these exact values.
    pub status: String,
    /// Number of persisted `SessionEntry` values (the list renders "N 条").
    pub entry_count: usize,
    /// True while a turn is in flight (Busy or Compacting); the list renders
    /// the busy dot from this.
    pub busy: bool,
    /// True while the session is live: either in the main registry, or —
    /// for subagents — registered in a live parent's `Sessions` registry
    /// (real handles; `list_sessions` backfills those). Historical sessions
    /// from the metadata table are `false` and rendered grey by the
    /// frontend; clicking one resumes it (`POST /api/sessions {id}`). The
    /// running_tasks label lookup never sets this — the label is task
    /// metadata, not runtime liveness.
    pub active: bool,
    /// Parent subagent link (sessions spawned by the `delegate` tool); the
    /// frontend shows it as provenance when present.
    pub parent_session_id: Option<String>,
    /// User-assigned session name (manual, never auto-generated). `None` =
    /// unnamed — the frontend shows the session id. Registry sessions are
    /// built from the metadata table via [`merge_session_metas`] (the
    /// registry DTO itself carries no title), so live renames show up on
    /// the next list.
    pub title: Option<String>,
    /// User pin flag: `Some(true)` = pinned (sorted first in the list),
    /// `Some(false)` / `None` = unpinned. Registry sessions are built from
    /// the metadata table via [`merge_session_metas`] (the registry DTO
    /// itself carries no pin), so live pins show up on the next list.
    pub pinned: Option<bool>,
    /// User archive flag: `Some(true)` = archived (hidden from the default
    /// session list, folded into the sidebar's collapsed "归档" group),
    /// `Some(false)` / `None` = unarchived. Registry sessions are built
    /// from the metadata table via [`merge_session_metas`] (the registry
    /// DTO itself carries no archive flag), so live archives show up on
    /// the next list.
    pub archived: Option<bool>,
    /// Task-panel label of the delegate task that spawned this subagent
    /// (`running_tasks.label`, newest surviving row — the sessions metadata
    /// table does not store it). `None` = no live delegate task carries
    /// this session; the frontend falls back to the session id. Filled by
    /// `list_sessions` after the merge; `None` everywhere else.
    pub label: Option<String>,
    /// This session's PR/issue links, in stored order, for the sidebar's
    /// one-line refs row. Filled by `list_sessions` from ONE workspace-wide
    /// batched read; every other endpoint (and every JSONL backend) answers
    /// `[]`.
    #[serde(default)]
    pub refs: Vec<SessionRefRow>,
    /// Live-only indicator that this session has unanswered async questions.
    /// Only main-registry handles ever set it: delegated/forked/btw runners
    /// install no answering frontend and fail `request_user_input` back to
    /// their model, so a parent's `Sessions` registry contributes no pending
    /// flag. The sidebar's per-workspace authority is the snapshot's
    /// `pending_question_ids`; this bool stays the row-level fallback for an
    /// older server and the full list.
    #[serde(default)]
    pub pending_question: bool,
}

/// One stored PR/issue link as `GET /api/sessions` shows it: enough for the
/// sidebar to print `#21 #20` without a per-session request.
///
/// `short` is the compact form the sidebar prints (the object number for a
/// GitHub pull request or issue, the full label for any other link — a bare
/// number there would name nothing). `state` is the chip's state token and
/// comes ONLY from the in-memory status cache: the list endpoint never asks
/// `gh`, or a 2 s sidebar poll would become a GitHub fan-out. It is the LAST
/// KNOWN observation, not a fresh one — a link checked minutes ago keeps the
/// colour it was last seen to have — and `state_age_secs` is how old that
/// observation was when the answer was built — the frontend converts it to a
/// local instant and keeps counting (see `sessions.js` sidebarRefAge), because
/// a relative number that only arrives with the next poll would freeze on
/// screen. A link with no observation on hand has no `state` at all; the
/// sidebar still draws a dot (the muted `unknown` ring) so numbers never run
/// together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct SessionRefRow {
    pub url: String,
    pub label: String,
    pub short: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// The same observation's blocker axis: a merge conflict, a failing check,
    /// or a review asking for changes. `state` says what the link is, this
    /// says what stands in the way — the sidebar draws the combination (grey
    /// draft + a ring, blue open + a ring), never one instead of the other.
    /// Absent from the JSON when false, so a row with nothing in the way keeps
    /// the exact shape every backend already answered. A link whose WATCH
    /// STOPPED carries `false`: nobody is refreshing that observation, so its
    /// ring would claim a blocker this row can no longer vouch for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
    /// The blocker WORDS of the very same observation (`合并冲突` / `检查失败` /
    /// `评审要求修改`), for the row's tooltip. They come from this row's own
    /// `last_known` entry — never from another surface's cached line — so the
    /// tooltip cannot explain the ring with a reason that belongs to a
    /// different observation. Empty (and absent) when nothing is blocked, and
    /// for a stopped watch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blockers: Vec<String>,
    /// Seconds since `state` was observed, measured when THIS response was
    /// built. It is not a string to display as-is: the frontend turns it into
    /// a local observation instant and recomputes the age while rendering, so
    /// a relative value that only arrives with every other poll cannot freeze
    /// on screen. Never `None` while `state` is `Some`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_age_secs: Option<u64>,
}

/// The list-visible model identity for one handle. The runner's
/// `admitted_model()` (updated in the same lock as a successful
/// `try_switch_model`) is the single source of truth; without a runtime
/// switch the build-time name is shown as a configured profile. POST handlers
/// never mirror a switch into server state, so a rejected enqueue cannot make
/// the list claim a model the runner never admitted.
fn list_model_state(handle: &SessionHandle, startup_model: String) -> (String, ModelKind) {
    match handle.admitted_model() {
        Some((name, temporary)) => (
            name,
            if temporary {
                ModelKind::Temporary
            } else {
                ModelKind::Profile
            },
        ),
        None => (startup_model, ModelKind::Profile),
    }
}

async fn session_meta(id: &str, session: &LiveSession, root: &std::path::Path) -> SessionMeta {
    // Entry count WITHOUT loading/parsing the whole transcript: JSONL
    // line-counts the file on a blocking thread (a full `load` per live
    // session per poll is the sync parse that blocked the executor);
    // Greptime/SQLite read the store's in-memory next_seq (no DB query).
    let entry_count = session
        .store
        .count_entries(root, id)
        .await
        .map(|count| count.max(0) as usize)
        .unwrap_or(0);
    let (status, pending_question) = session.handle.status_with_pending_question();
    // The runner's admitted switch is ONE snapshot; the startup name is the
    // no-switch fallback. `model` and `model_kind` therefore always describe
    // the same admitted switch.
    let (model, model_kind) = list_model_state(&session.handle, session.model_name());
    SessionMeta {
        id: id.to_owned(),
        model,
        model_kind,
        role: session.role_name.clone(),
        created_at: session.created_at,
        // Registry sessions are live right now, so "last active" is the
        // present moment; the list sort puts them at the top.
        last_active_at: chrono::Utc::now(),
        status: status_string(&status).to_owned(),
        entry_count,
        busy: matches!(status, SessionStatus::Busy | SessionStatus::Compacting),
        active: true,
        parent_session_id: None,
        // The registry DTO has no title; the merge fills it from the
        // session's metadata-table snapshot (a built session always has
        // one — `build` → `create_meta`).
        title: None,
        // The registry DTO has no pin; the merge fills it from the
        // session's metadata-table snapshot like the title.
        pinned: None,
        // The registry DTO has no archive flag; the merge fills it from
        // the session's metadata-table snapshot like the pin.
        archived: None,
        // The label lives in running_tasks; `list_sessions` fills it for
        // subagent items after the merge.
        label: None,
        // Links live in the `session_refs` row table; `list_sessions` fills
        // this from one batched read after the merge.
        refs: Vec::new(),
        pending_question,
    }
}

fn error(status: StatusCode, message: impl Into<String>) -> (StatusCode, String) {
    (status, message.into())
}

/// One running background task, flattened for the wire. Task ids are only
/// unique per session (`BackgroundTasks` ids increment per registry), so
/// every entry carries its `session_id` and clients address a task as
/// `/api/sessions/{session_id}/tasks/{id}`.
#[derive(Serialize)]
pub struct TaskMeta {
    pub session_id: String,
    pub id: u64,
    pub label: String,
    pub full_command: Option<String>,
    pub role: Option<String>,
    /// `"bash"` for background shell commands, `"delegate"` for subagents.
    pub kind: String,
    /// Lossy UTF-8 of the captured output tail, truncated to
    /// `TASK_OUTPUT_LIMIT` characters so a batch of running tasks cannot
    /// produce an unbounded payload.
    pub output: String,
    /// `display_meta.background` (delegate tasks); `false` otherwise.
    pub background: bool,
    /// `display_meta.workspace` (delegate tasks); `None` otherwise.
    pub workspace: Option<String>,
    /// The delegate subagent's session id (delegate tasks); `None` otherwise.
    /// Lets the web task panel jump straight to the subagent's transcript
    /// without label matching (labels vanish once the `running_tasks` row is
    /// cleared at task completion).
    pub subagent_session_id: Option<String>,
    /// The resumed subagent session id (delegate tasks); `None` otherwise.
    pub resume: Option<String>,
    /// The session that started this task; `None`/unknown falls back to
    /// `session_id` (the registry owner). For a subagent's bash task this
    /// is the subagent's own session id — the task panel shows the true
    /// initiator instead of the parent session.
    pub owner_session: Option<String>,
}

/// Map one [`BackgroundTaskInfo`] snapshot to its wire DTO. Pure function so
/// the field mapping (lossy UTF-8, truncation, display-meta flattening) is
/// unit-testable without a live task.
fn task_meta(session_id: &str, info: BackgroundTaskInfo) -> TaskMeta {
    let output = crate::session_store::task_output_preview(&String::from_utf8_lossy(&info.output));
    TaskMeta {
        session_id: session_id.to_owned(),
        id: info.id,
        label: info.label,
        full_command: info.full_command,
        role: info.role,
        kind: info.kind,
        output,
        background: info
            .display_meta
            .as_ref()
            .map(|meta| meta.background)
            .unwrap_or(false),
        subagent_session_id: info
            .display_meta
            .as_ref()
            .and_then(|meta| meta.subagent_session_id.clone()),
        resume: info
            .display_meta
            .as_ref()
            .and_then(|meta| meta.resume.clone()),
        workspace: info.display_meta.and_then(|meta| meta.workspace),
        // 发起者：live registry 记了 owner_session（subagent 的 bash）就透出，
        // None（主会话任务 / 未知）回退 session_id——前端用 owner_session 显示
        // 发起者 title，主会话任务与旧行为一致（session_id 查 title）。
        owner_session: info.owner_session.or_else(|| Some(session_id.to_owned())),
    }
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Handlers
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// Merge active registry sessions with historical metadata-table sessions
/// into one list. Registry entries win for ids present in both (they carry
/// live status); historical entries are marked `active: false` and
/// resumable. Pure function so the merge is unit-testable without a
/// backend.
fn merge_session_metas(
    active: Vec<SessionMeta>,
    historical: Vec<crate::session_store::SessionMeta>,
) -> Vec<SessionMeta> {
    let mut by_id: std::collections::HashMap<String, SessionMeta> =
        std::collections::HashMap::with_capacity(active.len() + historical.len());
    for mut meta in active {
        meta.active = true;
        by_id.insert(meta.id.clone(), meta);
    }
    for meta in historical {
        let id = meta.session_id.clone();
        match by_id.entry(id) {
            // A live session wins the list entry, but its title lives in
            // the metadata table (the registry DTO has no title), so
            // backfill it from the historical snapshot.
            std::collections::hash_map::Entry::Occupied(mut occupied) => {
                if occupied.get().title.is_none() {
                    occupied.get_mut().title = meta.title.clone();
                }
                // Same for the pin flag: the registry DTO has no pin, so
                // a live session's pinned state comes from its
                // metadata-table snapshot.
                if occupied.get().pinned.is_none() {
                    occupied.get_mut().pinned = meta.pinned;
                }
                // Same for the archive flag: the registry DTO has none, so
                // a live session's archived state comes from its
                // metadata-table snapshot.
                if occupied.get().archived.is_none() {
                    occupied.get_mut().archived = meta.archived;
                }
                // Same for the parent link: a resumed subagent's live entry
                // must stay recognizable as a subagent so `list_sessions`
                // can fill its label from `running_tasks`.
                if occupied.get().parent_session_id.is_none() {
                    occupied.get_mut().parent_session_id = meta.parent_session_id.clone();
                }
            }
            std::collections::hash_map::Entry::Vacant(vacant) => {
                vacant.insert(SessionMeta {
                    id: meta.session_id,
                    model: meta.model.unwrap_or_default(),
                    // Persisted metadata stores a profile name only; a
                    // temporary binding is never persisted, so a historical
                    // row's kind is always the creation profile.
                    model_kind: ModelKind::Profile,
                    role: meta.role,
                    created_at: chrono::DateTime::from_naive_utc_and_offset(
                        meta.created_at,
                        chrono::Utc,
                    ),
                    last_active_at: chrono::DateTime::from_naive_utc_and_offset(
                        meta.last_active_at,
                        chrono::Utc,
                    ),
                    // Historical sessions are not running; "Idle" renders as the
                    // resumable chip and matches what a fresh resume shows.
                    status: "Idle".to_owned(),
                    entry_count: meta.entry_count.max(0) as usize,
                    busy: false,
                    active: false,
                    parent_session_id: meta.parent_session_id,
                    title: meta.title,
                    pinned: meta.pinned,
                    archived: meta.archived,
                    // Label lives in running_tasks; `list_sessions` fills it.
                    label: None,
                    // Links are filled by `list_sessions` from the batched read.
                    refs: Vec::new(),
                    pending_question: false,
                });
            }
        }
    }
    let mut metas: Vec<SessionMeta> = by_id.into_values().collect();
    // Backend sort (the frontend renders the array order as-is): pinned
    // sessions first (`pinned = Some(true)`), then unarchived sessions
    // before archived ones (`archived = Some(true)` sorts last), then
    // newest activity first within each group. Note the two flag
    // comparators run in OPPOSITE directions: pinned sorts descending
    // (true first), archived sorts ascending (true LAST — unarchived
    // sessions must stay in the default list).
    metas.sort_by(|a, b| {
        b.pinned
            .unwrap_or(false)
            .cmp(&a.pinned.unwrap_or(false))
            .then_with(|| {
                a.archived
                    .unwrap_or(false)
                    .cmp(&b.archived.unwrap_or(false))
            })
            .then_with(|| b.last_active_at.cmp(&a.last_active_at))
    });
    metas
}

/// Apply one subagent's running_tasks label lookup to its list entry.
/// Display-only: the label is task-panel metadata (`running_tasks.label`),
/// not runtime liveness — it has an async write/cleanup window, so a
/// surviving label alone never marks the entry live. `active`/`busy`/
/// `status` come exclusively from the main registry (`session_meta`) or
/// a live parent's `Sessions` registry (real handles), never from here.
/// Pure so the label rule is unit-testable without a Greptime backend.
fn apply_subagent_label(meta: &mut SessionMeta, label: Option<String>) {
    meta.label = label;
}

/// Threshold for logging slow `GET /api/sessions` requests: total handler
/// time at or above this (or any degraded error path) emits one
/// structured warning with per-phase durations and counts. Conservative so
/// normal requests stay silent. Never logs session ids/titles/paths.
const LIST_SESSIONS_SLOW_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(1);

/// Per-phase timings of one `list_sessions` call, in milliseconds.
#[derive(Default, Clone, Copy)]
struct ListSessionsTiming {
    live_ms: u128,
    list_meta_ms: u128,
    labels_ms: u128,
    child_scan_ms: u128,
    refs_ms: u128,
    merge_ms: u128,
    connect_ms: u128,
    total_ms: u128,
    response_bytes: u128,
    serialization_ms: u128,
    returned_rows: usize,
    returned_live_rows: usize,
    returned_historical_root_rows: usize,
    returned_historical_child_rows: usize,
    list_meta_diagnostics: Option<ListMetaDiagnostics>,
}

/// How long one historical metadata listing may be reused. The sidebar polls
/// every 2 s; every metadata write made by THIS process bumps
/// [`crate::session_store::meta_epoch`] and is visible on the very next poll,
/// so the TTL only bounds cross-process staleness (and the steady-state cost
/// of a write-free workspace).
const LIST_META_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// Upper bound on cached listings. A client cycling through workspaces (or
/// between the filtered and unfiltered sidebar shapes) must not grow this
/// per-process cache without bound; eight entries is far more than one
/// browser polls. The oldest insertion is evicted first.
const LIST_META_CACHE_CAP: usize = 8;

const LIST_META_CACHE_HIT: &str = "hit";
const LIST_META_CACHE_MISS: &str = "miss";

/// Identity of one cached historical listing: the backend/workspace it was
/// read from, whether the sidebar filter was pushed into the query, and —
/// when it was — a hash of the SORTED live-id set. The filter's answer
/// depends on the ids' content, so neither their count nor their pointer
/// identity may key this cache.
#[derive(Clone, Debug, PartialEq)]
struct ListMetaCacheKey {
    backend: SessionBackend,
    root: PathBuf,
    sidebar_filtered: bool,
    live_ids_hash: u64,
}

struct CachedListMeta {
    key: ListMetaCacheKey,
    stored_at: std::time::Instant,
    /// When the request that produced this entry STARTED its backend read. A
    /// slower older read must not replace a newer entry with the same key.
    fetch_start: std::time::Instant,
    /// [`crate::session_store::meta_epoch`] read BEFORE the backend fetch; a
    /// newer epoch means this process wrote metadata after that read, so the
    /// entry may predate the write and must not be served.
    epoch: u64,
    rows: Vec<crate::session_store::SessionMeta>,
    diagnostics: ListMetaDiagnostics,
}

/// Short-TTL cache of the historical metadata list
/// (`list_meta_with_diagnostics`). It caches ONLY the backend listing, never
/// the merged response: live registry rows (status/busy/last_active) change
/// on every poll and are merged fresh.
#[derive(Default)]
struct ListMetaCache {
    entries: Mutex<Vec<CachedListMeta>>,
}

impl ListMetaCache {
    fn get(
        &self,
        key: &ListMetaCacheKey,
        now: std::time::Instant,
        epoch: u64,
    ) -> Option<(Vec<crate::session_store::SessionMeta>, ListMetaDiagnostics)> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let index = entries.iter().position(|entry| entry.key == *key)?;
        let entry = &entries[index];
        if entry.epoch != epoch
            || now.saturating_duration_since(entry.stored_at) >= LIST_META_CACHE_TTL
        {
            // Stale by time or by a write that happened after the read: it
            // can never become fresh again, so drop it instead of keeping it
            // for the life of the process.
            entries.remove(index);
            return None;
        }
        // LRU: a hit makes this the most recently used entry, so cycling more
        // keys than the cap cannot evict the one being polled.
        let entry = entries.remove(index);
        let mut diagnostics = entry.diagnostics;
        diagnostics.cache = LIST_META_CACHE_HIT;
        // The cached answer did not spend this request's time in the backend;
        // replaying the miss's timings would mislead the slow-request log.
        diagnostics.facade_lock_wait_ms = 0;
        diagnostics.backend_operation_ms = 0;
        diagnostics.query_ms = 0;
        diagnostics.row_decode_ms = 0;
        diagnostics.connection_lock_wait_ms = 0;
        diagnostics.query_iteration_ms = 0;
        diagnostics.filesystem_parse_ms = 0;
        diagnostics.sidecars_seen = 0;
        diagnostics.sidecars_opened = 0;
        let rows = entry.rows.clone();
        entries.push(entry);
        Some((rows, diagnostics))
    }

    fn put(
        &self,
        key: ListMetaCacheKey,
        now: std::time::Instant,
        fetch_start: std::time::Instant,
        epoch: u64,
        rows: Vec<crate::session_store::SessionMeta>,
        diagnostics: ListMetaDiagnostics,
    ) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(index) = entries.iter().position(|entry| entry.key == key) {
            let existing = &entries[index];
            // Two concurrent misses: an entry from an older read (older epoch,
            // or same epoch and an earlier fetch start) must never replace the
            // newer one that already landed.
            if existing.epoch > epoch
                || (existing.epoch == epoch && existing.fetch_start > fetch_start)
            {
                return;
            }
            entries.remove(index);
        }
        if entries.len() >= LIST_META_CACHE_CAP {
            entries.remove(0);
        }
        entries.push(CachedListMeta {
            key,
            stored_at: now,
            fetch_start,
            epoch,
            rows,
            diagnostics,
        });
    }
}

fn list_meta_cache() -> &'static ListMetaCache {
    static CACHE: std::sync::OnceLock<ListMetaCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(ListMetaCache::default)
}

/// Content hash of the sidebar's live-id set: sorted, so `HashSet` iteration
/// order and pointer identity never leak into the cache key, and covering
/// every id, so two sets of the same size never collide.
fn live_ids_hash(live: &HashSet<String>) -> u64 {
    let mut ids: Vec<&str> = live.iter().map(String::as_str).collect();
    ids.sort_unstable();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for id in ids {
        id.hash(&mut hasher);
    }
    hasher.finish()
}

/// [`ListMetaCache`] lookup plus the backend read on a miss. `now` and
/// `epoch` are injected so tests can drive the TTL and invalidation without
/// sleeping or racing the process-wide writer counter; `fetch` is the
/// backend seam (tests count how often it runs). Errors are never cached: a
/// degraded/errored read is retried by the next request.
async fn list_meta_cached<F, Fut>(
    cache: &ListMetaCache,
    key: &ListMetaCacheKey,
    now: std::time::Instant,
    epoch: u64,
    fetch: F,
) -> anyhow::Result<(Vec<crate::session_store::SessionMeta>, ListMetaDiagnostics)>
where
    F: FnOnce() -> Fut,
    Fut: Future<
        Output = anyhow::Result<(Vec<crate::session_store::SessionMeta>, ListMetaDiagnostics)>,
    >,
{
    if let Some(hit) = cache.get(key, now, epoch) {
        return Ok(hit);
    }
    let fetch_start = now;
    let (rows, mut diagnostics) = fetch().await?;
    diagnostics.cache = LIST_META_CACHE_MISS;
    cache.put(
        key.clone(),
        now,
        fetch_start,
        epoch,
        rows.clone(),
        diagnostics,
    );
    Ok((rows, diagnostics))
}

// Test-only tripwire: counts backend list reads on the CURRENT test thread,
// so the cache-hit test can prove a repeated poll never reaches the backend.
// Thread-local so parallel tests never see each other's reads.
#[cfg(test)]
thread_local! {
    static LIST_META_BACKEND_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn count_list_meta_backend_call() {
    LIST_META_BACKEND_CALLS.with(|calls| calls.set(calls.get() + 1));
}

#[cfg(test)]
fn take_list_meta_backend_calls() -> usize {
    LIST_META_BACKEND_CALLS.with(std::cell::Cell::take)
}

/// Whether the request should emit a structured warning. Pure so the
/// threshold/degraded predicate is unit-testable.
const LIST_SESSIONS_OVERSIZED_BYTES: u128 = 131_072;

fn record_returned_rows(timing: &mut ListSessionsTiming, rows: &[SessionMeta]) {
    timing.returned_rows = rows.len();
    for row in rows {
        if row.active {
            timing.returned_live_rows += 1;
        } else if row.parent_session_id.is_some() {
            timing.returned_historical_child_rows += 1;
        } else {
            timing.returned_historical_root_rows += 1;
        }
    }
}

fn list_sessions_is_slow(timing: ListSessionsTiming, degraded: bool) -> bool {
    degraded
        || timing.total_ms >= LIST_SESSIONS_SLOW_THRESHOLD.as_millis()
        || timing.response_bytes > LIST_SESSIONS_OVERSIZED_BYTES
}

/// The one `?exclude=` value `GET /api/sessions` understands: the sidebar
/// tree's default set (pinned sessions, unarchived roots, live children).
const EXCLUDE_ARCHIVED_CHILDREN: &str = "archived_children";

/// Query parameters of `GET /api/sessions`. Absent / unknown `exclude`
/// values keep the full list (backward compatible).
#[derive(Deserialize, Default)]
struct ListSessionsQuery {
    exclude: Option<String>,
    mode: Option<String>,
}

const SIDEBAR_WINDOW_ROOTS: usize = 16;

#[derive(Serialize, Deserialize)]
struct SidebarTotals {
    roots: i64,
    archived: i64,
    historical_children: i64,
    all: i64,
}

#[derive(Serialize, Deserialize)]
struct SidebarSnapshot {
    partial: bool,
    window_roots: usize,
    sessions: Vec<SessionMeta>,
    totals: SidebarTotals,
    child_counts: HashMap<String, i64>,
    /// Main-session id → the cached two-line summary from the desktop-pet
    /// summarizer (`short` = sidebar phrase, `full` = pet text/hover title).
    /// Covers every cached main session in the merged list, including rows the
    /// compact window dropped (the full list can render them). Reused
    /// verbatim; polling never generates one, so a cold cache simply omits the
    /// key (and the sidebar omits the activity line).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    summaries: HashMap<String, SidebarSummary>,
    /// Ids of every session in the merged list with an unanswered async
    /// question. Complete for the workspace like `summaries`: the compact
    /// window keeps only the recent roots, so a row the window dropped would
    /// otherwise keep whatever flag its last full-list read saw. Ids only (no
    /// question bodies). ALWAYS serialized: an empty array is the
    /// authoritative "nothing is waiting" that clears a stale sidebar badge;
    /// only an older server omits the key (the frontend then falls back to the
    /// row's own `pending_question`).
    #[serde(default)]
    pending_question_ids: Vec<String>,
}

/// The summarizer's one cached reply, split for its two readers: `short`
/// (≤16 chars) drives the sidebar activity line, `full` (≤30 chars) is the
/// desktop-pet summary and the sidebar line's hover title.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
struct SidebarSummary {
    short: String,
    full: String,
}

fn sidebar_mode(mode: Option<&str>) -> bool {
    mode == Some("sidebar")
}

fn compact_sidebar(merged: Vec<SessionMeta>) -> SidebarSnapshot {
    let pending_question_ids: Vec<String> = merged
        .iter()
        .filter(|meta| meta.pending_question)
        .map(|meta| meta.id.clone())
        .collect();
    let totals = SidebarTotals {
        roots: merged
            .iter()
            .filter(|m| m.parent_session_id.is_none() && m.archived != Some(true))
            .count() as i64,
        archived: merged.iter().filter(|m| m.archived == Some(true)).count() as i64,
        historical_children: merged
            .iter()
            .filter(|m| m.parent_session_id.is_some() && !m.active)
            .count() as i64,
        all: merged.len() as i64,
    };
    fn add(
        index: usize,
        merged: &[SessionMeta],
        ids: &mut HashSet<String>,
        selected: &mut Vec<usize>,
    ) {
        if ids.insert(merged[index].id.clone()) {
            selected.push(index);
        }
    }
    let mut selected = Vec::new();
    let mut ids = HashSet::new();
    for (i, meta) in merged.iter().enumerate() {
        if meta.pinned == Some(true) {
            add(i, &merged, &mut ids, &mut selected);
        }
    }
    let mut root_count = 0;
    for (i, meta) in merged.iter().enumerate() {
        if meta.parent_session_id.is_none()
            && meta.archived != Some(true)
            && meta.pinned != Some(true)
        {
            if root_count < SIDEBAR_WINDOW_ROOTS {
                add(i, &merged, &mut ids, &mut selected);
            }
            root_count += 1;
        }
    }
    // Delegated sessions are leaf sessions here (nested `delegate` is unavailable to subagents).
    let window_ids: HashSet<String> = ids.clone();
    let live_children: Vec<usize> = merged
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            (m.active
                && m.parent_session_id
                    .as_ref()
                    .is_some_and(|p| window_ids.contains(p)))
            .then_some(i)
        })
        .collect();
    for i in &live_children {
        add(*i, &merged, &mut ids, &mut selected);
    }
    let rendered_ids: HashSet<&str> = selected.iter().map(|i| merged[*i].id.as_str()).collect();
    let child_counts = merged
        .iter()
        .filter_map(|m| {
            let parent = m.parent_session_id.as_ref()?;
            (rendered_ids.contains(parent.as_str()) && !m.active).then_some((parent.clone(), 1i64))
        })
        .fold(HashMap::new(), |mut counts, (parent, n)| {
            *counts.entry(parent).or_insert(0) += n;
            counts
        });
    let sessions = selected.into_iter().map(|i| merged[i].clone()).collect();
    SidebarSnapshot {
        partial: true,
        window_roots: SIDEBAR_WINDOW_ROOTS,
        sessions,
        totals,
        child_counts,
        summaries: HashMap::new(),
        pending_question_ids,
    }
}

/// Collect the cached summaries for EVERY main session in the merged list,
/// not just the compact window `compact_sidebar` selects: the full list can
/// render a row the 16-root window dropped (17th root, archived live root),
/// and this map is what lets its activity line appear. Main sessions only
/// (subagent rows stay bare in this pass) and cache-only: the desktop pet
/// already writes these at turn end, so a poll never triggers a model call.
fn collect_sidebar_summaries(
    merged: &[SessionMeta],
    state: &AppState,
) -> HashMap<String, SidebarSummary> {
    let mut summaries = HashMap::new();
    for meta in merged
        .iter()
        .filter(|meta| meta.parent_session_id.is_none())
    {
        let Some(entry) = summary_get(state, &meta.id) else {
            continue;
        };
        let short = entry.short.trim();
        if short.is_empty() {
            continue;
        }
        let full = entry.text.trim();
        summaries.insert(
            meta.id.clone(),
            SidebarSummary {
                short: short.to_owned(),
                full: if full.is_empty() {
                    short.to_owned()
                } else {
                    full.to_owned()
                },
            },
        );
    }
    summaries
}

/// Whether `?exclude=archived_children` drops this entry: archived sessions
/// unless they are pinned, and inactive subagent children. Pinned rows stay
/// (the sidebar shows them in its 归档 group), and live children must not be
/// dropped — their `active` flag is only true after `list_sessions` merges
/// the real handles in, so this predicate runs after that merge. Pure so the
/// rule is unit-testable without a backend.
fn sidebar_excluded(meta: &SessionMeta) -> bool {
    (meta.archived == Some(true) && meta.pinned != Some(true))
        || (meta.parent_session_id.is_some() && !meta.active)
}

/// Apply the optional `?exclude=` filter to a merged session list. `None`
/// and unknown values are a no-op (the pre-filter full list). For
/// `?exclude=archived_children` the backend already applied the same rule
/// (with the live-id set) before the merge; this stays as a
/// defense-in-depth safety net over the merged list.
fn apply_list_sessions_exclude(merged: &mut Vec<SessionMeta>, exclude: Option<&str>) {
    if exclude == Some(EXCLUDE_ARCHIVED_CHILDREN) {
        merged.retain(|meta| !sidebar_excluded(meta));
    }
}

/// The sidebar's compact form of one link: `#21` for a GitHub pull request or
/// issue, `⧉10811` for a stack — the number is the identity a human reads in a
/// branch name, and a stack number is a different number space — and the
/// derived label (`host/path`, `host/owner/repo#21`) for anything else,
/// because a bare number there would name no object. (The sidebar row itself
/// still draws PRs and issues only; a stack's number is carried, not shown.)
///
/// `[ref_abbr]` replaces the `owner/repo` prefix with the configured name, so
/// a cross-repository link reads `EE#21` / `EE⧉10811` instead of an
/// unqualified number. The sidebar has no per-session `origin` (that would be
/// one git read per row per 2 s poll), so it applies the abbreviation by
/// REPOSITORY alone: unlike a chip it cannot carve out the session's own
/// repository, and it keeps today's bare-number form when no name is
/// configured.
fn session_ref_short(
    link: &crate::session_store::SessionRef,
    abbr: &crate::config::RefAbbr,
) -> String {
    crate::link_status::target(&link.kind, &link.url)
        .map(|target| {
            let name = abbr.name_for_repo(&target.repo).unwrap_or_default();
            format!(
                "{name}{}{}",
                crate::link_status::number_marker(&link.kind),
                target.number
            )
        })
        .unwrap_or_else(|| link.label.clone())
}

/// Attach each session's links to its list row, in stored order, ALL of them:
/// a session links a handful (each one is a deliberate "link this PR" action),
/// so the row is never truncated. `links` is the ONE workspace-wide batched
/// read ([`SessionStore::all_refs`]): every `state` token comes from the
/// in-memory chip cache only — nothing here asks `gh`, so a list poll can never
/// become a GitHub fan-out. The token is the LAST KNOWN observation, not a
/// fresh one: the sidebar keeps the colour a link was last seen to have
/// instead of dropping it once the 60 s chip window closes, and
/// `state_age_secs` carries how old that observation was when this answer was
/// built, so the reader is never told a stale colour is a live one: the
/// frontend keeps the instant and redraws the age itself ("· 3 分钟前", and
/// "上次观测 · N 分钟前" past five minutes). A link this process holds no
/// observation for has no `state`, and the sidebar paints the muted ring
/// instead of inventing one.
fn apply_session_refs(
    merged: &mut [SessionMeta],
    links: HashMap<String, Vec<crate::session_store::SessionRef>>,
    abbr: &crate::config::RefAbbr,
) {
    for meta in merged {
        let Some(rows) = links.get(&meta.id) else {
            continue;
        };
        meta.refs = rows
            .iter()
            .map(|link| {
                let known = crate::link_status::last_known_state(&link.kind, &link.url);
                // A STOPPED watch is not refreshed any more, so its ring and its
                // reasons would describe an observation nobody maintains — the
                // chip already drops both (see `chatRefVisibleStatus`), and the
                // row that survives a whole-table replacement must drop them
                // too, or the two views disagree about the same link.
                let live = crate::link_status::watch_stopped(&link.kind, &link.url).is_none();
                SessionRefRow {
                    url: link.url.clone(),
                    label: link.label.clone(),
                    short: session_ref_short(link, abbr),
                    kind: link.kind.clone(),
                    state: known.as_ref().map(|known| known.state.to_owned()),
                    // The SECOND axis of the same observation: the sidebar row
                    // paints the state dot plus the blocker ring exactly like
                    // the chip, so one answer cannot carry a ring the other
                    // does not.
                    blocked: live && known.as_ref().is_some_and(|known| known.blocked),
                    blockers: match (&known, live) {
                        (Some(known), true) => known
                            .blockers
                            .iter()
                            .map(|word| (*word).to_owned())
                            .collect(),
                        _ => Vec::new(),
                    },
                    // Never an age without a state: both come from the same
                    // observation (and a `None` state is the empty ring).
                    state_age_secs: known.map(|known| known.age_secs),
                }
            })
            .collect();
    }
}

async fn list_sessions(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListSessionsQuery>,
) -> Response {
    let request_start = std::time::Instant::now();
    let mut timing = ListSessionsTiming::default();
    let mut degraded = false;
    let root = state.factory.root();
    // Greptime reads deliberately use one ephemeral client for this request.
    // A failed ephemeral connect is degraded, never redirected to the shared
    // startup store (which would reintroduce its head-of-line queue).
    #[cfg(feature = "greptime")]
    let connect_start = std::time::Instant::now();
    #[cfg(feature = "greptime")]
    let mut request_read_store = None;
    #[cfg(feature = "greptime")]
    let mut request_read_failed = false;
    #[cfg(feature = "greptime")]
    if matches!(
        state.factory.backend(),
        crate::config::SessionBackend::Greptime { .. }
    ) {
        match SessionStore::connect_meta_read_only(state.factory.backend(), root).await {
            Ok(store) => request_read_store = Some(store),
            Err(error) => {
                tracing::warn!("e-agent: cannot open sessions read connection: {error:#}");
                request_read_failed = true;
            }
        }
        timing.connect_ms = connect_start.elapsed().as_millis();
    }
    let phase_start = std::time::Instant::now();
    let mut active: Vec<SessionMeta> = Vec::with_capacity(state.registry.list().len());
    // Main-registry ids: an entry restored/resumed into the main registry
    // already carries its real status/busy/active from `session_meta`, so
    // the child-handle backfill below must skip it — a stale same-id child
    // handle must never overwrite the authoritative registry state.
    let mut main_registry_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Live session ids (main registry + every live subagent handle) for the
    // sidebar filter: `?exclude=archived_children` pushes this set into the
    // backend so the database returns only pinned sessions, unarchived
    // roots, and live sessions. The set is collected here, in the same
    // registry snapshot the active metas come from.
    let mut live_session_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (id, session) in state.registry.list() {
        main_registry_ids.insert(id.clone());
        live_session_ids.insert(id.clone());
        for (_, entry) in session.sessions.list() {
            live_session_ids.insert(entry.session_id.clone());
        }
        active.push(session_meta(&id, &session, root).await);
    }
    timing.live_ms = phase_start.elapsed().as_millis();
    let live_count = active.len();
    // The sidebar's default poll knows its live set already; hand it to the
    // backend so only the rows the sidebar needs leave the database (the
    // in-memory filter below stays as a safety net). Unknown/absent
    // `exclude` values keep the full list.
    let sidebar_filter = if sidebar_mode(query.mode.as_deref()) {
        None
    } else {
        (query.exclude.as_deref() == Some(EXCLUDE_ARCHIVED_CHILDREN)).then_some(&live_session_ids)
    };
    let phase_start = std::time::Instant::now();
    // Historical sessions from the metadata table (Greptime/SQLite audit
    // table; JSONL `.meta.jsonl` sidecars). The short-TTL cache key covers
    // the backend/workspace, whether the sidebar filter is pushed down, and
    // the filter's live-id content; any metadata write made by this process
    // bumps the epoch and forces a re-read on the very next poll.
    let cache_key = ListMetaCacheKey {
        backend: state.factory.backend().clone(),
        root: root.to_path_buf(),
        sidebar_filtered: sidebar_filter.is_some(),
        live_ids_hash: sidebar_filter.map(live_ids_hash).unwrap_or(0),
    };
    let read_epoch = crate::session_store::meta_epoch();
    let historical_result = list_meta_cached(
        list_meta_cache(),
        &cache_key,
        phase_start,
        read_epoch,
        || async {
            #[cfg(test)]
            count_list_meta_backend_call();
            #[cfg(feature = "greptime")]
            {
                if let Some(store) = request_read_store.as_ref() {
                    store.list_meta_with_diagnostics(root, sidebar_filter).await
                } else if request_read_failed {
                    Err(anyhow!(
                        "ephemeral Greptime sessions read connection unavailable"
                    ))
                } else {
                    let store = list_store(&state).await?;
                    store.list_meta_with_diagnostics(root, sidebar_filter).await
                }
            }
            #[cfg(not(feature = "greptime"))]
            {
                let store = list_store(&state).await?;
                store.list_meta_with_diagnostics(root, sidebar_filter).await
            }
        },
    )
    .await;
    let historical = match historical_result {
        Ok((list, diagnostics)) => {
            timing.list_meta_diagnostics = Some(diagnostics);
            list
        }
        Err(error) => {
            tracing::warn!("e-agent: cannot list session metadata: {error:#}");
            degraded = true;
            Vec::new()
        }
    };
    timing.list_meta_ms = phase_start.elapsed().as_millis();
    let historical_count = historical.len();
    let phase_start = std::time::Instant::now();
    let mut merged = merge_session_metas(active, historical);
    // Subagent items carry the task-panel label of their delegate task,
    // which lives in `running_tasks` (the sessions metadata table has no
    // label column). JSONL resolves ALL labels in one directory scan (one
    // read_dir + one pass over the record files, on a blocking thread) —
    // the per-item loop was an N+1 that re-scanned the directory per
    // subagent. Greptime/SQLite have no batched query, so they keep the
    // per-item loop: each lookup is a cheap indexed query, not a file
    // scan.
    let mut labels: HashMap<String, Option<String>> = HashMap::new();
    let labels_result = {
        #[cfg(feature = "greptime")]
        if let Some(store) = request_read_store.as_ref() {
            store.all_subagent_labels(root).await
        } else if request_read_failed {
            Err(anyhow!(
                "ephemeral Greptime sessions read connection unavailable"
            ))
        } else {
            async {
                let store = list_store(&state).await?;
                store.all_subagent_labels(root).await
            }
            .await
        }
        #[cfg(not(feature = "greptime"))]
        {
            async {
                let store = list_store(&state).await?;
                store.all_subagent_labels(root).await
            }
            .await
        }
    };
    match labels_result {
        Ok(Some(all)) => labels = all,
        Ok(None) => {
            for meta in &merged {
                if meta.parent_session_id.is_some() {
                    match async {
                        let store = list_store(&state).await?;
                        store.label_for_subagent(root, &meta.id).await
                    }
                    .await
                    {
                        Ok(label) => {
                            labels.insert(meta.id.clone(), label);
                        }
                        Err(error) => {
                            tracing::warn!("e-agent: cannot look up subagent label: {error:#}");
                            degraded = true;
                        }
                    }
                }
            }
        }
        Err(error) => {
            tracing::warn!("e-agent: cannot look up subagent labels: {error:#}");
            degraded = true;
        }
    }
    timing.labels_ms = phase_start.elapsed().as_millis();
    let subagent_label_count = labels.len();
    let phase_start = std::time::Instant::now();
    // Live subagent handles live in their parent session's `Sessions`
    // registry, not the main registry, so `session_meta` never sees their
    // real status/model. Snapshot them AFTER the async label queries so
    // every entry sees the same view: subagent session id → the ONE effective
    // handle chosen by the same rule as `live()` (Busy/Compacting first, then
    // newest task id). Resolving that handle's list model state (admitted
    // first, real startup model fallback) keeps the listed `model`/`model_kind`
    // and a POST switch on the same handle.
    // Only the main registry reports an unanswered question:
    // delegated/forked/btw runners never install `user_input_allowed`, so
    // `request_user_input` fails back to their model instead of parking a
    // question nobody can answer.
    let mut subagent_live: std::collections::HashMap<
        String,
        (u64, SessionStatus, String, ModelKind),
    > = std::collections::HashMap::new();
    for (_, session) in state.registry.list() {
        for (task_id, entry) in session.sessions.list() {
            let status = entry.handle.status().borrow().clone();
            let current = subagent_live
                .get(&entry.session_id)
                .map(|(task_id, status, _, _)| (*task_id, status.clone()));
            if better_subagent_candidate(current.as_ref(), task_id, &status) {
                let (model, model_kind) = list_model_state(&entry.handle, entry.model.clone());
                subagent_live.insert(
                    entry.session_id.clone(),
                    (task_id, status, model, model_kind),
                );
            }
        }
    }
    timing.child_scan_ms = phase_start.elapsed().as_millis();
    let merge_start = std::time::Instant::now();
    for meta in &mut merged {
        if meta.parent_session_id.is_none() {
            continue;
        }
        // A real handle in a live parent's `Sessions` registry means the
        // subagent is live right now: backfill its real status/busy and
        // mark it active. Entries with no handle keep their merged values
        // untouched, and a stale label alone never marks an entry live
        // (test 5 in `list_sessions_subagent_liveness` covers exactly
        // that). A main-registry entry is skipped entirely: it already has
        // the authoritative status/busy/active from `session_meta`, and a
        // stale same-id child handle must not overwrite it (test 7 in
        // `list_sessions_subagent_liveness_matrix` covers that).
        if !main_registry_ids.contains(&meta.id)
            && let Some((_task_id, status, model, model_kind)) = subagent_live.get(&meta.id)
        {
            meta.status = status_string(status).to_owned();
            meta.busy = matches!(status, SessionStatus::Busy | SessionStatus::Compacting);
            meta.active = true;
            meta.model = model.clone();
            meta.model_kind = *model_kind;
        }
        if let Some(label) = labels.get(&meta.id) {
            apply_subagent_label(meta, label.clone());
        }
    }
    timing.merge_ms = merge_start.elapsed().as_millis();
    let phase_start = std::time::Instant::now();
    // The `[ref_abbr]` names the rows print (`EE#21`) — one live snapshot for
    // the whole list, taken from the factory's reloadable cell so a config
    // edit shows up on the next poll without a restart.
    let abbr = state.factory.ref_abbr().snapshot();
    // The sidebar row's PR/issue line: ONE batched read for the whole
    // workspace (never one query per session), cache-only for its state
    // tokens. It reads through the request's already-open store — the read
    // makes no `connect` of its own. A failed read costs the rows their refs
    // line and marks the request degraded — it never fails the session list
    // itself, which is the navigation the user needs most.
    let refs_result = {
        #[cfg(feature = "greptime")]
        if let Some(store) = request_read_store.as_ref() {
            store.all_refs(root).await
        } else if request_read_failed {
            Err(anyhow!(
                "ephemeral Greptime sessions read connection unavailable"
            ))
        } else {
            async {
                let store = list_store(&state).await?;
                store.all_refs(root).await
            }
            .await
        }
        #[cfg(not(feature = "greptime"))]
        {
            async {
                let store = list_store(&state).await?;
                store.all_refs(root).await
            }
            .await
        }
    };
    match refs_result {
        Ok(links) => apply_session_refs(&mut merged, links, &abbr),
        Err(error) => {
            tracing::warn!("e-agent: cannot list session links: {error:#}");
            degraded = true;
        }
    }
    timing.refs_ms = phase_start.elapsed().as_millis();
    // `?exclude=archived_children` (the 2s sidebar poll) runs AFTER the
    // handle backfill above: a live child looks inactive until its real
    // status is merged in, and must survive the filter. The backend already
    // dropped the rows this request must hide (the live-id filter is pushed
    // into SQL / the sidecar scan), so this is a defense-in-depth safety
    // net over the merged list. Compact summaries intentionally use the
    // unfiltered merged list so totals and child counts include hidden rows.
    let sidebar = sidebar_mode(query.mode.as_deref());
    if !sidebar {
        apply_list_sessions_exclude(&mut merged, query.exclude.as_deref());
    }
    let serialization_start = std::time::Instant::now();
    let body = if sidebar {
        // Read the summary cache BEFORE `compact_sidebar` consumes the merged
        // list: the map covers every cached main session, so a row outside the
        // compact window still gets its activity line when the full list
        // renders it.
        let summaries = collect_sidebar_summaries(&merged, &state);
        let mut snapshot = compact_sidebar(merged);
        snapshot.summaries = summaries;
        record_returned_rows(&mut timing, &snapshot.sessions);
        serde_json::to_vec(&snapshot)
    } else {
        record_returned_rows(&mut timing, &merged);
        serde_json::to_vec(&merged)
    };
    let body = match body {
        Ok(body) => body,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to serialize sessions response: {error}"),
            )
                .into_response();
        }
    };
    timing.serialization_ms = serialization_start.elapsed().as_millis();
    timing.response_bytes = body.len() as u128;
    timing.total_ms = request_start.elapsed().as_millis();
    if list_sessions_is_slow(timing, degraded) {
        list_sessions_slow_event(
            timing,
            degraded,
            live_count,
            historical_count,
            timing.returned_rows,
            subagent_label_count,
            query.exclude.as_deref(),
            sidebar,
        );
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap()
}

/// Emit the structured slow/degraded event. The caller gates on
/// [`list_sessions_is_slow`] so this never runs for fast, clean requests.
/// Fields stay free of session ids/titles/workspace paths; the focused
/// capture test calls this same helper so it cannot drift from production.
#[allow(clippy::too_many_arguments)]
fn list_sessions_slow_event(
    timing: ListSessionsTiming,
    degraded: bool,
    live_count: usize,
    historical_count: usize,
    merged_count: usize,
    subagent_label_count: usize,
    exclude: Option<&str>,
    sidebar: bool,
) {
    let diagnostics = timing.list_meta_diagnostics;
    tracing::warn!(
        kind = if degraded { "degraded" } else { "slow" },
        exclude,
        total_ms = timing.total_ms,
        connect_ms = timing.connect_ms,
        live_ms = timing.live_ms,
        list_meta_ms = timing.list_meta_ms,
        labels_ms = timing.labels_ms,
        child_scan_ms = timing.child_scan_ms,
        refs_ms = timing.refs_ms,
        merge_ms = timing.merge_ms,
        live_count,
        historical_count,
        merged_count,
        response_bytes = timing.response_bytes,
        serialization_ms = timing.serialization_ms,
        returned_rows = timing.returned_rows,
        returned_live_rows = timing.returned_live_rows,
        returned_historical_root_rows = timing.returned_historical_root_rows,
        returned_historical_child_rows = timing.returned_historical_child_rows,
        oversized = timing.response_bytes > LIST_SESSIONS_OVERSIZED_BYTES,
        response_mode = if sidebar { "sidebar" } else { "full" },
        subagent_labels_count = subagent_label_count,
        backend = diagnostics.map(|d| d.backend),
        facade_lock_wait_ms = diagnostics.map(|d| d.facade_lock_wait_ms),
        connection_lock_wait_ms = diagnostics.map(|d| d.connection_lock_wait_ms),
        backend_operation_ms = diagnostics.map(|d| d.backend_operation_ms),
        query_ms = diagnostics.map(|d| d.query_ms),
        query_iteration_ms = diagnostics.map(|d| d.query_iteration_ms),
        row_decode_ms = diagnostics.map(|d| d.row_decode_ms),
        filesystem_parse_ms = diagnostics.map(|d| d.filesystem_parse_ms),
        sidecars_seen = diagnostics.map(|d| d.sidecars_seen),
        sidecars_opened = diagnostics.map(|d| d.sidecars_opened),
        logical_rows = diagnostics.map(|d| d.logical_rows),
        cache = diagnostics.map(|d| d.cache),
        "GET /api/sessions completed slowly or in degraded mode"
    );
}

#[derive(Deserialize)]
struct CreateSessionBody {
    /// Optional caller-chosen id; defaults to a fresh `web-…` id.
    #[serde(default)]
    id: Option<String>,
    /// Optional first prompt; queued on the runner before it starts so the
    /// session begins a turn immediately (empty/whitespace = no prompt).
    #[serde(default)]
    initial_prompt: Option<String>,
}

async fn create_session(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateSessionBody>,
) -> Result<(StatusCode, Json<SessionMeta>), (StatusCode, String)> {
    // An explicit id resumes (or reconnects to) that session; a generated
    // `web-…` id is fresh by construction. Both paths are reserved in the
    // process-local registry before the async build begins.
    let id = match body.id {
        Some(id) => {
            crate::session::validate_session_name(&id)
                .map_err(|e| error(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
            id
        }
        None => crate::session::new_id_prefixed("web-"),
    };
    // `build_session` reserves the factory-owned permit before its store
    // connect/history load, so the complete resume/build path is covered by
    // the same permit.
    let root = state.factory.root();
    let built = build_session(&state.factory, &id).await?;
    let initial_prompt = body.initial_prompt.filter(|p| !p.trim().is_empty());
    let session = Arc::new(LiveSession {
        handle: built.handle,
        task: built.runner.start(initial_prompt),
        store: built.store,
        background: built.background,
        sessions: built.sessions,
        // The live display is the model actually in use: `build` always
        // installs the factory's current config model, even when resuming a
        // row whose persisted (append-only) metadata carries a stale name.
        model_name: built.model_name,
        role_name: built.role_name,
        created_at: chrono::Utc::now(),
        local_permit: Some(built.local_permit),
    });
    state.registry.insert(id.clone(), session.clone());
    // 桌宠总结：每个 turn（Busy→Idle）结束时后台生成一句话中文总结并缓存。
    // 监听任务订阅 runner 的 status watch（不改 runner.rs）；运行器退出
    // （watch sender drop）时自动结束。
    spawn_summary_listener(state.clone(), id.clone(), session.clone());
    Ok((
        StatusCode::CREATED,
        Json(session_meta(&id, &session, root).await),
    ))
}

/// One session build from the shared factory. Web sessions are interactive:
/// they wait for input rather than finishing when idle.
async fn build_session(
    factory: &SessionFactory,
    id: &str,
) -> Result<SessionBuild, (StatusCode, String)> {
    // Local registry and reservation checks are the admission guards. Once
    // they pass, Consume recovers this session's own stale background rows;
    // rows belonging to an inbound delegate are not part of that recovery.
    factory
        .build(
            id,
            None,
            None,
            IdlePolicy::WaitForInput,
            UnfinishedPolicy::Consume,
        )
        .await
        .map_err(|e| error(session_status(&e), format!("{e:#}")))
}

/// HTTP status for one failed session build/fork: the typed admission
/// rejection is the only expected conflict, everything else is a genuine
/// server failure. The rendered message is never inspected, so rewording an
/// error (or adding one) cannot flip a `409` into a `500` or vice versa.
fn session_status(e: &anyhow::Error) -> StatusCode {
    if e.chain()
        .any(|cause| cause.downcast_ref::<SessionAlreadyLive>().is_some())
    {
        StatusCode::CONFLICT
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// Priority of a live subagent handle for one session id. `Busy` /
/// `Compacting` outrank `WaitingInput`, which outranks idle/finished, so a
/// resumed sibling can never hide work that is still running (the historical
/// "Busy wins" list rule).
fn subagent_status_rank(status: &SessionStatus) -> u8 {
    match status {
        SessionStatus::Busy | SessionStatus::Compacting => 2,
        SessionStatus::WaitingInput(_) => 1,
        SessionStatus::Idle | SessionStatus::Finished(_) => 0,
    }
}

/// `(task_id, status)` selection rule shared by the session list and
/// `live()`: higher status rank wins; equal ranks pick the newest task id
/// (resume re-registers under a higher id). Deterministic, so the row's
/// `model`/`model_kind` and a POST model switch always resolve to the SAME
/// effective handle.
fn better_subagent_candidate(
    current: Option<&(u64, SessionStatus)>,
    task_id: u64,
    status: &SessionStatus,
) -> bool {
    match current {
        None => true,
        Some((best_task, best_status)) => {
            let rank = subagent_status_rank(status);
            let best_rank = subagent_status_rank(best_status);
            rank > best_rank || (rank == best_rank && task_id > *best_task)
        }
    }
}

/// The one effective live handle for a subagent session id, chosen by
/// [`better_subagent_candidate`]. Main-registry ids never reach this scan:
/// [`live`] checks the main registry first and the list skips their
/// child-handle backfill, preserving main-registry authority.
fn effective_subagent_entry(
    state: &AppState,
    id: &str,
) -> Option<Arc<crate::delegate::SessionEntry>> {
    let mut best: Option<(u64, SessionStatus, Arc<crate::delegate::SessionEntry>)> = None;
    for (_parent_id, session) in state.registry.list() {
        for (task_id, entry) in session.sessions.list() {
            if entry.session_id != id {
                continue;
            }
            let status = entry.handle.status().borrow().clone();
            let current = best
                .as_ref()
                .map(|(task_id, status, _)| (*task_id, status.clone()));
            if better_subagent_candidate(current.as_ref(), task_id, &status) {
                best = Some((task_id, status, entry));
            }
        }
    }
    best.map(|(_, _, entry)| entry)
}

/// Resolve a session id to something the web can attach to: the main
/// registry first, then every live session's subagent registry (a subagent
/// is addressable by its session id exactly like the TUI attaches to it).
/// The scan is bounded in practice — a handful of live sessions, each with
/// a handful of subagents — and only runs on a registry miss.
fn live(state: &AppState, id: &str) -> Result<SessionRef, (StatusCode, String)> {
    if let Some(session) = state.registry.get(id) {
        return Ok(SessionRef::Live(session));
    }
    if let Some(entry) = effective_subagent_entry(state, id) {
        return Ok(SessionRef::Subagent { entry });
    }
    Err(error(
        StatusCode::NOT_FOUND,
        format!("session {id} not found"),
    ))
}

/// Original axum JSON body limit, preserved for text-only and `answers`
/// prompt bodies even though the prompt route allows an image payload.
const PROMPT_TEXT_BODY_LIMIT: usize = 2 * 1024 * 1024;
/// Max image attachments per prompt.
const PROMPT_IMAGE_MAX_COUNT: usize = 4;
/// Max raw bytes per image AND in total (decoded from base64).
const PROMPT_IMAGE_TOTAL_BYTES: usize = crate::agent::IMAGE_MAX_BYTES;
/// The prompt route's extractor limit: base64 of the total image budget,
/// plus the text-only body allowance and JSON framing. Applied ONLY to
/// `/api/sessions/{id}/prompt`; every other route keeps axum's 2 MiB default.
const PROMPT_BODY_LIMIT: usize =
    PROMPT_TEXT_BODY_LIMIT + 4 * PROMPT_IMAGE_TOTAL_BYTES.div_ceil(3) + 16 * 1024;
/// Decode limits mirrored from `tools/images.rs` (header check before decode,
/// plus an allocation budget).
const PROMPT_IMAGE_MAX_SIDE: u32 = 12_000;
const PROMPT_IMAGE_MAX_PIXELS: u64 = 16_000_000;
const PROMPT_IMAGE_MAX_ALLOC: u64 = 256 * 1024 * 1024;

#[derive(Deserialize)]
struct PromptImageBody {
    /// Declared MIME; validated against the actual image bytes.
    mime: String,
    /// Pure standard base64; transport-only, never persisted or logged. A
    /// client-supplied `hash` (or any extra field) is ignored: the content
    /// address is computed from the decoded bytes.
    data: String,
}

#[derive(Deserialize)]
struct PromptBody {
    /// The frontend sends `JSON.stringify({ text })`; accept both `text`
    /// and `prompt` so the endpoint is agnostic to the client's field name.
    #[serde(alias = "text")]
    #[serde(default)]
    prompt: Option<String>,
    /// Required to bind an answer to the exact WaitingInput request.
    #[serde(default)]
    call_id: Option<String>,
    /// The STRUCTURED answer to a waiting request that asks more than one
    /// question: one `{id, text}` entry per question, submitted together. It
    /// is the multi-question twin of `text + call_id` and never combines with
    /// it — a body carries either a plain prompt or a complete answer set.
    #[serde(default)]
    answers: Option<Vec<AnswerBody>>,
    /// Image attachments for an ordinary prompt. Empty/absent keeps the
    /// original text-only path; non-empty allows an empty `text`.
    #[serde(default)]
    images: Vec<PromptImageBody>,
}

#[derive(Deserialize)]
struct AnswerBody {
    /// The question id this answer belongs to.
    id: String,
    /// The submitted answer: an option id for a fixed-option question, or the
    /// human's own words.
    text: String,
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let essence = value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            essence == "application/json"
                || (essence.starts_with("application/") && essence.ends_with("+json"))
        })
}

/// Validate one uploaded image against its declared MIME, the 10 MiB raw
/// cap and the shared decode limits, and return the original bytes plus the
/// verified MIME. Full decode rejects malformed/truncated payloads; error
/// text never includes the image bytes.
fn validate_prompt_image(
    declared_mime: &str,
    data: &str,
) -> Result<(Vec<u8>, &'static str), String> {
    let (mime, declared_format) = match declared_mime {
        "image/png" => ("image/png", image::ImageFormat::Png),
        "image/jpeg" => ("image/jpeg", image::ImageFormat::Jpeg),
        "image/webp" => ("image/webp", image::ImageFormat::WebP),
        "image/gif" => ("image/gif", image::ImageFormat::Gif),
        other => {
            return Err(format!(
                "unsupported image mime {other:?}: expected image/png, image/jpeg, image/webp, or image/gif"
            ));
        }
    };
    if data.is_empty() {
        return Err("image data must not be empty".to_owned());
    }
    if data.len() > 4 * crate::agent::IMAGE_MAX_BYTES.div_ceil(3) {
        return Err(format!(
            "image base64 payload exceeds the {} MiB limit",
            crate::agent::IMAGE_MAX_BYTES / (1024 * 1024)
        ));
    }
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
        .map_err(|error| format!("invalid base64 image data: {error}"))?;
    if bytes.is_empty() {
        return Err("image data must not be empty".to_owned());
    }
    if bytes.len() > crate::agent::IMAGE_MAX_BYTES {
        return Err(format!(
            "image is {} bytes, exceeding the {} MiB limit",
            bytes.len(),
            crate::agent::IMAGE_MAX_BYTES / (1024 * 1024)
        ));
    }
    let actual_format = image::ImageReader::new(std::io::Cursor::new(bytes.as_slice()))
        .with_guessed_format()
        .map_err(|error| format!("cannot read image header: {error}"))?
        .format();
    let actual_format = match actual_format {
        Some(
            format @ (image::ImageFormat::Png
            | image::ImageFormat::Jpeg
            | image::ImageFormat::Gif
            | image::ImageFormat::WebP),
        ) => format,
        Some(format) => {
            return Err(format!(
                "unsupported image format {format:?}: expected png, jpeg, webp, or gif"
            ));
        }
        None => {
            return Err(
                "cannot determine the image format: expected png, jpeg, webp, or gif".to_owned(),
            );
        }
    };
    if actual_format != declared_format {
        let actual_mime = match actual_format {
            image::ImageFormat::Png => "image/png",
            image::ImageFormat::Jpeg => "image/jpeg",
            image::ImageFormat::WebP => "image/webp",
            image::ImageFormat::Gif => "image/gif",
            _ => unreachable!("only the four whitelisted formats reach here"),
        };
        return Err(format!(
            "declared mime {mime} does not match the image bytes ({actual_mime})"
        ));
    }
    let (width, height) =
        image::ImageReader::with_format(std::io::Cursor::new(bytes.as_slice()), actual_format)
            .into_dimensions()
            .map_err(|error| format!("cannot read image dimensions: {error}"))?;
    let pixels = u64::from(width) * u64::from(height);
    if width > PROMPT_IMAGE_MAX_SIDE
        || height > PROMPT_IMAGE_MAX_SIDE
        || pixels > PROMPT_IMAGE_MAX_PIXELS
    {
        return Err(format!(
            "image is {width}x{height} ({pixels} pixels), exceeding the decode limit of {PROMPT_IMAGE_MAX_SIDE} pixels per side and {PROMPT_IMAGE_MAX_PIXELS} pixels total"
        ));
    }
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes.as_slice()), actual_format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(PROMPT_IMAGE_MAX_SIDE);
    limits.max_image_height = Some(PROMPT_IMAGE_MAX_SIDE);
    limits.max_alloc = Some(PROMPT_IMAGE_MAX_ALLOC);
    reader.limits(limits);
    reader
        .decode()
        .map_err(|error| format!("invalid or malformed image data: {error}"))?;
    Ok((bytes, mime))
}

/// Validate every image, enforce the per-image and total raw-byte caps, then
/// store the validated bytes in the existing content-addressed image cache.
/// Only `ImagePart` references leave this function.
fn prepare_prompt_images(
    images: Vec<PromptImageBody>,
) -> Result<Vec<crate::agent::ImagePart>, (StatusCode, String)> {
    let mut total = 0usize;
    let mut validated = Vec::with_capacity(images.len());
    for image in images {
        let (bytes, mime) = validate_prompt_image(&image.mime, &image.data)
            .map_err(|message| error(StatusCode::BAD_REQUEST, message))?;
        total = total
            .checked_add(bytes.len())
            .ok_or_else(|| error(StatusCode::BAD_REQUEST, "total image bytes overflow"))?;
        if total > PROMPT_IMAGE_TOTAL_BYTES {
            return Err(error(
                StatusCode::BAD_REQUEST,
                format!(
                    "total image payload exceeds the {} MiB limit",
                    PROMPT_IMAGE_TOTAL_BYTES / (1024 * 1024)
                ),
            ));
        }
        validated.push((bytes, mime));
    }
    let store = crate::agent::image_store_dir().ok_or_else(|| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "no image store: XDG_STATE_HOME or HOME is not set",
        )
    })?;
    let mut parts = Vec::with_capacity(validated.len());
    for (bytes, mime) in validated {
        let hash = crate::agent::store_image_bytes(&store, &bytes)
            .map_err(|error_text| error(StatusCode::INTERNAL_SERVER_ERROR, error_text))?;
        parts.push(crate::agent::ImagePart {
            hash,
            mime: mime.to_owned(),
        });
    }
    Ok(parts)
}

async fn session_prompt(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<StatusCode, (StatusCode, String)> {
    let bytes = body.map_err(|rejection| error(rejection.status(), rejection.body_text()))?;
    if !is_json_content_type(&headers) {
        return Err(error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected request with `Content-Type: application/json`",
        ));
    }
    let body = match Json::<PromptBody>::from_bytes(&bytes) {
        Ok(Json(body)) => body,
        Err(rejection) => return Err(error(rejection.status(), rejection.body_text())),
    };
    let has_images = !body.images.is_empty();
    // Keep the original text-only/answers body cap on this route even though
    // the extractor limit is raised for image payloads.
    if !has_images && bytes.len() > PROMPT_TEXT_BODY_LIMIT {
        return Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "prompt body exceeds the 2 MiB text limit",
        ));
    }
    // Two shapes, never both: a plain prompt (optionally bound to a one-question
    // request by `call_id`) or a complete structured answer set. Mixing them
    // would leave the server guessing which one the human meant.
    if body.answers.is_some() && body.prompt.is_some() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "send either `text` or `answers`, not both",
        ));
    }
    if body.answers.is_some() && body.call_id.is_none() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "`answers` requires the `call_id` of the request it answers",
        ));
    }
    // Images are prompt attachments only: never an answer to a question,
    // never bound to a call_id/answers submission.
    if has_images && body.answers.is_some() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "images cannot be attached to an `answers` submission",
        ));
    }
    if has_images && body.call_id.is_some() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "images cannot be attached when `call_id` is set",
        ));
    }
    if body.answers.is_none()
        && !has_images
        && body
            .prompt
            .as_deref()
            .is_none_or(|text| text.trim().is_empty())
    {
        return Err(error(StatusCode::BAD_REQUEST, "prompt must not be empty"));
    }
    if body.images.len() > PROMPT_IMAGE_MAX_COUNT {
        return Err(error(
            StatusCode::BAD_REQUEST,
            format!("at most {PROMPT_IMAGE_MAX_COUNT} images are allowed"),
        ));
    }
    let session = live(&state, &id)?;
    let handle = session.handle();
    let status = handle.status();
    if matches!(*status.borrow(), SessionStatus::Finished(_)) {
        return Err(error(
            StatusCode::CONFLICT,
            format!("session {id} has finished"),
        ));
    }
    let submission = match body.answers {
        // `call_id` is guaranteed by the shape check above; the default is a
        // defensive `Conflict` (409), never a panic on a malformed body.
        Some(answers) => handle.submit_answers(
            body.call_id.unwrap_or_default(),
            answers
                .into_iter()
                .map(|answer| (answer.id, answer.text))
                .collect(),
        ),
        None if has_images => {
            if matches!(*status.borrow(), SessionStatus::WaitingInput(_)) {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    "images cannot answer a waiting question",
                ));
            }
            let images = prepare_prompt_images(body.images)?;
            handle.submit_prompt_with_images(body.prompt.unwrap_or_default(), images)
        }
        None => handle.submit_prompt_with_call_id(body.call_id, body.prompt.unwrap_or_default()),
    };
    match submission {
        PromptSubmission::Answered | PromptSubmission::Queued => Ok(StatusCode::ACCEPTED),
        PromptSubmission::Conflict => Err(error(
            StatusCode::CONFLICT,
            "input request already answered",
        )),
        PromptSubmission::Closed => Err(error(
            StatusCode::CONFLICT,
            format!("session {id} has finished"),
        )),
        // Plain text naming the allowed option ids: the question stays
        // answerable, so this is a client-side 400, not a conflict.
        PromptSubmission::Invalid(detail) => Err(error(StatusCode::BAD_REQUEST, detail)),
    }
}

#[derive(Deserialize)]
struct BtwBody {
    /// The question; becomes the btw subagent's first user message.
    prompt: String,
}

/// `POST /api/sessions/{id}/btw` — fork the live session's full history
/// into a persistent interactive subagent ("btw fork") and start it
/// immediately with the question as its first user message. The subagent
/// runs under `IdlePolicy::WaitForInput` — unlike a `delegate` task it
/// never completes on its own, so it stays alive for further turns until
/// the user closes it (task-panel cancel / process exit) — and is
/// registered in the task panel + sessions metadata, so it shows up in the
/// sidebar and can be attached to exactly like any other subagent.
/// 201 + `{"id": "<btw-…>"}`; 404 when the source session is not live.
async fn session_btw(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<BtwBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
    if body.prompt.trim().is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "prompt must not be empty"));
    }
    let session = live(&state, &id)?;
    let SessionRef::Live(session) = session else {
        // A subagent does not own a `BackgroundTasks`/`Sessions` registry to
        // fork from (those belong to its parent); btw forking stays a
        // main-session feature.
        return Err(error(
            StatusCode::CONFLICT,
            format!("cannot fork subagent session {id}"),
        ));
    };
    let subagent_id = crate::delegate::spawn_btw_subagent(
        &id,
        &body.prompt,
        crate::delegate::BtwContext {
            // The btw subagent runs on the source session's own model
            // (user-confirmed): the factory's main model, shared by every
            // built session.
            model: state.factory.main_model().clone(),
            context_window: state.factory.main_context_window(),
            workspace: state.factory.workspace().clone(),
            sandbox: state.factory.sandbox_policy(),
            ref_abbr: state.factory.ref_abbr(),
            read_only: state.factory.read_only(),
            background: session.background.clone(),
            sessions: session.sessions.clone(),
            persist_root: state.factory.root().to_path_buf(),
            backend: state.factory.backend().clone(),
            record_in: Some(crate::session_store::BackgroundRecord {
                root: state.factory.root().to_path_buf(),
                session: id.clone(),
                store: session.store.clone(),
            }),
            local_sessions: state.factory.local_sessions(),
            parent_handle: session.handle.downgrade(),
        },
    )
    .await
    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "id": subagent_id })),
    ))
}

async fn session_cancel(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let session = live(&state, &id)?;
    session.handle().cancel();
    Ok(StatusCode::ACCEPTED)
}

async fn session_compact(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let session = live(&state, &id)?;
    session.handle().compact();
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
struct ModelBody {
    /// Configured profile form (`{"profile": "provider/model"}`). Mutually
    /// exclusive with the temporary `provider`/`model` form.
    #[serde(default)]
    profile: Option<String>,
    /// Temporary form: an explicit provider name + wire model id, resolved
    /// without writing config and bound to this session only.
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    /// Temporary form only: explicit context window for the ad-hoc model.
    #[serde(default)]
    context_window: Option<u64>,
}

/// Parse the shared `effort` field (`default` / `omit` / one literal token).
fn parse_model_effort(value: Option<&str>) -> Result<Option<EffortOverride>, (StatusCode, String)> {
    let Some(value) = value else {
        return Ok(None);
    };
    let trimmed = value.trim();
    let mut tokens = trimmed.split_whitespace();
    let Some(token) = tokens.next() else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "effort must be a non-empty token",
        ));
    };
    if tokens.next().is_some() || token != trimmed {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "effort must be exactly one whitespace-delimited token",
        ));
    }
    Ok(Some(match token {
        "default" => EffortOverride::Default,
        "omit" => EffortOverride::Omit,
        value => EffortOverride::Literal(value.to_string()),
    }))
}

/// `GET /api/models` — every switchable model profile name (`[models]` keys
/// plus `[roles]` values from the same config the factory was built with),
/// sorted, for the web `/model <profile>` autocomplete. JSON array of
/// strings; `[]` when there is no config.
async fn list_models(State(state): State<Arc<AppState>>) -> Json<Vec<String>> {
    Json(state.factory.model_profiles())
}

/// `GET /api/providers` — configured providers and whether this server may
/// probe their `/models` endpoint. Names only (plus the boolean): no
/// credentials, base URLs, or keys ever reach the wire. Sorted by name so
/// the browser list is stable.
async fn list_providers(
    State(state): State<Arc<AppState>>,
) -> Json<Vec<provider_models::ProviderListEntry>> {
    let providers: Vec<provider_models::ProviderListEntry> = state
        .factory
        .discovery_providers()
        .into_iter()
        .map(|(name, discoverable)| provider_models::ProviderListEntry { name, discoverable })
        .collect();
    Json(providers)
}

/// `GET /api/providers/{name}/models` — ONE explicit discovery request for
/// one configured provider. `200 {provider, ids}` on success; an empty
/// catalog is `200 {provider, ids: [], note}`; failures are non-2xx with the
/// same fixed-note shape, so the browser can tell "no models" apart from
/// "could not ask". The note is always one of the fixed strings in
/// [`provider_models`] — never an upstream body, URL, or key. `auth =
/// "chatgpt"` providers are never probed (they are listed with
/// `discoverable: false`).
async fn list_provider_models(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> (StatusCode, Json<provider_models::ProviderModelsResponse>) {
    use provider_models::{
        NOTE_BAD_CONFIG, NOTE_EMPTY, NOTE_FAILED, NOTE_UNKNOWN, NOTE_UNSUPPORTED,
        ProviderModelsResponse,
    };

    let account = match state.factory.discovery_provider(&name) {
        Ok(account) => account,
        Err(_) => {
            // A configured provider whose credential/config cannot be
            // resolved is NOT an unknown provider: report it separately
            // (fixed note, no error chain/path) so the picker can tell the
            // user to fix the config instead of hiding the provider.
            let configured = state
                .factory
                .discovery_providers()
                .iter()
                .any(|(provider, _)| provider == &name);
            return if configured {
                (
                    StatusCode::BAD_REQUEST,
                    Json(ProviderModelsResponse::new(
                        name,
                        Vec::new(),
                        Some(NOTE_BAD_CONFIG),
                    )),
                )
            } else {
                (
                    StatusCode::NOT_FOUND,
                    Json(ProviderModelsResponse::new(
                        name,
                        Vec::new(),
                        Some(NOTE_UNKNOWN),
                    )),
                )
            };
        }
    };
    if account.auth.as_deref() == Some("chatgpt") {
        return (
            StatusCode::BAD_REQUEST,
            Json(ProviderModelsResponse::new(
                name,
                Vec::new(),
                Some(NOTE_UNSUPPORTED),
            )),
        );
    }
    // A successfully resolved API-key provider always has a non-empty
    // base_url (config validation); an empty fallback simply fails the
    // bounded request below instead of inventing another wire note.
    let base_url = account.base_url.as_deref().unwrap_or_default();
    match provider_models::fetch_model_ids(base_url, &account.api_key).await {
        Some(ids) if ids.is_empty() => (
            StatusCode::OK,
            Json(ProviderModelsResponse::new(name, ids, Some(NOTE_EMPTY))),
        ),
        Some(ids) => (
            StatusCode::OK,
            Json(ProviderModelsResponse::new(name, ids, None)),
        ),
        None => (
            StatusCode::BAD_GATEWAY,
            Json(ProviderModelsResponse::new(
                name,
                Vec::new(),
                Some(NOTE_FAILED),
            )),
        ),
    }
}

/// `GET`/`POST /api/github/notifications` — GitHub account notifications.
/// Always 200 JSON; enabled by default, `enabled:false` (and zero `gh`
/// invocations) when the server started with global
/// `[github] notifications = false` or `E_AGENT_GITHUB_NOTIFICATIONS=0`. The
/// shared in-memory cache coalesces concurrent requests, walks the whole
/// `all=true&since=...` window page by page, honours GitHub's poll/rate-limit
/// headers, keeps accumulated unread items on failure, and reports a fixed
/// Chinese error summary — never raw `gh` output.
async fn github_notifications_query(
    State(state): State<Arc<AppState>>,
) -> Json<github_notifications::NotificationsResponse> {
    Json(state.github_notifications.query().await)
}

/// `PUT /api/github/notifications` — the explicit manual mark-all-read path
/// (no request body; authentication is required by the router layer). The
/// server chooses the UTC cutoff at click time. A concurrent mark-read
/// coalesces instead of writing twice; a normal walk in flight is waited out
/// first. `205` updates the cache immediately; `202` is reported as
/// `read_pending: true` until a later normal incremental walk observes the
/// same version as read. Automatic paths never call this.
async fn github_notifications_mark_read(
    State(state): State<Arc<AppState>>,
) -> Json<github_notifications::NotificationsResponse> {
    Json(state.github_notifications.mark_read().await)
}

/// `GET /api/provider-quotas` — one balance/quota/error card per configured
/// provider endpoint. Reads the live (possibly hot-reloaded) config, so a new
/// provider appears without a restart, and always answers 200: an upstream
/// failure becomes that provider's `kind:"error"` card.
async fn provider_quotas(State(state): State<Arc<AppState>>) -> Json<crate::quota::ProviderQuotas> {
    let accounts = state
        .factory
        .current_config()
        .map(|config| config.provider_accounts())
        .unwrap_or_default();
    let chatgpt = accounts
        .iter()
        .any(|account| account.auth.as_deref() == Some("chatgpt"))
        .then(|| state.factory.chatgpt_auth().ok())
        .flatten();
    Json(crate::quota::fetch(&accounts, chatgpt).await)
}

#[derive(Debug, Serialize)]
struct PetRuntimeConfig {
    enabled: bool,
    cols: u32,
    rows: u32,
    frame_width: u32,
    frame_height: u32,
    idle_row: u32,
    idle_frames: u32,
    loop_ms: u64,
}

/// `GET /api/pet/config` — live desktop pet settings. This reads the
/// reloadable config on every request, so saving the config switches sprite
/// mode without restarting the server.
async fn pet_config(State(state): State<Arc<AppState>>) -> Json<PetRuntimeConfig> {
    use crate::config::{
        DEFAULT_PET_FRAME_HEIGHT, DEFAULT_PET_FRAME_WIDTH, DEFAULT_PET_IDLE_FRAMES,
        DEFAULT_PET_IDLE_ROW, DEFAULT_PET_LOOP_MS, DEFAULT_PET_SPRITE_COLS,
        DEFAULT_PET_SPRITE_ROWS,
    };

    let pet = state
        .factory
        .current_config()
        .and_then(|config| config.pet().cloned());
    let cols = pet
        .as_ref()
        .and_then(|pet| pet.sprite_cols)
        .unwrap_or(DEFAULT_PET_SPRITE_COLS)
        .max(1);
    let rows = pet
        .as_ref()
        .and_then(|pet| pet.sprite_rows)
        .unwrap_or(DEFAULT_PET_SPRITE_ROWS)
        .max(1);
    Json(PetRuntimeConfig {
        enabled: pet
            .as_ref()
            .and_then(|pet| pet.spritesheet.as_ref())
            .is_some(),
        cols,
        rows,
        frame_width: pet
            .as_ref()
            .and_then(|pet| pet.frame_width)
            .unwrap_or(DEFAULT_PET_FRAME_WIDTH)
            .max(1),
        frame_height: pet
            .as_ref()
            .and_then(|pet| pet.frame_height)
            .unwrap_or(DEFAULT_PET_FRAME_HEIGHT)
            .max(1),
        idle_row: pet
            .as_ref()
            .and_then(|pet| pet.idle_row)
            .unwrap_or(DEFAULT_PET_IDLE_ROW)
            .min(rows - 1),
        idle_frames: pet
            .as_ref()
            .and_then(|pet| pet.idle_frames)
            .unwrap_or(DEFAULT_PET_IDLE_FRAMES)
            .clamp(1, cols),
        loop_ms: pet
            .as_ref()
            .and_then(|pet| pet.loop_ms)
            .unwrap_or(DEFAULT_PET_LOOP_MS)
            .max(1),
    })
}

/// `POST /api/sessions/{id}/model` — switch the session's model at runtime.
///
/// Two mutually exclusive body shapes:
/// - `{"profile": "provider/model", "effort"?: "..."}` — an existing
///   configured profile (the web `/model <profile>` path), resolved against
///   the live config and installed on the runner. `kind` is `"profile"` and
///   the returned `model` is the profile key.
/// - `{"provider": "...", "model": "...", "effort"?: "...",
///   "context_window"?: N}` — a temporary provider/model binding resolved
///   without writing config. `kind` is `"temporary"` and the returned `model`
///   is `provider/model`.
///
/// 200 + `{"ok": true, "model": "...", "kind": "profile"|"temporary"}` on
/// success; 400 for invalid/unknown input; 404 for an unknown session; 409
/// when the session's steering channel is closed (the runner did not admit
/// the switch — no list metadata changes in that case).
async fn session_model(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<ModelBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let session = live(&state, &id)?;
    let effort = parse_model_effort(body.effort.as_deref())?;
    let temporary_requested =
        body.provider.is_some() || body.model.is_some() || body.context_window.is_some();

    if body.profile.is_some() {
        if temporary_requested {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "profile and provider/model are mutually exclusive",
            ));
        }
        let profile = body.profile.as_deref().unwrap_or_default().trim();
        if profile.is_empty() {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "model profile must be provider/model (e.g. chatgpt/sol)",
            ));
        }
        let (configured, context_window) =
            state
                .factory
                .resolve_profile(profile, effort)
                .map_err(|e| {
                    error(
                        StatusCode::BAD_REQUEST,
                        format!("unknown model profile `{profile}`: {e:#}"),
                    )
                })?;
        let name = configured.profile_key();
        if !session
            .handle()
            .try_switch_model(&name, Box::new(configured), context_window, false)
        {
            return Err(error(
                StatusCode::CONFLICT,
                "session is no longer live; cannot switch model",
            ));
        }
        return Ok(Json(serde_json::json!({
            "ok": true,
            "model": name,
            "kind": "profile"
        })));
    }

    if !temporary_requested {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "model profile or provider/model is required",
        ));
    }
    let provider = body
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .ok_or_else(|| {
            error(
                StatusCode::BAD_REQUEST,
                "provider must be a non-empty provider name",
            )
        })?;
    let model_id = body
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .ok_or_else(|| {
            error(
                StatusCode::BAD_REQUEST,
                "model must be a non-empty model id",
            )
        })?;
    if body.context_window == Some(0) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "context_window must be a positive token count",
        ));
    }
    let (configured, context_window) = state
        .factory
        .resolve_temporary_model(provider, model_id, effort, body.context_window)
        .map_err(|_| {
            error(
                StatusCode::BAD_REQUEST,
                "cannot resolve the temporary model",
            )
        })?;
    let display = configured.profile_key();
    if !session
        .handle()
        .try_switch_model(&display, Box::new(configured), context_window, true)
    {
        return Err(error(
            StatusCode::CONFLICT,
            "session is no longer live; cannot switch model",
        ));
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "model": display,
        "kind": "temporary"
    })))
}

/// `POST /api/sessions/{id}/undo` — undo the most recent file operation
/// (`edit_file` / `write_file`) on the workspace it ran on. The undo stack
/// is process-global and session-agnostic; the endpoint lives under the
/// session path only to reuse authentication/routing. 200 + `{"ok": true,
/// "message": "已撤销 write_file: path"}` on success; 404 for an unknown
/// session id; 409 with a Chinese error message when there is nothing to
/// undo or the file has been modified since (never a panic).
async fn session_undo(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    live(&state, &id)?;
    match crate::tools::undo_file_op() {
        Ok(message) => Ok(Json(serde_json::json!({ "ok": true, "message": message }))),
        Err(message) => Err(error(StatusCode::CONFLICT, message)),
    }
}

/// `GET /api/sessions/{id}/goal` — the committed goal snapshot (`null`
/// when none is set / cleared) beside the live continuation projection
/// (`{state, unit, total, remaining, reason}`). 200; 404 for an unknown
/// session.
async fn session_goal_get(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let session = live(&state, &id)?;
    let handle = session.handle();
    Ok(Json(serde_json::json!({
        "goal": handle.goal(),
        "continuation": handle.goal_continuation(),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GoalBody {
    /// "set" (create, human-only) | "pause" | "resume" | "clear" |
    /// "continue" arms the runner-local continuation driver.
    action: String,
    /// Required for `set`.
    objective: Option<String>,
    success_criteria: Option<Vec<String>>,
    /// Optional positive net-new token cap for `continue` (mutually
    /// exclusive with `turns`).
    budget: Option<u64>,
    /// Optional positive automatic-turn cap for `continue` (mutually
    /// exclusive with `budget`).
    turns: Option<u64>,
}

/// `POST /api/sessions/{id}/goal` — human goal mutation, applied by the
/// runner (which re-validates atomically and persists a `GoalUpdated`
/// entry; results/errors fan out over SSE). The `continue` action is the
/// exception: it only arms the live runner's continuation driver and does
/// not mutate or persist the goal. 202 Accepted (async, like prompt/compact);
/// 400/409 for input the runner would reject, 409 when the session is
/// finished or its command channel is closed (the operation could never
/// apply); 404 for an unknown session.
async fn session_goal_post(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<GoalBody>, JsonRejection>,
) -> Result<StatusCode, (StatusCode, String)> {
    // Strict body contract: `deny_unknown_fields` makes misspelled/extra
    // fields a deserialization failure, mapped to a plain 400 (axum's
    // default Json rejection would be 422). The handler never runs, so a
    // rejected body is never queued or applied.
    let Json(body) = body.map_err(|rejection| {
        error(
            StatusCode::BAD_REQUEST,
            format!("invalid goal body: {rejection}"),
        )
    })?;
    let session = live(&state, &id)?;
    let handle = session.handle();
    // A finished/closed session can never apply a goal mutation: reject
    // synchronously instead of a hollow 202 that the runner would drop.
    if matches!(&*handle.status().borrow(), SessionStatus::Finished(_)) {
        return Err(error(
            StatusCode::CONFLICT,
            "session is finished: cannot modify its goal",
        ));
    }
    if body.action == "continue" {
        if body.objective.is_some() || body.success_criteria.is_some() {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "goal continue does not accept objective or success_criteria",
            ));
        }
        if body.budget.is_some() && body.turns.is_some() {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "goal continue accepts either budget or turns, not both",
            ));
        }
        if let Some(0) = body.budget {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "goal continuation budget must be a positive integer",
            ));
        }
        if let Some(0) = body.turns {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "goal continuation turns must be a positive integer",
            ));
        }
        let budget = match (body.budget, body.turns) {
            (Some(tokens), None) => crate::agent::GoalContinuationBudget::Tokens(tokens),
            (None, Some(turns)) => crate::agent::GoalContinuationBudget::Turns(turns),
            _ => crate::agent::GoalContinuationBudget::Unlimited,
        };
        if !handle.continue_goal(budget) {
            return Err(error(
                StatusCode::CONFLICT,
                "session is finished or its command channel is closed: goal continuation not accepted",
            ));
        }
        return Ok(StatusCode::ACCEPTED);
    }
    if body.budget.is_some() || body.turns.is_some() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "budget/turns is only accepted for goal continue",
        ));
    }
    let command = match body.action.as_str() {
        "set" => {
            let objective = body.objective.unwrap_or_default();
            if objective.trim().is_empty() {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    "goal objective must not be empty",
                ));
            }
            // Pre-validate the create rule synchronously; the runner
            // re-checks under the same rule (a race surfaces as an SSE
            // `error` event).
            if let Some(goal) = handle.goal()
                && goal.status != crate::agent::GoalStatus::Completed
            {
                return Err(error(
                    StatusCode::CONFLICT,
                    format!(
                        "session already has a goal (`{}`, status {}): complete or clear it first",
                        goal.id,
                        goal.status.label()
                    ),
                ));
            }
            crate::runner::GoalCommand::Create {
                objective,
                success_criteria: body.success_criteria.unwrap_or_default(),
            }
        }
        "pause" | "resume" | "clear" => {
            if handle.goal().is_none() {
                return Err(error(
                    StatusCode::CONFLICT,
                    "no goal is set for this session",
                ));
            }
            let action = match body.action.as_str() {
                "pause" => crate::agent::GoalAction::Pause,
                "resume" => crate::agent::GoalAction::Resume,
                _ => crate::agent::GoalAction::Clear,
            };
            crate::runner::GoalCommand::Action(action)
        }
        other => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                format!(
                    "unknown goal action `{other}` (known: set, pause, resume, clear, continue)"
                ),
            ));
        }
    };
    // Never a fake 202: if the command could not be queued (channel closed
    // between the status check and the send), report the conflict.
    if !handle.goal_command(command) {
        return Err(error(
            StatusCode::CONFLICT,
            "session is finished or its command channel is closed: goal not accepted",
        ));
    }
    Ok(StatusCode::ACCEPTED)
}

// ----------------------------------------------------------------------
// Session PR/issue links
// ----------------------------------------------------------------------

/// One chip. `label` is the full identity — the tooltip, `unlink_ref`, and the
/// model-facing tool all use it; `short` is what the chip prints: `#27` for a
/// link in the session's OWN repository (that session's `origin` already says
/// which repository it is), `EE#27` when the link's repository carries a
/// `[ref_abbr]` name. The full repository name therefore stays in `label` —
/// the popover and the `title` keep it — and the abbreviation only ever
/// replaces the `owner/repo` prefix of the printed text.
#[derive(Serialize)]
struct RefChip {
    kind: String,
    url: String,
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    short: Option<String>,
}

/// One session's link list. `supported: false` is the JSONL answer — never
/// an empty list pretending the backend worked.
#[derive(Serialize)]
struct SessionLinksView {
    supported: bool,
    refs: Vec<RefChip>,
}

/// Chips for one session's rows: shorten the links that point at the session's
/// own repository (`#27`) or at a repository that has a `[ref_abbr]` name
/// (`EE#27`). An unresolvable origin shortens nothing — "same repository" is a
/// claim that needs evidence.
async fn ref_chips(
    workspace: Option<&std::path::Path>,
    refs: Vec<crate::session_store::SessionRef>,
    abbr: &crate::config::RefAbbr,
) -> Vec<RefChip> {
    let own = crate::tools::link_ref::origin_repo(workspace).await;
    refs.into_iter()
        .map(|link| RefChip {
            short: crate::link_status::ref_short(&link.kind, &link.url, own.as_deref(), abbr),
            kind: link.kind,
            url: link.url,
            label: link.label,
        })
        .collect()
}

/// The store that owns one session's rows: its live store when the session
/// is running, otherwise the workspace-scoped meta store (the `session_refs`
/// methods take the session id explicitly).
async fn session_links_store(
    state: &AppState,
    id: &str,
) -> Result<SessionStore, (StatusCode, String)> {
    match live(state, id) {
        Ok(SessionRef::Live(session)) => Ok(session.store.clone()),
        Ok(SessionRef::Subagent { entry, .. }) => Ok(entry.store.clone()),
        Err(_) => meta_store(state)
            .await
            .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))),
    }
}

/// `GET /api/sessions/{id}/refs` — the session's chips in the backend's
/// stable link order (see `SessionStore::list_refs`).
async fn session_links(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionLinksView>, (StatusCode, String)> {
    let store = session_links_store(&state, &id).await?;
    if !store.supports_session_refs() {
        return Ok(Json(SessionLinksView {
            supported: false,
            refs: Vec::new(),
        }));
    }
    let refs = store
        .list_refs(state.factory.root(), &id)
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    let workspace = session_git_workspace(&state, live(&state, &id).ok().as_ref());
    let abbr = state.factory.ref_abbr().snapshot();
    Ok(Json(SessionLinksView {
        supported: true,
        refs: ref_chips(workspace.as_deref(), refs, &abbr).await,
    }))
}

/// One workspace's answer: the ids of the sessions whose stored link is that
/// GitHub object. `supported: false` is the JSONL answer — never an empty list
/// pretending the query ran.
#[derive(Serialize)]
struct RefSearchView {
    supported: bool,
    sessions: Vec<String>,
}

#[derive(Deserialize)]
struct RefSearchQuery {
    #[serde(default)]
    number: Option<String>,
}

/// `GET /api/refs/search?number=29` — which sessions of THIS workspace link
/// pull request or issue 29. Read-only: it is the sidebar filter's number
/// union, so it never writes, migrates or polls.
///
/// The number is validated here rather than by the extractor's type: a junk
/// value must be a 400 with a reason, and `0` is not a GitHub object.
async fn refs_search(
    State(state): State<Arc<AppState>>,
    Query(query): Query<RefSearchQuery>,
) -> Result<Json<RefSearchView>, (StatusCode, String)> {
    let raw = query
        .number
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .ok_or_else(|| {
            error(
                StatusCode::BAD_REQUEST,
                "`number` is required, e.g. /api/refs/search?number=29".to_owned(),
            )
        })?;
    let number = raw
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0)
        .ok_or_else(|| {
            error(
                StatusCode::BAD_REQUEST,
                format!("`number` must be a positive integer, not {raw:?}"),
            )
        })?;
    let store = meta_store(&state)
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    if !store.supports_session_refs() {
        return Ok(Json(RefSearchView {
            supported: false,
            sessions: Vec::new(),
        }));
    }
    let sessions = store
        .sessions_linking(state.factory.root(), number)
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    Ok(Json(RefSearchView {
        supported: true,
        sessions,
    }))
}

/// One session's link statuses, keyed by the stored URL (the identity the
/// frontend already holds). `supported: false` is the JSONL answer.
#[derive(Serialize)]
struct SessionLinkStatusView {
    supported: bool,
    statuses: std::collections::BTreeMap<String, crate::link_status::LinkStatus>,
}

/// `GET /api/sessions/{id}/refs/status` returns the last known observations.
/// Only `refresh=1` may contact GitHub. `cache_only=1` always wins.
/// The default response includes the age of the sidebar's last known
/// observation and any stop reason, even when the cached state is stale.
///
/// A link GitHub cannot be asked about (another forge, a plain link, a fetch
/// that failed) stays listed: a PR/issue reports `unknown`, and a plain link
/// has no status entry at all. A link this process has never observed has no
/// entry in `cache_only` mode either — no state and no age, never an invented
/// `0`.
#[derive(Deserialize, Default)]
struct LinkStatusQuery {
    /// `refresh=1` bypasses the 60-second chip cache; it is only used by the
    /// explicit per-link retry and the header's refresh-all action.
    #[serde(default)]
    refresh: Option<String>,
    /// `cache_only=1` forbids gh even when `refresh=1` is also set.
    #[serde(default)]
    cache_only: Option<String>,
    /// Limit a refresh to one stored URL (the popover retry).
    #[serde(default)]
    url: Option<String>,
}

async fn session_link_statuses(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<LinkStatusQuery>,
) -> Result<Json<SessionLinkStatusView>, (StatusCode, String)> {
    let store = session_links_store(&state, &id).await?;
    let mut statuses = std::collections::BTreeMap::new();
    if !store.supports_session_refs() {
        return Ok(Json(SessionLinkStatusView {
            supported: false,
            statuses,
        }));
    }
    let refs = store
        .list_refs(state.factory.root(), &id)
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    // Older clients issue an unqualified GET on open. Only the literal
    // `refresh=1` opts in, and the cache-only override always wins.
    let cache_only = query.refresh.as_deref() != Some("1")
        || query
            .cache_only
            .as_deref()
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    let now = std::time::Instant::now();
    // One fetch per distinct stored URL, even if a backend ever returns the
    // same identity twice. A per-link retry only looks at that URL.
    let mut seen = std::collections::HashSet::new();
    for link in &refs {
        if query.url.as_deref().is_some_and(|url| url != link.url) {
            continue;
        }
        if !seen.insert(link.url.clone()) {
            continue;
        }
        if cache_only {
            // The sidebar's reader, verbatim: the last known observation and
            // its age, no `gh` anywhere near it. A link this process holds no
            // observation for stays ABSENT (no state, no age) — the sidebar
            // paints its empty ring for it, and a made-up `0` here would
            // claim an observation nobody made. A plain link never has one.
            //
            let stopped = crate::link_status::watch_stopped(&link.kind, &link.url);
            match crate::link_status::last_known_status(&link.kind, &link.url) {
                Some((mut status, age)) => {
                    status.state_age_secs = Some(age);
                    status.watching = stopped.map(|_| crate::link_status::WATCHING_STOPPED);
                    status.reason = stopped.map(str::to_owned);
                    statuses.insert(link.url.clone(), status);
                }
                // A stopped link with no observation in this process is still
                // reported: dropping the entry would let the next whole-table
                // replacement forget that the watch gave up.
                None => {
                    if let Some(reason) = stopped {
                        let mut status = crate::link_status::LinkStatus::unreadable(reason);
                        status.watching = Some(crate::link_status::WATCHING_STOPPED);
                        status.reason = Some(reason.to_owned());
                        statuses.insert(link.url.clone(), status);
                    }
                }
            }
            continue;
        }
        match crate::link_status::target(&link.kind, &link.url) {
            Some(target) => {
                let status =
                    crate::link_status::refresh(crate::link_status::cache(), &target, now).await;
                statuses.insert(link.url.clone(), status);
            }
            // A plain link has no state; a PR/issue we cannot ask GitHub
            // about is `unknown`, never a guess.
            None if link.kind != "link" => {
                statuses.insert(link.url.clone(), crate::link_status::LinkStatus::unknown());
            }
            None => {}
        }
    }
    Ok(Json(SessionLinkStatusView {
        supported: true,
        statuses,
    }))
}

/// One link, named one way: `number` or `url`. `deny_unknown_fields` because
/// an old client posting `{"kind":"link","url":…}` would otherwise have its
/// `kind` silently dropped — and be added as something else entirely.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkBody {
    #[serde(default)]
    number: Option<u64>,
    #[serde(default)]
    url: Option<String>,
}

/// The directory Git is read from for one session's links: a live main
/// session works in the workspace root, a live subagent in its own `cwd`.
/// A historical session has no known workspace, so `None` makes the number
/// form require a full URL instead of resolving someone else's `origin`.
fn session_git_workspace(state: &AppState, live: Option<&SessionRef>) -> Option<PathBuf> {
    match live {
        Some(SessionRef::Live(_)) => Some(state.factory.root().to_path_buf()),
        Some(SessionRef::Subagent { entry, .. }) => Some(PathBuf::from(entry.cwd.as_str())),
        None => None,
    }
}

/// `POST /api/sessions/{id}/refs` — add one link. The body is ONE selector:
/// a `number` (`27` or `#27`), resolved through the session's own workspace
/// `origin`, or a `url`. There is no `kind`: a number's kind is DETECTED (one
/// repository shares a number space between issues and pull requests, so
/// GitHub is asked which one that number is — see
/// `link_ref::resolve_bare_number`), and a URL's kind comes from its own path
/// (a GitHub pull/issue URL is that object, everything else is a plain link).
///
/// A number GitHub cannot answer for — not found, or the lookup could not run
/// — is an error and NOTHING is stored: a guessed kind would file a row, a
/// chip and a watch against the wrong object.
async fn add_session_link(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<LinkBody>, JsonRejection>,
) -> Result<Json<SessionLinksView>, (StatusCode, String)> {
    let Json(body) = body.map_err(|rejection| match &rejection {
        // A body that IS JSON but not this shape (an unknown field, e.g. a
        // stale `kind`), or not JSON at all, becomes the actionable 400 that
        // names the accepted shapes — never axum's bare 422.
        JsonRejection::JsonDataError(_) | JsonRejection::JsonSyntaxError(_) => error(
            StatusCode::BAD_REQUEST,
            format!(
                "send one link: {{\"number\": 27}} or {{\"url\": \"https://…\"}} — {}",
                rejection.body_text()
            ),
        ),
        // Every other rejection keeps the extractor's own answer: a missing
        // or wrong `Content-Type` is a 415 and an oversized body a 413.
        // Rewriting those to 400 would lose what actually went wrong.
        other => error(other.status(), other.body_text()),
    })?;
    let store = session_links_store(&state, &id).await?;
    // Backend support comes first: on JSONL a number form must report the
    // unsupported backend, never a git-resolution failure.
    if !store.supports_session_refs() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            crate::session_store::SESSION_REFS_UNSUPPORTED.to_owned(),
        ));
    }
    let root = state.factory.root();
    let session = live(&state, &id).ok();
    // No "does this session exist?" precondition: a link is a row keyed by
    // (workspace, session, url), and the storage primitive needs no metadata
    // row to hold one. Requiring `sessions` metadata here refused exactly the
    // sessions that never write it (a session id created by another client, a
    // session store copied to a new root) while buying nothing — the row can
    // only be read back by naming the same id. What a session cannot do is
    // resolve a bare NUMBER without a live handle: there is no known
    // workspace, so `session_git_workspace` stays `None` and the number form
    // asks for a full URL instead of guessing a repository.
    let workspace = session_git_workspace(&state, session.as_ref());
    let (kind, url) = match (body.number, body.url) {
        // A number: detected, never assumed — a 400 when GitHub will not say
        // what it is (nothing is stored), and a 400 naming repo and number
        // when it does not exist.
        (Some(number), None) => {
            // `0` is not a link either (GitHub numbers from 1), and the answer
            // names the accepted forms like every other refusal here.
            if number == 0 {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    "send `number` (a positive integer, 27 or #27) or `url`".to_owned(),
                ));
            }
            let resolved =
                crate::tools::link_ref::resolve_bare_number(workspace.as_deref(), number, None)
                    .await
                    .map_err(|e| error(StatusCode::BAD_REQUEST, e))?;
            (resolved.kind.to_owned(), resolved.url)
        }
        // A URL: ONE classifier decides both its kind and its stored form,
        // the same call the tool makes, so the two paths cannot disagree. Its
        // refusals name the accepted forms, exactly like the tool's.
        (None, Some(url)) => {
            let (kind, url) = crate::session_store::canonical_ref_object(&url).map_err(|why| {
                error(
                    StatusCode::BAD_REQUEST,
                    format!("send `number` (27 or #27) or `url` — {why}"),
                )
            })?;
            (kind.to_owned(), url)
        }
        _ => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "provide `number` (27) or `url`".to_owned(),
            ));
        }
    };
    // As in the tool path, adding the resolved URL is a local write.
    let refs = store
        .add_ref(root, &id, &kind, &url)
        .await
        .map_err(|e| error(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    let abbr = state.factory.ref_abbr().snapshot();
    Ok(Json(SessionLinksView {
        supported: true,
        refs: ref_chips(workspace.as_deref(), refs, &abbr).await,
    }))
}

#[derive(Deserialize)]
struct LinkQuery {
    url: String,
}

/// DELETE on `/api/sessions/{id}/refs?url=…` — remove one exact link. The URL is
/// the stored identity, so the kind is read off the URL's own path for the
/// status cache, never taken from the caller.
async fn remove_session_link(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<LinkQuery>,
) -> Result<Json<SessionLinksView>, (StatusCode, String)> {
    let store = session_links_store(&state, &id).await?;
    // Only a row that was ACTUALLY removed may drop a cached status, and it
    // drops it under the kind and canonical URL the STORE held: another
    // session's DELETE of a URL it does not own must not evict anything.
    let (removed, refs) = store
        .remove_ref(state.factory.root(), &id, &query.url)
        .await
        .map_err(|e| error(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    if let Some(removed) = &removed {
        crate::link_status::forget(&id, &removed.kind, &removed.url);
    }
    let workspace = session_git_workspace(&state, live(&state, &id).ok().as_ref());
    let abbr = state.factory.ref_abbr().snapshot();
    Ok(Json(SessionLinksView {
        supported: true,
        refs: ref_chips(workspace.as_deref(), refs, &abbr).await,
    }))
}

/// One wake's answer. `state` is exactly one of `woken`, `nothing` and
/// `rate-limited`; `until` (epoch seconds) names the reset a rate-limited
/// watcher may not poll before, and belongs to that state only.
#[derive(Serialize)]
struct RefWatchWakeView {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<i64>,
}

/// `POST /api/sessions/{id}/refs/watch` requests one manual PR/issue check.
/// It never bypasses a rate limit:
/// while a `403`/`429` window is in force the watcher issues no request and
/// reports the reset instead. 202 with what the wake did, 409 when the session
/// is not live or has no watcher to wake (a subagent, a closed session).
async fn wake_session_refs(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    // The wake is served at the runner's next intake point, so a session in a
    // long turn may take a while to answer. Never hang the request on it.
    const ANSWER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
    let conflict = |message: String| {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response()
    };
    let answer = match live(&state, &id) {
        Ok(SessionRef::Live(session)) => match session.handle.watch_refs_now() {
            Ok(answer) => answer,
            Err(_) => return conflict(format!("session {id} is not live")),
        },
        // Only the main session starts a watcher: a live subagent has nothing
        // to wake, and saying so is better than a hollow 202.
        Ok(SessionRef::Subagent { .. }) => {
            return conflict(format!("session {id} has no ref watcher"));
        }
        Err(_) => return conflict(format!("session {id} is not live")),
    };
    let Ok(answered) = tokio::time::timeout(ANSWER_WAIT, answer).await else {
        return conflict(format!("session {id} did not answer the wake"));
    };
    let Ok(Some(wake)) = answered else {
        // A dropped reply is the runner's answer "no watcher".
        return conflict(format!("session {id} has no ref watcher"));
    };
    let view = match wake {
        crate::ref_watch::Wake::Polled => RefWatchWakeView {
            state: "woken",
            until: None,
        },
        crate::ref_watch::Wake::Nothing => RefWatchWakeView {
            state: "nothing",
            until: None,
        },
        crate::ref_watch::Wake::RateLimited { until } => RefWatchWakeView {
            state: "rate-limited",
            until,
        },
    };
    (StatusCode::ACCEPTED, Json(view)).into_response()
}

/// Cap for user-assigned session titles: longer titles are truncated
/// (chars, so multi-byte text is preserved), never rejected with 400 —
/// the simplest contract, per the manual-naming design.
const TITLE_MAX_CHARS: usize = 200;

#[derive(Deserialize)]
struct TitleBody {
    /// The frontend sends `JSON.stringify({ title })`.
    title: String,
}

/// `PUT /api/sessions/{id}/title` — rename a session. Body
/// `{"title": "..."}`; empty/whitespace clears the title (stored NULL),
/// longer titles are truncated to [`TITLE_MAX_CHARS`]. Works for live
/// sessions and live subagents (via their session-bound store — a built
/// session always has a metadata row, `build` → `create_meta`) and
/// historical sessions (via the workspace-scoped `meta_store`, so a rename
/// survives the session leaving the registry). 404 when the id is neither
/// live nor present in the metadata table.
async fn session_title(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<TitleBody>,
) -> Result<StatusCode, (StatusCode, String)> {
    let trimmed = body.title.trim();
    let title = if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(TITLE_MAX_CHARS).collect::<String>())
    };
    let root = state.factory.root();
    let store = match live(&state, &id) {
        Ok(SessionRef::Live(session)) => session.store.clone(),
        // A live subagent's own store is bound to its session id, so the
        // rename lands on the same rows the meta_store fallback would use.
        Ok(SessionRef::Subagent { entry, .. }) => entry.store.clone(),
        Err(_) => {
            let historical = {
                let store = meta_store(&state)
                    .await
                    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
                store
                    .list_meta(root)
                    .await
                    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?
            };
            if !historical.iter().any(|m| m.session_id == id) {
                return Err(error(
                    StatusCode::NOT_FOUND,
                    format!("session {id} not found"),
                ));
            }
            meta_store(&state)
                .await
                .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?
        }
    };
    store
        .set_title(root, &id, title.as_deref())
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct PinBody {
    /// The frontend sends `JSON.stringify({ pinned })`.
    pinned: bool,
}

/// `PUT /api/sessions/{id}/pin` — pin or unpin a session. Body
/// `{"pinned": true|false}`; one endpoint toggles both directions. Works
/// for live sessions and live subagents (via their session-bound store —
/// a built session always has a metadata row, `build` → `create_meta`) and
/// historical sessions (via the workspace-scoped `meta_store`, so a pin
/// survives the session leaving the registry). 404 when the id is neither
/// live nor present in the metadata table.
async fn session_pin(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<PinBody>,
) -> Result<StatusCode, (StatusCode, String)> {
    let root = state.factory.root();
    let store = match live(&state, &id) {
        Ok(SessionRef::Live(session)) => session.store.clone(),
        Ok(SessionRef::Subagent { entry, .. }) => entry.store.clone(),
        Err(_) => {
            let historical = {
                let store = meta_store(&state)
                    .await
                    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
                store
                    .list_meta(root)
                    .await
                    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?
            };
            if !historical.iter().any(|m| m.session_id == id) {
                return Err(error(
                    StatusCode::NOT_FOUND,
                    format!("session {id} not found"),
                ));
            }
            meta_store(&state)
                .await
                .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?
        }
    };
    store
        .set_pinned(root, &id, body.pinned)
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct ArchiveBody {
    /// The frontend sends `JSON.stringify({ archived })`.
    archived: bool,
}

/// `PUT /api/sessions/{id}/archive` — archive or restore a session. Body
/// `{"archived": true|false}`; one endpoint toggles both directions. Works
/// for live sessions and live subagents (via their session-bound store —
/// a built session always has a metadata row, `build` → `create_meta`) and
/// historical sessions (via the workspace-scoped `meta_store`, so an
/// archive survives the session leaving the registry). 404 when the id is
/// neither live nor present in the metadata table.
async fn session_archive(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<ArchiveBody>,
) -> Result<StatusCode, (StatusCode, String)> {
    let root = state.factory.root();
    let store = match live(&state, &id) {
        Ok(SessionRef::Live(session)) => session.store.clone(),
        Ok(SessionRef::Subagent { entry, .. }) => entry.store.clone(),
        Err(_) => {
            let historical = {
                let store = meta_store(&state)
                    .await
                    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
                store
                    .list_meta(root)
                    .await
                    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?
            };
            if !historical.iter().any(|m| m.session_id == id) {
                return Err(error(
                    StatusCode::NOT_FOUND,
                    format!("session {id} not found"),
                ));
            }
            meta_store(&state)
                .await
                .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?
        }
    };
    store
        .set_archived(root, &id, body.archived)
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Background tasks
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// `GET /api/tasks` — one flat snapshot of every running background task
/// across all live sessions (bash and delegate). Task ids are only unique
/// per session, so each entry carries its `session_id`; the list is sorted
/// by `(session_id, id)` for a stable render across registry iteration
/// order (the registry is a HashMap). Delegate entries additionally carry
/// `subagent_session_id` so clients can jump straight to the subagent's
/// transcript without label matching.
async fn list_tasks(State(state): State<Arc<AppState>>) -> Json<Vec<TaskMeta>> {
    let mut tasks: Vec<TaskMeta> = Vec::new();
    for (session_id, session) in state.registry.list() {
        for info in session.background.running() {
            // The registry is authoritative: bash sets its command at
            // registration; delegates have none.
            let meta = task_meta(&session_id, info);
            tasks.push(meta);
        }
    }
    tasks.sort_by(|a, b| (&a.session_id, a.id).cmp(&(&b.session_id, b.id)));
    Json(tasks)
}

/// `GET /api/tasks/finished` — the most recent finished background tasks
/// across all sessions, newest first, read from the durable
/// `session_entries` rows (`entry_kind='background_completion'`) — the
/// ONLY authoritative record, exactly like the live `/api/tasks` snapshot
/// stays registry-backed. Each entry carries its trace metadata
/// (label/kind/status/exit_code/signal/duration/started_at) plus its
/// session id and seq (the seq relates it to the session's other entries
/// for turn reconstruction; `finished_at` is the row's event_time).
/// Sorted newest-first with a sane limit (100). JSONL workspaces return an
/// empty list (no `session_entries` table — same limitation as
/// `usage_summary`).
const FINISHED_TASKS_LIMIT: usize = 100;

async fn finished_tasks(State(state): State<Arc<AppState>>) -> Json<Vec<FinishedTask>> {
    let root = state.factory.root();
    match async {
        let store = meta_store(&state).await?;
        store.finished_tasks(root, FINISHED_TASKS_LIMIT).await
    }
    .await
    {
        Ok(tasks) => Json(tasks),
        Err(error) => {
            tracing::warn!("e-agent: cannot query finished background tasks: {error:#}");
            Json(Vec::new())
        }
    }
}
/// DELETE on `/api/sessions/{id}/tasks/{task_id}` — cancel one running
/// background task. 204 when cancelled; 404 for an unknown session or an
/// unknown task id in that session.
async fn cancel_task(
    State(state): State<Arc<AppState>>,
    Path((id, task_id)): Path<(String, u64)>,
) -> Result<StatusCode, (StatusCode, String)> {
    let session = live(&state, &id)?;
    let SessionRef::Live(session) = session else {
        // A subagent's background tasks live in its parent's registry and
        // are addressed by the parent's session id; a subagent id has no
        // task registry of its own.
        return Err(error(
            StatusCode::NOT_FOUND,
            format!("session {id} has no background task registry"),
        ));
    };
    match session
        .background
        .cancel_with_source(task_id, CancellationSource::User)
    {
        Some(_) => Ok(StatusCode::NO_CONTENT),
        None => Err(error(
            StatusCode::NOT_FOUND,
            format!("task {task_id} not found in session {id}"),
        )),
    }
}

/// Optional `?offset=` for the background-task output endpoint: a byte
/// offset into the spool (default 0 = the full output).
#[derive(serde::Deserialize)]
struct TaskOutputQuery {
    offset: Option<usize>,
}

/// `GET /api/sessions/{id}/tasks/{task_id}/output` — the captured output of
/// one running background bash task as `text/plain` (lossy UTF-8). Unlike
/// `/api/tasks`' 2000-char output tail this is the untruncated full spool
/// (keep-first capped at 16 MiB), so the frontend can poll it while a task
/// streams. `?offset=` resumes at a byte offset instead of re-sending the
/// whole spool, and the `x-spool-offset` / `x-spool-total` /
/// `x-spool-truncated` response headers report the served start, the spool
/// size, and whether the keep-first cap was hit. `Cache-Control: no-cache`
/// keeps polling honest (the global API middleware upgrades it to
/// `no-store` on the wire). 404 for an unknown session, a subagent session
/// (its tasks live in the parent's registry), or a task with no output
/// spool (delegate tasks).
async fn task_output(
    State(state): State<Arc<AppState>>,
    Path((id, task_id)): Path<(String, u64)>,
    Query(query): Query<TaskOutputQuery>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let session = live(&state, &id)?;
    let SessionRef::Live(session) = session else {
        // A subagent's background tasks live in its parent's registry and
        // are addressed by the parent's session id; a subagent id has no
        // task registry of its own.
        return Err(error(
            StatusCode::NOT_FOUND,
            format!("session {id} has no background task registry"),
        ));
    };
    let spool = session.background.spool(task_id).ok_or_else(|| {
        error(
            StatusCode::NOT_FOUND,
            format!("task {task_id} not found in session {id}"),
        )
    })?;
    // One snapshot drives both the delta and `x-spool-total`, so the next
    // requested offset always matches the bytes this response carried (a
    // separate `len()` could report fewer bytes than the clone contains,
    // making the client re-fetch an already rendered tail).
    let bytes = spool.bytes();
    let total = bytes.len();
    let truncated = spool.truncated();
    let offset = query.offset.unwrap_or(0).min(total);
    let body = if offset >= total {
        String::new() // no new data: every byte was already served
    } else {
        String::from_utf8_lossy(&bytes[offset..]).into_owned()
    };
    let count_header = |value: usize| {
        value
            .to_string()
            .parse::<header::HeaderValue>()
            .expect("usize digits are a valid header value")
    };
    Ok((
        [
            (
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-cache"),
            ),
            (
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (
                header::HeaderName::from_static("x-spool-offset"),
                count_header(offset),
            ),
            (
                header::HeaderName::from_static("x-spool-total"),
                count_header(total),
            ),
            (
                header::HeaderName::from_static("x-spool-truncated"),
                header::HeaderValue::from_static(if truncated { "true" } else { "false" }),
            ),
        ],
        body,
    ))
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Images
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// Maximum bytes served from a configured pet sprite sheet. The path is
/// trusted config (never request input), but the cap prevents accidental or
/// maliciously replaced files from becoming unbounded responses.
const PET_SPRITE_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// `GET /api/pet/sprite` — serve only the live config's sprite-sheet path.
/// Missing/unreadable files, disallowed extensions, and oversized files are
/// deliberately indistinguishable as 404; the sprite-only UI remains hidden.
async fn serve_pet_sprite(
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    use std::io::Read;

    let path = state
        .factory
        .current_config()
        .and_then(|config| config.pet().and_then(|pet| pet.spritesheet.clone()))
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "pet sprite is not configured"))?;
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            error(
                StatusCode::NOT_FOUND,
                "pet sprite has unsupported extension",
            )
        })?;
    let mime = match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => {
            return Err(error(
                StatusCode::NOT_FOUND,
                "pet sprite has unsupported extension",
            ));
        }
    };
    let file = std::fs::File::open(&path)
        .map_err(|_| error(StatusCode::NOT_FOUND, "pet sprite is unavailable"))?;
    if file
        .metadata()
        .map(|metadata| metadata.len() > PET_SPRITE_MAX_BYTES)
        .unwrap_or(true)
    {
        return Err(error(
            StatusCode::NOT_FOUND,
            "pet sprite exceeds size limit",
        ));
    }
    let mut bytes = Vec::new();
    file.take(PET_SPRITE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| error(StatusCode::NOT_FOUND, "pet sprite is unreadable"))?;
    if bytes.len() as u64 > PET_SPRITE_MAX_BYTES {
        return Err(error(
            StatusCode::NOT_FOUND,
            "pet sprite exceeds size limit",
        ));
    }
    Ok(([(header::CONTENT_TYPE, mime)], bytes))
}

/// `GET /api/images/{hash}` 的查询参数：可选 `mime`（前端把
/// [`crate::agent::ImagePart`] 的 mime 带回；白名单之外一律回退
/// `application/octet-stream`）。
#[derive(Deserialize)]
pub struct ImageParams {
    pub mime: Option<String>,
}

/// MIME 白名单：与 [`crate::agent::image_mime_from_extension`] 的产出集合
/// 一致（read_image 的 marker 只会带这四种），杜绝把任意字符串写进
/// Content-Type header（header 注入面）。
const IMAGE_MIME_WHITELIST: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// `GET /api/images/{hash}` — 内容寻址图片存取：返回 `read_image` 存入全局
/// image store 的图片字节（`<image store>/<hash>`，见
/// [`crate::agent::image_store_dir`]）。会话数据只存 `hash + mime`（无字节），
/// 前端渲染 `<img>` 时通过本端点取回字节。
///
/// 安全：`hash` 必须是 64 位小写十六进制（SHA-256 hex——文件名即 hash，
/// 内容寻址，无路径拼接；格式校验杜绝路径穿越 / 畸形文件名）；文件不存在
/// 404。认证与其它 `/api/*` 一致（require_auth）；`<img>` 标签无法带
/// Authorization header，前端用 `?token=`（authorized 支持 query token）。
async fn serve_image(
    Path(hash): Path<String>,
    Query(params): Query<ImageParams>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    // [0-9a-f]{64}：仅小写 hex（image_sha256 的产出格式）。大写或含其它
    // 字符一律 400。
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(error(StatusCode::BAD_REQUEST, "invalid image hash"));
    }
    let Some(store) = crate::agent::image_store_dir() else {
        return Err(error(StatusCode::NOT_FOUND, "image store not configured"));
    };
    let Some(bytes) = crate::agent::load_image_bytes(Some(&store), &hash) else {
        return Err(error(
            StatusCode::NOT_FOUND,
            format!("image {hash} not found"),
        ));
    };
    // 内容寻址文件写入时已受 IMAGE_MAX_BYTES 限制；此处防御性兜底。
    if bytes.len() > crate::agent::IMAGE_MAX_BYTES {
        return Err(error(StatusCode::NOT_FOUND, "image exceeds size limit"));
    }
    let mime = params
        .mime
        .filter(|m| IMAGE_MIME_WHITELIST.contains(&m.as_str()))
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    Ok(([(header::CONTENT_TYPE, mime)], bytes))
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// History
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// `GET /api/sessions/{id}/history` query parameters, both optional:
/// omit `before_seq` for the head segment, or pass the previous response's
/// `next_before_seq` to page further back. `limit` bounds the page: for the
/// head segment it returns the newest `limit` entries with a cursor at the
/// truncation point (feed it back as `before_seq` to fetch the cut-off
/// older part of the head); for older pages it is passed to the backend
/// for intra-segment paging (~`limit` entries per request, cursor = next
/// older page).
#[derive(Deserialize)]
pub struct HistoryParams {
    pub before_seq: Option<i64>,
    /// Set when the previous response's `next_older_session` named a fork
    /// ANCESTOR: those older rows live in that session's store, so the cursor
    /// is read there instead of against this session's own rows.
    pub before_session: Option<String>,
    pub limit: Option<usize>,
}

/// One history page: a compaction segment (or an intra-segment slice of
/// it) of [`SessionEntry`] values plus the cursor for the next older page.
/// `next_before_seq` is `Some` when older entries exist (feed it back as
/// `before_seq`), `None` when this was the oldest segment, the oldest page
/// was reached, or the session has no compaction at all.
#[derive(Serialize)]
pub struct HistoryResponse {
    pub entries: Vec<SessionEntry>,
    pub locations: Vec<Option<crate::session_store::WebEntryLocation>>,
    pub next_before_seq: Option<i64>,
    /// Session that owns `next_before_seq` when the next older page lives in
    /// a zero-copy fork's ancestor (feed it back as `before_session`). Omitted
    /// from the wire when there is none, so an ordinary session's response
    /// shape is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_older_session: Option<String>,
}

#[derive(Deserialize)]
struct EventsParams {
    view: Option<String>,
}

/// One atomic runner-owned web bootstrap, delivered as the first event on
/// `/events?view=web`. `entries` are durable SessionEntry history; replay is
/// only the presentation bridge after the frozen head.
#[derive(Serialize)]
struct WebBootstrap {
    entries: Vec<SessionEntry>,
    locations: Vec<Option<crate::session_store::WebEntryLocation>>,
    next_before_seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_older_session: Option<String>,
    replay: Vec<crate::runner::WebReplayEvent>,
    usage: Option<crate::agent::AgentEvent>,
    usage_pre_compaction: bool,
}

/// `GET /api/sessions/{id}/history` — the frontend's initial-render path.
/// Returns the head segment widened to the contiguous seq interval that starts
/// right after the PREVIOUS compaction (so the original pre-compaction rows are
/// displayed, never reconstructed from the compaction's provider-projection
/// `retained` tail), or the entries immediately older than `before_seq` when
/// paging (whole segment with no `limit`, or an intra-segment page of `limit`
/// entries with one). `next_before_seq` is the cursor for the next older page
/// (feed it back to page further back); `null` means the oldest segment/page or
/// no compaction.
///
/// Resolution: the live registry (and live subagent registries) first, then
/// a historical fallback — a registry miss connects a store directly by id
/// so historical sessions and finished subagents (transcripts persisted in
/// the jsonl file / greptime table) are viewable without resuming them
/// first (resuming a finished subagent is meaningless, but its history
/// must stay readable). This mirrors the `btw`/`title`/`pin` "live first,
/// then historical" pattern. 404 is only returned when the transcript
/// truly does not exist: the connected store loads empty (or the id can
/// never exist, e.g. an invalid session name). The SSE events endpoint is
/// intentionally unchanged — streaming needs a live runner, so historical
/// sessions keep 404 there; the frontend only connects SSE after a resume.
async fn session_history(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<HistoryParams>,
) -> Result<Json<HistoryResponse>, (StatusCode, String)> {
    let root = state.factory.root();
    if params
        .limit
        .is_some_and(|limit| limit == 0 || (limit as u64) > i64::MAX as u64)
    {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "limit must be between 1 and i64::MAX",
        ));
    }
    // Live path: both variants carry a session-bound store — the live
    // registry session owns one, and a subagent's `SessionEntry` carries
    // its own (connected at spawn time) — so history reads the same rows
    // the session itself persists to, with no per-request store connect.
    // Historical fallback (registry miss): connect a store by id and read
    // the same rows the live path would; a truly unknown id leaves the
    // store empty → 404, and ids that can never exist (invalid session
    // name) also 404, keeping the previous registry-miss semantics.
    let (store, historical) = resolve_session_store(&state, &id, false).await?;
    let page = match params.before_seq {
        None => {
            let page = store
                .load_head_page_located(root, &id, params.limit)
                .await
                .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
            if historical && page.entries.is_empty() {
                return Err(error(
                    StatusCode::NOT_FOUND,
                    format!("session {id} not found"),
                ));
            }
            page
        }
        Some(before_seq) => {
            // A fork's inherited history pages in the session that PHYSICALLY
            // stores those rows; the numeric cursor is that session's, never
            // this one's.
            // Always page through the fork-aware route: the cursor belongs to
            // the session that named it (the child itself, or an ancestor), and
            // a zero-copy child's own physical start continues through ITS
            // marker. An ordinary session behaves exactly like `load_older`.
            let owner = params.before_session.as_deref().unwrap_or(&id);
            let page = store
                .load_fork_older_located(root, owner, before_seq, params.limit)
                .await
                .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
            if historical && page.entries.is_empty() {
                let count = store
                    .count_entries(root, &id)
                    .await
                    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
                if count == 0 {
                    return Err(error(
                        StatusCode::NOT_FOUND,
                        format!("session {id} not found"),
                    ));
                }
            }
            page
        }
    };
    Ok(Json(HistoryResponse {
        entries: page.entries,
        locations: page
            .locations
            .iter()
            .map(|location| location.as_ref().map(Into::into))
            .collect(),
        next_before_seq: page.next_before_seq,
        next_older_session: page.next_older_session,
    }))
}

/// Resolve a session to a transcript store: the live registry first, then
/// every live session's subagent registry, then a direct store connect for
/// historical sessions (404 when the transcript truly does not exist).
/// Shared by `session_history` and the fork endpoints so all of them accept
/// the same source set — live sessions, subagents, and finished/historical
/// sessions alike.
async fn resolve_session_store(
    state: &AppState,
    id: &str,
    validate_historical: bool,
) -> Result<(SessionStore, bool), (StatusCode, String)> {
    let root = state.factory.root();
    match live(state, id) {
        Ok(SessionRef::Live(session)) => Ok((session.store.clone(), false)),
        Ok(SessionRef::Subagent { entry, .. }) => Ok((entry.store.clone(), false)),
        Err((StatusCode::NOT_FOUND, _)) => {
            if crate::session::validate_session_name(id).is_err() {
                return Err(error(
                    StatusCode::NOT_FOUND,
                    format!("session {id} not found"),
                ));
            }
            let store = SessionStore::connect(state.factory.backend(), root, id)
                .await
                .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
            if validate_historical {
                let (entries, _) = store
                    .load_head_page(root, id, Some(1))
                    .await
                    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
                if entries.is_empty() {
                    return Err(error(
                        StatusCode::NOT_FOUND,
                        format!("session {id} not found"),
                    ));
                }
            }
            Ok((store, true))
        }
        Err(err) => Err(err),
    }
}

/// One forkable history position, as listed by `fork-candidates` and echoed
/// straight back to `POST .../fork`.
#[derive(Serialize)]
struct ForkCandidate {
    /// 1-based index into the full history (`fork_prefix` semantics: the
    /// entry itself is kept, so the fork keeps `entries[0..=at-1]`).
    at: usize,
    /// `load_with_seq` seq — the JSONL line number (0-based) or the real
    /// Greptime seq; passed through untouched as provenance.
    seq: i64,
    /// Display text truncated to ≤ 80 chars (with ellipsis).
    preview: String,
}

/// Display preview for one history entry, truncated to ≤ 80 chars via
/// `agent::preview` (keeps a 2:1 head-to-tail ratio inside the budget).
/// Drives the fork panel's message list.
fn entry_preview(entry: &SessionEntry) -> String {
    const MAX: usize = 80;
    let text = match entry {
        SessionEntry::Message {
            message: Message::User { content, .. },
        } => content.clone(),
        SessionEntry::Message {
            message: Message::Assistant(assistant),
        } => match &assistant.content {
            Some(content) => content.clone(),
            None if !assistant.tool_calls.is_empty() => "（工具调用步骤）".to_owned(),
            None => "（系统条目）".to_owned(),
        },
        SessionEntry::Message {
            message: Message::Tool { name, content, .. },
        } => format!("{name}: {content}"),
        SessionEntry::Compaction { summary, .. } => format!("📦 压缩：{summary}"),
        SessionEntry::GoalUpdated { goal } => match goal {
            Some(goal) => format!("🎯 [{}] {}", goal.status.label(), goal.objective),
            None => "🎯 goal cleared".to_owned(),
        },
        SessionEntry::GoalContinuation { continuation } => {
            format!("🤖 continuation {}", continuation.describe())
        }
        _ => "（系统条目）".to_owned(),
    };
    preview(&text, MAX)
}

/// `GET /api/sessions/{id}/fork-candidates` — every turn boundary in the
/// session's full history, for the web fork panel. Each item carries the
/// 1-based `at` the frontend echoes back to `POST .../fork`, the backend
/// seq, and a truncated preview. Only turn boundaries are listed, so every
/// listed position forks without error. Empty session → 200 `[]`; unknown
/// session → 404 (same resolution and error style as `session_history`).
async fn fork_candidates(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Vec<ForkCandidate>>, (StatusCode, String)> {
    let root = state.factory.root();
    let (store, historical) = resolve_session_store(&state, &id, false).await?;
    // Marker-aware: `at` must index the resolved transcript (the inherited
    // prefix of a zero-copy fork child included), exactly what the fork
    // endpoint re-loads and validates.
    let with_seq = store
        .load_fork_with_seq(root, &id)
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    if historical && with_seq.is_empty() {
        return Err(error(
            StatusCode::NOT_FOUND,
            format!("session {id} not found"),
        ));
    }
    let candidates = with_seq
        .iter()
        .enumerate()
        .filter(|(_, (_, entry))| crate::agent::is_turn_boundary(entry))
        .map(|(index, (seq, entry))| ForkCandidate {
            at: index + 1,
            seq: *seq,
            preview: entry_preview(entry),
        })
        .collect();
    Ok(Json(candidates))
}

#[derive(Deserialize)]
struct ForkBody {
    /// 1-based index into the full history, as listed by `fork-candidates`.
    /// Optional so a missing field is handled as our 400 (axum's Json
    /// extractor would otherwise reject with 422 before the handler runs).
    at: Option<usize>,
}

/// `POST /api/sessions/{id}/fork` — fork the source session's history up
/// to the 1-based turn boundary `at` into a fresh `fork-…` session and
/// register it as live. The new session starts idle (`runner.start(None)`):
/// it sends nothing until the frontend resumes it, mirroring `--fork` in
/// the CLI. The source may be live, a subagent, or historical (same
/// resolution as `fork-candidates` / `session_history`).
/// 201 + `{"id": "fork-…"}`; 400 when `at` is missing or 0; 404 for an
/// unknown source; 409 when `at` is not a forkable turn boundary.
async fn session_fork(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<ForkBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
    let at = match body.at {
        Some(at) if at > 0 => at,
        _ => return Err(error(StatusCode::BAD_REQUEST, "at must be 1-based")),
    };
    // The factory reserves the generated target before target connect/build.
    let target_id = crate::session::new_id_prefixed("fork-");
    // Resolve the source before constructing the target; it is read-only.
    resolve_session_store(&state, &id, true).await?;
    let built = state
        .factory
        .build_fork(
            &target_id,
            id.clone(),
            Some(at),
            IdlePolicy::WaitForInput,
            // This builds a brand-new `fork-…` session. Unfinished
            // background-task records are scoped to the SOURCE session id,
            // so this fork's own record file/rows are always empty —
            // Consume would take nothing, and injecting a "killed with the
            // process" notice into a fresh fork would be wrong. The source
            // keeps its records untouched either way (fork only reads).
            UnfinishedPolicy::Preserve,
        )
        .await
        .map_err(|e| {
            let message = format!("{e:#}");
            // The admission conflict is typed (`session_status`); the two
            // remaining clauses are the fork-boundary rejections, which are
            // still classified by text and keep their existing status.
            if session_status(&e) == StatusCode::CONFLICT
                || message.contains("fork point")
                || message.contains("no completed turn")
            {
                error(StatusCode::CONFLICT, format!("无法 fork：{message}"))
            } else {
                error(StatusCode::INTERNAL_SERVER_ERROR, message)
            }
        })?;
    let new_id = built.session.clone();
    debug_assert_eq!(new_id, target_id);
    let session = Arc::new(LiveSession {
        handle: built.handle,
        task: built.runner.start(None),
        store: built.store,
        background: built.background,
        sessions: built.sessions,
        model_name: built.model_name,
        role_name: built.role_name,
        created_at: chrono::Utc::now(),
        local_permit: Some(built.local_permit),
    });
    state.registry.insert(new_id.clone(), session);
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "id": new_id })),
    ))
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Session summaries (desktop pet)
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// How many of the most recent substantive events feed one summary.
const SUMMARY_MAX_EVENTS: usize = 20;

/// Hard cap for one summary model call: summaries are background best-effort
/// work, so a slow/stuck model must never pile up behind a turn.
const SUMMARY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn summary_put(state: &AppState, id: &str, short: String, text: String) {
    state.summaries.lock().unwrap().insert(
        id.to_owned(),
        SummaryEntry {
            short,
            text,
            at: std::time::SystemTime::now(),
        },
    );
}

fn summary_get(state: &AppState, id: &str) -> Option<SummaryEntry> {
    state.summaries.lock().unwrap().get(id).cloned()
}

/// Hard caps for the one summarizer reply: line 1 is the sidebar phrase,
/// line 2 is the desktop-pet summary. One model call produces both.
const SUMMARY_SHORT_MAX_CHARS: usize = 16;
const SUMMARY_TEXT_MAX_CHARS: usize = 30;

/// Parse the summarizer reply: exactly two plain-text lines, trimmed, the
/// first ≤16 chars and the second ≤30 chars. Anything else (one line, extra
/// non-empty lines, overlong line, empty line) is malformed and must leave
/// the previous cache entry untouched — best-effort, never a second call.
fn parse_summary_reply(reply: &str) -> Option<(String, String)> {
    let mut lines = reply.lines().map(str::trim).filter(|line| !line.is_empty());
    let short = lines.next()?;
    let text = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    if short.chars().count() > SUMMARY_SHORT_MAX_CHARS
        || text.chars().count() > SUMMARY_TEXT_MAX_CHARS
    {
        return None;
    }
    Some((short.to_owned(), text.to_owned()))
}

/// Count of "substantive" events in the in-memory event log: stable events
/// that persist into history or drive the model (user prompts, assistant
/// text, tool calls/results, errors, background-completion injections).
/// Streaming deltas and transient queue projections are skipped, so a turn
/// that produced only empty chatter never triggers a summary model call.
fn is_substantive(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::UserPrompt { .. }
            | AgentEvent::AssistantText(_)
            | AgentEvent::ToolCall { .. }
            | AgentEvent::ToolResult { .. }
            | AgentEvent::Error(_)
            | AgentEvent::BackgroundCompletionNotice { .. }
    )
}

fn substantive_count(events: &[AgentEvent]) -> usize {
    events.iter().filter(|event| is_substantive(event)).count()
}

/// Compress the most recent `max` substantive events into a few short lines
/// for the summarizer model (newest kept, oldest dropped).
fn digest_recent(events: &[AgentEvent], max: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for event in events.iter().rev() {
        let line = match event {
            AgentEvent::UserPrompt { text, images } => {
                let label = if text.trim().is_empty() && !images.is_empty() {
                    format!("[{} image(s)]", images.len())
                } else {
                    text.clone()
                };
                Some(format!("用户: {}", preview(&label, 80)))
            }
            AgentEvent::AssistantText(text) => Some(format!("助手: {}", preview(text, 80))),
            AgentEvent::ToolCall {
                name, arguments, ..
            } => Some(format!("调用工具 {name}: {}", preview(arguments, 60))),
            AgentEvent::ToolResult {
                is_error, content, ..
            } => {
                let prefix = if *is_error {
                    "工具出错"
                } else {
                    "工具结果"
                };
                Some(format!("{prefix}: {}", preview(content, 60)))
            }
            AgentEvent::Error(text) => Some(format!("错误: {}", preview(text, 80))),
            AgentEvent::BackgroundCompletionNotice { output, .. } => {
                Some(format!("后台任务完成: {}", preview(output, 60)))
            }
            _ => None,
        };
        if let Some(line) = line {
            lines.push(line);
            if lines.len() >= max {
                break;
            }
        }
    }
    lines.reverse();
    lines.join("\n")
}

/// Generate and cache one two-line Chinese summary for a live session (line 1
/// = sidebar phrase, line 2 = desktop-pet summary) with a single model call.
/// Best-effort and fully silent: any failure (empty digest, model error,
/// timeout, malformed/absent reply) leaves the previous cache entry untouched
/// and never blocks or fails the session.
async fn generate_summary(state: &AppState, id: &str, digest: &str) {
    if digest.is_empty() {
        return; // 空总结不调模型
    }
    // 用专门的 summarizer 角色（[roles] summarizer，如 deepseek/flash 关思考），
    // 便宜且不占主模型；未配置时回退主模型。
    let mut model = state.factory.summarizer_model();
    // This is a stateless one-shot conversation: bind its request identity to
    // this invocation rather than reusing the parent's session identity.
    model.set_request_session_id(&crate::session::new_id_prefixed("summary-"));
    let messages = vec![
        Message::System {
            content: "你是 e-agent 桌宠的会话总结器。只输出两行纯文本，不要编号、前缀、\
引号、JSON 或解释。第一行不超过 16 个字符，概括这个 AI 编程会话最近在做什么，用于侧边栏；\
第二行不超过 30 个字符，用于桌宠总结。"
                .into(),
        },
        Message::User {
            content: format!("最近的会话记录：\n{digest}"),
            images: Vec::new(),
        },
    ];
    let model_name = model.name().to_owned();
    let Ok(Ok((assistant, usage))) =
        tokio::time::timeout(SUMMARY_TIMEOUT, model.complete(&messages, &[], None)).await
    else {
        return; // 模型失败/超时：静默，不阻塞会话
    };
    // summarizer 调用的 token 用量落盘（kind="summarizer"）：走 workspace
    // 级 meta_store（与 sessions 表同 scope），session 维度用该会话 id；
    // JSONL 后端静默跳过，失败只告警不影响总结。model 名为实际请求使用的 wire model。
    if let Some(usage) = usage
        && let Err(error) = async {
            let store = meta_store(state).await?;
            store
                .append_usage(
                    state.factory.root(),
                    id,
                    &model_name,
                    "summarizer",
                    None,
                    &usage,
                )
                .await
        }
        .await
    {
        tracing::warn!("e-agent: cannot record summarizer usage: {error:#}");
    }
    let Some(reply) = assistant.content else {
        return;
    };
    // Malformed reply = leave the previous cache entry untouched.
    let Some((short, text)) = parse_summary_reply(&reply) else {
        return;
    };
    summary_put(state, id, short, text);
}

/// Background per-session turn-end hook: subscribes to the runner's status
/// watch + event broadcast (no runner.rs changes) and summarizes after every
/// Busy→Idle turn whose substantive event count grew. The initial Idle is
/// the baseline, so a fresh session never summarizes; Compacting and
/// Finished are ignored (they are not turns).
///
/// The task deliberately holds only the watch/broadcast *receivers*, not a
/// `SessionHandle`: a handle clone would keep the runner's shared state
/// (event log, command channel) alive after the runner exits, so the status
/// sender would never drop and the task would leak. Receivers die with the
/// senders, so the task exits on its own when the runner exits. On a
/// broadcast lag it resyncs through the registry exactly like
/// `forward_events` does.
fn spawn_summary_listener(state: Arc<AppState>, id: String, session: Arc<LiveSession>) {
    tokio::spawn(async move {
        let (snapshot, mut events, mut status) = session.handle.attach();
        drop(session); // 不持有 handle：见函数注释
        // 自维护计数 + 最近 N 条实质事件窗口（attach 快照 + 增量广播）。
        let mut recent: Vec<AgentEvent> = Vec::new();
        let mut substantive = 0usize;
        for event in snapshot {
            if is_substantive(&event) {
                substantive += 1;
                if recent.len() == SUMMARY_MAX_EVENTS {
                    recent.remove(0);
                }
                recent.push(event);
            }
        }
        let mut baseline = substantive;
        loop {
            tokio::select! {
                changed = status.changed() => {
                    if changed.is_err() {
                        return; // 会话已删除 / 运行器退出：sender drop
                    }
                    let current = status.borrow().clone();
                    match current {
                        SessionStatus::Busy => {
                            // turn 起点基线：只有该 turn 新增的实质事件才触发总结
                            baseline = substantive;
                        }
                        SessionStatus::Idle if substantive > baseline => {
                            baseline = substantive;
                            generate_summary(
                                &state,
                                &id,
                                &digest_recent(&recent, SUMMARY_MAX_EVENTS),
                            )
                            .await;
                        }
                        SessionStatus::Idle => {}
                        _ => {} // Compacting / Finished：不是 turn，不触发
                    }
                }
                event = events.recv() => match event {
                    Ok(event) => {
                        if is_substantive(&event) {
                            substantive += 1;
                            if recent.len() == SUMMARY_MAX_EVENTS {
                                recent.remove(0);
                            }
                            recent.push(event);
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        // 广播落后：经 registry 重新 attach 恢复（同 forward_events）。
                        let Some(session) = state.registry.get(&id) else { return };
                        let (snapshot, new_events, new_status) = session.handle.attach();
                        substantive = substantive_count(&snapshot);
                        events = new_events;
                        status = new_status;
                        if matches!(*status.borrow(), SessionStatus::Busy) {
                            baseline = substantive;
                        } else if matches!(*status.borrow(), SessionStatus::Idle)
                            && substantive > baseline
                        {
                            // 落后期间错过了一次完整 turn：补上这次总结。
                            baseline = substantive;
                            generate_summary(
                                &state,
                                &id,
                                &digest_recent(&snapshot, SUMMARY_MAX_EVENTS),
                            )
                            .await;
                        }
                    }
                    Err(RecvError::Closed) => return,
                },
            }
        }
    });
}

/// `GET /api/sessions/{id}/summary` — the desktop pet's click-time read of
/// the per-turn summary cache. `{"summary": "...", "at": "<rfc3339>"}`;
/// 404 when the session is unknown or no summary has been generated yet
/// (the pet then falls back to its catchphrases).
async fn session_summary(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let session = live(&state, &id)
        .map_err(|(status, message)| (status, Json(serde_json::json!({ "error": message }))))?;
    let Some(entry) = summary_get(&state, &id) else {
        // 冷缓存（server 重启后 / 会话尚无完整 turn）：按需触发一次后台
        // 生成，并返回 generating 标记——桌宠据此提示"稍后再点"，而不是
        // 静默降级成随机台词。防抖：同一会话同时只允许一个生成在跑。
        let (snapshot, _, _) = session.handle().attach();
        let digest = digest_recent(&snapshot, SUMMARY_MAX_EVENTS);
        if digest.is_empty() {
            // 会话还没有任何实质活动：无可总结，提示而不是生成。
            return Err((
                StatusCode::NOT_FOUND,
                Json(
                    serde_json::json!({ "error": format!("session {id} has no activity yet"), "no_activity": true }),
                ),
            ));
        }
        let mut pending = state.summary_pending.0.lock().unwrap();
        let generating = if !pending.contains(&id) {
            pending.insert(id.clone());
            drop(pending);
            let state = state.clone();
            let id2 = id.clone();
            tokio::spawn(async move {
                generate_summary(&state, &id2, &digest).await;
                state.summary_pending.0.lock().unwrap().remove(&id2);
            });
            true
        } else {
            drop(pending);
            true // 已有生成在跑：同样按 generating 提示
        };
        return Err((
            StatusCode::NOT_FOUND,
            Json(
                serde_json::json!({ "error": format!("session {id} has no summary yet"), "generating": generating }),
            ),
        ));
    };
    let at = chrono::DateTime::<chrono::Utc>::from(entry.at).to_rfc3339();
    Ok(Json(serde_json::json!({ "summary": entry.text, "at": at })))
}

/// One aggregate usage row in the `GET /api/sessions/{id}/usage` response:
/// totals per (session_id, model, kind) from the persisted `usage_entries`
/// table (Greptime/SQLite).
#[derive(Serialize)]
struct UsageRowJson {
    session_id: String,
    model: String,
    kind: String,
    input_tokens: u64,
    output_tokens: u64,
}

/// `GET /api/sessions/{id}/usage` — the web UI usage line's persisted
/// half: token totals for the session PLUS its subagent children (sessions
/// whose latest `parent_session_id` = `{id}`), aggregated from the
/// `usage_entries` table so the numbers survive a server restart (the live
/// SSE `Usage` event only carries in-process counters).
///
/// Response: `{"input_tokens": N, "output_tokens": M, "rows": [...]}` with
/// the totals summed over every returned row. The session need not be live
/// or even known: unknown ids return `200` with zero totals (the frontend
/// then falls back to live-only counters) — the route answers a storage
/// question, so an unknown id is an empty answer, not an error. JSONL
/// backend: no usage table → always zero totals.
#[derive(Default)]
struct DashboardMetrics {
    call_count: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_hit_tokens: Option<u64>,
    cache_miss_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    cache_hit_reported_calls: u64,
    cache_miss_reported_calls: u64,
    reasoning_reported_calls: u64,
}

fn dashboard_metric_json(m: &DashboardMetrics) -> Option<serde_json::Value> {
    let total_tokens = m.input_tokens.checked_add(m.output_tokens)?;
    Some(serde_json::json!({
        "call_count": m.call_count, "input_tokens": m.input_tokens,
        "output_tokens": m.output_tokens, "total_tokens": total_tokens,
        "cache_hit_tokens": m.cache_hit_tokens, "cache_miss_tokens": m.cache_miss_tokens,
        "reasoning_tokens": m.reasoning_tokens,
        "cache_hit_reported_calls": m.cache_hit_reported_calls,
        "cache_miss_reported_calls": m.cache_miss_reported_calls,
        "reasoning_reported_calls": m.reasoning_reported_calls,
    }))
}

fn dashboard_add(m: &mut DashboardMetrics, row: &UsageDashboardRow) -> Result<(), ()> {
    m.call_count = m.call_count.checked_add(row.call_count).ok_or(())?;
    m.input_tokens = m.input_tokens.checked_add(row.input_tokens).ok_or(())?;
    m.output_tokens = m.output_tokens.checked_add(row.output_tokens).ok_or(())?;
    if let Some(v) = row.cache_hit_tokens {
        let current = m.cache_hit_tokens.get_or_insert(0);
        *current = current.checked_add(v).ok_or(())?;
    }
    if let Some(v) = row.cache_miss_tokens {
        let current = m.cache_miss_tokens.get_or_insert(0);
        *current = current.checked_add(v).ok_or(())?;
    }
    if let Some(v) = row.reasoning_tokens {
        let current = m.reasoning_tokens.get_or_insert(0);
        *current = current.checked_add(v).ok_or(())?;
    }
    m.cache_hit_reported_calls = m
        .cache_hit_reported_calls
        .checked_add(row.cache_hit_reported_calls)
        .ok_or(())?;
    m.cache_miss_reported_calls = m
        .cache_miss_reported_calls
        .checked_add(row.cache_miss_reported_calls)
        .ok_or(())?;
    m.reasoning_reported_calls = m
        .reasoning_reported_calls
        .checked_add(row.reasoning_reported_calls)
        .ok_or(())?;
    Ok(())
}

async fn usage_dashboard_head() -> StatusCode {
    StatusCode::METHOD_NOT_ALLOWED
}

fn dashboard_error(status: StatusCode) -> (StatusCode, Json<serde_json::Value>) {
    (
        status,
        Json(serde_json::json!({"error": "usage dashboard unavailable"})),
    )
}

async fn usage_dashboard(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    const ALLOWED: &[&str] = &[
        "from",
        "to",
        "root_session_id",
        "model",
        "role",
        "kind",
        "bucket",
        "top_n",
    ];
    if params.keys().any(|key| !ALLOWED.contains(&key.as_str())) {
        return Err(dashboard_error(StatusCode::BAD_REQUEST));
    }
    let now = chrono::Utc::now();
    let (from, to) = match (params.get("from"), params.get("to")) {
        (Some(from), Some(to)) => (
            chrono::DateTime::parse_from_rfc3339(from).map(|v| v.with_timezone(&chrono::Utc)),
            chrono::DateTime::parse_from_rfc3339(to).map(|v| v.with_timezone(&chrono::Utc)),
        ),
        (None, None) => (Ok(now - chrono::Duration::days(7)), Ok(now)),
        _ => return Err(dashboard_error(StatusCode::BAD_REQUEST)),
    };
    let (from, to) = match (from, to) {
        (Ok(from), Ok(to)) if from < to => (from, to),
        _ => return Err(dashboard_error(StatusCode::BAD_REQUEST)),
    };
    if to.signed_duration_since(from) > chrono::Duration::days(366) {
        return Err(dashboard_error(StatusCode::BAD_REQUEST));
    }
    let bucket_name = params.get("bucket").map(String::as_str).unwrap_or("day");
    let bucket_us = match bucket_name {
        "hour" => 3_600_000_000,
        "day" => 86_400_000_000,
        _ => return Err(dashboard_error(StatusCode::BAD_REQUEST)),
    };
    let top_n = match params.get("top_n") {
        Some(value) => value.parse::<usize>().ok(),
        None => Some(20),
    };
    let Some(top_n) = top_n.filter(|n| (1..=100).contains(n)) else {
        return Err(dashboard_error(StatusCode::BAD_REQUEST));
    };
    let root_filter = params.get("root_session_id").filter(|v| !v.is_empty());
    let model_filter = params.get("model").filter(|v| !v.is_empty());
    let role_filter = params.get("role").filter(|v| !v.is_empty());
    let kind_filter = params.get("kind").filter(|v| !v.is_empty());
    let root = state.factory.root();
    #[cfg(feature = "greptime")]
    let store = if matches!(
        state.factory.backend(),
        crate::config::SessionBackend::Greptime { .. }
    ) {
        SessionStore::connect_meta_read_only(state.factory.backend(), root).await
    } else {
        meta_store(&state).await
    };
    #[cfg(not(feature = "greptime"))]
    let store = meta_store(&state).await;
    let store = match store {
        Ok(store) => store,
        Err(_) => return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE)),
    };
    if matches!(store, SessionStore::Jsonl) {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(
                serde_json::json!({"error":"usage dashboard requires a database backend", "backend":"jsonl"}),
            ),
        ));
    }
    let ids: Vec<String> = if let Some(root_id) = root_filter {
        let mut ids = vec![root_id.to_owned()];
        match store.child_session_ids(root, root_id).await {
            Ok(children) => ids.extend(children),
            Err(_) => return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE)),
        }
        ids
    } else {
        // Empty scope means workspace-wide to the storage adapter.
        Vec::new()
    };
    let rows = match store
        .usage_dashboard(
            root,
            &ids,
            from.timestamp_micros(),
            to.timestamp_micros(),
            bucket_us,
        )
        .await
    {
        Ok(v) => v,
        Err(_) => return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE)),
    };
    let represented_ids: Vec<String> = rows
        .iter()
        .map(|r| r.session_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let metadata = match store.usage_dashboard_metadata(root, &represented_ids).await {
        Ok(v) => v,
        Err(_) => return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE)),
    };
    let meta_by_id: HashMap<String, UsageDashboardMetadata> = metadata
        .into_iter()
        .map(|m| (m.session_id.clone(), m))
        .collect();
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|r| model_filter.is_none_or(|v| r.model == *v))
        .filter(|r| kind_filter.is_none_or(|v| r.kind == *v))
        .filter(|r| {
            role_filter.is_none_or(|v| {
                meta_by_id
                    .get(&r.session_id)
                    .and_then(|m| m.role.as_deref())
                    .unwrap_or("unknown")
                    == v
            })
        })
        .collect();
    let mut totals = DashboardMetrics::default();
    let mut trend: HashMap<i64, DashboardMetrics> = HashMap::new();
    let mut by_model: HashMap<String, DashboardMetrics> = HashMap::new();
    let mut by_role: HashMap<String, DashboardMetrics> = HashMap::new();
    let mut by_kind: HashMap<String, DashboardMetrics> = HashMap::new();
    let mut sessions: HashMap<String, (DashboardMetrics, BTreeSet<String>, BTreeSet<String>)> =
        HashMap::new();
    for row in &rows {
        if dashboard_add(&mut totals, row).is_err() {
            return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE));
        }
        if dashboard_add(trend.entry(row.bucket_start).or_default(), row).is_err() {
            return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE));
        }
        if dashboard_add(by_model.entry(row.model.clone()).or_default(), row).is_err() {
            return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE));
        }
        if dashboard_add(by_kind.entry(row.kind.clone()).or_default(), row).is_err() {
            return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE));
        }
        let role = meta_by_id
            .get(&row.session_id)
            .and_then(|m| m.role.clone())
            .unwrap_or_else(|| "unknown".into());
        if dashboard_add(by_role.entry(role).or_default(), row).is_err() {
            return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE));
        }
        let session = sessions.entry(row.session_id.clone()).or_default();
        if dashboard_add(&mut session.0, row).is_err() {
            return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE));
        }
        session.1.insert(row.model.clone());
        session.2.insert(row.kind.clone());
    }
    let dimension = |map: HashMap<String, DashboardMetrics>, key: &str| {
        let mut v: Vec<_> = map
            .into_iter()
            .map(|(k, m)| {
                let Some(mut x) = dashboard_metric_json(&m) else {
                    return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE));
                };
                x[key] = serde_json::Value::String(k);
                Ok(x)
            })
            .collect::<Result<_, _>>()?;
        v.sort_by(|a, b| {
            b["total_tokens"]
                .as_u64()
                .cmp(&a["total_tokens"].as_u64())
                .then_with(|| a[key].as_str().cmp(&b[key].as_str()))
        });
        Ok::<_, (StatusCode, Json<serde_json::Value>)>(v)
    };
    let mut trend_json: Vec<_> = trend
        .into_iter()
        .map(|(at, m)| {
            let Some(mut x) = dashboard_metric_json(&m) else {
                return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE));
            };
            x["bucket_start"] = serde_json::Value::String(
                chrono::DateTime::<chrono::Utc>::from_timestamp_micros(at)
                    .unwrap_or(now)
                    .to_rfc3339(),
            );
            Ok(x)
        })
        .collect::<Result<_, _>>()?;
    trend_json.sort_by(|a, b| a["bucket_start"].as_str().cmp(&b["bucket_start"].as_str()));
    let mut top: Vec<_> = sessions
        .into_iter()
        .map(|(id, (m, models, kinds))| {
            let meta = meta_by_id.get(&id);
            let Some(mut x) = dashboard_metric_json(&m) else {
                return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE));
            };
            x["session_id"] = id.into();
            x["title"] = meta
                .and_then(|m| m.title.clone())
                .map_or(serde_json::Value::Null, serde_json::Value::String);
            x["models"] = models
                .into_iter()
                .map(serde_json::Value::String)
                .collect::<Vec<_>>()
                .into();
            x["role"] = meta
                .and_then(|m| m.role.clone())
                .unwrap_or_else(|| "unknown".into())
                .into();
            x["kinds"] = kinds
                .into_iter()
                .map(serde_json::Value::String)
                .collect::<Vec<_>>()
                .into();
            Ok(x)
        })
        .collect::<Result<_, _>>()?;
    top.sort_by(|a, b| {
        b["total_tokens"]
            .as_u64()
            .cmp(&a["total_tokens"].as_u64())
            .then_with(|| a["session_id"].as_str().cmp(&b["session_id"].as_str()))
    });
    let has_more = top.len() > top_n;
    top.truncate(top_n);
    let scope = if root_filter.is_some() {
        "root_direct_children"
    } else {
        "workspace"
    };
    let Some(totals_json) = dashboard_metric_json(&totals) else {
        return Err(dashboard_error(StatusCode::SERVICE_UNAVAILABLE));
    };
    Ok(Json(
        serde_json::json!({"generated_at":now.to_rfc3339(), "window":{"from":from.to_rfc3339(),"to":to.to_rfc3339(),"bucket":bucket_name}, "scope":scope, "totals":totals_json, "trend":trend_json, "by_model":dimension(by_model,"model")?, "by_role":dimension(by_role,"role")?, "by_kind":dimension(by_kind,"kind")?, "top_sessions":{"limit":top_n,"has_more":has_more,"rows":top}}),
    ))
}

async fn session_usage(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let root = state.factory.root();
    let mut ids = vec![id.clone()];

    // Greptime uses one request-local read-only connection; other backends
    // use the configured metadata store. JSONL has no usage table, so its
    // unified query below naturally returns zero rows.
    #[cfg(feature = "greptime")]
    let store = if matches!(
        state.factory.backend(),
        crate::config::SessionBackend::Greptime { .. }
    ) {
        SessionStore::connect_meta_read_only(state.factory.backend(), root).await
    } else {
        meta_store(&state).await
    };
    #[cfg(not(feature = "greptime"))]
    let store = meta_store(&state).await;

    let rows = match store {
        Ok(store) => {
            match store.child_session_ids(root, &id).await {
                Ok(children) => ids.extend(children),
                Err(error) => {
                    tracing::warn!("e-agent: cannot list session metadata for usage: {error:#}");
                }
            }
            match store.usage_for_sessions(root, &ids).await {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::warn!("e-agent: cannot query session usage: {error:#}");
                    Vec::new()
                }
            }
        }
        Err(error) => {
            tracing::warn!("e-agent: cannot open usage store: {error:#}");
            Vec::new()
        }
    };
    let input: u64 = rows.iter().map(|r| r.input_tokens).sum();
    let output: u64 = rows.iter().map(|r| r.output_tokens).sum();
    let rows_json: Vec<UsageRowJson> = rows
        .into_iter()
        .map(|r| UsageRowJson {
            session_id: r.session_id,
            model: r.model,
            kind: r.kind,
            input_tokens: r.input_tokens,
            output_tokens: r.output_tokens,
        })
        .collect();
    Json(serde_json::json!({
        "input_tokens": input,
        "output_tokens": output,
        "rows": rows_json,
    }))
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// SSE
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// `GET /api/sessions/{id}/events` — one `event: snapshot` carrying the
/// recent event array (newest `SNAPSHOT_MAX`, a fallback when the history
/// route fails), one initial `event: status`, then live frames named after
/// the [`AgentEvent`] variant (CamelCase: `UserPrompt`, `AssistantDelta`,
/// `ToolCall`, …) plus `event: status` on state changes and a `: ping`
/// comment every 15s. Events are forwarded over a bounded queue
/// (`SSE_CHANNEL_CAPACITY`): a client that stalls long enough to fill it is
/// disconnected (the frontend reconnects after 3s). If a client ever falls
/// behind the broadcast buffer, a fresh `event: resync` with the recent
/// event array is re-sent (the frontend force-replaces its transcript) and
/// the stream continues.
async fn session_events(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<EventsParams>,
) -> Result<Response, (StatusCode, String)> {
    let session = live(&state, &id)?;
    let web = params.view.as_deref() == Some("web");
    let (initial, live, status) = if web {
        let attach = session
            .handle()
            .web_attach()
            .await
            .map_err(|_| error(StatusCode::CONFLICT, "session attach unavailable"))?;
        (
            Event::default().event("bootstrap").json_data(WebBootstrap {
                entries: attach.entries,
                locations: attach.locations,
                next_before_seq: attach.next_before_seq,
                next_older_session: attach.next_older_session,
                replay: attach.replay,
                usage: attach.usage,
                usage_pre_compaction: attach.usage_pre_compaction,
            }),
            attach.live,
            attach.status_live,
        )
    } else {
        let (snapshot, live, status) = session.handle().attach();
        (snapshot_event(&tail_snapshot(snapshot)), live, status)
    };
    let initial = initial.map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // Status frames carry the session's process-local asynchronous questions.
    // A WEAK endpoint is enough: it never keeps command intake open and it
    // yields an empty list once the runner state is gone.
    let pending = session.handle().downgrade();
    let (tx, rx) = mpsc::channel::<Result<Event, Error>>(SSE_CHANNEL_CAPACITY);
    let shutdown = state.shutdown.subscribe();
    tokio::spawn(forward_events(
        state, id, initial, live, status, pending, shutdown, tx, web,
    ));
    let mut response = Sse::new(SseReceiver(rx)).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-cache"),
    );
    Ok(response)
}

/// tokio's `Receiver` does not implement `Stream` on its own; this adapter
/// (a few lines, no extra dependency) exposes `poll_recv`.
struct SseReceiver(mpsc::Receiver<Result<Event, Error>>);

impl Stream for SseReceiver {
    type Item = Result<Event, Error>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

#[allow(clippy::too_many_arguments)] // Existing SSE forwarding owns these independent streams.
async fn forward_events(
    state: Arc<AppState>,
    id: String,
    initial: Event,
    mut events: broadcast::Receiver<AgentEvent>,
    mut status: watch::Receiver<SessionStatus>,
    pending: WeakSessionHandle,
    mut shutdown: watch::Receiver<()>,
    tx: mpsc::Sender<Result<Event, Error>>,
    web: bool,
) {
    // Bounded queue: a full queue means the client is too slow to keep up —
    // drop the connection instead of buffering without bound (the frontend
    // reconnects after 3s).
    let send = |event: Result<Event, Error>| tx.try_send(event).is_ok();
    if !send(Ok(initial)) {
        return;
    }
    // Clone the watch value into its own statement: holding the `Ref` across
    // `pending.pending_questions()` (which locks `Shared`) would invert the
    // lock order used by register/resolve (`Shared` then `status.send_replace`).
    let current_status = status.borrow().clone();
    let current_pending = pending.pending_questions();
    if !send(status_event(&current_status, &current_pending)) {
        return;
    }
    let mut tick = tokio::time::interval(HEARTBEAT);
    tick.tick().await; // interval's first tick fires immediately; skip it
    loop {
        tokio::select! {
            // 服务器 shutdown（Ctrl-C）：流立即自关闭，SSE 连接随之断开，
            // graceful drain 毫秒级完成（SHUTDOWN_DRAIN_TIMEOUT 只是兜底）。
            // sender 持有在 AppState 里，正常运行时不会 Err；真掉了也当
            // shutdown 处理，直接结束。
            _ = shutdown.changed() => return,
            changed = status.changed() => match changed {
                Ok(_) => {
                    let current_status = status.borrow().clone();
                    let current_pending = pending.pending_questions();
                    if !send(status_event(&current_status, &current_pending)) {
                        return;
                    }
                }
                // Status sender dropped: the runner exited. End the stream.
                Err(_) => return,
            },
            event = events.recv() => match event {
                Ok(event) => {
                    if !send(live_event(&event)) {
                        return;
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    // Client fell behind the broadcast buffer; resync with a
                    // fresh `event: resync` (unlike `snapshot`, the frontend
                    // never skips it — it force-replaces the transcript). The
                    // resync carries the recent log tail (capped at
                    // SNAPSHOT_MAX; it only needs to cover the broadcast gap
                    // with margin). The session is re-resolved through the
                    // unified lookup so a subagent stream resyncs exactly
                    // like a registry stream; a session whose runner has
                    // exited (subagent `Sessions` entry gone) ends the
                    // stream.
                    if web {
                        let _ = send(Ok(Event::default().event("bootstrap-required")));
                        return;
                    }
                    let Ok(session) = live(&state, &id) else { return };
                    let (snapshot, new_events, new_status) = session.handle().attach();
                    if !send(resync_event(&tail_snapshot(snapshot))) {
                        return;
                    }
                    let current_status = new_status.borrow().clone();
                    let current_pending = pending.pending_questions();
                    if !send(status_event(&current_status, &current_pending)) {
                        return;
                    }
                    events = new_events;
                    status = new_status;
                }
                // Broadcast sender dropped: the runner exited.
                Err(RecvError::Closed) => return,
            },
            _ = tick.tick() => {
                if !send(Ok(Event::default().comment("ping"))) {
                    return;
                }
            }
        }
    }
}

fn snapshot_event(events: &[AgentEvent]) -> Result<Event, Error> {
    Event::default().event("snapshot").json_data(events)
}

/// Lag resync: the recent event log tail re-sent when a client falls behind
/// the broadcast buffer (capped at `SNAPSHOT_MAX`). The frontend's `resync`
/// branch force-replaces the transcript (unlike `snapshot`, which it skips
/// once history rendered).
fn resync_event(events: &[AgentEvent]) -> Result<Event, Error> {
    Event::default().event("resync").json_data(events)
}

fn live_event(event: &AgentEvent) -> Result<Event, Error> {
    Event::default()
        .event(event_name(event))
        .json_data(event_payload(event))
}

fn status_event(
    status: &SessionStatus,
    pending_questions: &[UserInputRequest],
) -> Result<Event, Error> {
    Event::default()
        .event("status")
        .json_data(status_json(status, pending_questions))
}

/// SSE event name for a live [`AgentEvent`]: the Rust variant name in
/// CamelCase, matching the frontend's `applyLiveEvent` switch
/// (`UserPrompt`, `AssistantDelta`, `ToolCall`, …). This deliberately
/// differs from the serde `type` tag (`user_prompt` vs `UserPrompt`).
fn event_name(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::PromptQueued(_) => "PromptQueued",
        AgentEvent::PromptConsumed => "PromptConsumed",
        AgentEvent::UserPrompt { .. } => "UserPrompt",
        AgentEvent::AssistantText(_) => "AssistantText",
        AgentEvent::AssistantDelta(_) => "AssistantDelta",
        AgentEvent::ReasoningDelta(_) => "ReasoningDelta",
        AgentEvent::ToolCall { .. } => "ToolCall",
        AgentEvent::ToolResult { .. } => "ToolResult",
        AgentEvent::Notice(_) => "Notice",
        AgentEvent::Display(_) => "Display",
        AgentEvent::Error(_) => "Error",
        AgentEvent::BackgroundCompleted { .. } => "BackgroundCompleted",
        AgentEvent::BackgroundCompletionNotice { .. } => "BackgroundCompletionNotice",
        AgentEvent::GoalUpdated { .. } => "GoalUpdated",
        AgentEvent::GoalContinuation { .. } => "GoalContinuation",
        AgentEvent::Usage { .. } => "Usage",
    }
}

/// Live-event payload for the web frontend: a flat object (or bare string)
/// whose fields match the keys `pickText` / the per-event handlers read.
/// The `{type,data}` serde shape would leak the snake_case `type` tag into
/// `pickText`'s first-string fallback (Object.values would return
/// `"user_prompt"` before the real text), so the wire payload is derived
/// per-variant instead.
fn event_payload(event: &AgentEvent) -> serde_json::Value {
    use serde_json::json;
    match event {
        AgentEvent::UserPrompt { text, images } => {
            if images.is_empty() {
                json!({ "text": text })
            } else {
                json!({ "text": text, "images": images })
            }
        }
        AgentEvent::PromptQueued(text)
        | AgentEvent::AssistantText(text)
        | AgentEvent::Notice(text)
        | AgentEvent::Display(text) => json!({ "text": text }),
        AgentEvent::AssistantDelta(text) | AgentEvent::ReasoningDelta(text) => {
            json!({ "delta": text })
        }
        AgentEvent::PromptConsumed => json!({}),
        AgentEvent::Error(text) => json!({ "error": text }),
        AgentEvent::ToolCall {
            name,
            arguments,
            call_id,
        } => {
            json!({ "name": name, "arguments": arguments, "call_id": call_id })
        }
        AgentEvent::ToolResult {
            is_error,
            content,
            images,
            call_id,
        } => {
            if images.is_empty() {
                json!({ "is_error": is_error, "content": content, "call_id": call_id })
            } else {
                json!({ "is_error": is_error, "content": content, "call_id": call_id, "images": images })
            }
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
            archived_only,
        }
        | AgentEvent::BackgroundCompletionNotice {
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
        } => {
            let mut payload = json!({
                "id": id,
                "output": output,
                "label": label,
                "started_at_ms": started_at_ms,
                "duration_ms": duration_ms,
                "exit_code": exit_code,
                "signal": signal,
                "status": status,
                "kind": kind,
                // Main-session completions are archive/panel material: the
                // chat must not insert the report before its batch Notice.
                // Legacy/subagent events carry `false` and render as before.
                "archived_only": archived_only,
            });
            if let Some(source) = cancellation_source {
                payload["cancellation_source"] = json!(source);
            }
            payload
        }
        AgentEvent::GoalUpdated { goal } => json!({ "goal": goal }),
        // The wire payload IS the continuation object itself (same fields as
        // `GET /goal`'s `continuation`), not a wrapper.
        AgentEvent::GoalContinuation { continuation } => {
            serde_json::to_value(continuation).unwrap_or(serde_json::Value::Null)
        }
        AgentEvent::Usage {
            context_input,
            context_window,
            session,
        } => {
            json!({
                "context_input": context_input,
                "context_window": context_window,
                "session": session
            })
        }
    }
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Static UI
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// Minimal placeholder until the frontend task lands `src/ui/index.html`
/// (which the build script then compiles in as `web_ui`). This page is
/// unauthenticated and can be served on non-loopback listeners, so it never
/// embeds the server token: it only tells the operator where to find it.
#[cfg(not(web_ui))]
const PLACEHOLDER_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>e-agent server</title>
<style>body{font-family:system-ui,sans-serif;max-width:40rem;margin:3rem auto;padding:0 1rem;line-height:1.6}code{background:#f0f0f0;padding:.1em .3em;border-radius:4px}</style>
</head>
<body>
<h1>e-agent server running</h1>
<p>The web UI has not been compiled into this binary yet (src/ui/index.html is missing).</p>
<p>The server token is printed at startup and stored in the server token file; it is never shown on this public page.</p>
<p>Authenticate API requests with <code>Authorization: Bearer &lt;token&gt;</code> or <code>?token=&lt;token&gt;</code>.</p>
</body>
</html>
"#;

#[cfg(not(web_ui))]
fn html_headers() -> [(header::HeaderName, header::HeaderValue); 2] {
    [
        (
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/html; charset=utf-8"),
        ),
        // Stable URL, no content hash: never let a browser cache the
        // placeholder either.
        (
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        ),
    ]
}

#[cfg(not(web_ui))]
async fn index() -> impl IntoResponse {
    (html_headers(), PLACEHOLDER_HTML)
}

#[cfg(web_ui)]
fn assemble(read: impl Fn(&str) -> Result<String, String>) -> Result<String, String> {
    read("index.html").and_then(|skeleton| {
        let katex_css = read("vendor/katex.min.css")?;
        let css = read("style.css")?;
        let vendor_js = read("vendor/marked.min.js")?;
        let usage_vendor_css = format!(
            "{}\n{}",
            read("vendor/uPlot.min.css")?,
            read("vendor/gridjs.mermaid.min.css")?
        );
        let usage_vendor_js = format!(
            "{}\n{}",
            read("vendor/uPlot.iife.min.js")?,
            read("vendor/gridjs.umd.js")?
        );
        let usage_js = read("usage-dashboard.js")?;
        let pet_html = read("pet.html")?;
        // app.js 已按功能域拆为多文件：同一 <script> 内按序拼接（顶层声明跨
        // 文件全局可见，函数互调无需 export/import；事件绑定与 init 在最后一个
        // 文件 sse.js 尾部执行）。顺序即依赖：核心 → 渲染 → 会话 → 模型选择器
        // → 任务 → SSE；models.js 必须排在 sessions.js 之后、sse.js 之前（sse
        // 的 init 会经 sessions.js 的 updateComposerMeta 调 syncModelPicker）。
        // 任一文件读失败都会走 `?` 冒泡 → 500（与原来单文件读取一致）。
        let mut app_js = String::new();
        for name in [
            "app.js",
            "render.js",
            "sessions.js",
            "models.js",
            "tasks.js",
            "sse.js",
        ] {
            app_js.push_str(&read(name)?);
            app_js.push('\n');
        }
        Ok(skeleton
            .replace("/*__KATEX_CSS__*/", &katex_css)
            .replace("/*__USAGE_DASHBOARD_VENDOR_CSS__*/", &usage_vendor_css)
            .replace("/*__CSS__*/", &css)
            .replace("/*__JS_VENDOR__*/", &vendor_js)
            .replace("/*__USAGE_DASHBOARD_VENDOR_JS__*/", &usage_vendor_js)
            .replace("/*__JS_APP__*/", &app_js)
            .replace("/*__USAGE_DASHBOARD_JS__*/", &usage_js)
            .replace("<!--__PET__-->", &pet_html))
    })
}

/// Release compile-time asset reader: the UI files are baked into the
/// binary with `include_str!`, so the server keeps serving the UI after the
/// source tree (and its `src/ui` directory) is deleted. gated to release +
/// tests only — a plain debug build must keep the on-disk read (missing
/// file → 500) semantics, not silently fall back to an embedded copy.
#[cfg(all(web_ui, any(not(debug_assertions), test)))]
fn read_embedded_ui(name: &str) -> Result<String, String> {
    let source = match name {
        "index.html" => include_str!("ui/index.html"),
        "vendor/katex.min.css" => include_str!("ui/vendor/katex.min.css"),
        "style.css" => include_str!("ui/style.css"),
        "vendor/marked.min.js" => include_str!("ui/vendor/marked.min.js"),
        "vendor/uPlot.min.css" => include_str!("ui/vendor/uPlot.min.css"),
        "vendor/gridjs.mermaid.min.css" => include_str!("ui/vendor/gridjs.mermaid.min.css"),
        "vendor/uPlot.iife.min.js" => include_str!("ui/vendor/uPlot.iife.min.js"),
        "vendor/gridjs.umd.js" => include_str!("ui/vendor/gridjs.umd.js"),
        "usage-dashboard.js" => include_str!("ui/usage-dashboard.js"),
        "pet.html" => include_str!("ui/pet.html"),
        "app.js" => include_str!("ui/app.js"),
        "render.js" => include_str!("ui/render.js"),
        "sessions.js" => include_str!("ui/sessions.js"),
        "models.js" => include_str!("ui/models.js"),
        "tasks.js" => include_str!("ui/tasks.js"),
        "sse.js" => include_str!("ui/sse.js"),
        _ => return Err(format!("unknown embedded UI asset: {name}")),
    };
    Ok(source.to_owned())
}

/// Release-only process-lifetime cache of the assembled UI. The response
/// body is served as a `&'static str` (via `Body`'s `From<&'static str>`),
/// so a request never clones the cached HTML.
#[cfg(all(web_ui, not(debug_assertions)))]
static EMBEDDED_UI_HTML: std::sync::OnceLock<String> = std::sync::OnceLock::new();

#[cfg(web_ui)]
async fn index() -> impl IntoResponse {
    use axum::http::Response as HttpResponse;

    #[cfg(debug_assertions)]
    {
        // Dev-friendly: read the UI skeleton from disk and inline the
        // CSS/JS pieces on every request, so frontend edits (style.css,
        // app.js, vendor libs) show up on refresh without recompiling. The
        // response stays a single self-contained HTML file. Located via
        // CARGO_MANIFEST_DIR (stable regardless of the process cwd).
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui");
        let read = |name: &str| -> Result<String, String> {
            std::fs::read_to_string(ui.join(name))
                .map_err(|e| format!("cannot read {}: {e}", ui.join(name).display()))
        };
        match assemble(read) {
            Ok(html) => HttpResponse::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                // Never cache the dev UI: browsers would serve a stale HTML
                // after a reload.
                .header(header::CACHE_CONTROL, "no-store")
                .body(html)
                .unwrap(),
            Err(error) => HttpResponse::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                .body(format!(
                    "<!doctype html><meta charset=\"utf-8\"><title>e-agent UI error</title>\
                     <body style=\"font-family:system-ui,sans-serif;padding:2rem\">\
                     <h1>Cannot assemble UI</h1><pre>{error}</pre></body>"
                ))
                .unwrap(),
        }
    }

    #[cfg(not(debug_assertions))]
    {
        // Release: the UI is compiled into the binary (read_embedded_ui),
        // so it survives a deleted source tree. Assemble once into
        // EMBEDDED_UI_HTML and serve the cached string; the `.expect`
        // mirrors the dev 500 — the embedded asset table must stay in sync
        // with `assemble`'s read order.
        let html = EMBEDDED_UI_HTML.get_or_init(|| {
            assemble(read_embedded_ui).expect("embedded UI asset table must match assemble()")
        });
        HttpResponse::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            // Stable URL, no content hash: never cache this either.
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(html.as_str()))
            .unwrap()
    }
}

const FONT_FILE: &str = "SarasaFixedSC-Regular-0eef5142e058644f.woff2";
static FONT_BYTES: &[u8] = include_bytes!("ui/fonts/SarasaFixedSC-Regular-0eef5142e058644f.woff2");

/// Serve the one bundled application font. Keep this deliberately explicit:
/// there is no asset framework or filesystem fallback for user-controlled
/// font paths.
async fn serve_font(Path(name): Path<String>) -> Result<impl IntoResponse, StatusCode> {
    if name != FONT_FILE {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(([(header::CONTENT_TYPE, "font/woff2")], FONT_BYTES))
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Tests
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Model, Tool};
    use crate::config::SandboxPolicy;
    use crate::runner::SessionCommand;
    use crate::session_store::{RefReadCounts, take_ref_read_counts};
    use crate::tools::TaskDisplayMeta;

    fn test_state_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("e-agent-server-tests-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_meta(
        id: &str,
        parent: Option<&str>,
        active: bool,
        pinned: bool,
        archived: bool,
    ) -> SessionMeta {
        SessionMeta {
            id: id.to_owned(),
            model: "m".to_owned(),
            model_kind: ModelKind::Profile,
            role: None,
            created_at: chrono::Utc::now(),
            last_active_at: chrono::Utc::now(),
            status: "Idle".to_owned(),
            entry_count: 0,
            busy: false,
            active,
            parent_session_id: parent.map(str::to_owned),
            title: None,
            pinned: Some(pinned),
            archived: Some(archived),
            label: None,
            refs: Vec::new(),
            pending_question: false,
        }
    }

    /// The sidebar row paints the SAME two axes the chip does, read from ONE
    /// last-known observation — and drops both the ring and the reasons when
    /// that link's watch STOPPED, exactly like the chip's
    /// `chatRefVisibleStatus`. A row that kept the orange ring would claim a
    /// blocker nobody is refreshing any more, and the row's tooltip would
    /// explain it with a reason that belongs to the same dead observation.
    #[test]
    fn a_stopped_watch_clears_the_sidebar_row_s_ring_and_its_reasons() {
        use crate::link_status::{BLOCKER_WORDS, OPEN, seed_for_test, status_for_test};

        let live = "https://github.com/stopped-row-test/widget/pull/61";
        let stopped = "https://github.com/stopped-row-test/widget/pull/62";
        let mut blocked = status_for_test(OPEN, None, vec!["build".into()], None);
        blocked.blocked = true;
        blocked.blockers = vec![BLOCKER_WORDS[1]];
        seed_for_test("pr", live, blocked.clone());
        seed_for_test("pr", stopped, blocked);

        let links = || {
            let mut map = HashMap::new();
            map.insert(
                "stopped-row".to_owned(),
                [live, stopped]
                    .iter()
                    .enumerate()
                    .map(|(at, url)| crate::session_store::SessionRef {
                        kind: "pr".to_owned(),
                        url: (*url).to_owned(),
                        label: format!("stopped-row-test/widget#6{at}"),
                    })
                    .collect::<Vec<_>>(),
            );
            map
        };
        let mut rows = vec![sample_meta("stopped-row", None, true, false, false)];
        apply_session_refs(&mut rows, links(), &crate::config::RefAbbr::default());

        let refs = &rows[0].refs;
        assert_eq!(refs.len(), 2, "both links are listed");
        assert_eq!(
            refs[0].state.as_deref(),
            Some(OPEN),
            "the lifecycle token comes from the observation"
        );
        assert!(refs[0].blocked, "and the second axis with it");
        assert_eq!(
            refs[0].blockers,
            [BLOCKER_WORDS[1]],
            "the reason is the SAME observation's, ready for the tooltip"
        );
        assert_eq!(refs[1].blockers, [BLOCKER_WORDS[1]]);

        // The watcher gives up on the second link: nothing is refreshing that
        // observation any more, so its ring and its reason go away. The state
        // stays — it is still the last thing this process saw.
        crate::ref_watch::stop_for_test("pr", stopped, true);
        apply_session_refs(&mut rows, links(), &crate::config::RefAbbr::default());
        let refs = &rows[0].refs;
        assert!(refs[0].blocked, "the live link keeps its ring");
        assert_eq!(refs[0].blockers, [BLOCKER_WORDS[1]]);
        assert_eq!(
            refs[1].state.as_deref(),
            Some(OPEN),
            "a stopped watch still reports what it last saw"
        );
        assert!(!refs[1].blocked, "but it paints no ring");
        assert!(
            refs[1].blockers.is_empty(),
            "and it explains nothing with a stale reason"
        );
        // On the wire, "no ring, no reason" is the ABSENCE of both fields.
        let wire = serde_json::to_value(&refs[1]).expect("a serializable row");
        assert!(wire.get("blocked").is_none(), "{wire}");
        assert!(wire.get("blockers").is_none(), "{wire}");
        assert_eq!(wire["state"], OPEN, "{wire}");
    }

    #[test]
    fn sidebar_window_keeps_pinned_roots_live_children_and_parent() {
        let mut rows = vec![sample_meta("pin-archived", None, false, true, true)];
        for i in 0..18 {
            rows.push(sample_meta(&format!("root-{i}"), None, false, false, false));
        }
        rows.push(sample_meta(
            "child-live",
            Some("root-0"),
            true,
            false,
            false,
        ));
        rows.push(sample_meta(
            "orphan-live",
            Some("absent"),
            true,
            false,
            false,
        ));
        let snapshot = compact_sidebar(rows);
        let ids: HashSet<String> = snapshot.sessions.iter().map(|m| m.id.clone()).collect();
        let expected: HashSet<String> = std::iter::once("pin-archived".to_owned())
            .chain((0..16).map(|i| format!("root-{i}")))
            .chain(["child-live".to_owned()])
            .collect();
        assert_eq!(ids, expected);
    }

    #[test]
    fn sidebar_recency_window_skips_roots_already_included_as_pinned() {
        let mut rows = (0..=SIDEBAR_WINDOW_ROOTS)
            .map(|i| sample_meta(&format!("pinned-{i}"), None, false, true, false))
            .collect::<Vec<_>>();
        rows.extend((0..3).map(|i| sample_meta(&format!("recent-{i}"), None, false, false, false)));

        let snapshot = compact_sidebar(rows);
        let ids: HashSet<String> = snapshot.sessions.iter().map(|m| m.id.clone()).collect();
        for i in 0..=SIDEBAR_WINDOW_ROOTS {
            assert!(ids.contains(&format!("pinned-{i}")));
        }
        for i in 0..3 {
            assert!(ids.contains(&format!("recent-{i}")));
        }
    }

    #[test]
    fn sidebar_child_counts_cover_historical_children_not_rows() {
        let snapshot = compact_sidebar(vec![
            sample_meta("root", None, false, false, false),
            sample_meta("old-1", Some("root"), false, false, false),
            sample_meta("old-2", Some("root"), false, false, false),
        ]);
        assert_eq!(snapshot.child_counts.get("root"), Some(&2));
        assert_eq!(
            snapshot
                .sessions
                .iter()
                .filter(|m| m.parent_session_id.is_some())
                .count(),
            0
        );
    }

    #[test]
    fn sidebar_totals_count_full_input() {
        let mut rows = (0..20)
            .map(|i| sample_meta(&format!("root-{i}"), None, false, false, false))
            .collect::<Vec<_>>();
        rows.push(sample_meta("archived", None, false, false, true));
        rows.push(sample_meta(
            "old-child",
            Some("root-0"),
            false,
            false,
            false,
        ));
        let snapshot = compact_sidebar(rows);
        assert_eq!(snapshot.totals.roots, 20);
        assert_eq!(snapshot.totals.archived, 1);
        assert_eq!(snapshot.totals.historical_children, 1);
        assert_eq!(snapshot.totals.all, 22);
    }

    #[test]
    fn only_exact_sidebar_mode_changes_full_array_shape() {
        assert!(!sidebar_mode(None));
        assert!(!sidebar_mode(Some("")));
        assert!(!sidebar_mode(Some("unknown")));
        assert!(sidebar_mode(Some("sidebar")));
        let actual =
            serde_json::to_vec(&vec![sample_meta("one", None, false, false, false)]).unwrap();
        assert!(
            serde_json::from_slice::<serde_json::Value>(&actual)
                .unwrap()
                .is_array()
        );
    }

    #[test]
    fn oversized_predicate_uses_bytes_and_not_fast_sidebar_timing() {
        assert!(list_sessions_is_slow(
            ListSessionsTiming {
                response_bytes: 131_073,
                total_ms: 1,
                ..Default::default()
            },
            false
        ));
        assert!(!list_sessions_is_slow(
            ListSessionsTiming {
                response_bytes: 131_072,
                total_ms: 1,
                ..Default::default()
            },
            false
        ));
        assert!(!list_sessions_is_slow(
            ListSessionsTiming {
                response_bytes: 1000,
                total_ms: 1,
                ..Default::default()
            },
            false
        ));
    }

    #[test]
    fn list_sessions_slow_predicate_is_silent_below_threshold_and_clean() {
        let timing = ListSessionsTiming {
            total_ms: LIST_SESSIONS_SLOW_THRESHOLD.as_millis() - 1,
            ..ListSessionsTiming::default()
        };
        assert!(!list_sessions_is_slow(timing, false));
    }

    #[test]
    fn list_sessions_slow_predicate_fires_at_threshold_or_when_degraded() {
        assert!(list_sessions_is_slow(
            ListSessionsTiming {
                total_ms: LIST_SESSIONS_SLOW_THRESHOLD.as_millis(),
                ..Default::default()
            },
            false
        ));
        assert!(list_sessions_is_slow(ListSessionsTiming::default(), true));
    }

    #[test]
    fn list_sessions_slow_event_captures_only_safe_fields() {
        use std::fmt;
        use tracing::field::{Field, Visit};
        use tracing_subscriber::layer::{Context, Layer};
        use tracing_subscriber::prelude::*;

        #[derive(Default, Clone)]
        struct Capture {
            inner: Arc<Mutex<Option<Captured>>>,
        }

        #[derive(Default)]
        struct Captured {
            kind: Option<String>,
            exclude: Option<String>,
            total_ms: Option<u128>,
            connect_ms: Option<u128>,
            live_count: Option<usize>,
            merged_count: Option<usize>,
            backend: Option<String>,
            connection_lock_wait_ms: Option<u128>,
            logical_rows: Option<usize>,
            fields: HashSet<&'static str>,
        }

        impl Visit for Captured {
            fn record_str(&mut self, field: &Field, value: &str) {
                match field.name() {
                    "kind" => self.kind = Some(value.to_owned()),
                    "exclude" => self.exclude = Some(value.to_owned()),
                    "backend" => self.backend = Some(value.to_owned()),
                    _ => {}
                }
            }

            fn record_u128(&mut self, field: &Field, value: u128) {
                match field.name() {
                    "total_ms" => self.total_ms = Some(value),
                    "connect_ms" => self.connect_ms = Some(value),
                    "connection_lock_wait_ms" => self.connection_lock_wait_ms = Some(value),
                    _ => {}
                }
            }

            fn record_u64(&mut self, field: &Field, value: u64) {
                match field.name() {
                    "live_count" => self.live_count = Some(value as usize),
                    "merged_count" => self.merged_count = Some(value as usize),
                    "logical_rows" => self.logical_rows = Some(value as usize),
                    _ => {}
                }
            }

            fn record_debug(&mut self, _field: &Field, _value: &dyn fmt::Debug) {}
        }

        impl<S: tracing::Subscriber> Layer<S> for Capture {
            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                let mut captured = Captured::default();
                event.record(&mut captured);
                for field in event.fields() {
                    captured.fields.insert(field.name());
                }
                *self.inner.lock().unwrap() = Some(captured);
            }
        }

        let capture = Capture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        tracing::subscriber::with_default(subscriber, || {
            list_sessions_slow_event(
                ListSessionsTiming {
                    total_ms: LIST_SESSIONS_SLOW_THRESHOLD.as_millis(),
                    connect_ms: 7,
                    list_meta_diagnostics: Some(ListMetaDiagnostics {
                        backend: "sqlite",
                        connection_lock_wait_ms: 12,
                        logical_rows: 34,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                false,
                2,
                34,
                36,
                0,
                Some(EXCLUDE_ARCHIVED_CHILDREN),
                false,
            );
        });

        let captured = capture.inner.lock().unwrap().take().unwrap();
        assert_eq!(captured.kind.as_deref(), Some("slow"));
        assert_eq!(
            captured.exclude.as_deref(),
            Some(EXCLUDE_ARCHIVED_CHILDREN),
            "the slow-request warning logs the ?exclude= value"
        );
        assert_eq!(captured.total_ms, Some(1000));
        assert_eq!(captured.connect_ms, Some(7));
        assert_eq!(captured.live_count, Some(2));
        assert_eq!(captured.merged_count, Some(36));
        assert_eq!(captured.backend.as_deref(), Some("sqlite"));
        assert_eq!(captured.connection_lock_wait_ms, Some(12));
        assert_eq!(captured.logical_rows, Some(34));
        let forbidden = [
            "session_id",
            "session",
            "title",
            "prompt",
            "header",
            "authorization",
            "token",
            "api_key",
            "credential",
            "sql",
            "workspace",
        ];
        for name in forbidden {
            assert!(
                !captured.fields.iter().any(|field| field.contains(name)),
                "unexpected sensitive field {name}"
            );
        }
    }

    #[test]
    fn state_dir_resolves_xdg_then_home_fallback() {
        let xdg = std::ffi::OsStr::new("/tmp/xdg");
        let home = std::ffi::OsStr::new("/tmp/home");
        assert_eq!(
            state_dir_inner(Some(xdg), Some(home)),
            Some(PathBuf::from("/tmp/xdg/e-agent"))
        );
        assert_eq!(
            state_dir_inner(None, Some(home)),
            Some(PathBuf::from("/tmp/home/.local/state/e-agent"))
        );
        assert_eq!(state_dir_inner(None, None), None);
    }

    #[test]
    fn token_is_written_private_and_readable() {
        let dir = test_state_dir();
        let path = dir.join("server.token");
        let token = load_or_create_token_at(path.clone()).unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(token, contents);
        assert!(!token.is_empty());
        assert!(!token.contains('/') && !token.contains('+'));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_is_reused_across_calls() {
        // Own unique dir: test_state_dir() is shared per-process and other
        // tests remove it at the end, which would race this one in parallel.
        let dir =
            std::env::temp_dir().join(format!("e-agent-server-test-reuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.token");
        let first = load_or_create_token_at(path.clone()).unwrap();
        let second = load_or_create_token_at(path.clone()).unwrap();
        assert_eq!(
            first, second,
            "existing token must be reused, not regenerated"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn killed_notice_text_skips_when_nothing_died() {
        // 自己的死行与子会话汇总都为空 → None：扫描跳过，不注入空 Notice。
        assert_eq!(killed_notice_text(&[], &[]), None);
        assert_eq!(killed_notice_text(&[], &[]), None);
    }

    #[test]
    fn killed_notice_text_counts_own_and_subagent_tasks() {
        // 父会话自己的 2 个死 bash 行 + 2 个子会话（分别 2 / 1 条死
        // delegate 行）→ 一条汇总：N = 2 + 2 + 1 = 5，自己的任务逐行列出，
        // 子会话 label 以「、」连接成一行。
        let own = vec![
            "task 1: npm run dev".to_owned(),
            "task 2: sleep 100".to_owned(),
        ];
        let killed = vec![
            ("btw: 分析日志".to_owned(), 2usize),
            ("task: 修 bug".to_owned(), 1usize),
        ];
        let text = killed_notice_text(&own, &killed).expect("non-empty notice");
        assert!(
            text.starts_with(
                "[e-agent exited with 5 background task(s) still running; \
                 they were killed with the process. Re-run them if still needed:]"
            ),
            "got: {text}"
        );
        assert!(text.contains("task 1: npm run dev"));
        assert!(text.contains("task 2: sleep 100"));
        assert!(text.contains("被杀子会话: btw: 分析日志、task: 修 bug"));
    }

    #[test]
    fn killed_notice_text_handles_only_subagents_or_only_own() {
        // 只有子会话被杀：N 只计子会话的 delegate 行数。
        let only_subagents =
            killed_notice_text(&[], &[("sub-label".to_owned(), 3usize)]).expect("non-empty notice");
        assert!(
            only_subagents.starts_with("[e-agent exited with 3 background task(s) still running")
        );
        assert!(only_subagents.contains("被杀子会话: sub-label"));
        // 只有自己的死行：与旧格式完全一致（inject_killed_notice 的行为）。
        let only_own =
            killed_notice_text(&["task 7: cargo test".to_owned()], &[]).expect("non-empty notice");
        assert!(only_own.starts_with("[e-agent exited with 1 background task(s) still running"));
        assert!(only_own.contains("task 7: cargo test"));
        assert!(!only_own.contains("被杀子会话"));
    }

    #[test]
    fn authorized_matches_bearer_and_query_token() {
        use axum::http::Request;
        let token = "sekrit";
        let with_bearer = Request::builder()
            .uri("http://x/api/sessions")
            .header(header::AUTHORIZATION, "Bearer sekrit")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(authorized(token, &with_bearer));
        let wrong_bearer = Request::builder()
            .uri("http://x/api/sessions")
            .header(header::AUTHORIZATION, "Bearer nope")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(!authorized(token, &wrong_bearer));
        let with_query = Request::builder()
            .uri("http://x/api/sessions?token=sekrit")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(authorized(token, &with_query));
        let wrong_query = Request::builder()
            .uri("http://x/api/sessions?token=nope")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(!authorized(token, &wrong_query));
        let none = Request::builder()
            .uri("http://x/api/sessions")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(!authorized(token, &none));
    }

    #[tokio::test]
    async fn cors_preflight_and_response_headers() {
        use tower::util::ServiceExt;
        let app = router(Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(std::env::temp_dir()),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        }));
        // Preflight: answered without auth, 204 + CORS headers.
        let preflight = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/sessions")
                    .header(header::ORIGIN, "http://127.0.0.1:18766")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            preflight
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        // Authed GET: normal response + CORS header so the browser surfaces
        // real status codes instead of a generic CORS failure.
        let get = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get.status(), StatusCode::OK);
        assert_eq!(
            get.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        // 动态 API 响应必须带 Cache-Control: no-store（防浏览器缓存旧实例
        // 响应 → stale 列表误标；见 cache_control_middleware）。
        assert_eq!(
            get.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store",
            "authed GET /api/sessions must be no-store"
        );
    }

    #[tokio::test]
    async fn api_responses_are_never_cached() {
        use tower::util::ServiceExt;
        let app = router(Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(std::env::temp_dir()),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        }));
        // 未认证也带 no-store：401 同样不该被浏览器缓存复用。
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            unauth.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        // 其它动态端点（history）同规约。
        let history = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/whatever/history")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            history.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store",
            "GET /api/sessions/{{id}}/history must be no-store"
        );
    }

    #[test]
    fn status_string_is_camel_case_frontend_values() {
        use crate::runner::SessionResult;
        assert_eq!(status_string(&SessionStatus::Idle), "Idle");
        assert_eq!(status_string(&SessionStatus::Busy), "Busy");
        assert_eq!(status_string(&SessionStatus::Compacting), "Compacting");
        // Finished detail is intentionally dropped: the frontend renders the
        // chip from the bare string and never reads the result payload.
        assert_eq!(
            status_string(&SessionStatus::Finished(SessionResult::Completed(Some(
                "hi".into()
            )))),
            "Finished"
        );
        assert_eq!(
            status_string(&SessionStatus::Finished(SessionResult::Failed(
                "boom".into()
            ))),
            "Finished"
        );
    }

    #[test]
    fn status_json_is_object_with_camel_case_status() {
        use serde_json::json;
        // The frontend does `applyStatus(JSON.parse(data).status)`: the frame
        // must be an object carrying the CamelCase string. `pending_questions`
        // is always present (empty when nothing is unanswered).
        assert_eq!(
            status_json(&SessionStatus::Idle, &[]),
            json!({"status": "Idle", "pending_questions": []})
        );
        assert_eq!(
            status_json(&SessionStatus::Busy, &[]),
            json!({"status": "Busy", "pending_questions": []})
        );
        assert_eq!(
            status_json(&SessionStatus::Compacting, &[]),
            json!({"status": "Compacting", "pending_questions": []})
        );
        assert_eq!(
            status_json(
                &SessionStatus::Finished(crate::runner::SessionResult::Cancelled),
                &[]
            ),
            json!({"status": "Finished", "pending_questions": []})
        );
        let waiting = UserInputRequest {
            call_id: "call-7".into(),
            questions: vec![crate::runner::UserQuestion {
                id: "confirm".into(),
                prompt: "Continue?".into(),
                options: Vec::new(),
                free_text: false,
            }],
        };
        assert_eq!(
            status_json(&SessionStatus::WaitingInput(waiting), &[]),
            json!({"status": "WaitingInput", "call_id": "call-7",
                   "questions": [{"id": "confirm", "prompt": "Continue?"}],
                   "pending_questions": []})
        );
    }

    /// The wire shape the web JS reads: a question with options carries them
    /// (both as the blocking `WaitingInput` questions and inside
    /// `pending_questions`), while a question without options keeps exactly
    /// the old shape — no `options` key at all.
    #[test]
    fn status_json_carries_question_options_only_when_present() {
        use serde_json::json;
        let optioned = crate::runner::UserQuestion {
            id: "perm".into(),
            prompt: "Allow?".into(),
            options: vec![
                crate::runner::UserOption {
                    id: "allow-once".into(),
                    label: "允许一次".into(),
                    description: Some("仅此一次".into()),
                },
                crate::runner::UserOption {
                    id: "deny".into(),
                    label: "拒绝".into(),
                    description: None,
                },
            ],
            free_text: false,
        };
        let request = UserInputRequest {
            call_id: "call-perm".into(),
            questions: vec![optioned],
        };
        assert_eq!(
            status_json(&SessionStatus::WaitingInput(request.clone()), &[]),
            json!({"status": "WaitingInput", "call_id": "call-perm",
                   "questions": [{"id": "perm", "prompt": "Allow?", "options": [
                       {"id": "allow-once", "label": "允许一次", "description": "仅此一次"},
                       {"id": "deny", "label": "拒绝"}
                   ]}],
                   "pending_questions": []})
        );
        assert_eq!(
            status_json(&SessionStatus::Idle, std::slice::from_ref(&request)),
            json!({"status": "Idle", "pending_questions": [
                {"call_id": "call-perm", "questions": [{"id": "perm", "prompt": "Allow?",
                   "options": [
                       {"id": "allow-once", "label": "允许一次", "description": "仅此一次"},
                       {"id": "deny", "label": "拒绝"}
                   ]}]}
            ]})
        );
        // Old sessions (and free-text questions) never grow an empty key.
        assert_eq!(
            status_json(
                &SessionStatus::Idle,
                &[UserInputRequest {
                    call_id: "call-text".into(),
                    questions: vec![crate::runner::UserQuestion {
                        id: "name".into(),
                        prompt: "Your name?".into(),
                        options: Vec::new(),
                        free_text: false,
                    }],
                }]
            ),
            json!({"status": "Idle", "pending_questions": [
                {"call_id": "call-text", "questions": [{"id": "name", "prompt": "Your name?"}]}
            ]})
        );
    }

    /// A status frame carries the session's process-local asynchronous
    /// questions and drops them once the answer committed. Both halves go
    /// through the real `Shared` map (`SessionHandle::pending_questions`).
    #[test]
    fn status_json_carries_pending_questions_until_answered() {
        use serde_json::json;
        let (handle, emitter, _receiver) = crate::runner::session_test_channel();
        let request = UserInputRequest {
            call_id: "call-async".into(),
            questions: vec![crate::runner::UserQuestion {
                id: "name".into(),
                prompt: "Your name?".into(),
                options: Vec::new(),
                free_text: false,
            }],
        };
        assert!(handle.pending_questions().is_empty());
        emitter.register_pending_question(request.clone());
        assert_eq!(
            status_json(&SessionStatus::Idle, &handle.pending_questions()),
            json!({"status": "Idle", "pending_questions": [
                {"call_id": "call-async",
                 "questions": [{"id": "name", "prompt": "Your name?"}]}
            ]})
        );
        // The prompt endpoint routes through `submit_prompt_with_call_id`,
        // which claims the asynchronous question instead of queueing a
        // prompt.
        assert_eq!(
            handle.submit_prompt_with_call_id(Some("call-async".into()), "Ada".into()),
            PromptSubmission::Answered
        );
        assert_eq!(
            handle.submit_prompt_with_call_id(Some("call-async".into()), "Ada".into()),
            PromptSubmission::Conflict
        );
        // The runner removes the registration only after the durable Notice
        // commit; the status frame then no longer advertises it.
        emitter.resolve_pending_question("call-async");
        assert_eq!(
            status_json(&SessionStatus::Idle, &handle.pending_questions()),
            json!({"status": "Idle", "pending_questions": []})
        );
    }

    /// Exercise the actual list response, including the compact sidebar mode,
    /// against the process-local pending map and the answer-commit boundary:
    /// `pending_question` and the snapshot's complete `pending_question_ids`
    /// track async answers for the main registry (a parent-linked session
    /// resumed there included), never leak answer bodies, keep a rejected
    /// answer at 400, stay pending through claim until the runner removes
    /// them, and clear on Finished. Subagent registry handles are absent on
    /// purpose: a real delegate/btw/fork runner installs no answering
    /// frontend, so `request_user_input` fails back to its model.
    #[tokio::test]
    async fn list_pending_question_tracks_answers_and_sidebar_ids() {
        use crate::runner::{SessionResult, UserOption, UserQuestion};

        // The one list read: a bare array in full mode, a sidebar object in
        // compact mode. Neither may leak question data — only the bool.
        async fn list(state: &Arc<AppState>, sidebar: bool) -> serde_json::Value {
            let response = list_sessions(
                State(state.clone()),
                Query(ListSessionsQuery {
                    exclude: None,
                    mode: sidebar.then(|| "sidebar".to_owned()),
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let body = String::from_utf8(body.to_vec()).unwrap();
            for secret in [
                "private-prompt",
                "private-call",
                "private-id",
                "private-option",
            ] {
                assert!(!body.contains(secret), "list leaked {secret}: {body}");
            }
            assert!(!body.contains("\"pending_questions\""), "{body}");
            serde_json::from_str(&body).unwrap()
        }
        fn rows(value: &serde_json::Value, sidebar: bool) -> Vec<serde_json::Value> {
            let rows = if sidebar { &value["sessions"] } else { value };
            rows.as_array().unwrap().clone()
        }
        /// The workspace-wide answer list, always serialized: a missing key is
        /// a failure (`[]` is the authoritative "nothing waits").
        fn pending_ids(value: &serde_json::Value) -> Vec<String> {
            value["pending_question_ids"]
                .as_array()
                .expect("sidebar snapshot always carries pending_question_ids")
                .iter()
                .map(|id| id.as_str().unwrap().to_owned())
                .collect()
        }
        fn row<'a>(rows: &'a [serde_json::Value], id: &str) -> &'a serde_json::Value {
            rows.iter()
                .find(|row| row["id"] == id)
                .unwrap_or_else(|| panic!("no {id} row in {rows:?}"))
        }
        /// The compact sidebar's row-level fallback flag for one live row.
        async fn sidebar_pending(state: &Arc<AppState>, id: &str) -> serde_json::Value {
            row(&rows(&list(state, true).await, true), id)["pending_question"].clone()
        }
        fn question(call: &str) -> UserInputRequest {
            UserInputRequest {
                call_id: format!("private-call-{call}"),
                questions: vec![UserQuestion {
                    id: "private-id".into(),
                    prompt: "private-prompt".into(),
                    options: vec![UserOption {
                        id: "yes".into(),
                        label: "private-option".into(),
                        description: None,
                    }],
                    free_text: false,
                }],
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let state = rooted_state(crate::session_factory::SessionFactory::test_factory(
            root.clone(),
        ));
        for id in ["root", "main-child", "historical"] {
            SessionStore::Jsonl
                .create_meta(
                    &root,
                    id,
                    Some("test-model"),
                    None,
                    (id != "root").then_some("root"),
                    None,
                    None,
                )
                .await
                .unwrap();
        }
        let (handle, emitter, mut commands) = crate::runner::session_test_channel();
        emitter.allow_user_input();
        emitter.set_status(SessionStatus::Busy);
        state
            .registry
            .insert("root".into(), live_session_with_handle(handle));
        let (main_handle, main_emitter, _main_commands) = crate::runner::session_test_channel();
        main_emitter.allow_user_input();
        main_emitter.set_status(SessionStatus::Busy);
        state
            .registry
            .insert("main-child".into(), live_session_with_handle(main_handle));

        // The full list carries every stored session — the inactive historical
        // child included — and the bool is its only pending information.
        let full = rows(&list(&state, false).await, false);
        assert_eq!(row(&full, "root")["pending_question"], false);
        // A parent-linked row in the MAIN registry keeps its own handle state
        // (and keeps its parent link); no subagent-registry lookup touches it.
        assert_eq!(row(&full, "main-child")["parent_session_id"], "root");
        assert_eq!(row(&full, "main-child")["pending_question"], false);
        assert_eq!(row(&full, "historical")["pending_question"], false);
        assert!(
            pending_ids(&list(&state, true).await).is_empty(),
            "an empty array ships even when nothing waits"
        );

        emitter.register_pending_question(question("one"));
        emitter.register_pending_question(question("two"));
        main_emitter.register_pending_question(question("main"));
        for sidebar in [false, true] {
            let listed = rows(&list(&state, sidebar).await, sidebar);
            assert_eq!(row(&listed, "root")["status"], "Busy");
            assert_eq!(row(&listed, "root")["pending_question"], true);
            assert_eq!(row(&listed, "main-child")["pending_question"], true);
            // List contract: the compact window keeps pinned rows, recent
            // roots and those roots' LIVE children, so an inactive historical
            // child is only aggregated (`child_counts`/`totals`), never a row.
            if sidebar {
                assert!(
                    listed.iter().all(|row| row["id"] != "historical"),
                    "no inactive historical child row in the compact window"
                );
            } else {
                assert_eq!(row(&listed, "historical")["pending_question"], false);
            }
        }
        let mut ids = pending_ids(&list(&state, true).await);
        ids.sort();
        assert_eq!(
            ids,
            vec!["main-child".to_owned(), "root".to_owned()],
            "the workspace-wide id list covers every pending session, rendering \
             or not, and never carries the unpending historical row"
        );

        // A rejected answer cannot clear the flag. An accepted answer stays
        // pending through claim until the runner commits and removes it.
        let post_answer = |call_id: &str, answer: &str| {
            Request::builder()
                .method("POST")
                .uri("/api/sessions/root/prompt")
                .header(header::AUTHORIZATION, "Bearer sekrit")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({"call_id": call_id, "text": answer}).to_string(),
                ))
                .unwrap()
        };
        async fn answer_status(app: Router, request: Request<Body>) -> StatusCode {
            use tower::util::ServiceExt as _;
            app.oneshot(request).await.unwrap().status()
        }
        let app = router(state.clone());
        assert_eq!(
            answer_status(app.clone(), post_answer("private-call-one", "bad")).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(sidebar_pending(&state, "root").await, true);
        assert_eq!(
            answer_status(app.clone(), post_answer("private-call-one", "yes")).await,
            StatusCode::ACCEPTED
        );
        assert!(matches!(
            commands.try_recv(),
            Ok(SessionCommand::Answer { call_id, .. }) if call_id == "private-call-one"
        ));
        assert_eq!(sidebar_pending(&state, "root").await, true);
        emitter.resolve_pending_question("private-call-one");
        assert_eq!(
            sidebar_pending(&state, "root").await,
            true,
            "the second question still waits"
        );
        assert_eq!(
            answer_status(app, post_answer("private-call-two", "yes")).await,
            StatusCode::ACCEPTED
        );
        assert!(matches!(
            commands.try_recv(),
            Ok(SessionCommand::Answer { call_id, .. }) if call_id == "private-call-two"
        ));
        assert_eq!(sidebar_pending(&state, "root").await, true);
        emitter.resolve_pending_question("private-call-two");
        assert_eq!(sidebar_pending(&state, "root").await, false);
        assert_eq!(sidebar_pending(&state, "main-child").await, true);
        assert_eq!(
            pending_ids(&list(&state, true).await),
            vec!["main-child".to_owned()],
            "an answered session leaves the workspace-wide list"
        );
        main_emitter.set_status(SessionStatus::Finished(SessionResult::Completed(None)));
        assert_eq!(sidebar_pending(&state, "main-child").await, false);
        assert!(
            pending_ids(&list(&state, true).await).is_empty(),
            "Finished clears the workspace-wide list"
        );
    }

    #[tokio::test]
    async fn prompt_endpoint_answers_waiting_and_queues_ordinary_prompt() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;
        let state = test_app_state("sekrit");
        let (handle, emitter, _receiver) = crate::runner::session_test_channel();
        emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
            call_id: "http-call".into(),
            questions: vec![crate::runner::UserQuestion {
                id: "q".into(),
                prompt: "?".into(),
                options: Vec::new(),
                free_text: false,
            }],
        }));
        state.registry.insert(
            "http-input".into(),
            live_session_with_handle(handle.clone()),
        );
        let app = router(state);
        let request = |text: &str| {
            Request::builder()
                .uri("/api/sessions/http-input/prompt")
                .method("POST")
                .header(header::AUTHORIZATION, "Bearer sekrit")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"text":"{text}"}}"#)))
                .unwrap()
        };
        let request_with_id = |text: &str| {
            Request::builder()
                .uri("/api/sessions/http-input/prompt")
                .method("POST")
                .header(header::AUTHORIZATION, "Bearer sekrit")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"text":"{text}","call_id":"http-call"}}"#
                )))
                .unwrap()
        };
        assert_eq!(
            app.clone()
                .oneshot(request_with_id("Ada"))
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        assert_eq!(
            app.clone()
                .oneshot(request("duplicate"))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            app.clone()
                .oneshot(request("duplicate-2"))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        // Use a fresh non-waiting handle for the ordinary prompt control.
        let normal_state = test_app_state("sekrit");
        let (normal, normal_emitter, _normal_receiver) = crate::runner::session_test_channel();
        normal_emitter.set_status(SessionStatus::Idle);
        normal_state
            .registry
            .insert("http-normal".into(), live_session_with_handle(normal));
        let normal_app = router(normal_state);
        assert_eq!(
            normal_app
                .oneshot(
                    Request::builder()
                        .uri("/api/sessions/http-normal/prompt")
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"text":"ordinary"}"#))
                        .unwrap()
                )
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
    }

    /// The prompt endpoint has TWO body shapes: a plain `text` (optionally
    /// bound to a one-question request by `call_id`) and a complete structured
    /// `answers` set with `call_id`. Mixing them, or sending answers with no
    /// request id, is a 400 — the server never guesses which shape the human
    /// meant, and the shape check runs before any session lookup. A complete
    /// answer set for a two-question request is accepted and reaches the runner
    /// as one `Answer` command carrying BOTH answers.
    #[tokio::test]
    async fn prompt_endpoint_accepts_only_complete_well_formed_answer_sets() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::runner::SessionCommand;
        let state = test_app_state("sekrit");
        let (handle, emitter, mut receiver) = crate::runner::session_test_channel();
        emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
            call_id: "http-multi".into(),
            questions: vec![
                crate::runner::UserQuestion {
                    id: "region".into(),
                    prompt: "部署区域？".into(),
                    options: Vec::new(),
                    free_text: true,
                },
                crate::runner::UserQuestion {
                    id: "note".into(),
                    prompt: "还有什么？".into(),
                    options: Vec::new(),
                    free_text: true,
                },
            ],
        }));
        state.registry.insert(
            "http-multi".into(),
            live_session_with_handle(handle.clone()),
        );
        let app = router(state);
        let post = |body: &'static str| {
            Request::builder()
                .uri("/api/sessions/http-multi/prompt")
                .method("POST")
                .header(header::AUTHORIZATION, "Bearer sekrit")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        // Both shapes at once: refused, never merged.
        assert_eq!(
            app.clone()
                .oneshot(post(
                    r#"{"text":"华东","call_id":"http-multi","answers":[{"id":"region","text":"华东"}]}"#
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        // A structured answer set with no request id: refused, never queued.
        assert_eq!(
            app.clone()
                .oneshot(post(r#"{"answers":[{"id":"region","text":"华东"}]}"#))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        // A partial set leaves the request answerable and is a 400.
        assert_eq!(
            app.clone()
                .oneshot(post(
                    r#"{"call_id":"http-multi","answers":[{"id":"region","text":"华东"}]}"#
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert!(receiver.try_recv().is_err(), "nothing was answered");
        // The complete set answers the open request in one command.
        assert_eq!(
            app.clone()
                .oneshot(post(
                    r#"{"call_id":"http-multi","answers":[{"id":"note","text":"没有"},{"id":"region","text":"华东"}]}"#
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        match receiver.try_recv().expect("an answer command") {
            SessionCommand::Answer {
                call_id,
                answers,
                option,
            } => {
                assert_eq!(call_id, "http-multi");
                assert_eq!(option, None, "neither question offers options");
                assert_eq!(
                    answers,
                    vec![
                        ("region".to_owned(), "华东".to_owned()),
                        ("note".to_owned(), "没有".to_owned())
                    ],
                    "answers are ordered by the request's own questions"
                );
            }
            _ => panic!("expected a structured answer command"),
        }
    }

    /// `free_text` is opt-in per question: the same POST is 202 for a question
    /// that offers its options as suggestions and stays 400 (with the allowed
    /// ids) for a strict one — an ACP permission question must never have a
    /// non-option approval accepted.
    #[tokio::test]
    async fn prompt_endpoint_takes_free_text_only_where_the_question_allows_it() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;
        let state = test_app_state("sekrit");
        let (handle, emitter, _receiver) = crate::runner::session_test_channel();
        emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
            call_id: "http-suggest".into(),
            questions: vec![crate::runner::UserQuestion {
                id: "region".into(),
                prompt: "部署区域？".into(),
                options: vec![crate::runner::UserOption {
                    id: "cn-east".into(),
                    label: "华东".into(),
                    description: None,
                }],
                free_text: true,
            }],
        }));
        state.registry.insert(
            "http-suggest".into(),
            live_session_with_handle(handle.clone()),
        );
        let strict_state = test_app_state("sekrit");
        let (strict, strict_emitter, _strict_receiver) = crate::runner::session_test_channel();
        strict_emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
            call_id: "http-strict".into(),
            questions: vec![crate::runner::UserQuestion {
                id: "permission".into(),
                prompt: "Allow?".into(),
                options: vec![crate::runner::UserOption {
                    id: "allow-once".into(),
                    label: "允许一次".into(),
                    description: None,
                }],
                free_text: false,
            }],
        }));
        strict_state.registry.insert(
            "http-strict".into(),
            live_session_with_handle(strict.clone()),
        );
        let request = |session: &str, text: &str, call_id: &str| {
            Request::builder()
                .uri(format!("/api/sessions/{session}/prompt"))
                .method("POST")
                .header(header::AUTHORIZATION, "Bearer sekrit")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"text":"{text}","call_id":"{call_id}"}}"#
                )))
                .unwrap()
        };
        let suggest_app = router(state);
        assert_eq!(
            suggest_app
                .clone()
                .oneshot(request("http-suggest", "就用华南", "http-suggest"))
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        let strict_app = router(strict_state);
        let rejected = strict_app
            .clone()
            .oneshot(request("http-strict", "sure go ahead", "http-strict"))
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        let body = String::from_utf8(
            axum::body::to_bytes(rejected.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            body.contains("not an option of this question")
                && body.contains("allowed ids: allow-once"),
            "{body}"
        );
    }

    /// `POST /api/sessions/{id}/prompt` accepts `images: [{mime, data}]`
    /// (pure base64, transport-only): validates/stores the real bytes in the
    /// content-addressed image store, forwards ONLY `ImagePart` references
    /// through the session queue, allows an empty text with images, and
    /// requires the same authentication as every other `/api/*` route.
    #[tokio::test]
    async fn prompt_endpoint_accepts_images_stores_bytes_and_forwards_references() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let _env_lock = IMAGE_STORE_ENV_LOCK.lock().await;
        let _env_guard = set_image_store_env();
        let state = test_app_state("sekrit");
        let (handle, emitter, mut receiver) = crate::runner::session_test_channel();
        emitter.set_status(SessionStatus::Idle);
        state.registry.insert(
            "web-images".into(),
            live_session_with_handle(handle.clone()),
        );
        let app = router(state);
        let png_a = test_png(2, 2);
        let png_b = test_png(3, 1);
        let b64 = |bytes: &[u8]| {
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
        };
        let b64_a = b64(&png_a);
        let b64_b = b64(&png_b);
        let hash_a = crate::agent::image_sha256(&png_a);
        let hash_b = crate::agent::image_sha256(&png_b);

        // Unauthenticated image prompts are rejected before any parsing.
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/web-images/prompt")
                    .method("POST")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "text": "describe",
                            "images": [{"mime": "image/png", "data": b64_a}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Text + image: a client-supplied hash is ignored; the server
        // computes the content address from the decoded bytes.
        let (status, body) = post_prompt(
            &app,
            "web-images",
            serde_json::json!({
                "text": "describe",
                "images": [{"mime": "image/png", "data": b64_a, "hash": "deadbeef"}]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        match receiver.try_recv().expect("queued image prompt") {
            SessionCommand::PromptWithImages { text, images } => {
                assert_eq!(text, "describe");
                assert_eq!(
                    images,
                    vec![crate::agent::ImagePart {
                        hash: hash_a.clone(),
                        mime: "image/png".into(),
                    }]
                );
            }
            _ => panic!("expected a PromptWithImages command"),
        }
        assert_eq!(
            std::fs::read(
                crate::agent::image_store_dir()
                    .expect("test store")
                    .join(&hash_a)
            )
            .unwrap(),
            png_a
        );

        // Non-empty images allow an empty text (image-only prompt).
        let (status, body) = post_prompt(
            &app,
            "web-images",
            serde_json::json!({"images": [{"mime": "image/png", "data": b64_b}]}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        match receiver.try_recv().expect("queued image-only prompt") {
            SessionCommand::PromptWithImages { text, images } => {
                assert_eq!(text, "");
                assert_eq!(
                    images,
                    vec![crate::agent::ImagePart {
                        hash: hash_b.clone(),
                        mime: "image/png".into(),
                    }]
                );
            }
            _ => panic!("expected a PromptWithImages command"),
        }

        // Multiple images keep their client order.
        let (status, body) = post_prompt(
            &app,
            "web-images",
            serde_json::json!({
                "text": "both",
                "images": [
                    {"mime": "image/png", "data": b64_b},
                    {"mime": "image/png", "data": b64_a}
                ]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        match receiver.try_recv().expect("queued multi-image prompt") {
            SessionCommand::PromptWithImages { images, .. } => {
                assert_eq!(
                    images
                        .iter()
                        .map(|image| image.hash.as_str())
                        .collect::<Vec<_>>(),
                    vec![hash_b.as_str(), hash_a.as_str()]
                );
            }
            _ => panic!("expected a PromptWithImages command"),
        }

        // The stored bytes are served by the existing image endpoint.
        let got = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/images/{hash_a}?mime=image/png&token=sekrit"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(got.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(got.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), png_a.as_slice());
    }

    #[tokio::test]
    async fn prompt_endpoint_rejects_invalid_images_and_answer_shapes() {
        let _env_lock = IMAGE_STORE_ENV_LOCK.lock().await;
        let _env_guard = set_image_store_env();
        let state = test_app_state("sekrit");
        let (handle, emitter, mut receiver) = crate::runner::session_test_channel();
        emitter.set_status(SessionStatus::Idle);
        state
            .registry
            .insert("web-bad".into(), live_session_with_handle(handle));
        let app = router(state);

        let waiting_state = test_app_state("sekrit");
        let (waiting, waiting_emitter, _waiting_receiver) = crate::runner::session_test_channel();
        waiting_emitter.set_status(SessionStatus::WaitingInput(UserInputRequest {
            call_id: "call-wait".into(),
            questions: vec![crate::runner::UserQuestion {
                id: "q".into(),
                prompt: "?".into(),
                options: Vec::new(),
                free_text: true,
            }],
        }));
        waiting_state
            .registry
            .insert("web-wait-img".into(), live_session_with_handle(waiting));
        let waiting_app = router(waiting_state);

        let png = test_png(2, 2);
        let b64 = |bytes: &[u8]| {
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
        };
        let b64_png = b64(&png);
        let image = |mime: &str, data: &str| serde_json::json!({"mime": mime, "data": data});

        let cases: Vec<(serde_json::Value, &str)> = vec![
            (serde_json::json!({}), "must not be empty"),
            (
                serde_json::json!({"images": [image("image/png", "@@@")]}),
                "base64",
            ),
            (
                serde_json::json!({"images": [image("image/png", "")]}),
                "empty",
            ),
            (
                serde_json::json!({"images": [image("image/svg+xml", &b64_png)]}),
                "unsupported image mime",
            ),
            (
                serde_json::json!({"images": [image("image/jpeg", &b64_png)]}),
                "does not match",
            ),
            (
                serde_json::json!({"images": [image("image/png", &b64(b"not an image"))]}),
                "cannot determine",
            ),
            (
                serde_json::json!({"images": [image("image/png", &b64(&png[..8]))]}),
                "dimensions",
            ),
            (
                serde_json::json!({"images": vec![image("image/png", &b64_png); 5]}),
                "at most 4",
            ),
            (
                serde_json::json!({
                    "text": "x",
                    "call_id": "call-wait",
                    "images": [image("image/png", &b64_png)]
                }),
                "call_id",
            ),
            (
                serde_json::json!({
                    "call_id": "call-wait",
                    "answers": [{"id": "q", "text": "a"}],
                    "images": [image("image/png", &b64_png)]
                }),
                "answers",
            ),
        ];
        for (body, expected) in cases {
            let (status, detail) = post_prompt(&app, "web-bad", body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{expected}: {detail}");
            assert!(
                detail.contains(expected),
                "{expected} missing from {detail:?}"
            );
        }
        // WaitingInput never accepts an image as the answer.
        let (status, detail) = post_prompt(
            &waiting_app,
            "web-wait-img",
            serde_json::json!({"images": [image("image/png", &b64_png)]}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{detail}");
        assert!(detail.contains("waiting"), "{detail}");
        assert!(
            receiver.try_recv().is_err(),
            "no rejected image request may reach the session queue"
        );
    }

    #[test]
    fn validate_prompt_image_enforces_size_format_and_dimensions() {
        let png = test_png(1, 1);
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png);
        assert!(validate_prompt_image("image/png", &b64).is_ok());
        assert!(
            validate_prompt_image("image/jpeg", &b64)
                .unwrap_err()
                .contains("does not match")
        );
        let huge_b64 = "A".repeat(4 * crate::agent::IMAGE_MAX_BYTES.div_ceil(3) + 1);
        assert!(
            validate_prompt_image("image/png", &huge_b64)
                .unwrap_err()
                .contains("base64 payload exceeds")
        );
        let oversized_dimensions = test_png(12_001, 1);
        let oversized_b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            &oversized_dimensions,
        );
        assert!(
            validate_prompt_image("image/png", &oversized_b64)
                .unwrap_err()
                .contains("decode limit")
        );
    }

    #[test]
    fn prepare_prompt_images_enforces_total_raw_byte_budget() {
        let _env_lock = IMAGE_STORE_ENV_LOCK.blocking_lock();
        let _env_guard = set_image_store_env();
        let mut padded = test_png(1, 1);
        // Trailing bytes after IEND are ignored by the decoder but still
        // count toward the raw-byte budget; two copies exceed 10 MiB.
        padded.resize(5_300_000, 0);
        let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &padded);
        let image = || PromptImageBody {
            mime: "image/png".into(),
            data: data.clone(),
        };
        let error = prepare_prompt_images(vec![image(), image()]).unwrap_err();
        assert!(error.1.contains("total image payload exceeds"));
    }

    #[tokio::test]
    async fn prompt_endpoint_keeps_text_body_limit_but_allows_images_past_it() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let _env_lock = IMAGE_STORE_ENV_LOCK.lock().await;
        let _env_guard = set_image_store_env();
        let state = test_app_state("sekrit");
        let (handle, emitter, mut receiver) = crate::runner::session_test_channel();
        emitter.set_status(SessionStatus::Idle);
        state
            .registry
            .insert("web-limit".into(), live_session_with_handle(handle));
        let app = router(state);
        let big_text = "a".repeat(PROMPT_TEXT_BODY_LIMIT);
        let (status, detail) =
            post_prompt(&app, "web-limit", serde_json::json!({"text": big_text})).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{detail}");

        let png = test_png(1, 1);
        let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png);
        let (status, detail) = post_prompt(
            &app,
            "web-limit",
            serde_json::json!({
                "text": big_text,
                "images": [{"mime": "image/png", "data": data}]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{detail}");
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionCommand::PromptWithImages { .. })
        ));

        // Other routes keep axum's original 2 MiB body limit.
        let other = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/web-limit/btw")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"prompt": big_text}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(other.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn waiting_input_metadata_is_live_but_not_model_busy() {
        assert_eq!(
            status_string(&SessionStatus::WaitingInput(UserInputRequest {
                call_id: "c".into(),
                questions: vec![],
            })),
            "WaitingInput"
        );
        let status = SessionStatus::WaitingInput(UserInputRequest {
            call_id: "c".into(),
            questions: vec![],
        });
        assert!(!matches!(
            status,
            SessionStatus::Busy | SessionStatus::Compacting
        ));
    }

    #[test]
    fn agent_events_serialize_tagged() {
        let value = serde_json::to_value(AgentEvent::ToolCall {
            name: "bash".into(),
            arguments: "ls".into(),
            call_id: None,
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({"type": "tool_call", "data": {"name": "bash", "arguments": "ls"}})
        );
        let some_result = serde_json::to_value(AgentEvent::ToolResult {
            is_error: false,
            content: "ok".into(),
            images: vec![],
            call_id: Some("call-2".into()),
        })
        .unwrap();
        assert_eq!(some_result["data"]["call_id"], "call-2");
        assert!(some_result["data"].get("images").is_none());
        let image_result = serde_json::to_value(AgentEvent::ToolResult {
            is_error: false,
            content: "image result".into(),
            images: vec![crate::agent::ImagePart {
                hash: "abc".into(),
                mime: "image/png".into(),
            }],
            call_id: Some("call-image".into()),
        })
        .unwrap();
        assert_eq!(image_result["data"]["is_error"], false);
        assert_eq!(image_result["data"]["content"], "image result");
        assert_eq!(image_result["data"]["call_id"], "call-image");
        assert_eq!(image_result["data"]["images"][0]["hash"], "abc");
        assert_eq!(image_result["data"]["images"][0]["mime"], "image/png");
        assert_eq!(
            serde_json::to_value(AgentEvent::Notice("hi".into())).unwrap(),
            serde_json::json!({"type": "notice", "data": "hi"})
        );
        assert_eq!(
            serde_json::to_value(AgentEvent::Display("hi".into())).unwrap(),
            serde_json::json!({"type": "display", "data": "hi"})
        );
    }

    /// Frontend contract: live SSE frames are named after the Rust variant
    /// (CamelCase) — `applyLiveEvent` switches on these exact strings.
    #[test]
    fn event_name_is_camel_case_variant() {
        let name = |event: &AgentEvent| event_name(event);
        assert_eq!(name(&AgentEvent::PromptQueued("x".into())), "PromptQueued");
        assert_eq!(name(&AgentEvent::PromptConsumed), "PromptConsumed");
        assert_eq!(
            name(&AgentEvent::UserPrompt {
                text: "x".into(),
                images: vec![]
            }),
            "UserPrompt"
        );
        assert_eq!(
            name(&AgentEvent::AssistantText("x".into())),
            "AssistantText"
        );
        assert_eq!(
            name(&AgentEvent::AssistantDelta("x".into())),
            "AssistantDelta"
        );
        assert_eq!(
            name(&AgentEvent::ReasoningDelta("x".into())),
            "ReasoningDelta"
        );
        assert_eq!(
            name(&AgentEvent::ToolCall {
                name: "bash".into(),
                arguments: "ls".into(),
                call_id: None,
            }),
            "ToolCall"
        );
        assert_eq!(
            name(&AgentEvent::ToolResult {
                is_error: false,
                content: "o".into(),
                images: vec![],
                call_id: None,
            }),
            "ToolResult"
        );
        assert_eq!(name(&AgentEvent::Notice("x".into())), "Notice");
        assert_eq!(name(&AgentEvent::Display("x".into())), "Display");
        assert_eq!(name(&AgentEvent::Error("x".into())), "Error");
        assert_eq!(
            name(&AgentEvent::BackgroundCompleted {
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
            }),
            "BackgroundCompleted"
        );
        assert_eq!(
            name(&AgentEvent::BackgroundCompletionNotice {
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
            }),
            "BackgroundCompletionNotice"
        );
        assert_eq!(
            name(&AgentEvent::Usage {
                context_input: 1,
                context_window: None,
                session: crate::agent::Usage {
                    input_tokens: 1,
                    output_tokens: 2,
                    ..Default::default()
                },
            }),
            "Usage"
        );
    }

    /// Frontend contract: live payloads are flat — fields at the top level,
    /// matching the keys `pickText` and the per-event handlers read. The
    /// `{type,data}` serde shape would make `pickText`'s Object.values
    /// fallback return the snake_case `type` tag instead of the real text.
    #[test]
    fn event_payload_is_flat_for_frontend() {
        use serde_json::json;
        assert_eq!(
            event_payload(&AgentEvent::UserPrompt {
                text: "hello".into(),
                images: vec![]
            }),
            json!({"text": "hello"})
        );
        assert_eq!(
            event_payload(&AgentEvent::AssistantText("done".into())),
            json!({"text": "done"})
        );
        assert_eq!(
            event_payload(&AgentEvent::AssistantDelta("正在".into())),
            json!({"delta": "正在"})
        );
        assert_eq!(
            event_payload(&AgentEvent::ReasoningDelta("推理".into())),
            json!({"delta": "推理"})
        );
        assert_eq!(
            event_payload(&AgentEvent::ToolCall {
                name: "bash".into(),
                arguments: "ls".into(),
                call_id: None,
            }),
            json!({"name": "bash", "arguments": "ls", "call_id": null})
        );
        assert_eq!(
            event_payload(&AgentEvent::ToolResult {
                is_error: true,
                content: "boom".into(),
                images: vec![],
                call_id: None,
            }),
            json!({"is_error": true, "content": "boom", "call_id": null})
        );
        assert_eq!(
            event_payload(&AgentEvent::ToolResult {
                is_error: false,
                content: "image result".into(),
                images: vec![crate::agent::ImagePart {
                    hash: "abc".into(),
                    mime: "image/png".into()
                }],
                call_id: Some("c".into()),
            }),
            json!({"is_error": false, "content": "image result", "call_id": "c", "images": [{"hash": "abc", "mime": "image/png"}]})
        );
        assert_eq!(
            event_payload(&AgentEvent::Notice("hi".into())),
            json!({"text": "hi"})
        );
        assert_eq!(
            event_payload(&AgentEvent::Display("hi".into())),
            json!({"text": "hi"})
        );
        assert_eq!(
            event_payload(&AgentEvent::Error("bad".into())),
            json!({"error": "bad"})
        );
        assert_eq!(
            event_payload(&AgentEvent::BackgroundCompleted {
                archived_only: false,
                id: 7,
                output: "ok".into(),
                label: Some("cargo".into()),
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: None,
                cancellation_source: Some(CancellationSource::User),
            }),
            json!({"id": 7, "output": "ok", "label": "cargo",
                   "started_at_ms": null, "duration_ms": null, "exit_code": null,
                   "signal": null, "status": null, "kind": null,
                   "cancellation_source": "user", "archived_only": false})
        );
        assert_eq!(
            event_payload(&AgentEvent::BackgroundCompletionNotice {
                archived_only: false,
                id: 7,
                output: "ok".into(),
                label: None,
                started_at_ms: Some(1_700_000_000_000u64),
                duration_ms: Some(42),
                exit_code: Some(0),
                signal: None,
                status: Some("completed".into()),
                kind: Some("bash".into()),
                cancellation_source: None,
            }),
            json!({"id": 7, "output": "ok", "label": null,
                   "started_at_ms": 1_700_000_000_000u64, "duration_ms": 42, "exit_code": 0,
                   "signal": null, "status": "completed", "kind": "bash",
                   "archived_only": false})
        );
        assert_eq!(
            event_payload(&AgentEvent::Usage {
                context_input: 1234,
                context_window: Some(4096),
                session: crate::agent::Usage {
                    input_tokens: 100,
                    output_tokens: 50,
                    ..Default::default()
                },
            }),
            json!({"context_input": 1234, "context_window": 4096, "session": {"input_tokens": 100, "output_tokens": 50}})
        );
    }

    /// Summary machinery: substantive counting skips streaming deltas and
    /// transient queue projections; the digest keeps the newest `max`
    /// substantive events in chronological order.
    #[test]
    fn summary_substantive_count_and_digest() {
        let events = vec![
            AgentEvent::PromptQueued("queued".into()),
            AgentEvent::UserPrompt {
                text: "帮我修 bug".into(),
                images: vec![],
            },
            AgentEvent::AssistantDelta("增量".into()),
            AgentEvent::AssistantText("我先看看".into()),
            AgentEvent::ToolCall {
                name: "bash".into(),
                arguments: "cargo build".into(),
                call_id: None,
            },
            AgentEvent::ToolResult {
                is_error: false,
                content: "ok".into(),
                images: vec![],
                call_id: None,
            },
            AgentEvent::ReasoningDelta("思考".into()),
            AgentEvent::Notice("后台任务完成".into()),
            AgentEvent::BackgroundCompletionNotice {
                archived_only: false,
                id: 1,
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
            AgentEvent::Usage {
                context_input: 1,
                context_window: None,
                session: crate::agent::Usage {
                    input_tokens: 1,
                    output_tokens: 0,
                    ..Default::default()
                },
            },
        ];
        // Substantive: UserPrompt, AssistantText, ToolCall, ToolResult,
        // BackgroundCompletionNotice = 5. PromptQueued/AssistantDelta/
        // ReasoningDelta/Notice/Usage are not counted.
        assert_eq!(substantive_count(&events), 5);
        let digest = digest_recent(&events, 3);
        assert_eq!(
            digest,
            "调用工具 bash: cargo build\n工具结果: ok\n后台任务完成: done"
        );
        // `max` caps from the newest side.
        let digest2 = digest_recent(&events, 2);
        assert_eq!(digest2, "工具结果: ok\n后台任务完成: done");
        // All-transient log -> empty digest (no model call).
        assert_eq!(
            digest_recent(
                &[
                    AgentEvent::PromptQueued("q".into()),
                    AgentEvent::AssistantDelta("d".into())
                ],
                20
            ),
            ""
        );
    }

    /// Summary cache + endpoint: put/get roundtrip; 404 when the session is
    /// unknown or live but not yet summarized; 200 + `{"summary","at"}`
    /// once a summary exists.
    #[tokio::test]
    async fn summary_cache_and_endpoint() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let state = test_app_state("sekrit");
        let app = router(state.clone());

        // Unknown session -> 404 (registry miss before the cache is read).
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/nope/summary")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // Live session without a cached summary -> 404 (pet falls back).
        let (id, session, _commands) = live_session("web-abc");
        state.registry.insert(id.clone(), session.clone());
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/summary"))
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // Cached summary -> 200 with the full (pet) text + rfc3339 timestamp.
        summary_put(
            &state,
            &id,
            "调试沙盒编译".to_owned(),
            "正在调试 Windows 沙盒编译错误".to_owned(),
        );
        assert!(summary_get(&state, &id).is_some());
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/summary"))
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["summary"], "正在调试 Windows 沙盒编译错误");
        // chrono's `to_rfc3339()` renders UTC as "+00:00" (not "Z").
        let at = value["at"].as_str().expect("at is a string");
        assert!(!at.is_empty() && at.contains('T') && at.ends_with("+00:00"));
    }

    #[test]
    fn prompt_body_accepts_text_and_prompt() {
        // The frontend sends `JSON.stringify({ text })`.
        let via_text: PromptBody = serde_json::from_str(r#"{"text": "hi"}"#).unwrap();
        assert_eq!(via_text.prompt.as_deref(), Some("hi"));
        assert_eq!(via_text.call_id, None);
        assert!(via_text.answers.is_none());
        let via_prompt: PromptBody =
            serde_json::from_str(r#"{"prompt": "hi", "call_id":"c-1"}"#).unwrap();
        assert_eq!(via_prompt.prompt.as_deref(), Some("hi"));
        assert_eq!(via_prompt.call_id.as_deref(), Some("c-1"));
        // The structured multi-question answer set carries no plain text.
        let via_answers: PromptBody = serde_json::from_str(
            r#"{"call_id":"c-2","answers":[{"id":"region","text":"华东"},{"id":"env","text":"prod"}]}"#,
        )
        .unwrap();
        assert_eq!(via_answers.call_id.as_deref(), Some("c-2"));
        assert!(via_answers.prompt.is_none());
        let answers = via_answers.answers.expect("answers are parsed");
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0].id, "region");
        assert_eq!(answers[0].text, "华东");
        assert_eq!(answers[1].id, "env");
        assert_eq!(answers[1].text, "prod");
    }

    #[test]
    fn create_session_body_parses_initial_prompt() {
        let with_prompt: CreateSessionBody =
            serde_json::from_str(r#"{"initial_prompt": "hi"}"#).unwrap();
        assert_eq!(with_prompt.initial_prompt.as_deref(), Some("hi"));
        let empty: CreateSessionBody = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(empty.initial_prompt, None);
        let with_id: CreateSessionBody =
            serde_json::from_str(r#"{"id": "web-x", "initial_prompt": "go"}"#).unwrap();
        assert_eq!(with_id.id.as_deref(), Some("web-x"));
        assert_eq!(with_id.initial_prompt.as_deref(), Some("go"));
    }

    /// Both resume and fresh creation display the factory's current config
    /// model — the one the runner actually installs. A resumed row's stale
    /// persisted (append-only) name is not the live display, and the stored
    /// row itself is left untouched.
    #[tokio::test]
    async fn resume_and_fresh_sessions_list_current_model() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        SessionStore::Jsonl
            .create_meta(&root, "historical", Some("X"), None, None, None, None)
            .await
            .unwrap();
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(root.clone()),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        let post = |body: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri("/api/sessions")
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        let resumed = post(r#"{"id":"historical"}"#).await;
        assert_eq!(resumed.status(), StatusCode::CREATED);
        let resumed: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resumed.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(resumed["model"], "test-model");
        let fresh = post("{}").await;
        assert_eq!(fresh.status(), StatusCode::CREATED);
        let fresh: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(fresh.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(fresh["model"], "test-model");

        let listed = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        let listed: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(listed.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            listed
                .as_array()
                .expect("session list")
                .iter()
                .find(|meta| meta["id"] == "historical")
                .expect("resumed session is listed")["model"],
            "test-model"
        );
        // Append-only persistence: the live display follows the config, the
        // historical row keeps its old name.
        let stored = SessionStore::Jsonl.list_meta(&root).await.unwrap();
        assert_eq!(
            stored
                .iter()
                .find(|meta| meta.session_id == "historical")
                .and_then(|meta| meta.model.as_deref()),
            Some("X")
        );
    }

    /// `POST /api/sessions {id}` — the web resume entry — rejects only a
    /// subagent id that is still live in a parent's `Sessions` registry.
    /// Persisted labels or task rows do not act as admission conditions.
    #[tokio::test]
    async fn create_session_rejects_resuming_live_subagents() {
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(
                temp.path().to_path_buf(),
            ),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state.clone());

        // A live parent session in the main registry holding two live
        // subagents: one Busy (delegate-style), one Idle (btw-style).
        let (parent_id, parent, _commands) = live_session("web-parent");
        state.registry.insert(parent_id, parent.clone());
        for (task_id, (sid, status)) in [
            (1u64, ("sub-busy", SessionStatus::Busy)),
            (2u64, ("sub-idle", SessionStatus::Idle)),
        ] {
            let (handle, emitter, _commands) = crate::runner::session_test_channel();
            emitter.set_status(status);
            let permit = state
                .factory
                .local_sessions()
                .reserve(state.factory.local_session_key(sid))
                .unwrap();
            parent.sessions.insert(
                task_id,
                Arc::new(crate::delegate::SessionEntry {
                    handle,
                    model: "sub-model".into(),
                    role: None,
                    cwd: "/tmp".into(),
                    session_id: sid.to_owned(),
                    context_window: None,
                    store: SessionStore::Jsonl,
                    local_permit: Some(permit),
                }),
            );
        }

        let resume = |sid: String| {
            let app = app.clone();
            let body = format!(r#"{{"id": "{sid}"}}"#);
            async move {
                app.oneshot(
                    Request::builder()
                        .uri("/api/sessions")
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };
        for (sid, expected) in [
            ("sub-busy".to_owned(), StatusCode::CONFLICT),
            ("sub-idle".to_owned(), StatusCode::CONFLICT),
            // No handle anywhere (and no running_tasks row): a finished
            // subagent resumes through to a fresh build over the id.
            ("sub-finished".to_owned(), StatusCode::CREATED),
        ] {
            let response = resume(sid.clone()).await;
            assert_eq!(response.status(), expected, "{sid}");
            if expected == StatusCode::CONFLICT {
                let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                let text = String::from_utf8(body.to_vec()).unwrap();
                assert!(
                    text.contains("already live locally") || text.contains("running subagent"),
                    "{text}"
                );
            }
        }
    }

    /// An `AppState` around `factory`, for handler tests that really build
    /// sessions (admission conflicts, store failures).
    fn rooted_state(factory: crate::session_factory::SessionFactory) -> Arc<AppState> {
        Arc::new(AppState {
            factory,
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        })
    }

    /// `POST /api/sessions {id}` on an id the process-local admission registry
    /// already holds: `409 CONFLICT`, with exactly the plain-text body the
    /// message-matching code produced (nothing about the conflict changes
    /// except how it is classified).
    #[tokio::test]
    async fn create_session_live_reservation_conflict_is_409() {
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let state = rooted_state(crate::session_factory::SessionFactory::test_factory(
            root.clone(),
        ));
        let app = router(state.clone());
        let post = |app: Router| async move {
            app.oneshot(
                Request::builder()
                    .uri("/api/sessions")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"id":"web-taken"}"#))
                    .unwrap(),
            )
            .await
            .unwrap()
        };

        // A live runner holds the permit for this id (an already-built
        // session and an in-flight build look the same to the registry).
        let permit = state
            .factory
            .local_sessions()
            .reserve(state.factory.local_session_key("web-taken"))
            .unwrap();
        let response = post(app.clone()).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(body.to_vec()).unwrap(),
            "session web-taken is already live locally"
        );

        // Releasing the permit frees the id: the same request now builds.
        drop(permit);
        let response = post(app).await;
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    /// The regression this guards: the status comes from the error TYPE, never
    /// from its English wording. A deliberately reworded conflict still
    /// answers `409`, and a plain error that merely contains the old marker
    /// answers `500`.
    #[test]
    fn session_build_status_is_typed_not_textual() {
        let produced = anyhow::Error::new(
            crate::session_factory::SessionAlreadyLive::already_live("web-1"),
        );
        assert_eq!(
            format!("{produced:#}"),
            "session web-1 is already live locally"
        );
        assert_eq!(session_status(&produced), StatusCode::CONFLICT);
        // Context on top does not hide the type.
        assert_eq!(
            session_status(&produced.context("cannot resume web-1")),
            StatusCode::CONFLICT
        );

        // Rewording the conflict message — the whole point of the type — must
        // not demote it to a `500`.
        let reworded = anyhow::Error::new(crate::session_factory::SessionAlreadyLive::reworded(
            "那个会话仍在运行，请稍后再试",
        ));
        assert_eq!(session_status(&reworded), StatusCode::CONFLICT);

        // And the inverse: the old marker as plain text decides nothing now.
        let old_marker = anyhow!("session web-1 is already live locally");
        assert_eq!(
            session_status(&old_marker),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    /// A genuine failure at the same call site keeps its `500`: the store
    /// cannot be opened (the backend path is a directory), which is not a
    /// conflict. Nothing here edits a message to fake the failure.
    #[tokio::test]
    #[cfg(feature = "sqlite")]
    async fn create_session_store_failure_is_500() {
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let blocked = root.join("db-is-a-directory");
        std::fs::create_dir_all(&blocked).unwrap();
        let state = rooted_state(
            crate::session_factory::SessionFactory::test_factory_with_backend(
                root,
                crate::config::SessionBackend::Sqlite {
                    path: Some(blocked.display().to_string()),
                },
            ),
        );
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"id":"web-broken"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("SQLite"), "{body}");
    }

    /// A surviving `running_tasks` record does not act as a cross-process
    /// resume admission gate: without a local live handle, the session is
    /// resumed normally and only its own recovery rows are consumed.
    #[tokio::test]
    async fn create_session_resumes_despite_stale_delegate_row() {
        use std::io::Write;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let sessions_dir = root.join(".e-agent/sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let record_path = sessions_dir.join("web-parent.background.jsonl");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&record_path)
            .unwrap();
        // Exactly the JSONL shape a projected delegate row has: label +
        // the subagent's session id.
        writeln!(
            file,
            r#"{{"id": 3, "label": "delegate work", "session_id": "sub-claimed"}}"#
        )
        .unwrap();
        file.sync_all().unwrap();

        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(root),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);

        let resume = || {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri("/api/sessions")
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"id": "sub-claimed"}"#.to_owned()))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        let response = resume().await;
        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "a stale row must not blanket-block resume"
        );
        assert!(
            record_path.exists(),
            "the inbound parent row is not consumed by child resume"
        );

        // The local registry remains the conflict mechanism once the resumed
        // session has been published.
        let response = resume().await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "local live session"
        );
    }

    #[test]
    fn btw_body_parses_prompt() {
        let body: BtwBody = serde_json::from_str(r#"{"prompt": "why?"}"#).unwrap();
        assert_eq!(body.prompt, "why?");
    }

    /// `POST /api/sessions/{id}/btw` rejects an empty prompt with 400 and
    /// an unknown source session with 404 — both short-circuit before any
    /// spawn work (no store I/O, no model call).
    #[tokio::test]
    async fn session_btw_rejects_empty_prompt_and_unknown_session() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let state = test_app_state("sekrit");
        let app = router(state);
        let request = |uri: String, body: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri(uri)
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };
        let empty = request(
            "/api/sessions/web-empty/btw".to_owned(),
            r#"{"prompt": "   "}"#.to_owned(),
        )
        .await;
        assert_eq!(empty.status(), StatusCode::BAD_REQUEST, "empty prompt");
        let ghost = request(
            "/api/sessions/web-ghost/btw".to_owned(),
            r#"{"prompt": "hi"}"#.to_owned(),
        )
        .await;
        assert_eq!(ghost.status(), StatusCode::NOT_FOUND, "unknown session");
    }

    /// `GET /api/models` — 200 + every switchable profile name from the
    /// factory config (`[models]` keys + `[roles]` values, deduplicated and
    /// sorted); empty array when there is no config; 401 without a token.
    #[tokio::test]
    async fn models_endpoint_lists_switchable_profiles() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let key = temp.path().join("key");
        std::fs::write(&key, "test-key").unwrap();
        let config: crate::config::Config = toml::from_str(&format!(
            r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "{}"
[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
api_key_file = "{}"
[models."kimi/k3"]
model = "k3"
[models."deepseek/flash"]
model = "deepseek-chat"
[models."deepseek/high"]
model = "deepseek-reasoner"
[roles]
subagent = "deepseek/high"
"#,
            key.display(),
            key.display(),
        ))
        .unwrap();
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory_with_config(
                temp.path().to_path_buf(),
                Some(config),
            ),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/models")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let profiles: Vec<&str> = value
            .as_array()
            .expect("json array")
            .iter()
            .map(|v| v.as_str().expect("string profile"))
            .collect();
        assert_eq!(
            profiles,
            vec!["deepseek/flash", "deepseek/high", "kimi/k3"],
            "models keys + roles values, deduped and sorted"
        );

        // No config → empty list.
        let no_config_app = router(Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(std::env::temp_dir()),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        }));
        let empty = no_config_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/models")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(empty.status(), StatusCode::OK);
        let body = axum::body::to_bytes(empty.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], b"[]", "no config → empty list");

        // Auth still applies to the new endpoint.
        let unauthorized = no_config_app
            .oneshot(
                Request::builder()
                    .uri("/api/models")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    }

    /// `POST /api/sessions/{id}/model` — 200 + the admitted switch for a
    /// valid profile (the live runner gets it via `try_switch_model` and
    /// `GET /api/sessions` reads the same handle's `admitted_model`), 400 for
    /// an unknown/empty profile, 404 for an unknown session.
    #[tokio::test]
    async fn session_model_switches_and_reports_unknown_profile() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let key = temp.path().join("key");
        std::fs::write(&key, "test-key").unwrap();
        let config: crate::config::Config = toml::from_str(&format!(
            r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "{}"
[models."kimi/k3"]
model = "k3"
[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
api_key_file = "{}"
[models."deepseek/flash"]
model = "deepseek-chat"
"#,
            key.display(),
            key.display(),
        ))
        .unwrap();
        let registry = SessionRegistry::default();
        let (id, session, mut commands) = live_session("web-model");
        registry.insert(id.clone(), session.clone());
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory_with_config(
                temp.path().to_path_buf(),
                Some(config),
            ),
            registry: Arc::new(registry),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        let request = |uri: String, body: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri(uri)
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        let switched = request(
            format!("/api/sessions/{id}/model"),
            r#"{"profile": "deepseek/flash"}"#.to_owned(),
        )
        .await;
        assert_eq!(switched.status(), StatusCode::OK);
        let body = axum::body::to_bytes(switched.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["model"], "deepseek/flash", "full profile key");
        assert_eq!(value["kind"], "profile", "profile switch kind");
        // The runner admitted the exact identity the list will read.
        assert_eq!(
            session.handle.admitted_model(),
            Some(("deepseek/flash".to_owned(), false))
        );
        let (profile, wire_model, window) = take_switch_command(&mut commands);
        assert_eq!(profile, "deepseek/flash");
        assert_eq!(wire_model, "deepseek-chat");
        assert_eq!(window, None);

        // Explicit omit is accepted by the handler; the factory-level test
        // separately asserts the constructed model has no effort value.
        let omitted = request(
            format!("/api/sessions/{id}/model"),
            r#"{"profile": "deepseek/flash", "effort": "omit"}"#.to_owned(),
        )
        .await;
        assert_eq!(omitted.status(), StatusCode::OK);
        let (profile, wire_model, window) = take_switch_command(&mut commands);
        assert_eq!(profile, "deepseek/flash");
        assert_eq!(wire_model, "deepseek-chat");
        assert_eq!(window, None);

        let unknown = request(
            format!("/api/sessions/{id}/model"),
            r#"{"profile": "nope/missing"}"#.to_owned(),
        )
        .await;
        assert_eq!(unknown.status(), StatusCode::BAD_REQUEST, "unknown profile");

        let empty = request(
            format!("/api/sessions/{id}/model"),
            r#"{"profile": "   "}"#.to_owned(),
        )
        .await;
        assert_eq!(empty.status(), StatusCode::BAD_REQUEST, "empty profile");

        let ghost = request(
            "/api/sessions/web-ghost/model".to_owned(),
            r#"{"profile": "deepseek/flash"}"#.to_owned(),
        )
        .await;
        assert_eq!(ghost.status(), StatusCode::NOT_FOUND, "unknown session");
    }

    /// `POST /api/sessions/{id}/model` — temporary form: `{provider,model}`
    /// (plus optional `effort`/`context_window`) switches without writing
    /// config, reports `kind:"temporary"`, and `GET /api/sessions` shows the
    /// SAME switch in `model` + `model_kind` (one registry lock). Switching
    /// back to a profile restores `kind:"profile"`; malformed mixed bodies
    /// are 400.
    #[tokio::test]
    async fn session_model_temporary_switch_updates_model_and_kind_together() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let key = temp.path().join("key");
        std::fs::write(&key, "test-key").unwrap();
        let config: crate::config::Config = toml::from_str(&format!(
            r#"
default = "deepseek/flash"
[providers.deepseek]
base_url = "https://test.test/v1"
api_key_file = "{}"
[models."deepseek/flash"]
model = "deepseek-chat"
[models."kimi/k3"]
model = "k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "{}"
"#,
            key.display(),
            key.display(),
        ))
        .unwrap();
        let registry = SessionRegistry::default();
        let (id, session, mut commands) = live_session("web-temp-model");
        registry.insert(id.clone(), session.clone());
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory_with_config(
                temp.path().to_path_buf(),
                Some(config),
            ),
            registry: Arc::new(registry),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        let request = |uri: String, body: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri(uri)
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        let switched = request(
            format!("/api/sessions/{id}/model"),
            r#"{"provider":"deepseek","model":"deepseek-chat","effort":"high","context_window":131072}"#
                .to_owned(),
        )
        .await;
        assert_eq!(switched.status(), StatusCode::OK);
        let body = axum::body::to_bytes(switched.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["model"], "deepseek/deepseek-chat");
        assert_eq!(value["kind"], "temporary");
        assert_eq!(
            session.handle.admitted_model(),
            Some(("deepseek/deepseek-chat".to_owned(), true))
        );
        let (profile, wire_model, window) = take_switch_command(&mut commands);
        assert_eq!(profile, "deepseek/deepseek-chat");
        assert_eq!(wire_model, "deepseek-chat");
        assert_eq!(window, Some(131072));

        // The list reads both fields from the same snapshot: a poll can never
        // pair a new model name with the previous kind.
        let listed = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let rows: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id.as_str())
            .expect("live session listed");
        assert_eq!(row["model"], "deepseek/deepseek-chat");
        assert_eq!(row["model_kind"], "temporary");

        // Switching back to a configured profile flips BOTH fields.
        let back = request(
            format!("/api/sessions/{id}/model"),
            r#"{"profile":"kimi/k3"}"#.to_owned(),
        )
        .await;
        assert_eq!(back.status(), StatusCode::OK);
        let body = axum::body::to_bytes(back.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["kind"], "profile");
        assert_eq!(value["model"], "kimi/k3");
        assert_eq!(
            session.handle.admitted_model(),
            Some(("kimi/k3".to_owned(), false))
        );
        let (profile, wire_model, window) = take_switch_command(&mut commands);
        assert_eq!(profile, "kimi/k3");
        assert_eq!(wire_model, "k3");
        assert_eq!(window, None);

        for body in [
            r#"{"profile":"kimi/k3","provider":"deepseek","model":"x"}"#,
            r#"{"profile":"kimi/k3","context_window":1}"#,
            r#"{"provider":"deepseek"}"#,
            r#"{"model":"x"}"#,
            r#"{"provider":"deepseek","model":"x","context_window":0}"#,
        ] {
            let response = request(format!("/api/sessions/{id}/model"), body.to_owned()).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "body {body}");
        }
        let unknown = request(
            format!("/api/sessions/{id}/model"),
            r#"{"provider":"nope","model":"x"}"#.to_owned(),
        )
        .await;
        assert_eq!(
            unknown.status(),
            StatusCode::BAD_REQUEST,
            "unknown provider"
        );
        assert!(
            commands.try_recv().is_err(),
            "rejected bodies must not enqueue a model switch"
        );
    }

    /// A dead steering channel must reject BOTH POST forms with 409 and leave
    /// the list on the startup model/kind: no server-side mirror may claim a
    /// switch the runner never admitted.
    #[tokio::test]
    async fn session_model_switch_rejects_dead_handle_without_metadata_change() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let key = temp.path().join("key");
        std::fs::write(&key, "test-key").unwrap();
        let config: crate::config::Config = toml::from_str(&format!(
            r#"
default = "deepseek/flash"
[providers.deepseek]
base_url = "https://test.test/v1"
api_key_file = "{}"
[models."deepseek/flash"]
model = "deepseek-chat"
"#,
            key.display(),
        ))
        .unwrap();
        let registry = SessionRegistry::default();
        let (id, session) = live_session_without_commands("web-dead-model");
        registry.insert(id.clone(), session.clone());
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory_with_config(
                temp.path().to_path_buf(),
                Some(config),
            ),
            registry: Arc::new(registry),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        let request_app = app.clone();
        let model_uri = format!("/api/sessions/{id}/model");
        let request = move |body: String| {
            let app = request_app.clone();
            let uri = model_uri.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri(uri)
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };
        for body in [
            r#"{"profile":"deepseek/flash"}"#,
            r#"{"provider":"deepseek","model":"deepseek-chat"}"#,
        ] {
            let response = request(body.to_owned()).await;
            assert_eq!(response.status(), StatusCode::CONFLICT, "body {body}");
            assert_eq!(
                session.handle.admitted_model(),
                None,
                "a rejected switch must never be admitted"
            );
        }

        let listed = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let rows: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id.as_str())
            .expect("live session listed");
        assert_eq!(row["model"], "test-model", "startup display survives");
        assert_eq!(row["model_kind"], "profile");
    }

    /// Parent-registry subagent regression: a temporary POST, then the list,
    /// then a profile POST all resolve the SAME effective handle. The Busy
    /// sibling outranks a newer Idle resume, so both the command and the row
    /// model follow the Busy handle.
    #[tokio::test]
    async fn subagent_model_switch_uses_the_same_effective_handle_as_the_list() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let sessions_dir = temp.path().join(".e-agent/sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let key = temp.path().join("key");
        std::fs::write(&key, "test-key").unwrap();
        let config: crate::config::Config = toml::from_str(&format!(
            r#"
default = "deepseek/flash"
[providers.deepseek]
base_url = "https://test.test/v1"
api_key_file = "{}"
[models."deepseek/flash"]
model = "deepseek-chat"
[models."kimi/k3"]
model = "k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "{}"
"#,
            key.display(),
            key.display(),
        ))
        .unwrap();
        let naive = |secs: i64| {
            chrono::DateTime::from_timestamp(secs, 0)
                .unwrap()
                .naive_utc()
        };
        let history = crate::session_store::SessionMeta {
            session_id: "sub-live-model".into(),
            created_at: naive(1_700_000_000),
            last_active_at: naive(1_700_000_000),
            model: Some("sub/historical".into()),
            role: None,
            entry_count: 1,
            parent_session_id: Some("web-parent".into()),
            parent_task_id: None,
            title: None,
            pinned: None,
            archived: None,
            acp_session_id: None,
            writer: None,
            label: None,
        };
        let mut line = serde_json::to_vec(&history).unwrap();
        line.push(b'\n');
        std::fs::write(sessions_dir.join("sub-live-model.meta.jsonl"), line).unwrap();

        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory_with_config(
                temp.path().to_path_buf(),
                Some(config),
            ),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let (parent_id, parent, _parent_commands) = live_session("web-parent");
        state.registry.insert(parent_id, parent.clone());
        let child = |handle, model: &str| crate::delegate::SessionEntry {
            handle,
            model: model.to_owned(),
            role: None,
            cwd: "/tmp".into(),
            session_id: "sub-live-model".into(),
            context_window: None,
            store: SessionStore::Jsonl,
            local_permit: None,
        };
        // Busy handle task 1, Idle handle task 2 (newer). Busy must win both
        // the row status/model and the POST target.
        let (busy_handle, busy_emitter, mut busy_commands) = crate::runner::session_test_channel();
        busy_emitter.set_status(SessionStatus::Busy);
        let busy_admitted = busy_handle.clone();
        parent
            .sessions
            .insert(1, Arc::new(child(busy_handle, "sub/start")));
        let (idle_handle, idle_emitter, mut idle_commands) = crate::runner::session_test_channel();
        idle_emitter.set_status(SessionStatus::Idle);
        let idle_admitted = idle_handle.clone();
        parent
            .sessions
            .insert(2, Arc::new(child(idle_handle, "sub/start")));

        let app = router(state);
        let request_app = app.clone();
        let request = move |body: String| {
            let app = request_app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri("/api/sessions/sub-live-model/model")
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };
        let list = |app: Router| async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .uri("/api/sessions")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let rows: serde_json::Value = serde_json::from_slice(&body).unwrap();
            rows.as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == "sub-live-model")
                .cloned()
                .expect("parent-registry subagent listed")
        };

        // Before any switch the list must show the handle's real startup
        // model, not the historical sidecar row's stored name.
        let row = list(app.clone()).await;
        assert_eq!(row["model"], "sub/start");
        assert_eq!(row["model_kind"], "profile");
        assert_eq!(row["status"], "Busy");

        let temporary = request(
            r#"{"provider":"deepseek","model":"deepseek-chat","context_window":4096}"#.to_owned(),
        )
        .await;
        assert_eq!(temporary.status(), StatusCode::OK);
        assert_eq!(
            busy_admitted.admitted_model(),
            Some(("deepseek/deepseek-chat".to_owned(), true))
        );
        assert!(idle_admitted.admitted_model().is_none());
        let (profile, wire_model, window) = take_switch_command(&mut busy_commands);
        assert_eq!(profile, "deepseek/deepseek-chat");
        assert_eq!(wire_model, "deepseek-chat");
        assert_eq!(window, Some(4096));
        assert!(
            idle_commands.try_recv().is_err(),
            "the Idle sibling must not receive the switch"
        );
        let row = list(app.clone()).await;
        assert_eq!(row["status"], "Busy");
        assert_eq!(row["busy"], true);
        assert_eq!(row["model"], "deepseek/deepseek-chat");
        assert_eq!(row["model_kind"], "temporary");

        let back = request(r#"{"profile":"kimi/k3"}"#.to_owned()).await;
        assert_eq!(back.status(), StatusCode::OK);
        assert_eq!(
            busy_admitted.admitted_model(),
            Some(("kimi/k3".to_owned(), false))
        );
        let (profile, wire_model, window) = take_switch_command(&mut busy_commands);
        assert_eq!(profile, "kimi/k3");
        assert_eq!(wire_model, "k3");
        assert_eq!(window, None);
        assert!(idle_commands.try_recv().is_err());
        let row = list(app).await;
        assert_eq!(row["status"], "Busy");
        assert_eq!(row["model"], "kimi/k3");
        assert_eq!(row["model_kind"], "profile");
    }

    /// A local provider mock for the discovery handler tests: it answers
    /// `GET /v1/models` with one fixed response and records each request's
    /// Authorization header (None = anonymous). Dropping it aborts the
    /// server task.
    struct MockProvider {
        base_url: String,
        requests: Arc<Mutex<Vec<Option<String>>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockProvider {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn mock_provider(
        status: StatusCode,
        response_headers: Vec<(header::HeaderName, header::HeaderValue)>,
        body: String,
    ) -> MockProvider {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = Router::new().route(
            "/v1/models",
            get(move |headers: HeaderMap| {
                let seen = seen.clone();
                let body = body.clone();
                let response_headers = response_headers.clone();
                async move {
                    seen.lock().unwrap().push(
                        headers
                            .get(header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned),
                    );
                    let mut response = HeaderMap::new();
                    for (name, value) in response_headers {
                        response.insert(name, value);
                    }
                    (status, response, body)
                }
            }),
        );
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        MockProvider {
            base_url: format!("http://{address}/v1"),
            requests,
            task,
        }
    }

    fn discovery_config(provider: &str, base_url: &str) -> crate::config::Config {
        toml::from_str(&format!(
            r#"
default = "{provider}/m"
[providers.{provider}]
base_url = "{base_url}"
[models."{provider}/m"]
model = "m"
"#
        ))
        .unwrap()
    }

    async fn discover_models(provider: &str, base_url: &str) -> (StatusCode, serde_json::Value) {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory_with_config(
                temp.path().to_path_buf(),
                Some(discovery_config(provider, base_url)),
            ),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri(format!("/api/providers/{provider}/models"))
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    /// `GET /api/providers` — sorted names + `discoverable` (chatgpt is
    /// listed but never probed), no credentials; auth still applies.
    #[tokio::test]
    async fn providers_endpoint_lists_names_and_discoverability() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let key = temp.path().join("key");
        std::fs::write(&key, "test-key").unwrap();
        let config: crate::config::Config = toml::from_str(&format!(
            r#"
default = "alpha/m"
[providers.alpha]
base_url = "http://127.0.0.1:9/v1"
api_key_file = "{}"
[providers.chatgpt]
auth = "chatgpt"
[models."alpha/m"]
model = "m"
[models."chatgpt/x"]
model = "x"
"#,
            key.display(),
        ))
        .unwrap();
        let app = router(Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory_with_config(
                temp.path().to_path_buf(),
                Some(config),
            ),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        }));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/providers")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value,
            serde_json::json!([
                {"name": "alpha", "discoverable": true},
                {"name": "chatgpt", "discoverable": false}
            ]),
            "sorted names, chatgpt not discoverable, no credentials"
        );
        let unauthorized = app
            .oneshot(
                Request::builder()
                    .uri("/api/providers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        // No config → empty catalog.
        let empty = router(test_app_state("sekrit"))
            .oneshot(
                Request::builder()
                    .uri("/api/providers")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(empty.status(), StatusCode::OK);
        let body = axum::body::to_bytes(empty.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], b"[]");
    }

    /// OpenAI `data[].id` parsing, dedupe, and anonymous local access: no
    /// configured key means no `Authorization` header.
    #[tokio::test]
    async fn provider_models_returns_ids_anonymously() {
        let mock = mock_provider(
            StatusCode::OK,
            Vec::new(),
            r#"{"data":[{"id":"m1"},{"id":"m2"},{"id":"m1"},{"other":1},{"id":"   "}]}"#.to_owned(),
        )
        .await;
        let (status, value) = discover_models("local", &mock.base_url).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            value,
            serde_json::json!({"provider": "local", "ids": ["m1", "m2"]}),
            "ids only, upstream order, deduped, no note on success"
        );
        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "one discovery request");
        assert!(
            requests[0].is_none(),
            "anonymous local provider must send no Authorization header"
        );
    }

    /// Empty catalog vs failure: both return `{provider, ids: []}`, but the
    /// status and fixed note differ, and no upstream body/URL/key leaks.
    #[tokio::test]
    async fn provider_models_distinguishes_empty_from_failure() {
        use provider_models::{NOTE_EMPTY, NOTE_FAILED};

        let empty = mock_provider(StatusCode::OK, Vec::new(), r#"{"data":[]}"#.to_owned()).await;
        let (status, value) = discover_models("empty", &empty.base_url).await;
        assert_eq!(status, StatusCode::OK, "empty catalog is a success");
        assert_eq!(
            value,
            serde_json::json!({"provider": "empty", "ids": [], "note": NOTE_EMPTY})
        );

        let secret = "UPSTREAM-SECRET sk-live-123 https://internal.example/v1";
        let failing = mock_provider(
            StatusCode::INTERNAL_SERVER_ERROR,
            Vec::new(),
            format!(r#"{{"error":"{secret}"}}"#),
        )
        .await;
        let (status, value) = discover_models("failing", &failing.base_url).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            value,
            serde_json::json!({"provider": "failing", "ids": [], "note": NOTE_FAILED})
        );
        let text = value.to_string();
        for leak in ["UPSTREAM-SECRET", "sk-live-123", "internal.example"] {
            assert!(!text.contains(leak), "upstream detail leaked: {leak}");
        }

        let malformed = mock_provider(
            StatusCode::OK,
            Vec::new(),
            "<html>not a model list</html>".to_owned(),
        )
        .await;
        let (status, value) = discover_models("malformed", &malformed.base_url).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(value["note"], NOTE_FAILED);
    }

    /// Redirects are not followed (the target is never contacted) and an
    /// oversized body is a failure, not a partial list.
    #[tokio::test]
    async fn provider_models_does_not_follow_redirects_or_read_unbounded_bodies() {
        use provider_models::NOTE_FAILED;

        let target = mock_provider(
            StatusCode::OK,
            Vec::new(),
            r#"{"data":[{"id":"redirected"}]}"#.to_owned(),
        )
        .await;
        let redirect = mock_provider(
            StatusCode::FOUND,
            vec![(
                header::LOCATION,
                format!("{}/models", target.base_url).parse().unwrap(),
            )],
            String::new(),
        )
        .await;
        let (status, value) = discover_models("redirect", &redirect.base_url).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "3xx is not success");
        assert_eq!(value["note"], NOTE_FAILED);
        assert!(
            target.requests.lock().unwrap().is_empty(),
            "redirect target must never be contacted"
        );

        let oversized_body = format!(r#"{{"data":[{{"id":"{}"}}]}}"#, "x".repeat(2 * 1024 * 1024));
        let oversized = mock_provider(StatusCode::OK, Vec::new(), oversized_body).await;
        let (status, value) = discover_models("oversized", &oversized.base_url).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(value["note"], NOTE_FAILED);
    }

    /// Non-discoverable chatgpt and unknown providers answer the fixed
    /// `{provider, ids: [], note}` shape without any network request.
    #[tokio::test]
    async fn provider_models_refuses_chatgpt_and_unknown_providers() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let config: crate::config::Config = toml::from_str(
            r#"
default = "chatgpt/x"
[providers.chatgpt]
auth = "chatgpt"
[models."chatgpt/x"]
model = "x"
"#,
        )
        .unwrap();
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory_with_config(
                temp.path().to_path_buf(),
                Some(config),
            ),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/providers/chatgpt/models")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["ids"], serde_json::json!([]));
        assert_eq!(value["note"], provider_models::NOTE_UNSUPPORTED);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/providers/ghost/models")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["note"], provider_models::NOTE_UNKNOWN);
    }

    /// A provider that IS configured but whose credential cannot be resolved
    /// is 400 + its own fixed note, not the unknown-provider 404: the picker
    /// can point the user at the config instead of hiding the provider.
    #[tokio::test]
    async fn provider_models_reports_unreadable_credentials_separately() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let missing_key = temp.path().join("missing-key");
        let config: crate::config::Config = toml::from_str(&format!(
            r#"
default = "bad/m"
[providers.bad]
base_url = "http://127.0.0.1:9/v1"
api_key_file = "{}"
[models."bad/m"]
model = "m"
"#,
            missing_key.display(),
        ))
        .unwrap();
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory_with_config(
                temp.path().to_path_buf(),
                Some(config),
            ),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/providers/bad/models")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["ids"], serde_json::json!([]));
        assert_eq!(value["note"], provider_models::NOTE_BAD_CONFIG);
    }

    /// `POST /api/sessions/{id}/undo` — 404 for an unknown session, 409
    /// with a Chinese error when the stack is empty, and 200 +
    /// `{"ok": true, "message": ...}` that actually reverts the file when a
    /// write_file snapshot exists.
    #[tokio::test]
    async fn session_undo_endpoint_reverts_last_file_op() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        // Serialize with the backend undo tests: the undo stack is global.
        let _guard = crate::tools::UNDO_TEST_LOCK.lock().await;
        crate::tools::clear_undo_stack();

        let state = test_app_state("sekrit");
        let app = router(state.clone());

        // Unknown session -> 404 (registry miss, like its siblings).
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/nope/undo")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // Live session but nothing recorded -> 409 with a clear message.
        let (id, session, _commands) = live_session("web-undo");
        state.registry.insert(id.clone(), session.clone());
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/undo"))
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("没有可撤销"), "{text}");

        // Record a write_file snapshot on a temp workspace, then undo via
        // the endpoint: 200 + ok:true + the file reverted.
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
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/undo"))
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["ok"], true);
        let message = value["message"].as_str().unwrap();
        assert!(message.contains("已撤销 write_file: file.txt"), "{message}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    }

    #[test]
    fn goal_continuation_wire_payload_is_the_continuation_object() {
        use crate::agent::{GoalContinuation, GoalContinuationState, GoalContinuationUnit};
        let continuation = GoalContinuation {
            state: GoalContinuationState::Armed,
            unit: Some(GoalContinuationUnit::Turns),
            total: Some(10),
            remaining: Some(9),
            reason: None,
        };
        let event = AgentEvent::GoalContinuation {
            continuation: continuation.clone(),
        };
        assert_eq!(event_name(&event), "GoalContinuation");
        assert_eq!(
            event_payload(&event),
            serde_json::json!({
                "state": "armed",
                "unit": "turns",
                "total": 10,
                "remaining": 9,
                "reason": null
            })
        );
        assert_eq!(
            event_payload(&AgentEvent::GoalContinuation {
                continuation: GoalContinuation {
                    state: GoalContinuationState::Stopped,
                    unit: Some(GoalContinuationUnit::Tokens),
                    total: Some(100),
                    remaining: Some(40),
                    reason: Some("cancelled".into()),
                },
            }),
            serde_json::json!({
                "state": "stopped",
                "unit": "tokens",
                "total": 100,
                "remaining": 40,
                "reason": "cancelled"
            })
        );
        assert_eq!(
            event_payload(&AgentEvent::GoalContinuation {
                continuation: GoalContinuation::off(),
            }),
            serde_json::json!({
                "state": "off",
                "unit": null,
                "total": null,
                "remaining": null,
                "reason": null
            })
        );
        assert_eq!(
            serde_json::to_value(&event).unwrap()["type"],
            "goal_continuation"
        );
    }

    /// Goal endpoints on a REAL runner (WaitForInput, no prompt — the
    /// runner never calls the model): GET returns the committed snapshot,
    /// POST set creates revision 1, a second set is pre-validated 409,
    /// pause/resume transition the status, clear tombstones to null, and
    /// the runner persists each change to the session store.
    #[tokio::test]
    async fn goal_endpoints_create_read_actions_and_clear() {
        use async_trait::async_trait;
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::agent::Agent;
        use crate::runner::SessionRunner;

        /// Holds the agent's background-completion sender open so the idle
        /// WaitForInput runner does not finalize Closed between commands.
        struct HoldSender(Option<tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>>);
        #[async_trait]
        impl crate::agent::Tool for HoldSender {
            fn spec(&self) -> crate::agent::ToolSpec {
                crate::agent::ToolSpec {
                    name: "hold_sender".into(),
                    description: "test".into(),
                    parameters: serde_json::json!({}),
                }
            }
            async fn execute(
                &self,
                _: serde_json::Value,
            ) -> Result<crate::agent::ToolOutput, String> {
                Err("unused".into())
            }
            fn set_event_sender(
                &mut self,
                sender: tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>,
            ) {
                self.0 = Some(sender);
            }
        }

        struct NeverCalledModel;
        #[async_trait]
        impl crate::agent::Model for NeverCalledModel {
            async fn complete(
                &mut self,
                _: &[crate::agent::Message],
                _: &[crate::agent::ToolSpec],
                _: Option<&mut (dyn for<'a> FnMut(crate::agent::ModelDeltaKind, &'a str) + Send)>,
            ) -> anyhow::Result<(crate::agent::AssistantMessage, Option<crate::agent::Usage>)>
            {
                panic!("goal endpoint test must never call the model");
            }
        }

        let state = test_app_state("sekrit");
        let temp = tempfile::tempdir().unwrap();
        let (runner, handle) = SessionRunner::new(
            Agent::new(Box::new(NeverCalledModel), vec![Box::new(HoldSender(None))]),
            SessionStore::Jsonl,
            temp.path().into(),
            "web-goal".into(),
            IdlePolicy::WaitForInput,
        );
        let runner_task = runner.start(None);
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        let (_tools, background) =
            crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
        state.registry.insert(
            "web-goal".into(),
            Arc::new(LiveSession {
                handle: handle.clone(),
                task: runner_task,
                store: SessionStore::Jsonl,
                background,
                sessions: Sessions::default(),
                model_name: "test-model".into(),
                role_name: None,
                created_at: chrono::Utc::now(),
                local_permit: None,
            }),
        );
        let app = router(state.clone());
        let get_goal = |app: Router| async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .uri("/api/sessions/web-goal/goal")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let post_goal = |app: Router, body: String| async move {
            app.oneshot(
                Request::builder()
                    .uri("/api/sessions/web-goal/goal")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
        };
        async fn wait_goal(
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

        // `continue` is a live-only runner command and queuing is not
        // applying: with no active goal the runner answers at its safe point
        // with a real Error feedback event (never silently) and the goal /
        // continuation / durable entries stay untouched.
        assert_eq!(
            post_goal(app.clone(), r#"{"action":"continue"}"#.to_owned()).await,
            StatusCode::ACCEPTED
        );
        let mut reported = false;
        for _ in 0..400 {
            if handle.snapshot().iter().any(|event| {
                matches!(event, AgentEvent::Error(text) if text.contains("requires an active goal"))
            }) {
                reported = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(reported, "invalid continue must report a real error event");
        assert!(handle.goal().is_none());
        assert_eq!(
            handle.goal_continuation().state,
            crate::agent::GoalContinuationState::Off
        );
        let after_continue = SessionStore::Jsonl
            .load(temp.path(), "web-goal")
            .await
            .unwrap();
        assert!(
            after_continue
                .entries
                .iter()
                .all(|entry| !matches!(entry, SessionEntry::GoalContinuation { .. })),
            "an unapplied continue must not persist a continuation fact"
        );
        // Handler parsing: omitted budget is unlimited, a positive integer is
        // a token cap, a positive `turns` is a turn cap, and both/zero/type
        // errors never enter the command stream.
        assert_eq!(
            post_goal(
                app.clone(),
                r#"{"action":"continue","budget":7}"#.to_owned()
            )
            .await,
            StatusCode::ACCEPTED
        );
        assert_eq!(
            post_goal(app.clone(), r#"{"action":"continue","turns":2}"#.to_owned()).await,
            StatusCode::ACCEPTED
        );
        assert_eq!(
            post_goal(
                app.clone(),
                r#"{"action":"continue","budget":7,"turns":2}"#.to_owned()
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post_goal(
                app.clone(),
                r#"{"action":"continue","budget":0}"#.to_owned()
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post_goal(app.clone(), r#"{"action":"continue","turns":0}"#.to_owned()).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post_goal(
                app.clone(),
                r#"{"action":"continue","budget":"bad"}"#.to_owned()
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post_goal(app.clone(), r#"{"action":"pause","turns":2}"#.to_owned()).await,
            StatusCode::BAD_REQUEST
        );

        // Fresh session: GET → goal null beside an explicit off continuation.
        let fresh = get_goal(app.clone()).await;
        assert!(fresh["goal"].is_null());
        assert_eq!(fresh["continuation"]["state"], "off");
        assert!(fresh["continuation"]["unit"].is_null());
        assert!(fresh["continuation"]["total"].is_null());
        assert!(fresh["continuation"]["remaining"].is_null());
        assert!(fresh["continuation"]["reason"].is_null());

        // set → 202; the runner applies asynchronously and GET reflects it.
        assert_eq!(
            post_goal(
                app.clone(),
                r#"{"action":"set","objective":"ship it","success_criteria":["tests pass"]}"#
                    .to_owned()
            )
            .await,
            StatusCode::ACCEPTED
        );
        wait_goal(&handle, |g| g.is_some()).await;
        let goal = handle.goal().unwrap();
        assert_eq!(goal.status, crate::agent::GoalStatus::Active);
        assert_eq!(goal.revision, 1);
        let json = get_goal(app.clone()).await;
        assert_eq!(json["goal"]["objective"], "ship it");
        assert_eq!(json["goal"]["success_criteria"][0], "tests pass");

        // set again while active → 409 (pre-validated synchronously).
        assert_eq!(
            post_goal(
                app.clone(),
                r#"{"action":"set","objective":"second"}"#.to_owned()
            )
            .await,
            StatusCode::CONFLICT
        );
        // pause → 202 → paused; resume → 202 → active; clear → 202 → null.
        assert_eq!(
            post_goal(app.clone(), r#"{"action":"pause"}"#.to_owned()).await,
            StatusCode::ACCEPTED
        );
        wait_goal(&handle, |g| {
            g.map(|g| g.status) == Some(crate::agent::GoalStatus::Paused)
        })
        .await;
        assert_eq!(
            post_goal(app.clone(), r#"{"action":"resume"}"#.to_owned()).await,
            StatusCode::ACCEPTED
        );
        wait_goal(&handle, |g| {
            g.map(|g| g.status) == Some(crate::agent::GoalStatus::Active)
        })
        .await;
        // Unknown action → 400.
        assert_eq!(
            post_goal(app.clone(), r#"{"action":"skip"}"#.to_owned()).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post_goal(app.clone(), r#"{"action":"clear"}"#.to_owned()).await,
            StatusCode::ACCEPTED
        );
        wait_goal(&handle, |g| g.is_none()).await;
        assert!(get_goal(app.clone()).await["goal"].is_null());

        // Persistence: create + pause + resume + clear all appended.
        let loaded = SessionStore::Jsonl
            .load(temp.path(), "web-goal")
            .await
            .unwrap();
        let updates = loaded
            .entries
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::GoalUpdated { .. }))
            .count();
        assert_eq!(updates, 4);
    }

    #[tokio::test]
    async fn goal_continuation_get_reflects_armed_turns_on_a_live_session() {
        use async_trait::async_trait;
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::agent::Agent;
        use crate::runner::SessionRunner;

        struct HoldSender(Option<tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>>);
        #[async_trait]
        impl crate::agent::Tool for HoldSender {
            fn spec(&self) -> crate::agent::ToolSpec {
                crate::agent::ToolSpec {
                    name: "hold_sender".into(),
                    description: "test".into(),
                    parameters: serde_json::json!({}),
                }
            }
            async fn execute(
                &self,
                _: serde_json::Value,
            ) -> Result<crate::agent::ToolOutput, String> {
                Err("unused".into())
            }
            fn set_event_sender(
                &mut self,
                sender: tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>,
            ) {
                self.0 = Some(sender);
            }
        }

        struct PendingModel {
            entered: Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl crate::agent::Model for PendingModel {
            async fn complete(
                &mut self,
                _: &[crate::agent::Message],
                _: &[crate::agent::ToolSpec],
                _: Option<&mut (dyn for<'a> FnMut(crate::agent::ModelDeltaKind, &'a str) + Send)>,
            ) -> anyhow::Result<(crate::agent::AssistantMessage, Option<crate::agent::Usage>)>
            {
                self.entered.notify_one();
                std::future::pending().await
            }
        }

        let state = test_app_state("sekrit");
        let temp = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let (runner, handle) = SessionRunner::new(
            Agent::new(
                Box::new(PendingModel {
                    entered: entered.clone(),
                }),
                vec![Box::new(HoldSender(None))],
            ),
            SessionStore::Jsonl,
            temp.path().into(),
            "web-goal-cont".into(),
            IdlePolicy::WaitForInput,
        );
        let runner_task = runner.start(None);
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        let (_tools, background) =
            crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
        state.registry.insert(
            "web-goal-cont".into(),
            Arc::new(LiveSession {
                handle: handle.clone(),
                task: runner_task,
                store: SessionStore::Jsonl,
                background,
                sessions: Sessions::default(),
                model_name: "test-model".into(),
                role_name: None,
                created_at: chrono::Utc::now(),
                local_permit: None,
            }),
        );
        let app = router(state.clone());
        let post = |app: Router, body: &'static str| async move {
            app.oneshot(
                Request::builder()
                    .uri("/api/sessions/web-goal-cont/goal")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
        };
        assert_eq!(
            post(
                app.clone(),
                r#"{"action":"set","objective":"ship the continuation"}"#
            )
            .await,
            StatusCode::ACCEPTED
        );
        for _ in 0..400 {
            if handle.goal().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(handle.goal().is_some());
        assert_eq!(
            post(app.clone(), r#"{"action":"continue","turns":3}"#).await,
            StatusCode::ACCEPTED
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("the first automatic Goal request must be issued");
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/web-goal-cont/goal")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["goal"]["objective"], "ship the continuation");
        assert_eq!(
            json["continuation"],
            serde_json::json!({
                "state": "armed",
                "unit": "turns",
                "total": 3,
                "remaining": 2,
                "reason": null
            })
        );
        // The realtime log tail carries the same object for reconnect.
        assert!(handle.snapshot().iter().any(|event| matches!(
            event,
            AgentEvent::GoalContinuation { continuation }
                if continuation.state == crate::agent::GoalContinuationState::Armed
                    && continuation.unit == Some(crate::agent::GoalContinuationUnit::Turns)
                    && continuation.total == Some(3)
                    && continuation.remaining == Some(2)
        )));
        handle.cancel();
        for _ in 0..400 {
            if handle.goal_continuation().state == crate::agent::GoalContinuationState::Stopped {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            handle.goal_continuation().reason.as_deref(),
            Some("cancelled")
        );
        drop(handle);
        // Give the runner a moment to observe the closed channel and exit.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    #[tokio::test]
    async fn goal_post_rejects_unknown_fields_with_400_and_applies_nothing() {
        // `deny_unknown_fields` on GoalBody: a misspelled `success_criteria`
        // or any arbitrary extra key is a synchronous 400 from the JSON
        // extractor — the handler never runs, so nothing is queued or
        // applied (no goal, no GoalUpdated entry).
        use async_trait::async_trait;
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::agent::Agent;
        use crate::runner::SessionRunner;

        /// Holds the agent's background-completion sender open so the idle
        /// WaitForInput runner does not finalize Closed between commands.
        struct HoldSender(Option<tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>>);
        #[async_trait]
        impl crate::agent::Tool for HoldSender {
            fn spec(&self) -> crate::agent::ToolSpec {
                crate::agent::ToolSpec {
                    name: "hold_sender".into(),
                    description: "test".into(),
                    parameters: serde_json::json!({}),
                }
            }
            async fn execute(
                &self,
                _: serde_json::Value,
            ) -> Result<crate::agent::ToolOutput, String> {
                Err("unused".into())
            }
            fn set_event_sender(
                &mut self,
                sender: tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>,
            ) {
                self.0 = Some(sender);
            }
        }

        struct NeverCalledModel;
        #[async_trait]
        impl crate::agent::Model for NeverCalledModel {
            async fn complete(
                &mut self,
                _: &[crate::agent::Message],
                _: &[crate::agent::ToolSpec],
                _: Option<&mut (dyn for<'a> FnMut(crate::agent::ModelDeltaKind, &'a str) + Send)>,
            ) -> anyhow::Result<(crate::agent::AssistantMessage, Option<crate::agent::Usage>)>
            {
                panic!("goal endpoint test must never call the model");
            }
        }

        let state = test_app_state("sekrit");
        let temp = tempfile::tempdir().unwrap();
        let (runner, handle) = SessionRunner::new(
            Agent::new(Box::new(NeverCalledModel), vec![Box::new(HoldSender(None))]),
            SessionStore::Jsonl,
            temp.path().into(),
            "web-goal-strict".into(),
            IdlePolicy::WaitForInput,
        );
        let runner_task = runner.start(None);
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        let (_tools, background) =
            crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
        state.registry.insert(
            "web-goal-strict".into(),
            Arc::new(LiveSession {
                handle: handle.clone(),
                task: runner_task,
                store: SessionStore::Jsonl,
                background,
                sessions: Sessions::default(),
                model_name: "test-model".into(),
                role_name: None,
                created_at: chrono::Utc::now(),
                local_permit: None,
            }),
        );
        let app = router(state.clone());
        let post_goal = |app: Router, body: String| async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .uri("/api/sessions/web-goal-strict/goal")
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        };
        // Misspelled field and arbitrary extra keys: both 400, naming the
        // offending field in the reject body.
        for body in [
            r#"{"action":"set","objective":"nope","sucess_criteria":["typo"]}"#,
            r#"{"action":"set","objective":"nope","extra":"bogus"}"#,
            r#"{"action":"set","objective":"nope","success_criteria":["ok"],"bogus":1}"#,
        ] {
            let (status, text) = post_goal(app.clone(), body.to_owned()).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "unknown POST /goal fields must 400 on {body}"
            );
            assert!(
                text.contains("unknown field") || text.contains("deny_unknown_fields"),
                "400 body should explain the unknown field: {text}"
            );
        }
        // Nothing was queued or applied: no goal, GET stays null, and the
        // persisted log has no GoalUpdated entry.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            handle.goal().is_none(),
            "rejected body must not apply a goal"
        );
        let get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/web-goal-strict/goal")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(get.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["goal"].is_null());
        let loaded = SessionStore::Jsonl
            .load(temp.path(), "web-goal-strict")
            .await
            .unwrap();
        assert!(
            !loaded
                .entries
                .iter()
                .any(|entry| matches!(entry, SessionEntry::GoalUpdated { .. })),
            "rejected bodies must never enqueue a GoalUpdated entry"
        );
    }

    #[tokio::test]
    async fn goal_post_rejects_finished_session_with_409() {
        use async_trait::async_trait;
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::agent::Agent;
        use crate::runner::SessionRunner;

        /// Finishes on its first call: the runner then finalizes and closes
        /// its command channel (Finished status, commands_open=false).
        struct FinishingModel;
        #[async_trait]
        impl crate::agent::Model for FinishingModel {
            async fn complete(
                &mut self,
                _: &[crate::agent::Message],
                _: &[crate::agent::ToolSpec],
                _: Option<&mut (dyn for<'a> FnMut(crate::agent::ModelDeltaKind, &'a str) + Send)>,
            ) -> anyhow::Result<(crate::agent::AssistantMessage, Option<crate::agent::Usage>)>
            {
                Ok((
                    crate::agent::AssistantMessage {
                        content: Some("done".into()),
                        tool_calls: Vec::new(),
                        reasoning: None,
                    },
                    None,
                ))
            }
        }

        let state = test_app_state("sekrit");
        let temp = tempfile::tempdir().unwrap();
        let (runner, handle) = SessionRunner::new(
            Agent::new(Box::new(FinishingModel), Vec::new()),
            SessionStore::Jsonl,
            temp.path().into(),
            "web-goal-finished".into(),
            IdlePolicy::FinishWhenIdle,
        );
        let task = runner.start(Some("run once".into()));
        let mut status = handle.status();
        loop {
            if matches!(&*status.borrow(), SessionStatus::Finished(_)) {
                break;
            }
            status.changed().await.unwrap();
        }
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        let (_tools, background) =
            crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
        state.registry.insert(
            "web-goal-finished".into(),
            Arc::new(LiveSession {
                handle: handle.clone(),
                task,
                store: SessionStore::Jsonl,
                background,
                sessions: Sessions::default(),
                model_name: "test-model".into(),
                role_name: None,
                created_at: chrono::Utc::now(),
                local_permit: None,
            }),
        );
        let app = router(state.clone());

        // GET stays readable (read-only), POST is a hard 409 — never a
        // hollow 202 that the closed runner would silently drop.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/web-goal-finished/goal")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        for body in [
            r#"{"action":"set","objective":"nope"}"#,
            r#"{"action":"pause"}"#,
            r#"{"action":"clear"}"#,
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/sessions/web-goal-finished/goal")
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::CONFLICT,
                "finished session must 409 on {body}"
            );
        }
    }

    #[tokio::test]
    async fn goal_post_rejects_closed_command_channel_with_409() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        // Status 非 Finished（Idle）但 command channel 已 closed（receiver
        // 被 drop，模拟 runner 任务已退出但状态尚未刷新）：POST 必须 409 ——
        // 走的是 goal_command 的 closed-channel 回退，不是 Finished 前置检查。
        let state = test_app_state("sekrit");
        let (handle, _emitter, receiver) = crate::runner::session_test_channel();
        drop(receiver);
        assert_eq!(
            &*handle.status().borrow(),
            &SessionStatus::Idle,
            "precondition: status Idle, not Finished"
        );
        assert!(
            !handle.goal_command(crate::runner::GoalCommand::Create {
                objective: "nope".into(),
                success_criteria: vec![],
            }),
            "closed channel must reject the command"
        );
        state
            .registry
            .insert("web-goal-closed".into(), live_session_with_handle(handle));
        let app = router(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/web-goal-closed/goal")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"action":"set","objective":"nope"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "closed command channel must 409, never a hollow 202"
        );
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/web-goal-closed/goal")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"action":"continue"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "closed command channel must reject continuation"
        );
    }

    #[test]
    #[cfg(not(web_ui))]
    fn placeholder_contains_running_and_never_echoes_the_token() {
        assert!(PLACEHOLDER_HTML.contains("server running"));
        assert!(
            !PLACEHOLDER_HTML.contains("__TOKEN__"),
            "the public placeholder must not interpolate the server token"
        );
        assert!(PLACEHOLDER_HTML.contains("Authorization: Bearer"));
    }

    #[test]
    fn usage_dashboard_metrics_reject_counter_and_optional_overflow() {
        let row = UsageDashboardRow {
            session_id: "s".into(),
            model: "m".into(),
            kind: "regular".into(),
            bucket_start: 0,
            call_count: 1,
            input_tokens: u64::MAX,
            output_tokens: 1,
            cache_hit_tokens: Some(u64::MAX),
            cache_miss_tokens: None,
            reasoning_tokens: None,
            cache_hit_reported_calls: 1,
            cache_miss_reported_calls: 0,
            reasoning_reported_calls: 0,
        };
        let mut metrics = DashboardMetrics::default();
        assert!(dashboard_add(&mut metrics, &row).is_ok());
        assert!(dashboard_metric_json(&metrics).is_none());
        assert!(dashboard_add(&mut metrics, &row).is_err());
    }

    /// The release UI path (include_str! table) must assemble exactly like
    /// the dev disk path: every asset present, every placeholder
    /// replaced, and the key frontend entry points inlined.
    #[cfg(web_ui)]
    #[test]
    fn usage_dashboard_embedded_ui_assembles_all_assets() {
        let html = assemble(read_embedded_ui).unwrap();
        for placeholder in [
            "/*__KATEX_CSS__*/",
            "/*__CSS__*/",
            "/*__JS_VENDOR__*/",
            "/*__JS_APP__*/",
            "/*__USAGE_DASHBOARD_VENDOR_CSS__*/",
            "/*__USAGE_DASHBOARD_VENDOR_JS__*/",
            "/*__USAGE_DASHBOARD_JS__*/",
            "<!--__PET__-->",
        ] {
            assert!(
                !html.contains(placeholder),
                "placeholder {placeholder} leaked into assembled UI"
            );
        }
        assert!(html.contains("<title>e-agent · Web UI</title>"));
        assert!(html.contains("marked.setOptions"));
        assert!(html.contains("uPlot") && html.contains("gridjs"));
        assert!(html.contains("usageDashboardGet"));
        // models.js is concatenated into the SAME app script, between
        // sessions.js and tasks.js: sse.js's tail `init()` calls
        // `syncModelPicker` (via sessions.js), so the definition must exist
        // before init runs — a separate later <script> would be too late.
        let sessions_js = read_embedded_ui("sessions.js").unwrap();
        let models_js = read_embedded_ui("models.js").unwrap();
        let tasks_js = read_embedded_ui("tasks.js").unwrap();
        assert!(!models_js.trim().is_empty(), "models.js must not be empty");
        let sessions_at = html.find(&sessions_js).expect("sessions.js inlined");
        let models_at = html.find(&models_js).expect("models.js inlined");
        let tasks_at = html.find(&tasks_js).expect("tasks.js inlined");
        assert!(
            sessions_at < models_at && models_at < tasks_at,
            "models.js must sit between sessions.js and tasks.js"
        );
        for (name, expected) in [
            (
                "vendor/uPlot.iife.min.js",
                "2d27e8ad3d228164525ce213f9dc716f39b4e3aee0cc773fb3491c96cf4921a2",
            ),
            (
                "vendor/uPlot.min.css",
                "df630c6a8d6f8eeaff264b50f73ce5b114f646ffd9a0bb74f049b0a00135fa04",
            ),
            (
                "vendor/gridjs.umd.js",
                "f7402f347715568c73f061781edd8e7dceeecdd7e2503c28a1012b7ccbc12509",
            ),
            (
                "vendor/gridjs.mermaid.min.css",
                "ab9585e3983a57267a8f22f708fe40ad70f8c1bd5688ebfba31d11a0c7cca331",
            ),
        ] {
            let bytes = read_embedded_ui(name).unwrap();
            assert_eq!(
                crate::agent::image_sha256(bytes.as_bytes()),
                expected,
                "asset {name}"
            );
        }
        let pet = read_embedded_ui("pet.html").unwrap();
        for artwork in [
            "<svg",
            "maid-silhouette",
            "maid-hair-back",
            "maid-headpiece",
            "maid-face",
            "maid-uniform",
            "maid-accents",
            ".pet-whale-svg",
            ".pet-body",
        ] {
            assert!(!pet.contains(artwork), "pet artwork leaked: {artwork}");
        }
        assert!(pet.contains("class=\"pet-whale\"") && pet.contains("hidden>"));
        assert!(pet.contains("fish.hidden = false"));
        assert!(
            !pet.contains("max-width: 480px"),
            "configured pet must remain visible on narrow screens"
        );
        assert!(html.contains("katex.renderToString"));
        // KaTeX fonts are inlined as base64 data: URLs (self-contained,
        // zero external requests): every @font-face src must be a woff2
        // data URL and no relative `fonts/` fetch may survive.
        assert!(
            !html.contains("url(fonts/"),
            "relative KaTeX font URLs leaked into assembled UI"
        );
        assert!(
            html.contains("data:font/woff2;base64,"),
            "no inlined KaTeX woff2 data URL in assembled UI"
        );
        assert_eq!(
            html.matches("data:font/woff2;base64,").count(),
            20,
            "expected exactly 20 inlined KaTeX font faces"
        );
    }

    #[tokio::test]
    async fn bundled_font_route_serves_exact_woff2_bytes() {
        use tower::util::ServiceExt;

        let app = router(test_app_state("sekrit"));
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/fonts/{FONT_FILE}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "font/woff2"
        );
        let body = axum::body::to_bytes(response.into_body(), FONT_BYTES.len() + 1)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), FONT_BYTES);
        assert_eq!(body.len(), 5_272_644);
        assert_eq!(
            crate::agent::image_sha256(body.as_ref()),
            "0eef5142e058644fc4d3b3d5ff56e17b137e2717ce0b9b858362d875ae064f10"
        );
        assert!(
            router(test_app_state("sekrit"))
                .oneshot(
                    Request::builder()
                        .uri("/fonts/not-the-bundled-font.woff2")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
                == StatusCode::NOT_FOUND
        );
    }

    /// GET / serves the assembled UI uncached: 200, text/html, no-store,
    /// and no placeholder markers in the body. Runs against the dev disk
    /// reader in debug and the embedded reader in release.
    #[cfg(web_ui)]
    #[tokio::test]
    async fn index_serves_assembled_ui_uncached() {
        use tower::util::ServiceExt;
        let app = router(Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(std::env::temp_dir()),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        }));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let body = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        for placeholder in [
            "/*__KATEX_CSS__*/",
            "/*__CSS__*/",
            "/*__JS_VENDOR__*/",
            "/*__JS_APP__*/",
            "<!--__PET__-->",
        ] {
            assert!(
                !html.contains(placeholder),
                "placeholder {placeholder} leaked into GET / body"
            );
        }
    }

    /// An `AppState` whose sessions live in a SQLite database under `root`,
    /// with the matching meta store: the refs handlers need a backend that
    /// supports links and a session row to attach one to.
    #[cfg(feature = "sqlite")]
    async fn sqlite_app_state(token: &str, root: &std::path::Path) -> Arc<AppState> {
        let factory = crate::session_factory::SessionFactory::test_factory_with_backend(
            root.to_path_buf(),
            crate::config::SessionBackend::Sqlite {
                path: Some(root.join("sessions.db").display().to_string()),
            },
        );
        let meta_store = SessionStore::connect_meta(factory.backend(), factory.root())
            .await
            .unwrap();
        Arc::new(AppState {
            factory,
            registry: Arc::new(SessionRegistry::default()),
            token: token.to_owned(),
            meta_store,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        })
    }

    /// Item 6: on JSONL a number POST must report the unsupported backend,
    /// never a git-resolution failure — the backend check comes first.
    #[tokio::test]
    async fn refs_post_on_jsonl_reports_unsupported_before_touching_git() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap(); // deliberately NOT a git repository
        let factory =
            crate::session_factory::SessionFactory::test_factory(temp.path().to_path_buf());
        let state = Arc::new(AppState {
            factory,
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let (id, session, _commands) = live_session("jsonl-refs");
        state.registry.insert(id, session);
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/jsonl-refs/refs")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"number":25}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&body),
            "this backend does not support session links",
            "a JSONL number POST must not probe git first"
        );
    }

    /// `GET /api/refs/search?number=29` — the sidebar filter's number union:
    /// 200 with exactly the sessions whose stored link IS that object (not
    /// `#129`), and 400 for junk or `0` instead of treating it as 0.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn refs_search_returns_the_sessions_linking_that_object() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let state = sqlite_app_state("sekrit", temp.path()).await;
        let store = SessionStore::connect_meta(state.factory.backend(), state.factory.root())
            .await
            .unwrap();
        let root = state.factory.root().to_path_buf();
        store
            .add_ref(
                &root,
                "links-29",
                "pr",
                "https://github.com/acme/widget/pull/29",
            )
            .await
            .expect("link #29");
        store
            .add_ref(
                &root,
                "links-129",
                "pr",
                "https://github.com/acme/widget/pull/129",
            )
            .await
            .expect("link #129");
        let app = router(state);
        let get = |path: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri(path)
                        .method("GET")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        let response = get("/api/refs/search?number=29").await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(view["supported"], true);
        assert_eq!(
            view["sessions"],
            serde_json::json!(["links-29"]),
            "…/pull/129 is a different object"
        );

        for path in [
            "/api/refs/search?number=abc",
            "/api/refs/search?number=0",
            "/api/refs/search?number=",
            "/api/refs/search",
        ] {
            let response = get(path).await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{path} must be a 400, never a silent 0"
            );
        }
    }

    /// On JSONL the search answers `supported: false` — the same answer every
    /// other ref read gives, never an empty list pretending the query ran.
    #[tokio::test]
    async fn refs_search_on_jsonl_reports_unsupported() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let factory =
            crate::session_factory::SessionFactory::test_factory(temp.path().to_path_buf());
        let state = Arc::new(AppState {
            factory,
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/refs/search?number=29")
                    .method("GET")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(view["supported"], false);
        assert_eq!(view["sessions"], serde_json::json!([]));
    }

    /// A link is a row keyed by (workspace, session, url), and the storage
    /// primitive needs no `sessions` metadata row to hold one. The add
    /// endpoint must therefore accept an id that has no live handle and no
    /// metadata row (another client's session, a store copied to a new root):
    /// refusing it made a link impossible to create for exactly the sessions
    /// that never write that row, and bought nothing — the row is only ever
    /// read back by naming the same id.
    ///
    /// What such a session really cannot do is resolve a bare NUMBER: with no
    /// live handle there is no known workspace, so no `origin` may be read —
    /// and guessing one would file the link against someone else's repo.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn refs_post_accepts_a_session_id_without_a_metadata_row() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let state = sqlite_app_state("sekrit", temp.path()).await;
        let store = SessionStore::connect_meta(state.factory.backend(), state.factory.root())
            .await
            .unwrap();
        let app = router(state.clone());
        let post = |id: &'static str, body: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri(format!("/api/sessions/{id}/refs"))
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };
        // No live handle, no metadata row: the URL form must still store it.
        assert!(
            !store
                .session_exists(state.factory.root(), "never-existed")
                .await
                .unwrap(),
            "the point of this test is an id with no metadata row"
        );
        let response = post(
            "never-existed",
            r#"{"url":"https://github.com/acme/widget/pull/25"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            view["refs"][0]["url"],
            "https://github.com/acme/widget/pull/25"
        );
        assert_eq!(
            store
                .list_refs(state.factory.root(), "never-existed")
                .await
                .unwrap()
                .iter()
                .map(|link| link.url.clone())
                .collect::<Vec<_>>(),
            vec!["https://github.com/acme/widget/pull/25".to_owned()],
            "the row is readable by the same session id, with or without metadata"
        );

        // The number form is the part that needs a workspace: refused with
        // the reason, never resolved against some other session's `origin`.
        let response = post("never-existed", r#"{"number":25}"#).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&body),
            "this session's workspace is unknown — pass a full URL instead"
        );
        assert_eq!(
            store
                .list_refs(state.factory.root(), "never-existed")
                .await
                .unwrap()
                .len(),
            1,
            "the refused number POST adds nothing"
        );
    }

    /// A URL carries its own kind in its path: a GitHub `/pull/N` is a pull
    /// request, `/issues/N` an issue, and every URL without a recognised shape
    /// is a plain link (which is what the editor's removed 「链接」 choice used
    /// to record). Nothing in the request states a kind.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn refs_post_takes_a_urls_kind_from_its_own_path() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let state = sqlite_app_state("sekrit", temp.path()).await;
        let store = SessionStore::connect_meta(state.factory.backend(), state.factory.root())
            .await
            .unwrap();
        store
            .create_meta(
                state.factory.root(),
                "editor",
                Some("m"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let app = router(state.clone());
        let post = |body: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri("/api/sessions/editor/refs")
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };
        for (body, kind, url) in [
            (
                r#"{"url":"https://github.com/acme/widget/pull/9"}"#,
                "pr",
                "https://github.com/acme/widget/pull/9",
            ),
            (
                r#"{"url":"https://github.com/acme/widget/issues/8"}"#,
                "issue",
                "https://github.com/acme/widget/issues/8",
            ),
            (
                r#"{"url":"https://example.org/docs/x"}"#,
                "link",
                "https://example.org/docs/x",
            ),
            // `+27` IS 27: the stored object wins on this path exactly as it
            // does in the tool, instead of being filed as a plain link.
            (
                r#"{"url":"https://github.com/acme/widget/pull/+27"}"#,
                "pr",
                "https://github.com/acme/widget/pull/27",
            ),
            // Another forge's `/issues/7` is NOT a GitHub object: a plain
            // link, stored as given (the watcher could never read it).
            (
                r#"{"url":"https://example.org/a/b/issues/7"}"#,
                "link",
                "https://example.org/a/b/issues/7",
            ),
        ] {
            let response = post(body).await;
            assert_eq!(response.status(), StatusCode::OK, "{body}");
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let chip = view["refs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|chip| chip["url"] == url)
                .unwrap_or_else(|| panic!("{body} did not add {url}: {view}"));
            assert_eq!(chip["kind"], kind, "{body}");
            assert!(
                view.get("note").is_none(),
                "a URL needs no lookup, so nothing is assumed: {body}"
            );
        }
        assert_eq!(
            store
                .list_refs(state.factory.root(), "editor")
                .await
                .unwrap()
                .iter()
                .map(|link| (link.kind.as_str(), link.url.as_str()))
                .collect::<Vec<_>>(),
            [
                ("pr", "https://github.com/acme/widget/pull/9"),
                ("issue", "https://github.com/acme/widget/issues/8"),
                ("link", "https://example.org/docs/x"),
                ("pr", "https://github.com/acme/widget/pull/27"),
                ("link", "https://example.org/a/b/issues/7"),
            ],
            "the stored rows carry the kinds their paths named"
        );

        // An OLD client body — `kind` plus `url` — must not be silently
        // re-read as something else: the unknown field is a 400 naming the
        // accepted shapes.
        let response = post(r#"{"kind":"link","url":"https://example.org/docs/y"}"#).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let message = String::from_utf8_lossy(&bytes);
        assert!(
            message.contains("{\"number\": 27}")
                && message.contains("{\"url\"")
                && message.contains("unknown field `kind`"),
            "a stale body is refused, naming the accepted shapes: {message}"
        );
        assert!(
            !store
                .list_refs(state.factory.root(), "editor")
                .await
                .unwrap()
                .iter()
                .any(|link| link.url == "https://example.org/docs/y"),
            "the refused stale body adds nothing"
        );

        // Only a body we cannot READ as this shape is rewritten to that 400.
        // A wrong `Content-Type` is the extractor's own 415, not a 400, so a
        // client sees what actually went wrong.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/editor/refs")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from(r#"{"number": 27}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "a wrong content type keeps the extractor's 415"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let message = String::from_utf8_lossy(&bytes);
        assert!(
            !message.contains("send one link"),
            "the 415 must not be rewritten into the body-shape 400: {message}"
        );
        assert_eq!(
            store
                .list_refs(state.factory.root(), "editor")
                .await
                .unwrap()
                .len(),
            5,
            "the refused content type adds nothing"
        );
    }

    /// ONE number grammar on the HTTP path too (the same rule the tool and the
    /// editor apply): `# 27` is not a number — the space makes it a URL `ref`,
    /// which is refused — and `0` is not a link. Both refusals name the forms.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn refs_post_refuses_a_number_spelling_it_cannot_use() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let state = sqlite_app_state("sekrit", temp.path()).await;
        let store = SessionStore::connect_meta(state.factory.backend(), state.factory.root())
            .await
            .unwrap();
        store
            .create_meta(
                state.factory.root(),
                "editor",
                Some("m"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let app = router(state.clone());
        let post = |body: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .uri("/api/sessions/editor/refs")
                            .method("POST")
                            .header(header::AUTHORIZATION, "Bearer sekrit")
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                (status, String::from_utf8_lossy(&bytes).into_owned())
            }
        };
        // `# 27` reaches the URL arm (it is not `^#?[0-9]+$`) and is refused
        // with the accepted forms.
        let (status, body) = post(r##"{"url":"# 27"}"##).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.contains("27 or #27") && body.contains("`url`") && body.contains("http(s) URL"),
            "the refusal names the accepted forms: {body}"
        );
        // `0` is not a link.
        let (status, body) = post(r#"{"number":0}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.contains("27 or #27") && body.contains("`url`"),
            "the refusal names the accepted forms: {body}"
        );
        assert!(
            store
                .list_refs(state.factory.root(), "editor")
                .await
                .unwrap()
                .is_empty(),
            "neither refusal stores a row"
        );
    }

    /// Link status is display-only and must never take the links down with it:
    /// a PR/issue GitHub cannot be asked about (another forge here, so the test
    /// makes no network call) is `unknown`, a plain link has no status at all,
    /// and both keep their rows and labels.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn refs_status_is_unknown_for_a_link_github_cannot_be_asked_about() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let state = sqlite_app_state("sekrit", temp.path()).await;
        let store = SessionStore::connect_meta(state.factory.backend(), state.factory.root())
            .await
            .unwrap();
        store
            .create_meta(
                state.factory.root(),
                "status",
                Some("m"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        // A PR row on another forge: the URL add path would file this as a
        // plain link (no watcher could read it), so it is seeded straight into
        // the store — the shape a legacy row can still have.
        store
            .add_ref(
                state.factory.root(),
                "status",
                "pr",
                "https://gitlab.com/acme/widget/pull/3",
            )
            .await
            .unwrap();
        let app = router(state);
        let call = |method: &'static str, path: &'static str, body: Option<&'static str>| {
            let app = app.clone();
            async move {
                let request = Request::builder()
                    .uri(path)
                    .method(method)
                    .header(header::AUTHORIZATION, "Bearer sekrit");
                let request = match body {
                    Some(body) => request
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body)),
                    None => request.body(Body::empty()),
                }
                .unwrap();
                app.oneshot(request).await.unwrap()
            }
        };
        let response = call(
            "POST",
            "/api/sessions/status/refs",
            Some(r#"{"url":"https://example.org/docs/x"}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let response = call("GET", "/api/sessions/status/refs/status?refresh=1", None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(view["supported"], true);
        assert_eq!(
            view["statuses"]["https://gitlab.com/acme/widget/pull/3"]["state"], "unknown",
            "a PR GitHub cannot be asked about is unknown, never a guess"
        );
        assert!(
            view["statuses"]["https://example.org/docs/x"].is_null(),
            "a plain link has no status entry at all"
        );
        assert!(
            view["statuses"].as_object().unwrap().len() == 1,
            "exactly the unreadable PR carries a state: {view}"
        );
        // ...and it carries NO diff size: `additions`/`deletions`/`changed_files`
        // are absent, never a placeholder `0` that would read as "+0 / −0".
        let unread = &view["statuses"]["https://gitlab.com/acme/widget/pull/3"];
        // An explicit refresh is not a last-known read.
        assert!(
            unread.get("state_age_secs").is_none(),
            "the gh-backed answer claims no age: {unread}"
        );
        for field in ["additions", "deletions", "changed_files"] {
            assert!(
                unread.get(field).is_none(),
                "an unread PR has no {field}: {unread}"
            );
        }
        // Both rows — and their labels — survive an unreadable status.
        let response = call("GET", "/api/sessions/status/refs", None).await;
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let links: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            links["refs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|chip| (
                    chip["kind"].as_str().unwrap_or_default().to_owned(),
                    chip["url"].as_str().unwrap_or_default().to_owned(),
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "pr".to_owned(),
                    "https://gitlab.com/acme/widget/pull/3".to_owned()
                ),
                ("link".to_owned(), "https://example.org/docs/x".to_owned()),
            ],
            "status never takes the links down with it"
        );
    }

    /// A PR whose numbers WERE read serves its diff size on the wire:
    /// `additions`/`deletions`/`changed_files` — the popover's
    /// `+N / −M · K 个文件` row — and nothing else changes about the
    /// observation (`state_line` still carries the state, not the diff).
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn refs_status_carries_the_pr_diff_size_when_it_was_read() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let state = sqlite_app_state("sekrit", temp.path()).await;
        let store = SessionStore::connect_meta(state.factory.backend(), state.factory.root())
            .await
            .unwrap();
        store
            .create_meta(
                state.factory.root(),
                "sized",
                Some("m"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let url = "https://github.com/acme/widget/pull/9876";
        store
            .add_ref(state.factory.root(), "sized", "pr", url)
            .await
            .unwrap();
        // The chip cache IS the observation the handler serves on a
        // non-refresh read: seed it instead of standing up a `gh` fixture, so
        // this test asserts the WIRE shape, not the CLI plumbing (which
        // `link_status` covers on its own).
        let mut status =
            crate::link_status::status_for_test(crate::link_status::READY, None, Vec::new(), None);
        status.additions = Some(1234);
        status.deletions = Some(567);
        status.changed_files = Some(12);
        crate::link_status::seed_for_test("pr", url, status);

        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/sized/refs/status")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let seen = &view["statuses"][url];
        assert_eq!(seen["state"], crate::link_status::READY);
        assert_eq!(seen["additions"], 1234);
        assert_eq!(seen["deletions"], 567);
        assert_eq!(seen["changed_files"], 12);
        // The diff is DATA beside the one line: the line keeps its dimensions
        // (`detail`/`state_line` unchanged — no `+1234 / −567` glued on).
        assert_eq!(seen["detail"], "可合", "the line is unchanged: {seen}");
        assert_eq!(seen["state_line"], "可合", "the line is unchanged: {seen}");
    }

    /// A STACK link answers with its layers: `refs[]` (the sidebar's list) has
    /// no room for them and no use for them, so the chip's `/refs/status` is
    /// the ONE read that carries them, in the stack's own order (bottom → top).
    /// A PR's answer keeps its exact shape — it gains no `layers` field.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn refs_status_carries_a_stacks_layers_and_a_pr_keeps_its_shape() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let state = sqlite_app_state("sekrit", temp.path()).await;
        let store = SessionStore::connect_meta(state.factory.backend(), state.factory.root())
            .await
            .unwrap();
        store
            .create_meta(
                state.factory.root(),
                "stacked",
                Some("m"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let stack = "https://github.com/acme/widget/stack/10811";
        let pr = "https://github.com/acme/widget/pull/27";
        for (kind, url) in [("stack", stack), ("pr", pr)] {
            store
                .add_ref(state.factory.root(), "stacked", kind, url)
                .await
                .unwrap();
        }
        // Observations as the chip cache holds them: one stack read and one PR
        // read, seeded instead of standing up a `gh` fixture (the CLI plumbing
        // has its own tests in `link_status`).
        let mut stacked =
            crate::link_status::status_for_test(crate::link_status::DRAFT, None, Vec::new(), None);
        stacked.layers = Some(vec![
            crate::link_status::StackLayer {
                number: 10803,
                state: crate::link_status::DRAFT,
                draft: true,
                title: None,
                head_ref: None,
            },
            crate::link_status::StackLayer {
                number: 10804,
                state: crate::link_status::DRAFT,
                draft: true,
                title: None,
                head_ref: None,
            },
        ]);
        crate::link_status::seed_for_test("stack", stack, stacked);
        crate::link_status::seed_for_test(
            "pr",
            pr,
            crate::link_status::status_for_test(crate::link_status::READY, None, Vec::new(), None),
        );

        let app = router(state);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/stacked/refs/status")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let seen = &view["statuses"][stack];
        assert_eq!(seen["state"], crate::link_status::DRAFT);
        assert_eq!(seen["layers"][0]["number"], 10803);
        assert_eq!(seen["layers"][0]["state"], crate::link_status::DRAFT);
        assert_eq!(seen["layers"][1]["number"], 10804);
        assert!(
            seen["layers"][0].get("title").is_none() && seen["layers"][0].get("head_ref").is_none(),
            "a layer whose fields were not read carries neither: {seen}"
        );
        assert!(
            view["statuses"][pr].get("layers").is_none(),
            "a PR gains no layers: {view}"
        );

        // The explicit cache-only read answers the SAME layers
        // from memory — a stack does not lose them on the tick.
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/stacked/refs/status?cache_only=1")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let seen = &view["statuses"][stack];
        assert_eq!(seen["state"], crate::link_status::DRAFT);
        assert_eq!(seen["layers"][1]["number"], 10804);
        assert!(
            seen["state_age_secs"].is_u64(),
            "the age travels with the observation: {seen}"
        );
        assert!(
            seen.get("watching").is_none(),
            "a stack is never watched, so nothing can have stopped: {seen}"
        );
    }

    /// The default chip query reads the SIDEBAR'S cache — the same
    /// `last_known_status` the session list paints, with the same age — and
    /// runs no `gh`. The old shape of this bug was two clients holding two
    /// answers: the list kept up with the cache while the chip kept the state
    /// it read once when the session opened.
    ///
    /// `NoGhGuard` is the tripwire: any path that reaches the command seam
    /// panics, so "never asks `gh`" is enforced here, not merely intended.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn refs_status_cache_only_answers_from_the_cache_without_gh() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let state = sqlite_app_state("sekrit", temp.path()).await;
        let store = SessionStore::connect_meta(state.factory.backend(), state.factory.root())
            .await
            .unwrap();
        store
            .create_meta(
                state.factory.root(),
                "cache-only",
                Some("m"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let observed = "https://github.com/cache-only-probe/widget/pull/71";
        let never_observed = "https://github.com/cache-only-probe/widget/pull/72";
        let plain = "https://example.org/docs/cache-only";
        for (kind, url) in [("pr", observed), ("pr", never_observed), ("link", plain)] {
            store
                .add_ref(state.factory.root(), "cache-only", kind, url)
                .await
                .unwrap();
        }
        // 185 s old: three chip windows past, so the DEFAULT read would have
        // to run `gh` (and the age is what tells the reader it is old).
        let stored_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(185))
            .expect("this machine has been up for more than 185 s");
        let mut seeded = cached_ready_status();
        seeded.unresolved = Some(3);
        seeded.failing = vec!["build".to_owned()];
        crate::link_status::seed_at_for_test("pr", observed, stored_at, seeded);

        let app = router(state);
        let _no_gh = crate::link_status::NoGhGuard::arm();
        for query in ["", "?refresh=0", "?refresh=true", "?refresh=1&cache_only=1"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/sessions/cache-only/refs/status{query}"))
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                view["statuses"][observed]["state"],
                crate::link_status::READY
            );
            assert!(view["statuses"].get(never_observed).is_none());
        }
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/cache-only/refs/status?cache_only=1")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(view["supported"], true);
        let statuses = view["statuses"]
            .as_object()
            .expect("statuses is an object")
            .clone();

        let row = &view["statuses"][observed];
        assert_eq!(
            row["state"],
            crate::link_status::READY,
            "the sidebar's colour, served to the chip: {row}"
        );
        let age = row["state_age_secs"]
            .as_u64()
            .unwrap_or_else(|| panic!("the age travels with the state: {row}"));
        assert!((185..=186).contains(&age), "185 s is a real age: {age}");
        // ONE fact: the list's reader answers the same state and the same age.
        let sidebar = crate::link_status::last_known_state("pr", observed).expect("observed once");
        assert_eq!(row["state"], sidebar.state, "same state as the sidebar row");
        assert!(
            age.abs_diff(sidebar.age_secs) <= 1,
            "same age as the sidebar row: chip {age} vs list {}",
            sidebar.age_secs
        );
        // The WHOLE observation travels, or the chip's popover would keep
        // printing an older answer than its own dot.
        assert_eq!(row["state_line"], "READY", "the state word: {row}");
        assert_eq!(row["unresolved"], 3, "the comment count: {row}");
        assert_eq!(row["failing"][0], "build", "the failing checks: {row}");

        // Never observed: no state AND no age — an invented `0` would claim an
        // observation nobody made.
        assert!(
            !statuses.contains_key(never_observed),
            "a link nobody observed has no status entry: {view}"
        );
        // A plain link never has a status, in either mode.
        assert!(
            !statuses.contains_key(plain),
            "a plain link has no status entry: {view}"
        );
        assert_eq!(statuses.len(), 1, "exactly the observed PR: {view}");
    }

    /// A last-known read retains the stop reason even for a stale ready state.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn refs_status_cache_only_carries_a_stopped_watch_and_its_reason() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let state = sqlite_app_state("sekrit", temp.path()).await;
        let store = SessionStore::connect_meta(state.factory.backend(), state.factory.root())
            .await
            .unwrap();
        store
            .create_meta(
                state.factory.root(),
                "watch-stopped",
                Some("m"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let observed = "https://github.com/watch-stopped-probe/widget/pull/81";
        let never = "https://github.com/watch-stopped-probe/widget/pull/82";
        for url in [observed, never] {
            store
                .add_ref(state.factory.root(), "watch-stopped", "pr", url)
                .await
                .unwrap();
        }
        // The stop table is process-global: clear it even when an assertion
        // fails, so a sibling test never sees this fixture's stop.
        struct ClearStops([&'static str; 2]);
        impl Drop for ClearStops {
            fn drop(&mut self) {
                for url in self.0 {
                    crate::ref_watch::clear_stop_for_test("pr", url);
                }
            }
        }
        let _clear = ClearStops([observed, never]);
        // A fresh READY: exactly the colour the chip would keep painting.
        crate::link_status::seed_for_test("pr", observed, cached_ready_status());
        // The watcher gave up on both links: one has an observation, one never
        // got one.
        crate::ref_watch::stop_for_test("pr", observed, true);
        crate::ref_watch::stop_for_test("pr", never, false);

        let app = router(state);
        let call = |uri: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .uri(uri)
                            .header(header::AUTHORIZATION, "Bearer sekrit")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
            }
        };

        let _no_gh = crate::link_status::NoGhGuard::arm();
        let view = call("/api/sessions/watch-stopped/refs/status?cache_only=1").await;
        let row = &view["statuses"][observed];
        assert_eq!(
            row["state"],
            crate::link_status::READY,
            "the cached colour is still reported beside it: {row}"
        );
        assert_eq!(
            row["watching"],
            crate::link_status::WATCHING_STOPPED,
            "the stop state rides along, so the heartbeat cannot erase it: {row}"
        );
        assert_eq!(row["reason"], "列表超过可读取上限", "{row}");
        // Same fact as the chip's default read, which words it as ONE line.
        let key = crate::link_status::target("pr", observed)
            .expect("a GitHub target")
            .key()
            .to_owned();
        let default_line = crate::ref_watch::unreadable(&key).expect("the watch is stopped");
        assert!(
            default_line.contains(row["reason"].as_str().unwrap_or_default()),
            "both reads name the same reason: {default_line} vs {row}"
        );

        // A stopped link this process never observed is still reported: an
        // absent entry would let the next whole-table replacement forget it.
        let cold = &view["statuses"][never];
        assert_eq!(cold["watching"], "stopped", "{view}");
        assert_eq!(cold["reason"], "返回的记录无法解析", "{view}");
        assert!(
            cold.get("state_age_secs").is_none(),
            "no observation, no age: {cold}"
        );

        // A cleared stop (the one retry the per-link button asks for) is not
        // claimed any more, and the never-observed link is absent again.
        for url in [observed, never] {
            crate::ref_watch::clear_stop_for_test("pr", url);
        }
        let after = call("/api/sessions/watch-stopped/refs/status?cache_only=1").await;
        assert!(
            after["statuses"][observed].get("watching").is_none(),
            "a retried watch stops claiming it is stopped: {after}"
        );
        assert!(
            after["statuses"]
                .as_object()
                .is_some_and(|rows| { !rows.contains_key(never) }),
            "and a link with no observation and no stop stays absent: {after}"
        );
    }

    /// A session whose links CAN be added and whose numbers CAN be resolved:
    /// a git root whose `origin` is a GitHub remote, a SQLite app state, and
    /// one LIVE session bound to a SQLite store (the handler writes through
    /// the live session's own store, and only a live handle has a workspace).
    #[cfg(feature = "sqlite")]
    async fn refs_live_state(
        temp: &std::path::Path,
        id: &str,
    ) -> (Arc<AppState>, SessionStore, Router) {
        for args in [
            vec!["init", "-q"],
            vec!["remote", "add", "origin", "git@github.com:Acme/Widget.git"],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(temp)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let state = sqlite_app_state("sekrit", temp).await;
        let store = SessionStore::connect_meta(state.factory.backend(), state.factory.root())
            .await
            .unwrap();
        insert_live_session(&state, id).await;
        let app = router(state.clone());
        (state, store, app)
    }

    /// Register one LIVE session bound to its own SQLite store: the handler
    /// writes through the live session's store, and only a live handle has a
    /// workspace.
    #[cfg(feature = "sqlite")]
    async fn insert_live_session(state: &Arc<AppState>, id: &str) {
        let live_store = SessionStore::connect(state.factory.backend(), state.factory.root(), id)
            .await
            .unwrap();
        let (handle, _emitter, _commands) = crate::runner::session_test_channel();
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        let (_tools, background) =
            crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
        state.registry.insert(
            id.to_owned(),
            Arc::new(LiveSession {
                handle,
                task: crate::runner::SessionTask::from_join_handle(tokio::spawn(async {})),
                store: live_store,
                background,
                sessions: Sessions::default(),
                model_name: "test-model".into(),
                role_name: None,
                created_at: chrono::Utc::now(),
                local_permit: None,
            }),
        );
    }

    /// A DELETE may evict only the status entry of a row it ACTUALLY removed.
    /// Two sessions can hold the same URL, so a DELETE from a session that
    /// owns nothing used to wipe the owner's cached status — the handler
    /// forgot by the REQUEST's inferred kind instead of the removed row.
    #[cfg(all(feature = "sqlite", unix))]
    #[tokio::test]
    async fn refs_delete_forgets_only_a_row_it_actually_removed() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let (state, store, app) = refs_live_state(temp.path(), "owner").await;
        insert_live_session(&state, "other").await;
        let url = "https://github.com/acme/widget/pull/41";
        let (status, body) = post_ref(&app, "owner", &format!(r#"{{"url":"{url}"}}"#)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        crate::link_status::seed_for_test(
            "pr",
            url,
            crate::link_status::status_for_test(crate::link_status::READY, None, Vec::new(), None),
        );
        assert_eq!(
            crate::link_status::cached_state("pr", url),
            Some(crate::link_status::READY),
            "the status to protect is cached before the DELETE"
        );

        let delete = |id: &'static str, app: Router| async move {
            app.oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/refs?url={url}"))
                    .method("DELETE")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        };
        // A session that does not own the URL removes NOTHING — so it must
        // forget nothing either.
        let response = delete("other", app.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(view["refs"], serde_json::json!([]), "nothing to remove");
        assert_eq!(
            crate::link_status::cached_state("pr", url),
            Some(crate::link_status::READY),
            "a no-op DELETE must not evict another session's cached status"
        );
        assert_eq!(
            store.list_refs(temp.path(), "owner").await.unwrap().len(),
            1,
            "the owner's row is untouched"
        );

        // The owner's own DELETE removes the row AND its status.
        let response = delete("owner", app.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            crate::link_status::cached_state("pr", url),
            None,
            "an actual removal evicts the row's cached status"
        );
        assert!(
            store
                .list_refs(temp.path(), "owner")
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// A `gh` stand-in for [`refs_live_state`]: `gh api -i` answered from a
    /// script with one status line and one body, and every invocation
    /// appended to a log, so a test can prove HOW MANY lookups ran. The
    /// program is armed through the same thread-local seam the production
    /// call reads; a path that cannot run stands in for a machine without
    /// `gh`.
    #[cfg(all(feature = "sqlite", unix))]
    fn gh_lookup_fixture(
        dir: &std::path::Path,
        name: &str,
        status: &str,
        body: &str,
    ) -> (String, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join(name);
        let log = dir.join(format!("{name}.log"));
        let text = format!(
            "#!/bin/sh\necho call >> '{log}'\nprintf 'HTTP/2.0 {status}\\r\\n\\r\\n%s' '{body}'\n",
            log = log.display(),
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (script.display().to_string(), log)
    }

    /// POST one `/refs` body and hand back the status and the raw body text.
    #[cfg(all(feature = "sqlite", unix))]
    async fn post_ref(app: &Router, id: &str, body: &str) -> (StatusCode, String) {
        use tower::util::ServiceExt;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/refs"))
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// 「自动」 + a number: the request carries `{number}` and nothing else, so
    /// the KIND is detected instead of assumed. One repository shares a number
    /// space between issues and pull requests, and `<repo>/issues/N` serves
    /// both — only a pull request carries a `pull_request` object, so that
    /// field is the answer. The issue case is the one the old PR default got
    /// WRONG: it stored an issue as a `pr` with a `/pull/N` URL.
    #[cfg(all(feature = "sqlite", unix))]
    #[tokio::test]
    async fn refs_post_detects_whether_a_bare_number_is_a_pr_or_an_issue() {
        let temp = tempfile::tempdir().unwrap();
        let (_state, store, app) = refs_live_state(temp.path(), "auto-kind").await;
        let (program, log) = gh_lookup_fixture(
            temp.path(),
            "gh-pr",
            "200 OK",
            r#"{"number":29,"title":"One identity for a link","state":"open","pull_request":{"url":"https://api.github.com/repos/acme/widget/pulls/29"}}"#,
        );
        let _guard = crate::tools::link_ref::LookupProgramGuard::arm(&program);

        let (status, body) = post_ref(&app, "auto-kind", r#"{"number":29}"#).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["refs"][0]["kind"], "pr");
        assert_eq!(
            view["refs"][0]["url"], "https://github.com/acme/widget/pull/29",
            "the detected PR resolves to the canonical /pull/ URL"
        );
        assert!(
            view.get("note").is_none(),
            "a detected kind is not an assumption, so there is nothing to note"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().lines().count(),
            1,
            "one number asked GitHub exactly once"
        );

        // The SAME shape, but no `pull_request`: that number is an ISSUE, and
        // the row must say so — the old default filed it as a PR.
        let (program, _log) = gh_lookup_fixture(
            temp.path(),
            "gh-issue",
            "200 OK",
            r#"{"number":30,"title":"Chips overlap","state":"open"}"#,
        );
        drop(_guard);
        let _guard = crate::tools::link_ref::LookupProgramGuard::arm(&program);
        let (status, body) = post_ref(&app, "auto-kind", r#"{"number":30}"#).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["refs"][1]["kind"], "issue");
        assert_eq!(
            view["refs"][1]["url"],
            "https://github.com/acme/widget/issues/30"
        );
        assert_eq!(
            store
                .list_refs(temp.path(), "auto-kind")
                .await
                .unwrap()
                .iter()
                .map(|link| (link.kind.as_str(), link.url.as_str()))
                .collect::<Vec<_>>(),
            [
                ("pr", "https://github.com/acme/widget/pull/29"),
                ("issue", "https://github.com/acme/widget/issues/30"),
            ],
            "the detected kinds are what the rows carry"
        );
    }

    /// A number GitHub cannot answer for is an ERROR and stores nothing — a
    /// 404 (nothing exists) and, just as firmly, a lookup that cannot run (the
    /// kind would be a guess, and a guessed row, chip and watch would point at
    /// the wrong object). The reply therefore carries no `note` field and no
    /// half-assumed row; the full URL is the way forward.
    #[cfg(all(feature = "sqlite", unix))]
    #[tokio::test]
    async fn refs_post_refuses_a_number_it_cannot_look_up() {
        let temp = tempfile::tempdir().unwrap();
        let (_state, store, app) = refs_live_state(temp.path(), "auto-kind").await;

        let (program, log) = gh_lookup_fixture(
            temp.path(),
            "gh-404",
            "404 Not Found",
            r#"{"message":"Not Found","documentation_url":"https://docs.github.com/rest"}"#,
        );
        let guard = crate::tools::link_ref::LookupProgramGuard::arm(&program);
        let (status, body) = post_ref(&app, "auto-kind", r#"{"number":77}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            "GitHub answered 404 for acme/widget#77: not found, or not visible to this token.",
            "a missing number says WHAT GitHub answered, and that it may be a \
             visibility problem rather than an absent link"
        );
        assert!(
            store
                .list_refs(temp.path(), "auto-kind")
                .await
                .unwrap()
                .is_empty(),
            "a number that does not exist adds no row"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().lines().count(),
            1,
            "exactly one lookup, and it was the 404"
        );

        // A `gh` that cannot run: no answer means NO row. The old behaviour
        // stored a PR-shaped URL plus a note, which a chip and a watch would
        // then follow to the wrong object.
        drop(guard);
        let missing = temp.path().join("no-such-gh");
        let _guard =
            crate::tools::link_ref::LookupProgramGuard::arm(&missing.display().to_string());
        let (status, body) = post_ref(&app, "auto-kind", r#"{"number":31}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.contains("cannot tell what acme/widget#31 is")
                && body.contains("did not run")
                && body.contains("pass the full URL instead"),
            "the refusal says WHY and what to do instead: {body}"
        );
        assert!(
            store
                .list_refs(temp.path(), "auto-kind")
                .await
                .unwrap()
                .is_empty(),
            "an unanswerable lookup stores NOTHING"
        );

        // Only a NUMBER asks: a URL carries its own kind, so the fixture a
        // URL add would log never runs — and a successful add has exactly the
        // two documented fields, no `note`.
        let (program, log) = gh_lookup_fixture(
            temp.path(),
            "gh-url-only",
            "200 OK",
            r#"{"number":29,"pull_request":{}}"#,
        );
        drop(_guard);
        let _guard = crate::tools::link_ref::LookupProgramGuard::arm(&program);
        for body in [
            r#"{"url":"https://github.com/acme/widget/pull/29"}"#,
            r#"{"url":"https://github.com/acme/widget/issues/32"}"#,
            r#"{"url":"https://example.org/docs/x"}"#,
        ] {
            let (status, reply) = post_ref(&app, "auto-kind", body).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            let view: serde_json::Value = serde_json::from_str(&reply).unwrap();
            let keys: Vec<&str> = view
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                keys,
                ["supported", "refs"],
                "the reply has no note field at all: {reply}"
            );
        }
        assert!(!log.exists(), "a URL add must never call GitHub");
    }

    /// The single-input form's edges: BOTH a number and a URL is refused (a
    /// request names one thing), and a session with no live handle still has
    /// no workspace to read `origin` from — so it asks for a full URL instead
    /// of guessing a repository, and never reaches GitHub.
    #[cfg(all(feature = "sqlite", unix))]
    #[tokio::test]
    async fn refs_post_takes_one_selector_and_a_number_needs_a_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let (_state, store, app) = refs_live_state(temp.path(), "auto-kind").await;
        let (program, log) = gh_lookup_fixture(
            temp.path(),
            "gh-unused",
            "200 OK",
            r#"{"number":29,"pull_request":{}}"#,
        );
        let _guard = crate::tools::link_ref::LookupProgramGuard::arm(&program);

        let (status, body) = post_ref(
            &app,
            "auto-kind",
            r#"{"number":29,"url":"https://github.com/acme/widget/pull/29"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "provide `number` (27) or `url`");

        let (status, body) = post_ref(&app, "never-existed", r#"{"number":29}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body, "this session's workspace is unknown — pass a full URL instead",
            "no live handle still means no workspace, even in a GitHub repo"
        );
        assert!(
            store
                .list_refs(temp.path(), "never-existed")
                .await
                .unwrap()
                .is_empty(),
            "the refused bare number adds nothing"
        );
        assert!(
            store
                .list_refs(temp.path(), "auto-kind")
                .await
                .unwrap()
                .is_empty(),
            "the refused two-form request adds nothing either"
        );
        assert!(
            !log.exists(),
            "neither refusal needed GitHub, so it must not have been asked"
        );
    }

    /// A chip is shortened to `#27` only when the link lives in the session's
    /// OWN repository — the same host AND the same owner/repo. Anywhere else
    /// the prefix stays: another repository, another host, and a plain link
    /// (which is never shortened at all). With no evidence — an unknown
    /// workspace, or one whose `origin` is not a GitHub remote — nothing is
    /// shortened.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn ref_chips_shorten_only_the_sessions_own_repository() {
        let temp = tempfile::tempdir().unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["remote", "add", "origin", "git@github.com:acme/widget.git"],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(temp.path())
                .status()
                .unwrap();
            assert!(status.success());
        }
        let link = |kind: &str, url: &str, label: &str| crate::session_store::SessionRef {
            kind: kind.into(),
            url: url.into(),
            label: label.into(),
        };
        let refs = vec![
            link(
                "pr",
                "https://github.com/acme/widget/pull/27",
                "acme/widget#27",
            ),
            link(
                "issue",
                "https://github.com/acme/widget/issues/22",
                "acme/widget#22",
            ),
            link(
                "pr",
                "https://github.com/acme/other/pull/27",
                "acme/other#27",
            ),
            link(
                "pr",
                "https://gitlab.com/acme/widget/pull/27",
                "gitlab.com/acme/widget#27",
            ),
            link("link", "https://example.org/docs/x", "example.org/docs/x"),
        ];
        let chips = ref_chips(
            Some(temp.path()),
            refs.clone(),
            &crate::config::RefAbbr::default(),
        )
        .await;
        assert_eq!(chips[0].short.as_deref(), Some("#27"));
        assert_eq!(chips[1].short.as_deref(), Some("#22"));
        assert_eq!(chips[2].short, None, "another repository keeps the prefix");
        assert_eq!(chips[3].short, None, "another host keeps the prefix");
        assert_eq!(chips[4].short, None, "a plain link is never shortened");
        assert_eq!(chips[0].label, "acme/widget#27", "the full identity stays");
        assert!(
            ref_chips(None, refs.clone(), &crate::config::RefAbbr::default())
                .await
                .iter()
                .all(|chip| chip.short.is_none()),
            "an unknown workspace shortens nothing"
        );
        let bare = tempfile::tempdir().unwrap();
        assert!(
            ref_chips(Some(bare.path()), refs, &crate::config::RefAbbr::default())
                .await
                .iter()
                .all(|chip| chip.short.is_none()),
            "a workspace without a GitHub origin shortens nothing"
        );
    }

    /// `[ref_abbr]` replaces exactly the `owner/repo` prefix a chip prints: a
    /// configured repository reads `EE#123` / `EE⧉66`, the session's OWN
    /// repository keeps its bare number, and a third repository with no
    /// configured name keeps the qualified label. `label` (the popover, the
    /// tooltip, `unlink_ref` and the model-facing tool) never changes — the
    /// abbreviation is display and input only, and the URL stays canonical.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn ref_abbr_names_chips_and_sidebar_rows() {
        let temp = tempfile::tempdir().unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["remote", "add", "origin", "git@github.com:acme/widget.git"],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(temp.path())
                .status()
                .unwrap();
            assert!(status.success());
        }
        let link = |kind: &str, url: &str, label: &str| crate::session_store::SessionRef {
            kind: kind.into(),
            url: url.into(),
            label: label.into(),
        };
        let refs = vec![
            link(
                "pr",
                "https://github.com/greptimeteam/greptimedb-enterprise/pull/123",
                "greptimeteam/greptimedb-enterprise#123",
            ),
            link(
                "pr",
                "https://github.com/acme/widget/pull/27",
                "acme/widget#27",
            ),
            link("pr", "https://github.com/acme/other/pull/5", "acme/other#5"),
            link(
                "stack",
                "https://github.com/greptimeteam/greptimedb-enterprise/stack/66",
                "greptimeteam/greptimedb-enterprise\u{29c9}66",
            ),
        ];
        let abbr = crate::config::RefAbbr::parse(
            &[(
                "EE".to_owned(),
                "https://github.com/GreptimeTeam/greptimedb-enterprise".to_owned(),
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        let chips = ref_chips(Some(temp.path()), refs.clone(), &abbr).await;
        assert_eq!(chips[0].short.as_deref(), Some("EE#123"));
        assert_eq!(
            chips[1].short.as_deref(),
            Some("#27"),
            "the session's own repository keeps its bare number"
        );
        assert_eq!(
            chips[2].short, None,
            "a repository with no abbreviation keeps the qualified label"
        );
        assert_eq!(
            chips[3].short.as_deref(),
            Some("EE\u{29c9}66"),
            "a stack wears its own marker, and the name replaces its prefix"
        );
        assert_eq!(
            chips[0].label, "greptimeteam/greptimedb-enterprise#123",
            "the full identity the popover and `unlink_ref` use is untouched"
        );
        assert_eq!(
            chips[0].url, "https://github.com/greptimeteam/greptimedb-enterprise/pull/123",
            "the stored identity is still the canonical URL"
        );

        // The sidebar row has no per-session `origin`, so it applies the
        // abbreviation by repository alone: the same links read `EE#123`,
        // `#27` (no name configured for `acme/widget`), `#5` (today's bare
        // number) and `EE⧉66`.
        let rows: Vec<String> = refs
            .iter()
            .map(|link| session_ref_short(link, &abbr))
            .collect();
        assert_eq!(rows, ["EE#123", "#27", "#5", "EE\u{29c9}66"]);
        // An abbreviated repository that IS the session's own keeps the bare
        // number on a chip (same-repo wins) while the sidebar, which cannot
        // resolve an origin, prints the name.
        let own_abbr = crate::config::RefAbbr::parse(
            &[("me".to_owned(), "acme/widget".to_owned())]
                .into_iter()
                .collect(),
        )
        .unwrap();
        let own = link(
            "pr",
            "https://github.com/acme/widget/pull/27",
            "acme/widget#27",
        );
        let own_chips = ref_chips(Some(temp.path()), vec![own.clone()], &own_abbr).await;
        assert_eq!(own_chips[0].short.as_deref(), Some("#27"));
        assert_eq!(session_ref_short(&own, &own_abbr), "me#27");
    }

    /// The chip label of the session's OWN repository survives a MIXED-CASE
    /// `origin`. Adding PR 27 by number resolves `git@github.com:Acme/Widget.git`
    /// (`Acme/Widget`, the case the remote was cloned with) and stores the
    /// canonical lowercase URL (`acme/widget/pull/27`), so the "same
    /// repository" test compares `Acme/Widget` with `acme/widget` and must
    /// still shorten — GitHub's `owner/repo` is case-insensitive. A genuinely
    /// different repository keeps its `owner/repo#27` prefix.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn ref_chips_shorten_a_mixed_case_origin() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["remote", "add", "origin", "git@github.com:Acme/Widget.git"],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(temp.path())
                .status()
                .unwrap();
            assert!(status.success());
        }
        let state = sqlite_app_state("sekrit", temp.path()).await;
        let store = SessionStore::connect_meta(state.factory.backend(), state.factory.root())
            .await
            .unwrap();
        // The number's kind is DETECTED; this fixture says pull request.
        let gh = tempfile::tempdir().unwrap();
        let script = gh.path().join("gh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'HTTP/2.0 200 OK\\r\\n\\r\\n%s' \
             '{\"number\":27,\"pull_request\":{\"url\":\"https://api.github.com/repos/acme/widget/pulls/27\"}}'\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _gh = crate::tools::link_ref::LookupProgramGuard::arm(&script.display().to_string());
        for arguments in [
            json!({"ref": "27"}),
            json!({"ref": "https://github.com/acme/other/pull/27"}),
        ] {
            crate::tools::link_ref::execute(
                "link_ref",
                &store,
                temp.path(),
                Some(temp.path()),
                "mixed",
                &arguments,
                &crate::config::RefAbbr::default(),
            )
            .await
            .expect("add");
        }
        let refs = store.list_refs(temp.path(), "mixed").await.unwrap();
        assert_eq!(
            refs.iter()
                .map(|link| link.label.as_str())
                .collect::<Vec<_>>(),
            ["acme/widget#27", "acme/other#27"],
            "the number form stored the mixed-case origin's repo canonically"
        );
        let chips = ref_chips(Some(temp.path()), refs, &crate::config::RefAbbr::default()).await;
        assert_eq!(
            chips[0].short.as_deref(),
            Some("#27"),
            "the session's own repository is shortened whatever the origin's case"
        );
        assert_eq!(chips[0].label, "acme/widget#27", "the full identity stays");
        assert_eq!(
            chips[1].short, None,
            "a genuinely different repository keeps the prefix"
        );
        assert_eq!(chips[1].label, "acme/other#27");
    }

    /// JSONL keeps no links at all, so there is nothing to ask GitHub about:
    /// the status endpoint reports the unsupported backend instead of
    /// pretending every link is `unknown`.
    #[tokio::test]
    async fn refs_status_on_jsonl_reports_unsupported() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let factory =
            crate::session_factory::SessionFactory::test_factory(temp.path().to_path_buf());
        let state = Arc::new(AppState {
            factory,
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/jsonl-refs/refs/status")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(view["supported"], false);
        assert_eq!(view["statuses"], serde_json::json!({}));
    }

    fn live_session(
        id: &str,
    ) -> (
        String,
        Arc<LiveSession>,
        tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
    ) {
        let (handle, _emitter, commands) = crate::runner::session_test_channel();
        (id.to_owned(), live_session_with_handle(handle), commands)
    }

    /// Same startup as [`live_session`], but with the steering receiver
    /// already dropped: every runtime switch must be refused, not enqueued.
    fn live_session_without_commands(id: &str) -> (String, Arc<LiveSession>) {
        let (handle, _emitter, commands) = crate::runner::session_test_channel();
        drop(commands);
        (id.to_owned(), live_session_with_handle(handle))
    }

    /// Take the next queued runtime model switch and return
    /// `(profile, wire_model_name, context_window)`; panics on any other
    /// command so a test cannot silently observe the wrong steering.
    fn take_switch_command(
        commands: &mut tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
    ) -> (String, String, Option<u64>) {
        match commands.try_recv().expect("switch command queued") {
            SessionCommand::SwitchModel {
                profile,
                model,
                context_window,
                ..
            } => (profile, model.name().to_owned(), context_window),
            _ => panic!("expected SessionCommand::SwitchModel"),
        }
    }

    /// A `LiveSession` sharing the given test handle (the caller keeps the
    /// emitter so it can push events into the broadcast channel).
    fn live_session_with_handle(handle: crate::runner::SessionHandle) -> Arc<LiveSession> {
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        let (_tools, background) =
            crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
        Arc::new(LiveSession {
            handle,
            task: crate::runner::SessionTask::from_join_handle(tokio::spawn(async {})),
            store: SessionStore::Jsonl,
            background,
            sessions: Sessions::default(),
            model_name: "test-model".into(),
            role_name: None,
            created_at: chrono::Utc::now(),
            local_permit: None,
        })
    }

    /// A `LiveSession` whose `BackgroundTasks` has a live completion sender.
    /// `builtins` alone yields a sender-less registry whose `start` rejects
    /// with "background task delivery is unavailable"; this helper wires an
    /// unbounded channel so tests can spawn real background tasks. The
    /// returned receiver keeps the channel open for the caller's scope
    /// (dropping every receiver would make `sender.is_closed()` true).
    fn live_session_with_background_sender(
        id: &str,
    ) -> (
        String,
        Arc<LiveSession>,
        tokio::sync::mpsc::UnboundedReceiver<crate::agent::AgentEvent>,
    ) {
        let (handle, _emitter, _commands) = crate::runner::session_test_channel();
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        let (_tools, mut background) =
            crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        background.set_event_sender(tx);
        (
            id.to_owned(),
            Arc::new(LiveSession {
                handle,
                task: crate::runner::SessionTask::from_join_handle(tokio::spawn(async {})),
                store: SessionStore::Jsonl,
                background,
                sessions: Sessions::default(),
                model_name: "test-model".into(),
                role_name: None,
                created_at: chrono::Utc::now(),
                local_permit: None,
            }),
            rx,
        )
    }

    /// An `AppState` for handler tests. `test_factory` skips config/model env
    /// resolution; the tested paths (auth middleware, registry-miss 404)
    /// never reach `factory.build()`. The meta store is the Jsonl backend;
    /// listing scans `<root>/.e-agent/sessions` (empty for a fresh temp dir).
    fn test_app_state(token: &str) -> Arc<AppState> {
        Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(std::env::temp_dir()),
            registry: Arc::new(SessionRegistry::default()),
            token: token.to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        })
    }

    /// Tests that point the global image store at a temp `XDG_STATE_HOME`
    /// must serialize: the variable is process-wide.
    static IMAGE_STORE_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct ImageStoreEnvGuard {
        _dir: tempfile::TempDir,
    }

    impl Drop for ImageStoreEnvGuard {
        fn drop(&mut self) {
            unsafe { std::env::remove_var("XDG_STATE_HOME") };
        }
    }

    fn set_image_store_env() -> ImageStoreEnvGuard {
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("XDG_STATE_HOME", dir.path()) };
        ImageStoreEnvGuard { _dir: dir }
    }

    /// A valid tiny PNG generated from known RGBA pixels.
    fn test_png(width: u32, height: u32) -> Vec<u8> {
        use image::ImageEncoder as _;
        let pixels = vec![0x80u8; width as usize * height as usize * 4];
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&pixels, width, height, image::ExtendedColorType::Rgba8)
            .unwrap();
        png
    }

    async fn post_prompt(
        app: &Router,
        session: &str,
        body: serde_json::Value,
    ) -> (StatusCode, String) {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{session}/prompt"))
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    #[cfg(feature = "sqlite")]
    async fn usage_dashboard_public_sqlite_scope_filters_and_rollups() {
        use tower::util::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("usage.db");
        let factory = crate::session_factory::SessionFactory::test_factory_with_backend(
            temp.path().to_path_buf(),
            crate::config::SessionBackend::Sqlite {
                path: Some(db.display().to_string()),
            },
        );
        let root = factory.root().to_path_buf();
        let store = SessionStore::connect_meta(factory.backend(), &root)
            .await
            .unwrap();
        let root_id = "dashboard-root";
        let child_id = "dashboard-child";
        let unrelated_id = "dashboard-unrelated";
        let historical_id = "dashboard-no-meta";
        let grandchild_id = "dashboard-grandchild";
        store
            .create_meta(
                &root,
                root_id,
                Some("m1"),
                Some("main"),
                None,
                None,
                Some("Root"),
            )
            .await
            .unwrap();
        store
            .create_meta(
                &root,
                child_id,
                Some("m2"),
                Some("sub"),
                Some(root_id),
                Some(1),
                None,
            )
            .await
            .unwrap();
        store
            .create_meta(
                &root,
                unrelated_id,
                Some("m3"),
                Some("other"),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        store
            .create_meta(
                &root,
                grandchild_id,
                Some("m5"),
                Some("grandchild"),
                Some(child_id),
                Some(2),
                None,
            )
            .await
            .unwrap();
        let plain = crate::agent::Usage {
            input_tokens: 10,
            output_tokens: 2,
            ..Default::default()
        };
        let zero = crate::agent::Usage {
            input_tokens: 3,
            output_tokens: 4,
            cache_hit_tokens: Some(0),
            cache_miss_tokens: Some(0),
            reasoning_tokens: Some(0),
            ..Default::default()
        };
        let unrelated = crate::agent::Usage {
            input_tokens: 100,
            output_tokens: 100,
            ..Default::default()
        };
        let historical = crate::agent::Usage {
            input_tokens: 7,
            output_tokens: 8,
            ..Default::default()
        };
        let grandchild = crate::agent::Usage {
            input_tokens: 999,
            output_tokens: 999,
            ..Default::default()
        };
        store
            .append_usage(&root, root_id, "m1", "regular", None, &plain)
            .await
            .unwrap();
        store
            .append_usage(&root, child_id, "m2", "compact", None, &zero)
            .await
            .unwrap();
        store
            .append_usage(&root, child_id, "m1", "regular", None, &plain)
            .await
            .unwrap();
        store
            .append_usage(&root, unrelated_id, "m3", "regular", None, &unrelated)
            .await
            .unwrap();
        store
            .append_usage(&root, historical_id, "m4", "regular", None, &historical)
            .await
            .unwrap();
        store
            .append_usage(&root, grandchild_id, "m5", "regular", None, &grandchild)
            .await
            .unwrap();
        let state = Arc::new(AppState {
            factory,
            registry: Arc::new(SessionRegistry::default()),
            token: "secret".into(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        let from = (chrono::Utc::now() - chrono::Duration::days(1))
            .to_rfc3339()
            .replace("+00:00", "Z");
        let to = (chrono::Utc::now() + chrono::Duration::days(1))
            .to_rfc3339()
            .replace("+00:00", "Z");
        let uri = format!(
            "/api/usage/dashboard?from={from}&to={to}&root_session_id=dashboard-root&top_n=1"
        );
        for authorization in [None, Some("Bearer invalid")] {
            let mut request = Request::builder().uri(&uri);
            if let Some(value) = authorization {
                request = request.header(header::AUTHORIZATION, value);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-store"
            );
            let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["scope"], "root_direct_children");
            assert_eq!(json["totals"]["call_count"], 3);
            assert_eq!(json["totals"]["input_tokens"], 23);
            assert_eq!(json["totals"]["output_tokens"], 8);
            assert_eq!(json["totals"]["total_tokens"], 31);
            assert_eq!(json["totals"]["cache_hit_tokens"], 0);
            assert_eq!(json["totals"]["cache_hit_reported_calls"], 1);
            assert_eq!(json["totals"]["reasoning_tokens"], 0);
            assert_eq!(json["by_model"].as_array().unwrap().len(), 2);
            assert!(
                !json["by_model"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["model"] == "m5")
            );
            assert!(
                !json["top_sessions"]["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["session_id"] == grandchild_id)
            );
            assert_eq!(json["by_role"].as_array().unwrap().len(), 2);
            assert_eq!(json["by_kind"].as_array().unwrap().len(), 2);
            assert_eq!(json["top_sessions"]["limit"], 1);
            assert_eq!(json["top_sessions"]["has_more"], true);
            let top_rows = json["top_sessions"]["rows"].as_array().unwrap();
            assert_eq!(top_rows.len(), 1);
            let child = &top_rows[0];
            assert_eq!(child["session_id"], child_id);
            assert_eq!(child["call_count"], 2);
            assert_eq!(child["input_tokens"], 13);
            assert_eq!(child["output_tokens"], 6);
            assert_eq!(child["total_tokens"], 19);
            assert_eq!(child["models"], serde_json::json!(["m1", "m2"]));
            assert_eq!(child["kinds"], serde_json::json!(["compact", "regular"]));
        }
        let protected = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(protected.status(), StatusCode::UNAUTHORIZED);
        for method in [Method::HEAD, Method::POST, Method::PUT, Method::DELETE] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/api/usage/dashboard")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        }
        let role = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("{uri}&role=sub"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let role_body = axum::body::to_bytes(role.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let role_json: serde_json::Value = serde_json::from_slice(&role_body).unwrap();
        assert_eq!(role_json["totals"]["total_tokens"], 19);
        assert_eq!(
            role_json["top_sessions"]["rows"].as_array().unwrap().len(),
            1
        );

        let workspace_uri = format!("/api/usage/dashboard?from={from}&to={to}&top_n=100");
        let workspace_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&workspace_uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(workspace_response.status(), StatusCode::OK);
        let workspace_body = axum::body::to_bytes(workspace_response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let workspace_json: serde_json::Value = serde_json::from_slice(&workspace_body).unwrap();
        assert_eq!(workspace_json["scope"], "workspace");
        assert_eq!(workspace_json["totals"]["call_count"], 6);
        assert_eq!(workspace_json["totals"]["input_tokens"], 1129);
        assert_eq!(workspace_json["totals"]["output_tokens"], 1115);
        assert_eq!(workspace_json["totals"]["total_tokens"], 2244);
        assert_eq!(workspace_json["by_role"].as_array().unwrap().len(), 5);
        for metric in [
            "call_count",
            "input_tokens",
            "output_tokens",
            "total_tokens",
        ] {
            let by_role_sum: u64 = workspace_json["by_role"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row[metric].as_u64().unwrap())
                .sum();
            assert_eq!(
                by_role_sum,
                workspace_json["totals"][metric].as_u64().unwrap(),
                "{metric}"
            );
        }
        let unknown = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("{workspace_uri}&role=unknown"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let unknown_body = axum::body::to_bytes(unknown.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let unknown_json: serde_json::Value = serde_json::from_slice(&unknown_body).unwrap();
        assert_eq!(unknown_json["totals"]["total_tokens"], 15);
        assert_eq!(workspace_json["top_sessions"]["limit"], 100);
        assert_eq!(workspace_json["top_sessions"]["has_more"], false);
        let workspace_rows = workspace_json["top_sessions"]["rows"].as_array().unwrap();
        assert!(
            workspace_rows
                .iter()
                .any(|row| row["session_id"] == grandchild_id)
        );
        assert!(
            workspace_json["by_model"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["model"] == "m5")
        );
        let child_rows: Vec<_> = workspace_rows
            .iter()
            .filter(|row| row["session_id"] == child_id)
            .collect();
        assert_eq!(child_rows.len(), 1);
        assert_eq!(child_rows[0]["call_count"], 2);
        assert_eq!(child_rows[0]["input_tokens"], 13);
        assert_eq!(child_rows[0]["output_tokens"], 6);
        assert_eq!(child_rows[0]["total_tokens"], 19);
        assert_eq!(child_rows[0]["models"], serde_json::json!(["m1", "m2"]));
        assert_eq!(
            child_rows[0]["kinds"],
            serde_json::json!(["compact", "regular"])
        );
        let historical_rows: Vec<_> = workspace_rows
            .iter()
            .filter(|row| row["session_id"] == historical_id)
            .collect();
        assert_eq!(historical_rows.len(), 1);
        assert_eq!(historical_rows[0]["role"], "unknown");
        assert_eq!(historical_rows[0]["models"], serde_json::json!(["m4"]));
        assert_eq!(historical_rows[0]["kinds"], serde_json::json!(["regular"]));
        assert_eq!(historical_rows[0]["total_tokens"], 15);
        let limited_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(workspace_uri.replace("top_n=100", "top_n=1"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let limited_body = axum::body::to_bytes(limited_response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let limited_json: serde_json::Value = serde_json::from_slice(&limited_body).unwrap();
        assert_eq!(limited_json["totals"], workspace_json["totals"]);
        assert_eq!(limited_json["by_model"], workspace_json["by_model"]);
        assert_eq!(limited_json["by_role"], workspace_json["by_role"]);
        assert_eq!(limited_json["by_kind"], workspace_json["by_kind"]);
        assert_eq!(limited_json["top_sessions"]["has_more"], true);
        assert_eq!(
            limited_json["top_sessions"]["rows"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let top_level: std::collections::BTreeSet<_> = workspace_json
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            top_level,
            [
                "by_kind",
                "by_model",
                "by_role",
                "generated_at",
                "scope",
                "top_sessions",
                "window",
                "totals",
                "trend"
            ]
            .into_iter()
            .map(String::from)
            .collect()
        );
        let top_row: std::collections::BTreeSet<_> = workspace_rows[0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            top_row,
            [
                "call_count",
                "cache_hit_reported_calls",
                "cache_hit_tokens",
                "cache_miss_reported_calls",
                "cache_miss_tokens",
                "input_tokens",
                "kinds",
                "models",
                "output_tokens",
                "reasoning_reported_calls",
                "reasoning_tokens",
                "role",
                "session_id",
                "title",
                "total_tokens"
            ]
            .into_iter()
            .map(String::from)
            .collect()
        );
        fn assert_public_keys(value: &serde_json::Value) {
            const FORBIDDEN: &[&str] = &[
                "backend",
                "session_ids",
                "writer",
                "entry_count",
                "parent_task_id",
                "root_session_id",
                "config",
                "sql",
                "transcript",
                "prompt",
                "content",
                "reasoning",
            ];
            match value {
                serde_json::Value::Object(object) => {
                    for key in object.keys() {
                        assert!(
                            !FORBIDDEN.contains(&key.as_str()),
                            "forbidden public key: {key}"
                        );
                    }
                    for value in object.values() {
                        assert_public_keys(value);
                    }
                }
                serde_json::Value::Array(values) => {
                    for value in values {
                        assert_public_keys(value);
                    }
                }
                _ => {}
            }
        }
        assert_public_keys(&workspace_json);
        let serialized = serde_json::to_string(&workspace_json).unwrap();
        for forbidden in [
            "backend",
            "session_ids",
            "writer",
            "entry_count",
            "parent_task_id",
            "root_session_id",
            "config",
            "sql",
            "transcript",
            "prompt",
            "content",
            "reasoning",
        ] {
            assert!(
                !serialized.contains(&format!("\"{forbidden}\":")),
                "forbidden serialized key: {forbidden}"
            );
        }
    }

    #[tokio::test]
    async fn usage_dashboard_validation_and_jsonl_error_contract() {
        use tower::util::ServiceExt;
        let app = router(test_app_state("secret"));
        for query in [
            "?from=2024-01-01T00:00:00Z",
            "?to=2024-01-02T00:00:00Z",
            "?from=bad&to=2024-01-02T00:00:00Z",
            "?from=2024-01-02T00:00:00Z&to=2024-01-01T00:00:00Z",
            "?from=2024-01-01T00:00:00Z&to=2025-01-02T00:00:00Z",
            "?bucket=week",
            "?top_n=0",
            "?top_n=101",
            "?unexpected=x",
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/usage/dashboard{query}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "query {query}");
        }
        for query in ["", "?bucket=hour", "?bucket=day&top_n=100"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/usage/dashboard{query}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["backend"], "jsonl");
            assert!(json["error"].is_string());
        }
    }

    /// Serialize one SSE `Event` to its wire text (via a one-event `Sse`
    /// stream) so tests can assert the actual frame shape the frontend
    /// parses (`event: NAME` + `data: ...`).
    async fn event_to_text(event: Event) -> String {
        let sse = Sse::new(futures_util::stream::once(async move {
            Ok::<Event, Error>(event)
        }));
        let body = sse.into_response().into_body();
        let bytes = axum::body::to_bytes(body, 16 * 1024 * 1024)
            .await
            .expect("event frame fits");
        String::from_utf8(bytes.to_vec()).expect("event frame is utf-8")
    }

    #[tokio::test]
    async fn registry_insert_get_list_remove() {
        let registry = SessionRegistry::default();
        assert!(registry.list().is_empty());
        let (id, session, _commands) = live_session("web-abc");
        registry.insert(id.clone(), session.clone());
        assert_eq!(registry.get(&id).unwrap().model_name(), "test-model");
        assert_eq!(registry.list().len(), 1);
        assert!(registry.list()[0].0 == id);
        let removed = registry.remove(&id);
        assert!(removed.is_some());
        assert!(registry.get(&id).is_none());
        assert!(registry.list().is_empty());
    }

    #[test]
    fn sse_dto_helpers_build_frames() {
        // Frame construction must succeed; the wire JSON shapes are covered
        // by `status_json_is_object_with_camel_case_status`,
        // `event_name_is_camel_case_variant` and
        // `event_payload_is_flat_for_frontend` (axum 0.8's `Event` exposes
        // no getters to assert the buffer on).
        assert!(snapshot_event(&[AgentEvent::Notice("hi".into())]).is_ok());
        assert!(resync_event(&[AgentEvent::Display("hi".into())]).is_ok());
        assert!(live_event(&AgentEvent::Display("x".into())).is_ok());
        assert!(
            live_event(&AgentEvent::ToolCall {
                name: "bash".into(),
                arguments: "ls".into(),
                call_id: None,
            })
            .is_ok()
        );
        assert!(status_event(&SessionStatus::Busy, &[]).is_ok());
    }

    /// Frontend contract: `GET /api/sessions` items carry `status` as a
    /// CamelCase string plus `entry_count`, `busy`, `active` and
    /// `parent_session_id` (index.html reads `s.id`, `s.status`, `s.model`,
    /// `s.created_at`, `s.entry_count`, `s.busy`, `s.active`,
    /// `s.parent_session_id`).
    #[tokio::test]
    async fn session_meta_has_frontend_fields() {
        let (id, session, _commands) = live_session("web-abc");
        let meta = session_meta(&id, &session, &std::env::temp_dir()).await;
        let value = serde_json::to_value(&meta).unwrap();
        for key in [
            "id",
            "model",
            "model_kind",
            "role",
            "created_at",
            "last_active_at",
            "status",
            "entry_count",
            "busy",
            "active",
            "parent_session_id",
            "title",
            "pinned",
            "archived",
            "label",
        ] {
            assert!(value.get(key).is_some(), "missing field {key}");
        }
        assert_eq!(value["status"], "Idle");
        assert_eq!(value["busy"], false);
        assert_eq!(value["active"], true, "registry sessions are active");
        assert_eq!(value["entry_count"], 0);
    }

    /// The list merge: registry sessions stay active (and win over an
    /// overlapping history row), historical metadata-table sessions come in
    /// inactive and resumable ("Idle").
    #[test]
    fn merge_session_metas_marks_registry_active_and_keeps_history() {
        use crate::session_store::SessionMeta as HistoryMeta;
        let dt = |secs: i64| chrono::DateTime::from_timestamp(secs, 0).unwrap();
        let naive = |secs: i64| {
            chrono::DateTime::from_timestamp(secs, 0)
                .unwrap()
                .naive_utc()
        };
        let wire = |id: &str, created: i64| SessionMeta {
            id: id.to_owned(),
            model: "web-model".into(),
            model_kind: ModelKind::Profile,
            role: None,
            created_at: dt(created),
            last_active_at: dt(created),
            status: "Idle".into(),
            entry_count: 1,
            busy: false,
            active: false,
            parent_session_id: None,
            title: None,
            pinned: None,
            archived: None,
            label: None,
            refs: Vec::new(),
            pending_question: false,
        };
        let history = |id: &str, created: i64, count: i64, title: Option<&str>| HistoryMeta {
            session_id: id.to_owned(),
            created_at: naive(created),
            last_active_at: naive(created + 10),
            model: None,
            role: None,
            entry_count: count,
            parent_session_id: None,
            parent_task_id: None,
            title: title.map(str::to_owned),
            pinned: None,
            archived: None,
            acp_session_id: None,
            writer: None,
            label: None,
        };
        // One registry session plus two historical sessions, one of which
        // overlaps a registry id (the registry entry wins; the renamed
        // history row backfills the live entry's title — the registry DTO
        // has none).
        let merged = merge_session_metas(
            vec![wire("web-1", 200)],
            vec![
                history("tui-1", 50, 7, None),
                history("web-1", 100, 3, Some("renamed")),
            ],
        );
        assert_eq!(merged.len(), 2);
        let web1 = merged.iter().find(|m| m.id == "web-1").unwrap();
        assert!(web1.active, "registry session stays active");
        assert_eq!(web1.entry_count, 1, "registry data wins over history");
        assert_eq!(web1.created_at, dt(200));
        assert_eq!(
            web1.title.as_deref(),
            Some("renamed"),
            "live session title backfilled from the metadata table"
        );
        assert_eq!(
            web1.pinned, None,
            "unpinned history leaves the live entry unpinned"
        );
        let tui1 = merged.iter().find(|m| m.id == "tui-1").unwrap();
        assert!(!tui1.active, "historical session is inactive");
        assert_eq!(tui1.entry_count, 7);
        assert_eq!(tui1.status, "Idle", "historical sessions are resumable");
        assert_eq!(tui1.model, "", "history without model renders empty");
        assert_eq!(tui1.title, None, "history without title renders unnamed");
        // Newest activity first: the merged list is sorted by last_active_at
        // descending (registry web-1 has last_active=200, history tui-1 has
        // last_active=60), not by created_at.
        let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["web-1", "tui-1"],
            "most recently active sorts first"
        );

        // Pinned sorting: a pinned session (even an older one) moves to the
        // front of the list; the pin backfills a live entry too.
        let mut pinned_history = history("tui-1", 50, 7, None);
        pinned_history.pinned = Some(true);
        let merged = merge_session_metas(vec![wire("web-1", 200)], vec![pinned_history]);
        let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["tui-1", "web-1"],
            "pinned sessions sort first, newest activity second"
        );
        let tui1 = merged.iter().find(|m| m.id == "tui-1").unwrap();
        assert_eq!(tui1.pinned, Some(true), "historical pin passes through");

        // Archived sorting: an archived session (even a recent one) moves
        // to the back of the list; pinned still wins over both, and the
        // archive flag backfills a live entry too.
        let mut archived_web = history("web-1", 200, 3, None);
        archived_web.archived = Some(true);
        let mut archived_pinned = history("tui-1", 50, 7, None);
        archived_pinned.pinned = Some(true);
        archived_pinned.archived = Some(true);
        let merged = merge_session_metas(
            vec![wire("web-1", 200)],
            vec![archived_pinned, archived_web],
        );
        let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["tui-1", "web-1"],
            "pinned first (even when archived), archived sorts last"
        );
        let web1 = merged.iter().find(|m| m.id == "web-1").unwrap();
        assert_eq!(
            web1.archived,
            Some(true),
            "historical archive passes through to the live entry"
        );
    }

    /// Archive sort DIRECTION: unarchived sessions sort BEFORE archived
    /// ones, even when the archived session is more recently active — the
    /// comparator ascends on `archived` (unlike `pinned`, which descends),
    /// so archived sessions sink to the bottom of the default list.
    #[test]
    fn merge_session_metas_archived_sorts_after_unarchived() {
        use crate::session_store::SessionMeta as HistoryMeta;
        let dt = |secs: i64| chrono::DateTime::from_timestamp(secs, 0).unwrap();
        let naive = |secs: i64| {
            chrono::DateTime::from_timestamp(secs, 0)
                .unwrap()
                .naive_utc()
        };
        let wire = |id: &str, created: i64| SessionMeta {
            id: id.to_owned(),
            model: "web-model".into(),
            model_kind: ModelKind::Profile,
            role: None,
            created_at: dt(created),
            last_active_at: dt(created),
            status: "Idle".into(),
            entry_count: 1,
            busy: false,
            active: false,
            parent_session_id: None,
            title: None,
            pinned: None,
            archived: None,
            label: None,
            pending_question: false,
            refs: Vec::new(),
        };
        let history = |id: &str, created: i64, count: i64, archived: Option<bool>| HistoryMeta {
            session_id: id.to_owned(),
            created_at: naive(created),
            last_active_at: naive(created + 10),
            model: None,
            role: None,
            entry_count: count,
            parent_session_id: None,
            parent_task_id: None,
            title: None,
            pinned: None,
            archived,
            acp_session_id: None,
            writer: None,
            label: None,
        };
        // The archived session is MORE recently active (last_active 510 vs
        // 110); it must still sort AFTER the unarchived one — recency only
        // breaks ties within the same archived bucket.
        let archived_recent = history("arch-1", 500, 3, Some(true));
        let unarchived_old = history("plain", 100, 1, None);
        let merged = merge_session_metas(vec![], vec![archived_recent, unarchived_old]);
        let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["plain", "arch-1"],
            "unarchived sorts before archived regardless of recency"
        );
        assert_eq!(merged[0].archived, None);
        assert_eq!(merged[1].archived, Some(true));
        // Same recency, different flags: still unarchived first.
        let merged = merge_session_metas(
            vec![],
            vec![
                history("arch-2", 300, 1, Some(true)),
                history("plain-2", 300, 1, None),
            ],
        );
        let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["plain-2", "arch-2"]);
        // Both archived: recency breaks the tie (newest first).
        let merged = merge_session_metas(
            vec![],
            vec![
                history("arch-old", 100, 1, Some(true)),
                history("arch-new", 500, 1, Some(true)),
            ],
        );
        let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["arch-new", "arch-old"],
            "recency sorts within archived"
        );
        // A live registry session is never archived by default; it must
        // beat the archived history session too.
        let merged = merge_session_metas(
            vec![wire("live-1", 900)],
            vec![history("arch-live", 800, 3, Some(true))],
        );
        let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["live-1", "arch-live"]);
    }

    /// The label rule for subagent list entries: `apply_subagent_label` is
    /// display-only — it never touches `active`. Liveness comes from the
    /// main registry or a live parent's `Sessions` registry (real
    /// handles), never from a surviving `running_tasks` label row alone
    /// (the label is task metadata with an async write/cleanup window, not
    /// runtime liveness).
    #[test]
    fn subagent_label_is_display_only() {
        let dt = |secs: i64| chrono::DateTime::from_timestamp(secs, 0).unwrap();
        let meta = |active: bool| SessionMeta {
            id: "sub-1".into(),
            model: "m".into(),
            model_kind: ModelKind::Profile,
            role: None,
            created_at: dt(0),
            last_active_at: dt(0),
            status: "Idle".into(),
            entry_count: 1,
            busy: false,
            active,
            parent_session_id: Some("web-1".into()),
            title: None,
            pinned: None,
            archived: None,
            pending_question: false,
            label: None,
            refs: Vec::new(),
        };
        let mut live = meta(false);
        apply_subagent_label(&mut live, Some("delegate task".into()));
        assert!(
            !live.active,
            "a surviving label alone never marks a subagent live"
        );
        assert_eq!(live.label.as_deref(), Some("delegate task"));
        let mut done = meta(true);
        apply_subagent_label(&mut done, None);
        assert!(
            done.active,
            "the label lookup must not clear a real liveness flag either"
        );
        assert_eq!(done.label, None);
    }

    /// `list_sessions` subagent liveness matrix (oracle#95): `active` and
    /// `busy`/`status` come only from real handles — the main registry or
    /// a live parent's `Sessions` registry — never from the task-panel
    /// label. Eight combinations:
    ///   1. Child Busy                    → active=true, status=Busy, busy=true
    ///   2. Child Compacting              → active=true, status=Compacting, busy=true
    ///   3. Child Idle + label            → active=true, busy=false, label=Some
    ///   4. Child Finished, cleanup not done → active=true, busy=false
    ///   5. stale label, no child handle  → active=false, busy=false, label=Some
    ///   6. label lookup fails/misses but child Busy → active=true, busy=true
    ///   7. parent-linked in main registry Busy, no child-map entry → busy not
    ///      overwritten to false
    ///   8. two handles for one id, one Busy one Idle → Busy wins
    ///
    /// The Jsonl backend's `label_for_subagent` never returns `Err` (a
    /// missing record is `Ok(None)`), so combination 6 stands in for the
    /// lookup-failure path: both leave the labels map without the id, and
    /// the handle-based backfill must proceed regardless.
    #[tokio::test]
    async fn list_sessions_subagent_liveness_matrix() {
        use crate::runner::SessionStatus as Status;
        use crate::session_store::SessionMeta as HistoryMeta;
        use std::collections::HashMap;
        use std::io::Write;

        let root = std::env::temp_dir().join(format!(
            "e-agent-server-subagent-liveness-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let sessions_dir = root.join(".e-agent/sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        let naive = |secs: i64| {
            chrono::DateTime::from_timestamp(secs, 0)
                .unwrap()
                .naive_utc()
        };
        // Historical sidecar: every subagent under test appears in the
        // metadata table (parent-linked, Idle/inactive like any history
        // row) so the merge produces a subagent list entry for it.
        let sidecar = |id: &str, parent: &str| HistoryMeta {
            session_id: id.to_owned(),
            created_at: naive(1_700_000_000),
            last_active_at: naive(1_700_000_000),
            model: None,
            role: None,
            entry_count: 1,
            parent_session_id: Some(parent.to_owned()),
            parent_task_id: None,
            title: None,
            pinned: None,
            archived: None,
            acp_session_id: None,
            writer: None,
            label: None,
        };
        for id in [
            "sub-busy",
            "sub-compact",
            "sub-idle",
            "sub-finished",
            "sub-stale",
            "sub-nolabel",
            "sub-multi",
        ] {
            let mut line = serde_json::to_vec(&sidecar(id, "web-parent")).unwrap();
            line.push(b'\n');
            std::fs::write(sessions_dir.join(format!("{id}.meta.jsonl")), line).unwrap();
        }
        // Combination 7: the parent-linked MAIN-registry session also has a
        // sidecar so the merge backfills its parent link.
        let mut parent_line =
            serde_json::to_vec(&sidecar("web-parent", "web-grandparent")).unwrap();
        parent_line.push(b'\n');
        std::fs::write(sessions_dir.join("web-parent.meta.jsonl"), parent_line).unwrap();
        // Combination 7b: a second parent-linked main-registry session, same
        // parent link, but with NO child-map entry at all — it keeps the
        // original "no handle must not reset busy" coverage.
        let mut nohandle_line =
            serde_json::to_vec(&sidecar("web-parent-nohandle", "web-grandparent")).unwrap();
        nohandle_line.push(b'\n');
        std::fs::write(
            sessions_dir.join("web-parent-nohandle.meta.jsonl"),
            nohandle_line,
        )
        .unwrap();

        // Label records (running_tasks stand-ins): sub-busy, sub-idle and
        // sub-stale carry one; sub-nolabel deliberately has none.
        let label_record = |id: &str, label: &str| serde_json::json!({ "id": 1, "label": label, "session_id": id });
        for (id, label) in [
            ("sub-busy", "任务-忙"),
            ("sub-idle", "任务-闲"),
            ("sub-stale", "任务-过期"),
        ] {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(sessions_dir.join("web-parent.background.jsonl"))
                .unwrap();
            writeln!(file, "{}", label_record(id, label)).unwrap();
        }

        // The parent in the main registry; its `Sessions` registry holds
        // the live subagent handles with test-controlled statuses. The
        // parent itself is Busy (combination 7 needs a real Busy status
        // from `session_meta` that must not be overwritten).
        let (parent_handle, parent_emitter, _parent_commands) =
            crate::runner::session_test_channel();
        parent_emitter.set_status(Status::Busy);
        let parent = live_session_with_handle(parent_handle);
        let parent_id = "web-parent".to_owned();
        let entry = |sid: &str, status: Status| {
            let (handle, emitter, _commands) = crate::runner::session_test_channel();
            emitter.set_status(status);
            (
                crate::delegate::SessionEntry {
                    handle,
                    model: "sub-model".into(),
                    role: None,
                    cwd: "/tmp".into(),
                    session_id: sid.to_owned(),
                    context_window: None,
                    store: SessionStore::Jsonl,
                    local_permit: None,
                },
                emitter,
            )
        };
        let mut task_id = 1u64;
        let mut insert = |sid: &str, status: Status| {
            let (entry, _emitter) = entry(sid, status);
            parent.sessions.insert(task_id, Arc::new(entry));
            task_id += 1;
        };
        insert("sub-busy", Status::Busy);
        insert("sub-compact", Status::Compacting);
        insert("sub-idle", Status::Idle);
        insert(
            "sub-finished",
            Status::Finished(crate::runner::SessionResult::Completed(None)),
        );
        insert("sub-nolabel", Status::Busy);
        // Combination 7: same-ID child handle for the main-registry parent,
        // conflicting Idle status — the main registry's Busy must win.
        insert("web-parent", Status::Idle);
        // Combination 8: two handles for the same id — Busy must win.
        insert("sub-multi", Status::Busy);
        insert("sub-multi", Status::Idle);

        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(root.clone()),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".into(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        state.registry.insert(parent_id, parent);
        // Combination 7b: a second parent-linked main-registry session with
        // no child-map entry; Busy from `session_meta` must stay.
        let (nohandle_handle, nohandle_emitter, _nohandle_commands) =
            crate::runner::session_test_channel();
        nohandle_emitter.set_status(Status::Busy);
        let nohandle = live_session_with_handle(nohandle_handle);
        state
            .registry
            .insert("web-parent-nohandle".to_owned(), nohandle);

        let listed = list_sessions(
            State(state.clone()),
            Query(ListSessionsQuery {
                exclude: None,
                mode: None,
            }),
        )
        .await;
        let listed: Vec<SessionMeta> = serde_json::from_slice(
            &axum::body::to_bytes(listed.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let by_id: HashMap<&str, &SessionMeta> =
            listed.iter().map(|m| (m.id.as_str(), m)).collect();

        // 1) Child Busy.
        let m = by_id["sub-busy"];
        assert_eq!((m.active, m.status.as_str(), m.busy), (true, "Busy", true));
        assert_eq!(m.label.as_deref(), Some("任务-忙"));
        // 2) Child Compacting.
        let m = by_id["sub-compact"];
        assert_eq!(
            (m.active, m.status.as_str(), m.busy),
            (true, "Compacting", true)
        );
        // 3) Child Idle + label → live, not busy.
        let m = by_id["sub-idle"];
        assert_eq!((m.active, m.status.as_str(), m.busy), (true, "Idle", false));
        assert_eq!(m.label.as_deref(), Some("任务-闲"));
        // 4) Child Finished, cleanup not yet run → live, not busy.
        let m = by_id["sub-finished"];
        assert_eq!(
            (m.active, m.status.as_str(), m.busy),
            (true, "Finished", false)
        );
        // 5) Stale label, no child handle → stays inactive, busy=false.
        let m = by_id["sub-stale"];
        assert_eq!(
            (m.active, m.status.as_str(), m.busy),
            (false, "Idle", false)
        );
        assert_eq!(m.label.as_deref(), Some("任务-过期"));
        // 6) No label (stands in for a failed lookup) + child Busy → the
        //    handle-based backfill still applies.
        let m = by_id["sub-nolabel"];
        assert_eq!((m.active, m.status.as_str(), m.busy), (true, "Busy", true));
        assert_eq!(m.label, None);
        // 7) Parent-linked session IN the main registry, Busy from
        //    `session_meta`, plus a same-ID child handle at Idle → the
        //    main registry wins: the child handle must not overwrite it.
        let m = by_id["web-parent"];
        assert_eq!(m.parent_session_id.as_deref(), Some("web-grandparent"));
        assert_eq!((m.active, m.status.as_str(), m.busy), (true, "Busy", true));
        // 7b) Same, but NO child-map entry at all → busy likewise not
        //     overwritten (the original no-handle coverage).
        let m = by_id["web-parent-nohandle"];
        assert_eq!(m.parent_session_id.as_deref(), Some("web-grandparent"));
        assert_eq!((m.active, m.status.as_str(), m.busy), (true, "Busy", true));
        // 8) Two handles for one id: Busy beats the Idle sibling.
        let m = by_id["sub-multi"];
        assert_eq!((m.active, m.status.as_str(), m.busy), (true, "Busy", true));

        // 9) `?exclude=archived_children` ran AFTER the handle backfill: every
        //    live child survives, only the stale/no-handle child is dropped.
        let filtered = list_sessions(
            State(state.clone()),
            Query(ListSessionsQuery {
                exclude: Some(EXCLUDE_ARCHIVED_CHILDREN.to_owned()),
                mode: None,
            }),
        )
        .await;
        let filtered: Vec<SessionMeta> = serde_json::from_slice(
            &axum::body::to_bytes(filtered.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let kept: HashSet<&str> = filtered.iter().map(|m| m.id.as_str()).collect();
        assert!(
            !kept.contains("sub-stale"),
            "inactive child without a live handle is excluded"
        );
        for id in [
            "sub-busy",
            "sub-compact",
            "sub-idle",
            "sub-finished",
            "sub-nolabel",
            "sub-multi",
        ] {
            assert!(kept.contains(id), "live child {id} survives the filter");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The `?exclude=archived_children` predicate (sidebar default set):
    /// archived unpinned sessions and inactive subagent children leave the
    /// list; pinned archived rows and live children stay, and historical
    /// main sessions (resumable, but `active: false`) stay too.
    #[test]
    fn sidebar_excluded_keeps_pinned_archived_and_live_entries() {
        let meta = |archived: Option<bool>,
                    pinned: Option<bool>,
                    parent: Option<&str>,
                    active: bool| SessionMeta {
            id: "test-session".to_owned(),
            model: "test-model".to_owned(),
            model_kind: ModelKind::Profile,
            role: None,
            created_at: chrono::Utc::now(),
            last_active_at: chrono::Utc::now(),
            status: "Idle".to_owned(),
            entry_count: 0,
            busy: false,
            active,
            parent_session_id: parent.map(str::to_owned),
            title: None,
            pinned,
            pending_question: false,
            archived,
            label: None,
            refs: Vec::new(),
        };
        // Archived unpinned (main or child) → excluded.
        assert!(sidebar_excluded(&meta(Some(true), None, None, true)));
        assert!(sidebar_excluded(&meta(
            Some(true),
            Some(false),
            Some("parent"),
            true
        )));
        // Pinned archived → kept (the sidebar renders it in its 归档 group).
        assert!(!sidebar_excluded(&meta(Some(true), Some(true), None, true)));
        // Inactive child → excluded; live child → kept.
        assert!(sidebar_excluded(&meta(None, None, Some("parent"), false)));
        assert!(!sidebar_excluded(&meta(None, None, Some("parent"), true)));
        // Historical main sessions are resumable roots: never excluded.
        assert!(!sidebar_excluded(&meta(Some(false), None, None, false)));
        assert!(!sidebar_excluded(&meta(None, Some(false), None, false)));
    }

    /// `GET /api/sessions?exclude=archived_children` end to end over the
    /// router (JSONL backend): the parameter is read from the query string,
    /// drops archived unpinned sessions + inactive children, and no
    /// parameter / an unknown value keep the full pre-filter list.
    #[tokio::test]
    async fn list_sessions_route_excludes_archived_children() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        async fn get(app: &axum::Router, uri: &str) -> (StatusCode, Vec<u8>) {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec();
            (status, body)
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let store = SessionStore::Jsonl;
        for (id, parent) in [
            ("keep-main", None),
            ("arch-main", None),
            ("pin-arch", None),
            ("idle-child", Some("keep-main")),
        ] {
            store
                .create_meta(&root, id, Some("test-model"), None, parent, None, None)
                .await
                .unwrap();
        }
        store.set_archived(&root, "arch-main", true).await.unwrap();
        store.set_archived(&root, "pin-arch", true).await.unwrap();
        store.set_pinned(&root, "pin-arch", true).await.unwrap();
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(root),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        let listed_ids = |body: &[u8]| -> Vec<String> {
            let rows: Vec<serde_json::Value> = serde_json::from_slice(body).unwrap();
            let mut ids: Vec<String> = rows
                .iter()
                .map(|row| row["id"].as_str().unwrap().to_owned())
                .collect();
            ids.sort();
            ids
        };

        let (status, body) = get(&app, "/api/sessions").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            listed_ids(&body),
            ["arch-main", "idle-child", "keep-main", "pin-arch"],
            "no parameter keeps the full list"
        );

        let (status, body) = get(&app, "/api/sessions?exclude=archived_children").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            listed_ids(&body),
            ["keep-main", "pin-arch"],
            "archived unpinned and inactive child are excluded"
        );

        let (status, body) = get(&app, "/api/sessions?exclude=unknown").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            listed_ids(&body).len(),
            4,
            "unknown exclude values keep the full list"
        );
    }

    /// A `ready` observation as the chip cache holds it — enough for the list
    /// row's `state` token, with no fetch anywhere near it.
    fn cached_ready_status() -> crate::link_status::LinkStatus {
        crate::link_status::LinkStatus {
            state: crate::link_status::READY,
            blocked: false,
            blockers: Vec::new(),
            detail: "READY".to_owned(),
            state_line: "READY".to_owned(),
            title: None,
            head: None,
            additions: None,
            deletions: None,
            changed_files: None,
            failing: Vec::new(),
            unresolved: None,
            unresolved_capped: false,
            state_age_secs: None,
            watching: None,
            reason: None,
            layers: None,
            watch: None,
        }
    }

    /// The list path shares ONE store; every other path still opens its own.
    /// Renaming a historical session goes through `meta_store`, which connects
    /// twice (existence check + the store that writes) and therefore re-runs
    /// SQLite's whole-database link-URL normalization each time — proof that
    /// the list store is not a process-wide cache in disguise. Two `meta_store`
    /// calls also answer two DIFFERENT session handles.
    #[tokio::test]
    #[cfg(feature = "sqlite")]
    async fn non_list_paths_still_open_their_own_connection() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let backend = crate::config::SessionBackend::Sqlite { path: None };
        let state = rooted_state(
            crate::session_factory::SessionFactory::test_factory_with_backend(
                root.clone(),
                backend.clone(),
            ),
        );
        SessionStore::connect_meta(&backend, &root)
            .await
            .unwrap()
            .create_meta(
                &root,
                "rename-me",
                Some("test-model"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let _ = take_ref_read_counts();
        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/rename-me/title")
                    .method("PUT")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"title":"renamed"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            take_ref_read_counts().connect_scan,
            2,
            "the rename's two metadata lookups connect on their own: a \
             non-list path must not be served by the list's store"
        );

        let first = meta_store(&state).await.unwrap();
        let second = meta_store(&state).await.unwrap();
        let (SessionStore::Sqlite { session: a, .. }, SessionStore::Sqlite { session: b, .. }) =
            (&first, &second)
        else {
            panic!("a SQLite backend answers SQLite stores");
        };
        assert!(
            !std::sync::Arc::ptr_eq(a, b),
            "two meta_store calls must not share one connection"
        );
    }

    /// `GET /api/sessions` carries every session's links for the sidebar's
    /// one-line refs row: stored order, one entry per link with its `short`
    /// form, `[]` for a session with none, and `state` ONLY where the chip
    /// cache holds a fresh observation (a link nobody looked at prints its
    /// number alone).
    ///
    /// The cost is measured, not inferred from rows that look right: ONE
    /// whole-workspace link read, NO single-session read, and — the point of
    /// [`list_store`] reusing the server's one list store — no `connect`, hence
    /// no whole-database link-URL normalization scan. The first request pays
    /// that one-time open (documented: "metadata storage is opened lazily by
    /// request handlers"), so the measurement starts after it.
    #[tokio::test]
    #[cfg(feature = "sqlite")]
    async fn list_sessions_carries_refs_from_one_batched_read() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let backend = crate::config::SessionBackend::Sqlite { path: None };
        let state = rooted_state(
            crate::session_factory::SessionFactory::test_factory_with_backend(
                root.clone(),
                backend.clone(),
            ),
        );
        let store = SessionStore::connect_meta(&backend, &root).await.unwrap();
        for id in ["links-two", "links-none"] {
            store
                .create_meta(&root, id, Some("test-model"), None, None, None, None)
                .await
                .unwrap();
        }
        let observed = "https://github.com/sidebar-refs-test/widget/pull/21";
        store
            .add_ref(&root, "links-two", "pr", observed)
            .await
            .unwrap();
        store
            .add_ref(
                &root,
                "links-two",
                "issue",
                "https://github.com/sidebar-refs-test/widget/issues/20",
            )
            .await
            .unwrap();
        // A cached observation feeds the dot; the issue has none.
        crate::link_status::seed_for_test("pr", observed, cached_ready_status());

        let app = router(state);
        let get = |uri: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .uri(uri)
                            .header(header::AUTHORIZATION, "Bearer sekrit")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                serde_json::from_slice::<Vec<serde_json::Value>>(&body).unwrap()
            }
        };

        // Open the (memoized) store and warm the short-TTL list cache: the
        // first poll is the documented one-time connect. Everything the poll
        // below pays is what every later 2 s tick pays.
        let _ = get("/api/sessions").await;
        let _ = take_ref_read_counts();
        let rows = get("/api/sessions").await;
        let row = |id: &str| -> serde_json::Value {
            rows.iter()
                .find(|row| row.get("id").and_then(|value| value.as_str()) == Some(id))
                .and_then(|row| row.get("refs"))
                .cloned()
                .unwrap_or_else(|| panic!("{id} is listed with refs"))
        };

        let two = row("links-two");
        let refs = two.as_array().expect("refs is an array");
        assert_eq!(refs.len(), 2, "two links, two entries: {two}");
        assert_eq!(refs[0]["short"], "#21");
        assert_eq!(refs[0]["label"], "sidebar-refs-test/widget#21");
        assert_eq!(refs[0]["kind"], "pr");
        assert_eq!(refs[0]["url"], observed);
        assert_eq!(
            refs[0]["state"], "ready",
            "the cached observation is the dot"
        );
        assert!(
            refs[0]["state_age_secs"].as_u64().is_some(),
            "the age of that observation goes out with it: {two}"
        );
        assert_eq!(refs[1]["short"], "#20", "stored order is kept");
        assert_eq!(refs[1]["kind"], "issue");
        assert!(
            refs[1].get("state").is_none(),
            "no cached observation omits `state` instead of inventing one: {two}"
        );
        assert_eq!(
            row("links-none").as_array().map(Vec::len),
            Some(0),
            "a session with no link answers []"
        );
        assert_eq!(
            take_ref_read_counts(),
            RefReadCounts {
                workspace: 1,
                session: 0,
                connect_scan: 0,
            },
            "one workspace read / no per-session read / no connect-time \
             normalization scan: a session list must not re-open the database"
        );

        // No visible cap and no overflow count on the wire: the row carries
        // EVERY link, because the sidebar lists them all (wrapping when they
        // do not fit). A cap here would silently hide links.
        for n in 60..72 {
            store
                .add_ref(
                    &root,
                    "links-many",
                    "pr",
                    &format!("https://github.com/sidebar-refs-test/widget/pull/{n}"),
                )
                .await
                .unwrap();
        }
        store
            .create_meta(
                &root,
                "links-many",
                Some("test-model"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        // Fixture counts cleared again: `add_ref` reads the session's list
        // twice (existence check + the list it returns), and none of that is
        // the poll.
        let _ = take_ref_read_counts();
        let rows = get("/api/sessions").await;
        let many = rows
            .iter()
            .find(|row| row.get("id").and_then(|value| value.as_str()) == Some("links-many"))
            .and_then(|row| row.get("refs"))
            .and_then(|value| value.as_array())
            .map(Vec::len);
        assert_eq!(many, Some(12), "every link is listed, none is capped");
        assert_eq!(
            take_ref_read_counts(),
            RefReadCounts {
                workspace: 1,
                session: 0,
                connect_scan: 0,
            },
            "the next poll is still ONE read for all three sessions and no connect"
        );
    }

    /// The sidebar regression: a link keeps the colour it was last seen to
    /// have. The list endpoint used to read the chip's fresh-only cache, so
    /// every dot in the sidebar went grey 60 s after the session was opened —
    /// while the chip on top kept its colour (it holds its own response) — and
    /// the row came back with NO `state` at all even though nothing had
    /// actually happened to the link. An observation past `CACHE_TTL` must
    /// still reach the list, WITH its age, and a link nobody observed must
    /// still answer no state at all.
    #[tokio::test]
    async fn list_sessions_keeps_an_expired_state_with_its_age() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let backend = crate::config::SessionBackend::Sqlite { path: None };
        let state = rooted_state(
            crate::session_factory::SessionFactory::test_factory_with_backend(
                root.clone(),
                backend.clone(),
            ),
        );
        let store = SessionStore::connect_meta(&backend, &root).await.unwrap();
        store
            .create_meta(
                &root,
                "ttl-refs",
                Some("test-model"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let observed = "https://github.com/ttl-refs-test/widget/pull/61";
        let never_observed = "https://github.com/ttl-refs-test/widget/pull/62";
        store
            .add_ref(&root, "ttl-refs", "pr", observed)
            .await
            .unwrap();
        store
            .add_ref(&root, "ttl-refs", "pr", never_observed)
            .await
            .unwrap();
        // 185 s ago: three chip windows past, and exactly the shape the
        // sidebar used to drop ("· 3 分钟前" once the frontend reads the age).
        let stored_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(185))
            .expect("this machine has been up for more than 185 s");
        crate::link_status::seed_at_for_test("pr", observed, stored_at, cached_ready_status());
        assert_eq!(
            crate::link_status::cached_state("pr", observed),
            None,
            "the chip path has expired: this is what made the sidebar go grey"
        );

        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let rows = serde_json::from_slice::<Vec<serde_json::Value>>(&body).unwrap();
        let refs = rows
            .iter()
            .find(|row| row.get("id").and_then(|v| v.as_str()) == Some("ttl-refs"))
            .and_then(|row| row.get("refs"))
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_else(|| panic!("ttl-refs is listed with its two refs: {body:?}"));

        assert_eq!(refs.len(), 2, "both links are listed: {refs:?}");
        let old = refs
            .iter()
            .find(|row| row.get("url").and_then(|v| v.as_str()) == Some(observed))
            .expect("the observed link is listed");
        assert_eq!(
            old["state"], "ready",
            "an expired observation still paints the dot: {old}"
        );
        let age = old["state_age_secs"]
            .as_u64()
            .unwrap_or_else(|| panic!("the age travels with the state: {old}"));
        assert!(
            age >= 60,
            "the reader is told the state is older than the chip window: {age}"
        );
        assert!(age < 300, "the age is a real age, not a sentinel: {age}");

        let cold = refs
            .iter()
            .find(|row| row.get("url").and_then(|v| v.as_str()) == Some(never_observed))
            .expect("the never-observed link is listed");
        assert!(
            cold.get("state").is_none(),
            "a link nobody observed has no state (the empty grey ring): {cold}"
        );
        assert!(
            cold.get("state_age_secs").is_none(),
            "and therefore no age either: {cold}"
        );
    }

    /// The JSONL backend has no ref table, so the list answers `refs: []` for
    /// every row — the honest answer, not an error that would cost the user
    /// their session list.
    #[tokio::test]
    async fn list_sessions_jsonl_answers_empty_refs() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let store = SessionStore::Jsonl;
        for id in ["jsonl-a", "jsonl-b"] {
            store
                .create_meta(&root, id, Some("test-model"), None, None, None, None)
                .await
                .unwrap();
        }
        // No refs table at all: the list must not count as a link read in
        // any shape — not a batch read, not a single-session read, and
        // certainly no connect-time scan.
        let _ = take_ref_read_counts();
        let response = router(rooted_state(
            crate::session_factory::SessionFactory::test_factory(root),
        ))
        .oneshot(
            Request::builder()
                .uri("/api/sessions")
                .header(header::AUTHORIZATION, "Bearer sekrit")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(
                row["refs"].as_array().map(Vec::len),
                Some(0),
                "JSONL answers [] per row, not an error: {row}"
            );
        }
        assert_eq!(
            take_ref_read_counts(),
            RefReadCounts::default(),
            "JSONL has no ref table: the honest empty answer reads nothing"
        );
    }

    #[tokio::test]
    async fn sidebar_summary_counts_excluded_rows_from_full_merged_list() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let store = SessionStore::Jsonl;
        store
            .create_meta(&root, "parent", Some("test-model"), None, None, None, None)
            .await
            .unwrap();
        store
            .create_meta(
                &root,
                "historical-child",
                Some("test-model"),
                None,
                Some("parent"),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .create_meta(
                &root,
                "archived-root",
                Some("test-model"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        store
            .set_archived(&root, "archived-root", true)
            .await
            .unwrap();

        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(root),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/sessions?exclude=archived_children&mode=sidebar")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let snapshot: SidebarSnapshot = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            snapshot.sessions.iter().all(|m| m.id != "historical-child"),
            "inactive historical child should not be rendered as a row"
        );
        assert_eq!(snapshot.child_counts.get("parent"), Some(&1));
        assert_eq!(snapshot.totals.historical_children, 1);
        assert_eq!(snapshot.totals.archived, 1);
    }

    /// The sidebar snapshot carries the summarizer cache's two lines for
    /// selected MAIN sessions only: `short` (sidebar phrase) + `full` (pet
    /// text) are trimmed and shipped, a main with no cache (or only a blank
    /// `short`) gets no entry, and a cached subagent summary stays out of the
    /// map. The full-list response keeps its pre-existing shape (no
    /// `summaries` key at all).
    #[tokio::test]
    async fn sidebar_snapshot_carries_only_main_session_summaries() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let store = SessionStore::Jsonl;
        store
            .create_meta(
                &root,
                "main-warm",
                Some("test-model"),
                None,
                None,
                None,
                Some("主会话"),
            )
            .await
            .unwrap();
        store
            .create_meta(
                &root,
                "main-cold",
                Some("test-model"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        store
            .create_meta(
                &root,
                "sub-warm",
                Some("test-model"),
                None,
                Some("main-warm"),
                None,
                None,
            )
            .await
            .unwrap();
        // Pinned so the compact window renders the subagent row too.
        store.set_pinned(&root, "sub-warm", true).await.unwrap();

        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(root),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        summary_put(
            &state,
            "main-warm",
            "  整理侧边栏  ".to_owned(),
            "  正在整理侧边栏的会话摘要  ".to_owned(),
        );
        summary_put(
            &state,
            "main-cold",
            "   ".to_owned(),
            "只有空白的侧边栏行".to_owned(),
        );
        summary_put(
            &state,
            "sub-warm",
            "子会话摘要".to_owned(),
            "子会话自己的摘要".to_owned(),
        );
        let app = router(state.clone());

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions?mode=sidebar")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let snapshot: SidebarSnapshot = serde_json::from_slice(&body).unwrap();
        assert!(
            snapshot.sessions.iter().any(|m| m.id == "sub-warm"),
            "subagent row must be rendered for the omission check to mean anything"
        );
        assert_eq!(
            snapshot.summaries,
            HashMap::from([(
                "main-warm".to_owned(),
                SidebarSummary {
                    short: "整理侧边栏".to_owned(),
                    full: "正在整理侧边栏的会话摘要".to_owned(),
                }
            )]),
            "only the cached, non-empty MAIN summary ships, both lines trimmed"
        );
        // Wire shape the frontend consumes: `{id: {short, full}}`.
        let wire: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(wire["summaries"]["main-warm"]["short"], "整理侧边栏");
        assert_eq!(
            wire["summaries"]["main-warm"]["full"],
            "正在整理侧边栏的会话摘要"
        );
        assert!(wire["summaries"].get("sub-warm").is_none());

        // Non-sidebar `/api/sessions` behavior is unchanged: no summaries key.
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let rows: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(rows.is_array(), "full list stays a bare array");
        assert!(
            rows.as_array()
                .is_some_and(|rows| rows.iter().all(|row| row.get("summaries").is_none())),
            "full-list rows gain no summaries field"
        );
    }

    /// Regression: the summary map covers EVERY cached main session, not just
    /// the compact window. With more than `SIDEBAR_WINDOW_ROOTS` live main
    /// sessions the 17th+ root is dropped from `sessions`, and an archived
    /// live main is never a window root — both must still ship their cached
    /// summary (the full list renders those rows on demand). A cached
    /// subagent summary stays out. The same complete-list rule carries
    /// `pending_question_ids`: the key is always on the wire (an empty array
    /// is the authoritative "none waiting"), a question on a window-dropped
    /// root ships its id, and clearing it returns the empty array again.
    #[tokio::test]
    async fn sidebar_summaries_cover_main_sessions_outside_the_compact_window() {
        // One real sidebar read, parsed twice: the typed snapshot for list
        // membership, the raw wire for the serialized keys.
        async fn sidebar(
            state: Arc<AppState>,
            request: Request<Body>,
        ) -> (SidebarSnapshot, serde_json::Value) {
            use tower::util::ServiceExt as _;
            let response = router(state).oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            (
                serde_json::from_slice(&body).unwrap(),
                serde_json::from_slice(&body).unwrap(),
            )
        }
        let sidebar_request = || {
            Request::builder()
                .uri("/api/sessions?mode=sidebar")
                .header(header::AUTHORIZATION, "Bearer sekrit")
                .body(Body::empty())
                .unwrap()
        };

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let store = SessionStore::Jsonl;
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(root.clone()),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        // More live main roots than the compact window keeps.
        let mut roots = Vec::new();
        let mut root_emitters = HashMap::new();
        for i in 0..(SIDEBAR_WINDOW_ROOTS + 2) {
            let id = format!("main-{i:02}");
            store
                .create_meta(&root, &id, Some("test-model"), None, None, None, None)
                .await
                .unwrap();
            let (handle, emitter, _commands) = crate::runner::session_test_channel();
            state
                .registry
                .insert(id.clone(), live_session_with_handle(handle));
            root_emitters.insert(id.clone(), emitter);
            summary_put(&state, &id, format!("短语{i}"), format!("摘要{i}"));
            roots.push(id);
        }
        // Archived but live main root: never a compact-window root.
        store
            .create_meta(
                &root,
                "main-archived",
                Some("test-model"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let (live_id, session, _commands) = live_session("main-archived");
        state.registry.insert(live_id, session);
        store
            .set_archived(&root, "main-archived", true)
            .await
            .unwrap();
        summary_put(
            &state,
            "main-archived",
            "归档短语".to_owned(),
            "归档摘要".to_owned(),
        );
        // Cached subagent: main-only map.
        store
            .create_meta(
                &root,
                "sub-cached",
                Some("test-model"),
                None,
                Some("main-00"),
                None,
                None,
            )
            .await
            .unwrap();
        store.set_pinned(&root, "sub-cached", true).await.unwrap();
        summary_put(
            &state,
            "sub-cached",
            "子短语".to_owned(),
            "子摘要".to_owned(),
        );

        let (snapshot, wire) = sidebar(state.clone(), sidebar_request()).await;
        let outside: Vec<&String> = roots
            .iter()
            .filter(|id| !snapshot.sessions.iter().any(|m| &m.id == *id))
            .collect();
        assert!(
            !outside.is_empty(),
            "the compact window must overflow for this regression to mean anything"
        );
        assert!(
            outside
                .iter()
                .all(|id| snapshot.summaries.contains_key(*id)),
            "every main root outside the compact window keeps its summary: {outside:?}"
        );
        assert!(
            snapshot.sessions.iter().all(|m| m.id != "main-archived"),
            "an archived unpinned root is never a compact-window row"
        );
        assert!(snapshot.summaries.contains_key("main-archived"));
        assert!(snapshot.sessions.iter().any(|m| m.id == "sub-cached"));
        assert!(
            !snapshot.summaries.contains_key("sub-cached"),
            "subagent summaries stay out of the map"
        );
        assert_eq!(
            snapshot.summaries.len(),
            SIDEBAR_WINDOW_ROOTS + 3,
            "every cached main session ships, window or not"
        );

        // Pending-question ids: absent (empty array, key still serialized) →
        // present on a 17th+ root outside the compact window → cleared.
        assert_eq!(wire["pending_question_ids"], serde_json::json!([]));
        let outside_id = outside[0].clone();
        let emitter = root_emitters.get(&outside_id).unwrap();
        emitter.allow_user_input();
        emitter.register_pending_question(UserInputRequest {
            call_id: "outside-call".into(),
            questions: Vec::new(),
        });
        let (snapshot, _) = sidebar(state.clone(), sidebar_request()).await;
        assert!(
            snapshot.sessions.iter().all(|m| m.id != outside_id),
            "the pending row must stay outside the compact window"
        );
        assert_eq!(snapshot.pending_question_ids, vec![outside_id.clone()]);
        emitter.resolve_pending_question("outside-call");
        let (snapshot, wire) = sidebar(state.clone(), sidebar_request()).await;
        assert!(snapshot.pending_question_ids.is_empty());
        assert_eq!(wire["pending_question_ids"], serde_json::json!([]));
    }

    #[test]
    fn parse_summary_reply_requires_two_capped_lines() {
        // Valid: surrounding blank lines and per-line spaces are trimmed.
        assert_eq!(
            parse_summary_reply(
                "\n  修复 fork 零复制  \n\n  正在修复 fork 复制问题，保留源会话只读历史  \n"
            ),
            Some((
                "修复 fork 零复制".to_owned(),
                "正在修复 fork 复制问题，保留源会话只读历史".to_owned()
            ))
        );
        // Both caps are inclusive (char count, not bytes).
        let at_cap = format!("{}\n{}", "短".repeat(16), "全".repeat(30));
        assert!(parse_summary_reply(&at_cap).is_some());

        // Missing second line.
        assert_eq!(parse_summary_reply("只有一行"), None);
        // Blank reply.
        assert_eq!(parse_summary_reply("  \n \n"), None);
        // Overlong first line (sidebar phrase).
        assert_eq!(
            parse_summary_reply(&format!("{}\n桌宠总结", "短".repeat(17))),
            None
        );
        // Overlong second line (pet summary).
        assert_eq!(
            parse_summary_reply(&format!("侧边栏\n{}", "全".repeat(31))),
            None
        );
        // A third non-empty line is not the two-line contract.
        assert_eq!(parse_summary_reply("一行\n二行\n三行"), None);
    }

    #[tokio::test]
    async fn full_mode_absent_and_unknown_mode_have_identical_filtered_wire_response() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let store = SessionStore::Jsonl;
        for id in ["keep", "archived", "pinned-archived"] {
            store
                .create_meta(&root, id, Some("test-model"), None, None, None, None)
                .await
                .unwrap();
        }
        store.set_archived(&root, "archived", true).await.unwrap();
        store
            .set_archived(&root, "pinned-archived", true)
            .await
            .unwrap();
        store
            .set_pinned(&root, "pinned-archived", true)
            .await
            .unwrap();

        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(root),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        async fn get(app: &axum::Router, uri: &str) -> (StatusCode, String, Vec<u8>) {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec();
            (status, content_type, body)
        }

        let (status_absent, content_type_absent, absent_body) =
            get(&app, "/api/sessions?exclude=archived_children").await;
        let (status_unknown, content_type_unknown, unknown_body) =
            get(&app, "/api/sessions?exclude=archived_children&mode=unknown").await;
        assert_eq!(status_absent, StatusCode::OK);
        assert_eq!(status_unknown, StatusCode::OK);
        assert_eq!(content_type_absent, "application/json");
        assert_eq!(content_type_unknown, "application/json");
        let absent: serde_json::Value = serde_json::from_slice(&absent_body).unwrap();
        let unknown: serde_json::Value = serde_json::from_slice(&unknown_body).unwrap();
        assert!(absent.is_array());
        assert!(unknown.is_array());
        for body in [&absent, &unknown] {
            let ids: HashSet<&str> = body
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect();
            assert!(!ids.contains("archived"));
            assert!(ids.contains("pinned-archived"));
        }
        assert_eq!(absent_body, unknown_body);
    }

    /// The web addresses a subagent by session id exactly like the TUI:
    /// `live()` falls back from the main registry to every live session's
    /// `Sessions` registry, so history/SSE/prompt/cancel work on a
    /// subagent without it ever being in the registry.
    #[tokio::test]
    async fn live_falls_back_to_parent_subagent_registry() {
        let state = test_app_state("sekrit");
        let (parent_id, parent, _commands) = live_session("web-parent");
        let (handle, _emitter, _commands) = crate::runner::session_test_channel();
        let entry = Arc::new(crate::delegate::SessionEntry {
            handle,
            model: "sub-model".into(),
            role: None,
            cwd: "/tmp".into(),
            session_id: "sub-abc".into(),
            context_window: None,
            store: SessionStore::Jsonl,
            local_permit: None,
        });
        parent.sessions.insert(7, entry);
        state.registry.insert(parent_id, parent.clone());

        // Registry ids still resolve as Live.
        assert!(matches!(
            live(&state, "web-parent").unwrap(),
            SessionRef::Live(_)
        ));
        // Subagent ids resolve through the parent's Sessions registry.
        match live(&state, "sub-abc").unwrap() {
            SessionRef::Subagent { entry } => {
                assert_eq!(entry.session_id, "sub-abc");
                assert_eq!(entry.model, "sub-model");
            }
            _ => panic!("expected a Subagent ref, got a registry session"),
        }
        // Unknown ids still 404.
        assert!(live(&state, "ghost").is_err());
        // A subagent whose delegate task finished (Sessions entry removed)
        // is no longer resolvable live.
        parent.sessions.remove(7);
        assert!(live(&state, "sub-abc").is_err());
    }

    /// `POST /api/sessions/{id}/cancel` on a REAL runner — the endpoint was
    /// zero-tested (the /cancel route only ever exercised the fake
    /// `session_test_channel` handles). A FinishWhenIdle session Busy inside
    /// a blocking model call receives the cancel through the HTTP endpoint:
    /// 202 Accepted, the SSE stream the frontend consumes carries the
    /// "turn cancelled" Notice, the in-flight model future is preempted
    /// (drop probe), and with no prompt queued the runner finalizes
    /// Finished(Cancelled) — no "processing queued prompts" release branch,
    /// no prompt ever committed.
    #[tokio::test]
    async fn session_cancel_endpoint_releases_real_runner_and_finish_when_idle_finalizes_cancelled()
    {
        use async_trait::async_trait;
        use axum::http::Request;
        use futures_util::StreamExt;
        use tokio::sync::Notify;
        use tower::util::ServiceExt;

        use crate::agent::{Agent, AssistantMessage, ModelDeltaKind, ToolSpec, Usage};
        use crate::runner::{SessionResult, SessionRunner};

        // Blocks inside complete() until the cancel releases (drops) the
        // in-flight future; the drop probe proves the preemption landed.
        struct BlockingModel {
            entered: Arc<Notify>,
            dropped: Arc<Notify>,
        }
        struct DropProbe(Arc<Notify>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }
        #[async_trait]
        impl Model for BlockingModel {
            async fn complete(
                &mut self,
                _: &[Message],
                _: &[ToolSpec],
                _: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
            ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
                let _probe = DropProbe(self.dropped.clone());
                self.entered.notify_one();
                std::future::pending::<()>().await;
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

        let state = test_app_state("sekrit");
        let temp = tempfile::tempdir().unwrap();
        let entered = Arc::new(Notify::new());
        let dropped = Arc::new(Notify::new());
        let agent = Agent::new(
            Box::new(BlockingModel {
                entered: entered.clone(),
                dropped: dropped.clone(),
            }),
            vec![],
        );
        let (runner, handle) = SessionRunner::new(
            agent,
            SessionStore::Jsonl,
            temp.path().into(),
            "web-cancel".into(),
            IdlePolicy::FinishWhenIdle,
        );
        // Wrap the REAL runner in a LiveSession exactly like `create_session`
        // does (real task, not the fake `session_test_channel` spawn).
        let runner_task = runner.start(Some("initial".into()));
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        let (_tools, background) =
            crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
        let session = Arc::new(LiveSession {
            handle: handle.clone(),
            task: runner_task,
            store: SessionStore::Jsonl,
            background,
            sessions: Sessions::default(),
            model_name: "test-model".into(),
            role_name: None,
            created_at: chrono::Utc::now(),
            local_permit: None,
        });
        state.registry.insert("web-cancel".into(), session);

        // The runner is Busy inside its model call before either HTTP call.
        entered.notified().await;
        let app = router(state.clone());

        // SSE subscriber first: the stream must carry the "turn cancelled"
        // Notice the frontend renders when a user hits the cancel button.
        let sse = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/web-cancel/events")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sse.status(), StatusCode::OK);
        let mut sse_body = sse.into_body().into_data_stream();

        // POST /cancel -> 202 Accepted.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/web-cancel/cancel")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        // The release preempts the in-flight model future (drop probe).
        dropped.notified().await;

        // The SSE stream carries the "turn cancelled" Notice.
        let mut buffered = String::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, sse_body.next()).await {
                Err(_) => panic!("SSE stream timeout before 'turn cancelled'"),
                Ok(None) => panic!("SSE stream ended before 'turn cancelled'"),
                Ok(Some(Err(error))) => panic!("SSE stream error: {error}"),
                Ok(Some(Ok(bytes))) => {
                    buffered.push_str(&String::from_utf8_lossy(&bytes));
                    if buffered.contains("turn cancelled") {
                        break;
                    }
                }
            }
        }
        // FWI + no queued prompt: the session finalizes Cancelled.
        let mut status = handle.status();
        let result = loop {
            let value = status.borrow().clone();
            if matches!(value, SessionStatus::Finished(_)) {
                break value;
            }
            status.changed().await.unwrap();
        };
        assert_eq!(result, SessionStatus::Finished(SessionResult::Cancelled));

        // The cancel never took the ReleasedWithPrompts path: no "processing
        // queued prompts" Display and no committed prompt beyond the initial
        // one.
        assert!(
            !handle.snapshot().iter().any(|event| matches!(
                event,
                AgentEvent::Display(text) if text == "processing queued prompts"
            )),
            "no queued prompt: the release must not take the prompts branch"
        );
        let loaded = SessionStore::Jsonl
            .load(temp.path(), "web-cancel")
            .await
            .unwrap();
        assert!(
            !loaded.entries.iter().any(|entry| matches!(
                entry,
                SessionEntry::Message {
                    message: Message::User { content, .. }
                } if content != "initial"
            )),
            "no prompt may be committed after the cancel"
        );
        drop(sse_body);
        state.registry.remove("web-cancel");
    }

    /// The frontend contract (contract item 5): `SessionEntry` is internally
    /// tagged with `type` and `Message` stays externally tagged, so a history
    /// page serializes as `{type:"message", message:{User:{content,images?}}}`.
    /// The `{entries, next_before_seq}` wrapper is compatible with the
    /// frontend's defensive parsing (bare array or `{entries:[...]}`).
    #[test]
    fn history_response_wire_shape() {
        use crate::agent::{Message, SessionEntry};
        let entries = vec![
            SessionEntry::Message {
                message: Message::User {
                    content: "hello".into(),
                    images: vec![],
                },
            },
            SessionEntry::Compaction {
                summary: "rolled up".into(),
                retained: vec![],
                current_prompt_at: None,
                no_current_prompt: false,
            },
        ];
        assert_eq!(
            serde_json::to_value(HistoryResponse {
                entries,
                locations: vec![],
                next_before_seq: Some(42),
                next_older_session: None,
            })
            .unwrap(),
            serde_json::json!({
                "entries": [
                    {"type": "message", "message": {"User": {"content": "hello"}}},
                    {"type": "compaction", "summary": "rolled up", "retained": []},
                ],
                "locations": [],
                "next_before_seq": 42,
            })
        );
        // No compaction: the whole session is one head segment, nothing
        // older to page — cursor must serialize as JSON null.
        assert_eq!(
            serde_json::to_value(HistoryResponse {
                entries: vec![],
                locations: vec![],
                next_before_seq: None,
                next_older_session: None,
            })
            .unwrap(),
            serde_json::json!({"entries": [], "locations": [], "next_before_seq": null})
        );
    }

    /// M3: snapshots are capped at the newest `SNAPSHOT_MAX` events so a
    /// long session's unbounded in-memory log cannot blow up the per-client
    /// snapshot/resync frame.
    #[test]
    fn snapshot_tail_keeps_newest_events() {
        let events: Vec<AgentEvent> = (0..SNAPSHOT_MAX + 50)
            .map(|i| AgentEvent::Notice(format!("n{i}")))
            .collect();
        let tail = tail_snapshot(events);
        assert_eq!(tail.len(), SNAPSHOT_MAX);
        assert_eq!(tail.first(), Some(&AgentEvent::Notice("n50".into())));
        assert_eq!(tail.last(), Some(&AgentEvent::Notice("n1049".into())));
        // Under the cap: unchanged.
        let small = vec![AgentEvent::Notice("x".into())];
        assert_eq!(tail_snapshot(small).len(), 1);
    }

    /// M5: `require_auth` rejects missing/wrong credentials with 401 and
    /// lets the startup token through (Bearer header or `?token=`) on the
    /// real router, so every `/api/*` route is covered by the middleware.
    #[tokio::test]
    async fn require_auth_rejects_missing_and_wrong_token() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let app = router(test_app_state("sekrit"));
        let status =
            |request: Request<Body>| async { app.clone().oneshot(request).await.unwrap().status() };
        assert_eq!(
            status(
                Request::builder()
                    .uri("/api/sessions")
                    .body(Body::empty())
                    .unwrap()
            )
            .await,
            StatusCode::UNAUTHORIZED,
            "no token must be rejected"
        );
        assert_eq!(
            status(
                Request::builder()
                    .uri("/api/sessions")
                    .header(header::AUTHORIZATION, "Bearer nope")
                    .body(Body::empty())
                    .unwrap()
            )
            .await,
            StatusCode::UNAUTHORIZED,
            "wrong bearer token must be rejected"
        );
        assert_eq!(
            status(
                Request::builder()
                    .uri("/api/sessions")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap()
            )
            .await,
            StatusCode::OK,
            "right bearer token must pass"
        );
        assert_eq!(
            status(
                Request::builder()
                    .uri("/api/sessions?token=sekrit")
                    .body(Body::empty())
                    .unwrap()
            )
            .await,
            StatusCode::OK,
            "right query token must pass"
        );
    }

    /// M5: `session_history` for an unknown session id returns 404 — the
    /// registry-miss path short-circuits before any store I/O, so this is
    /// testable without a real store.
    #[tokio::test]
    async fn session_history_404_for_unknown_session() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let app = router(test_app_state("sekrit"));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/does-not-exist/history")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// M5: a historical session — entries persisted, no live registry
    /// entry — must be readable via `session_history` without resuming it
    /// first (the 404-registry-miss now falls back to a direct store
    /// connect; 404 is reserved for transcripts that truly do not exist).
    /// Exercised on the JSONL backend: write a session file, then hit the
    /// handler with a state whose registry is empty.
    #[tokio::test]
    async fn session_history_reads_historical_session_without_registry() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::agent::{Message, SessionEntry};
        use crate::session::Session;

        // Own temp root: the shared test_app_state root must not receive
        // stray session files (parallel tests share it).
        let root =
            std::env::temp_dir().join(format!("e-agent-server-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let id = "historical-subagent";
        Session::append(
            &root,
            id,
            &[SessionEntry::Message {
                message: Message::User {
                    content: "hello from the past".into(),
                    images: vec![],
                },
            }],
        )
        .unwrap();

        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(root.clone()),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/history"))
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value["entries"],
            serde_json::json!([
                {"type": "message", "message": {"User": {"content": "hello from the past"}}}
            ])
        );
        assert_eq!(value["next_before_seq"], serde_json::Value::Null);
        let _ = std::fs::remove_dir_all(&root);
    }

    // --- Web fork panel: `fork-candidates` + `fork` ---------------------

    fn user_message(content: &str) -> SessionEntry {
        SessionEntry::Message {
            message: Message::User {
                content: content.to_owned(),
                images: vec![],
            },
        }
    }

    fn assistant_message(content: &str) -> SessionEntry {
        use crate::agent::AssistantMessage;
        SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: Some(content.to_owned()),
                tool_calls: vec![],
                reasoning: None,
            }),
        }
    }

    /// An assistant message with pending tool calls — NOT a turn boundary.
    fn assistant_with_tool_calls() -> SessionEntry {
        use crate::agent::{AssistantMessage, ToolCall};
        SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: "ls".into(),
                }],
                reasoning: None,
            }),
        }
    }

    fn tool_message(name: &str, content: &str) -> SessionEntry {
        SessionEntry::Message {
            message: Message::Tool {
                call_id: "call_1".into(),
                name: name.to_owned(),
                content: content.to_owned(),
                is_error: false,
                synthetic: false,
                images: vec![],
            },
        }
    }

    /// A fresh AppState whose factory root is an isolated temp dir (parallel
    /// tests share the default test root, so fork tests write their own
    /// session files to a private one).
    fn fork_test_state(tag: &str) -> (Arc<AppState>, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("e-agent-server-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(root.clone()),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        });
        (state, root)
    }

    /// `entry_preview` extracts display text per entry kind, truncated to
    /// ≤ 80 chars: user/assistant content verbatim, mid-turn tool steps as
    /// "name: content", compactions with a 📦 prefix, and everything else
    /// a fixed system marker.
    #[test]
    fn entry_preview_extracts_display_text() {
        let long = "字".repeat(100);
        assert_eq!(entry_preview(&user_message("你好")), "你好");
        assert_eq!(entry_preview(&assistant_message("回答")), "回答");
        assert_eq!(
            entry_preview(&assistant_with_tool_calls()),
            "（工具调用步骤）"
        );
        assert_eq!(entry_preview(&tool_message("bash", "ls")), "bash: ls");
        assert_eq!(
            entry_preview(&SessionEntry::Compaction {
                summary: "前情".into(),
                retained: vec![],
                current_prompt_at: None,
                no_current_prompt: false,
            }),
            "📦 压缩：前情"
        );
        assert_eq!(
            entry_preview(&SessionEntry::Notice {
                text: "note".into()
            }),
            "（系统条目）"
        );
        // Truncation: ≤ 80 chars with an ellipsis, tail kept for identity.
        let preview = entry_preview(&user_message(&long));
        assert!(preview.chars().count() <= 80, "{preview}");
        assert!(preview.contains('…'), "{preview}");
    }

    /// Web fork panel: `GET .../fork-candidates` lists every turn boundary
    /// of a session — assistant messages with no pending tool calls only —
    /// with the 1-based `at`, the backend seq, and a truncated preview.
    /// User, tool and mid-turn assistant entries are skipped.
    #[tokio::test]
    async fn fork_candidates_lists_turn_boundaries() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::session::Session;

        let (state, root) = fork_test_state("fork-candidates");
        let id = "fork-candidates-src";
        Session::append(
            &root,
            id,
            &[
                user_message("第一问"),
                assistant_message("第一答"),
                user_message("第二问"),
                assistant_with_tool_calls(),
                tool_message("bash", "ok"),
                assistant_message("第二答"),
            ],
        )
        .unwrap();
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/fork-candidates"))
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        // Only the two completed turns qualify; at is 1-based, seq is the
        // 0-based JSONL line index.
        assert_eq!(
            value,
            serde_json::json!([
                {"at": 2, "seq": 1, "preview": "第一答"},
                {"at": 6, "seq": 5, "preview": "第二答"},
            ])
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A pinned fork's head page hands out the OWNER's cursor for older audit
    /// rows, and `before_session` reads them from that session: the child's
    /// inherited context starts at the compaction, so the earlier rows are only
    /// reachable through the route (never reinterpreted as child seqs).
    #[tokio::test]
    async fn history_older_pages_follow_a_forks_owner() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::agent::{AssistantMessage, Message};
        use crate::session::Session;

        let (state, root) = fork_test_state("fork-older-route");
        let owner = "older-route-src";
        let source = vec![
            SessionEntry::Message {
                message: Message::User {
                    content: "q0".into(),
                    images: vec![],
                },
            },
            SessionEntry::Message {
                message: Message::Assistant(AssistantMessage {
                    content: Some("a0".into()),
                    tool_calls: vec![],
                    reasoning: None,
                }),
            },
            SessionEntry::Compaction {
                summary: "rolled up".into(),
                retained: vec![],
                current_prompt_at: None,
                no_current_prompt: false,
            },
            SessionEntry::Message {
                message: Message::User {
                    content: "q1".into(),
                    images: vec![],
                },
            },
            SessionEntry::Message {
                message: Message::Assistant(AssistantMessage {
                    content: Some("a1".into()),
                    tool_calls: vec![],
                    reasoning: None,
                }),
            },
        ];
        Session::append(&root, owner, &source).unwrap();
        // A pinned child at ordinal 4 (a1): its context is the compaction
        // segment [2..=4].
        let child = "older-route-fork";
        Session::append(
            &root,
            child,
            &[SessionEntry::ForkedFrom {
                source: owner.into(),
                at: None,
                event_time: None,
                seq: Some(4),
            }],
        )
        .unwrap();
        let app = router(state);

        let head = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{child}/history"))
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        let body = axum::body::to_bytes(head.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["next_before_seq"], serde_json::json!(2));
        assert_eq!(value["next_older_session"], serde_json::json!(owner));
        // The head owns an inherited (UNLOCATED) prefix even though it hands
        // out an older cursor: the web client must treat the head as
        // authoritative for those rows rather than judging by the cursor.
        assert!(
            value["locations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|location| location.is_null()),
            "inherited rows carry no child location: {value}"
        );
        assert_eq!(
            value["entries"].as_array().unwrap().len(),
            4,
            "compaction segment + the child's own marker: {value}"
        );

        let older = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/sessions/{child}/history?before_seq=2&before_session={owner}"
                    ))
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(older.status(), StatusCode::OK);
        let body = axum::body::to_bytes(older.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let entries = value["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "the pre-compaction turn: {value}");
        assert_eq!(entries[0]["message"]["User"]["content"], "q0");
        assert_eq!(entries[1]["message"]["Assistant"]["content"], "a0");
        assert_eq!(value["next_before_seq"], serde_json::Value::Null);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Following ONLY the response cursors (`next_before_seq` +
    /// `next_older_session`) from a compacted pinned fork recovers the complete
    /// audit trail: every owner page in turn, then the ancestor's prefix
    /// INCLUDING its pinned cut row, with nothing duplicated and nothing above
    /// the cut. Overlapping JSONL ordinals between the child and the ancestor
    /// stay distinct rows (the owner is part of the physical identity).
    #[tokio::test]
    async fn history_cursor_chain_recovers_the_whole_audit_trail() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::agent::{AssistantMessage, Message};
        use crate::session::Session;

        let (state, root) = fork_test_state("fork-cursor-chain");
        let user = |text: &str| SessionEntry::Message {
            message: Message::User {
                content: text.into(),
                images: vec![],
            },
        };
        let assistant = |text: &str| SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: Some(text.into()),
                tool_calls: vec![],
                reasoning: None,
            }),
        };
        Session::append(
            &root,
            "chain-grand",
            &[user("g0"), assistant("a0"), user("g1"), assistant("a1")],
        )
        .unwrap();
        // mid: pinned to grand ordinal 3, then its own compaction + turn.
        Session::append(
            &root,
            "chain-mid",
            &[
                SessionEntry::ForkedFrom {
                    source: "chain-grand".into(),
                    at: None,
                    event_time: None,
                    seq: Some(3),
                },
                SessionEntry::Compaction {
                    summary: "mid summary".into(),
                    retained: vec![],
                    current_prompt_at: None,
                    no_current_prompt: false,
                },
                user("m0"),
                assistant("a-m0"),
            ],
        )
        .unwrap();
        // leaf: pinned to mid ordinal 3 (a-m0) — its context is the compaction
        // segment, so mid's marker and grand's rows are audit-only.
        Session::append(
            &root,
            "chain-leaf",
            &[SessionEntry::ForkedFrom {
                source: "chain-mid".into(),
                at: None,
                event_time: None,
                seq: Some(3),
            }],
        )
        .unwrap();
        let app = router(state);

        let get = |uri: String| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .uri(uri)
                            .header(header::AUTHORIZATION, "Bearer sekrit")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };
        let text_of = |entry: &serde_json::Value| -> String {
            entry["message"]["User"]["content"]
                .as_str()
                .or_else(|| entry["message"]["Assistant"]["content"].as_str())
                .or_else(|| entry["summary"].as_str())
                .or_else(|| entry["type"].as_str())
                .unwrap_or_default()
                .to_owned()
        };

        // Only the responses drive the walk: no hand-supplied owner.
        let mut pages: Vec<Vec<serde_json::Value>> = Vec::new();
        let mut value = get("/api/sessions/chain-leaf/history?limit=2".into()).await;
        loop {
            pages.push(value["entries"].as_array().unwrap().clone());
            let next = value["next_before_seq"].as_i64();
            let Some(next) = next else { break };
            let owner = value["next_older_session"].as_str().unwrap_or("chain-leaf");
            value = get(format!(
                "/api/sessions/chain-leaf/history?limit=2&before_seq={next}&before_session={owner}"
            ))
            .await;
            assert!(
                pages.len() < 12,
                "the cursor chain must terminate: {pages:?}"
            );
        }
        let mut trail: Vec<(String, &serde_json::Value)> = Vec::new();
        // Pages arrive newest-first: the head page first, then older ones.
        for page in pages.iter().rev() {
            for entry in page {
                trail.push((text_of(entry), entry));
            }
        }
        let texts: Vec<&str> = trail.iter().map(|(text, _)| text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "g0",
                "a0",
                "g1",
                "a1",
                "forked_from",
                "mid summary",
                "m0",
                "a-m0",
                "forked_from",
            ],
            "the full audit trail, once, through the pinned cut: {texts:?}"
        );

        // Overlapping JSONL ordinals: grand's row 0 and the leaf's own marker
        // row 0 are different physical rows, so their WEB identities differ by
        // owner.
        let leaf_marker = trail
            .iter()
            .find(|(text, _)| text == "forked_from")
            .map(|(_, entry)| (*entry).clone())
            .unwrap_or_else(|| panic!("no audited leaf marker"));
        let grand_first = get("/api/sessions/chain-grand/history?limit=1".into()).await;
        let grand_loc = grand_first["locations"][0].clone();
        assert_eq!(
            grand_loc["key"]["Jsonl"]["ordinal"],
            serde_json::json!(3),
            "newest grand row: {grand_loc}"
        );
        assert_ne!(grand_loc, leaf_marker);
        assert_eq!(grand_loc["session"], serde_json::json!("chain-grand"));
        let leaf_head = get("/api/sessions/chain-leaf/history".into()).await;
        assert_eq!(
            leaf_head["locations"][leaf_head["locations"].as_array().unwrap().len() - 1]["session"],
            serde_json::json!("chain-leaf"),
            "the child's own row is owned by the child"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Web fork panel: unknown session id → 404, same as `session_history`.
    #[tokio::test]
    async fn fork_candidates_404_unknown() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let app = router(test_app_state("sekrit"));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/does-not-exist/fork-candidates")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// `POST .../fork` at a turn boundary copies the source prefix (1-based,
    /// inclusive) plus a `forked_from` marker into a fresh `fork-…` session,
    /// registers it as live (immediately readable via history), and returns
    /// 201 + the new id.
    #[tokio::test]
    async fn fork_at_boundary_creates_session() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::session::Session;

        let (state, root) = fork_test_state("fork-create");
        let id = "fork-src-session";
        let source = [
            user_message("hello"),
            assistant_message("hi there"),
            user_message("第二个问题"),
            assistant_message("第二个回答"),
        ];
        Session::append(&root, id, &source).unwrap();
        let app = router(state);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/fork"))
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"at": 4}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let new_id = value["id"].as_str().expect("fork id").to_owned();
        assert!(new_id.starts_with("fork-"), "{new_id}");

        // The fork- session is registered and its history is the source
        // prefix (first 4 entries) plus the forked_from marker at the cut.
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{new_id}/history"))
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let entries: Vec<SessionEntry> = serde_json::from_value(value["entries"].clone()).unwrap();
        assert_eq!(entries.len(), source.len() + 1);
        assert_eq!(entries[..source.len()], source);
        assert_eq!(
            entries[source.len()],
            SessionEntry::ForkedFrom {
                source: id.to_owned(),
                at: None,
                event_time: None,
                seq: Some(3),
            }
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `POST .../fork` rejects an `at` that points at an assistant message
    /// with pending tool calls (mid-turn) with 409 + a Chinese error.
    #[tokio::test]
    async fn fork_rejects_non_boundary_at() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::session::Session;

        let (state, root) = fork_test_state("fork-nonboundary");
        let id = "fork-nonboundary-src";
        Session::append(
            &root,
            id,
            &[
                user_message("q1"),
                assistant_message("a1"),
                user_message("q2"),
                assistant_with_tool_calls(), // index 4 (1-based) — mid-turn
                tool_message("bash", "ok"),
                assistant_message("a2"),
            ],
        )
        .unwrap();
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/fork"))
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"at": 4}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let message = String::from_utf8(body.to_vec()).unwrap();
        assert!(message.contains("无法 fork"), "{message}");
        assert!(message.contains("not a turn boundary"), "{message}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `POST .../fork` rejects an `at` beyond the last entry with 409.
    #[tokio::test]
    async fn fork_rejects_out_of_range() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        use crate::session::Session;

        let (state, root) = fork_test_state("fork-range");
        let id = "fork-range-src";
        Session::append(&root, id, &[user_message("q1"), assistant_message("a1")]).unwrap();
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/fork"))
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"at": 99}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let message = String::from_utf8(body.to_vec()).unwrap();
        assert!(message.contains("无法 fork"), "{message}");
        assert!(message.contains("out of range"), "{message}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `POST .../fork` on an unknown session id → 404 before any build work.
    #[tokio::test]
    async fn fork_unknown_session_404() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let app = router(test_app_state("sekrit"));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/does-not-exist/fork")
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"at": 1}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// `POST .../fork` with a missing `at` or `at: 0` → 400.
    #[tokio::test]
    async fn fork_missing_at_400() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let app = router(test_app_state("sekrit"));
        let response = |body: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri("/api/sessions/some-session/fork")
                        .method("POST")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };
        let missing = response(r#"{}"#.to_owned()).await;
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST, "missing at");
        let zero = response(r#"{"at": 0}"#.to_owned()).await;
        assert_eq!(zero.status(), StatusCode::BAD_REQUEST, "at = 0");
    }

    /// M5: `session_history` with a `before_seq` cursor must forward
    /// `limit` to `load_older` and surface the returned cursor. Exercised
    /// with the JSONL store on a session with no persisted entries, whose
    /// `load_older` answers empty + `None` — the endpoint must still
    /// accept `before_seq` + `limit` together and serialize the page (the
    /// paging itself is covered by `session_sqlite`'s tests and the
    /// JSONL positional-paging tests in `session_store`).
    #[tokio::test]
    async fn session_history_pages_older_with_limit() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let state = test_app_state("sekrit");
        let (id, session, _commands) = live_session("web-paged");
        state.registry.insert(id.clone(), session);
        let app = router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/sessions/{id}/history?before_seq=42&limit=200"
                    ))
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["entries"], serde_json::json!([]));
        assert_eq!(value["next_before_seq"], serde_json::Value::Null);
    }

    /// M5: `HistoryParams` must deserialize from the query strings the
    /// frontend sends — both fields optional, `before_seq` an i64 paging
    /// cursor, `limit` a cap.
    #[tokio::test]
    async fn history_params_parse_from_query_string() {
        use axum::extract::FromRequestParts;
        use axum::http::Request;

        let parse = |query: String| async move {
            let request = Request::builder()
                .uri(format!("/api/sessions/x/history?{query}"))
                .body(())
                .unwrap();
            let (mut parts, _) = request.into_parts();
            let Ok(Query(params)) =
                Query::<HistoryParams>::from_request_parts(&mut parts, &()).await
            else {
                panic!("query {query} must parse");
            };
            params
        };
        let none = parse(String::new()).await;
        assert_eq!(none.before_seq, None);
        assert_eq!(none.limit, None);
        let both = parse("before_seq=42&limit=10".to_owned()).await;
        assert_eq!(both.before_seq, Some(42));
        assert_eq!(both.limit, Some(10));
    }

    /// M5: a client that falls behind the broadcast buffer must receive a
    /// fresh `event: resync` carrying the event log (so the frontend
    /// force-replaces its transcript), followed by a fresh status — then the
    /// stream keeps serving on the new receiver.
    #[tokio::test]
    async fn forward_events_resyncs_when_client_lags() {
        let (handle, emitter, _commands) = crate::runner::session_test_channel();
        let id = "web-lag".to_owned();
        let session = live_session_with_handle(handle.clone());
        let state = test_app_state("sekrit");
        state.registry.insert(id.clone(), session.clone());

        // Subscribe, then overflow the broadcast buffer (capacity 256) while
        // the receiver idles so its next recv reports Lagged.
        let (snapshot, live, status) = handle.attach();
        for i in 0..300 {
            emitter.emit(AgentEvent::Notice(format!("n{i}")));
        }
        drop(emitter);

        let (tx, mut rx) = mpsc::channel::<Result<Event, Error>>(16);
        let task = tokio::spawn(forward_events(
            state.clone(),
            id.clone(),
            snapshot_event(&tail_snapshot(snapshot)).unwrap(),
            live,
            status,
            handle.downgrade(),
            state.shutdown.subscribe(),
            tx,
            false,
        ));

        // Frame order: snapshot + status first, then the lag resync + a
        // fresh status.
        let first = event_to_text(rx.recv().await.unwrap().unwrap()).await;
        assert!(first.contains("event: snapshot"), "{first}");
        let second = event_to_text(rx.recv().await.unwrap().unwrap()).await;
        assert!(second.contains("event: status"), "{second}");
        let third = event_to_text(rx.recv().await.unwrap().unwrap()).await;
        assert!(
            third.contains("event: resync"),
            "lag must emit resync:\n{third}"
        );
        // The resync replays the log tail: all 300 events (under SNAPSHOT_MAX).
        let data = third
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("resync data line");
        let events: Vec<serde_json::Value> = serde_json::from_str(data).unwrap();
        assert_eq!(events.len(), 300);
        let fourth = event_to_text(rx.recv().await.unwrap().unwrap()).await;
        assert!(fourth.contains("event: status"), "{fourth}");

        // Drop every sender: the loop sees the closed channels and exits.
        drop(rx);
        state.registry.remove(&id);
        drop(session);
        drop(handle);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("forward_events must exit once the session is gone")
            .expect("forward_events task must not panic");
    }

    /// M5: the bounded queue disconnects a client that cannot keep up —
    /// with the queue already full, `forward_events` ends immediately
    /// instead of buffering without bound (the frontend then reconnects).
    #[tokio::test]
    async fn forward_events_disconnects_when_queue_is_full() {
        let (handle, _emitter, _commands) = crate::runner::session_test_channel();
        let (id, session, _commands) = live_session("web-full");
        let state = test_app_state("sekrit");
        state.registry.insert(id.clone(), session.clone());
        let (snapshot, live, status) = handle.attach();

        // Capacity 1, already occupied: the very first try_send fails and
        // the stream ends.
        let (tx, _rx) = mpsc::channel::<Result<Event, Error>>(1);
        let _ = tx.try_send(Ok(Event::default().comment("prefill")));
        let shutdown = state.shutdown.subscribe();
        let task = tokio::spawn(forward_events(
            state,
            id,
            snapshot_event(&tail_snapshot(snapshot)).unwrap(),
            live,
            status,
            handle.downgrade(),
            shutdown,
            tx,
            false,
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("forward_events must end when the queue is full")
            .expect("forward_events task must not panic");
    }

    /// Ctrl-C shutdown（方案 B）：shutdown watch 一旦触发，`forward_events`
    /// 必须自己结束流——SSE 连接随之关闭，graceful drain 毫秒级完成，
    /// SHUTDOWN_DRAIN_TIMEOUT 硬截止线只是兜底，而不是每次 Ctrl-C 都要等满
    /// 2s（浏览器标签页挂着的 /events 流也关得掉）。
    #[tokio::test]
    async fn forward_events_ends_stream_on_shutdown() {
        let (handle, _emitter, _commands) = crate::runner::session_test_channel();
        let (id, session, _commands) = live_session("web-shutdown");
        let state = test_app_state("sekrit");
        state.registry.insert(id.clone(), session.clone());
        let (snapshot, live, status) = handle.attach();

        let (tx, mut rx) = mpsc::channel::<Result<Event, Error>>(16);
        let shutdown_rx = state.shutdown.subscribe();
        let task = tokio::spawn(forward_events(
            state.clone(),
            id,
            snapshot_event(&tail_snapshot(snapshot)).unwrap(),
            live,
            status,
            handle.downgrade(),
            shutdown_rx,
            tx,
            false,
        ));

        // 流活着：初始 snapshot + status 两帧先到（session_events 的既定
        // 帧序），都消费掉再触发 shutdown。
        let first = event_to_text(rx.recv().await.unwrap().unwrap()).await;
        assert!(first.contains("event: snapshot"), "{first}");
        let second = event_to_text(rx.recv().await.unwrap().unwrap()).await;
        assert!(second.contains("event: status"), "{second}");

        // 触发 shutdown（Ctrl-C 时 `run` 里的 shutdown future 会 send 同一
        // 个 sender）：流必须立即自结束，而不是等会话被删。
        let _ = state.shutdown.send(());
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("forward_events must end its stream once shutdown is signaled")
            .expect("forward_events task must not panic");
        // 响应流也随之结束：tx 已随 forward_events 返回而 drop，缓冲清空后
        // recv 返回 None。
        assert!(
            rx.recv().await.is_none(),
            "SSE stream must be closed after shutdown"
        );
    }

    /// M5 contract (frontend): each live SSE frame must pair the CamelCase
    /// event name (`applyLiveEvent` switch) with the flat payload keys
    /// (`pickText` / per-event handlers) on the actual wire — a name/payload
    /// mismatch would silently break rendering.
    #[tokio::test]
    async fn live_event_wire_frames_match_frontend_contract() {
        use serde_json::json;
        // GoalUpdated：完整快照（set）与 null 墓碑（clear）都必须是
        // `event: GoalUpdated` + 扁平 `{"goal": <snapshot|null>}` ——
        // frontend 的 applyLiveEvent GoalUpdated 分支按此契约刷新 GoalBar。
        let goal = crate::agent::GoalSnapshot {
            id: "g1".into(),
            revision: 2,
            objective: "ship it".into(),
            success_criteria: vec!["tests pass".into()],
            status: crate::agent::GoalStatus::Paused,
            progress: "half".into(),
            evidence: vec![],
            blocked_reason: Some("waiting".into()),
        };
        let cases: &[(AgentEvent, &str, serde_json::Value)] = &[
            (
                AgentEvent::UserPrompt {
                    text: "hi".into(),
                    images: vec![],
                },
                "UserPrompt",
                json!({"text": "hi"}),
            ),
            (
                AgentEvent::AssistantText("done".into()),
                "AssistantText",
                json!({"text": "done"}),
            ),
            (
                AgentEvent::AssistantDelta("正在".into()),
                "AssistantDelta",
                json!({"delta": "正在"}),
            ),
            (
                AgentEvent::ReasoningDelta("推理".into()),
                "ReasoningDelta",
                json!({"delta": "推理"}),
            ),
            (
                AgentEvent::Notice("note".into()),
                "Notice",
                json!({"text": "note"}),
            ),
            (
                AgentEvent::Error("boom".into()),
                "Error",
                json!({"error": "boom"}),
            ),
            (
                AgentEvent::ToolCall {
                    name: "bash".into(),
                    arguments: "ls".into(),
                    call_id: None,
                },
                "ToolCall",
                json!({"name": "bash", "arguments": "ls", "call_id": null}),
            ),
            (
                AgentEvent::ToolResult {
                    is_error: true,
                    content: "no".into(),
                    images: vec![],
                    call_id: None,
                },
                "ToolResult",
                json!({"is_error": true, "content": "no", "call_id": null}),
            ),
            (
                AgentEvent::GoalUpdated {
                    goal: Some(goal.clone()),
                },
                "GoalUpdated",
                json!({ "goal": goal }),
            ),
            (
                AgentEvent::GoalUpdated { goal: None },
                "GoalUpdated",
                json!({ "goal": null }),
            ),
            // GoalContinuation frames carry the live continuation object
            // itself (never a wrapper), in every lifecycle state that can be
            // streamed live — including `waiting` beside the persisted-armed
            // state and a terminal stopped reason/balance.
            (
                AgentEvent::GoalContinuation {
                    continuation: crate::agent::GoalContinuation {
                        state: crate::agent::GoalContinuationState::Waiting,
                        unit: Some(crate::agent::GoalContinuationUnit::Tokens),
                        total: Some(9000),
                        remaining: Some(4000),
                        reason: None,
                    },
                },
                "GoalContinuation",
                json!({
                    "state": "waiting",
                    "unit": "tokens",
                    "total": 9000,
                    "remaining": 4000,
                    "reason": null
                }),
            ),
            (
                AgentEvent::GoalContinuation {
                    continuation: crate::agent::GoalContinuation {
                        state: crate::agent::GoalContinuationState::Stopped,
                        unit: Some(crate::agent::GoalContinuationUnit::Turns),
                        total: Some(3),
                        remaining: Some(2),
                        reason: Some("turn limit reached".into()),
                    },
                },
                "GoalContinuation",
                json!({
                    "state": "stopped",
                    "unit": "turns",
                    "total": 3,
                    "remaining": 2,
                    "reason": "turn limit reached"
                }),
            ),
        ];
        for (event, name, payload) in cases {
            let text = event_to_text(live_event(event).unwrap()).await;
            assert!(
                text.contains(&format!("event: {name}")),
                "frame for {name} must carry the CamelCase event name:\n{text}"
            );
            let payload_text = payload.to_string();
            assert!(
                text.contains(&payload_text),
                "frame for {name} must carry the flat payload {payload_text}:\n{text}"
            );
        }
        // Status frames: the frontend reads `JSON.parse(data).status`.
        let text = event_to_text(status_event(&SessionStatus::Busy, &[]).unwrap()).await;
        assert!(text.contains("event: status"), "{text}");
        assert!(
            text.contains(r#"{"status":"Busy","pending_questions":[]}"#),
            "{text}"
        );
    }

    /// The `task_meta` field mapping: bash output becomes lossy UTF-8
    /// truncated at `TASK_OUTPUT_LIMIT` chars, and delegate display metadata
    /// is flattened into `background`, `workspace`, `subagent_session_id`
    /// and `resume` (all empty for non-delegate tasks). `owner_session` comes
    /// straight from `BackgroundTaskInfo`; `None` falls back to the listing
    /// `session_id` so the frontend always has an initiator id.
    #[test]
    fn task_meta_maps_fields_and_truncates_output() {
        let long = task_meta(
            "web-x",
            BackgroundTaskInfo {
                id: 7,
                label: "big".into(),
                full_command: Some("yes".into()),
                role: Some("coder".into()),
                kind: "bash".into(),
                output: vec![b'a'; 5000],
                display_meta: None,
                owner_session: None,
                started_at_ms: None,
            },
        );
        assert_eq!(long.session_id, "web-x");
        assert_eq!(long.id, 7);
        assert_eq!(long.label, "big");
        assert_eq!(long.full_command.as_deref(), Some("yes"));
        assert_eq!(long.role.as_deref(), Some("coder"));
        assert_eq!(long.kind, "bash");
        assert_eq!(
            long.output.chars().count(),
            crate::session_store::TASK_OUTPUT_LIMIT
        );
        assert!(!long.background, "non-delegate tasks have no display meta");
        assert_eq!(long.workspace, None);
        assert_eq!(long.subagent_session_id, None);
        assert_eq!(long.resume, None);
        assert_eq!(
            long.owner_session.as_deref(),
            Some("web-x"),
            "unknown owner falls back to the listing session id"
        );
        // Invalid UTF-8 becomes the lossy replacement character; short
        // output passes through untruncated.
        let lossy = task_meta(
            "web-x",
            BackgroundTaskInfo {
                id: 8,
                label: "bytes".into(),
                full_command: None,
                role: None,
                kind: "bash".into(),
                output: vec![0xff, 0xfe],
                display_meta: None,
                owner_session: None,
                started_at_ms: None,
            },
        );
        assert_eq!(lossy.output, "\u{FFFD}\u{FFFD}");
        // Delegate display metadata is flattened into background + workspace
        // and the subagent session id passes through for direct jumps.
        let delegate = task_meta(
            "web-y",
            BackgroundTaskInfo {
                id: 9,
                label: "d".into(),
                full_command: None,
                role: None,
                kind: "delegate".into(),
                output: Vec::new(),
                display_meta: Some(TaskDisplayMeta {
                    background: true,
                    workspace: Some("/tmp/w".into()),
                    subagent_session_id: Some("sub-abc".into()),
                    resume: Some("sub-resume-1".into()),
                }),
                owner_session: None,
                started_at_ms: None,
            },
        );
        assert_eq!(delegate.kind, "delegate");
        assert!(delegate.background);
        assert_eq!(delegate.workspace.as_deref(), Some("/tmp/w"));
        assert_eq!(delegate.subagent_session_id.as_deref(), Some("sub-abc"));
        assert_eq!(delegate.resume.as_deref(), Some("sub-resume-1"));
        // A subagent's bash task carries its own session id as the owner,
        // which wins over the registry owner (`session_id`).
        let subagent_bash = task_meta(
            "web-parent",
            BackgroundTaskInfo {
                id: 10,
                label: "build".into(),
                full_command: Some("cargo build".into()),
                role: None,
                kind: "bash".into(),
                output: Vec::new(),
                display_meta: None,
                owner_session: Some("sub-xyz".into()),
                started_at_ms: None,
            },
        );
        assert_eq!(
            subagent_bash.owner_session.as_deref(),
            Some("sub-xyz"),
            "subagent bash task exposes its own session as the initiator"
        );
    }

    /// `GET /api/tasks` on an empty registry (and on sessions with no
    /// running tasks) returns an empty list.
    #[tokio::test]
    async fn list_tasks_empty_registry_returns_empty_list() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let state = test_app_state("sekrit");
        // One live session, no running tasks.
        let (id, session, _commands) = live_session("web-idle");
        state.registry.insert(id, session);
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/tasks")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            serde_json::json!([])
        );
    }

    /// `GET /api/tasks/finished` — with the JSONL meta store (test
    /// default) there is no `session_entries` table, so the endpoint
    /// returns an empty list instead of erroring. On Greptime/SQLite it
    /// reads the durable `background_completion` rows newest-first (the
    /// store-level query is covered by
    /// `finished_tasks_reads_background_completion_entries_newest_first`).
    #[tokio::test]
    async fn finished_tasks_endpoint_returns_list_with_jsonl_meta_store() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let state = test_app_state("sekrit");
        let (id, session, _commands) = live_session("web-idle");
        state.registry.insert(id, session);
        let app = router(state);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/tasks/finished")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            serde_json::json!([])
        );

        // The live /api/tasks endpoint is unchanged (still registry-backed).
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/tasks")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// DELETE on `/api/sessions/{id}/tasks/{task_id}` returns 404 for an
    /// unknown session and for a known session with no such task.
    #[tokio::test]
    async fn cancel_task_404_for_unknown_session_and_unknown_task() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let state = test_app_state("sekrit");
        let (id, session, _commands) = live_session("web-cancel");
        state.registry.insert(id.clone(), session);
        let app = router(state);
        let status = |uri: String| async {
            let app = app.clone();
            app.oneshot(
                Request::builder()
                    .uri(uri)
                    .method("DELETE")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
        };
        assert_eq!(
            status("/api/sessions/ghost/tasks/1".to_owned()).await,
            StatusCode::NOT_FOUND,
            "unknown session must 404"
        );
        assert_eq!(
            status(format!("/api/sessions/{id}/tasks/42")).await,
            StatusCode::NOT_FOUND,
            "unknown task id must 404"
        );
    }

    /// `GET /api/sessions/{id}/tasks/{task_id}/output` serves the full
    /// captured output of a running bash task as text/plain with
    /// `Cache-Control: no-store` (the global API middleware upgrades the
    /// handler's `no-cache`; proving it is the full spool, not the
    /// 16 KiB tail `/api/tasks` serves), and 404s for unknown sessions,
    /// subagent sessions (no registry of their own), unknown task ids, and
    /// delegate tasks (no output spool).
    #[tokio::test]
    async fn task_output_serves_full_output_and_404s() {
        use axum::body::Body;
        use axum::http::Request;
        use std::time::Duration;
        use tower::util::ServiceExt;

        let state = test_app_state("sekrit");
        let (id, session, _rx) = live_session_with_background_sender("web-out");
        state.registry.insert(id.clone(), session.clone());
        let app = router(state);

        // Unknown session → 404.
        let ghost = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/ghost/tasks/1/output")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ghost.status(), StatusCode::NOT_FOUND);

        // A live bash task printing 100 KB (well past the 16 KiB tail
        // slot) and staying alive while we poll.
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        session
            .background
            .start(
                workspace,
                "head -c 100000 /dev/zero | tr '\\0' a; printf '\\nend\\n'; sleep 30".to_string(),
                false,
            )
            .expect("bash background task starts");
        let uri = format!("/api/sessions/{id}/tasks/1/output");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let (headers, body) = loop {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(&uri)
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if response.status() == StatusCode::OK {
                let headers = response.headers().clone();
                let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
                    .await
                    .unwrap();
                if String::from_utf8_lossy(&bytes).ends_with("\nend\n") {
                    break (headers, bytes);
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "full task output never became available"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store"),
            "polling endpoint must not be cached (global API middleware upgrades the handler's no-cache to no-store)"
        );
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/plain; charset=utf-8")
        );
        let text = String::from_utf8_lossy(&body);
        assert_eq!(text.len(), 100_005, "full output, not the 16 KiB tail");
        assert!(text.starts_with("aaaaa"), "NUL bytes become 'a'");
        assert!(text.ends_with("\nend\n"), "tail marker intact");

        // Unknown task id in a known session → 404.
        let unknown = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/tasks/999/output"))
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

        // A delegate task (no output spool) → 404.
        session
            .background
            .spawn_with_id(
                "delegate task".into(),
                None,
                None,
                None,
                crate::tools::new_exit_slot(),
                |_| {},
                || async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    "done".into()
                },
            )
            .expect("delegate background task starts");
        let delegate = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/tasks/2/output"))
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(delegate.status(), StatusCode::NOT_FOUND);

        // A subagent session id → 404 (its tasks live in the parent
        // session's registry).
        let (handle, _emitter, _commands) = crate::runner::session_test_channel();
        let entry = Arc::new(crate::delegate::SessionEntry {
            handle,
            model: "sub-model".into(),
            role: None,
            cwd: "/tmp".into(),
            session_id: "sub-out".into(),
            context_window: None,
            store: SessionStore::Jsonl,
            local_permit: None,
        });
        session.sessions.insert(7, entry);
        let subagent = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/sub-out/tasks/1/output")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(subagent.status(), StatusCode::NOT_FOUND);

        // Clean up the running tasks so the test leaks no processes.
        session
            .background
            .cancel_with_source(1, crate::agent::CancellationSource::System);
        session
            .background
            .cancel_with_source(2, crate::agent::CancellationSource::System);
    }

    /// `?offset=` slices the same spool: `x-spool-offset` reports the
    /// clamped start, `x-spool-total` the spool size (the frontend's next
    /// byte cursor), and `x-spool-truncated` stays `"false"` while the
    /// keep-first cap is not hit. `offset == total` and beyond serve an
    /// empty body with the total unchanged.
    #[tokio::test]
    async fn task_output_offset_serves_delta_with_spool_headers() {
        use axum::body::Body;
        use axum::http::Request;
        use std::time::Duration;
        use tower::util::ServiceExt;

        async fn fetch(app: &Router, uri: &str) -> (StatusCode, header::HeaderMap, String) {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            (
                status,
                headers,
                String::from_utf8_lossy(&bytes).into_owned(),
            )
        }

        let state = test_app_state("sekrit");
        let (id, session, _rx) = live_session_with_background_sender("web-offset");
        state.registry.insert(id.clone(), session.clone());
        let app = router(state);

        // A live bash task writing 10 known bytes and staying alive: a
        // finished task leaves the registry, so its spool would 404.
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        session
            .background
            .start(
                workspace,
                "printf 'abcdefghij'; sleep 30".to_string(),
                false,
            )
            .expect("bash background task starts");
        let uri = format!("/api/sessions/{id}/tasks/1/output");

        // Full fetch (no offset) until the 10 bytes have landed.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (status, headers, body) = fetch(&app, &uri).await;
            if status == StatusCode::OK && body == "abcdefghij" {
                assert_eq!(headers.get("x-spool-offset").unwrap(), "0");
                assert_eq!(headers.get("x-spool-total").unwrap(), "10");
                assert_eq!(headers.get("x-spool-truncated").unwrap(), "false");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "task output never became complete (status {status}, body {body:?})"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // `?offset=0` is the full output again, with an explicit start.
        let (status, headers, body) = fetch(&app, &format!("{uri}?offset=0")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "abcdefghij", "offset 0 must serve the full spool");
        assert_eq!(headers.get("x-spool-offset").unwrap(), "0");
        assert_eq!(headers.get("x-spool-total").unwrap(), "10");

        // A middle offset serves exactly the delta.
        let (status, headers, body) = fetch(&app, &format!("{uri}?offset=4")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "efghij");
        assert_eq!(headers.get("x-spool-offset").unwrap(), "4");
        assert_eq!(headers.get("x-spool-total").unwrap(), "10");

        // offset == total: nothing new, total unchanged.
        let (status, headers, body) = fetch(&app, &format!("{uri}?offset=10")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "", "offset == total must serve nothing new");
        assert_eq!(headers.get("x-spool-offset").unwrap(), "10");
        assert_eq!(headers.get("x-spool-total").unwrap(), "10");

        // offset past total: clamped to total, still empty.
        let (status, headers, body) = fetch(&app, &format!("{uri}?offset=999")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "");
        assert_eq!(headers.get("x-spool-offset").unwrap(), "10");
        assert_eq!(headers.get("x-spool-total").unwrap(), "10");

        // Clean up the running task so the test leaks no process.
        session
            .background
            .cancel_with_source(1, crate::agent::CancellationSource::System);
    }

    #[tokio::test]
    async fn pet_endpoints_report_config_and_serve_only_allowed_sheet() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let sheet = temp.path().join("maid.webp");
        std::fs::write(&sheet, b"fake-webp").unwrap();
        let config: crate::config::Config = toml::from_str(&format!(
            "[pet]\nspritesheet = {:?}\nsprite_cols = 8\nsprite_rows = 11\nframe_width = 192\nframe_height = 208\nidle_row = 3\nidle_frames = 5\nloop_ms = 1200\n",
            sheet
        ))
        .unwrap();
        let mut state = test_app_state("sekrit");
        Arc::get_mut(&mut state).unwrap().factory =
            crate::session_factory::SessionFactory::test_factory_with_config(
                temp.path().to_path_buf(),
                Some(config),
            );
        let app = router(state);

        let runtime = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/pet/config")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(runtime.status(), StatusCode::OK);
        let body = axum::body::to_bytes(runtime.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "enabled": true, "cols": 8, "rows": 11,
                "frame_width": 192, "frame_height": 208,
                "idle_row": 3, "idle_frames": 5, "loop_ms": 1200
            })
        );

        let sprite = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/pet/sprite?token=sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sprite.status(), StatusCode::OK);
        assert_eq!(
            sprite.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/webp"
        );
        assert_eq!(
            &axum::body::to_bytes(sprite.into_body(), 1024)
                .await
                .unwrap()[..],
            b"fake-webp"
        );
        let unauthorized = app
            .oneshot(
                Request::builder()
                    .uri("/api/pet/sprite")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let unset = router(test_app_state("sekrit"));
        let response = unset
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/pet/sprite?token=sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let runtime = unset
            .oneshot(
                Request::builder()
                    .uri("/api/pet/config?token=sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(runtime.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["enabled"], false);
    }

    #[tokio::test]
    async fn pet_endpoint_defaults_to_first_full_row_idle() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let sheet = temp.path().join("maid.webp");
        std::fs::write(&sheet, b"fake-webp").unwrap();
        let config: crate::config::Config = toml::from_str(&format!(
            "[pet]\nspritesheet = {:?}\nsprite_cols = 8\nsprite_rows = 11\n",
            sheet
        ))
        .unwrap();
        let mut state = test_app_state("sekrit");
        Arc::get_mut(&mut state).unwrap().factory =
            crate::session_factory::SessionFactory::test_factory_with_config(
                temp.path().to_path_buf(),
                Some(config),
            );

        let runtime = router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/pet/config")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(runtime.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["idle_row"], 0);
        assert_eq!(value["idle_frames"], 6);
        assert_eq!(value["loop_ms"], 1200);
    }

    #[tokio::test]
    async fn pet_endpoint_clamps_idle_values_to_sheet_grid() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        async fn get(toml_body: String) -> serde_json::Value {
            let temp = tempfile::tempdir().unwrap();
            let sheet = temp.path().join("maid.webp");
            std::fs::write(&sheet, b"fake-webp").unwrap();
            let config: crate::config::Config =
                toml::from_str(&format!("[pet]\nspritesheet = {:?}\n{toml_body}", sheet)).unwrap();
            let mut state = test_app_state("sekrit");
            Arc::get_mut(&mut state).unwrap().factory =
                crate::session_factory::SessionFactory::test_factory_with_config(
                    temp.path().to_path_buf(),
                    Some(config),
                );
            let runtime = router(state)
                .oneshot(
                    Request::builder()
                        .uri("/api/pet/config")
                        .header(header::AUTHORIZATION, "Bearer sekrit")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let body = axum::body::to_bytes(runtime.into_body(), 1024 * 1024)
                .await
                .unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        for (toml_body, idle_row, idle_frames, cols, rows) in [
            // idle_row beyond the grid clamps to the last row; idle_frames
            // beyond cols clamps to cols.
            (
                "sprite_cols = 4\nsprite_rows = 3\nidle_row = 9\nidle_frames = 7\n",
                2,
                4,
                4,
                3,
            ),
            // idle_frames = 0 clamps up to 1; single-cell grid stays safe.
            (
                "sprite_cols = 1\nsprite_rows = 1\nidle_row = 5\nidle_frames = 0\n",
                0,
                1,
                1,
                1,
            ),
            // Degenerate 0x0 grid normalizes to 1x1 before any rows - 1 math.
            (
                "sprite_cols = 0\nsprite_rows = 0\nidle_row = 2\nidle_frames = 3\n",
                0,
                1,
                1,
                1,
            ),
            // In-range values pass through untouched.
            (
                "sprite_cols = 8\nsprite_rows = 11\nidle_row = 4\nidle_frames = 3\n",
                4,
                3,
                8,
                11,
            ),
        ] {
            let value = get(toml_body.to_owned()).await;
            assert_eq!(
                (
                    value["idle_row"].as_u64().unwrap(),
                    value["idle_frames"].as_u64().unwrap(),
                    value["cols"].as_u64().unwrap(),
                    value["rows"].as_u64().unwrap()
                ),
                (idle_row, idle_frames, cols, rows),
                "case: {toml_body}"
            );
        }
    }

    #[tokio::test]
    async fn pet_sprite_rejects_extension_and_size_cap() {
        use axum::http::Request;
        use tower::util::ServiceExt;

        for (name, bytes) in [
            ("maid.svg", vec![b'x'; 10]),
            ("maid.png", vec![b'x'; PET_SPRITE_MAX_BYTES as usize + 1]),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let sheet = temp.path().join(name);
            std::fs::write(&sheet, bytes).unwrap();
            let config: crate::config::Config =
                toml::from_str(&format!("[pet]\nspritesheet = {:?}\n", sheet)).unwrap();
            let mut state = test_app_state("sekrit");
            Arc::get_mut(&mut state).unwrap().factory =
                crate::session_factory::SessionFactory::test_factory_with_config(
                    temp.path().to_path_buf(),
                    Some(config),
                );
            let response = router(state)
                .oneshot(
                    Request::builder()
                        .uri("/api/pet/sprite?token=sekrit")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{name}");
        }
    }

    /// `GET /api/images/{hash}`：内容寻址图片存取。测试用临时目录构造
    /// image store——`image_store_dir()` 读 `XDG_STATE_HOME` 环境变量，
    /// 测试把它指向临时目录（roles/tests.rs 同款 unsafe set_var 惯例；
    /// 与同样改该变量的 prompt 图片测试共用 [`IMAGE_STORE_ENV_LOCK`] 串行），
    /// 再按 `store_image_bytes` 的布局（`<xdg>/e-agent/images/<hash>`）写入图片字节。
    #[tokio::test]
    async fn serve_image_serves_stored_bytes_and_validates_hash() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let _env_lock = IMAGE_STORE_ENV_LOCK.lock().await;
        let dir =
            std::env::temp_dir().join(format!("e-agent-server-images-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = dir.join("e-agent/images");
        std::fs::create_dir_all(&store).unwrap();
        unsafe { std::env::set_var("XDG_STATE_HOME", &dir) };

        let bytes = b"fake-png-bytes";
        let hash = crate::agent::image_sha256(bytes);
        std::fs::write(store.join(&hash), bytes).unwrap();

        let app = router(test_app_state("sekrit"));

        // 无 token → 401（require_auth 对图片端点同样生效）。
        let noauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/images/{hash}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(noauth.status(), StatusCode::UNAUTHORIZED);

        // 文件存在：200 + 白名单 mime + 字节内容（?token= 供 <img> 使用）。
        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/images/{hash}?mime=image/png&token=sekrit"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(
            ok.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("image/png")
        );
        let body = axum::body::to_bytes(ok.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], bytes);

        // 白名单之外的 mime → octet-stream 兜底（header 注入面为零）。
        let odd = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/images/{hash}?mime=text/html&token=sekrit"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(odd.status(), StatusCode::OK);
        assert_eq!(
            odd.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/octet-stream")
        );

        // 非法 hash 格式（非 64 位小写 hex，含路径穿越串）→ 400：直接调
        // handler 验证校验逻辑，不经 URL 规范化（`..` 段在真实请求里会被
        // 路由层先行处理，这里只关心 hash 校验本身）。
        let bad_hashes: [String; 6] = [
            String::new(),
            "abc".into(),
            "deadbeef".into(),
            "a".repeat(63),
            "A".repeat(64),
            "../etc/passwd".into(),
        ];
        for bad in bad_hashes {
            let result = serve_image(Path(bad.clone()), Query(ImageParams { mime: None })).await;
            let Err((status, _)) = result else {
                panic!("hash {bad:?} must be rejected");
            };
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "hash {bad:?} must be rejected"
            );
        }

        // 合法格式（64 位小写 hex）但文件不存在 → 404。
        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/images/{}?token=sekrit", "0".repeat(64)))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        unsafe { std::env::remove_var("XDG_STATE_HOME") };
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `GET /api/tasks` lists running bash and delegate tasks across
    /// sessions with the wire fields (sorted by `(session_id, id)`), and
    /// DELETE on `/api/sessions/{id}/tasks/{task_id}` cancels one (204, then
    /// the task is gone; a second cancel 404s).
    #[tokio::test]
    async fn list_tasks_and_cancel_running_tasks() {
        use axum::body::Body;
        use axum::http::Request;
        use std::time::Duration;
        use tower::util::ServiceExt;

        let state = test_app_state("sekrit");
        let (id_a, session_a, mut rx_a) = live_session_with_background_sender("web-a");
        let (id_b, session_b, _rx_b) = live_session_with_background_sender("web-b");
        state.registry.insert(id_a.clone(), session_a.clone());
        state.registry.insert(id_b.clone(), session_b.clone());

        // A real background bash task. The test registry is sender-equipped
        // and sandbox-less; the command outlives the assertions (30s) so
        // `running()` stays stable, and the test cancels it before exiting.
        let workspace = crate::workspace::Workspace::new(std::env::temp_dir()).unwrap();
        session_a
            .background
            .start(workspace.clone(), "sleep 30".to_string(), false)
            .expect("bash background task starts");
        // A delegate task with display metadata (background + workspace).
        session_b
            .background
            .spawn_with_id(
                "delegate task".into(),
                Some("coder".into()),
                None,
                Some(TaskDisplayMeta {
                    background: true,
                    workspace: Some("/tmp/dw".into()),
                    subagent_session_id: None,
                    resume: None,
                }),
                crate::tools::new_exit_slot(),
                |_| {},
                || async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    "done".into()
                },
            )
            .expect("delegate background task starts");

        let app = router(state);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/tasks")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let tasks: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            tasks.len(),
            2,
            "one bash + one delegate task across two sessions: {tasks:?}"
        );
        // Sorted by (session_id, id): web-a before web-b.
        assert_eq!(tasks[0]["session_id"], "web-a");
        assert_eq!(tasks[1]["session_id"], "web-b");
        let bash = &tasks[0];
        assert_eq!(bash["id"], 1);
        assert_eq!(bash["kind"], "bash");
        assert_eq!(bash["label"], "sleep 30");
        assert_eq!(bash["full_command"], "sleep 30");
        assert_eq!(bash["output"], "");
        assert_eq!(bash["background"], false);
        assert_eq!(bash["workspace"], serde_json::Value::Null);
        assert_eq!(
            bash["owner_session"], "web-a",
            "unknown owner falls back to the registry session id"
        );
        let delegate = &tasks[1];
        assert_eq!(delegate["id"], 1);
        assert_eq!(delegate["kind"], "delegate");
        assert_eq!(delegate["label"], "delegate task");
        assert_eq!(delegate["full_command"], serde_json::Value::Null);
        assert_eq!(delegate["role"], "coder");
        assert_eq!(delegate["background"], true);
        assert_eq!(delegate["workspace"], "/tmp/dw");
        assert_eq!(delegate["resume"], serde_json::Value::Null);
        assert_eq!(
            delegate["owner_session"], "web-b",
            "delegate tasks have no separate owner; falls back to the parent session"
        );

        // A subagent's bash task carries its own session id as the owner:
        // the wire exposes it (the registry owner stays the parent). The
        // test registry's own sender is not reachable (private field on an
        // Arc), so pass a placeholder — the task is cancelled before it
        // completes, and completion delivery is not under test here.
        let (spare_tx, _spare_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::agent::AgentEvent>();
        session_a
            .background
            .start_with_sender(
                workspace,
                "sleep 30".to_string(),
                false,
                Some(spare_tx),
                None,
                Some("sub-a1".into()),
                None,
            )
            .expect("subagent bash background task starts");
        let subagent_bash = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/tasks")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(subagent_bash.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let tasks: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        let owned = tasks
            .iter()
            .find(|task| task["id"] == 2 && task["session_id"] == "web-a")
            .expect("subagent-owned bash task is listed");
        assert_eq!(owned["kind"], "bash");
        assert_eq!(owned["session_id"], "web-a", "registry owner is the parent");
        assert_eq!(
            owned["owner_session"], "sub-a1",
            "initiator is the subagent"
        );
        // Cancel the subagent-owned task so the later `running().is_empty()`
        // assertion (after cancelling task 1) stays exact.
        session_a
            .background
            .cancel_with_source(2, crate::agent::CancellationSource::System);

        // Cancel the bash task via the endpoint: 204, task gone, and a
        // second cancel 404s.
        let cancel = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id_a}/tasks/1"))
                    .method("DELETE")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cancel.status(), StatusCode::NO_CONTENT);
        assert!(matches!(
            rx_a.recv().await,
            Some(AgentEvent::BackgroundCompleted {
                id: 1,
                cancellation_source: Some(CancellationSource::User),
                ..
            })
        ));
        assert!(
            session_a.background.running().is_empty(),
            "bash task must be cancelled"
        );
        let cancel_twice = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id_a}/tasks/1"))
                    .method("DELETE")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cancel_twice.status(), StatusCode::NOT_FOUND);

        // Clean up the delegate task too (it is still registered).
        assert!(
            session_b
                .background
                .cancel_with_source(1, crate::agent::CancellationSource::System)
                .is_some(),
            "delegate task is cancelled"
        );
    }

    #[tokio::test]
    async fn web_factory_build_conflicts_with_delegate_resume_on_same_target() {
        let temp = tempfile::tempdir().unwrap();
        let factory =
            crate::session_factory::SessionFactory::test_factory(temp.path().to_path_buf());
        let built = factory
            .build(
                "web-target",
                None,
                None,
                IdlePolicy::WaitForInput,
                crate::session_factory::UnfinishedPolicy::Consume,
            )
            .await
            .unwrap();
        let registry = factory.local_sessions();
        let mut delegate = crate::delegate::Delegate::new(
            factory.main_model(),
            factory.workspace().clone(),
            crate::tools::builtins(
                factory.workspace().clone(),
                SandboxPolicy::fixed(None),
                false,
                None,
            )
            .1,
        )
        .persist_sessions(temp.path().to_path_buf())
        .with_persist_store(crate::config::SessionBackend::Jsonl)
        .with_local_sessions(registry);
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        delegate.set_event_sender(sender);
        let error = delegate
            .execute(serde_json::json!({
                "task": "resume",
                "resume": "web-target",
                "workspace": temp.path().to_str().unwrap()
            }))
            .await
            .unwrap_err();
        assert!(error.contains("already live locally"), "{error}");
        drop(built);
        assert!(
            factory
                .local_sessions()
                .reserve(factory.local_session_key("web-target"))
                .is_ok()
        );
    }

    #[tokio::test]
    async fn live_main_id_conflicts_with_delegate_resume() {
        let temp = tempfile::tempdir().unwrap();
        let factory =
            crate::session_factory::SessionFactory::test_factory(temp.path().to_path_buf());
        let built = factory
            .build(
                "main-live",
                None,
                None,
                IdlePolicy::WaitForInput,
                crate::session_factory::UnfinishedPolicy::Consume,
            )
            .await
            .unwrap();
        let mut delegate = crate::delegate::Delegate::new(
            factory.main_model(),
            factory.workspace().clone(),
            crate::tools::builtins(
                factory.workspace().clone(),
                SandboxPolicy::fixed(None),
                false,
                None,
            )
            .1,
        )
        .persist_sessions(temp.path().to_path_buf())
        .with_persist_store(crate::config::SessionBackend::Jsonl)
        .with_local_sessions(factory.local_sessions());
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        delegate.set_event_sender(sender);
        let error = delegate
            .execute(serde_json::json!({
                "task": "resume",
                "resume": "main-live",
                "workspace": temp.path().to_str().unwrap()
            }))
            .await
            .unwrap_err();
        assert!(error.contains("already live locally"), "{error}");
        drop(built);
    }

    /// A live session whose command channel this test drives: `answer` is what
    /// the session's (fake) watcher replies to a wake.
    fn live_session_answering(
        state: &Arc<AppState>,
        id: &str,
        answer: Option<crate::ref_watch::Wake>,
    ) {
        let (handle, _emitter, mut commands) = crate::runner::session_test_channel();
        tokio::spawn(async move {
            if let Some(crate::runner::SessionCommand::WatchRefs { reply }) = commands.recv().await
            {
                // A failed send just means the endpoint hung up.
                let _ = reply.send(answer);
            }
        });
        state
            .registry
            .insert(id.to_owned(), live_session_with_handle(handle));
    }

    fn jsonl_app_state(token: &str) -> Arc<AppState> {
        Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(std::env::temp_dir()),
            registry: Arc::new(SessionRegistry::default()),
            token: token.to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: Arc::default(),
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        })
    }

    async fn wake_refs(state: Arc<AppState>, id: &str) -> (StatusCode, serde_json::Value) {
        use tower::util::ServiceExt;
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/refs/watch"))
                    .method("POST")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let view = serde_json::from_slice(&body)
            .unwrap_or_else(|_| serde_json::json!({ "raw": String::from_utf8_lossy(&body) }));
        (status, view)
    }

    /// `POST /api/sessions/{id}/refs/watch` on an id that is not live: a clear
    /// 409 with a JSON error — never a panic and never a 500.
    #[tokio::test]
    async fn refs_watch_reports_409_for_a_session_that_is_not_live() {
        let state = jsonl_app_state("sekrit");
        let (status, view) = wake_refs(state, "not-live").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            view["error"], "session not-live is not live",
            "the 409 explains itself: {view}"
        );

        // No bearer token: the same route is behind the same auth as the
        // other refs endpoints.
        use tower::util::ServiceExt;
        let response = router(jsonl_app_state("sekrit"))
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/not-live/refs/watch")
                    .method("POST")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// A live session with no watcher (a subagent, or one that never started
    /// one) has nothing to wake: 409, not a hollow 202.
    #[tokio::test]
    async fn refs_watch_reports_409_when_the_session_has_no_watcher() {
        let state = jsonl_app_state("sekrit");
        live_session_answering(&state, "no-watcher", None);
        let (status, view) = wake_refs(state, "no-watcher").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(view["error"], "session no-watcher has no ref watcher");
    }

    /// The three states a wake can report, in one small JSON object — and no
    /// new field on the status payload.
    #[tokio::test]
    async fn refs_watch_reports_woken_nothing_and_the_rate_limit() {
        let state = jsonl_app_state("sekrit");
        live_session_answering(&state, "woken", Some(crate::ref_watch::Wake::Polled));
        live_session_answering(&state, "nothing", Some(crate::ref_watch::Wake::Nothing));
        live_session_answering(
            &state,
            "limited",
            Some(crate::ref_watch::Wake::RateLimited {
                until: Some(1_800_000_000),
            }),
        );
        let (status, view) = wake_refs(state.clone(), "woken").await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(view, serde_json::json!({ "state": "woken" }));
        let (status, view) = wake_refs(state.clone(), "nothing").await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(view, serde_json::json!({ "state": "nothing" }));
        let (status, view) = wake_refs(state, "limited").await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "a rate limit is a state, not an error"
        );
        assert_eq!(
            view,
            serde_json::json!({ "state": "rate-limited", "until": 1_800_000_000 })
        );
    }

    // ---- GET /api/sessions historical-list cache ----

    /// One historical metadata row for the cache tests.
    fn history_meta(id: &str) -> crate::session_store::SessionMeta {
        crate::session_store::SessionMeta {
            session_id: id.to_owned(),
            created_at: chrono::DateTime::from_timestamp(1_700_000_000, 0)
                .unwrap()
                .naive_utc(),
            last_active_at: chrono::DateTime::from_timestamp(1_700_000_100, 0)
                .unwrap()
                .naive_utc(),
            model: Some("test-model".to_owned()),
            role: None,
            entry_count: 1,
            parent_session_id: None,
            parent_task_id: None,
            title: None,
            pinned: None,
            archived: None,
            acp_session_id: None,
            writer: None,
            label: None,
        }
    }

    fn test_cache_key(root: &str, filtered: bool, live_hash: u64) -> ListMetaCacheKey {
        ListMetaCacheKey {
            backend: SessionBackend::Jsonl,
            root: PathBuf::from(root),
            sidebar_filtered: filtered,
            live_ids_hash: live_hash,
        }
    }

    /// One authed `GET /api/sessions` on a fresh router clone.
    async fn get_sessions(app: &Router, uri: &str) -> Vec<u8> {
        use axum::http::Request;
        use tower::util::ServiceExt;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec()
    }

    fn listed_ids(body: &[u8]) -> Vec<String> {
        let mut rows: Vec<SessionMeta> = serde_json::from_slice(body).unwrap();
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        rows.into_iter().map(|row| row.id).collect()
    }

    #[tokio::test]
    async fn list_meta_cache_hits_inside_the_ttl_and_refetches_after() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = ListMetaCache::default();
        let key = test_cache_key("/ws", false, 0);
        let base = std::time::Instant::now();
        let calls = AtomicUsize::new(0);
        let fetch = || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok((vec![history_meta("cached")], ListMetaDiagnostics::default())) }
        };

        let (first, first_diagnostics) = list_meta_cached(&cache, &key, base, 9, &fetch)
            .await
            .unwrap();
        assert_eq!(first_diagnostics.cache, LIST_META_CACHE_MISS);
        let (second, second_diagnostics) = list_meta_cached(
            &cache,
            &key,
            base + LIST_META_CACHE_TTL - std::time::Duration::from_millis(1),
            9,
            &fetch,
        )
        .await
        .unwrap();
        assert_eq!(second_diagnostics.cache, LIST_META_CACHE_HIT);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "two identical reads inside the TTL are one backend query"
        );
        assert_eq!(second[0].session_id, first[0].session_id);

        let (_, third_diagnostics) =
            list_meta_cached(&cache, &key, base + LIST_META_CACHE_TTL, 9, &fetch)
                .await
                .unwrap();
        assert_eq!(third_diagnostics.cache, LIST_META_CACHE_MISS);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "at the TTL boundary the backend is read again"
        );
    }

    #[tokio::test]
    async fn list_meta_cache_treats_a_newer_meta_epoch_as_a_miss() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = ListMetaCache::default();
        let key = test_cache_key("/ws", false, 0);
        let now = std::time::Instant::now();
        let calls = AtomicUsize::new(0);
        let fetch = || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok((vec![history_meta("row")], ListMetaDiagnostics::default())) }
        };
        list_meta_cached(&cache, &key, now, 4, &fetch)
            .await
            .unwrap();
        let (_, diagnostics) = list_meta_cached(&cache, &key, now, 5, &fetch)
            .await
            .unwrap();
        assert_eq!(diagnostics.cache, LIST_META_CACHE_MISS);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a metadata write between two reads invalidates the entry"
        );
    }

    #[tokio::test]
    async fn list_meta_cache_separates_same_size_live_id_sets() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = ListMetaCache::default();
        let now = std::time::Instant::now();
        let calls = AtomicUsize::new(0);
        let fetch = || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok((vec![history_meta("row")], ListMetaDiagnostics::default())) }
        };
        let a: HashSet<String> = ["alpha", "beta"]
            .iter()
            .map(|id| (*id).to_owned())
            .collect();
        let b: HashSet<String> = ["alpha", "gamma"]
            .iter()
            .map(|id| (*id).to_owned())
            .collect();
        assert_eq!(a.len(), b.len());
        let key_a = test_cache_key("/ws", true, live_ids_hash(&a));
        let key_b = test_cache_key("/ws", true, live_ids_hash(&b));
        assert_ne!(
            key_a, key_b,
            "same-size live-id sets with different content are different keys"
        );
        list_meta_cached(&cache, &key_a, now, 0, &fetch)
            .await
            .unwrap();
        list_meta_cached(&cache, &key_b, now, 0, &fetch)
            .await
            .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a different sidebar filter is a different cache entry"
        );
    }

    #[test]
    fn live_ids_hash_is_content_addressed_and_order_independent() {
        let a: HashSet<String> = ["alpha", "beta"]
            .iter()
            .map(|id| (*id).to_owned())
            .collect();
        let rebuilt: HashSet<String> = ["beta", "alpha"]
            .iter()
            .map(|id| (*id).to_owned())
            .collect();
        assert_eq!(
            live_ids_hash(&a),
            live_ids_hash(&rebuilt),
            "insertion/iteration order must not change the key"
        );
        let same_size_different: HashSet<String> = ["alpha", "gamma"]
            .iter()
            .map(|id| (*id).to_owned())
            .collect();
        assert_ne!(
            live_ids_hash(&a),
            live_ids_hash(&same_size_different),
            "content, not size, is what the filter answer depends on"
        );
    }

    #[test]
    fn list_meta_cache_keeps_the_entry_from_the_newer_read() {
        let cache = ListMetaCache::default();
        let key = test_cache_key("/ws", false, 0);
        let t0 = std::time::Instant::now();
        let t1 = t0 + std::time::Duration::from_millis(10);
        // The newer read (started later) lands first.
        cache.put(
            key.clone(),
            t1,
            t1,
            0,
            vec![history_meta("new")],
            ListMetaDiagnostics::default(),
        );
        // The older read, which started before it, must not replace it.
        cache.put(
            key.clone(),
            t1,
            t0,
            0,
            vec![history_meta("old")],
            ListMetaDiagnostics::default(),
        );
        let (rows, _) = cache.get(&key, t1, 0).expect("still cached");
        assert_eq!(rows[0].session_id, "new");
    }

    #[test]
    fn list_meta_cache_evicts_least_recently_used_not_first_in() {
        let cache = ListMetaCache::default();
        let now = std::time::Instant::now();
        let keys: Vec<_> = (0..LIST_META_CACHE_CAP)
            .map(|i| test_cache_key("/ws", false, i as u64))
            .collect();
        for key in &keys {
            cache.put(
                key.clone(),
                now,
                now,
                0,
                vec![history_meta("row")],
                ListMetaDiagnostics::default(),
            );
        }
        // Touch the first entry so it becomes the most recently used.
        assert!(cache.get(&keys[0], now, 0).is_some());
        // One more key must evict entry #1, not the touched #0.
        cache.put(
            test_cache_key("/ws", false, 999),
            now,
            now,
            0,
            vec![history_meta("row")],
            ListMetaDiagnostics::default(),
        );
        assert!(cache.get(&keys[0], now, 0).is_some(), "touched entry stays");
        assert!(cache.get(&keys[1], now, 0).is_none(), "coldest entry went");
    }

    #[tokio::test]
    async fn list_meta_cache_hit_reports_no_backend_work() {
        let cache = ListMetaCache::default();
        let key = test_cache_key("/ws", false, 0);
        let now = std::time::Instant::now();
        let fetch = || async {
            let diagnostics = ListMetaDiagnostics {
                query_ms: 42,
                sidecars_seen: 7,
                ..Default::default()
            };
            Ok((vec![history_meta("row")], diagnostics))
        };
        let (_, miss) = list_meta_cached(&cache, &key, now, 0, &fetch)
            .await
            .unwrap();
        assert_eq!(miss.query_ms, 42);
        let (_, hit) = list_meta_cached(&cache, &key, now, 0, &fetch)
            .await
            .unwrap();
        assert_eq!(hit.cache, LIST_META_CACHE_HIT);
        assert_eq!(hit.query_ms, 0, "a hit spent no backend time");
        assert_eq!(hit.sidecars_seen, 0, "a hit opened no sidecars");
    }

    #[tokio::test]
    async fn list_meta_cache_never_caches_a_failed_read() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = ListMetaCache::default();
        let key = test_cache_key("/ws", false, 0);
        let now = std::time::Instant::now();
        let attempts = AtomicUsize::new(0);
        let fetch = || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt == 0 {
                    Err(anyhow!("backend read failed"))
                } else {
                    Ok((
                        vec![history_meta("recovered")],
                        ListMetaDiagnostics::default(),
                    ))
                }
            }
        };
        let failed = list_meta_cached(&cache, &key, now, 0, &fetch).await;
        assert!(failed.is_err(), "the failure reaches the caller");
        let (rows, diagnostics) = list_meta_cached(&cache, &key, now, 0, &fetch)
            .await
            .unwrap();
        assert_eq!(diagnostics.cache, LIST_META_CACHE_MISS);
        assert_eq!(rows[0].session_id, "recovered");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "an errored read is retried, never served as a cached empty list"
        );
    }

    #[test]
    fn list_meta_cache_evicts_the_oldest_entry_at_the_cap() {
        let cache = ListMetaCache::default();
        let now = std::time::Instant::now();
        for i in 0..=LIST_META_CACHE_CAP {
            cache.put(
                test_cache_key("/ws", false, i as u64),
                now,
                now,
                0,
                vec![history_meta(&format!("row-{i}"))],
                ListMetaDiagnostics::default(),
            );
        }
        assert_eq!(cache.entries.lock().unwrap().len(), LIST_META_CACHE_CAP);
        assert!(
            cache
                .get(&test_cache_key("/ws", false, 0), now, 0)
                .is_none(),
            "the oldest insertion is evicted"
        );
        assert!(
            cache
                .get(
                    &test_cache_key("/ws", false, LIST_META_CACHE_CAP as u64),
                    now,
                    0
                )
                .is_some(),
            "the newest insertion stays"
        );
    }

    /// Two identical polls inside the TTL: one backend read, same bytes.
    #[tokio::test]
    async fn list_sessions_repeated_poll_is_one_backend_read_and_identical_rows() {
        for attempt in 0..8 {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().to_path_buf();
            let store = SessionStore::Jsonl;
            for id in ["poll-a", "poll-b"] {
                store
                    .create_meta(&root, id, Some("test-model"), None, None, None, None)
                    .await
                    .unwrap();
            }
            let app = router(rooted_state(
                crate::session_factory::SessionFactory::test_factory(root),
            ));
            let _ = take_list_meta_backend_calls();
            let epoch = crate::session_store::meta_epoch();
            let first = get_sessions(&app, "/api/sessions").await;
            let calls_after_first = take_list_meta_backend_calls();
            let second = get_sessions(&app, "/api/sessions").await;
            let calls_after_second = take_list_meta_backend_calls();
            if crate::session_store::meta_epoch() != epoch {
                // Another test wrote metadata between the polls; that write
                // invalidates the process-wide cache BY DESIGN, so this pair
                // is not a clean observation. Retry with a fresh workspace.
                assert!(attempt < 7, "parallel writes invalidated every attempt");
                continue;
            }
            assert_eq!(calls_after_first, 1, "the cold poll reads the backend once");
            assert_eq!(
                calls_after_second, 0,
                "a poll inside the TTL must not reach the backend"
            );
            assert_eq!(first, second, "the cached answer is byte-identical");
            assert_eq!(listed_ids(&first), ["poll-a", "poll-b"]);
            return;
        }
    }

    /// A metadata write from THIS process is visible on the very next poll.
    #[tokio::test]
    async fn list_sessions_cache_is_invalidated_by_this_processes_metadata_writes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let store = SessionStore::Jsonl;
        store
            .create_meta(
                &root,
                "existing",
                Some("test-model"),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let app = router(rooted_state(
            crate::session_factory::SessionFactory::test_factory(root.clone()),
        ));
        let first = get_sessions(&app, "/api/sessions").await;
        assert_eq!(listed_ids(&first), ["existing"]);

        let epoch_before_create = crate::session_store::meta_epoch();
        store
            .create_meta(&root, "added", Some("test-model"), None, None, None, None)
            .await
            .unwrap();
        assert!(
            crate::session_store::meta_epoch() > epoch_before_create,
            "create_meta bumps the process metadata epoch"
        );
        let epoch_before_title = crate::session_store::meta_epoch();
        store
            .set_title(&root, "existing", Some("renamed"))
            .await
            .unwrap();
        assert!(
            crate::session_store::meta_epoch() > epoch_before_title,
            "set_title bumps the process metadata epoch"
        );

        let second = get_sessions(&app, "/api/sessions").await;
        assert_eq!(
            listed_ids(&second),
            ["added", "existing"],
            "the next poll after a create sees the new row"
        );
        let rows: Vec<SessionMeta> = serde_json::from_slice(&second).unwrap();
        assert_eq!(
            rows.iter()
                .find(|row| row.id == "existing")
                .unwrap()
                .title
                .as_deref(),
            Some("renamed"),
            "the next poll after a rename sees the title"
        );

        store.set_pinned(&root, "added", true).await.unwrap();
        store.set_archived(&root, "added", true).await.unwrap();
        let third = get_sessions(&app, "/api/sessions").await;
        let rows: Vec<SessionMeta> = serde_json::from_slice(&third).unwrap();
        let added = rows.iter().find(|row| row.id == "added").unwrap();
        assert_eq!(added.pinned, Some(true));
        assert_eq!(added.archived, Some(true), "pin/archive writes invalidate");

        // A later write must invalidate too — archive again (the table has no
        // delete: removing a row is not a capability this store has).
        store.set_archived(&root, "existing", true).await.unwrap();
        let fourth = get_sessions(&app, "/api/sessions").await;
        let rows: Vec<SessionMeta> = serde_json::from_slice(&fourth).unwrap();
        assert_eq!(
            rows.iter()
                .find(|row| row.id == "existing")
                .unwrap()
                .archived,
            Some(true),
            "a later metadata write invalidates the cache too"
        );
    }

    /// A degraded read is retried, never cached as an empty list.
    #[tokio::test]
    async fn list_sessions_does_not_cache_a_failed_metadata_read() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let store = SessionStore::Jsonl;
        store
            .create_meta(&root, "good", Some("test-model"), None, None, None, None)
            .await
            .unwrap();
        // The derived session id ("bad.name") is not a valid name, so the
        // sidecar listing read fails and the request degrades to no
        // historical rows.
        let bad = root
            .join(".e-agent")
            .join("sessions")
            .join("bad.name.meta.jsonl");
        std::fs::write(&bad, "{}\n").unwrap();
        let app = router(rooted_state(
            crate::session_factory::SessionFactory::test_factory(root),
        ));
        let degraded = get_sessions(&app, "/api/sessions").await;
        assert_eq!(
            listed_ids(&degraded),
            Vec::<String>::new(),
            "the failed read degrades this request to an empty historical list"
        );
        std::fs::remove_file(&bad).unwrap();
        let recovered = get_sessions(&app, "/api/sessions").await;
        assert_eq!(
            listed_ids(&recovered),
            ["good"],
            "the next request retries the backend and sees the rows"
        );
    }

    /// A different live-id set (same size) is a different cache entry.
    #[tokio::test]
    async fn list_sessions_cache_separates_different_live_id_sets() {
        use crate::delegate::SessionEntry;
        use crate::runner::SessionStatus as Status;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let store = SessionStore::Jsonl;
        store
            .create_meta(&root, "parent", Some("test-model"), None, None, None, None)
            .await
            .unwrap();
        for child in ["child-a", "child-b"] {
            store
                .create_meta(
                    &root,
                    child,
                    Some("test-model"),
                    None,
                    Some("parent"),
                    None,
                    None,
                )
                .await
                .unwrap();
        }
        let state = rooted_state(crate::session_factory::SessionFactory::test_factory(root));
        let app = router(state.clone());
        let (parent_handle, _parent_emitter, _parent_commands) =
            crate::runner::session_test_channel();
        let parent = live_session_with_handle(parent_handle);
        let child_entry = |session_id: &str| {
            let (handle, emitter, _commands) = crate::runner::session_test_channel();
            emitter.set_status(Status::Idle);
            Arc::new(SessionEntry {
                handle,
                model: "sub-model".into(),
                role: None,
                cwd: "/tmp".into(),
                session_id: session_id.to_owned(),
                context_window: None,
                store: SessionStore::Jsonl,
                local_permit: None,
            })
        };
        state.registry.insert("parent".to_owned(), parent.clone());
        parent.sessions.insert(1, child_entry("child-a"));

        let first = get_sessions(&app, "/api/sessions?exclude=archived_children").await;
        assert_eq!(listed_ids(&first), ["child-a", "parent"]);

        parent.sessions.remove(1);
        parent.sessions.insert(2, child_entry("child-b"));
        let second = get_sessions(&app, "/api/sessions?exclude=archived_children").await;
        assert_eq!(
            listed_ids(&second),
            ["child-b", "parent"],
            "a different live-id set must not reuse the previous cache entry"
        );
    }

    #[tokio::test]
    async fn startup_github_notifications_reads_global_config_switch() {
        // The helper reads the factory's already-loaded config snapshot (no
        // file access); global `notifications = false` disables the server
        // cache regardless of the process environment.
        let config: crate::config::Config =
            toml::from_str("[github]\nnotifications = false\n").unwrap();
        let factory = crate::session_factory::SessionFactory::test_factory_with_config(
            std::env::temp_dir(),
            Some(config),
        );
        let notifications = startup_github_notifications(&factory);
        let response = notifications.query().await;
        assert!(
            !response.enabled,
            "global [github] notifications = false must disable the endpoint"
        );
    }

    #[tokio::test]
    async fn github_notifications_requires_auth_and_reports_disabled_when_off() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;

        let app = router(test_app_state("sekrit"));
        let unauthorized = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/github/notifications")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/github/notifications")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "enabled": false,
                "items": [],
                "retry_after_secs": 0,
                "has_more": false,
                "error": null,
                "read_pending": false,
            })
        );
    }

    #[tokio::test]
    async fn github_notifications_post_returns_items_and_serves_repeat_from_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_fetcher = calls.clone();
        let fetcher: github_notifications::Fetcher = Arc::new(move |_query| {
            let calls = calls_for_fetcher.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                github_notifications::GhReply {
                    status: 200,
                    headers: github_notifications::GhHeaders {
                        poll_interval: Some(60),
                        ..github_notifications::GhHeaders::default()
                    },
                    body: serde_json::to_vec(&serde_json::json!([{
                        "id": "n1",
                        "repository": {"full_name": "acme/widget"},
                        "subject": {
                            "title": "Review",
                            "url": "https://api.github.com/repos/acme/widget/pulls/5",
                            "type": "PullRequest",
                        },
                        "reason": "review_requested",
                        "updated_at": "2099-05-01T00:00:00Z",
                    }]))
                    .unwrap(),
                    failure: None,
                }
            })
        });
        let notifications = github_notifications::GithubNotifications::with_fetcher(true, fetcher);
        let app = router(app_state_with_notifications(notifications));

        let first = github_notifications_ok(app.clone(), "POST").await;
        assert_eq!(
            first,
            serde_json::json!({
                "enabled": true,
                "items": [{
                    "id": "n1",
                    "repo": "acme/widget",
                    "title": "Review",
                    "reason": "review_requested",
                    "kind": "PullRequest",
                    "url": "https://github.com/acme/widget/pull/5",
                    "updated_at": "2099-05-01T00:00:00Z",
                    "delivered": false,
                    "delivery_pending": false,
                    "raw": {
                        "id": "n1",
                        "repository": {"full_name": "acme/widget"},
                        "subject": {
                            "title": "Review",
                            "url": "https://api.github.com/repos/acme/widget/pulls/5",
                            "type": "PullRequest",
                        },
                        "reason": "review_requested",
                        "updated_at": "2099-05-01T00:00:00Z",
                    },
                }],
                "retry_after_secs": 60,
                "has_more": false,
                "error": null,
                "read_pending": false,
            })
        );
        let second = github_notifications_ok(app, "POST").await;
        assert_eq!(second["items"], first["items"]);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "repeat request inside the poll interval is served from the shared cache"
        );
    }

    /// A UI-triggered refresh shares the SAME cache/single-flight as the
    /// automatic watcher: every new (id, updated_at) pair produces exactly
    /// ONE delivery batch (including events after startup in the first walk),
    /// and a cache-served repeat produces none.
    #[tokio::test(start_paused = true)]
    async fn github_notifications_refresh_shares_delivery_and_never_duplicates() {
        use std::collections::VecDeque;
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn gh_ok(body: serde_json::Value) -> github_notifications::GhReply {
            github_notifications::GhReply {
                status: 200,
                headers: github_notifications::GhHeaders::default(),
                body: serde_json::to_vec(&body).unwrap(),
                failure: None,
            }
        }
        fn item(updated_at: &str) -> serde_json::Value {
            serde_json::json!([{
                "id": "n1",
                "repository": {"full_name": "acme/widget"},
                "subject": {
                    "title": "Title",
                    "url": "https://api.github.com/repos/acme/widget/pulls/5",
                    "type": "PullRequest",
                },
                "reason": "review_requested",
                "updated_at": updated_at,
            }])
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let replies = Arc::new(Mutex::new(VecDeque::from(vec![
            gh_ok(item("2099-05-01T00:00:00Z")),
            gh_ok(item("2099-05-02T00:00:00Z")),
        ])));
        let fetcher: github_notifications::Fetcher = {
            let calls = calls.clone();
            let replies = replies.clone();
            Arc::new(move |_| {
                let calls = calls.clone();
                let replies = replies.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    replies.lock().unwrap().pop_front().unwrap_or_default()
                })
            })
        };
        let notifications = github_notifications::GithubNotifications::with_fetcher(true, fetcher);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        notifications.set_delivery_sink(tx);
        let app = router(app_state_with_notifications(notifications));

        github_notifications_ok(app.clone(), "POST").await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let batch = rx
            .try_recv()
            .expect("the first walk already delivers events after startup");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].link, "https://github.com/acme/widget/pull/5");
        assert_eq!(batch[0].updated_at, "2099-05-01T00:00:00Z");

        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        github_notifications_ok(app.clone(), "POST").await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let batch = rx
            .try_recv()
            .expect("a fresh updated snapshot is delivered once");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].link, "https://github.com/acme/widget/pull/5");
        assert_eq!(batch[0].updated_at, "2099-05-02T00:00:00Z");

        let cached = github_notifications_ok(app, "POST").await;
        assert_eq!(cached["items"][0]["updated_at"], "2099-05-02T00:00:00Z");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            rx.try_recv().is_err(),
            "a cache-served repeat never delivers twice"
        );
    }

    #[cfg(feature = "sqlite")]
    struct RecordingModel {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        inputs: Arc<Mutex<Vec<Vec<Message>>>>,
        first_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    }

    #[cfg(feature = "sqlite")]
    #[async_trait::async_trait]
    impl crate::agent::Model for RecordingModel {
        async fn complete(
            &mut self,
            messages: &[Message],
            _tools: &[crate::agent::ToolSpec],
            _on_delta: Option<
                &mut (dyn for<'a> FnMut(crate::agent::ModelDeltaKind, &'a str) + Send),
            >,
        ) -> anyhow::Result<(crate::agent::AssistantMessage, Option<crate::agent::Usage>)> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inputs.lock().unwrap().push(messages.to_vec());
            if call == 0
                && let Some((entered, release)) = &self.first_gate
            {
                entered.notify_one();
                release.notified().await;
            }
            Ok((
                crate::agent::AssistantMessage {
                    content: Some("ok".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                },
                None,
            ))
        }
    }

    #[cfg(feature = "sqlite")]
    async fn sqlite_session_store_at(
        root: &std::path::Path,
        db_path: &std::path::Path,
        session: &str,
    ) -> SessionStore {
        let backend = crate::config::SessionBackend::Sqlite {
            path: Some(db_path.display().to_string()),
        };
        SessionStore::connect(&backend, root, session)
            .await
            .unwrap()
    }

    #[cfg(feature = "sqlite")]
    async fn sqlite_session_store(root: &std::path::Path, session: &str) -> SessionStore {
        sqlite_session_store_at(root, &root.join("sessions.db"), session).await
    }

    #[cfg(feature = "sqlite")]
    async fn notification_state_with(
        root: &std::path::Path,
        notifications: Arc<github_notifications::GithubNotifications>,
    ) -> Arc<AppState> {
        let backend = crate::config::SessionBackend::Sqlite {
            path: Some(root.join("sessions.db").display().to_string()),
        };
        let factory = crate::session_factory::SessionFactory::test_factory_with_backend(
            root.to_path_buf(),
            backend.clone(),
        );
        let meta_store = SessionStore::connect_meta(&backend, root).await.unwrap();
        Arc::new(AppState {
            factory,
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: notifications,
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        })
    }

    #[cfg(feature = "sqlite")]
    async fn recording_live_session(
        root: &std::path::Path,
        session: &str,
        links: &[&str],
        first_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    ) -> (
        Arc<LiveSession>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<Mutex<Vec<Vec<Message>>>>,
    ) {
        let store = sqlite_session_store(root, session).await;
        recording_live_session_with_store(root, session, store, links, first_gate).await
    }

    #[cfg(feature = "sqlite")]
    async fn recording_live_session_with_store(
        root: &std::path::Path,
        session: &str,
        store: SessionStore,
        links: &[&str],
        first_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    ) -> (
        Arc<LiveSession>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<Mutex<Vec<Vec<Message>>>>,
    ) {
        for link in links {
            let kind = if link.contains("/issues/") {
                "issue"
            } else {
                "pr"
            };
            store.add_ref(root, session, kind, link).await.unwrap();
        }
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let model = RecordingModel {
            calls: calls.clone(),
            inputs: inputs.clone(),
            first_gate,
        };
        let agent = crate::agent::Agent::new(Box::new(model), Vec::new());
        let (runner, handle) = crate::runner::SessionRunner::new(
            agent,
            store.clone(),
            root.to_path_buf(),
            session.to_owned(),
            IdlePolicy::WaitForInput,
        );
        let task = runner.start(None);
        let workspace = crate::workspace::Workspace::new(root).unwrap();
        let (_tools, background) =
            crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
        (
            Arc::new(LiveSession {
                handle,
                task,
                store,
                background,
                sessions: Sessions::default(),
                model_name: "test-model".into(),
                role_name: None,
                created_at: chrono::Utc::now(),
                local_permit: None,
            }),
            calls,
            inputs,
        )
    }

    #[cfg(feature = "sqlite")]
    fn automatic(
        link: &str,
        subject: &str,
        reason: &'static str,
    ) -> github_notifications::AutomaticEvent {
        automatic_at(link, subject, reason, "2024-05-01T00:00:00Z")
    }

    #[cfg(feature = "sqlite")]
    fn automatic_at(
        link: &str,
        subject: &str,
        reason: &'static str,
        updated_at: &str,
    ) -> github_notifications::AutomaticEvent {
        github_notifications::AutomaticEvent {
            id: subject.to_owned(),
            version: updated_at.to_owned(),
            link: link.to_owned(),
            subject: subject.to_owned(),
            reason,
            updated_at: updated_at.to_owned(),
        }
    }

    #[cfg(feature = "sqlite")]
    async fn wait_for_snapshot_notice(handle: &SessionHandle, expected: &str) -> String {
        for _ in 0..400 {
            for event in handle.snapshot() {
                if let AgentEvent::Notice(text) = event
                    && text.contains(expected)
                {
                    return text;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("automatic notice {expected:?} was not committed in time");
    }

    #[cfg(feature = "sqlite")]
    async fn wait_for_model_calls(calls: &Arc<std::sync::atomic::AtomicUsize>, expected: usize) {
        for _ in 0..400 {
            if calls.load(std::sync::atomic::Ordering::SeqCst) >= expected {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("model calls did not reach {expected}");
    }

    #[cfg(feature = "sqlite")]
    fn notice_in_inputs(inputs: &Arc<Mutex<Vec<Vec<Message>>>>, needle: &str) -> bool {
        inputs.lock().unwrap().iter().any(|messages| {
            messages.iter().any(|message| match message {
                Message::User { content, .. } => content.contains(needle),
                _ => false,
            })
        })
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn automatic_delivery_wakes_all_linked_live_main_sessions_without_a_browser() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let state = notification_state_with(root, Arc::default()).await;
        let pr_link = "https://github.com/Acme/Widget/pulls/5";
        let issue_link = "https://github.com/acme/widget/issues/7";
        let (pr_session, pr_calls, pr_inputs) =
            recording_live_session(root, "linked-pr", &[pr_link], None).await;
        // A second live main session linking the SAME PR (different spelling
        // of the stored URL) must also be woken: all matching sessions, not
        // just the first one.
        let (pr_copy_session, pr_copy_calls, pr_copy_inputs) = recording_live_session(
            root,
            "linked-pr-copy",
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        let (issue_session, issue_calls, issue_inputs) =
            recording_live_session(root, "linked-issue", &[issue_link], None).await;
        let (unlinked_session, unlinked_calls, _) = recording_live_session(
            root,
            "unlinked",
            &["https://github.com/acme/widget/pull/99"],
            None,
        )
        .await;
        // A stored-but-not-live session must never be resumed or woken.
        let dormant = sqlite_session_store(root, "dormant").await;
        dormant
            .add_ref(
                root,
                "dormant",
                "pr",
                "https://github.com/acme/widget/pull/5",
            )
            .await
            .unwrap();
        state
            .registry
            .insert("linked-pr".into(), pr_session.clone());
        state
            .registry
            .insert("linked-pr-copy".into(), pr_copy_session.clone());
        state
            .registry
            .insert("linked-issue".into(), issue_session.clone());
        state
            .registry
            .insert("unlinked".into(), unlinked_session.clone());

        let delivered = github_notifications::deliver_snapshot(
            &state,
            vec![
                automatic(
                    "https://github.com/acme/widget/pull/5",
                    "PR acme/widget#5",
                    "请求你审查",
                ),
                automatic(
                    "https://github.com/acme/widget/issues/7",
                    "Issue acme/widget#7",
                    "被提及",
                ),
            ],
        )
        .await;
        assert_eq!(
            delivered, 3,
            "one matched notice per linked live session, including both sessions linking the same PR"
        );

        wait_for_model_calls(&pr_calls, 1).await;
        wait_for_model_calls(&pr_copy_calls, 1).await;
        wait_for_model_calls(&issue_calls, 1).await;
        let pr_notice = wait_for_snapshot_notice(&pr_session.handle, "PR acme/widget#5").await;
        let pr_copy_notice =
            wait_for_snapshot_notice(&pr_copy_session.handle, "PR acme/widget#5").await;
        let issue_notice =
            wait_for_snapshot_notice(&issue_session.handle, "Issue acme/widget#7").await;
        assert!(pr_copy_notice.starts_with("[自动检测 · 非用户消息] "));
        assert!(pr_notice.starts_with("[自动检测 · 非用户消息] "));
        assert!(pr_notice.contains("请求你审查"));
        assert!(pr_notice.contains("2024-05-01T00:00:00Z"));
        assert!(pr_notice.contains("https://github.com/acme/widget/pull/5"));
        assert!(issue_notice.contains("https://github.com/acme/widget/issues/7"));
        assert!(
            notice_in_inputs(&pr_inputs, "PR acme/widget#5"),
            "the ordinary model turn receives the automatic notice"
        );
        assert!(
            notice_in_inputs(&issue_inputs, "Issue acme/widget#7"),
            "the issue-linked session gets its own ordinary turn"
        );
        assert!(notice_in_inputs(&pr_copy_inputs, "PR acme/widget#5"));
        assert_eq!(unlinked_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            !unlinked_session
                .handle
                .snapshot()
                .iter()
                .any(|event| matches!(event, AgentEvent::Notice(_))),
            "the unlinked session is never woken"
        );
        assert!(
            dormant
                .load(root, "dormant")
                .await
                .is_ok_and(|loaded| loaded.entries.is_empty()),
            "no notice is written to a session that is not live"
        );
        assert_eq!(state.registry.list().len(), 4, "no session was created");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn automatic_delivery_skips_sessions_after_the_link_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let state = notification_state_with(root, Arc::default()).await;
        let (session, calls, _) = recording_live_session(
            root,
            "unlinked-before-delivery",
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        session
            .store
            .remove_ref(
                root,
                "unlinked-before-delivery",
                "https://github.com/Acme/Widget/pull/5",
            )
            .await
            .unwrap();
        state
            .registry
            .insert("unlinked-before-delivery".into(), session.clone());

        let delivered = github_notifications::deliver_snapshot(
            &state,
            vec![automatic(
                "https://github.com/acme/widget/pull/5",
                "PR acme/widget#5",
                "请求你审查",
            )],
        )
        .await;
        assert_eq!(delivered, 0);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            !session
                .handle
                .snapshot()
                .iter()
                .any(|event| matches!(event, AgentEvent::Notice(_))),
            "a removed link must not receive the notice"
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn automatic_delivery_waits_for_the_safe_point_when_busy() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let state = notification_state_with(root, Arc::default()).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (session, calls, inputs) = recording_live_session(
            root,
            "busy-session",
            &["https://github.com/acme/widget/pull/5"],
            Some((entered.clone(), release.clone())),
        )
        .await;
        state
            .registry
            .insert("busy-session".into(), session.clone());
        session.handle.prompt("do work");

        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .expect("the busy turn entered its model call");
        let delivered = github_notifications::deliver_snapshot(
            &state,
            vec![automatic(
                "https://github.com/acme/widget/pull/5",
                "PR acme/widget#5",
                "请求你审查",
            )],
        )
        .await;
        assert_eq!(delivered, 1);

        // The in-flight model call is not interrupted or cancelled.
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the busy turn must not be preempted"
        );
        assert!(
            !session.handle.snapshot().iter().any(
                |event| matches!(event, AgentEvent::Display(text) if text == "turn cancelled")
            ),
            "delivery never cancels the running turn"
        );
        assert!(
            !inputs.lock().unwrap()[0]
                .iter()
                .any(|message| matches!(message, Message::User { content, .. } if content.contains("[自动检测 · 非用户消息]"))),
            "the first request already in flight cannot see the later notice"
        );

        release.notify_one();
        wait_for_model_calls(&calls, 2).await;
        wait_for_snapshot_notice(&session.handle, "PR acme/widget#5").await;
        assert!(
            notice_in_inputs(&inputs, "PR acme/widget#5"),
            "the notice starts an ordinary turn at the next safe point"
        );
    }

    #[cfg(feature = "sqlite")]
    async fn drop_session_refs_table(db_path: &std::path::Path) {
        let path = db_path.display().to_string();
        let db = turso::Builder::new_local(&path).build().await.unwrap();
        let conn = db.connect().unwrap();
        conn.execute("DROP TABLE session_refs", ()).await.unwrap();
    }

    /// Restore the dropped `session_refs` table AND its one link atomically,
    /// so a running retry sees either "table missing" (still failing) or
    /// "table plus link present" — never a transient empty table that would
    /// look like an unbind.
    #[cfg(feature = "sqlite")]
    async fn restore_session_refs_with_link(
        root: &std::path::Path,
        db_path: &std::path::Path,
        session: &str,
        link: &str,
    ) {
        let (kind, url) = crate::session_store::canonical_ref_object(link).unwrap();
        let workspace = crate::session_store::derive_workspace_id(root);
        let path = db_path.display().to_string();
        let db = turso::Builder::new_local(&path).build().await.unwrap();
        let mut conn = db.connect().unwrap();
        let tx = conn
            .transaction_with_behavior(turso::transaction::TransactionBehavior::Immediate)
            .await
            .unwrap();
        tx.execute(
            "CREATE TABLE session_refs ( \
             workspace_id TEXT NOT NULL, session_id TEXT NOT NULL, url TEXT NOT NULL, \
             kind TEXT NOT NULL, created_at_us INTEGER NOT NULL, \
             PRIMARY KEY (workspace_id, session_id, url))",
            (),
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO session_refs \
             (workspace_id, session_id, url, kind, created_at_us) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (
                workspace.as_str(),
                session,
                url.as_str(),
                kind,
                1_000_000i64,
            ),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    #[cfg(feature = "sqlite")]
    async fn ref_only_live_session(
        root: &std::path::Path,
        session: &str,
        link: &str,
    ) -> Arc<LiveSession> {
        let store = sqlite_session_store(root, session).await;
        let kind = if link.contains("/issues/") {
            "issue"
        } else {
            "pr"
        };
        store.add_ref(root, session, kind, link).await.unwrap();
        let (handle, _emitter, _commands) = crate::runner::session_test_channel();
        let workspace = crate::workspace::Workspace::new(root).unwrap();
        let (_tools, background) =
            crate::tools::builtins(workspace, SandboxPolicy::fixed(None), false, None);
        Arc::new(LiveSession {
            handle,
            task: crate::runner::SessionTask::from_join_handle(tokio::spawn(async {})),
            store,
            background,
            sessions: Sessions::default(),
            model_name: "test-model".into(),
            role_name: None,
            created_at: chrono::Utc::now(),
            local_permit: None,
        })
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn notification_watcher_polls_only_with_a_linked_main_session_and_stops_on_shutdown() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetcher: github_notifications::Fetcher = {
            let calls = calls.clone();
            Arc::new(move |_| {
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    github_notifications::GhReply {
                        status: 200,
                        headers: github_notifications::GhHeaders::default(),
                        body: b"[]".to_vec(),
                        failure: None,
                    }
                })
            })
        };
        let notifications = github_notifications::GithubNotifications::with_fetcher(true, fetcher);
        let state = notification_state_with(root, notifications).await;

        // No linked live main session: the watcher must not call gh at all.
        let watcher = github_notifications::spawn_watcher(state.clone());
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "no linked main session means no background gh query"
        );
        let _ = state.shutdown.send(());
        tokio::time::timeout(std::time::Duration::from_secs(2), watcher)
            .await
            .expect("watcher exits with the server shutdown watch")
            .unwrap();

        // With a linked live main session the watcher does detect without a
        // browser: one baseline fetch, then it waits for the poll interval and
        // exits on shutdown without another query.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetcher: github_notifications::Fetcher = {
            let calls = calls.clone();
            Arc::new(move |_| {
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    github_notifications::GhReply {
                        status: 200,
                        headers: github_notifications::GhHeaders::default(),
                        body: b"[]".to_vec(),
                        failure: None,
                    }
                })
            })
        };
        let notifications = github_notifications::GithubNotifications::with_fetcher(true, fetcher);
        let state = notification_state_with(root, notifications).await;
        // A real runner keeps the handle admitting; a dropped test-channel
        // receiver would (correctly) fail the admission filter.
        let (session, _, _) = recording_live_session(
            root,
            "watched",
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        state.registry.insert("watched".into(), session);
        let watcher = github_notifications::spawn_watcher(state.clone());
        for _ in 0..400 {
            if calls.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the background watcher fetches once for a linked live main session"
        );
        let _ = state.shutdown.send(());
        tokio::time::timeout(std::time::Duration::from_secs(2), watcher)
            .await
            .expect("watcher exits with the server shutdown watch")
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "nothing is polled after shutdown"
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn notification_watcher_is_disabled_with_zero_queries_when_config_is_off() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetcher: github_notifications::Fetcher = {
            let calls = calls.clone();
            Arc::new(move |_| {
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    github_notifications::GhReply::default()
                })
            })
        };
        let notifications = github_notifications::GithubNotifications::with_fetcher(false, fetcher);
        let state = notification_state_with(root, notifications).await;
        let session =
            ref_only_live_session(root, "watched-off", "https://github.com/acme/widget/pull/5")
                .await;
        state.registry.insert("watched-off".into(), session);
        let watcher = github_notifications::spawn_watcher(state.clone());
        tokio::time::timeout(std::time::Duration::from_secs(2), watcher)
            .await
            .expect("a disabled watcher exits immediately")
            .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "disabled means zero automatic gh queries"
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn delivery_task_drains_batches_and_exits_on_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let state = notification_state_with(root, Arc::default()).await;
        let (session, calls, _) = recording_live_session(
            root,
            "delivery-task",
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        state
            .registry
            .insert("delivery-task".into(), session.clone());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let task = github_notifications::spawn_delivery(state.clone(), rx);
        tx.send(vec![automatic(
            "https://github.com/acme/widget/pull/5",
            "PR acme/widget#5",
            "请求你审查",
        )])
        .unwrap();
        wait_for_model_calls(&calls, 1).await;
        wait_for_snapshot_notice(&session.handle, "PR acme/widget#5").await;
        let _ = state.shutdown.send(());
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("delivery task exits with the server shutdown watch")
            .unwrap();
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn pending_retry_recovers_after_a_failed_refs_read_without_new_snapshot_or_gh() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let flaky_db = root.join("flaky.db");
        let flaky_store = sqlite_session_store_at(root, &flaky_db, "flaky").await;
        let (flaky_session, flaky_calls, flaky_inputs) = recording_live_session_with_store(
            root,
            "flaky",
            flaky_store,
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        let (healthy_session, healthy_calls, _) = recording_live_session(
            root,
            "healthy",
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        let gh_calls = Arc::new(AtomicUsize::new(0));
        let fetcher: github_notifications::Fetcher = {
            let gh_calls = gh_calls.clone();
            Arc::new(move |_| {
                let gh_calls = gh_calls.clone();
                Box::pin(async move {
                    gh_calls.fetch_add(1, Ordering::SeqCst);
                    github_notifications::GhReply::default()
                })
            })
        };
        let notifications = github_notifications::GithubNotifications::with_fetcher(true, fetcher);
        let state = notification_state_with(root, notifications).await;
        state.registry.insert("flaky".into(), flaky_session.clone());
        state
            .registry
            .insert("healthy".into(), healthy_session.clone());

        drop_session_refs_table(&flaky_db).await;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let delivery = github_notifications::spawn_delivery(state.clone(), rx);
        tx.send(vec![automatic(
            "https://github.com/acme/widget/pull/5",
            "PR acme/widget#5",
            "请求你审查",
        )])
        .unwrap();

        wait_for_model_calls(&healthy_calls, 1).await;
        wait_for_snapshot_notice(&healthy_session.handle, "PR acme/widget#5").await;
        assert_eq!(
            flaky_calls.load(Ordering::SeqCst),
            0,
            "the failing session is deferred, not delivered or dropped"
        );
        assert_eq!(gh_calls.load(Ordering::SeqCst), 0);

        // Recover the failed refs read while the delivery task stays alive.
        // No second batch is sent and no GitHub query may happen: only the
        // delayed retry delivers the retained event.
        restore_session_refs_with_link(
            root,
            &flaky_db,
            "flaky",
            "https://github.com/acme/widget/pull/5",
        )
        .await;
        wait_for_model_calls(&flaky_calls, 1).await;
        wait_for_snapshot_notice(&flaky_session.handle, "PR acme/widget#5").await;
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert_eq!(
            healthy_calls.load(Ordering::SeqCst),
            1,
            "the healthy session was delivered exactly once"
        );
        assert_eq!(
            flaky_calls.load(Ordering::SeqCst),
            1,
            "the recovered session receives the pending event exactly once"
        );
        assert_eq!(
            gh_calls.load(Ordering::SeqCst),
            0,
            "pending retry never queries GitHub"
        );
        assert!(notice_in_inputs(&flaky_inputs, "PR acme/widget#5"));

        let _ = state.shutdown.send(());
        tokio::time::timeout(std::time::Duration::from_secs(2), delivery)
            .await
            .expect("delivery task exits on shutdown")
            .unwrap();
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn pending_events_are_not_backfilled_after_the_link_is_removed() {
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let flaky_db = root.join("flaky.db");
        let flaky_store = sqlite_session_store_at(root, &flaky_db, "flaky").await;
        let (session, calls, _) = recording_live_session_with_store(
            root,
            "flaky",
            flaky_store,
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        let state = notification_state_with(root, Arc::default()).await;
        state.registry.insert("flaky".into(), session.clone());
        drop_session_refs_table(&flaky_db).await;

        let mut pending = github_notifications::PendingDeliveries::default();
        let shutdown = state.shutdown.subscribe();
        let delivered = github_notifications::deliver_batch(
            &state,
            vec![automatic(
                "https://github.com/acme/widget/pull/5",
                "PR acme/widget#5",
                "请求你审查",
            )],
            &mut pending,
            &shutdown,
        )
        .await;
        assert_eq!(delivered, 0, "the failed read retained the event");

        // Recover the table, then unbind the PR before the retry fires.
        let _restored = sqlite_session_store_at(root, &flaky_db, "flaky").await;
        session
            .store
            .add_ref(root, "flaky", "pr", "https://github.com/acme/widget/pull/5")
            .await
            .unwrap();
        session
            .store
            .remove_ref(root, "flaky", "https://github.com/acme/widget/pull/5")
            .await
            .unwrap();

        github_notifications::retry_pending(&state, &mut pending, &shutdown).await;
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "an unbound link must not receive a backfilled notice"
        );
        assert!(
            !session
                .handle
                .snapshot()
                .iter()
                .any(|event| matches!(event, AgentEvent::Notice(_)))
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn pending_retry_does_not_revive_exited_or_replaced_sessions() {
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let db = root.join("flaky.db");
        let gone_store = sqlite_session_store_at(root, &db, "gone").await;
        let (gone, gone_calls, _) = recording_live_session_with_store(
            root,
            "gone",
            gone_store,
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        let replaced_store = sqlite_session_store_at(root, &db, "replaced").await;
        let (replaced_old, replaced_old_calls, _) = recording_live_session_with_store(
            root,
            "replaced",
            replaced_store,
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        let state = notification_state_with(root, Arc::default()).await;
        state.registry.insert("gone".into(), gone.clone());
        state
            .registry
            .insert("replaced".into(), replaced_old.clone());
        drop_session_refs_table(&db).await;

        let mut pending = github_notifications::PendingDeliveries::default();
        let shutdown = state.shutdown.subscribe();
        let delivered = github_notifications::deliver_batch(
            &state,
            vec![automatic(
                "https://github.com/acme/widget/pull/5",
                "PR acme/widget#5",
                "请求你审查",
            )],
            &mut pending,
            &shutdown,
        )
        .await;
        assert_eq!(delivered, 0);

        // `gone` exits; `replaced` exits and a NEW live instance takes the
        // same id and link. Pending work belongs to the old instances only.
        state.registry.remove("gone");
        drop(gone);
        state.registry.remove("replaced");
        let _restored = sqlite_session_store_at(root, &db, "replaced").await;
        let new_store = sqlite_session_store_at(root, &db, "replaced").await;
        let (replaced_new, replaced_new_calls, _) = recording_live_session_with_store(
            root,
            "replaced",
            new_store,
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        state
            .registry
            .insert("replaced".into(), replaced_new.clone());
        drop(replaced_old);

        github_notifications::retry_pending(&state, &mut pending, &shutdown).await;
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert_eq!(gone_calls.load(Ordering::SeqCst), 0);
        assert_eq!(replaced_old_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            replaced_new_calls.load(Ordering::SeqCst),
            0,
            "pending work is pinned to the old live instance and never revives or hits a replacement"
        );
        assert!(
            !replaced_new
                .handle
                .snapshot()
                .iter()
                .any(|event| matches!(event, AgentEvent::Notice(_)))
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn pending_delivery_shutdown_cancels_an_in_progress_refs_scan() {
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let state = notification_state_with(root, Arc::default()).await;
        let (session, calls, _) = recording_live_session(
            root,
            "locked",
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        state.registry.insert("locked".into(), session.clone());
        let SessionStore::Sqlite {
            session: db_session,
            ..
        } = &session.store
        else {
            panic!("expected a sqlite session store");
        };
        // Hold the store connection lock so list_refs blocks mid-scan.
        let guard = db_session.lock().await;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let delivery = github_notifications::spawn_delivery(state.clone(), rx);
        tx.send(vec![automatic(
            "https://github.com/acme/widget/pull/5",
            "PR acme/widget#5",
            "请求你审查",
        )])
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let _ = state.shutdown.send(());
        let exited = tokio::time::timeout(std::time::Duration::from_secs(2), delivery).await;
        drop(guard);
        exited
            .expect("shutdown cancels an in-progress refs scan")
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn notification_watcher_ignores_a_closed_handle_with_zero_queries() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetcher: github_notifications::Fetcher = {
            let calls = calls.clone();
            Arc::new(move |_| {
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    github_notifications::GhReply::default()
                })
            })
        };
        let notifications = github_notifications::GithubNotifications::with_fetcher(true, fetcher);
        let state = notification_state_with(root, notifications).await;
        // ref_only_live_session drops the command receiver, so the handle is
        // no longer admitting: it must neither qualify for a query nor receive
        // a delivery.
        let session =
            ref_only_live_session(root, "closed", "https://github.com/acme/widget/pull/5").await;
        assert!(!session.handle.is_admitting());
        state.registry.insert("closed".into(), session.clone());

        let watcher = github_notifications::spawn_watcher(state.clone());
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a closed session must not trigger a background gh query"
        );
        let mut pending = github_notifications::PendingDeliveries::default();
        let shutdown = state.shutdown.subscribe();
        let delivered = github_notifications::deliver_batch(
            &state,
            vec![automatic(
                "https://github.com/acme/widget/pull/5",
                "PR acme/widget#5",
                "请求你审查",
            )],
            &mut pending,
            &shutdown,
        )
        .await;
        assert_eq!(delivered, 0, "a closed session is filtered from delivery");

        let _ = state.shutdown.send(());
        tokio::time::timeout(std::time::Duration::from_secs(2), watcher)
            .await
            .expect("watcher exits with the server shutdown watch")
            .unwrap();
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn notification_task_set_aborts_both_tasks_on_drop_and_spawns_none_when_disabled() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let fetcher: github_notifications::Fetcher =
            Arc::new(|_| Box::pin(async { github_notifications::GhReply::default() }));
        let notifications = github_notifications::GithubNotifications::with_fetcher(true, fetcher);
        let state = notification_state_with(root, notifications).await;
        let tasks = spawn_notification_tasks(&state);
        assert_eq!(tasks.len(), 2, "enabled state spawns delivery + watcher");
        assert!(
            Arc::strong_count(&state) >= 3,
            "both spawned tasks hold the state"
        );
        drop(tasks);
        for _ in 0..400 {
            if Arc::strong_count(&state) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            Arc::strong_count(&state),
            1,
            "dropping the JoinSet aborts both notification tasks (covers early returns/dropped run)"
        );

        let disabled_state = notification_state_with(root, Arc::default()).await;
        let disabled_tasks = spawn_notification_tasks(&disabled_state);
        assert_eq!(
            disabled_tasks.len(),
            0,
            "a disabled cache spawns no notification task"
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn pending_events_across_batches_are_not_capped_at_one_page() {
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let flaky_db = root.join("flaky.db");
        let link = "https://github.com/acme/widget/pull/5";
        let flaky_store = sqlite_session_store_at(root, &flaky_db, "flaky").await;
        let (session, calls, _) =
            recording_live_session_with_store(root, "flaky", flaky_store, &[link], None).await;
        let state = notification_state_with(root, Arc::default()).await;
        state.registry.insert("flaky".into(), session.clone());
        drop_session_refs_table(&flaky_db).await;
        let snippet = |i: usize| {
            automatic_at(
                link,
                "PR acme/widget#5",
                "请求你审查",
                &format!("2024-05-01T00:{:02}:{:02}Z", i / 60, i % 60),
            )
        };
        let mut first = Vec::new();
        for i in 0..80 {
            first.push(snippet(i));
        }
        let mut second = Vec::new();
        for i in 80..160 {
            second.push(snippet(i));
        }
        let mut pending = github_notifications::PendingDeliveries::default();
        let shutdown = state.shutdown.subscribe();
        assert_eq!(
            github_notifications::deliver_batch(&state, first, &mut pending, &shutdown).await,
            0
        );
        assert_eq!(
            github_notifications::deliver_batch(&state, second, &mut pending, &shutdown).await,
            0
        );

        restore_session_refs_with_link(root, &flaky_db, "flaky", link).await;
        github_notifications::retry_pending(&state, &mut pending, &shutdown).await;
        wait_for_model_calls(&calls, 1).await;
        let notice = wait_for_snapshot_notice(&session.handle, link).await;
        assert_eq!(
            notice.matches(link).count(),
            160,
            "retained events across batches must not be truncated at 100"
        );

        github_notifications::retry_pending(&state, &mut pending, &shutdown).await;
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no redelivery");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn pending_retry_delivers_a_matching_first_event_even_when_later_ones_do_not_match() {
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let flaky_db = root.join("flaky.db");
        let link = "https://github.com/acme/widget/pull/5";
        let other = "https://github.com/acme/widget/issues/6";
        let flaky_store = sqlite_session_store_at(root, &flaky_db, "flaky").await;
        let (session, calls, _) =
            recording_live_session_with_store(root, "flaky", flaky_store, &[link], None).await;
        let state = notification_state_with(root, Arc::default()).await;
        state.registry.insert("flaky".into(), session.clone());
        drop_session_refs_table(&flaky_db).await;

        let mut pending = github_notifications::PendingDeliveries::default();
        let shutdown = state.shutdown.subscribe();
        let delivered = github_notifications::deliver_batch(
            &state,
            vec![
                automatic(link, "PR acme/widget#5", "请求你审查"),
                automatic(other, "Issue acme/widget#6", "被提及"),
            ],
            &mut pending,
            &shutdown,
        )
        .await;
        assert_eq!(delivered, 0);

        restore_session_refs_with_link(root, &flaky_db, "flaky", link).await;
        github_notifications::retry_pending(&state, &mut pending, &shutdown).await;
        wait_for_model_calls(&calls, 1).await;
        let notice = wait_for_snapshot_notice(&session.handle, link).await;
        assert!(notice.contains(link));
        assert!(
            !notice.contains(other),
            "only the matching first event is delivered, later unlinked events are dropped"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn new_batch_merges_pending_events_for_the_same_instance_into_one_delivery() {
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let flaky_db = root.join("flaky.db");
        let link = "https://github.com/acme/widget/pull/5";
        let flaky_store = sqlite_session_store_at(root, &flaky_db, "flaky").await;
        let (session, calls, _) =
            recording_live_session_with_store(root, "flaky", flaky_store, &[link], None).await;
        let state = notification_state_with(root, Arc::default()).await;
        state.registry.insert("flaky".into(), session.clone());
        drop_session_refs_table(&flaky_db).await;

        let mut pending = github_notifications::PendingDeliveries::default();
        let shutdown = state.shutdown.subscribe();
        assert_eq!(
            github_notifications::deliver_batch(
                &state,
                vec![automatic_at(
                    link,
                    "PR acme/widget#5",
                    "请求你审查",
                    "2024-05-01T00:00:00Z",
                )],
                &mut pending,
                &shutdown,
            )
            .await,
            0
        );

        // The same live instance's refs read now succeeds when the next batch
        // arrives: old retained + new events must match/deliver together.
        restore_session_refs_with_link(root, &flaky_db, "flaky", link).await;
        assert_eq!(
            github_notifications::deliver_batch(
                &state,
                vec![automatic_at(
                    link,
                    "PR acme/widget#5",
                    "请求你审查",
                    "2024-05-01T00:01:00Z",
                )],
                &mut pending,
                &shutdown,
            )
            .await,
            1
        );
        wait_for_model_calls(&calls, 1).await;
        let notice = wait_for_snapshot_notice(&session.handle, link).await;
        assert_eq!(notice.matches(link).count(), 2);
        assert!(notice.contains("2024-05-01T00:00:00Z"));
        assert!(notice.contains("2024-05-01T00:01:00Z"));
        assert!(
            notice.find("2024-05-01T00:00:00Z") < notice.find("2024-05-01T00:01:00Z"),
            "retained old event precedes the new one"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        github_notifications::retry_pending(&state, &mut pending, &shutdown).await;
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "not delivered twice");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn delivery_keeps_display_identical_events_and_original_order() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let link = "https://github.com/acme/widget/pull/5";
        let (session, calls, _) = recording_live_session(root, "ordered", &[link], None).await;
        let state = notification_state_with(root, Arc::default()).await;
        state.registry.insert("ordered".into(), session.clone());
        let shutdown = state.shutdown.subscribe();
        let mut pending = github_notifications::PendingDeliveries::default();
        let delivered = github_notifications::deliver_batch(
            &state,
            vec![
                automatic_at(link, "PR acme/widget#5", "被提及", "2024-05-01T00:00:00Z"),
                automatic_at(
                    link,
                    "PR acme/widget#5",
                    "请求你审查",
                    "2024-05-01T00:00:00Z",
                ),
                // Display-identical to the previous line but a distinct raw
                // pair (different id/sub-second time) in production.
                automatic_at(
                    link,
                    "PR acme/widget#5",
                    "请求你审查",
                    "2024-05-01T00:00:00Z",
                ),
            ],
            &mut pending,
            &shutdown,
        )
        .await;
        assert_eq!(delivered, 1);
        wait_for_model_calls(&calls, 1).await;
        let notice = wait_for_snapshot_notice(&session.handle, link).await;
        let lines: Vec<&str> = notice.lines().collect();
        assert_eq!(notice.matches(link).count(), 3, "no display-field dedup");
        assert!(lines[0].contains("被提及"));
        assert!(lines[1].contains("请求你审查"));
        assert!(lines[2].contains("请求你审查"));
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn blocked_refs_read_rechecks_the_same_live_instance_before_query_or_delivery() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let link = "https://github.com/acme/widget/pull/5";
        let store_a = sqlite_session_store(root, "watched").await;
        let (session_a, calls_a, _) =
            recording_live_session_with_store(root, "watched", store_a, &[link], None).await;
        let store_b = sqlite_session_store(root, "watched").await;
        let (session_b, calls_b, _) =
            recording_live_session_with_store(root, "watched", store_b, &[link], None).await;
        let gh_calls = Arc::new(AtomicUsize::new(0));
        let fetcher: github_notifications::Fetcher = {
            let gh_calls = gh_calls.clone();
            Arc::new(move |_| {
                let gh_calls = gh_calls.clone();
                Box::pin(async move {
                    gh_calls.fetch_add(1, Ordering::SeqCst);
                    github_notifications::GhReply::default()
                })
            })
        };
        let notifications = github_notifications::GithubNotifications::with_fetcher(true, fetcher);
        let state = notification_state_with(root, notifications).await;
        state.registry.insert("watched".into(), session_a.clone());
        let SessionStore::Sqlite {
            session: db_session,
            ..
        } = &session_a.store
        else {
            panic!("expected a sqlite session store");
        };
        let guard = db_session.lock().await;
        let watcher = github_notifications::spawn_watcher(state.clone());
        let delivery_state = state.clone();
        let delivery = tokio::spawn(async move {
            let shutdown = delivery_state.shutdown.subscribe();
            let mut pending = github_notifications::PendingDeliveries::default();
            github_notifications::deliver_batch(
                &delivery_state,
                vec![automatic(link, "PR acme/widget#5", "请求你审查")],
                &mut pending,
                &shutdown,
            )
            .await
        });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        // Replace the live instance for the same id while both reads block.
        state.registry.remove("watched");
        state.registry.insert("watched".into(), session_b.clone());
        drop(guard);

        let delivered = tokio::time::timeout(std::time::Duration::from_secs(2), delivery)
            .await
            .expect("blocked delivery resumes")
            .unwrap();
        assert_eq!(
            delivered, 0,
            "a read that returns after the instance was replaced must not deliver"
        );
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(calls_a.load(Ordering::SeqCst), 0);
        assert_eq!(calls_b.load(Ordering::SeqCst), 0);
        assert_eq!(
            gh_calls.load(Ordering::SeqCst),
            0,
            "a read that returns after replacement must not qualify the watcher"
        );
        assert!(
            !session_b
                .handle
                .snapshot()
                .iter()
                .any(|event| matches!(event, AgentEvent::Notice(_)))
        );

        let _ = state.shutdown.send(());
        tokio::time::timeout(std::time::Duration::from_secs(2), watcher)
            .await
            .expect("watcher exits with the server shutdown watch")
            .unwrap();
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn notification_tasks_observe_shutdown_sent_immediately_after_spawn() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let fetcher: github_notifications::Fetcher =
            Arc::new(|_| Box::pin(async { github_notifications::GhReply::default() }));
        let notifications = github_notifications::GithubNotifications::with_fetcher(true, fetcher);
        let state = notification_state_with(root, notifications).await;
        let tasks = spawn_notification_tasks(&state);
        assert_eq!(tasks.len(), 2);
        // Send shutdown synchronously before yielding to either spawned task:
        // both receivers were subscribed before spawn, so neither may miss it.
        let _ = state.shutdown.send(());
        for _ in 0..400 {
            if Arc::strong_count(&state) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            Arc::strong_count(&state),
            1,
            "both tasks exit from the pre-subscribed shutdown receiver even when shutdown precedes their first poll"
        );
        drop(tasks);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn dropping_notification_task_owner_cancels_a_blocked_shared_fetch() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct NotifyProbe(Arc<tokio::sync::Notify>);
        impl Drop for NotifyProbe {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let started = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(tokio::sync::Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let fetcher: github_notifications::Fetcher = {
            let started = started.clone();
            let dropped = dropped.clone();
            let calls = calls.clone();
            Arc::new(move |_| {
                let started = started.clone();
                let dropped = dropped.clone();
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let _probe = NotifyProbe(dropped);
                    started.notify_one();
                    std::future::pending::<()>().await;
                    github_notifications::GhReply::default()
                })
            })
        };
        let notifications = github_notifications::GithubNotifications::with_fetcher(true, fetcher);
        let state = notification_state_with(root, notifications).await;
        let tasks = spawn_notification_tasks(&state);
        assert_eq!(tasks.len(), 2);
        let waiter = tokio::spawn({
            let notifications = state.github_notifications.clone();
            async move { notifications.query().await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .expect("the shared fetch started");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Drop the task owner while `state` (and therefore AppState) still has
        // live Arcs and WITHOUT sending the server shutdown: the owner-cancel
        // watch must still cancel the blocked shared fetch.
        drop(tasks);
        tokio::time::timeout(std::time::Duration::from_secs(2), dropped.notified())
            .await
            .expect("owner drop cancels the blocked shared fetch");
        let response = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("waiter wakes after owner-drop cancellation")
            .unwrap();
        assert_eq!(response.error, None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    fn app_state_with_notifications(
        notifications: Arc<github_notifications::GithubNotifications>,
    ) -> Arc<AppState> {
        Arc::new(AppState {
            factory: crate::session_factory::SessionFactory::test_factory(std::env::temp_dir()),
            registry: Arc::new(SessionRegistry::default()),
            token: "sekrit".to_owned(),
            meta_store: SessionStore::Jsonl,
            summaries: Arc::new(Mutex::new(HashMap::new())),
            summary_pending: Arc::new(SummaryPending(Mutex::new(HashSet::new()))),
            github_notifications: notifications,
            #[cfg(feature = "sqlite")]
            list_read_store: tokio::sync::OnceCell::new(),
            shutdown: watch::channel(()).0,
        })
    }

    async fn github_notifications_ok(app: Router, method: &str) -> serde_json::Value {
        use tower::util::ServiceExt;
        let response = app
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/api/github/notifications")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
    }

    #[tokio::test]
    async fn github_notifications_manual_mark_read_requires_auth_and_disabled_never_writes() {
        use axum::body::Body;
        use axum::http::Request;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tower::util::ServiceExt;

        let mark_calls = Arc::new(AtomicUsize::new(0));
        let mark_for_fetcher = mark_calls.clone();
        let mark_fetcher: github_notifications::Fetcher = Arc::new(move |_| {
            let mark_for_fetcher = mark_for_fetcher.clone();
            Box::pin(async move {
                mark_for_fetcher.fetch_add(1, Ordering::SeqCst);
                github_notifications::GhReply::default()
            })
        });
        let get_fetcher: github_notifications::Fetcher =
            Arc::new(|_| Box::pin(async { github_notifications::GhReply::default() }));
        let notifications = github_notifications::GithubNotifications::with_fetchers(
            false,
            get_fetcher,
            mark_fetcher,
        );
        let app = router(app_state_with_notifications(notifications));

        let unauthorized = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/github/notifications")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/github/notifications")
                    .header(header::AUTHORIZATION, "Bearer sekrit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "enabled": false,
                "items": [],
                "retry_after_secs": 0,
                "has_more": false,
                "error": null,
                "read_pending": false,
            })
        );
        assert_eq!(
            mark_calls.load(Ordering::SeqCst),
            0,
            "disabled never writes to GitHub"
        );
    }

    #[tokio::test]
    async fn github_notifications_put_205_and_202_route_contract() {
        use std::collections::VecDeque;
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn gh_reply(status: u16, body: serde_json::Value) -> github_notifications::GhReply {
            github_notifications::GhReply {
                status,
                headers: github_notifications::GhHeaders::default(),
                body: serde_json::to_vec(&body).unwrap(),
                failure: None,
            }
        }
        fn item(updated_at: &str, unread: bool) -> serde_json::Value {
            serde_json::json!([{
                "id": "n1",
                "repository": {"full_name": "acme/widget"},
                "subject": {
                    "title": "Review",
                    "url": "https://api.github.com/repos/acme/widget/pulls/5",
                    "type": "PullRequest",
                },
                "reason": "review_requested",
                "updated_at": updated_at,
                "unread": unread,
            }])
        }
        let get_calls = Arc::new(AtomicUsize::new(0));
        let mark_calls = Arc::new(AtomicUsize::new(0));
        let mark_seen = Arc::new(Mutex::new(Vec::new()));
        let get = |calls: Arc<AtomicUsize>| -> github_notifications::Fetcher {
            Arc::new(move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                    gh_reply(200, item(&at, true))
                })
            })
        };
        let get_fetcher = get(get_calls.clone());
        let mark_replies = Arc::new(Mutex::new(VecDeque::from(vec![
            github_notifications::GhReply {
                status: 205,
                headers: github_notifications::GhHeaders::default(),
                body: Vec::new(),
                failure: None,
            },
            github_notifications::GhReply {
                status: 202,
                headers: github_notifications::GhHeaders::default(),
                body: Vec::new(),
                failure: None,
            },
        ])));
        let mark_fetcher: github_notifications::Fetcher = {
            let mark_calls = mark_calls.clone();
            let mark_seen = mark_seen.clone();
            let mark_replies = mark_replies.clone();
            Arc::new(move |last_read_at| {
                let mark_calls = mark_calls.clone();
                let mark_seen = mark_seen.clone();
                let mark_replies = mark_replies.clone();
                Box::pin(async move {
                    mark_calls.fetch_add(1, Ordering::SeqCst);
                    mark_seen.lock().unwrap().push(last_read_at);
                    mark_replies.lock().unwrap().pop_front().unwrap_or_default()
                })
            })
        };
        let notifications = github_notifications::GithubNotifications::with_fetchers(
            true,
            get_fetcher,
            mark_fetcher,
        );
        let app = router(app_state_with_notifications(notifications));

        let first = github_notifications_ok(app.clone(), "GET").await;
        assert_eq!(first["items"].as_array().unwrap().len(), 1);
        assert_eq!(first["read_pending"], false);
        assert_eq!(get_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            mark_calls.load(Ordering::SeqCst),
            0,
            "GET/POST never mark anything read"
        );

        // 205 Reset Content with an empty body: cache updated synchronously.
        let cleared = github_notifications_ok(app.clone(), "PUT").await;
        assert_eq!(mark_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cleared["read_pending"], false);
        assert_eq!(cleared["error"], serde_json::Value::Null);
        assert!(cleared["items"].as_array().unwrap().is_empty());
        let first_cutoff = mark_seen.lock().unwrap()[0].clone();
        assert!(
            chrono::DateTime::parse_from_rfc3339(&first_cutoff).is_ok(),
            "server-chosen UTC cutoff must be RFC3339: {first_cutoff}"
        );
        assert!(first_cutoff.ends_with('Z'));

        // A 202 on a later PUT is accepted-but-unconfirmed: items stay and
        // read_pending is true until a normal incremental walk confirms.
        let get_calls2 = Arc::new(AtomicUsize::new(0));
        let mark_calls2 = Arc::new(AtomicUsize::new(0));
        let get_fetcher2 = get(get_calls2.clone());
        let mark_fetcher2: github_notifications::Fetcher = {
            let mark_calls2 = mark_calls2.clone();
            Arc::new(move |_| {
                let mark_calls2 = mark_calls2.clone();
                Box::pin(async move {
                    mark_calls2.fetch_add(1, Ordering::SeqCst);
                    github_notifications::GhReply {
                        status: 202,
                        headers: github_notifications::GhHeaders::default(),
                        body: Vec::new(),
                        failure: None,
                    }
                })
            })
        };
        let notifications2 = github_notifications::GithubNotifications::with_fetchers(
            true,
            get_fetcher2,
            mark_fetcher2,
        );
        let app2 = router(app_state_with_notifications(notifications2));
        let fresh = github_notifications_ok(app2.clone(), "POST").await;
        assert_eq!(fresh["items"].as_array().unwrap().len(), 1);
        let accepted = github_notifications_ok(app2, "PUT").await;
        assert_eq!(mark_calls2.load(Ordering::SeqCst), 1);
        assert_eq!(accepted["read_pending"], true);
        assert_eq!(
            accepted["items"].as_array().unwrap().len(),
            1,
            "202 keeps the cached items"
        );
        assert_eq!(
            get_calls2.load(Ordering::SeqCst),
            1,
            "the PUT itself makes no extra history query"
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn github_notifications_delivery_updates_delivered_and_pending_in_the_api() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let link = "https://github.com/acme/widget/pull/5";
        let (session, calls, _inputs) = recording_live_session(root, "linked", &[link], None).await;
        let get_calls = Arc::new(AtomicUsize::new(0));
        let get_fetcher: github_notifications::Fetcher = {
            let get_calls = get_calls.clone();
            Arc::new(move |_| {
                let get_calls = get_calls.clone();
                Box::pin(async move {
                    get_calls.fetch_add(1, Ordering::SeqCst);
                    github_notifications::GhReply {
                        status: 200,
                        headers: github_notifications::GhHeaders::default(),
                        body: serde_json::to_vec(&serde_json::json!([
                            {
                                "id": "matched",
                                "repository": {"full_name": "acme/widget"},
                                "subject": {
                                    "title": "Match",
                                    "url": "https://api.github.com/repos/acme/widget/pulls/5",
                                    "type": "PullRequest",
                                },
                                "reason": "review_requested",
                                "updated_at": "2099-05-01T00:00:00Z",
                                "unread": true,
                            },
                            {
                                "id": "unlinked",
                                "repository": {"full_name": "acme/widget"},
                                "subject": {
                                    "title": "No session",
                                    "url": "https://api.github.com/repos/acme/widget/pulls/8",
                                    "type": "PullRequest",
                                },
                                "reason": "mention",
                                "updated_at": "2099-05-02T00:00:00Z",
                                "unread": true,
                            },
                        ]))
                        .unwrap(),
                        failure: None,
                    }
                })
            })
        };
        let notifications =
            github_notifications::GithubNotifications::with_fetcher(true, get_fetcher);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        notifications.set_delivery_sink(tx);
        let state = notification_state_with(root, notifications).await;
        state.registry.insert("linked".into(), session);
        let delivery = github_notifications::spawn_delivery(state.clone(), rx);

        state.github_notifications.query().await;
        wait_for_model_calls(&calls, 1).await;
        for _ in 0..400 {
            let response = state.github_notifications.query().await;
            let matched = response
                .items
                .iter()
                .find(|item| item.id == "matched")
                .unwrap();
            let unlinked = response
                .items
                .iter()
                .find(|item| item.id == "unlinked")
                .unwrap();
            if matched.delivered && !unlinked.delivery_pending {
                assert!(!matched.delivery_pending);
                assert!(!unlinked.delivered, "no matching session is not delivered");
                assert_eq!(get_calls.load(Ordering::SeqCst), 1);
                let _ = state.shutdown.send(());
                tokio::time::timeout(std::time::Duration::from_secs(2), delivery)
                    .await
                    .expect("delivery task exits with shutdown")
                    .unwrap();
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("delivered/delivery_pending flags did not settle in the API response");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn retry_delivery_success_marks_the_same_version_delivered() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let link = "https://github.com/acme/widget/pull/5";
        let flaky_db = root.join("flaky.db");
        let flaky_store = sqlite_session_store_at(root, &flaky_db, "flaky").await;
        let (session, calls, _inputs) =
            recording_live_session_with_store(root, "flaky", flaky_store, &[link], None).await;
        let get_fetcher: github_notifications::Fetcher = {
            let calls = Arc::new(AtomicUsize::new(0));
            Arc::new(move |_| {
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    github_notifications::GhReply {
                        status: 200,
                        headers: github_notifications::GhHeaders::default(),
                        body: serde_json::to_vec(&serde_json::json!([{
                            "id": "retry",
                            "repository": {"full_name": "acme/widget"},
                            "subject": {
                                "title": "Retry",
                                "url": "https://api.github.com/repos/acme/widget/pulls/5",
                                "type": "PullRequest",
                            },
                            "reason": "mention",
                            "updated_at": "2099-05-01T00:00:00Z",
                            "unread": true,
                        }]))
                        .unwrap(),
                        failure: None,
                    }
                })
            })
        };
        let notifications =
            github_notifications::GithubNotifications::with_fetcher(true, get_fetcher);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        notifications.set_delivery_sink(tx);
        let state = notification_state_with(root, notifications).await;
        state.registry.insert("flaky".into(), session);
        drop_session_refs_table(&flaky_db).await;
        let delivery = github_notifications::spawn_delivery(state.clone(), rx);
        state.github_notifications.query().await;
        // Let the initial delivery attempt fail (refs table missing).
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let failed = state.github_notifications.query().await;
        let item = &failed.items[0];
        assert!(!item.delivered, "discovery/matching is not delivery");
        assert!(
            !item.delivery_pending,
            "a failed initial attempt is not pending"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        restore_session_refs_with_link(root, &flaky_db, "flaky", link).await;
        wait_for_model_calls(&calls, 1).await;
        for _ in 0..400 {
            let response = state.github_notifications.query().await;
            if response.items[0].delivered {
                assert!(!response.items[0].delivery_pending);
                let _ = state.shutdown.send(());
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), delivery)
                    .await
                    .unwrap();
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("retry success did not mark the delivered version");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn watcher_and_queries_never_mark_notifications_read() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let get_calls = Arc::new(AtomicUsize::new(0));
        let mark_calls = Arc::new(AtomicUsize::new(0));
        let get_fetcher: github_notifications::Fetcher = {
            let get_calls = get_calls.clone();
            Arc::new(move |_| {
                let get_calls = get_calls.clone();
                Box::pin(async move {
                    get_calls.fetch_add(1, Ordering::SeqCst);
                    github_notifications::GhReply {
                        status: 200,
                        headers: github_notifications::GhHeaders::default(),
                        body: b"[]".to_vec(),
                        failure: None,
                    }
                })
            })
        };
        let mark_fetcher: github_notifications::Fetcher = {
            let mark_calls = mark_calls.clone();
            Arc::new(move |_| {
                let mark_calls = mark_calls.clone();
                Box::pin(async move {
                    mark_calls.fetch_add(1, Ordering::SeqCst);
                    github_notifications::GhReply::default()
                })
            })
        };
        let notifications = github_notifications::GithubNotifications::with_fetchers(
            true,
            get_fetcher,
            mark_fetcher,
        );
        let state = notification_state_with(root, notifications).await;
        let (session, _, _) = recording_live_session(
            root,
            "watched",
            &["https://github.com/acme/widget/pull/5"],
            None,
        )
        .await;
        state.registry.insert("watched".into(), session);
        let watcher = github_notifications::spawn_watcher(state.clone());
        for _ in 0..400 {
            if get_calls.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(get_calls.load(Ordering::SeqCst) >= 1);
        state.github_notifications.query().await;
        assert_eq!(
            mark_calls.load(Ordering::SeqCst),
            0,
            "no automatic path may ever call PUT notifications"
        );
        let _ = state.shutdown.send(());
        tokio::time::timeout(std::time::Duration::from_secs(2), watcher)
            .await
            .expect("watcher exits with shutdown")
            .unwrap();
        assert_eq!(mark_calls.load(Ordering::SeqCst), 0);
    }
    #[test]
    fn format_host_authority_brackets_ipv6_and_preserves_hostname() {
        assert_eq!(format_host_authority("::1", 8766), "[::1]:8766");
        assert_eq!(format_host_authority("127.0.0.1", 8766), "127.0.0.1:8766");
        assert_eq!(format_host_authority("localhost", 8766), "localhost:8766");
    }

    #[test]
    fn listen_hosts_prefers_cli_host_then_global_config_then_loopback_default() {
        let temp = tempfile::tempdir().unwrap();
        let factory =
            crate::session_factory::SessionFactory::test_factory(temp.path().to_path_buf());
        assert_eq!(
            listen_hosts(&factory, None).unwrap(),
            vec!["127.0.0.1".to_owned()],
            "no config keeps the historical loopback default"
        );
        assert_eq!(
            listen_hosts(&factory, Some("localhost")).unwrap(),
            vec!["localhost".to_owned()],
            "an explicit --host keeps its old single-host semantics"
        );

        let config: crate::config::Config =
            toml::from_str("[web]\nlisten = [\"127.0.0.1\", \"::1\"]\n").unwrap();
        let factory = crate::session_factory::SessionFactory::test_factory_with_config(
            temp.path().to_path_buf(),
            Some(config),
        );
        assert_eq!(
            listen_hosts(&factory, None).unwrap(),
            vec!["127.0.0.1".to_owned(), "::1".to_owned()],
            "global [web] listen replaces the default address"
        );
        assert_eq!(
            listen_hosts(&factory, Some("0.0.0.0")).unwrap(),
            vec!["0.0.0.0".to_owned()],
            "explicit --host overrides the configured list"
        );

        let invalid: crate::config::Config =
            toml::from_str("[web]\nlisten = [\"not-an-ip\"]\n").unwrap();
        let invalid_factory = crate::session_factory::SessionFactory::test_factory_with_config(
            temp.path().to_path_buf(),
            Some(invalid),
        );
        assert!(
            listen_hosts(&invalid_factory, Some("0.0.0.0")).is_err(),
            "--host must not bypass an invalid global [web] listen"
        );
    }

    /// `127.0.0.2` is a Linux-style loopback alias; macOS needs an explicit
    /// alias. Tests that need two loopback addresses probe it first instead
    /// of assuming it exists.
    async fn loopback_alias_available() -> bool {
        tokio::net::TcpListener::bind(("127.0.0.2", 0))
            .await
            .is_ok()
    }

    async fn http_request(host: &str, port: u16, path: &str, token: Option<&str>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect((host, port)).await.unwrap();
        let auth = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\n{auth}Connection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        String::from_utf8(response).unwrap()
    }

    #[tokio::test]
    async fn multi_listen_loopback_shares_one_port_and_serves_one_app_state() {
        if !loopback_alias_available().await {
            eprintln!(
                "skipping multi_listen_loopback_shares_one_port_and_serves_one_app_state: no 127.0.0.2 loopback alias on this platform"
            );
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let state = rooted_state(crate::session_factory::SessionFactory::test_factory(
            temp.path().to_path_buf(),
        ));
        let listeners = bind_listeners(vec!["127.0.0.1".to_owned(), "127.0.0.2".to_owned()], 0)
            .await
            .unwrap();
        assert_eq!(listeners.len(), 2);
        let port = listeners[0].listener.local_addr().unwrap().port();
        assert_ne!(port, 0, "port 0 resolves to one actual port");
        assert_eq!(
            listeners[1].listener.local_addr().unwrap().port(),
            port,
            "every listen address shares the same actual port"
        );
        assert_eq!(listeners[0].authority, format!("127.0.0.1:{port}"));
        assert_eq!(listeners[1].authority, format!("127.0.0.2:{port}"));

        // Drive the real production multi-listener server path.
        let handle = tokio::spawn(serve_listeners(listeners, state.clone()));

        let first = http_request("127.0.0.1", port, "/api/models", Some("sekrit")).await;
        let second = http_request("127.0.0.2", port, "/api/models", Some("sekrit")).await;
        assert!(first.starts_with("HTTP/1.1 200 OK"), "{first}");
        assert!(second.starts_with("HTTP/1.1 200 OK"), "{second}");
        assert_eq!(
            first.split("\r\n\r\n").nth(1),
            second.split("\r\n\r\n").nth(1),
            "both listeners serve the same app/state"
        );
        let unauthorized = http_request("127.0.0.2", port, "/api/models", None).await;
        assert!(
            unauthorized.starts_with("HTTP/1.1 401"),
            "auth is enforced on every listener: {unauthorized}"
        );

        let _ = state.shutdown.send(());
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("linked shutdown drains every listener")
            .expect("listener task did not panic")
            .expect("listener task returned no server error");
        for host in ["127.0.0.1", "127.0.0.2"] {
            assert!(
                tokio::net::TcpStream::connect((host, port)).await.is_err(),
                "listener on {host}:{port} must be closed after shutdown"
            );
        }
    }

    #[tokio::test]
    async fn bind_failure_names_the_address_and_releases_earlier_listeners() {
        // Occupy the second loopback address on an ephemeral port so the
        // second bind fails after the first address succeeded.
        let Ok(occupied) = tokio::net::TcpListener::bind(("127.0.0.2", 0)).await else {
            eprintln!(
                "skipping bind_failure_names_the_address_and_releases_earlier_listeners: no 127.0.0.2 loopback alias on this platform"
            );
            return;
        };
        let port = occupied.local_addr().unwrap().port();
        let error = match bind_listeners(vec!["127.0.0.1".to_owned(), "127.0.0.2".to_owned()], port)
            .await
        {
            Ok(_) => panic!("expected the occupied address to fail the bind"),
            Err(error) => error,
        };
        let text = format!("{error:#}");
        assert!(
            text.contains(&format!("cannot bind 127.0.0.2:{port}")),
            "the failing address must be named: {text}"
        );
        // Dropping the earlier bound listener leaves no partial service.
        let rebound = tokio::net::TcpListener::bind(("127.0.0.1", port)).await;
        assert!(
            rebound.is_ok(),
            "failed multi-bind must release earlier listeners: {rebound:?}"
        );
    }
}
