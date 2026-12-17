//! GitHub personal unread notifications for `POST /api/github/notifications`.
//!
//! Read-only by construction: the server runs ONE `gh api --include` GET of
//! `notifications?per_page=100` on the current `gh` login, never a shell,
//! never a second page, never a per-item body request, never a mark-read.
//! The feature is on by default. It is disabled by the global config
//! `[github] notifications = false` or by the released startup value
//! `E_AGENT_GITHUB_NOTIFICATIONS=0` (any other env value never overrides
//! TOML); both are read once at server startup, so a change requires a
//! restart. While disabled, no `gh` process is spawned.
//!
//! The cache is server-scoped, in memory only (lost on restart), and shared
//! by every API client. Concurrent requests and cancelled waiters coalesce
//! onto the same one-shot refresh task, so they cannot multiply `gh` calls or
//! burst through GitHub's rate limit. Revalidation sends the stored
//! `Last-Modified` header verbatim as `If-Modified-Since`, honours a `304`,
//! respects `X-Poll-Interval` (never below 60 s), `Retry-After`, and
//! `X-RateLimit-Reset`, and backs off exponentially after failures. A failed
//! refresh keeps the last successful items and reports a fixed Chinese
//! summary; raw `gh` output is never returned.

use std::ffi::OsStr;
#[cfg(test)]
use std::future::Future;
#[cfg(test)]
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

/// The GitHub notifications inbox: every link fallback, and the entry point
/// for anything beyond the first page (`has_more`).
pub const INBOX_URL: &str = "https://github.com/notifications";

const ENV_NAME: &str = "E_AGENT_GITHUB_NOTIFICATIONS";

/// One `gh` invocation may take this long before it is killed.
#[cfg(not(test))]
const GH_TIMEOUT: Duration = Duration::from_secs(15);

/// `X-Poll-Interval` is advisory; never poll faster than this.
const MIN_POLL_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// First failure backoff; doubles per consecutive failure up to the cap.
const BASE_ERROR_BACKOFF: Duration = Duration::from_secs(60);
const MAX_ERROR_BACKOFF: Duration = Duration::from_secs(900);
/// Upper bound for any wait derived from headers or timestamps: abnormal
/// values cannot overflow an `Instant` or pin refreshes indefinitely.
const MAX_WAIT: Duration = Duration::from_secs(86_400);

const ERR_RATE_LIMITED: &str = "GitHub 请求过于频繁（限流），已暂停刷新";
const ERR_FORBIDDEN: &str = "GitHub 拒绝访问（权限不足或应用未授权）";
const ERR_UNAUTHORIZED: &str = "GitHub 登录无效或已过期，请重新登录 gh";
const ERR_NOT_FOUND: &str = "GitHub 通知接口不可用（无法读取通知）";
const ERR_SERVER: &str = "GitHub 服务暂时不可用";
const ERR_TIMEOUT: &str = "请求 GitHub 超时";
const ERR_GH_SPAWN: &str = "无法运行 gh 命令，请确认已安装 gh";
const ERR_GH_IO: &str = "gh 命令执行失败，请确认已登录 GitHub";
const ERR_PARSE: &str = "GitHub 返回内容无法解析";
const ERR_NOT_MODIFIED_NO_CACHE: &str = "GitHub 返回 304 但本地没有缓存";
const ERR_OTHER: &str = "GitHub 请求失败";

/// The exact wire payload of `POST /api/github/notifications`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotificationsResponse {
    pub enabled: bool,
    pub items: Vec<NotificationItem>,
    pub retry_after_secs: u64,
    pub has_more: bool,
    pub error: Option<String>,
}

impl NotificationsResponse {
    fn disabled() -> Self {
        Self {
            enabled: false,
            items: Vec::new(),
            retry_after_secs: 0,
            has_more: false,
            error: None,
        }
    }
}

/// One unread notification from the first page, all reasons and subject
/// kinds kept. `url` is a constructed `https://github.com/...` PR/issue link,
/// or [`INBOX_URL`] when no safe link can be built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotificationItem {
    pub id: String,
    pub repo: String,
    pub title: String,
    pub reason: String,
    pub kind: String,
    pub url: String,
    pub updated_at: String,
}

/// One parsed `gh api --include` answer. `status` is 0 when no HTTP status
/// line was present; `failure` covers spawn/timeout before stdout existed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GhReply {
    pub status: u16,
    pub headers: GhHeaders,
    pub body: Vec<u8>,
    pub failure: Option<GhFailure>,
}

impl GhReply {
    fn failed(failure: GhFailure) -> Self {
        Self {
            failure: Some(failure),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhFailure {
    /// `gh` could not be spawned.
    Spawn,
    /// `gh` ran but produced no HTTP response.
    Io,
    /// The invocation exceeded its timeout and was killed.
    Timeout,
}

/// The response headers this endpoint reads (names are matched
/// case-insensitively).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GhHeaders {
    /// Stored and sent verbatim as `If-Modified-Since`.
    pub last_modified: Option<String>,
    pub poll_interval: Option<u64>,
    pub retry_after: Option<String>,
    pub rate_limit_reset: Option<i64>,
    pub rate_limit_remaining: Option<u64>,
    /// `Link` advertised `rel="next"`; only the first page is read.
    pub next_link: bool,
}

#[cfg(test)]
pub type FetchFuture = Pin<Box<dyn Future<Output = GhReply> + Send + 'static>>;
#[cfg(test)]
pub type Fetcher = Arc<dyn Fn(Option<String>) -> FetchFuture + Send + Sync>;

struct Cache {
    items: Vec<NotificationItem>,
    has_more: bool,
    last_modified: Option<String>,
}

struct Inner {
    cache: Option<Cache>,
    /// Earliest instant the next `gh` invocation is allowed.
    next_allowed: Option<Instant>,
    last_error: Option<String>,
    failure_streak: u32,
    in_flight: bool,
    /// Notified when an in-flight refresh finishes.
    done: watch::Sender<()>,
}

/// Server-scoped shared notifications cache with single-flight refreshes.
pub struct GithubNotifications {
    enabled: bool,
    inner: Mutex<Inner>,
    #[cfg(test)]
    fetcher: Option<Fetcher>,
}

impl Default for GithubNotifications {
    fn default() -> Self {
        Self::from_parts(false)
    }
}

impl GithubNotifications {
    fn from_parts(enabled: bool) -> Self {
        Self {
            enabled,
            inner: Mutex::new(Inner {
                cache: None,
                next_allowed: None,
                last_error: None,
                failure_streak: 0,
                in_flight: false,
                done: watch::channel(()).0,
            }),
            #[cfg(test)]
            fetcher: None,
        }
    }

    /// The production cache. `enabled` is the startup decision from the
    /// global `[github] notifications` switch and the released
    /// `E_AGENT_GITHUB_NOTIFICATIONS=0` override. When disabled no `gh`
    /// process is ever spawned and every query answers `enabled:false`.
    pub fn production(enabled: bool) -> Arc<Self> {
        Arc::new(Self::from_parts(enabled))
    }

    /// Test-only constructor injecting the dynamic fetcher. Production code
    /// calls the concrete `fetch_gh` async function directly.
    #[cfg(test)]
    pub fn with_fetcher(enabled: bool, fetcher: Fetcher) -> Arc<Self> {
        let mut state = Self::from_parts(enabled);
        state.fetcher = Some(fetcher);
        Arc::new(state)
    }

    #[cfg(test)]
    async fn fetch_reply(&self, if_modified_since: Option<String>) -> GhReply {
        match &self.fetcher {
            Some(fetcher) => fetcher(if_modified_since).await,
            None => panic!("a test-enabled GithubNotifications requires an injected mock fetcher"),
        }
    }

    #[cfg(not(test))]
    async fn fetch_reply(&self, if_modified_since: Option<String>) -> GhReply {
        fetch_gh(if_modified_since).await
    }

    /// Answer one `POST /api/github/notifications`.
    ///
    /// Concurrent callers share a single in-flight refresh. The refresh is a
    /// spawned task owning its own `Arc`, so a cancelled HTTP request only
    /// drops its waiter: the `gh` call still finishes and populates the
    /// shared cache/backoff, and the next request cannot start a second one.
    pub async fn query(self: &Arc<Self>) -> NotificationsResponse {
        if !self.enabled {
            return NotificationsResponse::disabled();
        }
        loop {
            let mut waiter = {
                let mut inner = self.inner.lock().unwrap();
                let now = Instant::now();
                if !inner.in_flight {
                    if let Some(next_allowed) = inner.next_allowed
                        && now < next_allowed
                    {
                        return response_from(&inner, now);
                    }
                    inner.in_flight = true;
                    let last_modified = inner
                        .cache
                        .as_ref()
                        .and_then(|cache| cache.last_modified.clone());
                    let state = self.clone();
                    tokio::spawn(async move {
                        let reply = state.fetch_reply(last_modified).await;
                        state.finish(reply);
                    });
                }
                let mut rx = inner.done.subscribe();
                let _ = rx.borrow_and_update();
                rx
            };
            let _ = waiter.changed().await;
        }
    }

    fn finish(&self, reply: GhReply) {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        apply_reply(&mut inner, reply, now);
        inner.in_flight = false;
        let _ = inner.done.send(());
    }
}

/// Resolve the startup switch from the global `[github] notifications` value
/// (already defaulted to true when absent) and the released environment
/// override: only the exact value `0` forces the feature off, while every
/// other env value (including `1`) leaves the TOML value unchanged.
pub fn enabled_from_config_and_env(toml_enabled: bool) -> bool {
    enabled_from_parts(toml_enabled, std::env::var_os(ENV_NAME).as_deref())
}

fn enabled_from_parts(toml_enabled: bool, env: Option<&OsStr>) -> bool {
    toml_enabled && enabled_from_var(env)
}

fn enabled_from_var(value: Option<&OsStr>) -> bool {
    value != Some(OsStr::new("0"))
}

fn response_from(inner: &Inner, now: Instant) -> NotificationsResponse {
    let retry_after_secs = inner
        .next_allowed
        .map(|at| ceil_secs(at.saturating_duration_since(now)))
        .unwrap_or(0);
    let (items, has_more) = match &inner.cache {
        Some(cache) => (cache.items.clone(), cache.has_more),
        None => (Vec::new(), false),
    };
    NotificationsResponse {
        enabled: true,
        items,
        retry_after_secs,
        has_more,
        error: inner.last_error.clone(),
    }
}

fn ceil_secs(duration: Duration) -> u64 {
    duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_nanos() > 0))
}

fn clamp_wait(wait: Duration) -> Duration {
    wait.min(MAX_WAIT)
}

fn wait_until(now: Instant, wait: Duration) -> Instant {
    let wait = clamp_wait(wait);
    now.checked_add(wait).unwrap_or_else(|| now + MAX_WAIT)
}

fn error_backoff(streak: u32) -> Duration {
    let shift = streak.saturating_sub(1).min(4);
    let secs = BASE_ERROR_BACKOFF
        .as_secs()
        .saturating_mul(1u64 << shift)
        .min(MAX_ERROR_BACKOFF.as_secs());
    Duration::from_secs(secs)
}

fn poll_wait(headers: &GhHeaders) -> Duration {
    let wait = headers
        .poll_interval
        .map(|secs| Duration::from_secs(secs.max(MIN_POLL_INTERVAL.as_secs())))
        .unwrap_or(DEFAULT_POLL_INTERVAL);
    clamp_wait(wait)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn reset_wait(reset_epoch: i64) -> Duration {
    let secs = reset_epoch.saturating_sub(unix_now()).max(1) as u64;
    clamp_wait(Duration::from_secs(secs))
}

fn parse_retry_after(raw: &str) -> Option<Duration> {
    let raw = raw.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(clamp_wait(Duration::from_secs(secs.max(1))));
    }
    chrono::DateTime::parse_from_rfc2822(raw).ok().map(|at| {
        let secs = at.timestamp().saturating_sub(unix_now()).max(1) as u64;
        clamp_wait(Duration::from_secs(secs))
    })
}

fn is_rate_limited(status: u16, headers: &GhHeaders) -> bool {
    status == 429 || headers.retry_after.is_some() || headers.rate_limit_remaining == Some(0)
}

/// Every failed refresh waits for the maximum of all applicable constraints:
/// exponential backoff, the 60 s floor, `X-Poll-Interval`, `Retry-After`, and
/// an exhausted quota's `X-RateLimit-Reset`. Short values never shorten the
/// wait, simultaneous headers always take the conservative maximum, and
/// abnormal values are clamped so they cannot overflow.
fn failure_wait(streak: u32, headers: &GhHeaders, status: u16) -> Duration {
    let mut wait = error_backoff(streak).max(MIN_POLL_INTERVAL);
    wait = wait.max(poll_wait(headers));
    if let Some(retry) = headers.retry_after.as_deref().and_then(parse_retry_after) {
        wait = wait.max(retry);
    }
    let quota_exhausted = headers.rate_limit_remaining == Some(0)
        || status == 429
        || (status == 403 && is_rate_limited(status, headers));
    if quota_exhausted && let Some(reset) = headers.rate_limit_reset {
        wait = wait.max(reset_wait(reset));
    }
    clamp_wait(wait)
}

fn apply_reply(inner: &mut Inner, reply: GhReply, now: Instant) {
    if let Some(failure) = reply.failure {
        record_failure(
            inner,
            failure_message(failure),
            now,
            &reply.headers,
            reply.status,
        );
        return;
    }
    match reply.status {
        200 => match parse_items(&reply.body) {
            Ok(items) => {
                let mut next = wait_until(now, poll_wait(&reply.headers));
                if reply.headers.rate_limit_remaining == Some(0)
                    && let Some(reset) = reply.headers.rate_limit_reset
                {
                    let reset_at = wait_until(now, reset_wait(reset));
                    if reset_at > next {
                        next = reset_at;
                    }
                }
                inner.cache = Some(Cache {
                    items,
                    has_more: reply.headers.next_link,
                    last_modified: reply.headers.last_modified.clone(),
                });
                inner.last_error = None;
                inner.failure_streak = 0;
                inner.next_allowed = Some(next);
            }
            Err(message) => record_failure(inner, message, now, &reply.headers, reply.status),
        },
        304 => {
            let Some(cache) = inner.cache.as_mut() else {
                record_failure(
                    inner,
                    ERR_NOT_MODIFIED_NO_CACHE,
                    now,
                    &reply.headers,
                    reply.status,
                );
                return;
            };
            if let Some(last_modified) = reply.headers.last_modified.clone() {
                cache.last_modified = Some(last_modified);
            }
            let mut next = wait_until(now, poll_wait(&reply.headers));
            if reply.headers.rate_limit_remaining == Some(0)
                && let Some(reset) = reply.headers.rate_limit_reset
            {
                let reset_at = wait_until(now, reset_wait(reset));
                if reset_at > next {
                    next = reset_at;
                }
            }
            inner.last_error = None;
            inner.failure_streak = 0;
            inner.next_allowed = Some(next);
        }
        403 | 429 => {
            if is_rate_limited(reply.status, &reply.headers) {
                record_failure(inner, ERR_RATE_LIMITED, now, &reply.headers, reply.status);
            } else {
                record_failure(inner, ERR_FORBIDDEN, now, &reply.headers, reply.status);
            }
        }
        401 => record_failure(inner, ERR_UNAUTHORIZED, now, &reply.headers, reply.status),
        404 => record_failure(inner, ERR_NOT_FOUND, now, &reply.headers, reply.status),
        500..=599 => record_failure(inner, ERR_SERVER, now, &reply.headers, reply.status),
        _ => record_failure(inner, ERR_OTHER, now, &reply.headers, reply.status),
    }
}

fn record_failure(
    inner: &mut Inner,
    message: &'static str,
    now: Instant,
    headers: &GhHeaders,
    status: u16,
) {
    inner.last_error = Some(message.to_owned());
    inner.failure_streak = inner.failure_streak.saturating_add(1);
    let wait = failure_wait(inner.failure_streak, headers, status);
    inner.next_allowed = Some(wait_until(now, wait));
}

fn failure_message(failure: GhFailure) -> &'static str {
    match failure {
        GhFailure::Timeout => ERR_TIMEOUT,
        GhFailure::Spawn => ERR_GH_SPAWN,
        GhFailure::Io => ERR_GH_IO,
    }
}

fn parse_items(body: &[u8]) -> Result<Vec<NotificationItem>, &'static str> {
    let value: Value = serde_json::from_slice(body).map_err(|_| ERR_PARSE)?;
    let array = value.as_array().ok_or(ERR_PARSE)?;
    array.iter().map(parse_item).collect()
}

fn valid_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(id) if !id.trim().is_empty() => Some(id.clone()),
        _ => None,
    }
}

fn parse_item(value: &Value) -> Result<NotificationItem, &'static str> {
    let object = value.as_object().ok_or(ERR_PARSE)?;
    let id = valid_id(object.get("id")).ok_or(ERR_PARSE)?;
    Ok(item_from_value(value, id))
}

fn item_from_value(value: &Value, id: String) -> NotificationItem {
    let repo = value
        .pointer("/repository/full_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let title = value
        .pointer("/subject/title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let reason = value
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let kind = value
        .pointer("/subject/type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let subject_url = value.pointer("/subject/url").and_then(Value::as_str);
    let url = safe_subject_url(&kind, &repo, subject_url).unwrap_or_else(|| INBOX_URL.to_owned());
    NotificationItem {
        id,
        repo,
        title,
        reason,
        kind,
        url,
        updated_at: value
            .get("updated_at")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

/// Only PR/issue subjects with a validated `owner/name` and a matching
/// GitHub API (or github.com) subject URL become a constructed web link.
/// Everything else falls back to the inbox entry.
fn safe_subject_url(kind: &str, repo: &str, subject_url: Option<&str>) -> Option<String> {
    let (web_segment, api_segment) = match kind {
        "PullRequest" => ("pull", "pulls"),
        "Issue" => ("issues", "issues"),
        _ => return None,
    };
    let (owner, name) = valid_repo(repo)?;
    let url = url::Url::parse(subject_url?).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let segments: Vec<&str> = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect();
    let matches_repo = |seg_owner: &str, seg_name: &str| {
        seg_owner.eq_ignore_ascii_case(owner) && seg_name.eq_ignore_ascii_case(name)
    };
    let number = match url.host_str()? {
        "api.github.com" => {
            if segments.len() != 5
                || segments[0] != "repos"
                || segments[3] != api_segment
                || !matches_repo(segments[1], segments[2])
            {
                return None;
            }
            segments[4]
        }
        "github.com" => {
            if segments.len() != 4
                || segments[2] != web_segment
                || !matches_repo(segments[0], segments[1])
            {
                return None;
            }
            segments[3]
        }
        _ => return None,
    };
    if number.is_empty() || number.len() > 18 || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let number: u64 = number.parse().ok()?;
    if number == 0 {
        return None;
    }
    Some(format!(
        "https://github.com/{owner}/{name}/{web_segment}/{number}"
    ))
}

fn valid_repo(repo: &str) -> Option<(&str, &str)> {
    let (owner, name) = repo.split_once('/')?;
    if name.contains('/') || !valid_repo_part(owner) || !valid_repo_part(name) {
        return None;
    }
    Some((owner, name))
}

fn valid_repo_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn has_rel_next(link: &str) -> bool {
    link.split(',').any(|entry| {
        entry.split(';').any(|param| {
            let Some(rest) = param.trim().strip_prefix("rel=") else {
                return false;
            };
            rest.trim_matches('"').eq_ignore_ascii_case("next")
        })
    })
}

fn gh_command_args(if_modified_since: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "api".to_owned(),
        "--hostname".to_owned(),
        "github.com".to_owned(),
        "--include".to_owned(),
        "--method".to_owned(),
        "GET".to_owned(),
    ];
    if let Some(value) = if_modified_since {
        args.push("-H".to_owned());
        args.push(format!("If-Modified-Since: {value}"));
    }
    args.push("notifications?per_page=100".to_owned());
    args
}

/// Production fetch: `gh api --include`, no shell, on the current `gh` login.
/// `gh` exits non-zero for a `304` while still printing the useful status
/// line and headers, so a non-zero exit is only fatal for a 2xx answer;
/// HTTP error statuses stay classified as HTTP errors.
#[cfg(not(test))]
async fn fetch_gh(if_modified_since: Option<String>) -> GhReply {
    let mut command = tokio::process::Command::new("gh");
    command.kill_on_drop(true);
    command.args(gh_command_args(if_modified_since.as_deref()));
    match tokio::time::timeout(GH_TIMEOUT, command.output()).await {
        Err(_) => GhReply::failed(GhFailure::Timeout),
        Ok(Err(_)) => GhReply::failed(GhFailure::Spawn),
        Ok(Ok(output)) => gh_reply_from_output(&output.stdout, output.status.success()),
    }
}

/// Interpret one `gh` stdout + exit status. Headers and body are split at
/// the byte level first, so valid response headers survive even when the body
/// is not UTF-8. A non-zero exit paired with a 2xx HTTP status and a corrupted
/// (non-UTF-8) 2xx body only set `failure`; `status` and `headers` stay intact
/// for [`failure_wait`]. A `304` (which `gh` reports with a non-zero exit) and
/// HTTP error statuses are preserved as-is.
fn gh_reply_from_output(stdout: &[u8], exit_success: bool) -> GhReply {
    let mut reply = parse_gh_output(stdout);
    if reply.status == 0 {
        reply.failure = Some(GhFailure::Io);
        return reply;
    }
    if (200..300).contains(&reply.status) {
        if std::str::from_utf8(&reply.body).is_err() {
            reply.failure = Some(GhFailure::Io);
            return reply;
        }
        if !exit_success {
            reply.failure = Some(GhFailure::Io);
        }
    }
    reply
}

/// Split a `gh api --include` output into its header block and body by bytes,
/// handling CRLF, LF, or a mix. Returns the whole input as headers when no
/// blank line is present.
fn split_headers_body(stdout: &[u8]) -> (&[u8], &[u8]) {
    let mut offset = 0;
    while offset < stdout.len() {
        let rest = &stdout[offset..];
        let line_len = rest
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(rest.len(), |position| position + 1);
        let mut line = &rest[..line_len];
        if line.ends_with(b"\n") {
            line = &line[..line.len() - 1];
        }
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() {
            return (&stdout[..offset], &stdout[offset + line_len..]);
        }
        offset += line_len;
    }
    (stdout, &[])
}

/// Parse one `gh api --include` stdout. The header block is parsed
/// independently of the body bytes; header names are matched
/// case-insensitively and `Last-Modified` is stored verbatim (apart from
/// surrounding whitespace).
fn parse_gh_output(stdout: &[u8]) -> GhReply {
    let (head_bytes, body) = split_headers_body(stdout);
    let mut reply = GhReply {
        body: body.to_vec(),
        ..GhReply::default()
    };
    let Ok(head) = std::str::from_utf8(head_bytes) else {
        return reply;
    };
    for line in head.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("HTTP/") {
            reply.status = rest
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            reply.headers = GhHeaders::default();
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "last-modified" => reply.headers.last_modified = Some(value.to_owned()),
            "x-poll-interval" => reply.headers.poll_interval = value.parse().ok(),
            "retry-after" => reply.headers.retry_after = Some(value.to_owned()),
            "x-ratelimit-reset" => reply.headers.rate_limit_reset = value.parse().ok(),
            "x-ratelimit-remaining" => reply.headers.rate_limit_remaining = value.parse().ok(),
            "link" => reply.headers.next_link = has_rel_next(value),
            _ => {}
        }
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockGh {
        calls: AtomicUsize,
        seen: Mutex<Vec<Option<String>>>,
        replies: Mutex<VecDeque<GhReply>>,
        gate: Option<Arc<tokio::sync::Semaphore>>,
        started: Arc<tokio::sync::Notify>,
    }

    impl MockGh {
        fn new(replies: Vec<GhReply>) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                seen: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.into()),
                gate: None,
                started: Arc::new(tokio::sync::Notify::new()),
            })
        }

        fn gated(replies: Vec<GhReply>) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                seen: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.into()),
                gate: Some(Arc::new(tokio::sync::Semaphore::new(0))),
                started: Arc::new(tokio::sync::Notify::new()),
            })
        }

        fn fetcher(self: &Arc<Self>) -> Fetcher {
            let mock = self.clone();
            Arc::new(move |if_modified_since| {
                let mock = mock.clone();
                Box::pin(async move {
                    mock.calls.fetch_add(1, Ordering::SeqCst);
                    mock.seen.lock().unwrap().push(if_modified_since);
                    mock.started.notify_one();
                    if let Some(gate) = &mock.gate {
                        let _permit = gate.acquire().await.expect("test gate");
                    }
                    mock.replies.lock().unwrap().pop_front().unwrap_or_default()
                })
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn seen(&self) -> Vec<Option<String>> {
            self.seen.lock().unwrap().clone()
        }
    }

    fn ok(body: Value) -> GhReply {
        GhReply {
            status: 200,
            headers: GhHeaders::default(),
            body: serde_json::to_vec(&body).unwrap(),
            failure: None,
        }
    }

    fn notification(
        id: &str,
        repo: &str,
        title: &str,
        kind: &str,
        subject_url: &str,
        reason: &str,
    ) -> Value {
        json!({
            "id": id,
            "repository": {"full_name": repo},
            "subject": {"title": title, "url": subject_url, "type": kind},
            "reason": reason,
            "updated_at": "2024-05-01T00:00:00Z",
        })
    }

    #[test]
    fn environment_defaults_on_and_only_exact_zero_disables() {
        assert!(enabled_from_var(None), "unset defaults to enabled");
        assert!(enabled_from_var(Some(OsStr::new("1"))), "1 stays enabled");
        for value in [
            Some(""),
            Some("true"),
            Some("false"),
            Some("0 "),
            Some(" 0"),
        ] {
            let value = value.map(OsStr::new);
            assert!(enabled_from_var(value), "{value:?}");
        }
        assert!(
            !enabled_from_var(Some(OsStr::new("0"))),
            "0 is the only disabling value"
        );
    }

    #[test]
    fn config_and_env_switch_combinations() {
        // Config true (or the absent-config default true) stays enabled for
        // every env value except the exact released "0".
        for value in [
            None,
            Some(""),
            Some("1"),
            Some("true"),
            Some("false"),
            Some("0 "),
            Some(" 0"),
        ] {
            let env = value.map(OsStr::new);
            assert!(
                enabled_from_parts(true, env),
                "config true + env {value:?} must stay enabled"
            );
        }
        assert!(
            !enabled_from_parts(true, Some(OsStr::new("0"))),
            "env 0 forces off even when config says true"
        );
        // Config false stays disabled for every env value; env "1" or any
        // other non-zero value never overrides the TOML value.
        for value in [
            None,
            Some(""),
            Some("1"),
            Some("true"),
            Some("false"),
            Some("0"),
        ] {
            let env = value.map(OsStr::new);
            assert!(
                !enabled_from_parts(false, env),
                "config false + env {value:?} must stay disabled"
            );
        }
    }

    #[tokio::test]
    async fn disabled_instance_never_calls_the_fetcher() {
        let mock = MockGh::new(vec![ok(json!([]))]);
        let notifications = GithubNotifications::with_fetcher(false, mock.fetcher());
        let response = notifications.query().await;
        assert_eq!(mock.calls(), 0);
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            json!({
                "enabled": false,
                "items": [],
                "retry_after_secs": 0,
                "has_more": false,
                "error": null,
            })
        );
    }

    #[tokio::test]
    async fn first_page_keeps_every_reason_and_constructs_only_safe_github_links() {
        let mut reply = ok(json!([
            notification(
                "1",
                "acme/widget",
                "Review me",
                "PullRequest",
                "https://api.github.com/repos/acme/widget/pulls/42",
                "review_requested",
            ),
            notification(
                "2",
                "acme/widget",
                "Issue title",
                "Issue",
                "https://api.github.com/repos/acme/widget/issues/7",
                "mention",
            ),
            notification(
                "3",
                "acme/widget",
                "Discussion title",
                "Discussion",
                "https://api.github.com/repos/acme/widget/discussions/3",
                "subscribed",
            ),
            notification(
                "4",
                "../evil",
                "Bad repo",
                "PullRequest",
                "https://api.github.com/repos/acme/widget/pulls/9",
                "state_change",
            ),
            notification(
                "5",
                "acme/widget",
                "Cross host",
                "PullRequest",
                "https://evil.example/acme/widget/pulls/9",
                "author",
            ),
            notification(
                "6",
                "acme/widget",
                "Bad number",
                "Issue",
                "https://api.github.com/repos/acme/widget/issues/abc",
                "team_mention",
            ),
            notification(
                "7",
                "acme/widget",
                "Unknown kind",
                "FutureThing",
                "https://api.github.com/repos/acme/widget/future/1",
                "custom",
            ),
        ]));
        reply.headers.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".to_owned());
        reply.headers.poll_interval = Some(60);
        reply.headers.next_link = true;
        let mock = MockGh::new(vec![reply]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());

        let response = notifications.query().await;

        assert_eq!(mock.calls(), 1);
        assert_eq!(mock.seen(), vec![None]);
        assert!(response.enabled);
        assert_eq!(
            response.items.len(),
            7,
            "no reason or subject kind is filtered"
        );
        assert_eq!(response.items[0].id, "1");
        assert_eq!(response.items[0].repo, "acme/widget");
        assert_eq!(response.items[0].title, "Review me");
        assert_eq!(response.items[0].reason, "review_requested");
        assert_eq!(response.items[0].kind, "PullRequest");
        assert_eq!(
            response.items[0].url,
            "https://github.com/acme/widget/pull/42"
        );
        assert_eq!(response.items[0].updated_at, "2024-05-01T00:00:00Z");
        assert_eq!(
            response.items[1].url,
            "https://github.com/acme/widget/issues/7"
        );
        assert_eq!(response.items[2].kind, "Discussion");
        assert_eq!(response.items[2].url, INBOX_URL);
        assert_eq!(response.items[3].url, INBOX_URL);
        assert_eq!(response.items[4].url, INBOX_URL);
        assert_eq!(response.items[5].url, INBOX_URL);
        assert_eq!(response.items[6].kind, "FutureThing");
        assert_eq!(response.items[6].reason, "custom");
        assert_eq!(response.items[6].url, INBOX_URL);
        assert!(response.has_more);
        assert_eq!(response.retry_after_secs, 60);
        assert_eq!(response.error, None);
    }

    #[tokio::test(start_paused = true)]
    async fn last_modified_is_sent_verbatim_and_304_keeps_the_last_items() {
        let mut first = ok(json!([notification(
            "1",
            "acme/widget",
            "One",
            "PullRequest",
            "https://api.github.com/repos/acme/widget/pulls/1",
            "mention",
        )]));
        first.headers.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".to_owned());
        first.headers.poll_interval = Some(60);
        first.headers.next_link = true;
        let not_modified = GhReply {
            status: 304,
            headers: GhHeaders {
                poll_interval: Some(120),
                ..GhHeaders::default()
            },
            body: Vec::new(),
            failure: None,
        };
        let mock = MockGh::new(vec![first, not_modified]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());

        let initial = notifications.query().await;
        assert_eq!(mock.calls(), 1);
        assert_eq!(initial.retry_after_secs, 60);

        // Inside the poll window the shared cache answers without gh.
        let cached = notifications.query().await;
        assert_eq!(mock.calls(), 1);
        assert_eq!(cached.items, initial.items);

        tokio::time::advance(Duration::from_secs(60)).await;
        let after = notifications.query().await;

        assert_eq!(mock.calls(), 2);
        assert_eq!(
            mock.seen()[1].as_deref(),
            Some("Wed, 21 Oct 2015 07:28:00 GMT")
        );
        assert_eq!(after.items, initial.items);
        assert!(after.has_more, "304 preserves the last has_more");
        assert_eq!(after.error, None);
        assert_eq!(after.retry_after_secs, 120);
    }

    #[tokio::test(start_paused = true)]
    async fn poll_interval_has_a_sixty_second_floor_and_honors_larger_values() {
        let mut first = ok(json!([]));
        first.headers.poll_interval = Some(10);
        let mut second = ok(json!([]));
        second.headers.poll_interval = Some(300);
        let mock = MockGh::new(vec![first, second]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());

        let response = notifications.query().await;
        assert_eq!(response.retry_after_secs, 60, "10s is raised to 60s");
        assert_eq!(mock.calls(), 1);

        tokio::time::advance(Duration::from_secs(59)).await;
        let cached = notifications.query().await;
        assert_eq!(cached.retry_after_secs, 1);
        assert_eq!(mock.calls(), 1, "still inside the 60s floor");

        tokio::time::advance(Duration::from_secs(1)).await;
        let refreshed = notifications.query().await;
        assert_eq!(mock.calls(), 2);
        assert_eq!(refreshed.retry_after_secs, 300);
    }

    #[tokio::test]
    async fn concurrent_requests_coalesce_and_a_cancelled_client_cannot_burst_gh() {
        let mock = MockGh::gated(vec![ok(json!([notification(
            "1",
            "acme/widget",
            "One",
            "Issue",
            "https://api.github.com/repos/acme/widget/issues/1",
            "mention",
        )]))]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());

        let first = tokio::spawn({
            let notifications = notifications.clone();
            async move { notifications.query().await }
        });
        mock.started.notified().await;
        let second = tokio::spawn({
            let notifications = notifications.clone();
            async move { notifications.query().await }
        });
        let third = tokio::spawn({
            let notifications = notifications.clone();
            async move { notifications.query().await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        // Client cancellation drops only the waiter, not the shared fetch.
        first.abort();
        let _ = first.await;
        mock.gate.as_ref().unwrap().add_permits(1);

        let second = second.await.unwrap();
        let third = third.await.unwrap();
        assert_eq!(mock.calls(), 1, "one shared gh call for all waiters");
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items, third.items);
        assert_eq!(second.retry_after_secs, 60);
        assert_eq!(third.retry_after_secs, 60);

        // A later request is served by the cache, not by another gh call.
        let cached = notifications.query().await;
        assert_eq!(mock.calls(), 1);
        assert_eq!(cached.items, second.items);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_after_rate_limit_blocks_and_keeps_last_items_then_recovers() {
        let first = ok(json!([notification(
            "1",
            "acme/widget",
            "One",
            "PullRequest",
            "https://api.github.com/repos/acme/widget/pulls/1",
            "mention",
        )]));
        let limited = GhReply {
            status: 429,
            headers: GhHeaders {
                retry_after: Some("120".to_owned()),
                rate_limit_remaining: Some(0),
                ..GhHeaders::default()
            },
            body: b"{\"message\":\"LEAKME_SECRET\"}".to_vec(),
            failure: None,
        };
        let recovered = ok(json!([notification(
            "2",
            "acme/widget",
            "Two",
            "Issue",
            "https://api.github.com/repos/acme/widget/issues/2",
            "mention",
        )]));
        let mock = MockGh::new(vec![first, limited, recovered]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());

        let initial = notifications.query().await;
        tokio::time::advance(Duration::from_secs(60)).await;
        let blocked = notifications.query().await;

        assert_eq!(mock.calls(), 2);
        assert_eq!(
            blocked.items, initial.items,
            "last result survives the limit"
        );
        assert_eq!(blocked.error.as_deref(), Some(ERR_RATE_LIMITED));
        assert_eq!(blocked.retry_after_secs, 120);
        assert!(
            !serde_json::to_string(&blocked)
                .unwrap()
                .contains("LEAKME_SECRET")
        );

        tokio::time::advance(Duration::from_secs(60)).await;
        let still_blocked = notifications.query().await;
        assert_eq!(
            mock.calls(),
            2,
            "a concurrent/follow-up request cannot burst gh"
        );
        assert_eq!(still_blocked.retry_after_secs, 60);
        assert_eq!(still_blocked.items, initial.items);
        assert_eq!(still_blocked.error, blocked.error);

        tokio::time::advance(Duration::from_secs(60)).await;
        let recovered = notifications.query().await;
        assert_eq!(mock.calls(), 3);
        assert_eq!(recovered.items[0].id, "2");
        assert_eq!(recovered.error, None);
        assert_eq!(recovered.retry_after_secs, 60);
    }

    #[tokio::test]
    async fn primary_rate_limit_reset_and_permission_403_are_distinguished() {
        let reset = unix_now() + 300;
        let limited = GhReply {
            status: 403,
            headers: GhHeaders {
                rate_limit_remaining: Some(0),
                rate_limit_reset: Some(reset),
                ..GhHeaders::default()
            },
            body: b"LEAKME_SECRET".to_vec(),
            failure: None,
        };
        let mock = MockGh::new(vec![limited]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
        let response = notifications.query().await;
        assert_eq!(mock.calls(), 1);
        assert_eq!(response.error.as_deref(), Some(ERR_RATE_LIMITED));
        assert!(
            (290..=300).contains(&response.retry_after_secs),
            "retry_after_secs = {}",
            response.retry_after_secs
        );
        assert!(
            !serde_json::to_string(&response)
                .unwrap()
                .contains("LEAKME_SECRET")
        );

        let permission = GhReply {
            status: 403,
            headers: GhHeaders {
                rate_limit_remaining: Some(4_000),
                rate_limit_reset: Some(unix_now() + 300),
                ..GhHeaders::default()
            },
            body: b"LEAKME_SECRET".to_vec(),
            failure: None,
        };
        let mock = MockGh::new(vec![permission]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
        let response = notifications.query().await;
        assert_eq!(response.error.as_deref(), Some(ERR_FORBIDDEN));
        assert_eq!(response.retry_after_secs, 60);
        assert!(
            !serde_json::to_string(&response)
                .unwrap()
                .contains("LEAKME_SECRET")
        );
    }

    #[tokio::test]
    async fn exhausted_remaining_on_a_success_waits_for_the_reset() {
        let reset = unix_now() + 300;
        let mut reply = ok(json!([]));
        reply.headers.rate_limit_remaining = Some(0);
        reply.headers.rate_limit_reset = Some(reset);
        reply.headers.poll_interval = Some(60);
        let mock = MockGh::new(vec![reply]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
        let response = notifications.query().await;
        assert!(
            (290..=300).contains(&response.retry_after_secs),
            "retry_after_secs = {}",
            response.retry_after_secs
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failures_keep_last_items_back_off_exponentially_and_hide_raw_output() {
        let first = ok(json!([notification(
            "1",
            "acme/widget",
            "One",
            "PullRequest",
            "https://api.github.com/repos/acme/widget/pulls/1",
            "mention",
        )]));
        let invalid = GhReply {
            status: 200,
            headers: GhHeaders::default(),
            body: b"not json LEAKME_SECRET".to_vec(),
            failure: None,
        };
        let server_error = GhReply {
            status: 500,
            headers: GhHeaders::default(),
            body: b"LEAKME_SECRET".to_vec(),
            failure: None,
        };
        let timeout = GhReply::failed(GhFailure::Timeout);
        let recovered = ok(json!([notification(
            "2",
            "acme/widget",
            "Two",
            "Issue",
            "https://api.github.com/repos/acme/widget/issues/2",
            "mention",
        )]));
        let mock = MockGh::new(vec![first, invalid, server_error, timeout, recovered]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());

        let initial = notifications.query().await;
        assert_eq!(initial.items.len(), 1);

        tokio::time::advance(Duration::from_secs(60)).await;
        let bad = notifications.query().await;
        assert_eq!(bad.items, initial.items);
        assert_eq!(bad.error.as_deref(), Some(ERR_PARSE));
        assert_eq!(bad.retry_after_secs, 60);
        assert!(
            !serde_json::to_string(&bad)
                .unwrap()
                .contains("LEAKME_SECRET")
        );

        tokio::time::advance(Duration::from_secs(60)).await;
        let bad = notifications.query().await;
        assert_eq!(bad.items, initial.items);
        assert_eq!(bad.error.as_deref(), Some(ERR_SERVER));
        assert_eq!(bad.retry_after_secs, 120);
        assert!(
            !serde_json::to_string(&bad)
                .unwrap()
                .contains("LEAKME_SECRET")
        );

        tokio::time::advance(Duration::from_secs(120)).await;
        let bad = notifications.query().await;
        assert_eq!(bad.items, initial.items);
        assert_eq!(bad.error.as_deref(), Some(ERR_TIMEOUT));
        assert_eq!(bad.retry_after_secs, 240);

        tokio::time::advance(Duration::from_secs(240)).await;
        let good = notifications.query().await;
        assert_eq!(good.items[0].id, "2");
        assert_eq!(good.error, None);
        assert_eq!(good.retry_after_secs, 60);
        assert_eq!(mock.calls(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn unauthorized_and_missing_gh_report_safe_chinese_summaries() {
        for (reply, expected) in [
            (
                GhReply {
                    status: 401,
                    headers: GhHeaders::default(),
                    body: b"LEAKME_SECRET".to_vec(),
                    failure: None,
                },
                ERR_UNAUTHORIZED,
            ),
            (GhReply::failed(GhFailure::Spawn), ERR_GH_SPAWN),
            (GhReply::failed(GhFailure::Io), ERR_GH_IO),
        ] {
            let mock = MockGh::new(vec![reply]);
            let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
            let response = notifications.query().await;
            assert!(response.enabled);
            assert_eq!(response.error.as_deref(), Some(expected));
            assert!(response.items.is_empty());
            assert!(response.retry_after_secs >= 60);
            assert!(
                !serde_json::to_string(&response)
                    .unwrap()
                    .contains("LEAKME_SECRET")
            );
        }
    }

    #[test]
    fn gh_command_line_is_shell_free_and_matches_the_required_base_arguments() {
        assert_eq!(
            gh_command_args(None),
            vec![
                "api",
                "--hostname",
                "github.com",
                "--include",
                "--method",
                "GET",
                "notifications?per_page=100",
            ]
        );
        assert_eq!(
            gh_command_args(Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            vec![
                "api",
                "--hostname",
                "github.com",
                "--include",
                "--method",
                "GET",
                "-H",
                "If-Modified-Since: Wed, 21 Oct 2015 07:28:00 GMT",
                "notifications?per_page=100",
            ]
        );
    }

    #[test]
    fn parse_gh_output_handles_crlf_lf_case_and_all_read_headers() {
        let crlf = concat!(
            "HTTP/2.0 200 OK\r\n",
            "LAST-MODIFIED: Wed, 21 Oct 2015 07:28:00 GMT\r\n",
            "x-poll-interval: 90\r\n",
            "X-RateLimit-Remaining: 0\r\n",
            "X-RateLimit-Reset: 1700000060\r\n",
            "Link: <https://api.github.com/notifications?page=2>; rel=\"next\"\r\n",
            "\r\n",
            "[{\"id\":\"1\"}]"
        );
        let reply = parse_gh_output(crlf.as_bytes());
        assert_eq!(reply.status, 200);
        assert_eq!(
            reply.headers.last_modified.as_deref(),
            Some("Wed, 21 Oct 2015 07:28:00 GMT")
        );
        assert_eq!(reply.headers.poll_interval, Some(90));
        assert_eq!(reply.headers.rate_limit_remaining, Some(0));
        assert_eq!(reply.headers.rate_limit_reset, Some(1_700_000_060));
        assert!(reply.headers.next_link);
        assert_eq!(reply.body, b"[{\"id\":\"1\"}]");

        let lf = concat!(
            "HTTP/1.1 304 Not Modified\n",
            "last-modified: Wed, 21 Oct 2015 07:28:00 GMT\n",
            "retry-after: 45\n",
            "link: <https://api.github.com/notifications?page=2>; rel=next\n",
            "\n"
        );
        let reply = parse_gh_output(lf.as_bytes());
        assert_eq!(reply.status, 304);
        assert_eq!(
            reply.headers.last_modified.as_deref(),
            Some("Wed, 21 Oct 2015 07:28:00 GMT")
        );
        assert_eq!(reply.headers.retry_after.as_deref(), Some("45"));
        assert!(reply.headers.next_link);
        assert!(reply.body.is_empty());

        let broken = parse_gh_output(b"not an HTTP answer");
        assert_eq!(broken.status, 0);
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        assert_eq!(parse_retry_after("45"), Some(Duration::from_secs(45)));
        assert_eq!(parse_retry_after("0"), Some(Duration::from_secs(1)));
        assert_eq!(parse_retry_after("nonsense"), None);
        let date = chrono::DateTime::from_timestamp(unix_now() + 120, 0)
            .unwrap()
            .to_rfc2822();
        let parsed = parse_retry_after(&date).unwrap();
        assert!((110..=120).contains(&parsed.as_secs()));
    }

    #[tokio::test(start_paused = true)]
    async fn failure_wait_is_the_maximum_of_backoff_floor_poll_retry_and_reset() {
        let reset = unix_now() + 300;
        let mixed = GhReply {
            status: 503,
            headers: GhHeaders {
                retry_after: Some("5".to_owned()),
                poll_interval: Some(120),
                rate_limit_remaining: Some(0),
                rate_limit_reset: Some(reset),
                ..GhHeaders::default()
            },
            body: b"LEAKME_SECRET".to_vec(),
            failure: None,
        };
        let mock = MockGh::new(vec![mixed]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
        let response = notifications.query().await;
        assert_eq!(response.error.as_deref(), Some(ERR_SERVER));
        assert!(
            (290..=300).contains(&response.retry_after_secs),
            "503 takes the exhausted-quota reset: {}",
            response.retry_after_secs
        );
        assert!(
            !serde_json::to_string(&response)
                .unwrap()
                .contains("LEAKME_SECRET")
        );

        let retry_dominates = GhReply {
            status: 503,
            headers: GhHeaders {
                retry_after: Some("400".to_owned()),
                poll_interval: Some(120),
                rate_limit_remaining: Some(0),
                rate_limit_reset: Some(unix_now() + 300),
                ..GhHeaders::default()
            },
            body: Vec::new(),
            failure: None,
        };
        let mock = MockGh::new(vec![retry_dominates]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
        let response = notifications.query().await;
        assert_eq!(response.error.as_deref(), Some(ERR_SERVER));
        assert!(
            (390..=400).contains(&response.retry_after_secs),
            "the largest simultaneous header wins: {}",
            response.retry_after_secs
        );

        let short_retry = GhReply {
            status: 429,
            headers: GhHeaders {
                retry_after: Some("5".to_owned()),
                ..GhHeaders::default()
            },
            body: Vec::new(),
            failure: None,
        };
        let mock = MockGh::new(vec![short_retry]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
        let response = notifications.query().await;
        assert_eq!(response.error.as_deref(), Some(ERR_RATE_LIMITED));
        assert_eq!(
            response.retry_after_secs, 60,
            "a short Retry-After cannot undercut the 60s floor"
        );

        let bad_parse = GhReply {
            status: 200,
            headers: GhHeaders {
                poll_interval: Some(180),
                retry_after: Some("5".to_owned()),
                ..GhHeaders::default()
            },
            body: b"not json".to_vec(),
            failure: None,
        };
        let mock = MockGh::new(vec![bad_parse]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
        let response = notifications.query().await;
        assert_eq!(response.error.as_deref(), Some(ERR_PARSE));
        assert_eq!(
            response.retry_after_secs, 180,
            "a parse failure still honours X-Poll-Interval"
        );
    }

    #[tokio::test]
    async fn absurd_header_values_are_clamped_without_overflow() {
        let reply = GhReply {
            status: 429,
            headers: GhHeaders {
                retry_after: Some(u64::MAX.to_string()),
                poll_interval: Some(u64::MAX),
                rate_limit_remaining: Some(0),
                rate_limit_reset: Some(i64::MAX),
                ..GhHeaders::default()
            },
            body: Vec::new(),
            failure: None,
        };
        let mock = MockGh::new(vec![reply]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
        let response = notifications.query().await;
        assert_eq!(response.error.as_deref(), Some(ERR_RATE_LIMITED));
        assert_eq!(response.retry_after_secs, MAX_WAIT.as_secs());

        let mut success = ok(json!([]));
        success.headers.poll_interval = Some(u64::MAX);
        let mock = MockGh::new(vec![success]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
        let response = notifications.query().await;
        assert_eq!(response.error, None);
        assert_eq!(response.retry_after_secs, MAX_WAIT.as_secs());
    }

    #[tokio::test(start_paused = true)]
    async fn bad_exit_invalid_utf8_and_malformed_records_never_overwrite_the_cache() {
        let stdout_200 = b"HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n[]";
        assert_eq!(gh_reply_from_output(stdout_200, true).status, 200);
        let nonzero_200 = gh_reply_from_output(stdout_200, false);
        assert_eq!(nonzero_200.failure, Some(GhFailure::Io));
        assert_eq!(nonzero_200.status, 200);
        let not_modified = b"HTTP/2.0 304 Not Modified\r\nRetry-After: 600\r\n\r\n";
        let reply = gh_reply_from_output(not_modified, false);
        assert_eq!(reply.status, 304);
        assert_eq!(reply.failure, None);
        assert_eq!(reply.headers.retry_after.as_deref(), Some("600"));
        let unauthorized = b"HTTP/2.0 401 Unauthorized\r\nRetry-After: 600\r\n\r\n";
        let reply = gh_reply_from_output(unauthorized, false);
        assert_eq!(reply.status, 401);
        assert_eq!(reply.failure, None);
        assert_eq!(reply.headers.retry_after.as_deref(), Some("600"));
        let invalid_utf8 = b"HTTP/2.0 200 OK\r\n\r\n[\xff]";
        assert_eq!(parse_gh_output(invalid_utf8).status, 200);
        let invalid_reply = gh_reply_from_output(invalid_utf8, true);
        assert_eq!(invalid_reply.failure, Some(GhFailure::Io));
        assert_eq!(invalid_reply.status, 200);

        let initial = ok(json!([notification(
            "1",
            "acme/widget",
            "One",
            "PullRequest",
            "https://api.github.com/repos/acme/widget/pulls/1",
            "mention",
        )]));
        let malformed = [
            (b"[null]".as_slice(), ERR_PARSE),
            (b"[{}]".as_slice(), ERR_PARSE),
            (b"[{\"id\":\"\"}]".as_slice(), ERR_PARSE),
            (b"[{\"id\":\"   \"}]".as_slice(), ERR_PARSE),
            (b"[{\"id\":null}]".as_slice(), ERR_PARSE),
            (b"[{\"id\":123}]".as_slice(), ERR_PARSE),
            (b"[{\"id\":\"valid\"},{}]".as_slice(), ERR_PARSE),
        ];
        for (body, expected) in malformed {
            let bad = GhReply {
                status: 200,
                headers: GhHeaders::default(),
                body: body.to_vec(),
                failure: None,
            };
            let mock = MockGh::new(vec![initial.clone(), bad]);
            let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
            let before = notifications.query().await;
            assert_eq!(before.items.len(), 1);
            tokio::time::advance(Duration::from_secs(60)).await;
            let after = notifications.query().await;
            assert_eq!(mock.calls(), 2);
            assert_eq!(after.items, before.items, "{body:?}");
            assert_eq!(after.error.as_deref(), Some(expected), "{body:?}");
        }

        for (bad_reply, expected) in [(nonzero_200, ERR_GH_IO), (invalid_reply, ERR_GH_IO)] {
            let mock = MockGh::new(vec![initial.clone(), bad_reply]);
            let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
            let before = notifications.query().await;
            assert_eq!(before.items.len(), 1);
            tokio::time::advance(Duration::from_secs(60)).await;
            let after = notifications.query().await;
            assert_eq!(mock.calls(), 2);
            assert_eq!(after.items, before.items);
            assert_eq!(after.error.as_deref(), Some(expected));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn nonzero_exit_200_with_retry_after_keeps_headers_and_cache_then_waits_600s() {
        let stdout = concat!(
            "HTTP/2.0 200 OK\r\n",
            "Content-Type: application/json\r\n",
            "Retry-After: 600\r\n",
            "\r\n",
            "[]"
        );
        let reply = gh_reply_from_output(stdout.as_bytes(), false);
        assert_eq!(reply.status, 200);
        assert_eq!(reply.failure, Some(GhFailure::Io));
        assert_eq!(reply.headers.retry_after.as_deref(), Some("600"));

        let initial = ok(json!([notification(
            "1",
            "acme/widget",
            "One",
            "PullRequest",
            "https://api.github.com/repos/acme/widget/pulls/1",
            "mention",
        )]));
        let mock = MockGh::new(vec![initial.clone(), reply]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
        let before = notifications.query().await;
        assert_eq!(before.items.len(), 1);
        tokio::time::advance(Duration::from_secs(60)).await;
        let after = notifications.query().await;
        assert_eq!(mock.calls(), 2);
        assert_eq!(
            after.items, before.items,
            "failure does not overwrite the cache"
        );
        assert_eq!(after.error.as_deref(), Some(ERR_GH_IO));
        assert!(
            after.retry_after_secs >= 600,
            "Retry-After must survive as the failure wait: {}",
            after.retry_after_secs
        );
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_utf8_200_body_with_retry_after_keeps_headers_and_cache_then_waits_600s() {
        let stdout = b"HTTP/2.0 200 OK\r\nRetry-After: 600\r\n\r\n[\xff]";
        let reply = gh_reply_from_output(stdout, true);
        assert_eq!(reply.status, 200);
        assert_eq!(reply.headers.retry_after.as_deref(), Some("600"));
        assert_eq!(reply.failure, Some(GhFailure::Io));
        assert_eq!(reply.body, b"[\xff]");

        let initial = ok(json!([notification(
            "1",
            "acme/widget",
            "One",
            "Issue",
            "https://api.github.com/repos/acme/widget/issues/1",
            "mention",
        )]));
        let mock = MockGh::new(vec![initial.clone(), reply]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());
        let before = notifications.query().await;
        assert_eq!(before.items.len(), 1);
        tokio::time::advance(Duration::from_secs(60)).await;
        let after = notifications.query().await;
        assert_eq!(mock.calls(), 2);
        assert_eq!(
            after.items, before.items,
            "failure does not overwrite the cache"
        );
        assert_eq!(after.error.as_deref(), Some(ERR_GH_IO));
        assert!(
            after.retry_after_secs >= 600,
            "Retry-After must survive as the failure wait: {}",
            after.retry_after_secs
        );
    }
    #[tokio::test(start_paused = true)]
    async fn legal_empty_page_replaces_the_cache_and_keeps_success_state() {
        let mut first_reply = ok(json!([notification(
            "1",
            "acme/widget",
            "One",
            "PullRequest",
            "https://api.github.com/repos/acme/widget/pulls/1",
            "mention",
        )]));
        first_reply.headers.next_link = true;
        let mut empty = ok(json!([]));
        empty.headers.next_link = false;
        empty.headers.last_modified = Some("Thu, 01 Jan 1970 00:00:00 GMT".to_owned());
        let mock = MockGh::new(vec![first_reply, empty]);
        let notifications = GithubNotifications::with_fetcher(true, mock.fetcher());

        let before = notifications.query().await;
        assert_eq!(before.items.len(), 1);
        assert!(before.has_more);
        tokio::time::advance(Duration::from_secs(60)).await;
        let after = notifications.query().await;
        assert_eq!(mock.calls(), 2);
        assert!(
            after.items.is_empty(),
            "a legal empty page is authoritative"
        );
        assert!(!after.has_more);
        assert_eq!(after.error, None);
        assert_eq!(after.retry_after_secs, 60);
    }
}
