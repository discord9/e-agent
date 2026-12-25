//! Manual PR/issue checks: only an explicit wake may read GitHub.
//! A change can start one automatic model turn.
//!
//! The transport is the existing durable `SessionEntry::Notice` projection:
//! the transcript shows a notice (never a user bubble) while the model reads
//! the same text as a user message. The text starts with a header that says
//! the message is automatic and ends with the disclaimer, so no provider and
//! no reader can mistake it for the human speaking.
//!
//! Polling is deliberately cheap and quiet:
//!
//! - Each GraphQL batch reads up to 32 PRs/issues, including review decisions,
//!   review threads, CI and reviews. Only overflowing CI/review lists and the
//!   incremental comment windows need separate, ETag-aware REST walks.
//! - A `403`/`429` pauses the whole watcher until `X-RateLimit-Reset`.
//! - The first observation of a link is a SILENT baseline: it records the
//!   current state and the comment watermark and emits nothing for the past.
//!   A restart never replays what changed while the process was down.
//! - Adding a link is local. Its first manual check establishes a baseline.
//! - A removal invalidates a watch (and the terminal marker) it owned — even
//!   a read already in flight when the unlink happened, or a result collected
//!   before another link's read finished: that result belongs to a lifetime
//!   that ended, so it is never announced and the next check re-baselines the
//!   re-added link. Thus an unlink → close → re-add never reports a close
//!   that happened while the link was absent, and an unlink → re-add is
//!   watched again. Ownership is ONE SESSION's row: unlinking a pull request
//!   in another session leaves this watcher's baseline untouched.
//! - Notifications are new activity only: a transition or a new comment or
//!   review after the baseline. Nothing re-announces a state that was already
//!   true when the baseline was taken. Comments are matched by ID against a
//!   whole-second boundary (GitHub stamps seconds, the local clock does not).
//! - The unresolved review-thread count is the one notice that states a VALUE,
//!   because it is a number that can sit still for days: it is announced when
//!   the value read differs from the one this link last announced (either
//!   direction, including to zero, and `3+` and `3` counting as two values).
//!   A value already announced is never repeated — not on the poll cadence, not
//!   on a period, not by a press — so a count that does not move is quiet for
//!   as long as it holds. What a period can delay is a value nobody has been
//!   told about and that never moves (a link added with threads already open):
//!   it is stated once, one delay after the baseline, and then it is on the
//!   record. A wake (`👁`) states an unannounced value immediately instead of
//!   waiting. A count that cannot be read is `None`, never zero.
//! - One stored URL is one watch. The store keeps a GitHub link as the OBJECT
//!   it denotes, so one pull request is one row, one watch, one line.
//! - A link is dropped as soon as it is MERGED or CLOSED, and a terminal link
//!   is never polled — or resurrected — again.
//! - A read that cannot be proven complete — a list that hit a cap, a record
//!   that cannot be placed in time or identified — is not an observation at
//!   all: the whole burst is skipped and the next poll retries. GitHub's list
//!   endpoints are ascending and ignore `sort`/`direction`, so a list is only
//!   ever read to its end (bounded), never assumed newest-first.
//! - That retry must not be forever SILENT. A link whose reads can never be
//!   whole (a list past the caps, a payload this cannot parse) is
//!   deterministically unreadable, so three consecutive such reads emit ONE
//!   notice that names the real reason and stop watching that link — the chip
//!   keeps printing why, and a manual refresh is the one retry it gets.
//! - A manual check never bypasses rate limits: while a
//!   `403`/`429` window is in force the watcher issues nothing and reports
//!   that state (and its reset) instead.
//!
//! Everything here is process-local. There is no webhook, no persisted
//! watcher row, and no second scheduler: the loop is one ordinary detached
//! task in the session's existing background registry.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, SubsecRound, Utc};
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::link_status::{self, ReviewDecision, Target};
use crate::session_store::SessionStore;

/// One `gh` call may not hang the watcher for longer than this.
const GH_TIMEOUT: Duration = Duration::from_secs(15);

/// A 403/429 without `X-RateLimit-Reset` still must not become a retry storm.
const DEFAULT_BACKOFF: Duration = Duration::from_secs(60);

/// How many pages one list read may follow, and how many items it may gather,
/// before the read is declared INCOMPLETE.
///
/// GitHub's list endpoints are ASCENDING and ignore `sort`/`direction` (for
/// reviews and issue comments the parameters are simply not honoured), so the
/// only way to know a list is whole is to walk it to its end. These caps bound
/// one pathological PR: a read that hits either cap answers `None`, which is
/// never reported as the whole list and never committed, and the next poll
/// tries again. A list that can *never* be walked within these caps (more than
/// 5000 reviews, or 5000 comments inside one `since` window) leaves that link
/// silent rather than reporting partial history — a deliberate trade, because a
/// partial list cannot tell new activity from old.
const MAX_PAGES: usize = 50;
const MAX_ITEMS: usize = 5000;

/// How long a count this link has never STATED waits before the timer says it.
///
/// This is not a repeat period: a value already announced is never said again.
/// It exists for the one count that can be true, and unstated, for a whole
/// watch — the threads that were already open when the link's baseline was
/// taken. After one period that number is stated once (so it is not silently
/// dropped), and it is not news the moment the add happens either. Each link
/// keeps its own clock, so two pull requests never share a delay.
const UNRESOLVED_BASELINE_DELAY: Duration = Duration::from_secs(30 * 60);

/// How many CONSECUTIVE reads that can never be whole a watch tolerates before
/// it stops polling the link.
///
/// A list past [`MAX_PAGES`]/[`MAX_ITEMS`], or a record this cannot parse,
/// answers the same way on every poll: retrying it forever would leave the
/// link silently blind for the life of the process, which is a capability loss
/// nobody was told about. So the third consecutive one emits exactly ONE
/// notice that states the real reason and drops the link from polling. A
/// successful observation of any kind resets the count, and a failed read
/// (`5xx`, timeout, `429`) never adds to it: only deterministic
/// incompleteness counts.
const INCOMPLETE_LIMIT: u32 = 3;

/// The exact prefix every automatic message carries. The transcript entry is
/// a `Notice`; this line makes the same fact explicit to the model.
pub(crate) const HEADER: &str = "[自动检测 · 非用户消息]";

/// The exact closing line: automatic origin and the action expectation.
pub(crate) const DISCLAIMER: &str =
    "——本消息由 PR 监视自动生成，不是用户发言；请据此判断并采取必要行动。";

/// One request to the GitHub CLI. `path` is a REST path with its query; the
/// ETag, when present, is sent as `If-None-Match`. `query` turns the request
/// into the `gh api graphql` call GitHub publishes the aggregate review
/// decision through — the same interface the add-time status path uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Request {
    pub path: String,
    pub etag: Option<String>,
    pub query: Option<String>,
}

/// One `gh api -i` answer, reduced to what the watcher needs.
#[derive(Clone, Debug, Default)]
pub(crate) struct Reply {
    pub status: u16,
    pub etag: Option<String>,
    /// The `Link` header verbatim; `rel="next"` is where page two lives.
    pub link: Option<String>,
    /// Epoch seconds from `X-RateLimit-Reset` (403/429 only).
    pub reset_at: Option<i64>,
    pub body: Vec<u8>,
}

/// The fetch seam: production runs `gh`, tests answer from a fixture.
pub(crate) type Fetch = dyn Fn(Request) -> BoxFuture<'static, Reply> + Send + Sync;

/// What one explicit "check now" wake did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// The watcher polled its links (whatever that poll then found).
    Polled,
    /// The session store could not list the links for this check.
    ListFailed,
    /// Nothing to check: this session has no PR/issue link to watch.
    Nothing,
    /// A `403`/`429` window is still in force, so nothing was requested.
    /// `until` is the epoch second it ends at (GitHub's `X-RateLimit-Reset`,
    /// or this process's own backoff deadline).
    RateLimited { until: Option<i64> },
}

/// The answer channel of one wake. `None` means this session has no watcher to
/// wake (never started, or already ended), which is not the same as "nothing
/// to check".
pub type WakeReply = oneshot::Sender<Option<Wake>>;

/// Admission still happens before GitHub I/O. Only a waiting caller needs a
/// second reply, sent after observations settle and any notice is queued.
pub struct WatchRequest {
    pub(crate) reply: WakeReply,
    pub(crate) completion: Option<oneshot::Sender<CheckResult>>,
}

#[derive(Default, Debug, serde::Serialize)]
pub(crate) struct CheckResult {
    pub checked: usize,
    pub baselines: usize,
    pub failed: usize,
    pub changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

impl CheckResult {
    fn count(&mut self, step: &Step, baseline: bool) {
        match step {
            Step::Failed | Step::Incomplete(_) => self.failed += 1,
            Step::RateLimited { .. } => (),
            _ => {
                self.checked += 1;
                self.baselines += usize::from(baseline);
                self.changed |= matches!(step, Step::Emit(_) | Step::EmitStop(_));
            }
        }
    }
}

/// Keep a link's contribution out of the receipt until the tick's final
/// lifetime filter has decided whether it still belongs to a linked watch.
fn tally(tallies: &mut Vec<(String, CheckResult)>, key: &str, step: &Step, baseline: bool) {
    let mut count = CheckResult::default();
    count.count(step, baseline);
    tallies.push((key.to_owned(), count));
}

/// `PR acme/widget#27` / `Issue acme/widget#12`: the message names the
/// REPOSITORY as well as the number, so two repositories' `#27` can never be
/// mistaken for each other in one notice.
fn label(link: &Target) -> String {
    format!(
        "{} {}#{}",
        if link.is_pr() { "PR" } else { "Issue" },
        link.repo,
        link.number
    )
}

/// Why a read SUCCEEDED but can never be whole. Both cases are deterministic
/// — the same link answers the same way on every poll — which is exactly what
/// separates them from a `Failed`/`RateLimited` read that the next poll may
/// well get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unwhole {
    /// A list walked past [`MAX_PAGES`]/[`MAX_ITEMS`]: it cannot be read to its
    /// end, so no poll can ever be sure it saw the newest item.
    Cap,
    /// A record — or a whole document — this cannot parse: a missing or
    /// non-integer id, a timestamp that is not one, a field of the wrong type.
    Malformed,
}

impl Unwhole {
    /// The reason, as the notice and the chip both print it.
    fn reason(self) -> &'static str {
        match self {
            Self::Cap => "列表超过可读取上限",
            Self::Malformed => "返回的记录无法解析",
        }
    }

    /// The chip's ONE detail line for a stopped link. The state word belongs
    /// to the dot, so this line has to carry both the reason and what it means
    /// for the link — never the bare `UNKNOWN` of a read that merely failed.
    /// Only the test-only status path renders it; production's chip reads
    /// [`reason`](Self::reason) through [`stopped_reason`].
    #[cfg(test)]
    fn detail(self) -> &'static str {
        match self {
            Self::Cap => "无法完整读取：列表超过可读取上限（已停止监视）",
            Self::Malformed => "无法完整读取：返回的记录无法解析（已停止监视）",
        }
    }
}

/// One stopped link: why it stopped, and the ONE retry a manual refresh asks
/// for.
#[derive(Default)]
struct Stop {
    /// `None` while a manual retry is in flight (nothing to report until its
    /// answer arrives).
    reason: Option<Unwhole>,
    /// Set by a manual refresh; consumed by the next poll of that link.
    resume: bool,
}

/// Links a watch STOPPED polling because their reads can never be whole.
///
/// Process-local, keyed by the stored URL — the link's identity, the same key
/// the chip cache uses — because "this list is past the cap" is a fact about
/// the LINK, not about one session's row. The chip reads [`unreadable`] so a
/// stopped link never looks merely unobserved, and [`resume`] is what the
/// per-link retry leaves behind for the watching session to pick up. Nothing
/// is persisted: a restart re-reads reality.
fn stops() -> &'static std::sync::Mutex<HashMap<String, Stop>> {
    static STOPS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Stop>>> =
        std::sync::OnceLock::new();
    STOPS.get_or_init(Default::default)
}

fn locks() -> std::sync::MutexGuard<'static, HashMap<String, Stop>> {
    stops().lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Record one stopped watch: the link is no longer polled, and the chip
/// reports the reason until a manual refresh asks for a retry.
fn stop(key: &str, reason: Unwhole) {
    locks().insert(
        key.to_owned(),
        Stop {
            reason: Some(reason),
            resume: false,
        },
    );
}

/// Ask for the ONE retry a stopped link gets: a manual refresh (the per-link
/// retry endpoint) calls this, and the next poll of that link re-reads it. A
/// link that is not stopped has nothing to retry, so this is a no-op for it.
pub(crate) fn resume(key: &str) {
    if let Some(stop) = locks().get_mut(key) {
        // The human asked for the retry, so the chip stops claiming the link is
        // unwatched NOW; the retry's own answer decides what it claims next.
        stop.reason = None;
        stop.resume = true;
    }
}

/// Consume one manual-refresh request. The watch clears its stopped state and
/// its count, and the chip stops printing the reason (the retry's own answer
/// decides what it prints next).
fn take_resume(key: &str) -> bool {
    let mut stopped = locks();
    if stopped.get(key).is_some_and(|stop| stop.resume) {
        stopped.remove(key);
        return true;
    }
    false
}

/// The chip's detail line for a link whose watch gave up, or `None` when it is
/// not stopped. Reuses the existing `state`/`detail` shape: nothing new on the
/// wire. Only the test-only status path and tests read it; production's
/// [`stopped_reason`] keeps the user-visible reason.
#[cfg(test)]
pub(crate) fn unreadable(key: &str) -> Option<&'static str> {
    locks()
        .get(key)
        .and_then(|stop| stop.reason)
        .map(Unwhole::detail)
}

/// WHY a link's watch stopped, in words, or `None` when it is not stopped.
///
/// [`unreadable`] answers the chip's default (gh-backed) read with ONE whole
/// detail line. The cache-only read has to carry the same fact in its own
/// fields instead — it answers from the observation cache, whose `state` may
/// still be an old `ready`, so a reader that only got the state would paint a
/// colour for a link nobody is polling any more.
pub(crate) fn stopped_reason(key: &str) -> Option<&'static str> {
    locks()
        .get(key)
        .and_then(|stop| stop.reason)
        .map(Unwhole::reason)
}

/// Forget a stop: the link was unlinked and re-added (a new lifetime starts
/// with its own count), or a retry was consumed.
fn forget_stop(key: &str) {
    locks().remove(key);
}

/// Test seam: mark one link stopped as if its watch gave up, and clear it
/// again. The stop table is process-global and keyed by the link's URL, so a
/// test that uses this must seed its own URL.
#[cfg(test)]
pub(crate) fn stop_for_test(kind: &str, url: &str, capped: bool) {
    if let Some(target) = crate::link_status::target(kind, url) {
        let reason = if capped {
            Unwhole::Cap
        } else {
            Unwhole::Malformed
        };
        stop(target.key(), reason);
    }
}

#[cfg(test)]
pub(crate) fn clear_stop_for_test(kind: &str, url: &str) {
    if let Some(target) = crate::link_status::target(kind, url) {
        forget_stop(target.key());
    }
}

/// The terminal states the watcher stops on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Terminal {
    Merged,
    Closed,
}

/// One observation of a link's meaningful state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Observed {
    terminal: Option<Terminal>,
    /// Names of checks currently failing (empty = none).
    failing: Vec<String>,
    review: Option<ReviewDecision>,
    /// Unresolved review threads on the first page, when they were read.
    /// `None` is "not read, or the read failed" — never `Some(0)`, which would
    /// claim a clean pull request nobody looked at.
    unresolved: Option<u32>,
    /// That page advertised another one, so `unresolved` is a FLOOR (the
    /// notice prints `N+`), not an exact count.
    capped: bool,
}

/// One resource's last successful read: the validator to hand back on the
/// next request, the document that validator stood for, and the page it
/// advertised so an unchanged first page still leads to its later pages.
#[derive(Clone, Debug)]
struct Resource {
    etag: Option<String>,
    doc: Value,
    next: Option<String>,
}

/// One `gh` answer: the document and where its next page lives.
struct Page {
    doc: Value,
    next: Option<String>,
}

/// Fetch a whole group with the same fields the display cache uses. GitHub's
/// review id is a BigInt, not the GraphQL opaque `id` or legacy 32-bit databaseId.
async fn watch_batch<'a>(
    links: impl Iterator<Item = &'a Target>,
    fetch: &Fetch,
) -> Result<Value, Step> {
    let mut query = String::from("query RefWatchBatch { ");
    let mut has_pr = false;
    for (i, link) in links.enumerate() {
        let (owner, name, number) = link_status::graphql_parts(link).ok_or(Step::Failed)?;
        query.push_str(&format!(
            "p{i}: repository(owner: \"{owner}\", name: \"{name}\") {{ "
        ));
        if link.is_pr() {
            has_pr = true;
            query.push_str(&format!(
                "pullRequest(number: {number}) {{ ...WatchPR }} }} "
            ));
        } else {
            query.push_str(&format!("issue(number: {number}) {{ state title }} }} "));
        }
    }
    query.push('}');
    if has_pr {
        query.push_str(&format!(
            " fragment WatchPR on PullRequest {{ {} \
            reviews(first: 100) {{ pageInfo {{ hasNextPage }} nodes {{ \
            fullDatabaseId state submitted_at: submittedAt body user: author {{ login }} }} }} }}",
            link_status::pr_status_fields()
        ));
    }
    let reply = fetch(Request {
        path: "graphql".into(),
        etag: None,
        query: Some(query),
    })
    .await;
    match reply.status {
        200 => {
            let doc: Value = serde_json::from_slice(&reply.body)
                .map_err(|_| Step::Incomplete(Unwhole::Malformed))?;
            if doc["errors"].as_array().is_some_and(|errors| {
                errors.iter().any(|error| {
                    error["type"] == "RATE_LIMITED" || error["extensions"]["code"] == "RATE_LIMITED"
                })
            }) {
                return Err(Step::RateLimited {
                    reset_at: reply.reset_at,
                });
            }
            Ok(doc)
        }
        403 | 429 => Err(Step::RateLimited {
            reset_at: reply.reset_at,
        }),
        _ => Err(Step::Failed),
    }
}

/// Staged REST reads: incremental comments and paginated overflow resources
/// each keep their own validator. Never infer one list's freshness from another.
struct Reads<'a> {
    fetch: &'a Fetch,
    known: &'a HashMap<String, Resource>,
    fresh: HashMap<String, Resource>,
}

impl<'a> Reads<'a> {
    fn new(fetch: &'a Fetch, known: &'a HashMap<String, Resource>) -> Self {
        Self {
            fetch,
            known,
            fresh: HashMap::new(),
        }
    }

    /// The documents a SUCCESSFUL poll commits. A failed poll drops them, so
    /// the next poll re-reads from the previous validators instead of
    /// pretending it saw something it never compared.
    fn into_fresh(self) -> HashMap<String, Resource> {
        self.fresh
    }

    /// One conditional read. `304` reuses the last parsed document for THIS
    /// path only; a `304` for a resource that was never parsed is a hole in
    /// the observation, not a confirmation of it.
    async fn read(&mut self, path: String) -> Result<Page, Step> {
        let etag = self
            .known
            .get(&path)
            .and_then(|resource| resource.etag.clone());
        let reply = (self.fetch)(Request {
            path: path.clone(),
            etag,
            query: None,
        })
        .await;
        match reply.status {
            200 => {
                // A body that is not JSON at all is a DETERMINISTIC answer to
                // this path (a proxy interstitial, a broken fixture): reading
                // it as a transient failure would keep the link silent on
                // every future poll instead of reporting that it cannot be
                // read.
                let doc = serde_json::from_slice::<Value>(&reply.body)
                    .map_err(|_| Step::Incomplete(Unwhole::Malformed))?;
                let next = next_page(reply.link.as_deref());
                self.fresh.insert(
                    path,
                    Resource {
                        etag: reply.etag,
                        doc: doc.clone(),
                        next: next.clone(),
                    },
                );
                Ok(Page { doc, next })
            }
            304 => {
                let Some(known) = self.known.get(&path) else {
                    return Err(Step::Failed);
                };
                // The list is unchanged on THIS page, but its own advertised
                // next page may still have grown: keep following it.
                let page = Page {
                    doc: known.doc.clone(),
                    next: next_page(reply.link.as_deref()).or_else(|| known.next.clone()),
                };
                self.fresh.insert(
                    path,
                    Resource {
                        etag: known.etag.clone(),
                        doc: known.doc.clone(),
                        next: page.next.clone(),
                    },
                );
                Ok(page)
            }
            403 | 429 => Err(Step::RateLimited {
                reset_at: reply.reset_at,
            }),
            _ => Err(Step::Failed),
        }
    }

    /// An advertised next page is not a complete observation. Walk both REST
    /// check families for this exact head and replace the truncated rollup for
    /// the chip, while preserving the watcher's distinct failing-check rules.
    async fn checks(&mut self, pr: &mut Value, link: &Target) -> Result<Vec<String>, Step> {
        let malformed = || Step::Incomplete(Unwhole::Malformed);
        let sha = pr
            .get("headRefOid")
            .and_then(Value::as_str)
            .ok_or_else(malformed)?
            .to_owned();
        let rollup = pr
            .pointer_mut("/commits/nodes/0/commit/statusCheckRollup")
            .ok_or_else(malformed)?;
        if rollup.is_null() {
            return Ok(Vec::new());
        }
        let more = rollup
            .pointer("/contexts/pageInfo/hasNextPage")
            .and_then(Value::as_bool)
            .ok_or_else(malformed)?;
        if more {
            let base = format!("repos/{}/commits/{sha}", link.repo);
            let mut runs = self
                .walk(
                    format!("{base}/check-runs?per_page=100"),
                    Items::Under("check_runs"),
                )
                .await?;
            let mut statuses = self
                .walk(
                    format!("{base}/status?per_page=100"),
                    Items::Under("statuses"),
                )
                .await?;
            let failing = failing_checks(&runs, &statuses).ok_or_else(malformed)?;
            for context in &mut statuses {
                context
                    .as_object_mut()
                    .ok_or_else(malformed)?
                    .insert("__typename".into(), "StatusContext".into());
            }
            runs.extend(statuses);
            rollup["contexts"] =
                serde_json::json!({"nodes":runs, "pageInfo":{"hasNextPage":false}});
            return Ok(failing);
        }
        let nodes = rollup
            .pointer("/contexts/nodes")
            .and_then(Value::as_array)
            .ok_or_else(malformed)?;
        let mut runs = Vec::new();
        let mut statuses = Vec::new();
        for node in nodes {
            match node.get("__typename").and_then(Value::as_str) {
                Some("CheckRun") => runs.push(node.clone()),
                Some("StatusContext") => statuses.push(node.clone()),
                _ => return Err(malformed()),
            }
        }
        failing_checks(&runs, &statuses).ok_or_else(malformed)
    }

    async fn reviews(&mut self, pr: &Value, link: &Target) -> Result<Vec<Note>, Step> {
        match pr
            .pointer("/reviews/pageInfo/hasNextPage")
            .and_then(Value::as_bool)
        {
            Some(true) => {
                let path = format!(
                    "repos/{}/pulls/{}/reviews?per_page=100",
                    link.repo, link.number
                );
                parse_notes(&Value::Array(self.walk(path, Items::Whole).await?))
            }
            Some(false) => parse_notes(&pr["reviews"]["nodes"]),
            None => Err(Step::Incomplete(Unwhole::Malformed)),
        }
    }

    /// One paginated list, followed to its END. GitHub's lists are ascending
    /// and cannot be reversed or cut at a watermark from the request side, so
    /// "the newest item is on page six" is the normal case for a busy PR and
    /// stopping early would simply lose it.
    ///
    /// `items` says where one page's items live. `Err(Step::Incomplete(..))`
    /// means the walk hit [`MAX_PAGES`] or [`MAX_ITEMS`], or a page that is
    /// not a list: the read is INCOMPLETE — no commit, no cursor, no
    /// transition, retry on the next poll. The caps are checked INCLUSIVELY,
    /// so a list that exactly fills one cannot be told apart from a list with
    /// one more item behind it: "at the cap" always means nothing committed
    /// and nothing fired. Returning a truncated list as if it were whole is
    /// the one thing this must never do.
    ///
    /// Incompleteness is DETERMINISTIC, so it is reported as such instead of
    /// as a failure: a link that can never be read whole must end in one
    /// stated notice, not in a poll that silently changes nothing forever.
    async fn walk(&mut self, path: String, items: Items) -> Result<Vec<Value>, Step> {
        let mut collected = Vec::new();
        let mut next = Some(path);
        let mut pages = 0;
        while let Some(path) = next {
            if pages >= MAX_PAGES {
                return Err(Step::Incomplete(Unwhole::Cap));
            }
            pages += 1;
            let page = self.read(path).await?;
            let array = match items {
                Items::Whole => page.doc.as_array().cloned(),
                Items::Under(key) => page.doc.get(key).and_then(Value::as_array).cloned(),
            };
            let Some(array) = array else {
                return Err(Step::Incomplete(Unwhole::Malformed));
            };
            collected.extend(array);
            if collected.len() >= MAX_ITEMS {
                return Err(Step::Incomplete(Unwhole::Cap));
            }
            next = page.next;
        }
        if pages >= MAX_PAGES {
            return Err(Step::Incomplete(Unwhole::Cap));
        }
        Ok(collected)
    }
}

/// Where one page's items live: the page document itself is the array (every
/// `list` endpoint), or they sit under a key (`check-runs`, `status`).
#[derive(Clone, Copy)]
enum Items {
    Whole,
    Under(&'static str),
}

/// The notes one poll wants to report, plus the dedup ids and the cursor it
/// must commit for them. Pure: nothing here is visible until the poll ends.
struct Notes {
    lines: Vec<String>,
    /// Ids at or after the live watermark; older ones can never be re-read.
    seen: Vec<(u64, DateTime<Utc>)>,
    /// The `since=` cursor this poll leaves behind (comment kinds only).
    cursor: Option<DateTime<Utc>>,
}

/// One persisted-in-memory cursor per link. It never leaves the process.
struct LinkWatch {
    /// The link this watch polls: its stored URL is the object's identity and
    /// the label this watch reports under.
    link: Target,
    /// The add-time observation this link was added with, while it is still
    /// in flight. It is claimed without waiting (see `claim_add`) and resolved
    /// during THIS link's own turn, so a stalled add cannot hold up the links
    /// that are already being watched.
    pending: Option<link_status::AddWait>,
    /// One validator per independently mutable REST resource, keyed by path.
    resources: HashMap<String, Resource>,
    prev: Option<Observed>,
    last_comment_at: Option<DateTime<Utc>>,
    last_review_comment_at: Option<DateTime<Utc>>,
    /// The fixed instant this watch began. A review older than it is history
    /// and can never be news; the reviews list is re-read without a `since=`
    /// request cursor, so this boundary never moves.
    review_since: DateTime<Utc>,
    /// The whole SECOND the baseline was taken in, while its first read is
    /// still pending. GitHub stamps `created_at` in whole seconds, so a
    /// comment posted in the same second as the add cannot be told apart from
    /// one that predates it; those ids are recorded as history (never
    /// announced) and everything later is matched by ID. Cleared once that
    /// first read has happened.
    boundary: Option<DateTime<Utc>>,
    /// Emitted note ids with their timestamps. This is what makes an
    /// inclusive `since=` window idempotent when a later poll covers the same
    /// second, and the timestamp is what lets the set be pruned back to the
    /// live boundary.
    seen: HashMap<(NoteKind, u64), DateTime<Utc>>,
    /// CONSECUTIVE reads that could not be whole. A successful observation of
    /// any kind resets it, so a one-off cap hit followed by a good read never
    /// fires; a failed or rate-limited read neither adds to it nor clears it.
    incomplete: u32,
    /// Set once this watch stopped polling the link (see [`INCOMPLETE_LIMIT`]).
    /// Kept here, not only in the process-wide stop map, because this is what
    /// keeps the link out of every later poll of THIS session.
    stopped: bool,
    /// Set while the ONE retry a manual refresh asked for is in flight, so an
    /// answer that is still incomplete re-stops the watch without a second
    /// notice and with the count back at one.
    resumed: bool,
    /// When this link last stated a count — or, if it never has, when it first
    /// read one. The `UNRESOLVED_BASELINE_DELAY` before an unstated value may be
    /// told runs from here, so a link added with threads already open waits one
    /// whole delay before mentioning them, and mentions them once.
    last_unresolved_notice_at: Option<Instant>,
    /// The value the last line NAMED, as the displayed pair `(count, floor)`.
    /// This is what both paths compare against: a value equal to it is never
    /// stated again — not by a "check now", which answers a value no notice has
    /// stated yet and never one it has — and not by the timer either.
    announced_unresolved: Option<(u32, bool)>,
}

impl LinkWatch {
    fn new(link: Target, pending: Option<link_status::AddWait>, wall: DateTime<Utc>) -> Self {
        Self {
            link,
            pending,
            resources: HashMap::new(),
            prev: None,
            last_comment_at: None,
            last_review_comment_at: None,
            review_since: floor_second(wall),
            boundary: None,
            seen: HashMap::new(),
            incomplete: 0,
            stopped: false,
            resumed: false,
            last_unresolved_notice_at: None,
            announced_unresolved: None,
        }
    }

    /// Seed the silent baseline from the ADD-TIME observation of this link in
    /// this session — never from a later display refresh, which would move
    /// the baseline past the very change the watcher exists to report. The
    /// first real poll still compares against it, so a change between the add
    /// and that poll is news; the add itself is not.
    fn seed(&mut self, at: DateTime<Utc>, baseline: &link_status::WatchBaseline) {
        self.prev = Some(Observed {
            terminal: match baseline.terminal {
                Some("merged") => Some(Terminal::Merged),
                Some("closed") => Some(Terminal::Closed),
                _ => None,
            },
            failing: baseline.failing.clone(),
            review: baseline.review,
            // The add-time observation already read this very page: the first
            // poll compares against it instead of reporting the open threads as
            // a `0 → N` change that happened before the link existed. It is the
            // FIRST page plus its floor flag, never the chip's total.
            unresolved: baseline.unresolved,
            capped: baseline.unresolved_capped,
        });
        // Everything before the add observation is history; only later
        // comments/reviews are news. Whole seconds, because that is the
        // resolution GitHub reports and the boundary second is handled by ID.
        let boundary = floor_second(at);
        self.review_since = boundary;
        self.last_comment_at = Some(boundary);
        self.last_review_comment_at = Some(boundary);
        self.boundary = Some(boundary);
    }

    fn watermark(&self, kind: NoteKind) -> Option<DateTime<Utc>> {
        match kind {
            NoteKind::Comment => self.last_comment_at,
            NoteKind::ReviewComment => self.last_review_comment_at,
            // Reviews have no `since=` request cursor: the watch-start
            // boundary is fixed, and every later review id is deduped.
            NoteKind::Review => Some(self.review_since),
        }
    }

    fn set_watermark(&mut self, kind: NoteKind, at: Option<DateTime<Utc>>) {
        match kind {
            NoteKind::Comment => self.last_comment_at = at,
            NoteKind::ReviewComment => self.last_review_comment_at = at,
            NoteKind::Review => {}
        }
    }

    /// One link's poll. Nothing a poll reads is committed until the WHOLE
    /// observation succeeded, so a `429` on the comments endpoint can never
    /// consume a review that same poll also failed to deliver: the next poll
    /// re-reads that review from the unchanged watermark and reports it.
    async fn poll(
        &mut self,
        fetch: &Fetch,
        tick: Tick,
        wall: DateTime<Utc>,
        main: &mut Value,
    ) -> Step {
        let mut reads = Reads::new(fetch, &self.resources);
        let Some(observed) = self.observe(main) else {
            return Step::Incomplete(Unwhole::Malformed);
        };
        // A terminal link is never polled again. During a baseline it is
        // simply dropped; after a baseline it emits exactly one line.
        if let Some(terminal) = observed.terminal {
            let line = if self.prev.is_some() {
                let previous = self.prev.as_ref().and_then(|prev| prev.terminal);
                (previous != Some(terminal)).then(|| match terminal {
                    Terminal::Merged => format!("{} 已合并", label(&self.link)),
                    Terminal::Closed => format!("{} 已关闭", label(&self.link)),
                })
            } else {
                None
            };
            self.commit(reads.into_fresh(), observed, Vec::new(), tick.now);
            return match line {
                Some(line) => Step::EmitStop(vec![line]),
                None => Step::Stop,
            };
        }

        let baseline = self.prev.is_none();
        let mut observed = observed;
        let mut staged: Vec<(NoteKind, Notes)> = Vec::new();
        let mut reviewed: Vec<String> = Vec::new();
        if self.link.is_pr() {
            // The aggregate verdict is authoritative, not the last review vote.
            observed.review = match main.get("reviewDecision") {
                Some(Value::Null) => None,
                Some(Value::String(token)) if ReviewDecision::is_no_decision(token) => None,
                Some(Value::String(token)) => match ReviewDecision::from_token(token) {
                    Some(review) => Some(review),
                    None => return Step::Incomplete(Unwhole::Malformed),
                },
                _ => return Step::Incomplete(Unwhole::Malformed),
            };
            if let Some(page) = thread_page(main) {
                observed.unresolved = Some(page.count);
                observed.capped = page.more;
            }
            observed.failing = match reads.checks(main, &self.link).await {
                Ok(failing) => failing,
                Err(step) => return step,
            };
            let review_notes = match reads.reviews(main, &self.link).await {
                Ok(notes) => notes,
                Err(step) => return step,
            };
            let notes = self.stage_notes(review_notes, NoteKind::Review);
            reviewed = notes.lines.clone();
            staged.push((NoteKind::Review, notes));
        }

        if baseline {
            // Nothing before this instant may ever surface as news. The
            // boundary is a WHOLE SECOND — the resolution GitHub stamps — and
            // its ids are recorded by the first comment read instead of being
            // rejected by a fractional local clock.
            let boundary = floor_second(wall);
            self.last_comment_at = Some(boundary);
            self.last_review_comment_at = Some(boundary);
            self.boundary = Some(boundary);
            self.commit(reads.into_fresh(), observed, staged, tick.now);
            return Step::Idle;
        }

        let mut comments = Vec::new();

        // New issue/conversation comments. The endpoint's own `since=` filter
        // is the watermark (it is honoured, unlike `sort`/`direction`), so the
        // answer is ascending and only holds comments newer than the cursor;
        // the walk still runs to its end so a burst cannot be cut off, and ids
        // keep an inclusive `since=` window idempotent.
        if let Some(last) = self.last_comment_at {
            let path = format!(
                "repos/{}/issues/{}/comments?since={}&per_page=100",
                self.link.repo,
                self.link.number,
                since(last)
            );
            let items = match reads.walk(path, Items::Whole).await {
                Ok(items) => items,
                Err(step) => return step,
            };
            let notes = match parse_notes(&Value::Array(items)) {
                Ok(notes) => self.stage_notes(notes, NoteKind::Comment),
                Err(step) => return step,
            };
            comments.extend(notes.lines.iter().cloned());
            staged.push((NoteKind::Comment, notes));
        }
        // Inline review comments on a PR.
        if self.link.is_pr()
            && let Some(last) = self.last_review_comment_at
        {
            let path = format!(
                "repos/{}/pulls/{}/comments?since={}&per_page=100",
                self.link.repo,
                self.link.number,
                since(last)
            );
            let items = match reads.walk(path, Items::Whole).await {
                Ok(items) => items,
                Err(step) => return step,
            };
            let notes = match parse_notes(&Value::Array(items)) {
                Ok(notes) => self.stage_notes(notes, NoteKind::ReviewComment),
                Err(step) => return step,
            };
            comments.extend(notes.lines.iter().cloned());
            staged.push((NoteKind::ReviewComment, notes));
        }

        // New reviews (with a body) and comments share one display shape.
        // Only mention a comment burst when no transition already names the
        // link; the sample shape stays one transition line + one comment.
        comments.extend(reviewed);
        // The transitions are computed HERE, after the last read that can
        // still fail: a poll that returns early above emits nothing, so it must
        // also consume nothing — a count line whose value was spent by a read
        // the human never saw would be silently lost.
        let previous = self.prev.clone().unwrap_or_default();
        let mut notice = CountNotice {
            tick,
            last: &mut self.last_unresolved_notice_at,
            announced: &mut self.announced_unresolved,
        };
        let mut lines = transitions(&self.link, &previous, &observed, &mut notice);
        if lines.is_empty() && !comments.is_empty() {
            lines.push(format!("{} 收到新评论", label(&self.link)));
        }
        lines.extend(comments);
        self.commit(reads.into_fresh(), observed, staged, tick.now);
        // The baseline second has now been read once: from here on a comment
        // stamped in it is a real later one, matched by id alone.
        self.boundary = None;
        if lines.is_empty() {
            Step::Idle
        } else {
            Step::Emit(lines)
        }
    }

    /// Commit one poll: the staged documents, the state they were compared
    /// against, and the note cursors/dedup ids all move together here.
    fn commit(
        &mut self,
        fresh: HashMap<String, Resource>,
        observed: Observed,
        staged: Vec<(NoteKind, Notes)>,
        at: Instant,
    ) {
        self.resources = fresh;
        // The unstated count's clock starts when the count was ESTABLISHED, so a
        // value this link has never announced is stated once a whole delay
        // later instead of vanishing. A line this poll already emitted stamped
        // itself with its own instant, and keeps it. An unreadable count
        // (`None`, or a floor of zero) establishes nothing.
        if unresolved_value(&observed).is_some() {
            self.last_unresolved_notice_at.get_or_insert(at);
        }
        self.prev = Some(observed);
        for (kind, notes) in staged {
            for (id, at) in notes.seen {
                self.seen.insert((kind, id), at);
            }
            if notes.cursor.is_some() {
                self.set_watermark(kind, notes.cursor);
            }
        }
        self.prune();
    }

    /// Keep dedup ids only within each kind's live `since` boundary: a note
    /// older than the watermark can never be re-read, so remembering its id
    /// is pure growth. Reviews have no request cursor, so every review id is
    /// kept: the full list is re-read on every poll and `seen` alone keeps
    /// the PR's history silent.
    fn prune(&mut self) {
        let comment = self.last_comment_at;
        let review_comment = self.last_review_comment_at;
        self.seen.retain(|(kind, _), at| {
            let since = match kind {
                NoteKind::Comment => comment,
                NoteKind::ReviewComment => review_comment,
                NoteKind::Review => return true,
            };
            since.is_none_or(|since| *at >= since)
        });
    }

    fn observe(&self, doc: &Value) -> Option<Observed> {
        if self.link.is_pr() {
            observe_pr(doc)
        } else {
            observe_issue(doc)
        }
    }

    /// Notes newer than this kind's watermark and not already emitted, with
    /// the ids and cursor the commit will record. `lines` carries the display
    /// form (author + excerpt).
    fn stage_notes(&self, notes: Vec<Note>, kind: NoteKind) -> Notes {
        let watermark = self.watermark(kind);
        let boundary = self.boundary;
        let mut lines = Vec::new();
        let mut seen = Vec::new();
        // Reviews have a fixed history boundary, not a cursor to advance.
        let mut cursor = if kind == NoteKind::Review {
            None
        } else {
            watermark
        };
        for note in notes {
            if watermark.is_some_and(|since| note.at < since) {
                continue;
            }
            if self.seen.contains_key(&(kind, note.id)) {
                continue;
            }
            seen.push((note.id, note.at));
            if kind != NoteKind::Review {
                cursor = Some(cursor.map_or(note.at, |current| current.max(note.at)));
            }
            // A note stamped inside the BASELINE second is history: GitHub
            // stamps whole seconds, so the add's own second cannot be split
            // into "before" and "after". It is recorded by id (so it can
            // never surface later) and its LATER siblings in that same second
            // — which no baseline could have seen — still fire.
            if boundary.is_some_and(|boundary| note.at <= boundary) {
                continue;
            }
            // A review without a body is already represented by its state
            // transition (approved / changes requested); an empty excerpt
            // would be noise.
            if let Some(line) = comment_line(&note.author, &note.body) {
                lines.push(line);
            }
        }
        Notes {
            lines,
            seen,
            cursor,
        }
    }
}

enum Step {
    Idle,
    Emit(Vec<String>),
    EmitStop(Vec<String>),
    Stop,
    RateLimited {
        reset_at: Option<i64>,
    },
    Failed,
    /// The read SUCCEEDED but cannot be whole: a list past the caps, or a
    /// record that cannot be parsed. Deterministic, so it is counted on its
    /// own — never mixed with a failure the next poll may not hit — and a link
    /// that keeps answering this way is stopped with one stated notice.
    Incomplete(Unwhole),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum NoteKind {
    Comment,
    ReviewComment,
    Review,
}

/// One comment or review comment.
#[derive(Clone, Debug)]
struct Note {
    id: u64,
    author: String,
    at: DateTime<Utc>,
    body: String,
}

/// The process-local watcher state. One instance per live session.
#[derive(Default)]
pub(crate) struct Watcher {
    /// The session whose links are watched: an add-time baseline belongs to
    /// one session's add, never to the process.
    session: String,
    /// One watch per stored URL, in store order. The store keeps one row per
    /// GitHub object, so one row is one watch.
    links: Vec<LinkWatch>,
    paused_until: Option<Instant>,
    /// The wall-clock second `paused_until` ends at (GitHub's
    /// `X-RateLimit-Reset`, or the local backoff's own deadline), so a manual
    /// wake can name the instant it may not poll before.
    paused_reset_at: Option<i64>,
    /// Terminal links that are still linked, by stored URL: a merged ref that
    /// stays on the list cannot restart a watch, while a re-add after an
    /// unlink is a genuinely new link.
    done: HashSet<String>,
    /// The first sync baselines everything already present (a restart must
    /// not report the past). Links that appear LATER are adds, and seed from
    /// THAT session's pending add-time observation instead.
    started: bool,
}

impl Watcher {
    /// One watcher for one session.
    pub(crate) fn for_session(session: &str) -> Self {
        Self {
            session: session.to_owned(),
            ..Self::default()
        }
    }

    /// Poll every currently linked open PR/issue once. Returns exactly one
    /// message for the whole burst, or `None` when nothing changed.
    #[cfg(test)]
    pub(crate) async fn poll(
        &mut self,
        links: &[Target],
        fetch: &Fetch,
        now: Instant,
        wall: DateTime<Utc>,
    ) -> Option<String> {
        self.tick(links, fetch, Tick { now, woken: false }, wall)
            .await
            .0
    }

    /// The same tick, run because a human pressed `👁`. Identical in every
    /// respect except the unresolved count, whose `UNRESOLVED_BASELINE_DELAY`
    /// it skips: an explicit ask must answer with the value this link has not
    /// stated instead of being told to wait — and only with that value, so
    /// pressing it twice cannot repeat itself.
    #[cfg(test)]
    pub(crate) async fn poll_woken(
        &mut self,
        links: &[Target],
        fetch: &Fetch,
        now: Instant,
        wall: DateTime<Utc>,
    ) -> Option<String> {
        self.tick(links, fetch, Tick { now, woken: true }, wall)
            .await
            .0
    }

    async fn tick(
        &mut self,
        links: &[Target],
        fetch: &Fetch,
        tick: Tick,
        wall: DateTime<Utc>,
    ) -> (Option<String>, CheckResult) {
        let mut result = CheckResult::default();
        // The first poll after start is a RESTART: nothing is replayed from
        // before it. Every link's own first observation becomes its baseline,
        // however it changed while the process was down. A link added later
        // is the only kind that arrives with an observation of its own (the
        // add-time one), and that is a silent baseline too.
        let initial = !self.started;
        self.sync(links, initial, wall);
        self.started = true;
        if self.paused_until.is_some_and(|until| tick.now < until) {
            result.until = self.paused_reset_at;
            return (None, result);
        }
        // A manual refresh is the ONE retry a stopped link gets: it clears the
        // stop (and the chip's reason with it) so this poll reads the link
        // again, with its count back at zero. An answer that is STILL
        // incomplete re-stops it at one, so the retry never fires a second
        // notice.
        for watch in &mut self.links {
            if watch.stopped && take_resume(watch.link.key()) {
                watch.stopped = false;
                watch.resumed = true;
                watch.incomplete = 0;
            }
        }
        let mut lines: Vec<(String, String)> = Vec::new();
        let mut stopped = Vec::new();
        let mut stops = Vec::new();
        let mut rate_limited = None;
        let mut tallies = Vec::new();
        // The links whose baseline is settled are polled FIRST: waiting for a
        // fresh add's observation must never delay a link that is already
        // being watched.
        'poll: for pending in [false, true] {
            let mut ready = Vec::new();
            for watch in self
                .links
                .iter_mut()
                .filter(|watch| !watch.stopped && watch.pending.is_some() == pending)
            {
                if let Some(wait) = watch.pending.take()
                    && let Some((at, status)) = wait.resolve().await
                    && let Some(baseline) = &status.watch
                {
                    watch.seed(at, baseline);
                    if baseline.terminal.is_some() {
                        stopped.push(watch.link.key().to_owned());
                        continue;
                    }
                }
                if link_status::unlinked(&self.session, watch.link.key()) {
                    continue;
                }
                // A malformed URL must never poison the other aliases in a batch.
                if link_status::graphql_parts(&watch.link).is_none() {
                    tally(&mut tallies, watch.link.key(), &Step::Failed, false);
                    continue;
                }
                ready.push(watch);
            }
            for chunk in ready.chunks_mut(link_status::STATUS_BATCH) {
                let started = std::time::Instant::now();
                let mut response = watch_batch(chunk.iter().map(|watch| &watch.link), fetch).await;
                let failed = match &response {
                    Err(Step::RateLimited { reset_at }) => {
                        rate_limited = Some(*reset_at);
                        break 'poll;
                    }
                    Ok(doc) => link_status::failed_aliases(doc, chunk.len()),
                    _ => vec![true; chunk.len()],
                };
                for (i, watch) in chunk.iter_mut().enumerate() {
                    if link_status::unlinked(&self.session, watch.link.key()) {
                        continue;
                    }
                    let baseline = watch.prev.is_none();
                    let step = match &mut response {
                        Ok(doc) if !failed[i] => {
                            let field = if watch.link.is_pr() {
                                "pullRequest"
                            } else {
                                "issue"
                            };
                            match doc.pointer_mut(&format!("/data/p{i}/{field}")) {
                                Some(main) => watch.poll(fetch, tick, wall, main).await,
                                None => Step::Incomplete(Unwhole::Malformed),
                            }
                        }
                        Err(Step::Incomplete(reason)) => Step::Incomplete(*reason),
                        _ => Step::Failed,
                    };
                    // A rate limit applies even if this link was just unlinked.
                    if !matches!(step, Step::RateLimited { .. })
                        && link_status::unlinked(&self.session, watch.link.key())
                    {
                        continue;
                    }
                    // A successful observation refreshes the chip with the
                    // watcher's mapping, which keeps state/checks/review when
                    // only the thread page is unknown (`reviewThreads: null`
                    // without GraphQL errors). Failed aliases were skipped
                    // above.
                    if matches!(
                        step,
                        Step::Idle | Step::Emit(_) | Step::Stop | Step::EmitStop(_)
                    ) && let Ok(doc) = &response
                        && let Some(status) = link_status::watch_batch_status(doc, i, &watch.link)
                    {
                        link_status::store_watch_status(&watch.link, started, status);
                    }
                    tally(&mut tallies, watch.link.key(), &step, baseline);
                    if let Some(reset_at) =
                        record(step, watch, &mut lines, &mut stopped, &mut stops)
                    {
                        rate_limited = Some(reset_at);
                        break 'poll;
                    }
                }
            }
        }
        if let Some(reset_at) = rate_limited {
            let wait = backoff(reset_at, wall);
            self.paused_until = Some(tick.now + wait);
            // The same deadline on the wall clock, so a manual wake can report
            // the instant it may not poll before.
            self.paused_reset_at = Some(wall.timestamp() + wait.as_secs() as i64);
            result.until = self.paused_reset_at;
        }
        // Retroactively key-filter too: a link can be unlinked while ANOTHER
        // link's read or add wait is still awaited, AFTER this tick already
        // recorded its lines (or its stop). Those belong to a lifetime that
        // ended, so they must not be sent or marked; the next sync rebuilds
        // the watch from the new add instead of reusing this baseline.
        lines.retain(|(key, _)| !link_status::unlinked(&self.session, key));
        stopped.retain(|key| !link_status::unlinked(&self.session, key));
        // A new stopped reason is committed only for a lifetime that survived:
        // writing it eagerly would leave the chip reporting a stop for a link
        // this session already unlinked (and a naive cleanup must not touch a
        // stop another session legitimately owns).
        stops.retain(|(key, _)| !link_status::unlinked(&self.session, key));
        for (key, reason) in stops {
            if let Some(watch) = self.links.iter_mut().find(|watch| watch.link.key() == key) {
                watch.stopped = true;
            }
            stop(&key, reason);
        }
        for key in stopped {
            self.done.insert(key);
        }
        self.links
            .retain(|watch| !self.done.contains(watch.link.key()));
        for (key, count) in tallies {
            if link_status::unlinked(&self.session, &key) {
                continue;
            }
            result.checked += count.checked;
            result.baselines += count.baselines;
            result.failed += count.failed;
            result.changed |= count.changed;
        }
        let lines: Vec<String> = lines.into_iter().map(|(_, line)| line).collect();
        ((!lines.is_empty()).then(|| render(&lines)), result)
    }

    /// What an explicit "check now" may do right now. `Some` is the state to
    /// report INSTEAD of polling: a `403`/`429` window that is still in force
    /// is never bypassed, so the answer names the second it ends at.
    fn wake_block(&self, now: Instant) -> Option<Wake> {
        self.paused_until
            .filter(|until| now < *until)
            .map(|_| Wake::RateLimited {
                until: self.paused_reset_at,
            })
    }

    /// Keep state for exactly the currently linked links, in store order.
    ///
    /// One rule covers restart and add: the first observation of a link is a
    /// SILENT baseline, never news. A restart has no pending add to inherit,
    /// so the link is baselined by its own first poll; a link that appears
    /// while the watcher runs is an ADD and seeds from that session's pending
    /// add-time observation — claimed here WITHOUT waiting, so the poll can
    /// visit the links that are ready first. A terminal add is dropped by the
    /// poll, and only an add — never a later poll — can resurrect it (see
    /// `done`).
    fn sync(&mut self, links: &[Target], initial: bool, wall: DateTime<Utc>) {
        // The store keys one row per stored URL, so every entry here is one
        // link and one watch: there is no second spelling of an object.
        let live: HashSet<&str> = links.iter().map(Target::key).collect();
        // `done` exists to keep a STILL-LINKED merged ref from restarting a
        // watch, not to remember every ref this process ever finished: a link
        // that was unlinked since (its token is live) is a new lifetime, and
        // one that is gone from the list is forgotten together with its token.
        self.done.retain(|key| {
            live.contains(key.as_str()) && !link_status::unlinked(&self.session, key)
        });
        link_status::retain_unlinks(&self.session, &live);
        let mut existing: HashMap<String, LinkWatch> = self
            .links
            .drain(..)
            .map(|watch| (watch.link.key().to_owned(), watch))
            .collect();
        for link in links {
            let key = link.key();
            if self.done.contains(key) {
                continue;
            }
            let watch = match existing.remove(key) {
                // The link was unlinked since this watch was seeded: its
                // baseline describes a lifetime that ended, so it is rebuilt
                // rather than compared (unlink → close → re-add must not
                // report a close that never happened while linked).
                Some(watch) if !link_status::unlinked(&self.session, key) => watch,
                replaced => {
                    // The new watch consumes the lifetime token: from here on
                    // its baseline describes the link that is linked NOW. A
                    // stop belongs to the lifetime it described, so a REBUILT
                    // watch whose OLD watch was actually stopped (unlink →
                    // re-add) takes that lifetime's reason with it: the new one
                    // gets its own count. A watch that never committed a stop
                    // clears nothing, because a global reason another session
                    // left is that session's to keep.
                    let stopped_here = replaced.as_ref().is_some_and(|watch| watch.stopped);
                    link_status::consume_unlink(&self.session, key);
                    if stopped_here {
                        forget_stop(key);
                    }
                    let pending = (!initial)
                        .then(|| link_status::claim_add(&self.session, link))
                        .flatten();
                    LinkWatch::new(link.clone(), pending, wall)
                }
            };
            self.links.push(watch);
        }
    }
}

/// Fold one watch's step into the poll's outputs: the lines to render (each
/// keyed by its link, so a later unlink can drop it), the keys whose watch
/// just finished, the stops this tick would commit (also keyed, committed
/// only after the tick's lifetime filter), and — as `Some(reset_at)` — the
/// rate limit that pauses the whole watcher.
///
/// It also owns the one counter that has to survive a failed poll: consecutive
/// DETERMINISTIC incompleteness. A successful observation of any kind resets
/// it; a `Failed`/`RateLimited` read neither adds to it nor clears it.
fn record(
    step: Step,
    watch: &mut LinkWatch,
    lines: &mut Vec<(String, String)>,
    stopped: &mut Vec<String>,
    stops: &mut Vec<(String, Unwhole)>,
) -> Option<Option<i64>> {
    // Whatever this step is, it spends the retry a manual refresh asked for.
    let retry = std::mem::take(&mut watch.resumed);
    match step {
        Step::Incomplete(reason) => {
            watch.incomplete += 1;
            if !retry && watch.incomplete < INCOMPLETE_LIMIT {
                return None;
            }
            // One notice, then the link is never polled again: a read that can
            // never be whole must not leave the link permanently blind and
            // silently healthy. The stop itself is deferred to the tick's
            // lifetime filter, so a link unlinked while another link is still
            // awaited does not leave a stale reason behind.
            stops.push((watch.link.key().to_owned(), reason));
            if !retry {
                lines.push((
                    watch.link.key().to_owned(),
                    format!(
                        "无法完整读取 {}（{}），已停止监视该链接。",
                        label(&watch.link),
                        reason.reason()
                    ),
                ));
            }
            None
        }
        Step::Idle => {
            watch.incomplete = 0;
            None
        }
        Step::Emit(emitted) => {
            watch.incomplete = 0;
            let key = watch.link.key().to_owned();
            lines.extend(emitted.into_iter().map(|line| (key.clone(), line)));
            None
        }
        Step::EmitStop(emitted) => {
            watch.incomplete = 0;
            let key = watch.link.key().to_owned();
            lines.extend(emitted.into_iter().map(|line| (key.clone(), line)));
            stopped.push(key);
            None
        }
        Step::Stop => {
            watch.incomplete = 0;
            stopped.push(watch.link.key().to_owned());
            None
        }
        Step::Failed => None,
        Step::RateLimited { reset_at } => Some(reset_at),
    }
}

/// One whole watcher lifetime. It ends when the session's command endpoint is
/// gone, and the runner aborts the registry task in every other exit path.
///
/// Wait for an explicit request before even listing links. No startup read,
/// timer, or automatic retry, including after a rate limit expires.
pub(crate) async fn watch<S>(
    store: SessionStore,
    root: PathBuf,
    session: String,
    program: String,
    mut send: S,
    mut wake: mpsc::UnboundedReceiver<WatchRequest>,
) -> String
where
    S: FnMut(String) -> bool,
{
    let fetch: Box<Fetch> = Box::new(gh_fetch(program));
    let mut watcher = Watcher::for_session(&session);
    while let Some(request) = wake.recv().await {
        let WatchRequest { reply, completion } = request;
        let wall = Utc::now();
        let now = Instant::now();
        // A pause is decided BEFORE the poll: the poll would return early
        // anyway, and a wake must report the state rather than pretend to
        // check.
        let blocked = watcher.wake_block(now);
        let links = match store.list_refs(&root, &session).await {
            Ok(refs) => refs
                .iter()
                .filter_map(|reference| link_status::target(&reference.kind, &reference.url))
                // A stacked pull request is NOT watched: its one read is a
                // stack document, which this watcher has no poll path for,
                // and a PR poll against a stack's number would describe a
                // different object. The chip still reads it on demand.
                .filter(|target| target.kind != link_status::Kind::Stack)
                .collect::<Vec<_>>(),
            Err(error) => {
                tracing::warn!("PR watcher cannot read session links: {error:#}");
                let _ = reply.send(Some(Wake::ListFailed));
                continue;
            }
        };
        // Acknowledge admission before the (possibly slow) gh commands.
        let admission = match blocked {
            Some(rate_limited) => rate_limited,
            None if links.is_empty() => Wake::Nothing,
            None => Wake::Polled,
        };
        // A queued HTTP wake may have timed out before admission.
        if reply.send(Some(admission)).is_err() {
            continue;
        }
        let (notice, result) = watcher
            .tick(&links, &fetch, Tick { now, woken: true }, wall)
            .await;
        if let Some(text) = notice
            && !send(text)
        {
            return "PR watcher stopped: session ended".into();
        }
        if let Some(completion) = completion {
            let _ = completion.send(result);
        }
    }
    "PR watcher stopped: command channel closed".into()
}

/// Start one watcher in the session's existing background registry. The task
/// delivers no completion event: its only output is the automatic turn.
///
/// The returned sender is the only trigger for a check.
pub(crate) fn spawn(
    background: &crate::tools::BackgroundTasks,
    store: SessionStore,
    root: PathBuf,
    session: String,
    program: String,
    send: impl FnMut(String) -> bool + Send + 'static,
) -> Result<(u64, mpsc::UnboundedSender<WatchRequest>), String> {
    let (wake, wakes) = mpsc::unbounded_channel();
    background
        .spawn_silent("PR watch".into(), move || async move {
            watch(store, root, session, program, send, wakes).await
        })
        .map(|id| (id, wake))
}

fn observe_pr(doc: &Value) -> Option<Observed> {
    let terminal = match doc.get("state")?.as_str()? {
        "MERGED" => Some(Terminal::Merged),
        "CLOSED" => Some(Terminal::Closed),
        "OPEN" => None,
        _ => return None,
    };
    Some(Observed {
        terminal,
        ..Observed::default()
    })
}

/// The unresolved half of the decision document: how many of the first page's
/// threads are open, and whether another page was advertised. `None` is a
/// document this cannot read — a missing (or `null`) list, a node without a
/// boolean `isResolved`, a `pageInfo` that does not answer — and the caller
/// turns that into an UNKNOWN count, never into zero. One page is enough for
/// the notice: a pull request past it is stated as a floor (`N+`) instead of
/// costing every poll another request.
fn thread_page(pr: &Value) -> Option<ThreadPage> {
    let threads = pr.get("reviewThreads")?;
    let mut count = 0u32;
    for node in threads.get("nodes")?.as_array()? {
        // A node without a boolean `isResolved` makes the page unusable: the
        // excluded thread could be an unresolved one.
        if !node.get("isResolved")?.as_bool()? {
            count = count.saturating_add(1);
        }
    }
    let more = threads.pointer("/pageInfo/hasNextPage")?.as_bool()?;
    Some(ThreadPage { count, more })
}

/// One `reviewThreads` page, reduced to what the notice says about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ThreadPage {
    count: u32,
    more: bool,
}

/// The count as this watcher COMPARES and PRINTS it: `None` is "not read"
/// (never `0`), and a page that advertised another one is a floor. Both halves
/// are ONE PAGE — the page this watcher reads and the page an add-time
/// observation stores — so the two numbers are commensurable by construction
/// and no total is ever guessed back into a page.
fn unresolved_value(observed: &Observed) -> Option<(u32, bool)> {
    let count = observed.unresolved?;
    if observed.capped && count == 0 {
        // "At least zero" is not a clean pull request: the open threads may all
        // sit behind page one. Unknown, then — never `Some(0)`.
        return None;
    }
    Some((count, observed.capped))
}

/// A wall-clock instant cut back to a WHOLE SECOND — the resolution GitHub
/// stamps `created_at` with, and the reason membership is decided by ID.
fn floor_second(at: DateTime<Utc>) -> DateTime<Utc> {
    at.trunc_subsecs(0)
}

fn observe_issue(doc: &Value) -> Option<Observed> {
    match doc.get("state")?.as_str()?.to_ascii_uppercase().as_str() {
        "OPEN" => Some(Observed::default()),
        "CLOSED" => Some(Observed {
            terminal: Some(Terminal::Closed),
            ..Observed::default()
        }),
        _ => None,
    }
}

/// One tick's clock: the monotonic instant every cooldown is measured against,
/// and whether a human asked for this tick with `👁`.
#[derive(Clone, Copy, Debug)]
struct Tick {
    now: Instant,
    woken: bool,
}

/// The unresolved count's own memory, handed to [`transitions`] so the three
/// facts it needs stay one thing: this tick's clock and who asked, when this
/// link last stated a count (or first knew one), and which value it named.
struct CountNotice<'a> {
    tick: Tick,
    last: &'a mut Option<Instant>,
    announced: &'a mut Option<(u32, bool)>,
}

/// The lines a change from `previous` to `now` produces. Terminal states win
/// over everything else (there is no useful "approved" line for a merge).
fn transitions(
    link: &Target,
    previous: &Observed,
    now: &Observed,
    notice: &mut CountNotice<'_>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if now.review == Some(ReviewDecision::Changes)
        && previous.review != Some(ReviewDecision::Changes)
    {
        lines.push(format!("{} 要求修改", label(link)));
    } else if now.review == Some(ReviewDecision::Approved)
        && previous.review != Some(ReviewDecision::Approved)
    {
        lines.push(format!("{} 已批准", label(link)));
    }
    // A check that was not failing before and is failing now is the
    // transition; a still-failing set is not repeated every poll. This also
    // covers a newly added check failing while another was already red.
    let newly_failing = now
        .failing
        .iter()
        .filter(|name| !previous.failing.contains(name))
        .collect::<Vec<_>>();
    if !newly_failing.is_empty() {
        lines.push(format!(
            "{} 检查失败：{}（{} 项）",
            label(link),
            newly_failing
                .iter()
                .map(|name| name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            newly_failing.len()
        ));
    }
    // The unresolved review-thread count is the one number that can sit still
    // for days, so it is stated as a VALUE and not as an event: it fires when
    // the value read differs from the one this link last ANNOUNCED — up, down,
    // to zero, or an unknown count becoming a known one — and never a second
    // time for a value that is already on the record. There is no periodic
    // repeat: an unchanged count re-stated every half hour was this watcher's
    // one way of turning a still number into a stream of turns. A count that
    // could not be read is `None` and says nothing at all: never a count,
    // never a clearing.
    //
    // The value is the DISPLAYED pair `(count, floor)`, so `100+` and `100` are
    // two different values: establishing a floor and lifting one are each said
    // once, and `3 → 4 → 3` states three twice, because the second three is a
    // change nobody has been told about.
    let before = unresolved_value(previous);
    let after = unresolved_value(now);
    if let Some(count) = after {
        let changed = before != after;
        // Both paths — the timer and a `👁` press — require the same thing, and
        // it is the whole rule: the displayed value must differ from the one
        // this link last announced. What differs between them is only WHEN an
        // unannounced value may be stated:
        //
        // - A timer tick states a change at once. A value that has not moved
        //   since it was observed — a baseline whose threads were already open
        //   when the link was added — waits one whole `UNRESOLVED_BASELINE_DELAY`
        //   so that count is neither news at the add nor lost: it is stated
        //   once, and that is all. Zero never gets that delay, because "no open
        //   threads" is not worth a notice of its own.
        // - A `👁` press states any unannounced value immediately, inside the
        //   delay and after it alike. Zero is a value like any other here:
        //   `当前无未解决评论` is an answer.
        let unannounced = *notice.announced != Some(count);
        let send = unannounced
            && (notice.tick.woken
                || changed
                || (count.0 > 0
                    && notice.last.is_some_and(|at| {
                        notice.tick.now.saturating_duration_since(at) >= UNRESOLVED_BASELINE_DELAY
                    })));
        // The WORDING is about what was measured, never about which tick asked:
        // "已清零" needs a count that was read as a positive number before, so
        // an unknown count that reads zero is simply the first count — stated
        // neutrally, with no claim about a past.
        let said = send.then(|| {
            if count.0 > 0 {
                let floor = if count.1 { "+" } else { "" };
                format!("{} 有 {}{floor} 条未解决评论", label(link), count.0)
            } else if matches!(before, Some((known, _)) if known > 0) {
                format!("{} 未解决评论已清零", label(link))
            } else {
                format!("{} 当前无未解决评论", label(link))
            }
        });
        if let Some(line) = said {
            lines.push(line);
            *notice.last = Some(notice.tick.now);
            *notice.announced = Some(count);
        }
    }
    lines
}

/// The sample shape: header + first event on line one, details after it, and
/// the disclaimer as the final line.
fn render(lines: &[String]) -> String {
    let mut text = format!("{HEADER} {}", lines[0]);
    for line in &lines[1..] {
        text.push('\n');
        text.push_str(line);
    }
    text.push('\n');
    text.push_str(DISCLAIMER);
    text
}

/// One-line excerpt: whitespace collapsed, bounded, Chinese quotes kept in
/// the caller's `author · "…"` shape.
fn comment_line(author: &str, body: &str) -> Option<String> {
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if body.is_empty() {
        return None;
    }
    let mut excerpt: String = body.chars().take(100).collect();
    if body.chars().count() > 100 {
        excerpt.push('…');
    }
    Some(format!("{} · \"{excerpt}\"", author.trim()))
}

fn since(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The failing check names from `check-runs` and legacy commit statuses, in
/// API order and de-duplicated. Anything not completed counts as pending,
/// not failing — the same conservative split as `link_status`. `None` is a
/// record the watcher cannot READ: a field that is present but of the wrong
/// type is not "pending" and not "gone", and treating it as either loses a
/// failure or re-announces it later.
fn failing_checks(check_runs: &[Value], statuses: &[Value]) -> Option<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        if !name.is_empty() && !names.iter().any(|seen| seen == name) {
            names.push(name.to_owned());
        }
    };
    for run in check_runs {
        if !field(run, "status")?.eq_ignore_ascii_case("COMPLETED") {
            continue;
        }
        if matches!(
            field(run, "conclusion")?.to_ascii_uppercase().as_str(),
            "FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
        ) {
            push(&field(run, "name")?);
        }
    }
    for context in statuses {
        if matches!(
            field(context, "state")?.to_ascii_uppercase().as_str(),
            "ERROR" | "FAILURE"
        ) {
            push(&field(context, "context")?);
        }
    }
    Some(names)
}

/// One string field of a check record: `""` when absent (an unfinished run
/// reports no conclusion), `None` when it is present but not a string.
fn field(item: &Value, name: &str) -> Option<String> {
    match item.get(name) {
        None => Some(String::new()),
        Some(Value::String(raw)) => Some(raw.clone()),
        Some(_) => None,
    }
}

/// One page of notes, VALIDATED. An item the watcher cannot identify (a
/// missing or non-integer id) or cannot place in time (a timestamp that is
/// absent or unparseable) is not absent activity: dropping it would put it
/// behind a cursor that can never re-read it, and an id of `0` would bypass
/// dedupe and be announced forever. Such a page fails the whole staged read
/// instead — the same path as an incomplete page — and the next poll retries.
///
/// Every one of those is DETERMINISTIC: the same payload answers the same way
/// on every poll, so it is reported as incompleteness (and eventually stops
/// the watch with a stated reason) rather than as a failure that would retry
/// silently forever.
fn parse_notes(value: &Value) -> Result<Vec<Note>, Step> {
    let mut notes = Vec::new();
    for item in value
        .as_array()
        .ok_or(Step::Incomplete(Unwhole::Malformed))?
    {
        // A PENDING review is not an event yet: the reviewer has not submitted
        // it, so `submitted_at` is legitimately null. Skipping it is correct;
        // treating it as malformed stopped the watch on real PRs (a rebase
        // that re-requested review leaves one behind).
        let pending_review = item
            .get("state")
            .and_then(Value::as_str)
            .is_some_and(|state| state.eq_ignore_ascii_case("PENDING"))
            && item.get("submitted_at").is_none_or(Value::is_null);
        if pending_review {
            continue;
        }
        let id = match item.get("fullDatabaseId") {
            Some(Value::String(id)) => id.parse::<u64>().ok(),
            Some(id) => id.as_u64(),
            None => item.get("id").and_then(Value::as_u64),
        }
        .filter(|id| *id > 0)
        .ok_or(Step::Incomplete(Unwhole::Malformed))?;
        let raw = item
            .get("created_at")
            .or_else(|| item.get("submitted_at"))
            .and_then(Value::as_str)
            .ok_or(Step::Incomplete(Unwhole::Malformed))?;
        let at = DateTime::parse_from_rfc3339(raw)
            .map_err(|_| Step::Incomplete(Unwhole::Malformed))?
            .with_timezone(&Utc);
        let body = match item.get("body") {
            None => String::new(),
            Some(Value::String(body)) => body.clone(),
            Some(_) => return Err(Step::Incomplete(Unwhole::Malformed)),
        };
        notes.push(Note {
            id,
            author: item
                .pointer("/user/login")
                .and_then(Value::as_str)
                .unwrap_or("ghost")
                .to_owned(),
            at,
            body,
        });
    }
    notes.sort_by_key(|note| (note.at, note.id));
    Ok(notes)
}

fn backoff(reset_at: Option<i64>, wall: DateTime<Utc>) -> Duration {
    let Some(reset_at) = reset_at else {
        return DEFAULT_BACKOFF;
    };
    let seconds = (reset_at - wall.timestamp()).max(1) as u64;
    Duration::from_secs(seconds)
}

/// Production fetcher: `gh api -i`, which prints the status line and headers
/// even for a 304 (where it exits non-zero but the answer is still useful).
fn gh_fetch(program: String) -> impl Fn(Request) -> BoxFuture<'static, Reply> + Send + Sync {
    move |request| {
        let program = program.clone();
        Box::pin(async move { gh_get(&program, request).await })
    }
}

/// The one `gh api` invocation both the watcher and the chip's thread read
/// use: same command line, same header parsing, same timeout.
pub(crate) async fn gh_get(program: &str, request: Request) -> Reply {
    let mut command = tokio::process::Command::new(program);
    // The watcher is cancelled by aborting its task; without this the `gh`
    // child would keep running after the session is gone.
    command.kill_on_drop(true);
    command
        .arg("api")
        .arg("-i")
        .arg("--hostname")
        .arg("github.com");
    match &request.query {
        // A GraphQL read is a POST: `-f` supplies the body, and the answer
        // carries no ETag to revalidate, so none is sent.
        Some(query) => {
            command.arg("-f").arg(format!("query={query}"));
        }
        None => {
            command.arg("--method").arg("GET");
        }
    }
    command.arg("-H").arg("Accept: application/vnd.github+json");
    if let Some(etag) = &request.etag {
        command.arg("-H").arg(format!("If-None-Match: {etag}"));
    }
    command.arg(&request.path);
    let Ok(Ok(output)) = tokio::time::timeout(GH_TIMEOUT, command.output()).await else {
        return Reply::default();
    };
    parse_gh_output(&output.stdout)
}

fn parse_gh_output(bytes: &[u8]) -> Reply {
    let text = String::from_utf8_lossy(bytes);
    let (head, body) = match text.find("\r\n\r\n") {
        Some(index) => (&text[..index], &text[index + 4..]),
        None => match text.find("\n\n") {
            Some(index) => (&text[..index], &text[index + 2..]),
            None => (&text[..], ""),
        },
    };
    let mut reply = Reply {
        body: body.as_bytes().to_vec(),
        ..Reply::default()
    };
    for line in head.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("HTTP/") {
            reply.status = rest
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "etag" => reply.etag = Some(value.trim().to_owned()),
            "link" => reply.link = Some(value.trim().to_owned()),
            "x-ratelimit-reset" => reply.reset_at = value.trim().parse().ok(),
            _ => {}
        }
    }
    reply
}

/// The `rel="next"` target of a `Link` header, as a `gh api` path. `gh`
/// accepts the absolute URL too, but a path keeps the request log (and the
/// test seam) readable.
fn next_page(link: Option<&str>) -> Option<String> {
    for entry in link?.split(',') {
        let entry = entry.trim();
        if !entry.contains("rel=\"next\"") {
            continue;
        }
        let rest = entry.strip_prefix('<')?;
        let end = rest.find('>')?;
        let target = &rest[..end];
        return Some(
            target
                .strip_prefix("https://api.github.com/")
                .unwrap_or(target)
                .to_owned(),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex as StdMutex};

    fn link(pr: bool, number: u64) -> Target {
        link_in("acme/widget", pr, number)
    }

    /// A link in any repository. A test that UNLINKS (which leaves a lifetime
    /// token on its own session's link) uses its own repository so it cannot
    /// disturb a test watching `acme/widget`, nor one of two sessions watching
    /// the same fixture.
    fn link_in(repo: &str, pr: bool, number: u64) -> Target {
        let (kind, action) = if pr {
            ("pr", "pull")
        } else {
            ("issue", "issues")
        };
        crate::link_status::target(
            kind,
            &format!("https://github.com/{repo}/{action}/{number}"),
        )
        .expect("a watcher test link is a GitHub PR/issue")
    }

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + seconds, 0).unwrap()
    }

    /// A whole second plus a fraction: the local clock, which GitHub never
    /// reports and a watermark must never be compared against.
    fn at_sub(seconds: i64, nanos: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + seconds, nanos).unwrap()
    }

    /// A REST `repos/{repo}/pulls/{n}` document, shaped like the real one:
    /// state, `merged`, `merged_at`, `draft`, `head.sha`, the title, the
    /// mergeability and the diff counters — and NO `reviewDecision`, which
    /// GitHub publishes only through GraphQL. A fixture that invented that
    /// field would let the watcher pass a test by reading something GitHub
    /// never sends.
    fn pr_body(state: &str, merged: bool, sha: &str) -> Value {
        json!({
            "state": state,
            "merged": merged,
            "merged_at": merged.then_some("2023-11-14T22:13:20Z"),
            "draft": false,
            "head": {"sha": sha},
            "title": "A watched pull request",
            "mergeable_state": "clean",
            "additions": 12,
            "deletions": 3,
            "changed_files": 4,
        })
    }

    fn checks(items: &[(&str, &str)]) -> Value {
        json!({
            "total_count": items.len(),
            "check_runs": items.iter().map(|(name, conclusion)| json!({
                "__typename": "CheckRun",
                "name": name,
                "status": "COMPLETED",
                "conclusion": conclusion,
            })).collect::<Vec<_>>()
        })
    }

    fn no_statuses() -> Value {
        json!({"state": "success", "statuses": []})
    }

    fn statuses(items: &[(&str, &str)]) -> Value {
        json!({
            "state": "failure",
            "statuses": items.iter().map(|(context, state)| json!({
                "context": context,
                "state": state,
            })).collect::<Vec<_>>()
        })
    }

    /// The reviews endpoint answers ASCENDING by `submitted_at` and ignores
    /// `sort`/`direction`, so the fixture always answers in that order: a
    /// fixture that reversed it would model a response GitHub never sends.
    fn reviews(items: &[(i64, &str, &str, &str, &str)]) -> Value {
        let mut rows = items.to_vec();
        rows.sort_by(|a, b| a.3.cmp(b.3).then(a.0.cmp(&b.0)));
        json!(
            rows.iter()
                .map(|(id, author, state, at, body)| json!({
                    "id": id,
                    "user": {"login": author},
                    "state": state,
                    "submitted_at": at,
                    "body": body,
                }))
                .collect::<Vec<_>>()
        )
    }

    fn comments(items: &[(i64, &str, &str, &str)]) -> Value {
        json!(
            items
                .iter()
                .map(|(id, author, at, body)| json!({
                    "id": id,
                    "user": {"login": author},
                    "created_at": at,
                    "body": body,
                }))
                .collect::<Vec<_>>()
        )
    }

    /// A tiny ETag-aware GitHub: responses are served per path (the full
    /// path with its query first, then its prefix so one `set` covers every
    /// page), and a request carrying the stored ETag answers 304. Every
    /// request is recorded so a test can assert the conditional
    /// short-circuit.
    type ForcedReply = Arc<StdMutex<Option<(u16, Option<i64>)>>>;
    /// One endpoint's 429 answer, with the reset it carried.
    type LimitedReply = Arc<StdMutex<Option<(String, Option<i64>)>>>;

    /// One request path held inside `fetch` until the test releases it. The
    /// two signals make the block deterministic: `entered` says the poll is
    /// suspended in this read, and `release` lets it continue.
    struct Gate {
        path: String,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[derive(Clone, Default)]
    struct FakeGh {
        responses: Arc<StdMutex<HashMap<String, (String, Value)>>>,
        /// `Link` headers by path, for paginated lists.
        links: Arc<StdMutex<HashMap<String, String>>>,
        requests: Arc<StdMutex<Vec<Request>>>,
        /// When set, every request answers this status (rate-limit tests).
        forced: ForcedReply,
        /// Answers 429 (with this `X-RateLimit-Reset`) for exactly this path
        /// — a rate limit that hits ONE endpoint mid-poll.
        limited: LimitedReply,
        /// Answers 500 for exactly this path — a non-rate-limit failure that
        /// must not consume anything the poll read before it.
        broken: Arc<StdMutex<Option<String>>>,
        /// 304 answers, so a test can prove a resource was revalidated.
        not_modified: Arc<StdMutex<usize>>,
        /// One request path to hold open until the test releases it.
        gate: Arc<StdMutex<Option<Gate>>>,
    }

    impl FakeGh {
        fn set(&self, key: &str, etag: &str, body: Value) {
            self.responses
                .lock()
                .unwrap()
                .insert(key.into(), (etag.into(), body));
        }

        /// Answer the watcher's one GraphQL read with GitHub's aggregate
        /// review decision and a thread page with nothing open on it. `None`
        /// is GitHub's own `null` — no decision (`REVIEW_REQUIRED`), never a
        /// guess. The `reviewThreads` field is always there because GitHub's
        /// answer always has it: a fixture without it would let this code pass
        /// by reading a document that never arrives.
        fn decision(&self, review: Option<&str>) {
            self.threads(review, 0, false);
        }

        /// Answer that same read with `open` unresolved review threads on its
        /// first page — and, when `more`, another page advertised, which makes
        /// the count a FLOOR. Every fixture carries the `reviewThreads` field,
        /// because GitHub's answer always does.
        fn threads(&self, review: Option<&str>, open: usize, more: bool) {
            let nodes = (0..open)
                .map(|_| json!({"isResolved": false}))
                .collect::<Vec<_>>();
            self.set(
                "graphql",
                "graphql-v1",
                json!({"data": {"repository": {"pullRequest": {
                    "reviewDecision": review,
                    "reviewThreads": {
                        "pageInfo": {"hasNextPage": more, "endCursor": "CURSOR"},
                        "nodes": nodes,
                    },
                }}}}),
            );
        }

        /// Serve `path` with a `rel="next"` page at `next`.
        fn link(&self, path: &str, next: &str) {
            self.links.lock().unwrap().insert(
                path.into(),
                format!("<https://api.github.com/{next}>; rel=\"next\""),
            );
        }

        fn requests(&self) -> Vec<Request> {
            self.requests.lock().unwrap().clone()
        }

        fn not_modified(&self) -> usize {
            *self.not_modified.lock().unwrap()
        }

        /// Hold the FIRST request to `path` until `release` is notified, and
        /// answer `entered` when that request is being awaited. No sleep or
        /// scheduling assumption decides when the block starts.
        fn block_on(&self, path: &str) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            *self.gate.lock().unwrap() = Some(Gate {
                path: path.to_owned(),
                entered: entered.clone(),
                release: release.clone(),
            });
            (entered, release)
        }

        // Derive each GraphQL alias from the same per-resource fixture data
        // as the REST overflow walks. Record only actual requests, not the
        // fixture lookups: a missing batch or extra request stays observable.
        fn batch(&self, query: &str) -> Reply {
            let resources = self.responses.lock().unwrap();
            let links = self.links.lock().unwrap();
            let mut doc = json!({"data": {}, "errors": []});
            let read = |path: &str| {
                resources
                    .get(&format!("{path}?per_page=100"))
                    .or_else(|| resources.get(path))
                    .map(|(_, doc)| doc.clone())
                    .unwrap_or(Value::Null)
            };
            let more = |path: &str| links.contains_key(&format!("{path}?per_page=100"));
            let decision = read("graphql");
            if decision.get("errors").is_some() || decision.pointer("/data/p0").is_some() {
                return Reply {
                    status: 200,
                    body: serde_json::to_vec(&decision).unwrap(),
                    ..Reply::default()
                };
            }
            for (i, alias) in query.split(": repository(owner: \"").skip(1).enumerate() {
                let (owner, alias) = alias.split_once("\", name: \"").unwrap();
                let (name, alias) = alias.split_once("\") { ").unwrap();
                let (field, alias) = alias.split_once("(number: ").unwrap();
                let number = alias.split_once(')').unwrap().0;
                let repo = format!("repos/{owner}/{name}");
                let collection = if field == "issue" { "issues" } else { "pulls" };
                let path = format!("{repo}/{collection}/{number}");
                let mut main = read(&path);
                let key = format!("p{i}");
                if main.is_null() || self.broken.lock().unwrap().as_deref() == Some(&path) {
                    doc["errors"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"path":[key,field]}));
                    continue;
                }
                if field == "pullRequest" {
                    let sha = main["head"]["sha"].as_str().unwrap_or_default();
                    let checks = format!("{repo}/commits/{sha}/check-runs");
                    let status = format!("{repo}/commits/{sha}/status");
                    let reviews = format!("{path}/reviews");
                    let mut nodes = Vec::new();
                    for (resource, list, ty) in [
                        (&checks, "check_runs", "CheckRun"),
                        (&status, "statuses", "StatusContext"),
                    ] {
                        if let Some(items) = read(resource)[list].as_array() {
                            for mut item in items.iter().cloned() {
                                item["__typename"] = json!(ty);
                                nodes.push(item);
                            }
                        }
                    }
                    let mut rows = read(&reviews);
                    if let Some(items) = rows.as_array_mut() {
                        for row in items {
                            let id = row["id"].take();
                            row["fullDatabaseId"] =
                                id.as_u64().map_or(id, |n| json!(n.to_string()));
                        }
                    }
                    let verdict = &decision["data"]["repository"]["pullRequest"];
                    main = json!({
                        "state": if main["merged"] == true { json!("MERGED") } else { main["state"].clone() },
                        "headRefOid":sha, "isDraft":main["draft"],
                        "mergedAt":main["merged_at"], "title":main["title"],
                        "reviewDecision":verdict["reviewDecision"],
                        "mergeStateStatus":main["mergeable_state"].as_str().map(str::to_ascii_uppercase),
                        "additions":main["additions"], "deletions":main["deletions"],
                        "changedFiles":main["changed_files"],
                        "reviewThreads":verdict["reviewThreads"],
                        "commits":{"nodes":[{"commit":{"statusCheckRollup":{"contexts":{
                            "pageInfo":{"hasNextPage":more(&checks) || more(&status)}, "nodes":nodes
                        }}}}]},
                        "reviews":{"pageInfo":{"hasNextPage":more(&reviews)},"nodes":rows}
                    });
                }
                doc["data"][key][field] = main;
            }
            Reply {
                status: 200,
                body: serde_json::to_vec(&doc).unwrap(),
                ..Reply::default()
            }
        }

        fn fetch(&self) -> Box<Fetch> {
            let fake = self.clone();
            Box::new(move |request| {
                let fake = fake.clone();
                Box::pin(async move {
                    fake.requests.lock().unwrap().push(request.clone());
                    let gate = {
                        let mut slot = fake.gate.lock().unwrap();
                        if slot.as_ref().is_some_and(|gate| {
                            request.path.split('?').next() == Some(gate.path.as_str())
                        }) {
                            slot.take()
                        } else {
                            None
                        }
                    };
                    if let Some(gate) = gate {
                        gate.entered.notify_one();
                        gate.release.notified().await;
                    }
                    if let Some((status, reset_at)) = *fake.forced.lock().unwrap() {
                        return Reply {
                            status,
                            reset_at,
                            ..Reply::default()
                        };
                    }
                    if let Some((path, reset_at)) = fake.limited.lock().unwrap().clone()
                        && path == request.path
                    {
                        return Reply {
                            status: 429,
                            reset_at,
                            ..Reply::default()
                        };
                    }
                    if fake.broken.lock().unwrap().as_deref() == Some(request.path.as_str()) {
                        return Reply {
                            status: 500,
                            ..Reply::default()
                        };
                    }
                    if let Some(query) = &request.query {
                        return fake.batch(query);
                    }
                    let base = request.path.split('?').next().unwrap_or_default();
                    let served = {
                        let responses = fake.responses.lock().unwrap();
                        responses
                            .get(&request.path)
                            .or_else(|| responses.get(base))
                            .cloned()
                    };
                    let Some((etag, body)) = served else {
                        return Reply {
                            status: 404,
                            ..Reply::default()
                        };
                    };
                    let link = {
                        let links = fake.links.lock().unwrap();
                        links
                            .get(&request.path)
                            .or_else(|| links.get(base))
                            .cloned()
                    };
                    if request.etag.as_deref() == Some(etag.as_str()) {
                        *fake.not_modified.lock().unwrap() += 1;
                        return Reply {
                            status: 304,
                            etag: Some(etag),
                            link,
                            ..Reply::default()
                        };
                    }
                    Reply {
                        status: 200,
                        etag: Some(etag),
                        link,
                        body: serde_json::to_vec(&body).unwrap(),
                        ..Reply::default()
                    }
                })
            })
        }
    }

    /// One open pull request with two green checks, no reviews, and no
    /// aggregate decision, in any repository.
    fn seed_pr(fake: &FakeGh, repo: &str, number: u64, sha: &str) {
        fake.set(
            &format!("repos/{repo}/pulls/{number}"),
            "pr-v1",
            pr_body("OPEN", false, sha),
        );
        fake.set(
            &format!("repos/{repo}/commits/{sha}/check-runs"),
            "checks-v1",
            checks(&[("build", "SUCCESS"), ("test", "SUCCESS")]),
        );
        fake.set(
            &format!("repos/{repo}/commits/{sha}/status"),
            "status-v1",
            no_statuses(),
        );
        fake.set(
            &format!("repos/{repo}/pulls/{number}/reviews"),
            "reviews-v1",
            reviews(&[]),
        );
        fake.set(
            &format!("repos/{repo}/issues/{number}/comments"),
            "comments-v1",
            comments(&[]),
        );
        fake.set(
            &format!("repos/{repo}/pulls/{number}/comments"),
            "review-comments-v1",
            comments(&[]),
        );
        fake.decision(None);
    }

    fn seed_green(fake: &FakeGh, sha: &str) {
        seed_pr(fake, "acme/widget", 27, sha);
    }

    #[tokio::test]
    async fn grouped_check_isolates_invalid_numbers_and_failed_aliases_and_updates_chips() {
        let fake = FakeGh::default();
        seed_pr(&fake, "batch-watch/widget", 1, "abc123");
        let mut links = vec![
            link_in("batch-watch/widget", true, 1),
            link_in("batch-watch/widget", true, 2147483648),
        ];
        for n in 1..=32 {
            links.push(link_in("other-watch/widget", false, n));
            if n != 2 {
                fake.set(
                    &format!("repos/other-watch/widget/issues/{n}"),
                    "issue",
                    json!({"state":"OPEN"}),
                );
                fake.set(
                    &format!("repos/other-watch/widget/issues/{n}/comments"),
                    "comments",
                    json!([]),
                );
            }
        }
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("batch-watch");
        let tick = Tick {
            now: Instant::now(),
            woken: true,
        };
        let (_, result) = watcher.tick(&links, &*fetch, tick, at(0)).await;
        assert_eq!(
            (result.checked, result.baselines, result.failed),
            (32, 32, 2)
        );
        let reads = graphql_reads(&fake);
        assert_eq!(reads.len(), 2);
        assert_eq!(fake.requests().len(), 2);
        let first = reads[0].query.as_deref().unwrap();
        assert_eq!(first.matches(": repository(").count(), 32);
        assert!(first.contains("pullRequest(number: 1)") && first.contains("issue(number: 1)"));
        assert!(!first.contains("2147483648"));
        assert!(first.contains("fullDatabaseId") && first.contains("contexts(first:"));
        assert_eq!(
            reads[1]
                .query
                .as_deref()
                .unwrap()
                .matches(": repository(")
                .count(),
            1
        );
        fake.set(
            "repos/batch-watch/widget/commits/abc123/check-runs",
            "red",
            checks(&[("build", "FAILURE")]),
        );
        let (notice, result) = watcher.tick(&links, &*fetch, tick, at(1)).await;
        assert!(notice.unwrap().contains("检查失败：build"));
        assert_eq!((result.checked, result.failed), (32, 2));
        assert!(
            link_status::cached_status("pr", &links[0].url)
                .unwrap()
                .blocked
        );
        assert!(
            fake.requests()
                .iter()
                .all(|r| r.path == "graphql" || r.path.contains("/comments?since="))
        );
    }

    #[tokio::test]
    async fn graphql_rate_limit_in_a_successful_http_response_pauses_the_watcher() {
        let fake = FakeGh::default();
        fake.set(
            "graphql",
            "limit",
            json!({"errors":[{"type":"RATE_LIMITED"}]}),
        );
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let tick = Tick {
            now: Instant::now(),
            woken: true,
        };
        let (_, result) = watcher.tick(&[link(true, 27)], &*fetch, tick, at(0)).await;
        assert!(result.until.is_some());
        assert_eq!(result.checked, 0);
    }

    #[tokio::test]
    async fn check_receipt_tracks_baselines_changes_failures_and_rate_limits() {
        let fake = FakeGh::default();
        let mut watcher = Watcher::for_session("receipt");
        let issue = "repos/receipt/widget/issues/1";
        let links = [link_in("receipt/widget", false, 1)];
        let tick = Tick {
            now: Instant::now(),
            woken: true,
        };
        let fetch = fake.fetch();
        fake.set(issue, "v1", json!({"state": "open"}));
        fake.set(&format!("{issue}/comments"), "c1", json!([]));
        let (_, first) = watcher.tick(&links, &*fetch, tick, at(0)).await;
        assert_eq!((first.checked, first.baselines, first.failed), (1, 1, 0));
        let (_, same) = watcher.tick(&links, &*fetch, tick, at(1)).await;
        assert_eq!((same.checked, same.baselines, same.changed), (1, 0, false));
        *fake.forced.lock().unwrap() = Some((500, None));
        let (_, failed) = watcher.tick(&links, &*fetch, tick, at(2)).await;
        assert_eq!((failed.checked, failed.failed), (0, 1));
        *fake.forced.lock().unwrap() = None;
        fake.set(issue, "v2", json!({"state": "closed"}));
        let (notice, closed) = watcher.tick(&links, &*fetch, tick, at(3)).await;
        assert!(notice.is_some() && closed.changed);
        let (_, done) = watcher.tick(&links, &*fetch, tick, at(4)).await;
        assert_eq!((done.checked, done.failed), (0, 0));
        let reset = at(100).timestamp();
        *fake.forced.lock().unwrap() = Some((429, Some(reset)));
        let (_, limited) = watcher
            .tick(&[link_in("receipt/widget", false, 2)], &*fetch, tick, at(5))
            .await;
        assert_eq!(limited.until, Some(reset));
    }

    #[tokio::test]
    async fn a_transition_turns_into_one_exact_message_and_an_unchanged_poll_is_silent() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        // Baseline: no turn, but the state was observed.
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );
        let after_baseline = fake.requests().len();

        // The grouped read is fresh; only REST resources revalidate. Nothing
        // changed, so no turn.
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None
        );
        let requests = fake.requests();
        assert!(requests.len() > after_baseline);
        for request in &requests[after_baseline..] {
            // Comment lists are conditioned by their `since=` watermark;
            // every other REST resource revalidates with If-None-Match. The
            // one exception is the GraphQL batch, which carries no
            // validator: GitHub publishes `reviewDecision` nowhere else, so
            // it is re-read on every poll.
            assert!(
                request.etag.is_some()
                    || request.path.contains("?since=")
                    || request.query.is_some(),
                "an unchanged poll only sends conditional reads plus the one \
                 decision read: {request:?}"
            );
        }

        // Checks turn red: one message, header on line one, disclaimer last.
        fake.set(
            "repos/acme/widget/pulls/27",
            "pr-v2",
            pr_body("OPEN", false, "abc123"),
        );
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "checks-v2",
            checks(&[("build", "FAILURE"), ("test", "FAILURE")]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
            .await
            .expect("a transition is one turn");
        assert!(message.starts_with(HEADER), "{message}");
        assert!(
            message.contains("PR acme/widget#27 检查失败：build, test（2 项）"),
            "{message}"
        );
        assert!(message.ends_with(DISCLAIMER), "{message}");

        // The same observed state never fires again.
        assert_eq!(
            watcher.poll(&[link], &*fetch, Instant::now(), at(3)).await,
            None
        );
    }

    #[tokio::test]
    async fn a_new_comment_names_its_author_and_a_one_line_excerpt() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );
        // A comment bumps the PR document (GitHub's own updated_at does this)
        // and is fetched once through the `since=` watermark.
        fake.set(
            "repos/acme/widget/pulls/27",
            "pr-v2",
            pr_body("OPEN", false, "abc123"),
        );
        fake.set(
            "repos/acme/widget/issues/27/comments",
            "comments-v2",
            comments(&[(
                1,
                "discord9",
                "2023-11-14T22:13:21Z",
                "这版先别合，测试挂了\r\n多跑一遍",
            )]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("a new comment is one turn");
        assert!(message.starts_with(HEADER), "{message}");
        assert!(
            message.contains(
                "PR acme/widget#27 收到新评论\ndiscord9 · \"这版先别合，测试挂了 多跑一遍\""
            ),
            "{message}"
        );
        // The same comment id is not announced twice.
        fake.set(
            "repos/acme/widget/pulls/27",
            "pr-v3",
            pr_body("OPEN", false, "abc123"),
        );
        assert_eq!(
            watcher.poll(&[link], &*fetch, Instant::now(), at(2)).await,
            None
        );
    }

    #[tokio::test]
    async fn changes_in_one_poll_coalesce_into_one_message() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        fake.set(
            "repos/acme/widget/issues/9",
            "issue-v1",
            json!({"state": "OPEN"}),
        );
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let pr = link(true, 27);
        let issue = link(false, 9);
        assert_eq!(
            watcher
                .poll(&[pr.clone(), issue.clone()], &*fetch, Instant::now(), at(0))
                .await,
            None
        );
        fake.set(
            "repos/acme/widget/pulls/27",
            "pr-v2",
            pr_body("OPEN", true, "abc123"),
        );
        fake.set(
            "repos/acme/widget/issues/9",
            "issue-v2",
            json!({"state": "CLOSED"}),
        );
        let message = watcher
            .poll(&[pr, issue], &*fetch, Instant::now(), at(1))
            .await
            .expect("one burst is one turn");
        assert!(message.contains("PR acme/widget#27 已合并"), "{message}");
        assert!(message.contains("Issue acme/widget#9 已关闭"), "{message}");
        // Both lines live in the same message, not two messages.
        assert_eq!(
            message
                .lines()
                .filter(|line| line.starts_with(HEADER))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn merging_or_closing_stops_future_polls() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        fake.set(
            "repos/acme/widget/issues/9",
            "issue-v1",
            json!({"state": "OPEN"}),
        );
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let pr = link(true, 27);
        let issue = link(false, 9);
        assert_eq!(
            watcher
                .poll(&[pr.clone(), issue.clone()], &*fetch, Instant::now(), at(0))
                .await,
            None
        );
        fake.set(
            "repos/acme/widget/pulls/27",
            "pr-v2",
            pr_body("CLOSED", false, "abc123"),
        );
        fake.set(
            "repos/acme/widget/issues/9",
            "issue-v2",
            json!({"state": "CLOSED"}),
        );
        let message = watcher
            .poll(&[pr.clone(), issue.clone()], &*fetch, Instant::now(), at(1))
            .await
            .unwrap();
        assert!(message.contains("PR acme/widget#27 已关闭"), "{message}");
        let calls = fake.requests().len();
        // Both links are no longer watched: even a changed answer is never
        // requested again.
        fake.set(
            "repos/acme/widget/pulls/27",
            "pr-v9",
            pr_body("OPEN", false, "abc123"),
        );
        assert_eq!(
            watcher
                .poll(&[pr, issue], &*fetch, Instant::now(), at(2))
                .await,
            None
        );
        assert_eq!(fake.requests().len(), calls);
    }

    #[tokio::test]
    async fn an_added_link_baselines_from_its_add_time_observation_silently() {
        use crate::link_status::{OPEN, READY, seed_baseline_for_test, status_for_test};

        let added = crate::link_status::target("pr", "https://github.com/acme/widget/pull/77")
            .expect("a GitHub PR target");
        // The first sync of a session has no add-time observation: the
        // existing link is baselined by its own first poll.
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("add-77");
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );

        // Add #77 while the watcher is live: the status prewarm observed it
        // as OPEN with no failures and no open threads (the add-time read
        // covers every dimension the watcher compares, so an unchanged first
        // poll has nothing to say). The watcher's built-in poll (now) sees
        // that as its baseline, so the add itself emits nothing.
        seed_baseline_for_test(
            "add-77",
            "pr",
            &added.url,
            status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(0, false),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&added), &*fetch, Instant::now(), at(1))
                .await,
            None
        );

        // The first transition after the add (checks red now) is one turn.
        fake.set(
            "repos/acme/widget/pulls/77",
            "pr-v1",
            pr_body("OPEN", false, "abc123"),
        );
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "checks-v1",
            checks(&[("build", "FAILURE")]),
        );
        fake.set(
            "repos/acme/widget/commits/abc123/status",
            "status-v1",
            no_statuses(),
        );
        fake.set(
            "repos/acme/widget/pulls/77/reviews",
            "reviews-v1",
            reviews(&[(
                1,
                "alice",
                "COMMENTED",
                "2023-11-14T22:13:18Z",
                "添加之前的旧评审",
            )]),
        );
        fake.set(
            "repos/acme/widget/issues/77/comments",
            "comments-v1",
            comments(&[]),
        );
        fake.set(
            "repos/acme/widget/pulls/77/comments",
            "review-comments-v1",
            comments(&[]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&added), &*fetch, Instant::now(), at(2))
            .await
            .expect("the first later transition is one turn");
        assert!(
            message.contains("PR acme/widget#77 检查失败：build（1 项）"),
            "{message}"
        );
        assert!(
            !message.contains("添加之前的旧评审"),
            "a review older than the add observation stays silent: {message}"
        );

        // A second add whose cached observation already IS the current state
        // is a pure baseline: no turn.
        let stable = crate::link_status::target("pr", "https://github.com/acme/widget/pull/78")
            .expect("a GitHub PR target");
        let fake2 = FakeGh::default();
        fake2.set(
            "repos/acme/widget/pulls/78",
            "pr-v1",
            pr_body("OPEN", false, "def456"),
        );
        fake2.set(
            "repos/acme/widget/commits/def456/check-runs",
            "checks-v1",
            checks(&[("build", "FAILURE")]),
        );
        fake2.set(
            "repos/acme/widget/commits/def456/status",
            "status-v1",
            no_statuses(),
        );
        fake2.set(
            "repos/acme/widget/pulls/78/reviews",
            "reviews-v1",
            reviews(&[]),
        );
        fake2.set(
            "repos/acme/widget/issues/78/comments",
            "comments-v1",
            comments(&[]),
        );
        fake2.set(
            "repos/acme/widget/pulls/78/comments",
            "review-comments-v1",
            comments(&[]),
        );
        fake2.decision(None);
        seed_baseline_for_test(
            "add-78",
            "pr",
            &stable.url,
            status_for_test(OPEN, None, vec!["build".into()], None).with_unresolved_page(0, false),
        );
        let fetch2 = fake2.fetch();
        let mut watcher2 = Watcher::for_session("add-78");
        assert_eq!(
            watcher2.poll(&[], &*fetch2, Instant::now(), at(0)).await,
            None
        );
        assert_eq!(
            watcher2
                .poll(
                    std::slice::from_ref(&stable),
                    &*fetch2,
                    Instant::now(),
                    at(1)
                )
                .await,
            None,
            "adding a link whose cached state is unchanged is silent"
        );
        // The seeded baseline is real: a later green state is not a trigger
        // (only failures are), but a NEW failing name is.
        fake2.set(
            "repos/acme/widget/commits/def456/check-runs",
            "checks-v2",
            checks(&[("build", "FAILURE"), ("test", "FAILURE")]),
        );
        let message = watcher2
            .poll(
                std::slice::from_ref(&stable),
                &*fetch2,
                Instant::now(),
                at(2),
            )
            .await
            .expect("a newly failing check after the add is one turn");
        assert!(message.contains("检查失败：test（1 项）"), "{message}");
        let _ = READY;
    }

    #[tokio::test]
    async fn a_rate_limit_backs_off_until_the_reset_instant() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        *fake.forced.lock().unwrap() = Some((429, Some(1_700_000_061)));
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let started = Instant::now();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, started, at(0))
                .await,
            None
        );
        assert_eq!(
            fake.requests().len(),
            1,
            "one rejected request, no nested work"
        );
        assert!(watcher.wake_block(started).is_some());

        // Inside the window no request is attempted at all.
        *fake.forced.lock().unwrap() = None;
        let early = started + Duration::from_secs(30);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, early, at(30))
                .await,
            None
        );
        assert_eq!(fake.requests().len(), 1);

        // After the reset the watcher reads again; this first success is a
        // baseline and still emits nothing for the past.
        let reset = started + Duration::from_secs(62);
        assert_eq!(watcher.poll(&[link], &*fetch, reset, at(62)).await, None);
        assert!(
            fake.requests().len() > 1,
            "the reset instant reopens polling"
        );
        assert!(
            fake.requests().last().unwrap().etag.is_none(),
            "the baseline request carries no If-None-Match"
        );
    }

    /// The review transition comes from the AGGREGATE decision GitHub
    /// publishes through GraphQL — the same field the chip reads — never from
    /// summing individual votes, and never from a field the REST document
    /// does not carry.
    #[tokio::test]
    async fn review_decisions_and_legacy_status_contexts_are_transitions() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        // The add already saw an approval, so the baseline carries APPROVED:
        // only a NEW changes-requested decision is a transition.
        fake.decision(Some("APPROVED"));
        fake.set(
            "repos/acme/widget/pulls/27/reviews",
            "reviews-v1",
            reviews(&[(1, "alice", "APPROVED", "2023-11-14T22:13:19Z", "")]),
        );
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // A reviewer requests changes and a legacy commit status fails.
        fake.decision(Some("CHANGES_REQUESTED"));
        fake.set(
            "repos/acme/widget/pulls/27/reviews",
            "reviews-v2",
            reviews(&[
                (1, "alice", "APPROVED", "2023-11-14T22:13:19Z", ""),
                (
                    2,
                    "bob",
                    "CHANGES_REQUESTED",
                    "2023-11-14T22:13:21Z",
                    "请先补测试",
                ),
            ]),
        );
        fake.set(
            "repos/acme/widget/commits/abc123/status",
            "status-v2",
            statuses(&[("ci/build", "FAILURE")]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("review + check transitions are one turn");
        assert!(message.contains("PR acme/widget#27 要求修改"), "{message}");
        assert!(
            message.contains("PR acme/widget#27 检查失败：ci/build（1 项）"),
            "{message}"
        );
        assert!(message.contains("bob · \"请先补测试\""), "{message}");
        assert!(message.ends_with(DISCLAIMER), "{message}");
    }

    /// The instant `minutes` after `start`: the count's clock is the monotonic
    /// one, so the tests move it instead of sleeping.
    fn later(start: Instant, minutes: u64) -> Instant {
        start + Duration::from_secs(minutes * 60)
    }

    /// How many lines of `message` are EXACTLY this one. A notice is a set of
    /// whole lines, so `contains` can neither tell a line from a fragment of
    /// another line nor one notice from two. Line one carries the header
    /// prefix, which `render` adds to the first event line.
    fn lines_equal(message: &str, line: &str) -> usize {
        message
            .lines()
            .filter(|candidate| {
                *candidate == line
                    || candidate.strip_prefix(HEADER).map(str::trim_start) == Some(line)
            })
            .count()
    }

    /// One poll's GraphQL reads: the ONE request that answers both the review
    /// decision and the review-thread page.
    fn graphql_reads(fake: &FakeGh) -> Vec<Request> {
        fake.requests()
            .into_iter()
            .filter(|request| request.path == "graphql")
            .collect()
    }

    /// Unresolved review comments are the one number that can sit still for
    /// days, so they are the one notice that states a VALUE rather than an
    /// event — and a value is stated once. Eight hours of ordinary polls on
    /// three open threads say `有 3 条未解决评论` exactly one time: a count
    /// that never moves is not a reminder, and the timer is not a reminder
    /// loop.
    #[tokio::test]
    async fn unresolved_comments_are_announced_once_and_never_repeated() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        // Baseline: no threads, nothing to say about them.
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );

        // 0 → 3 is a change, in the established wording.
        fake.threads(None, 3, false);
        let reads_before = graphql_reads(&fake).len();
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 5),
                at(300),
            )
            .await
            .expect("new unresolved comments are one turn");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 3 条未解决评论"),
            1,
            "{message}"
        );
        // One request answers both halves: the count is never a second call.
        let reads = graphql_reads(&fake);
        assert_eq!(
            reads.len(),
            reads_before + 1,
            "one poll, one GraphQL read: {reads:?}"
        );
        let query = reads
            .last()
            .and_then(|read| read.query.as_deref())
            .unwrap_or_default();
        assert!(
            query.contains("reviewThreads(first: 100)"),
            "the thread page rides the decision request: {query}"
        );
        assert!(message.starts_with(HEADER), "{message}");
        assert!(message.ends_with(DISCLAIMER), "{message}");

        // The same count, polled every five minutes for eight hours, is never
        // stated again: the value did not change, and a value on the record is
        // not news however long ago it was stated.
        for minute in (10..=480u64).step_by(5) {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        later(start, minute),
                        at(minute as i64 * 60),
                    )
                    .await,
                None,
                "the same count at minute {minute} is not a second notice"
            );
        }
    }

    /// N → 0 is a change too, and it says what happened instead of going
    /// quiet: the human is waiting for the comment to be dealt with.
    #[tokio::test]
    async fn unresolved_comments_clearing_to_zero_say_so() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        fake.threads(None, 3, false);
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        // The count was already there at the baseline: not news.
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );

        fake.threads(None, 0, false);
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 5),
                at(300),
            )
            .await
            .expect("a cleared count is one turn");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 未解决评论已清零"),
            1,
            "{message}"
        );
    }

    /// The first observation of a link is a SILENT baseline — including the
    /// count it already has. Three open threads that were there when the watch
    /// started are not news, and the count nobody has been told about waits one
    /// whole delay: it is stated ONCE, one delay after the baseline, and then
    /// never again while it stays three.
    #[tokio::test]
    async fn a_baseline_that_already_has_unresolved_comments_says_so_at_most_once() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        fake.threads(None, 3, false);
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );
        // Inside the delay nothing is said: the count never changed, and the
        // delay starts at the observation that saw it.
        for minute in [5u64, 25] {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        later(start, minute),
                        at(minute as i64 * 60),
                    )
                    .await,
                None,
                "an unstated baseline count waits its whole delay (minute {minute})"
            );
        }

        // One whole delay after the baseline the count is stated — once, so a
        // number that was already open when the link was added is not lost.
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 30),
                at(1800),
            )
            .await
            .expect("the baseline count is stated one delay later");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 3 条未解决评论"),
            1,
            "{message}"
        );

        // ...and at most once: the same value is on the record now, so neither
        // the next tick nor the rest of the day repeats it.
        for minute in (35..=480u64).step_by(5) {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        later(start, minute),
                        at(minute as i64 * 60),
                    )
                    .await,
                None,
                "a stated value is never repeated (minute {minute})"
            );
        }
    }

    /// An add whose own status read already saw the open threads baselines
    /// them: the add's first poll must not report "0 → 3" for comments that
    /// were there before the link existed.
    #[tokio::test]
    async fn an_add_whose_threads_were_already_open_does_not_report_them_as_new() {
        use crate::link_status::{OPEN, seed_baseline_for_test, status_for_test};

        let added = crate::link_status::target("pr", "https://github.com/acme/widget/pull/79")
            .expect("a GitHub PR target");
        let fake = FakeGh::default();
        seed_pr(&fake, "acme/widget", 79, "abc123");
        fake.threads(None, 3, false);
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("unresolved-79");
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );

        seed_baseline_for_test(
            "unresolved-79",
            "pr",
            &added.url,
            status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(3, false),
        );
        // The add-time observation already knew about the three threads.
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&added), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "an add's own threads are its baseline, not a change"
        );

        // The seeded count is a real one, not a blindfold: a fourth thread is.
        fake.threads(None, 4, false);
        let message = watcher
            .poll(std::slice::from_ref(&added), &*fetch, Instant::now(), at(2))
            .await
            .expect("a thread added after the add is one turn");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#79 有 4 条未解决评论"),
            1,
            "{message}"
        );
    }

    /// `👁` answers with a count no notice has stated yet — the human asked, so
    /// it must not be told to wait — and never twice for the same value, so
    /// pressing it cannot repeat itself.
    #[tokio::test]

    async fn a_check_now_answers_a_value_no_notice_has_stated() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        fake.threads(None, 3, false);
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        // The baseline saw three open threads and said nothing.
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );

        // An unstated count is not repeated by an ordinary poll; a check-now
        // answers with the current count.
        let woken = watcher
            .poll_woken(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 5),
                at(300),
            )
            .await
            .expect("a check-now answers with the current count");
        assert_eq!(
            lines_equal(&woken, "PR acme/widget#27 有 3 条未解决评论"),
            1,
            "{woken}"
        );

        // A second press on the same value is not a second answer.
        assert_eq!(
            watcher
                .poll_woken(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, 6),
                    at(360)
                )
                .await,
            None,
            "pressing check-now twice on one count is not a second notice"
        );

        // The wake's "never the same display value twice" rule outranks the
        // delay: a value already stated is not stated again by a press,
        // however long ago it was stated.
        assert_eq!(
            watcher
                .poll_woken(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, 40),
                    at(2400)
                )
                .await,
            None,
            "a press repeats nothing, not even after a whole delay"
        );

        // ...and the ordinary tick at that same point in time is not a second
        // answer either: the count is on the record, and a delay running out is
        // not a change of value.
        assert_eq!(
            watcher
                .poll(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, 45),
                    at(2700),
                )
                .await,
            None,
            "a stated count is not repeated by the timer's delay"
        );
    }

    /// A thread list that cannot be read is UNKNOWN: never `0`, so it neither
    /// announces a clearing nobody saw nor invents a count.
    #[tokio::test]

    async fn an_unreadable_thread_list_is_unknown_and_never_zero() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        // GitHub answers `200` with the field `null` (a field-level error the
        // rest of the document survives)...
        fake.set(
            "graphql",
            "graphql-v1",
            json!({"data": {"repository": {"pullRequest": {
                "reviewDecision": null,
                "reviewThreads": null,
            }}}}),
        );
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );

        // ...and the list reads EMPTY afterwards. An unknown count becoming
        // zero was never CLEARED by anything anybody measured, so the wording
        // stays neutral: it is a first count, not the opposite of `0 → 3`.
        fake.threads(None, 0, false);
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 5),
                at(300),
            )
            .await
            .expect("a first count of zero is stated neutrally");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 当前无未解决评论"),
            1,
            "{message}"
        );
        assert!(
            !message.contains("已清零"),
            "nobody saw a count to clear: {message}"
        );

        // A failed read is a failure, not a quiet "clean" either.
        *fake.broken.lock().unwrap() = Some("graphql".into());
        assert_eq!(
            watcher
                .poll(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, 10),
                    at(600)
                )
                .await,
            None
        );

        // The next REAL count is announced as such: nothing was lost.
        *fake.broken.lock().unwrap() = None;
        fake.threads(None, 3, false);
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 15),
                at(900),
            )
            .await
            .expect("a count that finally reads is news");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 3 条未解决评论"),
            1,
            "{message}"
        );
    }

    /// #142: a successful observation must still refresh the chip when only
    /// its thread page is unknown (`reviewThreads: null`, no GraphQL errors).
    #[tokio::test]
    async fn a_successful_close_with_an_unknown_thread_page_still_updates_the_chip() {
        use crate::link_status::{CLOSED, OPEN, cached_status};

        let fake = FakeGh::default();
        seed_pr(&fake, "null-thread/widget", 142, "abc123def456");
        let link = link_in("null-thread/widget", true, 142);
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("null-thread-142");
        let tick = Tick {
            now: Instant::now(),
            woken: false,
        };

        // A full real-shape GitHub GraphQL answer for the watcher's query.
        let open = json!({
            "data": {"p0": {"pullRequest": {
                "state": "OPEN",
                "isDraft": false,
                "mergedAt": null,
                "title": "Fix the null thread page",
                "reviewDecision": null,
                "mergeStateStatus": "CLEAN",
                "headRefOid": "abc123def456",
                "additions": 12,
                "deletions": 3,
                "changedFiles": 4,
                "reviewThreads": {
                    "pageInfo": {"hasNextPage": false, "endCursor": null},
                    "nodes": [{"isResolved": false}],
                },
                "commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": {
                    "pageInfo": {"hasNextPage": false},
                    "nodes": [
                        {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS"},
                        {"__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "SUCCESS"},
                        {"__typename": "CheckRun", "name": "lint", "status": "COMPLETED", "conclusion": "FAILURE"},
                        {"__typename": "StatusContext", "context": "ci/pending", "state": "PENDING"},
                    ],
                }}}}]},
                "reviews": {"pageInfo": {"hasNextPage": false}, "nodes": []},
            }}},
        });
        fake.set("graphql", "graphql-open", open.clone());

        let (notice, result) = watcher
            .tick(std::slice::from_ref(&link), &*fetch, tick, at(0))
            .await;
        assert_eq!(notice, None, "the first observation is a silent baseline");
        assert_eq!(
            (
                result.checked,
                result.baselines,
                result.failed,
                result.changed
            ),
            (1, 1, 0, false)
        );
        let opened = cached_status("pr", &link.url).expect("OPEN reaches the chip");
        assert_eq!(opened.state, OPEN);
        assert_eq!(opened.title.as_deref(), Some("Fix the null thread page"));
        assert_eq!(opened.unresolved, Some(1));
        assert_eq!(opened.failing, ["lint"]);
        assert!(opened.state_line.contains("checks 2✓/1✗/1 pending"));

        // The close is a successful observation too: `reviewThreads` is null
        // with NO `errors` array.
        let mut closed = open;
        closed["data"]["p0"]["pullRequest"]["state"] = json!("CLOSED");
        closed["data"]["p0"]["pullRequest"]["reviewThreads"] = json!(null);
        fake.set("graphql", "graphql-closed", closed);

        let (notice, result) = watcher
            .tick(std::slice::from_ref(&link), &*fetch, tick, at(300))
            .await;
        let notice = notice.expect("the close is one automatic notice");
        assert!(notice.starts_with(HEADER) && notice.ends_with(DISCLAIMER));
        assert_eq!(
            lines_equal(&notice, "PR null-thread/widget#142 已关闭"),
            1,
            "{notice}"
        );
        assert_eq!(
            (
                result.checked,
                result.baselines,
                result.failed,
                result.changed
            ),
            (1, 0, 0, true)
        );

        let status = cached_status("pr", &link.url).expect("the close refreshes the chip");
        assert_eq!(status.state, CLOSED);
        assert_eq!(status.title.as_deref(), Some("Fix the null thread page"));
        assert_eq!(
            (
                status.head.as_deref(),
                status.additions,
                status.deletions,
                status.changed_files
            ),
            (Some("abc123def456"), Some(12), Some(3), Some(4))
        );
        assert_eq!(status.unresolved, None);
        assert!(!status.unresolved_capped);
        assert_eq!(status.failing, ["lint"]);
        assert!(status.blocked);
        let watch = status.watch.as_ref().expect("the watcher baseline");
        assert_eq!(
            (watch.terminal, watch.unresolved, watch.unresolved_capped),
            (Some("closed"), None, false)
        );
    }

    /// A first thread page that advertises another one is a FLOOR: the notice
    /// says `N+` rather than an exact count nobody read.
    #[tokio::test]
    async fn a_capped_thread_page_is_announced_as_a_floor() {
        use crate::link_status::THREAD_PAGE;

        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );

        fake.threads(None, THREAD_PAGE as usize, true);
        let reads_before = graphql_reads(&fake).len();
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 5),
                at(300),
            )
            .await
            .expect("a floor is still a count worth one turn");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 100+ 条未解决评论"),
            1,
            "{message}"
        );
        // The floor rides the decision request: one read, never two.
        assert_eq!(
            graphql_reads(&fake).len(),
            reads_before + 1,
            "one poll, one GraphQL read"
        );
    }

    /// A poll whose LATER read fails must not spend a value it never stated:
    /// the count was still unannounced, so the retry has to state it exactly
    /// once — the failed tick leaves no trace in the count's own memory.
    #[tokio::test]
    async fn a_failed_comment_read_does_not_consume_the_count() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        fake.threads(None, 3, false);
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        // The baseline saw three open threads and said nothing.
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );

        // This wake reads the thread page fine and then fails on the comment
        // list, which is AFTER the count was observed: a failed poll emits
        // nothing, commits nothing, and must consume nothing.
        *fake.broken.lock().unwrap() = Some(format!(
            "repos/acme/widget/issues/27/comments?since={}&per_page=100",
            since(at(0))
        ));
        assert_eq!(
            watcher
                .poll_woken(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, 5),
                    at(300)
                )
                .await,
            None,
            "a failed read emits nothing"
        );

        // The retry answers the count the failed poll must not have consumed.
        *fake.broken.lock().unwrap() = None;
        let message = watcher
            .poll_woken(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 6),
                at(360),
            )
            .await
            .expect("the unannounced count is answered once, by the retry");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 3 条未解决评论"),
            1,
            "{message}"
        );

        // ...and only once: a third press has nothing new to say.
        assert_eq!(
            watcher
                .poll_woken(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, 7),
                    at(420)
                )
                .await,
            None
        );
    }

    /// The add-time baseline is the FIRST thread page — the one page the
    /// watcher itself reads — not the total the chip's badge counts. A pull
    /// request whose other open threads sit behind page one must not look like
    /// a change on the add's first poll.
    #[tokio::test]
    async fn an_add_baselines_the_first_thread_page_the_watcher_reads() {
        use crate::link_status::{OPEN, seed_baseline_for_test, status_for_test};

        let added = crate::link_status::target("pr", "https://github.com/acme/widget/pull/81")
            .expect("a GitHub PR target");
        let fake = FakeGh::default();
        seed_pr(&fake, "acme/widget", 81, "abc123");
        // Page one: three threads, one of them open, another page advertised.
        // Page two: the two other open threads the chip's badge counts, which
        // makes the badge `3` while this page is `1+`.
        fake.threads(None, 1, true);
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("unresolved-81");
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );

        seed_baseline_for_test(
            "unresolved-81",
            "pr",
            &added.url,
            status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(1, true),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&added), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "the add-time first page is the page this poll reads"
        );

        // The seeded page is a real count, not a blindfold: a change is news.
        fake.threads(None, 4, false);
        let message = watcher
            .poll(std::slice::from_ref(&added), &*fetch, Instant::now(), at(2))
            .await
            .expect("a changed count after the add is one turn");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#81 有 4 条未解决评论"),
            1,
            "{message}"
        );
    }

    /// `100+` and `100` are different display VALUES: a floor being
    /// established, and a floor being lifted, are each a change, and each is
    /// stated exactly once.
    #[tokio::test]
    async fn a_floor_and_an_exact_hundred_are_different_values() {
        use crate::link_status::THREAD_PAGE;

        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );

        // 0 → 100+ (the page advertised another one): a floor.
        fake.threads(None, THREAD_PAGE as usize, true);
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 5),
                at(300),
            )
            .await
            .expect("a floor is a value worth one turn");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 100+ 条未解决评论"),
            1,
            "{message}"
        );

        // 100+ → 100 (the page says there is none more): the floor lifted is
        // a change of its own, said once.
        fake.threads(None, THREAD_PAGE as usize, false);
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 10),
                at(600),
            )
            .await
            .expect("the floor lifting is one turn");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 100 条未解决评论"),
            1,
            "{message}"
        );

        // The same value again is silent: it is the value now on the record.
        assert_eq!(
            watcher
                .poll(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, 15),
                    at(900)
                )
                .await,
            None
        );
    }

    /// `👁` answers a VALUE, not an observation: a count it has already stated
    /// stays stated even when an unreadable page in between made the last
    /// observation "unknown".
    #[tokio::test]
    async fn a_press_does_not_restate_a_count_it_already_announced() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        // Baseline zero, then a change to three that IS announced.
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );
        fake.threads(None, 3, false);
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 5),
                at(300),
            )
            .await
            .expect("0 → 3 is one turn");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 3 条未解决评论"),
            1,
            "{message}"
        );

        // A successful poll whose thread page is UNREADABLE commits "unknown"
        // and announces nothing...
        fake.set(
            "graphql",
            "graphql-v1",
            json!({"data": {"repository": {"pullRequest": {
                "reviewDecision": null,
                "reviewThreads": null,
            }}}}),
        );
        assert_eq!(
            watcher
                .poll(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, 10),
                    at(600)
                )
                .await,
            None
        );

        // ...so the press reads three again. That value is already on the
        // record: a press adds what this link has not stated, and this is not
        // it. (An unread page does not make a stated count new.)
        fake.threads(None, 3, false);
        let press = watcher
            .poll_woken(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 11),
                at(660),
            )
            .await;
        assert_eq!(
            press, None,
            "3 was already announced; an unreadable read in between does not \
             make it news again"
        );
    }

    /// The same rule on the TIMER: a count that an unreadable page hid for one
    /// poll and that then reads the value already on the record did not change
    /// — nothing was measured to change — so the ordinary tick stays silent
    /// too, and stays silent for the rest of the day. A real change after that
    /// is still news.
    #[tokio::test]
    async fn an_unknown_read_does_not_make_a_stated_count_news_again() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );
        // 0 → 3, stated once.
        fake.threads(None, 3, false);
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 5),
                at(300),
            )
            .await
            .expect("0 → 3 is one turn");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 3 条未解决评论"),
            1,
            "{message}"
        );

        // An unreadable thread page says nothing at all — not a count, not a
        // clearing — and commits "unknown".
        fake.set(
            "graphql",
            "graphql-v1",
            json!({"data": {"repository": {"pullRequest": {
                "reviewDecision": null,
                "reviewThreads": null,
            }}}}),
        );
        assert_eq!(
            watcher
                .poll(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, 10),
                    at(600)
                )
                .await,
            None,
            "an unknown count is never stated"
        );

        // The three that come back are the three already on the record: an
        // unread page made the OBSERVATION jump, not the value.
        fake.threads(None, 3, false);
        for minute in [15u64, 45, 480] {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        later(start, minute),
                        at(minute as i64 * 60),
                    )
                    .await,
                None,
                "an unread page does not make a stated count news again (minute {minute})"
            );
        }
        // ...and the press agrees with the timer.
        assert_eq!(
            watcher
                .poll_woken(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, 485),
                    at(485 * 60),
                )
                .await,
            None,
            "the press has nothing new to add either"
        );

        // A genuine change is still a change, unknown history or not.
        fake.threads(None, 4, false);
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 490),
                at(490 * 60),
            )
            .await
            .expect("3 → 4 is a change after an unread page too");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 4 条未解决评论"),
            1,
            "{message}"
        );
    }

    /// The rule is "not the same DISPLAYED value twice in a row", not "once per
    /// link's life": 3 → 4 → 3 states three again, because the second three is
    /// a change the human has not been told about. What is suppressed is a
    /// value that never moved.
    #[tokio::test]
    async fn a_count_that_returns_to_a_value_it_stated_is_news_again() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );

        for (minute, count) in [(5u64, 3usize), (10, 4), (15, 3)] {
            fake.threads(None, count, false);
            let message = watcher
                .poll(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, minute),
                    at(minute as i64 * 60),
                )
                .await
                .unwrap_or_else(|| panic!("{count} threads at minute {minute} is a change"));
            assert_eq!(
                lines_equal(
                    &message,
                    &format!("PR acme/widget#27 有 {count} 条未解决评论")
                ),
                1,
                "{message}"
            );
        }

        // The same three right after is silent, and stays silent for the rest
        // of the day: the value on the record is the value being read.
        for minute in [20u64, 55, 480] {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        later(start, minute),
                        at(minute as i64 * 60),
                    )
                    .await,
                None,
                "a stated three is not restated (minute {minute})"
            );
        }
    }

    /// The count's quiet rule is the count's own. A new comment is new activity
    /// in its own right: it is reported while the unresolved count sits on the
    /// value it already stated, and it drags no repeated count line with it.
    #[tokio::test]
    async fn a_new_comment_is_reported_while_the_count_is_unchanged() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );
        fake.threads(None, 3, false);
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 5),
                at(300),
            )
            .await
            .expect("0 → 3 is one turn");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 3 条未解决评论"),
            1,
            "{message}"
        );

        // A comment arrives; the thread count does not move.
        fake.set(
            "repos/acme/widget/issues/27/comments",
            "comments-v2",
            comments(&[(
                1,
                "alice",
                "2023-11-14T22:23:21Z",
                "计数没变，但这里有一条新评论",
            )]),
        );
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 10),
                at(600),
            )
            .await
            .expect("a comment is news even when the count sits still");
        assert!(
            message.contains("PR acme/widget#27 收到新评论"),
            "{message}"
        );
        assert!(
            message.contains("alice · \"计数没变，但这里有一条新评论\""),
            "{message}"
        );
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 有 3 条未解决评论"),
            0,
            "the count was not restated: {message}"
        );
    }

    /// ...and the other side of the same rule: a ZERO that was never stated is
    /// an answer a press owes, because "nothing is open" is a value.
    #[tokio::test]
    async fn a_press_answers_a_zero_it_never_stated() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let start = Instant::now();
        // The baseline read zero and said nothing: a silent baseline is not an
        // announcement.
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, start, at(0))
                .await,
            None
        );
        let message = watcher
            .poll_woken(
                std::slice::from_ref(&link),
                &*fetch,
                later(start, 5),
                at(300),
            )
            .await
            .expect("a press states the zero nobody has stated");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 当前无未解决评论"),
            1,
            "{message}"
        );
        assert!(
            !message.contains("已清零"),
            "nothing was ever cleared: {message}"
        );

        // Stated once, it is not repeated by another press.
        assert_eq!(
            watcher
                .poll_woken(
                    std::slice::from_ref(&link),
                    &*fetch,
                    later(start, 6),
                    at(360)
                )
                .await,
            None,
            "the zero is on the record now"
        );
    }

    /// An add whose thread read FAILED baselines no count at all, so its first
    /// readable one is stated — neutrally, because nobody measured a clearing
    /// and "not read" is not "clean".
    #[tokio::test]
    async fn an_add_without_a_thread_count_states_its_first_zero_neutrally() {
        use crate::link_status::{OPEN, seed_baseline_for_test, status_for_test};

        let added = crate::link_status::target("pr", "https://github.com/acme/widget/pull/83")
            .expect("a GitHub PR target");
        let fake = FakeGh::default();
        seed_pr(&fake, "acme/widget", 83, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("unresolved-83");
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );
        // No `.with_unresolved_page(...)`: the add-time thread read failed, so
        // the baseline carries no count (and never a zero it did not read).
        seed_baseline_for_test(
            "unresolved-83",
            "pr",
            &added.url,
            status_for_test(OPEN, None, Vec::new(), None),
        );
        let message = watcher
            .poll(std::slice::from_ref(&added), &*fetch, Instant::now(), at(1))
            .await
            .expect("the first readable count is stated");
        assert_eq!(
            lines_equal(&message, "PR acme/widget#83 当前无未解决评论"),
            1,
            "{message}"
        );
        assert!(
            !message.contains("已清零"),
            "an unread count is not a cleared one: {message}"
        );
    }

    #[test]
    fn manual_checks_respect_the_full_reset_window() {
        let now = Instant::now();
        let reset = now + Duration::from_secs(900);
        let watcher = Watcher {
            paused_until: Some(reset),
            ..Watcher::default()
        };
        assert!(watcher.wake_block(reset - Duration::from_secs(1)).is_some());
        assert!(watcher.wake_block(reset).is_none());
    }

    #[test]
    fn the_message_shape_is_exactly_the_documented_one() {
        assert_eq!(
            render(&[
                "PR #27 检查失败：build, test（2 项）".into(),
                "discord9 · \"这版先别合，测试挂了\"".into(),
            ]),
            "[自动检测 · 非用户消息] PR #27 检查失败：build, test（2 项）\n\
             discord9 · \"这版先别合，测试挂了\"\n\
             ——本消息由 PR 监视自动生成，不是用户发言；请据此判断并采取必要行动。"
        );
    }

    #[test]
    fn rate_limited_answers_parse_status_headers_and_body() {
        let reply = parse_gh_output(
            b"HTTP/2.0 403 Forbidden\r\nEtag: W/\"x\"\r\nX-RateLimit-Reset: 1700000060\r\n\r\n{\"message\":\"rate\"}",
        );
        assert_eq!(reply.status, 403);
        assert_eq!(reply.etag.as_deref(), Some("W/\"x\""));
        assert_eq!(reply.reset_at, Some(1_700_000_060));
        assert_eq!(
            serde_json::from_slice::<Value>(&reply.body).unwrap()["message"],
            "rate"
        );
        assert_eq!(parse_gh_output(b"").status, 0);
        assert_eq!(
            parse_gh_output(b"HTTP/2.0 304 Not Modified\r\n\r\n").status,
            304
        );
    }

    /// A check can fail on the SAME head SHA: always read the rollup, even
    /// when unchanged comment windows return 304.
    #[tokio::test]
    async fn a_check_failing_on_an_unchanged_pr_document_is_still_reported() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );
        // Populate both REST comment validators after the silent baseline.
        assert!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await
                .is_none()
        );

        let before = fake.not_modified();
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "checks-v2",
            checks(&[("build", "FAILURE")]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("a check-only change is still one turn");
        assert!(
            message.contains("PR acme/widget#27 检查失败：build（1 项）"),
            "{message}"
        );
        assert!(
            fake.not_modified() > before,
            "unchanged comments were conditionally revalidated (304)"
        );
    }

    /// One unchanged comment list may answer 304 while the other has news.
    #[tokio::test]
    async fn a_comment_on_an_unchanged_pr_document_is_still_reported() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );
        // Populate both REST comment validators after the silent baseline.
        assert!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await
                .is_none()
        );

        let before = fake.not_modified();
        fake.set(
            "repos/acme/widget/issues/27/comments",
            "comments-v2",
            comments(&[(
                1,
                "alice",
                "2023-11-14T22:13:21Z",
                "主文档没动，但这里有一条新评论",
            )]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("a comment-only change is still one turn");
        assert!(
            message.contains("PR acme/widget#27 收到新评论"),
            "{message}"
        );
        assert!(
            message.contains("alice · \"主文档没动，但这里有一条新评论\""),
            "{message}"
        );
        assert!(
            fake.not_modified() > before,
            "unchanged comments were conditionally revalidated (304)"
        );
    }

    /// A failed comment read must not commit the first list's validators:
    /// the next poll re-reads from the last GOOD state and delivers once.
    #[tokio::test]
    async fn a_failed_comment_read_followed_by_a_304_loses_and_duplicates_nothing() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );
        // Populate both REST comment validators after the silent baseline.
        assert!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await
                .is_none()
        );

        fake.set(
            "repos/acme/widget/issues/27/comments",
            "comments-v2",
            comments(&[(1, "alice", "2023-11-14T22:13:21Z", "失败一次也不能丢")]),
        );
        *fake.broken.lock().unwrap() = Some(format!(
            "repos/acme/widget/pulls/27/comments?since={}&per_page=100",
            since(at(0))
        ));
        let before = fake.not_modified();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "a failed nested read delivers nothing"
        );
        assert!(
            fake.requests()
                .last()
                .unwrap()
                .path
                .contains("pulls/27/comments")
        );

        // The failed poll committed no cursor and no fresh validators, so the
        // comment is still news now — and the unchanged second list revalidates.
        *fake.broken.lock().unwrap() = None;
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
            .await
            .expect("the comment read that failed is still news");
        assert!(
            fake.not_modified() > before,
            "the unchanged list answered 304"
        );
        assert!(
            message.contains("alice · \"失败一次也不能丢\""),
            "{message}"
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
                .await,
            None,
            "the comment is not reported twice"
        );
    }

    /// The AGGREGATE decision drives the transition. A dismissal moves
    /// GitHub back to APPROVED, and only that move is the news — a
    /// changes-requested review that GitHub cleared is not.
    #[tokio::test]
    async fn a_cleared_changes_request_then_an_aggregate_approval_is_a_transition() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        fake.decision(Some("CHANGES_REQUESTED"));
        fake.set(
            "repos/acme/widget/pulls/27/reviews",
            "reviews-v1",
            reviews(&[(
                1,
                "alice",
                "CHANGES_REQUESTED",
                "2023-11-14T22:13:19Z",
                "请先补测试",
            )]),
        );
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // Alice's review is DISMISSED and Bob approves, so GitHub's aggregate
        // decision is APPROVED.
        fake.decision(Some("APPROVED"));
        fake.set(
            "repos/acme/widget/pulls/27/reviews",
            "reviews-v2",
            reviews(&[
                (
                    1,
                    "alice",
                    "CHANGES_REQUESTED",
                    "2023-11-14T22:13:19Z",
                    "请先补测试",
                ),
                (3, "alice", "DISMISSED", "2023-11-14T22:13:20Z", ""),
                (2, "bob", "APPROVED", "2023-11-14T22:13:21Z", ""),
            ]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("a cleared changes-requested + approval is one transition");
        assert!(message.contains("PR acme/widget#27 已批准"), "{message}");
        assert!(!message.contains("要求修改"), "{message}");
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
                .await,
            None,
            "the approval is not repeated"
        );
    }

    /// One approval on a branch that needs two leaves GitHub at
    /// `REVIEW_REQUIRED`. The watcher reports the APPROVAL as news only when
    /// GitHub's aggregate says so — never by summing votes.
    #[tokio::test]
    async fn one_approval_on_a_two_approval_branch_is_not_approved() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        fake.decision(Some("REVIEW_REQUIRED"));
        fake.set(
            "repos/acme/widget/pulls/27/reviews",
            "reviews-v1",
            reviews(&[(1, "alice", "APPROVED", "2023-11-14T22:13:19Z", "")]),
        );
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // Bob approves too — still one short of two approvers, so GitHub keeps
        // the PR at REVIEW_REQUIRED and the watcher must say nothing.
        fake.decision(Some("REVIEW_REQUIRED"));
        fake.set(
            "repos/acme/widget/pulls/27/reviews",
            "reviews-v2",
            reviews(&[
                (1, "alice", "APPROVED", "2023-11-14T22:13:19Z", ""),
                (2, "bob", "APPROVED", "2023-11-14T22:13:21Z", ""),
            ]),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "a single approval is not the PR being approved"
        );

        // The second approval flips the aggregate: exactly one transition.
        fake.decision(Some("APPROVED"));
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
            .await
            .expect("the aggregate approval is one transition");
        assert!(message.contains("PR acme/widget#27 已批准"), "{message}");
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
                .await,
            None,
            "the approval is not repeated"
        );
    }

    /// The add-time baseline is captured once. A manual refresh (a DISPLAY
    /// observation) that lands between the add and the first poll must not
    /// become the baseline, or the change it shows would never be delivered.
    #[tokio::test]
    async fn a_manual_refresh_before_the_first_poll_keeps_the_add_time_baseline() {
        use crate::link_status::{
            OPEN, READY, seed_baseline_for_test, seed_for_test, status_for_test,
        };

        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        // A session of its own: the pending baseline slot is per session, and
        // the tests run in parallel.
        let mut watcher = Watcher::for_session("manual-refresh");
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );
        let link = link(true, 27);

        // The add saw a green PR…
        seed_baseline_for_test(
            "manual-refresh",
            "pr",
            &link.url,
            status_for_test(READY, None, Vec::new(), None),
        );
        // …then a check failed, and the human refreshed the chip before the
        // watcher's first poll: the RED value is a display value only.
        seed_for_test(
            "pr",
            &link.url,
            status_for_test(OPEN, None, vec!["build".into()], None),
        );
        fake.set(
            "repos/acme/widget/pulls/27",
            "pr-v2",
            pr_body("OPEN", false, "abc123"),
        );
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "checks-v2",
            checks(&[("build", "FAILURE"), ("test", "SUCCESS")]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("the green→red change survives the refresh");
        assert!(
            message.contains("PR acme/widget#27 检查失败：build（1 项）"),
            "{message}"
        );
    }

    /// A merge between the add and the first poll is news, not something the
    /// watcher swallows by treating the refreshed MERGED value as its
    /// baseline.
    #[tokio::test]
    async fn a_merge_before_the_first_poll_is_delivered() {
        use crate::link_status::{
            MERGED, READY, seed_baseline_for_test, seed_for_test, status_for_test,
        };

        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("merge-before-poll");
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );
        let link = link(true, 27);

        seed_baseline_for_test(
            "merge-before-poll",
            "pr",
            &link.url,
            status_for_test(READY, None, Vec::new(), None),
        );
        // The chip was refreshed after the merge; that is display-only.
        seed_for_test(
            "pr",
            &link.url,
            status_for_test(MERGED, Some("merged"), Vec::new(), None),
        );
        fake.set(
            "repos/acme/widget/pulls/27",
            "pr-v2",
            pr_body("CLOSED", true, "abc123"),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("a merge before the first poll is one notice");
        assert!(message.contains("PR acme/widget#27 已合并"), "{message}");
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
                .await,
            None,
            "a merged link is never polled again"
        );
    }

    /// A restart must not produce notifications. Watcher state is in memory,
    /// so after a restart every link is "new": its first observation is a
    /// silent baseline, whatever a previous process (or an earlier add) once
    /// recorded. Nothing that changed while the process was down is replayed,
    /// and only a change AFTER that baseline notifies.
    #[tokio::test]
    async fn a_restart_baselines_silently_and_never_replays_the_past() {
        use crate::link_status::{READY, seed_baseline_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        // The PR is already red and the issue is already closed at start-up.
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "checks-v1",
            checks(&[("build", "FAILURE"), ("test", "SUCCESS")]),
        );
        fake.set(
            "repos/acme/widget/issues/9",
            "issue-v1",
            json!({"state": "CLOSED"}),
        );
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("restart");
        let pr = link(true, 27);
        let issue = link(false, 9);
        // What the previous process knew: #27 was green. After a restart that
        // memory is not a baseline — the first observation is, and a pending
        // add is never taken on the first sync.
        seed_baseline_for_test(
            "restart",
            "pr",
            &pr.url,
            status_for_test(READY, None, Vec::new(), None),
        );
        assert_eq!(
            watcher
                .poll(&[pr.clone(), issue.clone()], &*fetch, Instant::now(), at(0))
                .await,
            None,
            "a restart replays nothing: no failure storm, no 已关闭 notice"
        );

        // One genuine change after the baseline is exactly one notice.
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "checks-v2",
            checks(&[("build", "FAILURE"), ("test", "FAILURE")]),
        );
        let message = watcher
            .poll(&[pr.clone(), issue], &*fetch, Instant::now(), at(1))
            .await
            .expect("a change after the baseline is one notice");
        assert!(
            message.contains("PR acme/widget#27 检查失败：test（1 项）"),
            "{message}"
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&pr), &*fetch, Instant::now(), at(2))
                .await,
            None,
            "the same state is never re-announced"
        );
    }

    /// Blocker 2: a poll that read a review and then hit a 429 on the
    /// comments endpoint must not consume the review. Nothing is marked seen
    /// or watermarked until the whole observation succeeded, so after the
    /// reset the same review is news — exactly once.
    #[tokio::test]
    async fn a_rate_limited_comment_read_does_not_consume_the_review_it_read() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let started = Instant::now();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, started, at(0))
                .await,
            None
        );

        // A new review arrived; the comments endpoint is rate limited in the
        // same poll.
        fake.set(
            "repos/acme/widget/pulls/27",
            "pr-v2",
            pr_body("OPEN", false, "abc123"),
        );
        fake.set(
            "repos/acme/widget/pulls/27/reviews",
            "reviews-v2",
            reviews(&[(
                2,
                "bob",
                "COMMENTED",
                "2023-11-14T22:13:21Z",
                "看了下，还没有结论",
            )]),
        );
        *fake.limited.lock().unwrap() = Some((
            "repos/acme/widget/issues/27/comments?since=2023-11-14T22:13:20Z&per_page=100".into(),
            None,
        ));
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, started, at(1))
                .await,
            None,
            "a rate-limited poll delivers nothing"
        );

        // After the reset the review is delivered, and delivered once.
        *fake.limited.lock().unwrap() = None;
        let message = watcher
            .poll(
                std::slice::from_ref(&link),
                &*fetch,
                started + Duration::from_secs(120),
                at(2),
            )
            .await
            .expect("the review read before the 429 is still news");
        assert!(
            message.contains("bob · \"看了下，还没有结论\""),
            "{message}"
        );
        assert!(
            message.contains("PR acme/widget#27 收到新评论"),
            "{message}"
        );
        assert_eq!(
            watcher
                .poll(
                    std::slice::from_ref(&link),
                    &*fetch,
                    started + Duration::from_secs(240),
                    at(3)
                )
                .await,
            None,
            "the review is not reported twice"
        );
    }

    /// A read that cannot be proven complete is not an observation: the burst
    /// is skipped, nothing is committed, and the next poll retries. A
    /// truncated list reported as whole would hide the failing run forever.
    #[tokio::test]
    async fn an_incomplete_check_list_is_skipped_and_retried() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // A pathological commit: more pages of checks than one poll may read,
        // with the failing run past the cap.
        let list = "repos/acme/widget/commits/abc123/check-runs?per_page=100";
        for page in 1..=MAX_PAGES + 1 {
            let path = if page == 1 {
                list.to_owned()
            } else {
                format!("{list}&page={page}")
            };
            let body = if page == MAX_PAGES + 1 {
                checks(&[("build", "FAILURE")])
            } else {
                checks(&[("build", "SUCCESS")])
            };
            fake.set(&path, &format!("checks-{page}"), body);
            if page <= MAX_PAGES {
                fake.link(&path, &format!("{list}&page={}", page + 1));
            }
        }
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "a truncated list is never reported as the whole one"
        );

        // The list fits again: the failure is news now, and only once.
        fake.links.lock().unwrap().clear();
        fake.set(list, "checks-ok", checks(&[("build", "SUCCESS")]));
        fake.set(
            &format!("{list}&page=2"),
            "checks-ok-p2",
            checks(&[("build", "FAILURE")]),
        );
        fake.link(list, &format!("{list}&page=2"));
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
            .await
            .expect("the retry after an incomplete read still reports the failure");
        assert!(
            message.contains("PR acme/widget#27 检查失败：build（1 项）"),
            "{message}"
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
                .await,
            None,
            "the failure is not reported twice"
        );
    }

    /// Serve an ascending paginated review list at `base`, a hundred items
    /// per page, chaining `rel="next"` the way GitHub does.
    fn paginate_reviews(
        fake: &FakeGh,
        base: &str,
        version: &str,
        items: &[(i64, &str, &str, &str, &str)],
    ) {
        let query = "per_page=100";
        let pages = items.len().div_ceil(100).max(1);
        for page in 1..=pages {
            let start = (page - 1) * 100;
            let end = (start + 100).min(items.len());
            let path = if page == 1 {
                format!("{base}?{query}")
            } else {
                format!("{base}?{query}&page={page}")
            };
            fake.set(
                &path,
                &format!("{base}-{version}-p{page}"),
                reviews(&items[start..end]),
            );
            if page < pages {
                fake.link(&path, &format!("{base}?{query}&page={}", page + 1));
            }
        }
    }

    /// The comment endpoints cannot be reversed either: `sort`/`direction`
    /// are ignored, so a burst that spills onto page two is only complete if
    /// the walk follows `rel="next"` to the end.
    #[tokio::test]
    async fn a_comment_on_the_second_page_is_still_reported() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // A hundred and fifty comments land at once: the newest is on page
        // two, exactly where an ascending list puts it.
        let base = "repos/acme/widget/issues/27/comments";
        let query = format!("?since={}&per_page=100", since(at(0)));
        let page = |page: usize| {
            if page == 1 {
                format!("{base}{query}")
            } else {
                format!("{base}{query}&page={page}")
            }
        };
        let first: Vec<(i64, &str, &str, &str)> = (1..=100)
            .map(|id| (id, "bot", "2023-11-14T22:13:21Z", ""))
            .collect();
        let mut second: Vec<(i64, &str, &str, &str)> = (101..=150)
            .map(|id| (id, "bot", "2023-11-14T22:13:22Z", ""))
            .collect();
        second.last_mut().unwrap().1 = "alice";
        second.last_mut().unwrap().3 = "第二页才有的评论";
        fake.set(&page(1), "comments-p1", comments(&first));
        fake.set(&page(2), "comments-p2", comments(&second));
        fake.link(&page(1), &page(2));

        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("a comment on a later page is still news");
        assert!(
            message.contains("alice · \"第二页才有的评论\""),
            "{message}"
        );
        assert!(
            fake.requests()
                .iter()
                .any(|request| request.path == page(2)),
            "the second page was followed"
        );
    }

    #[tokio::test]
    async fn cancelled_checks_are_silent_and_a_later_failure_is_reported() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "cancelled",
            checks(&[("build", "CANCELLED"), ("test", "STALE")]),
        );
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let links = [link(true, 27)];
        assert!(
            watcher
                .poll(&links, &*fetch, Instant::now(), at(0))
                .await
                .is_none()
        );
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "cancelled-again",
            checks(&[("build", "CANCELLED"), ("test", "STALE")]),
        );
        assert!(
            watcher
                .poll(&links, &*fetch, Instant::now(), at(1))
                .await
                .is_none()
        );
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "failure",
            checks(&[("build", "FAILURE"), ("test", "CANCELLED")]),
        );
        let message = watcher
            .poll(&links, &*fetch, Instant::now(), at(2))
            .await
            .unwrap();
        assert_eq!(
            lines_equal(&message, "PR acme/widget#27 检查失败：build（1 项）"),
            1,
            "{message}"
        );
        assert!(!message.contains("test"), "{message}");
    }

    #[tokio::test]
    async fn an_incomplete_stop_warning_is_not_a_real_change() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        fake.set(
            "repos/acme/widget/pulls/27/reviews",
            "bad",
            json!([{"id": "not-a-number", "state": "APPROVED", "submitted_at": "2023-11-14T22:13:21Z"}]),
        );
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let links = [link(true, 27)];
        let tick = Tick {
            now: Instant::now(),
            woken: true,
        };
        for n in 0..2 {
            let (notice, result) = watcher.tick(&links, &*fetch, tick, at(n)).await;
            assert!(notice.is_none());
            assert_eq!((result.checked, result.baselines, result.failed), (0, 0, 1));
        }
        let (notice, result) = watcher.tick(&links, &*fetch, tick, at(2)).await;
        assert!(notice.unwrap().contains("已停止监视该链接"));
        assert_eq!(
            (result.checked, result.failed, result.changed),
            (0, 1, false)
        );
    }

    #[tokio::test]
    async fn an_unlinked_change_is_excluded_from_tick_counts_while_another_link_is_awaited() {
        use crate::link_status::forget;

        let fake = FakeGh::default();
        seed_pr(&fake, "tick-count/widget", 21, "abc123");
        let changed = link_in("tick-count/widget", true, 21);
        // B is an issue: it has no legal first-check unresolved-count notice.
        let fresh = link_in("tick-count-fresh/widget", false, 22);
        fake.set(
            "repos/tick-count-fresh/widget/issues/22",
            "open",
            json!({"state": "OPEN"}),
        );
        fake.set(
            "repos/tick-count-fresh/widget/issues/22/comments",
            "comments",
            json!([]),
        );
        // 33 links span two batches: A is in the first, B in the second.
        let mut links = vec![changed.clone()];
        for number in 100..131 {
            let issue = link_in("tick-count-issue/widget", false, number);
            let path = format!("repos/tick-count-issue/widget/issues/{number}");
            fake.set(&path, "open", json!({"state": "OPEN"}));
            fake.set(&format!("{path}/comments"), "comments", json!([]));
            links.push(issue);
        }
        links.push(fresh);
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("tick-count-wait");
        let tick = Tick {
            now: Instant::now(),
            woken: true,
        };
        let (notice, baseline) = watcher.tick(&links, &*fetch, tick, at(0)).await;
        assert!(notice.is_none());
        assert_eq!((baseline.checked, baseline.baselines), (33, 33));
        fake.set(
            "repos/tick-count/widget/commits/abc123/check-runs",
            "red",
            checks(&[("build", "FAILURE")]),
        );
        // B's comment read is held only AFTER the first batch completed and
        // staged A's failure. This is the watcher awaiting B, not a prewarm.
        let (entered, release) = fake.block_on("repos/tick-count-fresh/widget/issues/22/comments");
        let task_fake = fake.clone();
        let task_links = links.clone();
        let polling = tokio::spawn(async move {
            let fetch = task_fake.fetch();
            let outcome = watcher
                .tick(
                    &task_links,
                    &*fetch,
                    Tick {
                        now: Instant::now(),
                        woken: true,
                    },
                    at(1),
                )
                .await;
            (watcher, outcome)
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("B's comment read is awaited after A's batch");
        forget("tick-count-wait", "pr", &changed.url);
        release.notify_one();
        let (_watcher, (notice, result)) = polling.await.unwrap();
        assert!(
            notice.is_none(),
            "the unlinked change must not be delivered: {notice:?}, {result:?}"
        );
        assert_eq!(
            (
                result.checked,
                result.baselines,
                result.failed,
                result.changed
            ),
            (32, 0, 0, false)
        );
    }

    #[tokio::test]
    async fn a_bigint_review_is_not_reannounced_when_the_list_overflows_to_rest() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let links = [link(true, 27)];
        let base = "repos/acme/widget/pulls/27/reviews";
        assert!(
            watcher
                .poll(&links, &*fetch, Instant::now(), at(0))
                .await
                .is_none()
        );
        let review = (
            6_458_129_551,
            "bob",
            "COMMENTED",
            "2023-11-14T22:13:21Z",
            "只报一次",
        );
        fake.set(base, "single", reviews(&[review]));
        let message = watcher
            .poll(&links, &*fetch, Instant::now(), at(1))
            .await
            .unwrap();
        assert!(message.contains("只报一次"));
        let mut rows: Vec<_> = (1..=100)
            .map(|id| (id, "alice", "COMMENTED", "2023-11-14T22:13:19Z", "历史"))
            .collect();
        rows.push(review);
        paginate_reviews(&fake, base, "overflow", &rows);
        assert!(
            watcher
                .poll(&links, &*fetch, Instant::now(), at(2))
                .await
                .is_none()
        );
        assert!(
            fake.requests()
                .iter()
                .any(|r| r.path.ends_with("reviews?per_page=100&page=2"))
        );
    }

    /// Review 501 on a six-page PR. The reviews endpoint is ascending and has
    /// no `since=` cursor, so the new review is appended to the LAST page and
    /// only a walk to the end can see it — exactly once.
    #[tokio::test]
    async fn review_501_on_a_six_page_pr_is_seen_exactly_once() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let base = "repos/acme/widget/pulls/27/reviews";
        // Five hundred reviews of history, all older than the add.
        let old: Vec<(i64, &str, &str, &str, &str)> = (1..=500)
            .map(|id| (id, "alice", "COMMENTED", "2023-11-14T22:13:19Z", "早期评审"))
            .collect();
        paginate_reviews(&fake, base, "v1", &old);

        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // Review 501 lands at the END: the list is six pages long and the
        // review is on the last one.
        let mut fresh = old.clone();
        fresh.push((
            501,
            "bob",
            "CHANGES_REQUESTED",
            "2023-11-14T22:13:21Z",
            "第六页的评审",
        ));
        paginate_reviews(&fake, base, "v2", &fresh);

        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("the newest review of a six-page PR is still news");
        assert!(message.contains("bob · \"第六页的评审\""), "{message}");
        assert_eq!(
            message.matches("第六页的评审").count(),
            1,
            "review 501 is reported exactly once: {message}"
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
                .await,
            None,
            "the same review is never reported twice"
        );
        assert!(
            fake.requests()
                .iter()
                .any(|request| request.path.contains("page=6")),
            "the walk followed the list to the page review 501 lives on"
        );
    }

    /// A check run that fails on the SECOND page of the same commit is still
    /// delivered: the checks list is followed to the end.
    #[tokio::test]
    async fn a_check_failing_on_the_second_page_of_check_runs_is_delivered() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let list = "repos/acme/widget/commits/abc123/check-runs?per_page=100";
        let names: Vec<String> = (0..100).map(|i| format!("green-{i}")).collect();
        let first: Vec<(&str, &str)> = names
            .iter()
            .map(|name| (name.as_str(), "SUCCESS"))
            .collect();
        fake.set(list, "checks-p1", checks(&first));
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs?per_page=100&page=2",
            "checks-p2",
            checks(&[]),
        );
        fake.link(
            list,
            "repos/acme/widget/commits/abc123/check-runs?per_page=100&page=2",
        );

        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // Only page TWO changes; page one keeps its ETag and answers 304.
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs?per_page=100&page=2",
            "checks-p2b",
            checks(&[("build", "FAILURE")]),
        );
        let before = fake.not_modified();
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("a check on page two of the same commit is still news");
        assert!(
            message.contains("PR acme/widget#27 检查失败：build（1 项）"),
            "{message}"
        );
        assert!(
            fake.not_modified() > before,
            "page one was revalidated, not re-read"
        );
        assert!(
            fake.requests()
                .iter()
                .any(|request| request.path.ends_with("check-runs?per_page=100&page=2")),
            "the second page was followed"
        );
    }

    /// Blocker 5: process-local memory stays bounded. Dedup ids are kept only
    /// within each kind's live `since` boundary, and a terminal URL is
    /// remembered only while it is still linked.
    #[tokio::test]
    async fn churned_dedup_ids_and_terminal_urls_stay_bounded() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // Ten polls, twenty fresh comment ids each: a hundred ids a minute on
        // a busy PR. Only the ids the live `since` boundary can still replay
        // may be remembered.
        for tick in 1..=10i64 {
            fake.set(
                "repos/acme/widget/pulls/27",
                &format!("pr-v{tick}"),
                pr_body("OPEN", false, "abc123"),
            );
            fake.set(
                "repos/acme/widget/issues/27/comments",
                &format!("comments-v{tick}"),
                json!(
                    (0..20)
                        .map(|i| json!({
                            "id": tick * 100 + i,
                            "user": {"login": "alice"},
                            "created_at": format!("2023-11-14T22:1{tick}:19Z"),
                            "body": format!("burst {tick}"),
                        }))
                        .collect::<Vec<_>>()
                ),
            );
            let _ = watcher
                .poll(
                    std::slice::from_ref(&link),
                    &*fetch,
                    Instant::now(),
                    at(tick),
                )
                .await;
            let seen = watcher.links[0].seen.len();
            assert!(
                seen <= 40,
                "dedup ids stay at the live boundary after {tick} polls, saw {seen}"
            );
        }

        // A merged link is remembered only while it is still linked.
        fake.set(
            "repos/acme/widget/pulls/27",
            "pr-merged",
            pr_body("CLOSED", true, "abc123"),
        );
        assert!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(11))
                .await
                .is_some()
        );
        assert_eq!(watcher.done.len(), 1, "the terminal URL is remembered");
        // The human unlinks it: nothing about it may be remembered any more.
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(12)).await,
            None
        );
        assert!(watcher.done.is_empty(), "an unlinked URL is forgotten");
    }

    /// Item 2: the row is published BEFORE the add-time observation lands, so
    /// a poll that runs in between must wait for that observation instead of
    /// taking its own, later read as the baseline. Otherwise a close right
    /// after the add is recorded as the baseline and never reported.
    #[tokio::test]
    async fn a_close_right_after_an_add_whose_baseline_is_in_flight_is_reported() {
        use crate::link_status::{OPEN, prewarm_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "add-probe/widget", 11, "abc123");
        let fetch = fake.fetch();
        // A session of its own: the pending baseline slot is per session.
        let mut watcher = Watcher::for_session("in-flight-add");
        let link = link_in("add-probe/widget", true, 11);
        // The watcher is already running: this is not a restart.
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );

        // The add publishes the row, and its observation is still in flight.
        let prewarm = prewarm_for_test("in-flight-add", "pr", &link.url, || async {
            status_for_test(OPEN, None, Vec::new(), None)
        })
        .expect("a pending add");
        // The PR is CLOSED by the time the watcher's poll reaches it.
        fake.set(
            "repos/add-probe/widget/pulls/11",
            "pr-closed",
            pr_body("CLOSED", false, "abc123"),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("a close after the add is news, not the baseline");
        assert!(
            message.contains("PR add-probe/widget#11 已关闭"),
            "{message}"
        );
        prewarm.await.unwrap();
    }

    /// Item 2's fallback: an add whose observation FAILED (or never arrived)
    /// is baselined by the watcher's own read at the moment it sees the link
    /// — silently, and only from then on.
    #[tokio::test]
    async fn a_failed_add_observation_falls_back_to_the_watchers_own_silent_read() {
        use crate::link_status::{OPEN, prewarm_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "add-fail-probe/widget", 12, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("failed-add");
        let link = link_in("add-fail-probe/widget", true, 12);
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );

        // `gh` did not answer the add: the watcher takes its own read as the
        // baseline at that moment.
        let prewarm = prewarm_for_test("failed-add", "pr", &link.url, || async {
            crate::link_status::LinkStatus::unknown()
        })
        .expect("a pending add");
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "the watcher's own read is the silent baseline"
        );
        prewarm.await.unwrap();

        // Only a change AFTER that baseline is news.
        fake.set(
            "repos/add-fail-probe/widget/commits/abc123/check-runs",
            "checks-v2",
            checks(&[("build", "FAILURE"), ("test", "SUCCESS")]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
            .await
            .expect("a change after the watcher's baseline is one notice");
        assert!(
            message.contains("PR add-fail-probe/widget#12 检查失败：build（1 项）"),
            "{message}"
        );
        let _ = OPEN;
        let _ = status_for_test;
    }

    /// An established manual check that loses its link to an unlink → re-add
    /// WHILE ITS OWN POLL IS AWAITED must discard the old lifetime's result,
    /// keep the other link's notice, and let the next manual check baseline
    /// the re-added link from its new add instead of the old watch.
    #[tokio::test]
    async fn an_unlink_readd_during_a_manual_polls_read_discards_that_result() {
        use crate::link_status::{OPEN, seed_baseline_at_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "race-poll/widget", 7, "abc123");
        seed_pr(&fake, "race-poll-valid/widget", 8, "abc123");
        let racy = link_in("race-poll/widget", true, 7);
        let valid = link_in("race-poll-valid/widget", true, 8);
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("race-during-poll");
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );
        assert_eq!(
            watcher
                .poll(
                    &[racy.clone(), valid.clone()],
                    &*fetch,
                    Instant::now(),
                    at(1)
                )
                .await,
            None,
            "both links have a silent established baseline"
        );

        let first_seen = since(at(5));
        let second_seen = since(at(7));
        fake.set(
            "repos/race-poll/widget/issues/7/comments",
            "comments-old",
            comments(&[(1, "alice", &first_seen, "旧检查期间的评论")]),
        );
        fake.set(
            "repos/race-poll-valid/widget/commits/abc123/check-runs",
            "checks-valid-red",
            checks(&[("test", "FAILURE")]),
        );

        let (entered, release) = fake.block_on("graphql");
        let task_fake = fake.clone();
        let links = vec![racy.clone(), valid.clone()];
        let polling = tokio::spawn(async move {
            let fetch = task_fake.fetch();
            let message = watcher
                .poll_woken(&links, &*fetch, Instant::now(), at(10))
                .await;
            (watcher, message)
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the racy poll is held inside its read");

        // Same session: unlink, then re-add with its own add-time baseline
        // whose boundary (at(8)) is AFTER the old comment (at(5)).
        crate::link_status::forget("race-during-poll", "pr", &racy.url);
        seed_baseline_at_for_test(
            "race-during-poll",
            "pr",
            &racy.url,
            at(8),
            status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(0, false),
        );
        release.notify_one();

        let (mut watcher, message) = polling.await.unwrap();
        let message = message.expect("the valid link's failure is still one notice");
        assert_eq!(
            lines_equal(
                &message,
                "PR race-poll-valid/widget#8 检查失败：test（1 项）"
            ),
            1,
            "{message}"
        );
        assert!(!message.contains("race-poll/widget#7"), "{message}");
        assert!(!message.contains("旧检查期间的评论"), "{message}");

        // A comment that landed before the re-add boundary is history for the
        // NEW lifetime — the old watch's watermark was at(5) and would have
        // announced it. Silence here proves the new baseline was rebuilt.
        fake.set(
            "repos/race-poll/widget/issues/7/comments",
            "comments-new-life",
            comments(&[
                (1, "alice", &first_seen, "旧检查期间的评论"),
                (2, "bob", &second_seen, "新关联建立前到的评论"),
            ]),
        );
        let message = watcher
            .poll_woken(
                &[racy.clone(), valid.clone()],
                &*fetch,
                Instant::now(),
                at(11),
            )
            .await
            .expect("the new link's first wake answers only its unstated count");
        assert_eq!(
            lines_equal(&message, "PR race-poll/widget#7 当前无未解决评论"),
            1,
            "the re-added link's first check is a fresh baseline, not the old watch: {message}"
        );
        assert!(!message.contains("收到新评论"), "{message}");
        assert!(!message.contains("新关联建立前到的评论"), "{message}");
        assert!(!message.contains("race-poll-valid/widget#8"), "{message}");
        assert_eq!(
            crate::link_status::bookkeeping_for_test("race-during-poll"),
            (0, 0),
            "the new lifetime consumes its add baseline and unlink token"
        );

        // ...and that baseline is a real one: a later failure is still news.
        fake.set(
            "repos/race-poll/widget/commits/abc123/check-runs",
            "checks-after-baseline",
            checks(&[("build", "FAILURE")]),
        );
        let message = watcher
            .poll_woken(
                &[racy.clone(), valid.clone()],
                &*fetch,
                Instant::now(),
                at(12),
            )
            .await
            .expect("a failure after the new baseline is one notice");
        assert!(
            message.contains("PR race-poll/widget#7 检查失败：build（1 项）"),
            "{message}"
        );
    }

    /// The other timing: a link that WAS polled before another link's read
    /// then stays awaited is unlinked → re-added during that wait. Its
    /// already-collected line must be dropped by key, the awaited valid
    /// link's notice kept, and the new lifetime baselines afresh.
    #[tokio::test]
    async fn an_unlink_readd_while_another_link_is_awaited_drops_the_collected_line() {
        use crate::link_status::{OPEN, seed_baseline_at_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "race-wait/widget", 11, "abc123");
        seed_pr(&fake, "race-wait-valid/widget", 12, "abc123");
        let racy = link_in("race-wait/widget", true, 11);
        let valid = link_in("race-wait-valid/widget", true, 12);
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("race-other-wait");
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );
        assert_eq!(
            watcher
                .poll(
                    &[racy.clone(), valid.clone()],
                    &*fetch,
                    Instant::now(),
                    at(1)
                )
                .await,
            None,
            "both links have a silent established baseline"
        );

        let first_seen = since(at(5));
        let second_seen = since(at(7));
        fake.set(
            "repos/race-wait/widget/issues/11/comments",
            "comments-old",
            comments(&[(1, "alice", &first_seen, "另一链接等待期间作废的评论")]),
        );
        fake.set(
            "repos/race-wait-valid/widget/commits/abc123/check-runs",
            "checks-valid-red",
            checks(&[("test", "FAILURE")]),
        );

        // Hold the SECOND link's read: the first link's comment line has
        // already been collected into this tick's lines when the wait starts.
        let (entered, release) = fake.block_on("repos/race-wait-valid/widget/issues/12/comments");
        let task_fake = fake.clone();
        let links = vec![racy.clone(), valid.clone()];
        let polling = tokio::spawn(async move {
            let fetch = task_fake.fetch();
            let message = watcher
                .poll_woken(&links, &*fetch, Instant::now(), at(10))
                .await;
            (watcher, message)
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the valid link's read is held after the racy one was collected");

        crate::link_status::forget("race-other-wait", "pr", &racy.url);
        seed_baseline_at_for_test(
            "race-other-wait",
            "pr",
            &racy.url,
            at(8),
            status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(0, false),
        );
        release.notify_one();

        let (mut watcher, message) = polling.await.unwrap();
        let message = message.expect("the awaited valid link's failure still fires");
        assert_eq!(
            lines_equal(
                &message,
                "PR race-wait-valid/widget#12 检查失败：test（1 项）"
            ),
            1,
            "{message}"
        );
        assert!(!message.contains("race-wait/widget#11"), "{message}");
        assert!(!message.contains("另一链接等待期间作废的评论"), "{message}");

        // The re-added link's next manual check is a new silent baseline:
        // a comment from before the new add boundary is history, not news.
        fake.set(
            "repos/race-wait/widget/issues/11/comments",
            "comments-new-life",
            comments(&[
                (1, "alice", &first_seen, "另一链接等待期间作废的评论"),
                (2, "bob", &second_seen, "重绑前到的评论"),
            ]),
        );
        let message = watcher
            .poll_woken(
                &[racy.clone(), valid.clone()],
                &*fetch,
                Instant::now(),
                at(11),
            )
            .await
            .expect("the new link's first wake answers only its unstated count");
        assert_eq!(
            lines_equal(&message, "PR race-wait/widget#11 当前无未解决评论"),
            1,
            "the re-added link baselines from its new add, not the old watch: {message}"
        );
        assert!(!message.contains("收到新评论"), "{message}");
        assert!(!message.contains("重绑前到的评论"), "{message}");
        assert!(!message.contains("race-wait-valid/widget#12"), "{message}");
        assert_eq!(
            crate::link_status::bookkeeping_for_test("race-other-wait"),
            (0, 0)
        );
    }

    /// P2: an incomplete read that reaches the stop threshold must not write
    /// its reason into the process-global stop table before the tick's
    /// lifetime filter. Here A reaches the threshold and is then unlinked →
    /// re-added while B's read is still awaited: A's notice AND its stop
    /// reason are dropped, while B's valid notice still fires.
    #[tokio::test]
    async fn an_incomplete_stop_collected_before_another_links_wait_is_dropped_on_unlink_readd() {
        use crate::link_status::{OPEN, seed_baseline_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "race-stop/widget", 13, "abc123");
        seed_pr(&fake, "race-stop-valid/widget", 14, "abc123");
        let racy = link_in("race-stop/widget", true, 13);
        let valid = link_in("race-stop-valid/widget", true, 14);
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("race-stop-wait");
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );
        assert_eq!(
            watcher
                .poll(
                    &[racy.clone(), valid.clone()],
                    &*fetch,
                    Instant::now(),
                    at(1)
                )
                .await,
            None
        );

        // Two incomplete reads put A one below the stop threshold.
        let list = "repos/race-stop/widget/pulls/13/reviews?per_page=100";
        fake.set(list, "reviews-v2", reviews(&[]));
        never_ends(&fake, list);
        for tick in 2..=3 {
            assert_eq!(
                watcher
                    .poll(
                        &[racy.clone(), valid.clone()],
                        &*fetch,
                        Instant::now(),
                        at(tick),
                    )
                    .await,
                None,
                "below the threshold the incomplete read is silent"
            );
        }
        assert!(crate::ref_watch::unreadable(&racy.url).is_none());

        // B turns red; A's third incomplete read reaches the stop threshold.
        fake.set(
            "repos/race-stop-valid/widget/commits/abc123/check-runs",
            "checks-valid-red",
            checks(&[("test", "FAILURE")]),
        );
        let (entered, release) = fake.block_on("repos/race-stop-valid/widget/issues/14/comments");
        let task_fake = fake.clone();
        let links = vec![racy.clone(), valid.clone()];
        let polling = tokio::spawn(async move {
            let fetch = task_fake.fetch();
            let message = watcher
                .poll_woken(&links, &*fetch, Instant::now(), at(4))
                .await;
            (watcher, message)
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("B's read is held after A reached the stop threshold");

        crate::link_status::forget("race-stop-wait", "pr", &racy.url);
        seed_baseline_for_test(
            "race-stop-wait",
            "pr",
            &racy.url,
            status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(0, false),
        );
        release.notify_one();

        let (mut watcher, message) = polling.await.unwrap();
        let message = message.expect("the valid link's failure still fires");
        assert_eq!(
            lines_equal(
                &message,
                "PR race-stop-valid/widget#14 检查失败：test（1 项）"
            ),
            1,
            "{message}"
        );
        assert!(!message.contains("race-stop/widget#13"), "{message}");
        assert!(!message.contains("已停止监视该链接"), "{message}");
        assert_eq!(
            crate::ref_watch::unreadable(&racy.url),
            None,
            "the invalidated stop reason must not be committed"
        );
        let stale = watcher
            .links
            .iter()
            .find(|watch| watch.link.key() == racy.url)
            .expect("the stale watch is still here until the next sync rebuilds it");
        assert!(!stale.stopped, "the stale watch was not marked stopped");

        // The next manual check rebuilds A from its new add; the filtered
        // stop reason still never appears.
        let message = watcher
            .poll_woken(
                &[racy.clone(), valid.clone()],
                &*fetch,
                Instant::now(),
                at(5),
            )
            .await;
        assert!(
            message
                .as_deref()
                .is_none_or(|text| !text.contains("已停止监视该链接")),
            "{message:?}"
        );
        assert_eq!(crate::ref_watch::unreadable(&racy.url), None);
    }

    /// P2: dropping this tick's invalidated stop must not clear a stop reason
    /// another session legitimately owns for the same link — not when the
    /// pending stop is filtered, and not when the next sync rebuilds the
    /// watch whose old lifetime never committed a stop.
    #[tokio::test]
    async fn an_invalidated_stop_does_not_clear_another_sessions_reason() {
        use crate::link_status::{OPEN, seed_baseline_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "race-keep/widget", 15, "abc123");
        seed_pr(&fake, "race-keep-valid/widget", 16, "abc123");
        let racy = link_in("race-keep/widget", true, 15);
        let valid = link_in("race-keep-valid/widget", true, 16);
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("race-keep-stop");
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );
        assert_eq!(
            watcher
                .poll(
                    &[racy.clone(), valid.clone()],
                    &*fetch,
                    Instant::now(),
                    at(1)
                )
                .await,
            None
        );

        // Another session legitimately stopped this link for the cap.
        crate::ref_watch::stop_for_test("pr", &racy.url, true);
        let legit = "无法完整读取：列表超过可读取上限（已停止监视）";
        assert_eq!(crate::ref_watch::unreadable(&racy.url), Some(legit));

        // This session's own A reads malformed records to its threshold.
        fake.set(
            "repos/race-keep/widget/pulls/15/reviews",
            "reviews-bad",
            json!([{
                "id": "not-a-number",
                "user": {"login": "alice"},
                "state": "APPROVED",
                "submitted_at": "2023-11-14T22:13:21Z",
                "body": "",
            }]),
        );
        for tick in 2..=3 {
            assert_eq!(
                watcher
                    .poll(
                        &[racy.clone(), valid.clone()],
                        &*fetch,
                        Instant::now(),
                        at(tick),
                    )
                    .await,
                None
            );
        }
        assert_eq!(
            crate::ref_watch::unreadable(&racy.url),
            Some(legit),
            "the other session's reason is still the one shown"
        );

        fake.set(
            "repos/race-keep-valid/widget/commits/abc123/check-runs",
            "checks-valid-red",
            checks(&[("test", "FAILURE")]),
        );
        let (entered, release) = fake.block_on("repos/race-keep-valid/widget/issues/16/comments");
        let task_fake = fake.clone();
        let links = vec![racy.clone(), valid.clone()];
        let polling = tokio::spawn(async move {
            let fetch = task_fake.fetch();
            let message = watcher
                .poll_woken(&links, &*fetch, Instant::now(), at(4))
                .await;
            (watcher, message)
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("B's read is held after A reached the stop threshold");

        crate::link_status::forget("race-keep-stop", "pr", &racy.url);
        seed_baseline_for_test(
            "race-keep-stop",
            "pr",
            &racy.url,
            status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(0, false),
        );
        release.notify_one();

        let (mut watcher, message) = polling.await.unwrap();
        let message = message.expect("the valid link's failure still fires");
        assert_eq!(
            lines_equal(
                &message,
                "PR race-keep-valid/widget#16 检查失败：test（1 项）"
            ),
            1,
            "{message}"
        );
        assert!(!message.contains("race-keep/widget#15"), "{message}");
        assert_eq!(
            crate::ref_watch::unreadable(&racy.url),
            Some(legit),
            "the filtered malformed stop must neither overwrite nor clear the other session's reason"
        );

        // The next check rebuilds A; its old watch never committed a stop, so
        // the other session's reason survives the rebuild too.
        let _ = watcher
            .poll_woken(
                &[racy.clone(), valid.clone()],
                &*fetch,
                Instant::now(),
                at(5),
            )
            .await;
        assert_eq!(crate::ref_watch::unreadable(&racy.url), Some(legit));
    }

    /// Item 3: a removal invalidates the watch it owns, so unlink → close →
    /// re-add never reports a close that happened while the link was absent.
    #[tokio::test]
    async fn an_unlinked_then_closed_then_readded_link_never_reports_the_close() {
        use crate::link_status::{CLOSED, OPEN, seed_baseline_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "unlink-probe/widget", 7, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("unlink-close-readd");
        let link = link_in("unlink-probe/widget", true, 7);
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );

        // Live and OPEN, seeded from its add-time observation.
        seed_baseline_for_test(
            "unlink-close-readd",
            "pr",
            &link.url,
            status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(0, false),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None
        );

        // Unlinked, then CLOSED while absent, and only then re-added.
        crate::link_status::forget("unlink-close-readd", "pr", &link.url);
        fake.set(
            "repos/unlink-probe/widget/pulls/7",
            "pr-closed",
            pr_body("CLOSED", false, "abc123"),
        );
        seed_baseline_for_test(
            "unlink-close-readd",
            "pr",
            &link.url,
            status_for_test(CLOSED, Some("closed"), Vec::new(), None),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
                .await,
            None,
            "a close that happened while the link was unlinked is not news"
        );
    }

    /// Item 3: a terminal URL that is unlinked and re-added is watched again —
    /// the terminal marker belongs to the lifetime that ended.
    #[tokio::test]
    async fn an_unlinked_terminal_link_that_is_readded_is_watched_again() {
        use crate::link_status::{MERGED, OPEN, seed_baseline_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "readd-probe/widget", 9, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("terminal-readd");
        let link = link_in("readd-probe/widget", true, 9);
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );

        // Added already MERGED: a terminal add is dropped, never polled.
        fake.set(
            "repos/readd-probe/widget/pulls/9",
            "pr-merged",
            pr_body("CLOSED", true, "abc123"),
        );
        seed_baseline_for_test(
            "terminal-readd",
            "pr",
            &link.url,
            status_for_test(MERGED, Some("merged"), Vec::new(), None),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None
        );
        assert_eq!(watcher.done.len(), 1, "the terminal object is remembered");

        // The human unlinks it and re-adds it after a reopen. This is a NEW
        // link: it must be watched again.
        crate::link_status::forget("terminal-readd", "pr", &link.url);
        fake.set(
            "repos/readd-probe/widget/pulls/9",
            "pr-open",
            pr_body("OPEN", false, "abc123"),
        );
        seed_baseline_for_test(
            "terminal-readd",
            "pr",
            &link.url,
            status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(0, false),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
                .await,
            None,
            "the re-add is a silent baseline"
        );
        fake.set(
            "repos/readd-probe/widget/commits/abc123/check-runs",
            "checks-v2",
            checks(&[("build", "FAILURE"), ("test", "SUCCESS")]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
            .await
            .expect("a re-added link is watched again");
        assert!(
            message.contains("PR readd-probe/widget#9 检查失败：build（1 项）"),
            "{message}"
        );
    }

    /// Item 12: an unlink is one session's row. Two sessions watch ONE pull
    /// request and one of them unlinks it; the other's watch must keep
    /// comparing against its own baseline. A process-wide lifetime would
    /// rebuild it silently on the next sync and swallow a failure nobody in
    /// that session unlinked.
    #[tokio::test]
    async fn an_unlink_in_one_session_does_not_rebaseline_the_other() {
        use crate::link_status::{READY, seed_baseline_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "scope-probe/widget", 11, "abc123");
        let fetch = fake.fetch();
        let link = link_in("scope-probe/widget", true, 11);
        let mut unlinked = Watcher::for_session("scope-a");
        let mut kept = Watcher::for_session("scope-b");
        for watcher in [&mut unlinked, &mut kept] {
            assert_eq!(
                watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
                None,
                "a restart with no links is silent"
            );
        }
        // Both sessions added it while live, each with its own (green)
        // add-time observation.
        for session in ["scope-a", "scope-b"] {
            seed_baseline_for_test(
                session,
                "pr",
                &link.url,
                status_for_test(READY, None, Vec::new(), None).with_unresolved_page(0, false),
            );
        }
        for watcher in [&mut unlinked, &mut kept] {
            assert_eq!(
                watcher
                    .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                    .await,
                None,
                "the add itself is never news"
            );
        }

        // Session A unlinks the PR, so its next poll sees no links at all.
        crate::link_status::forget("scope-a", "pr", &link.url);
        assert_eq!(
            unlinked.poll(&[], &*fetch, Instant::now(), at(2)).await,
            None
        );

        // B never unlinked it: its baseline still describes a live link, so
        // the failure is reported to B.
        fake.set(
            "repos/scope-probe/widget/commits/abc123/check-runs",
            "checks-v2",
            checks(&[("build", "FAILURE")]),
        );
        let message = kept
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
            .await
            .expect("B's link was never unlinked, so its baseline is still its own");
        assert!(
            message.contains("PR scope-probe/widget#11 检查失败：build（1 项）"),
            "{message}"
        );
    }

    /// Item 4: an approving review with an EMPTY body changes nothing the REST
    /// pull document carries, so the notice can only come from GitHub's own
    /// aggregate decision — read through GraphQL, the interface that exposes
    /// it. Counting individual reviews is not an option.
    #[tokio::test]
    async fn an_approving_review_with_no_body_is_one_notice() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // Alice approves with no text. `pulls/27` keeps its ETag, the review
        // list gains an entry with an empty body — and only the aggregate
        // decision actually moves.
        fake.set(
            "repos/acme/widget/pulls/27/reviews",
            "reviews-v2",
            reviews(&[(1, "alice", "APPROVED", "2023-11-14T22:13:21Z", "")]),
        );
        fake.decision(Some("APPROVED"));
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("a bodyless approval is one notice");
        assert!(message.contains("PR acme/widget#27 已批准"), "{message}");
        assert!(
            !message.contains("收到新评论"),
            "an empty review has no excerpt: {message}"
        );
        assert!(
            fake.requests()
                .iter()
                .any(|request| request.query.is_some()),
            "the decision was read through GraphQL, not from the REST document"
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
                .await,
            None,
            "the approval is not repeated"
        );
    }

    /// Item 4's fixture honesty: GitHub's REST pull document carries NO
    /// `reviewDecision`. A stray field there is not the decision, and a test
    /// that only passes because a fixture invents one is worth less than no
    /// test at all.
    #[tokio::test]
    async fn a_review_decision_on_the_rest_document_is_not_the_decision() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        let mut invented = pr_body("OPEN", false, "abc123");
        invented["reviewDecision"] = json!("APPROVED");
        fake.set("repos/acme/widget/pulls/27", "pr-v2", invented);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "a field REST does not publish cannot become a notice"
        );
    }

    /// Item 5: an item with an unusable timestamp must fail the staged read.
    /// Dropping it and committing the later cursor buries it behind the
    /// watermark forever.
    #[tokio::test]
    async fn an_unparseable_timestamp_fails_the_read_instead_of_losing_the_later_one() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        fake.set(
            "repos/acme/widget/issues/27/comments",
            "comments-v2",
            comments(&[
                (1, "alice", "not-a-timestamp", "坏掉的那条"),
                (2, "bob", "2023-11-14T22:13:26Z", "后到的那条"),
            ]),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "a page the watcher cannot read is not an observation"
        );

        // The same two comments, both well formed: nothing was lost behind a
        // cursor the failed poll never committed.
        fake.set(
            "repos/acme/widget/issues/27/comments",
            "comments-v3",
            comments(&[
                (1, "alice", "2023-11-14T22:13:25Z", "坏掉的那条"),
                (2, "bob", "2023-11-14T22:13:26Z", "后到的那条"),
            ]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
            .await
            .expect("the retry delivers both comments");
        assert!(message.contains("坏掉的那条"), "{message}");
        assert!(message.contains("后到的那条"), "{message}");
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
                .await,
            None,
            "neither comment is reported twice"
        );
    }

    /// Item 5: an id the watcher cannot read used to become `0`, which
    /// bypasses dedupe and is announced on every poll.
    #[tokio::test]
    async fn a_comment_without_an_id_is_not_announced_again_and_again() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        fake.set(
            "repos/acme/widget/issues/27/comments",
            "comments-v2",
            json!([{"user": {"login": "alice"}, "created_at": "2023-11-14T22:13:25Z", "body": "没有 id"}]),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "an item with no id cannot be deduped, so it is not activity"
        );

        fake.set(
            "repos/acme/widget/issues/27/comments",
            "comments-v3",
            comments(&[(1, "alice", "2023-11-14T22:13:25Z", "没有 id 的评论")]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
            .await
            .expect("the readable version of the comment is one notice");
        assert_eq!(message.matches("没有 id 的评论").count(), 1, "{message}");
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
                .await,
            None,
            "the comment is reported once, not on every poll"
        );
    }

    /// Item 5: a check record whose payload cannot be read is not "not
    /// failing". Reading it as such drops a failure and then re-announces it
    /// when the payload comes back.
    #[tokio::test]
    async fn a_check_payload_that_cannot_be_read_is_not_a_cleared_failure() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "checks-red",
            checks(&[("build", "FAILURE"), ("test", "SUCCESS")]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("the failing check is one notice");
        assert!(
            message.contains("PR acme/widget#27 检查失败：build（1 项）"),
            "{message}"
        );

        // The same check rendered as an object: unreadable, not "gone".
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "checks-broken",
            json!({"check_runs": [
                {"name": "build", "status": "COMPLETED", "conclusion": {}},
                {"name": "test", "status": "COMPLETED", "conclusion": "SUCCESS"}
            ]}),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
                .await,
            None,
            "an unreadable check record is not a cleared failure"
        );

        // The payload is back and unchanged: the failure is NOT re-announced.
        fake.set(
            "repos/acme/widget/commits/abc123/check-runs",
            "checks-red-again",
            checks(&[("build", "FAILURE"), ("test", "SUCCESS")]),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
                .await,
            None,
            "a still-failing check is never re-announced"
        );
    }

    /// Item 6: the baseline is taken at a fractional local instant, but GitHub
    /// stamps whole seconds. Membership must be decided by ID against a
    /// whole-second boundary: a comment from BEFORE the add in that second is
    /// history, and a NEW one in that same second is news.
    #[tokio::test]
    async fn a_comment_in_the_add_second_fires_once_it_is_new() {
        use crate::link_status::{OPEN, seed_baseline_at_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "same-second/widget", 3, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("same-second");
        let link = link_in("same-second/widget", true, 3);
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );

        // The add happened at 22:13:20.800 — inside the second GitHub reports
        // as `2023-11-14T22:13:20Z`.
        seed_baseline_at_for_test(
            "same-second",
            "pr",
            &link.url,
            at_sub(0, 800_000_000),
            status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(0, false),
        );
        // A comment that was already there when the link was added.
        fake.set(
            "repos/same-second/widget/issues/3/comments",
            "comments-boundary",
            comments(&[(1, "alice", "2023-11-14T22:13:20Z", "加之前就有的评论")]),
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "a comment from before the add is history"
        );

        // A NEW comment, in the SAME second (GitHub still says 22:13:20Z).
        fake.set(
            "repos/same-second/widget/issues/3/comments",
            "comments-same-second",
            comments(&[
                (1, "alice", "2023-11-14T22:13:20Z", "加之前就有的评论"),
                (2, "bob", "2023-11-14T22:13:20Z", "加之后马上来的评论"),
            ]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
            .await
            .expect("a same-second comment after the add is news");
        assert!(
            message.contains("bob · \"加之后马上来的评论\""),
            "{message}"
        );
        assert!(
            !message.contains("加之前就有的评论"),
            "the pre-add comment never fires: {message}"
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
                .await,
            None,
            "the same-second comment is reported once"
        );
    }

    /// Item B (first-observation ordering): an add reserves its baseline slot
    /// BEFORE its row exists, so a watcher that scans while the add is still
    /// in flight finds the reservation. It waits for that observation — and
    /// only during this link's own turn — so a close that lands before the
    /// watcher's own read is reported exactly once, and the add itself is not.
    #[tokio::test]
    async fn a_close_during_an_add_is_reported_once_and_the_add_itself_never_is() {
        use crate::link_status::{OPEN, prewarm_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "close-probe/widget", 41, "abc123");
        let fetch = fake.fetch();
        // A session of its own: the pending baseline slot is per session.
        let mut watcher = Watcher::for_session("close-probe");
        let link = link_in("close-probe/widget", true, 41);
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None,
            "the watcher is already running: an add is not a restart"
        );

        // The add's observation is still in flight and it observed the PR
        // OPEN — exactly what the row looked like when it was inserted.
        let prewarm = prewarm_for_test("close-probe", "pr", &link.url, || async {
            status_for_test(OPEN, None, Vec::new(), None)
        })
        .expect("a pending add");
        // The PR is CLOSED before the watcher takes its own read.
        fake.set(
            "repos/close-probe/widget/pulls/41",
            "pr-closed",
            pr_body("CLOSED", false, "abc123"),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("the add is the baseline; the close after it is news");
        assert!(
            message.contains("PR close-probe/widget#41 已关闭"),
            "{message}"
        );
        assert_eq!(
            message.matches("已关闭").count(),
            1,
            "exactly one line for the one close: {message}"
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
                .await,
            None,
            "the close is reported once, never again"
        );
        prewarm.await.unwrap();
    }

    /// Item C: a `403`/`429` on the GraphQL decision read IS GitHub's rate
    /// limit. It honours `X-RateLimit-Reset` instead of becoming a failure the
    /// watcher retries on the normal cadence.
    #[tokio::test]
    async fn a_graphql_rate_limit_honours_its_reset() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        let started = Instant::now();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, started, at(0))
                .await,
            None
        );

        // The decision read is rate limited, and the reset is an hour out.
        *fake.limited.lock().unwrap() = Some(("graphql".into(), Some(1_700_003_600)));
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, started, at(1))
                .await,
            None
        );
        assert_eq!(
            fake.requests().last().map(|request| request.path.as_str()),
            Some("graphql"),
            "the GraphQL read is the one that was rejected"
        );
        assert!(
            watcher
                .wake_block(started + Duration::from_secs(60))
                .is_some()
        );

        // Inside that window nothing is attempted at all.
        *fake.limited.lock().unwrap() = None;
        let before = fake.requests().len();
        assert_eq!(
            watcher
                .poll(
                    std::slice::from_ref(&link),
                    &*fetch,
                    started + Duration::from_secs(60),
                    at(60),
                )
                .await,
            None
        );
        assert_eq!(
            fake.requests().len(),
            before,
            "a rate-limited GraphQL read pauses the watcher instead of retrying"
        );
    }

    /// Item D: a `reviewDecision` this code cannot read is a FAILED read, not
    /// "no decision". Committing `None` for it would turn the very next valid
    /// `APPROVED` into a second approval of a PR that was approved all along.
    #[tokio::test]
    async fn an_unreadable_decision_is_not_a_second_approval() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        // A token GitHub does not publish in that enum.
        fake.decision(Some("BOGUS"));
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // The same PR, already approved: the first READABLE observation is the
        // baseline, so nothing is announced.
        fake.decision(Some("APPROVED"));
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "an unreadable decision left no baseline for a real one to beat"
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
                .await,
            None,
            "the steady state stays silent: no second approval"
        );

        // `REVIEW_REQUIRED` is GitHub's own "no decision", and the transition
        // after it is still news.
        fake.decision(Some("REVIEW_REQUIRED"));
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
                .await,
            None
        );
        fake.decision(Some("CHANGES_REQUESTED"));
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(4))
            .await
            .expect("a real decision after the baseline is news");
        assert!(message.contains("PR acme/widget#27 要求修改"), "{message}");
    }

    /// Item E: a fresh add's observation must not hold the poll hostage. The
    /// links that are already watched are polled FIRST; only the add whose
    /// baseline is pending waits, and only for what is left of its own
    /// deadline.
    #[tokio::test]
    async fn a_stalled_add_does_not_delay_an_already_watched_link() {
        use crate::link_status::{OPEN, prewarm_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "poll-first/widget", 51, "abc123");
        seed_pr(&fake, "poll-first-fresh/widget", 52, "abc123");
        let watched = link_in("poll-first/widget", true, 51);
        let fresh = link_in("poll-first-fresh/widget", true, 52);
        let mut watcher = Watcher::for_session("poll-first");
        assert_eq!(
            watcher
                .poll(
                    std::slice::from_ref(&watched),
                    &*fake.fetch(),
                    Instant::now(),
                    at(0)
                )
                .await,
            None,
            "the watched link is baselined first"
        );

        // A failure lands on the link that is ALREADY watched.
        fake.set(
            "repos/poll-first/widget/commits/abc123/check-runs",
            "checks-v2",
            checks(&[("build", "FAILURE")]),
        );
        // The fresh add's observation is still in flight.
        let gate = Arc::new(tokio::sync::Notify::new());
        let open = gate.clone();
        let prewarm = prewarm_for_test("poll-first", "pr", &fresh.url, move || async move {
            open.notified().await;
            status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(0, false)
        })
        .expect("a pending add");

        // The baseline poll above already asked for this link's checks: only
        // a request logged AFTER this point proves the new poll ran.
        fake.requests.lock().unwrap().clear();
        let task_fake = fake.clone();
        let polling = tokio::spawn(async move {
            let fetch = task_fake.fetch();
            let links = vec![watched, fresh];
            watcher.poll(&links, &*fetch, Instant::now(), at(1)).await
        });

        // The already-watched link is read WHILE the add still hangs: this is
        // the head-of-line blocking the pending baseline used to cause.
        let read = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if fake.requests().iter().any(|request| {
                    request.query.as_deref().is_some_and(|q| {
                        q.contains("owner: \"poll-first\"") && q.contains("pullRequest(number: 51)")
                    })
                }) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        assert!(
            read.expect("the watched link is polled without waiting for the add"),
            "the watched link's reads happen before the add's baseline arrives"
        );

        gate.notify_one();
        let message = polling
            .await
            .unwrap()
            .expect("the failure on the watched link is one notice");
        assert!(
            message.contains("PR poll-first/widget#51 检查失败：build（1 项）"),
            "{message}"
        );
        assert!(
            !message.contains("#52"),
            "the fresh add is a silent baseline: {message}"
        );
        prewarm.await.unwrap();
    }

    /// Item F: a removal token is a LIFETIME, not a tombstone. A run of
    /// add/remove cycles must not grow the process-local bookkeeping.
    #[tokio::test]
    async fn add_and_remove_cycles_leave_no_bookkeeping_behind() {
        use crate::link_status::{MERGED, OPEN, seed_baseline_for_test, status_for_test};

        let fake = FakeGh::default();
        seed_pr(&fake, "cycle-probe/widget", 61, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("cycle-probe");
        let link = link_in("cycle-probe/widget", true, 61);
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );
        for tick in 1..=20i64 {
            // Every fifth add is already terminal: a terminal add is dropped
            // into the `done` marker instead of a watch, and that marker must
            // be released with the link too.
            let merged = tick % 5 == 0;
            seed_baseline_for_test(
                "cycle-probe",
                "pr",
                &link.url,
                if merged {
                    status_for_test(MERGED, Some("merged"), Vec::new(), None)
                } else {
                    status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(0, false)
                },
            );
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        Instant::now(),
                        at(tick * 2)
                    )
                    .await,
                None
            );
            assert_eq!(watcher.links.len(), usize::from(!merged));
            assert_eq!(watcher.done.len(), usize::from(merged));
            crate::link_status::forget("cycle-probe", "pr", &link.url);
            assert_eq!(
                watcher
                    .poll(&[], &*fetch, Instant::now(), at(tick * 2 + 1))
                    .await,
                None
            );
            assert!(watcher.links.is_empty(), "an unlinked link is not kept");
            assert!(watcher.done.is_empty(), "no terminal marker survives it");
            assert_eq!(
                crate::link_status::bookkeeping_for_test("cycle-probe"),
                (0, 0),
                "cycle {tick} left a pending add or a removal token behind"
            );
        }
    }

    /// Item 9: a list that exactly fills the cap cannot be told apart from a
    /// list with one more item behind it, so "at the cap" commits nothing and
    /// fires nothing.
    #[tokio::test]
    async fn a_list_that_exactly_fills_the_cap_commits_nothing() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // Exactly MAX_PAGES pages of exactly 100 checks: MAX_ITEMS items, no
        // `rel="next"` after the last one, and the failing run on that page.
        let list = "repos/acme/widget/commits/abc123/check-runs?per_page=100";
        for page in 1..=MAX_PAGES {
            let path = if page == 1 {
                list.to_owned()
            } else {
                format!("{list}&page={page}")
            };
            let mut names: Vec<String> = (0..99).map(|i| format!("green-{page}-{i}")).collect();
            let mut conclusions: Vec<&str> = vec!["SUCCESS"; 99];
            if page == MAX_PAGES {
                names.push("build".to_owned());
                conclusions.push("FAILURE");
            } else {
                names.push(format!("green-{page}-last"));
                conclusions.push("SUCCESS");
            }
            let items: Vec<(&str, &str)> =
                names.iter().map(String::as_str).zip(conclusions).collect();
            fake.set(&path, &format!("checks-{page}"), checks(&items));
            if page < MAX_PAGES {
                fake.link(&path, &format!("{list}&page={}", page + 1));
            }
        }
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
                .await,
            None,
            "a list at the cap is never reported as the whole one"
        );

        // A list that fits: the failure is news now, which proves the at-cap
        // read committed no state at all.
        fake.links.lock().unwrap().clear();
        fake.set(list, "checks-fits", checks(&[("build", "FAILURE")]));
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(2))
            .await
            .expect("the retry after an at-cap read still reports the failure");
        assert!(
            message.contains("PR acme/widget#27 检查失败：build（1 项）"),
            "{message}"
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
                .await,
            None,
            "the failure is not reported twice"
        );
    }

    /// A `rel="next"` that points at ITSELF: this list can never be walked to
    /// its end, so every poll hits [`MAX_PAGES`] and no observation can ever
    /// be whole — the permanent version of an incomplete read.
    fn never_ends(fake: &FakeGh, base: &str) {
        fake.link(base, base);
    }

    /// The defect: a list that can never be read completely used to make every
    /// poll "incomplete" — nothing committed, nothing fired, forever. The link
    /// looked healthy and was permanently blind. Three consecutive
    /// deterministic incompleteness observations now emit exactly ONE notice
    /// that names the link, the REAL reason and the stop, and the link is never
    /// asked of `gh` again.
    #[tokio::test]
    async fn a_link_that_can_never_be_read_whole_stops_with_one_notice() {
        let fake = FakeGh::default();
        seed_pr(&fake, "acme/capped", 7, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("capped");
        let link = link_in("acme/capped", true, 7);
        assert_eq!(
            watcher.poll(&[], &*fetch, Instant::now(), at(0)).await,
            None
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None,
            "the baseline is silent"
        );

        // Every page of the reviews list advertises ITSELF as the next one.
        let list = "repos/acme/capped/pulls/7/reviews?per_page=100";
        fake.set(list, "reviews-v2", reviews(&[]));
        never_ends(&fake, list);

        // Two incomplete reads are still silent re-reads, not news.
        for tick in 1..=2 {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        Instant::now(),
                        at(tick)
                    )
                    .await,
                None,
                "incomplete read {tick} commits and fires nothing"
            );
        }
        assert!(
            crate::ref_watch::unreadable(&link.url).is_none(),
            "two incomplete reads are not a stop yet"
        );

        // The THIRD is exactly one notice: header, link, reason, and stop.
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
            .await
            .expect("three consecutive incomplete reads are one notice");
        assert!(message.starts_with(HEADER), "{message}");
        assert_eq!(message.matches(HEADER).count(), 1, "{message}");
        assert!(
            message.starts_with(&format!(
                "{HEADER} 无法完整读取 PR acme/capped#7（列表超过可读取上限），已停止监视该链接。"
            )),
            "{message}"
        );
        assert!(message.contains("已停止监视该链接"), "{message}");
        assert!(message.ends_with(DISCLAIMER), "{message}");

        // And the link is NEVER polled again: not one more `gh` request.
        let after_notice = fake.requests().len();
        for tick in 4..=8 {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        Instant::now(),
                        at(tick)
                    )
                    .await,
                None,
                "a stopped link never fires again"
            );
        }
        assert_eq!(
            fake.requests().len(),
            after_notice,
            "a stopped link is never asked of `gh` again this process"
        );

        // The chip has to say WHY. `unknown` alone would look merely
        // unobserved, which is the silent capability loss this fixes.
        assert_eq!(
            crate::ref_watch::unreadable(&link.url),
            Some("无法完整读取：列表超过可读取上限（已停止监视）")
        );
        let status = crate::link_status::status(
            crate::link_status::cache(),
            &link,
            std::time::Instant::now(),
        )
        .await;
        assert_eq!(status.state, crate::link_status::UNKNOWN);
        assert_eq!(
            status.detail,
            "无法完整读取：列表超过可读取上限（已停止监视）"
        );
        assert_ne!(status.detail, "UNKNOWN", "not the merely-unobserved word");
    }

    /// A successful observation of ANY kind resets the count: a one-off cap hit
    /// followed by a good read must never fire.
    #[tokio::test]
    async fn a_good_read_resets_the_incomplete_count() {
        let fake = FakeGh::default();
        seed_pr(&fake, "acme/reset", 5, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("reset");
        let link = link_in("acme/reset", true, 5);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        let list = "repos/acme/reset/pulls/5/reviews?per_page=100";
        fake.set(list, "reviews-v2", reviews(&[]));
        never_ends(&fake, list);
        for tick in 1..=2 {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        Instant::now(),
                        at(tick)
                    )
                    .await,
                None
            );
        }

        // The list is walkable again: a good read of any kind resets the count.
        fake.links.lock().unwrap().clear();
        fake.set(list, "reviews-v3", reviews(&[]));
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
                .await,
            None,
            "a good read is silent"
        );
        assert_eq!(watcher.links[0].incomplete, 0, "the count started over");

        // Two MORE incomplete reads must stay below the threshold: had the
        // count survived the good read, the second one would be the third.
        never_ends(&fake, list);
        for tick in 4..=5 {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        Instant::now(),
                        at(tick)
                    )
                    .await,
                None,
                "poll {tick} is below the threshold"
            );
        }
        assert!(
            crate::ref_watch::unreadable(&link.url).is_none(),
            "no stop, and no notice, after a good read"
        );
    }

    /// A `5xx` (and by the same rule a timeout or a `429`) is NOT
    /// deterministic incompleteness: it must never count toward the stop, so a
    /// link that fails three times and then answers is still watched.
    #[tokio::test]
    async fn failed_reads_never_count_toward_the_stop() {
        let fake = FakeGh::default();
        seed_pr(&fake, "acme/flaky", 9, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("flaky");
        let link = link_in("acme/flaky", true, 9);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        *fake.broken.lock().unwrap() = Some("repos/acme/flaky/pulls/9".into());
        let before = fake.requests().len();
        for tick in 1..=3 {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        Instant::now(),
                        at(tick)
                    )
                    .await,
                None,
                "a 5xx is not a notice"
            );
        }
        assert!(
            fake.requests().len() > before,
            "the link was really retried"
        );
        assert_eq!(watcher.links[0].incomplete, 0, "failures are not counted");
        assert!(
            crate::ref_watch::unreadable(&link.url).is_none(),
            "a failing link is still watched"
        );

        // Still polled: the next read answers, and its transition is news.
        *fake.broken.lock().unwrap() = None;
        fake.set(
            "repos/acme/flaky/commits/abc123/check-runs",
            "checks-red",
            checks(&[("build", "FAILURE"), ("test", "SUCCESS")]),
        );
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(4))
            .await
            .expect("three 5xx do not stop a watched link");
        assert!(
            message.contains("PR acme/flaky#9 检查失败：build（1 项）"),
            "{message}"
        );
    }

    /// A PENDING review carries no `submitted_at` because the reviewer has not
    /// submitted it yet. That is a normal payload (a rebase that re-requests
    /// review leaves one behind), not a malformed record: it must be skipped,
    /// and the submitted review next to it must still be announced.
    #[tokio::test]
    async fn a_pending_review_is_skipped_not_treated_as_malformed() {
        let fake = FakeGh::default();
        seed_green(&fake, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::default();
        let link = link(true, 27);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        fake.set(
            "repos/acme/widget/pulls/27/reviews",
            "reviews-pending",
            json!([
                {
                    "id": 6061027660i64,
                    "user": {"login": "bob"},
                    "state": "PENDING",
                    "body": "",
                    "submitted_at": null
                },
                {
                    "id": 6061027661i64,
                    "user": {"login": "alice"},
                    "state": "APPROVED",
                    "body": "",
                    "submitted_at": "2023-11-14T22:13:21Z"
                }
            ]),
        );
        fake.decision(Some("APPROVED"));
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(1))
            .await
            .expect("the pending review is skipped, the approved one is news");
        assert!(message.contains("PR acme/widget#27 已批准"), "{message}");
    }

    /// A record that cannot be PARSED is deterministic too: it reaches the same
    /// single notice, stating the malformed reason instead of the cap.
    #[tokio::test]
    async fn a_malformed_record_stops_with_the_same_single_notice() {
        let fake = FakeGh::default();
        seed_pr(&fake, "acme/malformed", 3, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("malformed");
        let link = link_in("acme/malformed", true, 3);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        // A review whose id is not a number: the page can never be read, and
        // the payload is the same on every poll.
        fake.set(
            "repos/acme/malformed/pulls/3/reviews",
            "reviews-bad",
            json!([{
                "id": "not-a-number",
                "user": {"login": "alice"},
                "state": "APPROVED",
                "submitted_at": "2023-11-14T22:13:21Z",
                "body": "",
            }]),
        );
        for tick in 1..=2 {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        Instant::now(),
                        at(tick)
                    )
                    .await,
                None
            );
        }
        let message = watcher
            .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(3))
            .await
            .expect("a permanently malformed payload is one notice");
        assert!(
            message.contains(
                "无法完整读取 PR acme/malformed#3（返回的记录无法解析），已停止监视该链接。"
            ),
            "{message}"
        );
        assert!(message.ends_with(DISCLAIMER), "{message}");

        let after_notice = fake.requests().len();
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(4))
                .await,
            None
        );
        assert_eq!(fake.requests().len(), after_notice, "stopped for good");
    }

    /// A manual refresh is the ONE retry a stopped link gets: it clears the
    /// stop and the chip's reason, re-reads the link once, and a still
    /// incomplete answer puts it back into the stopped state with the count at
    /// one — never a second notice.
    #[tokio::test]
    async fn a_manual_refresh_retries_a_stopped_link_exactly_once() {
        let fake = FakeGh::default();
        seed_pr(&fake, "acme/retry", 11, "abc123");
        let fetch = fake.fetch();
        let mut watcher = Watcher::for_session("retry");
        let link = link_in("acme/retry", true, 11);
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(0))
                .await,
            None
        );

        let list = "repos/acme/retry/pulls/11/reviews?per_page=100";
        fake.set(list, "reviews-v2", reviews(&[]));
        never_ends(&fake, list);
        for tick in 1..=3 {
            let _ = watcher
                .poll(
                    std::slice::from_ref(&link),
                    &*fetch,
                    Instant::now(),
                    at(tick),
                )
                .await;
        }
        assert!(
            crate::ref_watch::unreadable(&link.url).is_some(),
            "the link is stopped"
        );
        let stopped_at = fake.requests().len();

        // The per-link retry. `link_status::refresh` leaves exactly this
        // request for the watching session.
        crate::ref_watch::resume(link.key());
        assert_eq!(
            crate::ref_watch::unreadable(&link.url),
            None,
            "the retry clears the chip's reason"
        );
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(4))
                .await,
            None,
            "the retry is one more read, not a notice"
        );
        assert!(
            fake.requests().len() > stopped_at,
            "the retry really re-read the link"
        );
        assert_eq!(
            watcher.links[0].incomplete, 1,
            "still incomplete: the count resumes at one, it does not fire"
        );
        assert!(
            crate::ref_watch::unreadable(&link.url).is_some(),
            "still incomplete: the link is stopped again"
        );

        // Stopped again means no further requests, and no second notice.
        let after_retry = fake.requests().len();
        for tick in 5..=7 {
            assert_eq!(
                watcher
                    .poll(
                        std::slice::from_ref(&link),
                        &*fetch,
                        Instant::now(),
                        at(tick)
                    )
                    .await,
                None
            );
        }
        assert_eq!(
            fake.requests().len(),
            after_retry,
            "a retry that failed does not restart normal polling"
        );

        // A second retry is allowed and is equally silent: the count is never
        // allowed to accumulate into a notice the user did not ask for.
        crate::ref_watch::resume(link.key());
        assert_eq!(
            watcher
                .poll(std::slice::from_ref(&link), &*fetch, Instant::now(), at(8))
                .await,
            None,
            "a second retry never fires a second notice"
        );
    }
}
