//! Session-link status: the chip's state dot and the one line behind it.
//!
//! Only a manual refresh fetches status from `gh`. The chip and sidebar
//! show the last known observation and age; tools read only fresh entries
//! (60 seconds). Nothing is persisted, and a cache miss never triggers gh.
//!
//! "Not holding an observation" is a weaker claim than "never observed": an
//! entry is process-local, so it also goes away when [`MAX_KNOWN`] evicts it,
//! when the process restarts, or when another session removes the same URL
//! ([`forget`] clears one entry per link, shared by every session). Both
//! readers answer `None` in exactly those cases.
//!
//! Every failure (no `gh`, no network, a rate limit, a non-GitHub URL, an
//! unparseable answer) maps to `unknown`. Nothing here guesses: an `unknown`
//! link keeps its row, its label, and its place in the list.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use serde::Serialize;
use serde_json::Value;

/// Tools report only fresh observations. The UI can show older ones with age.
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(60);

/// How many observations the cache keeps. Because entries now outlive
/// [`CACHE_TTL`], time can no longer bound the map; a capacity does. Past this
/// the OLDEST observation is evicted, so a long-lived process keeps the links
/// it has recently seen (and every link of a normal session list) instead of
/// one entry per link it ever read.
const MAX_KNOWN: usize = 2048;

/// One `gh` call may not hang a request for longer than this.
const GH_TIMEOUT: Duration = Duration::from_secs(10);

/// How many review threads one page of `reviewThreads` asks for.
pub(crate) const THREAD_PAGE: u32 = 100;

/// How many pull requests/issues one batched status read asks for. Both the
/// notification refresh and the manual full-table refresh use this bound: one
/// `gh api graphql` document covers several repositories without a per-link
/// N+1. GitHub's GraphQL cost estimate is roughly three connections per PR
/// (about one point each), so 32 stays a bounded, one-point-ish document; the
/// point cost is an estimate, not a guarantee. The PR field selection is a
/// single fragment so a 32-PR command line also stays well under platform
/// argument limits.
pub(crate) const STATUS_BATCH: usize = 32;

/// How many check contexts one batch asks for on the last commit. Past this
/// the list is a FLOOR: an unread tail is kept from looking green and no
/// extra per-PR page is fetched.
const CONTEXT_PAGE: u32 = 100;

/// How many thread pages ONE observation may follow. A pull request with more
/// than `THREAD_PAGE * MAX_THREAD_PAGES` (500) review threads stops here, and
/// the count is reported as a FLOOR (`capped`), never as exact and never as a
/// failed read: the answers collected so far are still true ones.
const MAX_THREAD_PAGES: usize = 5;

/// The state tokens — the LIFECYCLE axis. A token is BOTH the colour class the
/// chip's dot paints and the source of the word the detail line prints.
/// `unknown` paints no dot at all — the chip never shows a placeholder word.
///
/// There is no "needs you" token: whether a blocker stands in the way is a
/// SECOND axis ([`LinkStatus::blocked`]), so every token here answers "what is
/// this link", never "does it want something from me".
pub(crate) const DRAFT: &str = "draft";
pub(crate) const READY: &str = "ready";
pub(crate) const APPROVED: &str = "approved";
pub(crate) const OPEN: &str = "open";
pub(crate) const MERGED: &str = "merged";
pub(crate) const CLOSED: &str = "closed";
pub(crate) const UNKNOWN: &str = "unknown";

/// A stack layer that was closed without being merged. It is a BLOCKER (the
/// stack can never land as stacked), not a state token: the stack's own dot
/// answers the lifecycle question.
pub(crate) const LAYER_CLOSED: &str = "层已关闭";

/// The blocker words, in the owner's precedence: a conflict blocks the merge
/// outright, then a failing check, then a review asking for changes. The
/// fourth is a STACK's own reason and never appears on a single PR: one of
/// its layers was closed without being merged, so the stack cannot land as
/// stacked. Both the state line and the tools' `blocked` list read THIS array,
/// so the words cannot drift apart.
pub(crate) const BLOCKER_WORDS: [&str; 4] = ["合并冲突", "检查失败", "评审要求修改", LAYER_CLOSED];

/// Whether a state is TERMINAL (merged / closed). A terminal link can still
/// report `blocked` — GitHub keeps saying `DIRTY` about a closed PR — but the
/// reasons are not what a reader has to act on any more, so neither the line
/// nor the dot's ring shows them.
pub(crate) fn is_terminal(state: &str) -> bool {
    state == MERGED || state == CLOSED
}

/// The word the detail line prints for a token: the chip only has room for a
/// dot, so the word has to explain the colour. EVERY token has a word now —
/// there is no "state with no word" left, because `needs` is not a state.
fn word(state: &str) -> &'static str {
    // The line is read by a human, so it says the state in words instead of a
    // colour legend; the blockers, when there are any, follow it.
    match state {
        READY => "可合",
        APPROVED => "已批准",
        OPEN => "进行中",
        DRAFT => "草稿",
        MERGED => "已合并",
        CLOSED => "已关闭",
        _ => "未知",
    }
}

/// GitHub's effective review decision. This is the ONE normalization shared
/// by the chip (which reads GitHub's `reviewDecision`) and the watcher (which
/// derives the same decision from the reviews list): both consume the same
/// tokens, so they cannot disagree about what "changes requested" or
/// "approved" means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewDecision {
    Changes,
    Approved,
}

impl ReviewDecision {
    /// Map one GitHub token. Case-insensitive; any other token (including
    /// `DISMISSED`, which a reviews-list walker must handle itself because it
    /// clears an earlier decision) is not a decision — and, for the watcher,
    /// not "no decision" either: an unknown token is a document it cannot
    /// read, never a silent `None` that would make the next real approval
    /// look like a second one.
    pub(crate) fn from_token(raw: &str) -> Option<Self> {
        match raw.to_ascii_uppercase().as_str() {
            "CHANGES_REQUESTED" => Some(Self::Changes),
            "APPROVED" => Some(Self::Approved),
            _ => None,
        }
    }

    /// Whether GitHub's own token MEANS "no decision yet". `null` (absent) and
    /// `REVIEW_REQUIRED` are the two answers that do; nothing else is.
    pub(crate) fn is_no_decision(raw: &str) -> bool {
        raw.eq_ignore_ascii_case("REVIEW_REQUIRED")
    }
}

/// The pieces a watcher needs for a SILENT baseline. This is never part of
/// the wire shape: it is the same observation the chip cache made, kept so a
/// link added while a session is live can start watching from that state
/// instead of treating the add as the first observation five minutes later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WatchBaseline {
    /// `"merged"` or `"closed"`, if this observation is already terminal.
    pub terminal: Option<&'static str>,
    /// Names of checks failing in this observation.
    pub failing: Vec<String>,
    /// The normalized review decision, if one exists.
    pub review: Option<ReviewDecision>,
    /// Unresolved review threads on the FIRST page of `reviewThreads`, when it
    /// was read — the same one page the watcher itself reads, never the total
    /// across pages (that number would look like a change on the first poll).
    /// `None` is "not read, or the read failed" — NEVER `Some(0)`, which would
    /// make a link added with open threads report them as a `0 → 3` change.
    pub unresolved: Option<u32>,
    /// GitHub advertised another thread page, so `unresolved` is a FLOOR
    /// (`3+`) — the exact shape the watcher's own read has.
    pub unresolved_capped: bool,
}

/// One link's status: the state token the chip's dot paints, the single
/// detail line (expanded row / popover) that carries everything else, and
/// the structured pieces a detail popover needs to build real links instead
/// of guessing from that line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct LinkStatus {
    pub state: &'static str,
    /// A blocker GitHub reports, INDEPENDENT of [`Self::state`]: a merge
    /// conflict (`mergeStateStatus = DIRTY`), any failing check, or a
    /// `CHANGES_REQUESTED` review — whichever of the three holds.
    ///
    /// It is a SECOND axis, not a competing state token. `state` answers
    /// "what is this link", `blocked` answers "what stands in the way", and
    /// the two travel together so a frontend can show the combination
    /// (a draft is `draft` AND `blocked`, not one instead of the other).
    /// Absent from the JSON when false: a status with nothing in the way
    /// gains no field, and every pre-existing answer keeps its exact shape.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
    /// `state · merge · review · checks · head · title` (the historical
    /// one-line tooltip/expanded-row text). EVERY line opens with its state
    /// word; a blocked link then names its blockers
    /// ([`Self::blockers`]: `合并冲突` / `检查失败` / `评审要求修改`) right after
    /// it — `草稿 · 合并冲突 · …`, `进行中 · 检查失败 · …`. A TERMINAL link
    /// lists no reason at all: merged is merged.
    pub detail: String,
    /// The same line WITHOUT the title and without the diff size: the popover
    /// shows the title as its own (link) row, the PR's `additions`/`deletions`/
    /// `changed_files` as a separate diff row, and this as the state line.
    pub state_line: String,
    /// The blocker words this observation actually hit, in
    /// [`BLOCKER_WORDS`] order — empty when nothing is in the way. It is the
    /// SAME list [`Self::state_line`] prints (one place builds both) and the
    /// list the `link_ref` tool shows, so a caller never has to parse the line
    /// back apart. Internal: the wire carries [`Self::blocked`] plus the line.
    #[serde(skip)]
    pub(crate) blockers: Vec<&'static str>,
    /// The PR/issue title exactly as GitHub returned it (`None` when absent).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Full head commit SHA. The short 7 characters stay in `state_line`;
    /// the full value is what a commit URL needs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Lines added, exactly as `gh pr view --json additions` reported them.
    /// A successful PR read sets it — including `0`, which is a real answer —
    /// and a document that never answered (`None`) prints no diff row at all,
    /// because `+0 / −0` would claim a change nobody measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additions: Option<u64>,
    /// Lines deleted; same "unread vs zero" rule as [`Self::additions`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u64>,
    /// Files touched; same "unread vs zero" rule as [`Self::additions`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_files: Option<u64>,
    /// Names of the checks failing in this observation, in API order. Empty
    /// means none failed; the field is absent when nothing was read. Shared
    /// with the watcher baseline (same list, one observation).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failing: Vec<String>,
    /// Unresolved review threads, when the PR's threads were read. `None` is
    /// "not read, or the read failed" — NEVER `Some(0)`, which would claim a
    /// clean PR nobody looked at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unresolved: Option<u32>,
    /// The thread read stopped at [`MAX_THREAD_PAGES`] with another page
    /// advertised, so `unresolved` is a FLOOR (the frontend paints `3+`), not
    /// an exact count.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unresolved_capped: bool,
    /// How old this observation was when the answer was built, in seconds.
    /// Set by the CACHE-ONLY read only (the chip's heartbeat), and taken from
    /// the same entry and the same age rule the session list gives the
    /// sidebar row for the same link — the two surfaces cannot quote
    /// different ages for one observation. `None` means "this answer is not
    /// about an old observation" (a fresh `gh` read, an `unknown`), never
    /// "zero seconds ago".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_age_secs: Option<u64>,
    /// `Some("stopped")` when this link's WATCHER gave up: its reads can never
    /// be whole, so the `state` beside it may be an old answer nobody is
    /// refreshing. The stop table is separate memory state (see `ref_watch`),
    /// not part of the observation, so this is filled in per ANSWER by the
    /// cache-only read — the mode that would otherwise repaint a stopped link
    /// as the `ready` it used to be.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watching: Option<&'static str>,
    /// Why the watch stopped, in words, for `watching == "stopped"`. Never set
    /// without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// A STACK's layers, bottom to top, in the order the stack document
    /// reported them (which IS the dependency order: the first layer's base is
    /// the stack's own base branch, and every later layer's base is the
    /// previous layer's head). Absent for every other link, and — because the
    /// sidebar's row does not need it — not part of a session row either: only
    /// the chip's `/refs/status` read carries it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layers: Option<Vec<StackLayer>>,
    /// Internal only: the same observation in the shape the PR watcher
    /// compares against. Never serialized.
    #[serde(skip)]
    pub(crate) watch: Option<WatchBaseline>,
}

/// One layer of a stacked pull request: which PR, what state IT is in, and
/// which branch it heads. The `state` is the same token vocabulary the chip
/// paints, mapped from the stack document's own per-PR fields — never from a
/// second read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct StackLayer {
    /// The pull request's number — a PR number, not the stack's.
    pub number: u64,
    /// `merged` / `closed` / `draft` / `open`, per that layer's own GitHub
    /// fields.
    pub state: &'static str,
    /// GitHub's own `draft` flag, kept beside the state (a merged layer can
    /// still carry `draft: true` when it was merged as a draft).
    pub draft: bool,
    /// The PR's title exactly as the stack document returned it. `None` when
    /// that layer's document did not carry one — "not read" is never an empty
    /// string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The layer's head branch (`head.ref`), for a reader that wants to name
    /// the branch a layer sits on. `None` on the same rule as [`Self::title`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_ref: Option<String>,
}

impl LinkStatus {
    /// The state word first — every token has one — then the blocker words the
    /// caller already pushed into `parts`, then only the dimensions that were
    /// actually obtained, never a placeholder for a field `gh` did not answer.
    fn new(state: &'static str, parts: Vec<String>, title: Option<String>) -> Self {
        let mut line = vec![word(state).to_owned()];
        line.extend(parts);
        // An empty piece is no dimension (a name nobody read, a token that was
        // dropped): keeping it out of `join` is what stops a dangling
        // separator from opening or doubling the line.
        line.retain(|part| !part.is_empty());
        let state_line = line.join(" · ");
        let detail = match &title {
            Some(title) => format!("{state_line} · {title}"),
            None => state_line.clone(),
        };
        Self {
            state,
            blocked: false,
            detail,
            state_line,
            title,
            blockers: Vec::new(),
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

    /// Nothing could be fetched: no dot on the chip, and the word lives in the
    /// detail line only.
    pub(crate) fn unknown() -> Self {
        Self {
            state: UNKNOWN,
            blocked: false,
            detail: word(UNKNOWN).to_owned(),
            state_line: word(UNKNOWN).to_owned(),
            title: None,
            blockers: Vec::new(),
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

    /// A link this process STOPPED watching because its reads can never be
    /// whole (a list past the caps, a record that cannot be parsed).
    ///
    /// It keeps the `unknown` token — no dot is painted for a state nobody
    /// could observe — but the ONE line behind it says what actually happened.
    /// A bare `UNKNOWN` would claim the link was merely never looked at, which
    /// is exactly the silent capability loss this must not become.
    pub(crate) fn unreadable(detail: &str) -> Self {
        Self {
            state: UNKNOWN,
            blocked: false,
            detail: detail.to_owned(),
            state_line: detail.to_owned(),
            title: None,
            blockers: Vec::new(),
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
}

/// What a stored link names on GitHub. Three objects, three number spaces: a
/// stack number is NOT a pull request number, so the kind has to be carried
/// beside the number instead of being guessed from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A pull request: `/pull/N`, asked through `gh pr view`.
    Pr,
    /// An issue: `/issues/N`, asked through `gh issue view`.
    Issue,
    /// A stacked pull request: `/stack/N`, asked through ONE
    /// `gh api repos/{owner}/{repo}/stacks/{N}` read.
    Stack,
}

/// One GitHub pull request, issue, or stack a stored link points at.
#[derive(Clone)]
pub(crate) struct Target {
    /// The link's normalized URL — what `gh` is asked about.
    pub(crate) url: String,
    /// `owner/repo`, for the "is this the session's own repository" test.
    pub(crate) repo: String,
    pub(crate) number: String,
    pub(crate) kind: Kind,
}

impl Target {
    /// `true` for a pull request only — the questions `gh pr view` and the PR
    /// watcher ask are asked of PRs, never of an issue or a stack.
    pub(crate) fn is_pr(&self) -> bool {
        self.kind == Kind::Pr
    }
}

impl Target {
    /// The stored URL. The store keeps one PR/issue as the OBJECT it denotes
    /// (see `session_store::canonical_ref_url`), so the URL IS the object's
    /// identity: one row, one chip, one watch, one cache entry.
    pub(crate) fn key(&self) -> &str {
        &self.url
    }
}

/// The target a link names, or `None` when GitHub cannot be asked: a plain
/// link, another forge, or a shape GitHub does not serve. A `None` link is
/// `unknown`, never an error page.
///
/// `kind` decides which path shapes are that object, and the three are
/// disjoint: `/pull/N` is a pull request, `/issues/N` an issue, `/stack/N` a
/// stacked pull request whose N is its OWN number (`/pulls/N` answers 404 for
/// it, and so does the stack page for a PR number).
pub(crate) fn target(kind: &str, raw: &str) -> Option<Target> {
    let kind = match kind {
        "pr" => Kind::Pr,
        "issue" => Kind::Issue,
        "stack" => Kind::Stack,
        _ => return None,
    };
    let parsed = crate::session_store::parse_ref_url(raw).ok()?;
    if parsed.port().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "github.com" && host != "www.github.com" {
        return None;
    }
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    let [owner, repo, action, number] = segments.as_slice() else {
        return None;
    };
    let action_matches = match kind {
        Kind::Pr => matches!(*action, "pull" | "pulls"),
        Kind::Issue => matches!(*action, "issues" | "issue"),
        Kind::Stack => matches!(*action, "stack" | "stacks"),
    };
    let usable = |part: &str| !part.is_empty() && !part.chars().any(char::is_whitespace);
    if !action_matches || !usable(owner) || !usable(repo) || !usable(number) {
        return None;
    }
    number.parse::<u64>().ok()?;
    Some(Target {
        url: parsed.to_string(),
        repo: format!("{owner}/{repo}"),
        number: (*number).to_owned(),
        kind,
    })
}

/// The marker a link's number is printed with: `#27` for a pull request or an
/// issue, `⧉10811` for a stack. The two are different number spaces, so a
/// stack number wearing a `#` would name a pull request that is not it.
pub(crate) fn number_marker(kind: &str) -> &'static str {
    if kind == "stack" { "\u{29c9}" } else { "#" }
}

/// The chip's short text for one GitHub object, or `None` when the link keeps
/// its qualified label (`owner/repo#27`):
///
/// - `#27` (`⧉10811` for a stack) when the link is in `own_repo`, the
///   session's own origin — that session's `origin` already says which
///   repository it is;
/// - `EE#27` when the link's repository has a `[ref_abbr]` name, which
///   replaces exactly the `owner/repo` prefix of the label (an abbreviation
///   is a display alias; the stored URL is untouched);
/// - otherwise nothing: another repository without an abbreviation (or a
///   foreign host) keeps the full label, and without a resolvable origin
///   nothing is shortened — "same repository" is a claim that needs evidence.
///
/// The own-repository comparison wins over an abbreviation: the same-repo
/// rule is what keeps this session's own PRs readable as `#27`, and a user
/// who abbreviates their own repository still sees the bare number.
///
/// The comparison is ASCII-case-insensitive because a GitHub `owner/repo` is:
/// the stored link is canonicalized to lowercase, while the origin remote keeps
/// the case the human typed (`git@github.com:Acme/Widget.git` → `Acme/Widget`),
/// and an exact compare would keep the prefix on the session's OWN repository.
pub(crate) fn ref_short(
    kind: &str,
    url: &str,
    own_repo: Option<&str>,
    abbr: &crate::config::RefAbbr,
) -> Option<String> {
    let target = target(kind, url)?;
    let name = if own_repo.is_some_and(|own| own.eq_ignore_ascii_case(&target.repo)) {
        String::new()
    } else {
        abbr.name_for_repo(&target.repo)?.to_owned()
    };
    Some(format!("{name}{}{}", number_marker(kind), target.number))
}

/// Ask `gh` about one link.
pub(crate) async fn gh_status(target: &Target) -> LinkStatus {
    gh_status_with(&gh_program(), target).await
}

/// The `gh` program: `gh`, or the fixture a test armed.
fn gh_program() -> String {
    #[cfg(all(test, unix, feature = "sqlite"))]
    if let Some(program) = TEST_GH_PROGRAM.with(|program| program.borrow().clone()) {
        return program;
    }
    "gh".to_owned()
}

// Test seam for the handlers that run the display refresh end-to-end: a
// fixture script stands in for `gh`. Thread-local, like the tripwire below.
// Unix-only, like every test that arms a shell fixture.
#[cfg(all(test, unix, feature = "sqlite"))]
thread_local! {
    static TEST_GH_PROGRAM: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Arms [`TEST_GH_PROGRAM`] for the current thread and disarms it on drop.
#[cfg(all(test, unix, feature = "sqlite"))]
pub(crate) struct GhProgramGuard;

#[cfg(all(test, unix, feature = "sqlite"))]
impl GhProgramGuard {
    pub(crate) fn arm(program: &str) -> Self {
        TEST_GH_PROGRAM.with(|slot| *slot.borrow_mut() = Some(program.to_owned()));
        Self
    }
}

#[cfg(all(test, unix, feature = "sqlite"))]
impl Drop for GhProgramGuard {
    fn drop(&mut self) {
        TEST_GH_PROGRAM.with(|slot| *slot.borrow_mut() = None);
    }
}

// Test-only tripwire: a cache-only path must never reach the command seam.
// Thread-local so parallel tests that DO exercise `gh` are unaffected.
#[cfg(test)]
thread_local! {
    static FORBID_GH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) struct NoGhGuard;

#[cfg(test)]
impl NoGhGuard {
    pub(crate) fn arm() -> Self {
        FORBID_GH.with(|flag| flag.set(true));
        Self
    }
}

#[cfg(test)]
impl Drop for NoGhGuard {
    fn drop(&mut self) {
        FORBID_GH.with(|flag| flag.set(false));
    }
}

/// The command seam: tests point `program` at a fixture script, or at a path
/// that does not exist, instead of standing up a second implementation.
async fn gh_status_with(program: &str, target: &Target) -> LinkStatus {
    #[cfg(test)]
    FORBID_GH.with(|flag| {
        assert!(!flag.get(), "a cache-only read reached the gh command seam");
    });
    let mut command = tokio::process::Command::new(program);
    // A cancelled watcher (or a dropped request) must not leave `gh` running.
    command.kill_on_drop(true);
    match target.kind {
        Kind::Pr => {
            command
                .arg("pr")
                .arg("view")
                .arg(&target.url)
                .arg("--json")
                // `additions,deletions,changedFiles` are the popover's diff row.
                // An issue has none of them, which is why the issue field list
                // below stays `state,title` — `gh` rejects a field the object
                // does not have.
                .arg(
                    "state,isDraft,mergedAt,title,reviewDecision,statusCheckRollup,headRefOid,\
             mergeStateStatus,additions,deletions,changedFiles",
                );
        }
        Kind::Issue => {
            command
                .arg("issue")
                .arg("view")
                .arg(&target.url)
                .arg("--json")
                .arg("state,title");
        }
        Kind::Stack => {
            // ONE REST read for the WHOLE stack: the document already carries
            // every layer's `state`, `draft` and `merged_at`, so the layers
            // cost no extra request. A per-layer `gh pr view` fan-out would
            // turn one chip into N calls against the same rate limit.
            command
                .arg("api")
                .arg(format!("repos/{}/stacks/{}", target.repo, target.number));
        }
    }
    let Ok(Ok(output)) = tokio::time::timeout(GH_TIMEOUT, command.output()).await else {
        return LinkStatus::unknown();
    };
    if !output.status.success() {
        return LinkStatus::unknown();
    }
    let Ok(json) = serde_json::from_slice::<Value>(&output.stdout) else {
        return LinkStatus::unknown();
    };
    if target.is_pr() {
        let mut status = pr_status(&json);
        // A SECOND, STAGED read: `gh pr view --json` has no review-thread
        // field, so the unresolved count comes from GraphQL. It is staged the
        // way the watcher stages its own secondary reads — a failure leaves
        // the count UNKNOWN and keeps everything the first read established
        // (state, checks, decision, title). A rate limit is not retried here:
        // the answer is cached for the chip's TTL like any other failure, which
        // is exactly the backoff this display path already has.
        let threads = unresolved_threads(program, target).await;
        status.unresolved = threads.unresolved;
        status.unresolved_capped = threads.capped;
        // The watcher baselines the SAME read — but only the part it will
        // compare against: the FIRST page, with its own floor flag. The badge's
        // total is a different number (it sums every page), so a link added
        // with three open threads would otherwise look like a change on its
        // first poll.
        if let Some(watch) = &mut status.watch {
            (watch.unresolved, watch.unresolved_capped) = match threads.first {
                Some((unresolved, more)) => (Some(unresolved), more),
                None => (None, false),
            };
        }
        status
    } else if target.kind == Kind::Stack {
        stack_status(&json)
    } else {
        // An issue has no review threads: nothing to read, so nothing is
        // claimed either.
        issue_status(&json)
    }
}

/// The review-thread count as an observation. `unresolved: None` is "never
/// read, or the read failed" — the chip paints nothing rather than `0`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Threads {
    /// Every page the walk reached: what the chip's badge counts.
    unresolved: Option<u32>,
    /// The walk hit [`MAX_THREAD_PAGES`] with another page advertised, so
    /// `unresolved` is a floor.
    capped: bool,
    /// The FIRST page exactly as the watcher reads it — its own unresolved
    /// count and whether it advertised another page. The watcher compares one
    /// page, so its baseline must be that page: the total above would look
    /// like a change on the link's first poll.
    first: Option<(u32, bool)>,
}

/// One page of `reviewThreads`: how many threads in it are unresolved, and
/// where the next page starts (`None` = this was the last page).
#[derive(Clone, Debug, PartialEq, Eq)]
struct ThreadPage {
    unresolved: u32,
    next: Option<String>,
}

/// Map ONE `reviewThreads` page onto its unresolved count and its
/// continuation. `None` is a document this cannot read — a GraphQL `errors`
/// report, a missing `reviewThreads`, or a node that does not answer
/// `isResolved` with a boolean — and every caller turns that into an UNKNOWN
/// count, never into zero.
fn thread_page(doc: &Value) -> Option<ThreadPage> {
    if doc.get("errors").is_some() {
        return None;
    }
    let threads = doc.pointer("/data/repository/pullRequest/reviewThreads")?;
    let nodes = threads.get("nodes")?.as_array()?;
    let mut unresolved = 0u32;
    for node in nodes {
        // A node without a boolean `isResolved` makes the page unusable: the
        // excluded thread could be an unresolved one.
        if !node.get("isResolved")?.as_bool()? {
            unresolved = unresolved.saturating_add(1);
        }
    }
    // `hasNextPage` without a cursor cannot be followed, and treating the
    // page as whole would report a floor as exact.
    let next = match threads.pointer("/pageInfo/hasNextPage")?.as_bool()? {
        false => None,
        true => Some(threads.pointer("/pageInfo/endCursor")?.as_str()?.to_owned()),
    };
    Some(ThreadPage { unresolved, next })
}

/// Count the unresolved review threads of one pull request, page by page, up
/// to [`MAX_THREAD_PAGES`]. The count is only exact when the walk reached the
/// last page; a walk that stops at the cap reports a FLOOR.
async fn unresolved_threads(program: &str, target: &Target) -> Threads {
    let mut total = 0u32;
    let mut first: Option<(u32, bool)> = None;
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_THREAD_PAGES {
        let Some(query) = threads_query(target, cursor.as_deref()) else {
            return Threads {
                first,
                ..Threads::default()
            };
        };
        // The exact same `gh api graphql` plumbing (and the same HTTP-status
        // reading) the watcher's aggregate-review read uses: one command line,
        // no second HTTP path and no scheduler.
        let reply = crate::ref_watch::gh_get(
            program,
            crate::ref_watch::Request {
                path: "graphql".to_owned(),
                etag: None,
                query: Some(query),
            },
        )
        .await;
        // A 403/429 (or any other status) is a failed read here: the chip
        // cache stores the `unknown` answer and the next explicit ask is a TTL
        // away, so a rate-limited repository cannot become a retry storm.
        if reply.status != 200 {
            return Threads {
                first,
                ..Threads::default()
            };
        }
        let Some(page) = serde_json::from_slice::<Value>(&reply.body)
            .ok()
            .as_ref()
            .and_then(thread_page)
        else {
            return Threads {
                first,
                ..Threads::default()
            };
        };
        if first.is_none() {
            first = Some((page.unresolved, page.next.is_some()));
        }
        total = total.saturating_add(page.unresolved);
        match page.next {
            None => {
                return Threads {
                    unresolved: Some(total),
                    capped: false,
                    first,
                };
            }
            Some(next) => cursor = Some(next),
        }
    }
    // Still another page advertised after the last allowed one: the floor.
    Threads {
        unresolved: Some(total),
        capped: true,
        first,
    }
}

/// The GraphQL document one thread page is read through. `cursor` is the
/// previous page's `endCursor`; `None` asks for the first page. A cursor is
/// opaque, so anything that could break out of the GraphQL string is refused
/// instead of interpolated.
fn threads_query(target: &Target, cursor: Option<&str>) -> Option<String> {
    let (owner, name) = target.repo.split_once('/')?;
    let safe = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let number = target.number.parse::<u64>().ok()?;
    let after = match cursor {
        None => String::new(),
        Some(cursor)
            if !cursor.is_empty()
                && cursor.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '/' | '=')
                }) =>
        {
            format!(", after: \"{cursor}\"")
        }
        Some(_) => return None,
    };
    (safe(owner) && safe(name)).then(|| {
        format!(
            "query RefThreads {{ repository(owner: \"{owner}\", name: \"{name}\") \
             {{ pullRequest(number: {number}) \
             {{ reviewThreads(first: {THREAD_PAGE}{after}) \
             {{ pageInfo {{ hasNextPage endCursor }} nodes {{ isResolved }} }} }} }} }}"
        )
    })
}

/// Map one `gh pr view --json …` document.
///
/// Two INDEPENDENT answers, both always reported. [`LinkStatus::state`] is the
/// lifecycle — a draft, an approval, ready to merge, merged, closed, in flight
/// — and [`LinkStatus::blocked`] says whether a blocker stands in the way (a
/// merge conflict `DIRTY`, a failing check, or a `CHANGES_REQUESTED` review).
/// Neither outranks the other: a draft with a conflict is `draft` + `blocked`,
/// and a frontend shows both instead of one replacing the other.
///
/// The ladder is therefore about the link alone, blockers or not: the terminal
/// MERGED/CLOSED win first; then a draft is DRAFT; then green READY — OPEN, merge
/// CLEAN, no failing or pending check (or no checks at all) — and only then
/// APPROVED for a review that is approved while the PR is not green yet
/// (pending checks, BEHIND, a merge state GitHub cannot compute). Everything
/// else open is OPEN (in flight). A state GitHub does not report is `unknown`
/// rather than an interpretation.
///
/// The line prints the state word first, then the blocker words (in
/// [`BLOCKER_WORDS`] order) when there are any: `草稿 · 合并冲突 · …`,
/// `进行中 · 检查失败 · …`. A TERMINAL link never lists them — a merged or
/// closed PR is not asking for anything, even when GitHub still says `DIRTY`
/// about it — so `blocked` may be true where the line stays silent.
fn pr_status(json: &Value) -> LinkStatus {
    let text = |name: &str| json.get(name).and_then(Value::as_str);
    let draft = json
        .get("isDraft")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reported = text("state").map(str::to_ascii_uppercase);
    // `gh pr view --json state` reports GitHub's THREE PR states: a merged PR
    // answers `MERGED` (never `CLOSED`), so it is a terminal state, not an
    // uninterpretable one.
    let is_open = reported.as_deref() == Some("OPEN");
    let is_merged = reported.as_deref() == Some("MERGED");
    if !is_open && !is_merged && reported.as_deref() != Some("CLOSED") {
        return LinkStatus::unknown();
    }
    let merged = is_merged
        || json.get("merged").and_then(Value::as_bool).unwrap_or(false)
        || text("mergedAt").is_some();
    let review_token = text("reviewDecision").map(str::to_ascii_uppercase);
    let review = review_token.as_deref().and_then(ReviewDecision::from_token);
    let merge = text("mergeStateStatus").map(str::to_ascii_uppercase);
    let checks = checks(json.get("statusCheckRollup"));
    let failing = checks.as_ref().is_some_and(|c| c.failed > 0);
    let settled = checks
        .as_ref()
        .is_none_or(|c| c.failed == 0 && c.pending == 0);
    let conflict = merge.as_deref() == Some("DIRTY");
    let changes_requested = review == Some(ReviewDecision::Changes);
    // The second axis, reported beside the state: any of the three blockers
    // GitHub knows about, in no particular order — the reasons below name them.
    let blocked = conflict || failing || changes_requested;
    // The lifecycle, with no blocker in the ladder: a draft is a draft whether
    // it conflicts or not, and a blocked non-draft is still OPEN/READY/… —
    // `blocked` carries what stands in the way.
    //
    // A TERMINAL state wins over `isDraft`: `gh` keeps reporting `isDraft: true`
    // on a PR that was closed while still a draft, and a closed PR is closed —
    // not work in progress somebody is still writing.
    let state = if merged {
        MERGED
    } else if !is_open {
        CLOSED
    } else if draft {
        DRAFT
    } else if settled && merge.as_deref() == Some("CLEAN") {
        READY
    } else if review == Some(ReviewDecision::Approved) {
        APPROVED
    } else {
        OPEN
    };
    let mut parts = Vec::new();
    // A bare state word never said WHAT is in the way, and `merge dirty` is
    // GitHub jargon three different blockers had to share. The words come in
    // the UI's language, in the owner's precedence (conflict first: it blocks
    // the merge outright), right after the state word.
    //
    // A terminal link lists none: merged is merged, whatever GitHub still says
    // about its merge state. The `blocked` AXIS stays exactly as GitHub
    // reported it — the two surfaces that decide how to show a terminal link
    // are the line here and the frontend's dot, not a rewritten observation.
    let terminal = is_terminal(state);
    let reasons = blocked && !terminal;
    let mut blockers = Vec::new();
    if reasons {
        for (hit, reason) in [
            (conflict, BLOCKER_WORDS[0]),
            (failing, BLOCKER_WORDS[1]),
            (changes_requested, BLOCKER_WORDS[2]),
        ] {
            if hit {
                parts.push(reason.to_owned());
                blockers.push(reason);
            }
        }
    }
    // A token that only restates a blocker is gone; one that carries something
    // the blocker does not (`merge behind`, `merge clean`, an approval) stays.
    // A TERMINAL link drops the blocker tokens too, not just the words: a
    // `merge dirty` or a `review changes requested` on a merged PR would be a
    // reason nobody can act on, printed in GitHub's jargon.
    if let Some(merge) = merge.filter(|_| !conflict) {
        parts.push(format!("merge {}", merge.to_ascii_lowercase()));
    }
    if let Some(review) = review_token
        .filter(|review| !review.is_empty())
        .filter(|_| !changes_requested)
    {
        parts.push(format!(
            "review {}",
            review.to_ascii_lowercase().replace('_', " ")
        ));
    }
    // The check rollup is data on a live link; on a terminal one a rollup with
    // any failure would be the last blocker still talking, so a terminal line
    // drops it whenever something failed (a clean or pending rollup still
    // prints).
    if let Some(checks) = checks.filter(|_| !(terminal && failing)) {
        parts.push(checks.label());
    }
    if let Some(head) = text("headRefOid").and_then(short_sha) {
        parts.push(format!("head {head}"));
    }
    let title = text("title")
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_owned);
    let mut status = LinkStatus::new(state, parts, title);
    // The state and the blocker are reported together: the frontend shows the
    // combination, it never has to infer one from the other.
    status.blocked = blocked;
    status.blockers = blockers;
    status.head = text("headRefOid")
        .map(str::trim)
        .filter(|head| !head.is_empty())
        .map(str::to_owned);
    // The diff size is DATA, not another line: `detail`/`state_line` stay what
    // they were, and the popover draws `+N / −M · K 个文件` from these three.
    // `0` is a real answer here (`as_u64`), a missing field is not.
    let count = |name: &str| json.get(name).and_then(Value::as_u64);
    status.additions = count("additions");
    status.deletions = count("deletions");
    status.changed_files = count("changedFiles");
    // The failing names are the popover's `检查失败 …` row AND the watcher's
    // baseline half: one list, so the chip cannot name a check the watcher
    // would not report.
    let names = failing_names(json.get("statusCheckRollup"));
    status.failing = names.clone();
    status.watch = Some(WatchBaseline {
        terminal: if merged {
            Some("merged")
        } else if !is_open {
            Some("closed")
        } else {
            None
        },
        failing: names,
        review,
        // The threads are a SECOND, staged read this mapping never sees: the
        // caller that makes it fills the baseline's half in with the count.
        unresolved: None,
        unresolved_capped: false,
    });
    status
}

/// An issue has a state and a title — no merge, checks, or review — so it can
/// only be OPEN (in flight) or CLOSED; anything else is `unknown`.
fn issue_status(json: &Value) -> LinkStatus {
    let state = match json.get("state").and_then(Value::as_str) {
        Some(state) if state.eq_ignore_ascii_case("open") => OPEN,
        Some(state) if state.eq_ignore_ascii_case("closed") => CLOSED,
        _ => return LinkStatus::unknown(),
    };
    let title = json
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_owned);
    let mut status = LinkStatus::new(state, Vec::new(), title);
    status.watch = Some(WatchBaseline {
        terminal: (state == CLOSED).then_some("closed"),
        failing: Vec::new(),
        review: None,
        // An issue has no review threads: nothing to read, nothing claimed.
        unresolved: None,
        unresolved_capped: false,
    });
    status
}

/// Map ONE `gh api repos/{owner}/{repo}/stacks/{N}` document.
///
/// A stack is a chain of pull requests: `pull_requests` is ALREADY in layer
/// order (bottom → top), and each entry carries the three fields a layer's
/// state needs — `state`, `draft`, `merged_at`. That is the whole observation,
/// by design: one stack read is one `gh` call, so nothing here claims checks,
/// a review decision or a mergeability it never read.
///
/// The stack's own `state` is the chip's dot, and it is decided WITHOUT
/// guessing:
///  - every layer merged → `merged`;
///  - every layer closed without merging → `closed`;
///  - the stack document says `open: false`, so nothing in it can move any
///    more → `closed` (a real stack can end with one merged layer and one
///    closed one, which is neither of the two cases above);
///  - otherwise the BOTTOM-most layer that has not landed decides, whatever has
///    already landed below it: `draft` when that layer is a draft (nothing
///    above it can merge first), `open` when it is not. One layer answers for
///    both the dot and the detail row, so a stack whose visible bottom layer is
///    `#2 草稿` can never be painted `进行中`.
///
/// `blocked` is the second axis and has exactly one meaning here: a layer was
/// CLOSED without being merged ([`LAYER_CLOSED`]), so the stack can never land
/// as stacked. Conflicts, failing checks and reviews are not readable from
/// this document, so they are never invented.
///
/// A document this cannot read — no `pull_requests` array, an entry without a
/// boolean `draft`, a state token GitHub does not use — is `unknown`, never a
/// guess.
fn stack_status(json: &Value) -> LinkStatus {
    let layers = match stack_layers(json) {
        Some(layers) if !layers.is_empty() => layers,
        _ => return LinkStatus::unknown(),
    };
    let open = json.get("open").and_then(Value::as_bool);
    let count = |state: &str| layers.iter().filter(|l| l.state == state).count();
    let merged = count(MERGED);
    let closed = count(CLOSED);
    let drafts = count(DRAFT);
    // Two ways to be `closed` and one to be `merged`: every layer closed
    // WITHOUT merging is closed, and so is a stack the document itself says is
    // no longer open — a real stack can end with one merged layer and one
    // closed one (cli/cli#13956), which is neither of the other two cases.
    // All-merged wins over the stack's own flag: GitHub reports `open: false`
    // for a fully landed stack too.
    // The bottom-most layer that has not landed is what happens next: nothing
    // above it can merge first. The DOT and the LINE read this ONE layer, so a
    // stack can never be painted `open` while its own detail row says the
    // bottom layer is still a draft.
    let bottom = layers.iter().find(|layer| !is_terminal(layer.state));
    let state = if merged == layers.len() {
        MERGED
    } else if closed == layers.len() || open == Some(false) {
        CLOSED
    } else if bottom.is_some_and(|layer| layer.state == DRAFT) {
        DRAFT
    } else {
        OPEN
    };
    let layer_closed = closed > 0;
    let terminal = is_terminal(state);
    let mut parts = Vec::new();
    let mut blockers = Vec::new();
    // A terminal stack lists no reason, exactly like a terminal PR: a closed
    // stack is not asking anyone to act. The `blocked` AXIS keeps what the
    // document said.
    if layer_closed && !terminal {
        parts.push(LAYER_CLOSED.to_owned());
        blockers.push(LAYER_CLOSED);
    }
    parts.push(format!("{} 层", layers.len()));
    if merged > 0 {
        parts.push(format!("{merged} 已合并"));
    }
    if drafts > 0 {
        parts.push(format!("{drafts} 草稿"));
    }
    // The SAME layer the state above was read from; a fully landed stack has
    // none to name.
    if let Some(bottom) = bottom {
        parts.push(format!("底层 #{} {}", bottom.number, word(bottom.state)));
    }
    // No title: a stack has no title of its own (its layers do), and inventing
    // one from the bottom PR would name the wrong object.
    let mut status = LinkStatus::new(state, parts, None);
    status.blocked = layer_closed;
    status.blockers = blockers;
    status.layers = Some(layers);
    status
}

/// One trimmed, non-empty string field of a layer, or `None`. A field that is
/// absent, not a string, or blank is NOT READ, which is never the same claim as
/// an empty value.
fn text(value: &Value, name: &str) -> Option<String> {
    value
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// The layers of one stack document, bottom → top. `None` is a document this
/// cannot read: a missing or non-array `pull_requests`, an entry without a
/// numeric `number`, one whose `state` is not a pull request token or whose
/// `draft` is not a boolean, or one whose `merged_at` is neither an explicit
/// `null` nor an RFC 3339 timestamp (a bare "not-a-date" is NOT a merge time) —
/// an unread layer makes the whole stack `unknown`, never
/// `closed`-and-not-merged and never `merged`.
fn stack_layers(json: &Value) -> Option<Vec<StackLayer>> {
    let mut layers = Vec::new();
    for entry in json.get("pull_requests")?.as_array()? {
        let number = entry.get("number")?.as_u64()?;
        // The STATE is validated FIRST and on its own: a token GitHub does not
        // use for a pull request (`locked`, `draft`, an empty string) makes the
        // layer unreadable whatever its other fields say, so no other field can
        // steer the classification past it.
        let open = match entry.get("state")?.as_str()? {
            state if state.eq_ignore_ascii_case("open") => true,
            state if state.eq_ignore_ascii_case("closed") => false,
            _ => return None,
        };
        // `merged_at` is the ONLY merge signal REST gives a layer — a merged PR
        // reports `state: "closed"` — so it is read as a THREE-valued answer,
        // never as `unwrap_or(false)`: an explicit `null` means "not merged"
        // (which is what makes a closed layer a blocker), a real RFC 3339
        // timestamp means merged, and a field that is missing, blank, or NOT
        // parseable as that timestamp is NOT READ — any non-blank string is not
        // a merge time (the same `DateTime::parse_from_rfc3339` the watcher
        // reads GitHub's `created_at` with). One unreadable layer makes the
        // whole stack `unknown` rather than claiming a merge nobody saw — or a
        // close nobody can confirm.
        let merged = match entry.get("merged_at") {
            Some(Value::Null) => false,
            Some(Value::String(at)) if DateTime::parse_from_rfc3339(at.trim()).is_ok() => true,
            _ => return None,
        };
        if open && merged {
            // An OPEN layer that also carries a merge time is a document that
            // contradicts itself: whichever half were believed, the other is
            // wrong.
            return None;
        }
        let draft = entry.get("draft")?.as_bool()?;
        let state = if merged {
            MERGED
        } else if !open {
            CLOSED
        } else if draft {
            DRAFT
        } else {
            OPEN
        };
        layers.push(StackLayer {
            number,
            state,
            draft,
            // Both come from the SAME document — `title` and `head.ref` are on
            // every `pull_requests` entry — so carrying them costs no extra
            // read. The chip does not render them; a popover or a tool can.
            title: text(entry, "title"),
            head_ref: entry.get("head").and_then(|head| text(head, "ref")),
        });
    }
    Some(layers)
}

/// The check rollup, bucketed.
struct Checks {
    good: u32,
    failed: u32,
    pending: u32,
}

impl Checks {
    /// `3✓/1✗/1 pending`, `3✓/1✗`, or `no checks`.
    fn label(&self) -> String {
        if self.good + self.failed + self.pending == 0 {
            return "no checks".into();
        }
        let mut counts = Vec::new();
        for (count, suffix) in [(self.good, "✓"), (self.failed, "✗")] {
            if count > 0 {
                counts.push(format!("{count}{suffix}"));
            }
        }
        if self.pending > 0 {
            counts.push(format!("{} pending", self.pending));
        }
        format!("checks {}", counts.join("/"))
    }
}

/// `None` when the field itself is absent: that is not the same as "no
/// checks", and it keeps the PR away from green.
fn checks(rollup: Option<&Value>) -> Option<Checks> {
    let mut checks = Checks {
        good: 0,
        failed: 0,
        pending: 0,
    };
    for item in rollup?.as_array()? {
        match bucket(item) {
            Bucket::Good => checks.good += 1,
            Bucket::Failed => checks.failed += 1,
            Bucket::Pending => checks.pending += 1,
        }
    }
    Some(checks)
}

enum Bucket {
    Good,
    Failed,
    Pending,
}

/// The names of currently failing checks in a `statusCheckRollup`, in API
/// order and de-duplicated. This is the baseline half the chip cache shares
/// with the PR watcher.
fn failing_names(rollup: Option<&Value>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for item in rollup.and_then(Value::as_array).into_iter().flatten() {
        if !matches!(bucket(item), Bucket::Failed) {
            continue;
        }
        let name = if item
            .get("__typename")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("StatusContext"))
        {
            item.get("context").and_then(Value::as_str)
        } else {
            item.get("name").and_then(Value::as_str)
        };
        if let Some(name) = name.filter(|name| !name.is_empty())
            && !names.iter().any(|seen| seen == name)
        {
            names.push(name.to_owned());
        }
    }
    names
}

/// `statusCheckRollup` mixes `CheckRun` (`status` + `conclusion`) with
/// `StatusContext` (`state`). Anything unrecognised counts as pending: it is
/// not a green result, and claiming green is the one thing this must not do.
///
/// A `CANCELLED` or `STALE` run is a run that did NOT FINISH — the usual cause
/// is a later run of the same check superseding it — so it is completed and
/// not blocking, never `Failed`: a rollup whose only red node is a superseded
/// run must not paint the chip orange nor enter the watcher's baseline
/// (`greptimeteam/greptimedb#10721`: one CANCELLED `Semantic PR title` next to
/// three SUCCESS ones).
fn bucket(item: &Value) -> Bucket {
    let text = |name: &str| {
        item.get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_uppercase()
    };
    if text("__typename") == "STATUSCONTEXT" {
        return match text("state").as_str() {
            "SUCCESS" => Bucket::Good,
            "ERROR" | "FAILURE" => Bucket::Failed,
            _ => Bucket::Pending,
        };
    }
    if text("status") != "COMPLETED" {
        return Bucket::Pending;
    }
    match text("conclusion").as_str() {
        // CANCELLED/STALE are the "did not finish, superseded" conclusions:
        // completed and not blocking, the same bucket as a green run.
        "SUCCESS" | "NEUTRAL" | "SKIPPED" | "CANCELLED" | "STALE" => Bucket::Good,
        "FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE" => Bucket::Failed,
        _ => Bucket::Pending,
    }
}

/// The 7 characters a human compares against `git log --oneline`.
fn short_sha(sha: &str) -> Option<String> {
    let sha = sha.trim();
    (!sha.is_empty()).then(|| sha.chars().take(7).collect())
}

/// How old one stored observation is. ONE rule for every reader: a chip and
/// the sidebar row beside it describe the same cache entry, so they must not
/// be able to disagree about its age by a second or by a rounding step.
fn known_age(fetched_at: Instant, now: Instant) -> u64 {
    now.saturating_duration_since(fetched_at).as_secs()
}

/// One in-flight manual fetch gate: the serializing turn guard IS the mutex,
/// and its value records ONLY the completion of a manual read that ran under
/// THIS same gate, so a waiter coalesces on that exact answer. The single
/// `Arc<Mutex>` is both the gate's identity (its `strong_count` decides
/// abandoned map entries) and the turn lock; an owned guard keeps the same
/// allocation alive while the turn is held.
type ManualCompletion = Option<(Instant, LinkStatus)>;
type Gate = Arc<tokio::sync::Mutex<ManualCompletion>>;

async fn lock_gate(gate: &Gate) -> tokio::sync::OwnedMutexGuard<ManualCompletion> {
    gate.clone().lock_owned().await
}

/// The manual result completed STRICTLY after the caller began, if any.
fn manual_completion_after(state: &ManualCompletion, begun: Instant) -> Option<LinkStatus> {
    state
        .as_ref()
        .filter(|(completed_at, _)| *completed_at > begun)
        .map(|(_, status)| status.clone())
}

fn record_manual_completion(
    state: &mut ManualCompletion,
    completed_at: Instant,
    status: &LinkStatus,
) {
    // The caller holds the gate's turn exclusively: the latest completion
    // simply replaces the value, with no competing recorder to order against.
    *state = Some((completed_at, status.clone()));
}

/// A recorded manual completion is reusable ONLY while it still describes
/// the cache: a newer observation makes reusing it a regression, so the
/// waiter must take its own fresh full read instead.
fn reusable_manual_completion(
    cache: &StatusCache,
    key: &str,
    state: &ManualCompletion,
    begun: Instant,
) -> Option<LinkStatus> {
    let status = manual_completion_after(state, begun)?;
    match cache.latest(key) {
        Some(current) if current != status => None,
        _ => Some(status),
    }
}

/// One link's gate held by a manual batch while it fetches/writes that link.
struct HeldGate {
    key: String,
    turn: tokio::sync::OwnedMutexGuard<ManualCompletion>,
}

impl HeldGate {
    fn reusable_completion(&self, cache: &StatusCache, begun: Instant) -> Option<LinkStatus> {
        reusable_manual_completion(cache, &self.key, &self.turn, begun)
    }

    fn record_manual_completion(&mut self, completed_at: Instant, status: &LinkStatus) {
        record_manual_completion(&mut self.turn, completed_at, status);
    }
}

/// One cached observation. `observation_started` orders concurrent reads —
/// the read that began later is newer even when an earlier-started one lands
/// first — while `written_at` is the landing instant that drives age and
/// eviction.
#[derive(Clone)]
struct CacheEntry {
    observation_started: Instant,
    written_at: Instant,
    status: LinkStatus,
}

/// The in-memory cache. Two READINGS, one map: "may I answer from the
/// 60-second window?" ([`Self::fresh`], tool queries) and "what
/// was this link last seen to be, and how long ago?" ([`Self::last_known`] for
/// the sidebar row, [`Self::last_known_full`] for the chip's cache-only
/// read — one entry, one age, so the two cannot disagree). Nothing here
/// reaches the session store.
#[derive(Default)]
pub(crate) struct StatusCache {
    entries: Mutex<HashMap<String, CacheEntry>>,
    /// Concurrent manual refreshes of the same link share one fetch.
    in_flight: tokio::sync::Mutex<HashMap<String, Gate>>,
}

impl StatusCache {
    /// The current gate for `key`. While holding the map lock, only
    /// `strong_count == 1` entries are swept: that is a cancelled request's
    /// map-only leftover, NEVER a gate whose owned guard or waiter still
    /// holds the same allocation.
    async fn acquire_gate(&self, key: &str) -> Gate {
        let mut in_flight = self.in_flight.lock().await;
        in_flight.retain(|_, gate| Arc::strong_count(gate) > 1);
        in_flight
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
            .clone()
    }

    /// Release abandoned map entries after a request finishes or is dropped.
    /// Only `strong_count == 1` (map-only) entries go; waiters and newer
    /// generations keep their gate.
    async fn sweep_in_flight(&self) {
        self.in_flight
            .lock()
            .await
            .retain(|_, gate| Arc::strong_count(gate) > 1);
    }

    fn fresh(&self, key: &str, now: Instant) -> Option<LinkStatus> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let entry = entries.get(key)?;
        (now.saturating_duration_since(entry.written_at) < CACHE_TTL).then(|| entry.status.clone())
    }

    /// Store one DISPLAY observation directly. Test-only: production writes
    /// all go through the observation-start guard below.
    #[cfg(test)]
    fn store(&self, key: &str, now: Instant, status: LinkStatus) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        Self::put(&mut entries, key, now, now, status);
    }

    /// Store an observation only when no observation that STARTED after
    /// `started` is already cached. Ordering is by observation start, not by
    /// cache write time: a later-started read stays newer even if an
    /// earlier-started one lands (writes) first. Returns whether the entry
    /// was written and the observation now standing in the cache: the written
    /// answer, or the newer one that superseded it.
    fn store_unless_superseded(
        &self,
        key: &str,
        started: Instant,
        written_at: Instant,
        status: LinkStatus,
    ) -> (bool, LinkStatus) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(entry) = entries.get(key)
            && entry.observation_started > started
        {
            return (false, entry.status.clone());
        }
        Self::put(&mut entries, key, started, written_at, status.clone());
        (true, status)
    }

    /// Store a successful detail read. Its MAIN status is ordered from
    /// `detail_started`, which can beat an auto observation that landed while
    /// a sibling target waited. The batch snapshot's thread floor is only
    /// backfilled when no observation newer than `batch_started` is cached,
    /// and the check, merge and put happen under one lock so a concurrent
    /// write cannot slip between the decision and the commit.
    fn store_detail_unless_superseded(
        &self,
        key: &str,
        batch_started: Instant,
        detail_started: Instant,
        written_at: Instant,
        snapshot: &LinkStatus,
        detail: LinkStatus,
    ) -> (bool, LinkStatus) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(entry) = entries.get(key)
            && entry.observation_started > detail_started
        {
            return (false, entry.status.clone());
        }
        let allow_batch_threads = entries
            .get(key)
            .is_none_or(|entry| entry.observation_started <= batch_started);
        let status = merge_overflow_detail(snapshot, detail, allow_batch_threads);
        Self::put(
            &mut entries,
            key,
            detail_started,
            written_at,
            status.clone(),
        );
        (true, status)
    }

    /// The observation currently cached for `key`, without any freshness
    /// check. Used to reconcile a returned manual answer with a newer
    /// observation that landed while other links were still waiting.
    fn latest(&self, key: &str) -> Option<LinkStatus> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        entries.get(key).map(|entry| entry.status.clone())
    }

    fn put(
        entries: &mut HashMap<String, CacheEntry>,
        key: &str,
        observation_started: Instant,
        written_at: Instant,
        status: LinkStatus,
    ) {
        entries.insert(
            key.to_owned(),
            CacheEntry {
                observation_started,
                written_at,
                status,
            },
        );
        // An expired window still has a READER (the sidebar's last known
        // state), so it is NOT dropped on time any more. What bounds the map
        // is a capacity: past `MAX_KNOWN` the oldest observation goes. That
        // (and `forget`, and a restart) is the whole list of ways an
        // observation disappears — `None` from `last_known` never means
        // "nobody ever looked".
        while entries.len() > MAX_KNOWN {
            let oldest = entries
                .iter()
                .min_by_key(|(_, entry)| entry.written_at)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(key) => {
                    entries.remove(&key);
                }
                None => break,
            }
        }
    }

    /// The LAST KNOWN observation of one link, however old, with how long ago
    /// it was taken. This is explicitly NOT a freshness check: the answer may
    /// be hours old, so every caller must carry the age to the reader (the
    /// sidebar prints "· 3 分钟前", or "上次观测 · N 分钟前" past five
    /// minutes). A caller that needs "may I answer from cache?" uses
    /// [`Self::fresh`] instead.
    ///
    /// `None` is "this map holds no entry right now" — evicted by
    /// [`MAX_KNOWN`], dropped by [`Self::forget`] (possibly from another
    /// session's removal of the same URL), or never seen by this process
    /// since it started. It is not a statement about the link itself.
    /// The last observation as a whole [`LastKnown`]: one lock, one entry, so
    /// the two axes a row paints and the words it explains them with can never
    /// come from different answers.
    fn last_known(&self, key: &str, now: Instant) -> Option<LastKnown> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let entry = entries.get(key)?;
        Some(LastKnown {
            state: entry.status.state,
            blocked: entry.status.blocked,
            blockers: entry.status.blockers.clone(),
            age_secs: known_age(entry.written_at, now),
        })
    }

    /// The WHOLE last known observation of one link with its age: the same
    /// entry, and the same age rule, as [`Self::last_known`]. The chip's
    /// cache-only read needs the detail line, the failing checks and the
    /// counts as well as the colour, and it must not quote a different age
    /// than the sidebar row beside it quotes for the same link — so both
    /// readers come through here rather than keeping two clocks.
    ///
    /// Like [`Self::last_known`], `None` is "no entry in this process right
    /// now", never a claim about the link.
    fn last_known_full(&self, key: &str, now: Instant) -> Option<(LinkStatus, u64)> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let entry = entries.get(key)?;
        Some((entry.status.clone(), known_age(entry.written_at, now)))
    }

    fn forget(&self, key: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(key);
    }

    /// The stored entry even when it is older than the chip window, for the
    /// test seams that need the stored instant.
    #[cfg(test)]
    fn stamped(&self, key: &str) -> Option<(Instant, LinkStatus)> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        entries
            .get(key)
            .map(|entry| (entry.written_at, entry.status.clone()))
    }
}

/// The ADD-TIME observation of one link in one session: the only source of a
/// watcher's silent baseline. It is captured once, when that session adds the
/// link, and never replaced by a later display refresh — a refresh moves the
/// chip, and if it could move this too, a failure that landed between the add
/// and the watcher's first poll would silently become the baseline and never
/// be reported. Process-local; bounded by a TTL.
///
/// The entry is published when the ADD happens, before the row it describes
/// exists and before the `gh` observation does, and the observation fills it
/// in. That ordering is the point: a watcher that scans while the observation
/// is still in flight finds the reservation and waits for it (see
/// [`AddWait::resolve`]) instead of taking its own, later read as the baseline
/// — which is how a close right after an add used to vanish.
#[derive(Default)]
struct AddBaselines {
    entries: Mutex<HashMap<Added, AddPending>>,
    /// The links THIS SESSION unlinked since its watcher last picked them up.
    /// A watch (or a terminal marker) recorded before that describes a link
    /// that no longer exists, so it must re-baseline from a fresh add rather
    /// than compare against state it can no longer vouch for. A token is
    /// consumed when the new watch is built and dropped when the link is gone
    /// for good, so a long-running server keeps one per LIVE re-add at most.
    ///
    /// Keyed by session AND link, never by the link alone: a link is one
    /// session's row, and a process-wide marker would make one session's
    /// unlink re-baseline every other session watching the same pull request —
    /// silently swallowing a change nobody asked that session to forget.
    removed: Mutex<HashSet<Added>>,
}

/// One announced add whose observation the watcher has not claimed yet.
struct AddPending {
    /// When the row was published: the watcher's baseline boundary.
    at: DateTime<Utc>,
    /// When this entry was published, which is what bounds its lifetime —
    /// `at` is the caller's add instant and nothing says it is "now".
    announced: DateTime<Utc>,
    /// The observation, once the add answers.
    answer: tokio::sync::watch::Receiver<Option<LinkStatus>>,
}

/// One claimed, not-yet-answered add-time observation. The claim itself never
/// blocks: the watcher polls the links that are ready first and only then
/// waits for this one, bounded by ITS OWN deadline (the add's instant plus
/// [`BASELINE_WAIT`]), so a stalled add cannot hold up a link that was already
/// being watched.
pub(crate) struct AddWait {
    at: DateTime<Utc>,
    announced: DateTime<Utc>,
    answer: tokio::sync::watch::Receiver<Option<LinkStatus>>,
}

impl AddWait {
    /// Wait for the add-time observation, for no longer than this add's own
    /// remaining deadline. `None` means there is no baseline: the add failed,
    /// the observation never arrived, or it was never an observation at all —
    /// the watcher then takes its OWN silent read, at the moment it sees the
    /// link.
    pub(crate) async fn resolve(self) -> Option<(DateTime<Utc>, LinkStatus)> {
        let deadline = self.announced + chrono::TimeDelta::seconds(BASELINE_WAIT.as_secs() as i64);
        let limit = deadline
            .signed_duration_since(Utc::now())
            .to_std()
            .unwrap_or_default();
        let status = wait_for_add(self.answer, limit).await?;
        (status.watch.is_some()).then_some((self.at, status))
    }
}

/// One link ADDED in one session. Two sessions adding the same link keep
/// their own baselines: each was observed at its own add instant.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Added {
    session: String,
    link: String,
}

impl Added {
    fn new(session: &str, link: &str) -> Self {
        Self {
            session: session.to_owned(),
            link: link.to_owned(),
        }
    }
}

/// How long one add-time baseline survives. The watcher needs it from the add
/// until its first poll (one cadence), so an hour is generous; keeping every
/// baseline forever would grow with every link this process ever saw.
#[cfg(test)]
const BASELINE_TTL: chrono::TimeDelta = chrono::TimeDelta::minutes(60);

/// How long the watcher waits for an add-time observation that is still in
/// flight. Past it the link is baselined by the watcher's own read: a `gh`
/// call that never answers must not freeze a whole session's watcher.
const BASELINE_WAIT: Duration = Duration::from_secs(30);

impl AddBaselines {
    /// Publish one PENDING add and hand back the channel the prewarm fills.
    /// The entry exists before the observation does, so an add whose `gh`
    /// call is still running is never mistaken for a link the watcher has
    /// simply never seen.
    #[cfg(test)]
    fn announce(&self, session: &str, key: &str) -> tokio::sync::watch::Sender<Option<LinkStatus>> {
        self.announce_at(session, key, Utc::now())
    }

    #[cfg(test)]
    fn announce_at(
        &self,
        session: &str,
        key: &str,
        at: DateTime<Utc>,
    ) -> tokio::sync::watch::Sender<Option<LinkStatus>> {
        let now = Utc::now();
        let (answer, pending) = tokio::sync::watch::channel(None);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // A link whose session ended or whose add is long past leaves an
        // entry nobody can use.
        entries.retain(|_, added| now.signed_duration_since(added.announced) < BASELINE_TTL);
        entries.insert(
            Added::new(session, key),
            AddPending {
                at,
                announced: now,
                answer: pending,
            },
        );
        answer
    }

    /// Consume one add's baseline. `None` when this session never announced
    /// the link (a restart, whose rows all predate the watcher), when the
    /// observation did not land within [`BASELINE_WAIT`], or when the add
    /// itself failed: the watcher then takes its OWN silent read as the
    /// baseline, at the moment it sees the link.
    fn claim(&self, session: &str, key: &str) -> Option<AddWait> {
        let added = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&Added::new(session, key))?;
        Some(AddWait {
            at: added.at,
            announced: added.announced,
            answer: added.answer,
        })
    }

    fn unlinked(&self, session: &str, key: &str) -> bool {
        self.removed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains(&Added::new(session, key))
    }

    fn consume(&self, session: &str, key: &str) {
        self.removed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&Added::new(session, key));
    }

    /// Drop every lifetime token whose link this session no longer has: a
    /// removal that never became a re-add left a watch that is already gone,
    /// so its token must go with it.
    fn retain(&self, session: &str, live: &HashSet<&str>) {
        self.removed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retain(|added| added.session != session || live.contains(added.link.as_str()));
    }

    /// A removal invalidates everything THIS SESSION's link owned: the
    /// pending add (it can never seed a re-add) and every watch seeded before
    /// it (the token marks a lifetime that ended). Another session's link to
    /// the same object is a different row, a different add, and a different
    /// lifetime, so it keeps its baseline.
    fn forget(&self, session: &str, key: &str) {
        self.removed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(Added::new(session, key));
        self.entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retain(|added, _| !(added.session == session && added.link == key));
    }
}

/// Wait, bounded, for one add-time observation. A closed channel means the
/// add went away without answering — a failed add, not a baseline.
async fn wait_for_add(
    mut answer: tokio::sync::watch::Receiver<Option<LinkStatus>>,
    limit: Duration,
) -> Option<LinkStatus> {
    if let Some(status) = (*answer.borrow()).clone() {
        return Some(status);
    }
    let arrived = async {
        loop {
            if answer.changed().await.is_err() {
                return None;
            }
            if let Some(status) = (*answer.borrow()).clone() {
                return Some(status);
            }
        }
    };
    tokio::time::timeout(limit, arrived).await.ok().flatten()
}

fn baselines() -> &'static AddBaselines {
    static BASELINES: OnceLock<AddBaselines> = OnceLock::new();
    BASELINES.get_or_init(AddBaselines::default)
}

/// The process-wide cache: one window per link, shared by every session and
/// every frontend of this server.
pub(crate) fn cache() -> &'static StatusCache {
    static CACHE: OnceLock<StatusCache> = OnceLock::new();
    CACHE.get_or_init(StatusCache::default)
}

/// A cached observation without a fetch. `None` means "we did not look";
/// `Some(unknown)` means the observation was attempted and failed.
pub(crate) fn cached(target: &Target) -> Option<LinkStatus> {
    cache().fresh(target.key(), Instant::now())
}

/// The state token for one stored link, only when a FRESH observation exists.
/// Plain links (and non-GitHub URLs) have no target and therefore no status.
/// A list that paints the last known colour wants [`last_known_state`]; this
/// one is the chip's "may I answer without asking `gh`?" question.
///
/// Test-only shorthand since the `link_ref` tool needs the blocker words as
/// well as the token: production reads [`cached_status`] and takes both axes
/// from ONE entry.
#[cfg(test)]
pub(crate) fn cached_state(kind: &str, url: &str) -> Option<&'static str> {
    cached_status(kind, url).map(|status| status.state)
}

/// The whole FRESH observation for one stored link — the state token, the
/// blocker words and the names of the failing checks. Same window and same
/// `None` as [`cached_state`]; the `link_ref` tool prints the blockers beside
/// the state word, so it needs more than the token.
pub(crate) fn cached_status(kind: &str, url: &str) -> Option<LinkStatus> {
    let target = target(kind, url)?;
    cached(&target)
}

/// The LAST KNOWN state of one stored link and how many seconds ago it was
/// observed — for the session list, which paints the sidebar's dot.
///
/// This is the last observation, so it MAY be stale: the state outlives the
/// [`CACHE_TTL`] chip window instead of degrading to the muted `unknown` ring
/// 60 s after the link was last checked. The age is therefore not optional
/// decoration — every caller MUST carry it to the reader (the sidebar prints
/// "· 3 分钟前" past a minute), and a surface that cannot show an age must
/// use [`cached`]/[`cached_state`] instead.
///
/// `None` means "this process is not holding an observation for this link
/// right now", which is NOT the same claim as "nobody ever looked": a link
/// this process DID observe answers `None` after the entry was evicted by
/// [`MAX_KNOWN`], after a restart, or after another session's
/// [`forget`] dropped the same URL (the cache is one entry per link, shared
/// by every session). The sidebar paints its empty ring for `None`; that ring
/// has always meant "no state to show", never "this link is unknown upstream".
/// The same observation carries BOTH axes AND the words behind them, because
/// the sidebar row paints the same combination the chip does: the state, the
/// ring, and — in its tooltip — the reasons. All of it comes back as ONE
/// [`LastKnown`], so a row can never pair a fresh state with an older reason.
pub(crate) fn last_known_state(kind: &str, url: &str) -> Option<LastKnown> {
    let target = target(kind, url)?;
    cache().last_known(target.key(), Instant::now())
}

/// One link's last observation, as the session list needs it.
///
/// It is a value rather than a tuple because the row paints three things that
/// MUST agree — the state dot, the blocker ring and the reason words in its
/// tooltip — plus the age that says how old all of it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LastKnown {
    /// The lifecycle token ([`DRAFT`], [`OPEN`], …).
    pub state: &'static str,
    /// Whether THIS observation was blocked (a conflict, a failing check, or a
    /// review asking for changes).
    pub blocked: bool,
    /// The blocker words this observation actually hit, in [`BLOCKER_WORDS`]
    /// order — the SAME list the state line and the `link_ref` tool print.
    /// Empty when nothing is blocked, and always empty for a terminal link.
    pub blockers: Vec<&'static str>,
    /// Seconds since the observation was made, at the moment it was read.
    pub age_secs: u64,
}

/// The same last known observation as [`last_known_state`], but WHOLE: the
/// detail line, the failing checks, the diff size and the unresolved count as
/// well as the state token, plus the identical age.
///
/// This is the chip's cache-only read. It exists because the chip and the
/// sidebar must describe ONE fact: a frontend that asked only
/// [`last_known_state`] could repaint the dot while its popover still showed
/// the previous state word, checks and comment count — the same two-truths bug
/// one layer down. Nothing here asks `gh`.
pub(crate) fn last_known_status(kind: &str, url: &str) -> Option<(LinkStatus, u64)> {
    let target = target(kind, url)?;
    cache().last_known_full(target.key(), Instant::now())
}

/// The wire token for a watch that gave up: the cache-only read reports it
/// next to the (possibly stale) `state` it is refusing to present as live.
pub(crate) const WATCHING_STOPPED: &str = "stopped";

/// Why this link's WATCHER stopped polling it, in words; `None` while it is
/// still watched (or was never watched). A pure memory read, exactly like
/// [`last_known_status`] — no `gh`.
pub(crate) fn watch_stopped(kind: &str, url: &str) -> Option<&'static str> {
    let target = target(kind, url)?;
    crate::ref_watch::stopped_reason(target.key())
}

/// Claim the add-time baseline of one link in one session WITHOUT waiting for
/// it, so the watcher can poll the links that are ready first and wait for
/// this one during that link's own turn. `None` means this session never
/// announced the link — a row that predates the watcher, i.e. a restart — and
/// the watcher then takes its own silent read at the moment it first sees the
/// link. Used by the PR watcher only; the chip cache TTL does not apply, and
/// a DISPLAY refresh writes the chip cache, never this.
pub(crate) fn claim_add(session: &str, target: &Target) -> Option<AddWait> {
    baselines().claim(session, target.key())
}

/// [`claim_add`] and its bounded wait in one step: the add-time baseline, when
/// the add answered within its own deadline. The watcher claims and waits
/// separately (see `ref_watch::Watcher::poll`); this is the one-step form the
/// tests use.
#[cfg(test)]
pub(crate) async fn take_add(
    session: &str,
    target: &Target,
) -> Option<(DateTime<Utc>, LinkStatus)> {
    claim_add(session, target)?.resolve().await
}

/// Whether THIS SESSION unlinked this link since its watch was seeded. A watch
/// (or a terminal marker) recorded before that describes a lifetime that
/// ended, so it must re-baseline from a fresh add rather than compare against
/// state it can no longer vouch for. `key` is the link's stored URL.
pub(crate) fn unlinked(session: &str, key: &str) -> bool {
    baselines().unlinked(session, key)
}

/// Consume a lifetime token: the link is back, and a watch has been rebuilt
/// from its new add.
pub(crate) fn consume_unlink(session: &str, key: &str) {
    baselines().consume(session, key)
}

/// Keep only the lifetime tokens of links this session still has.
pub(crate) fn retain_unlinks(session: &str, live: &HashSet<&str>) {
    baselines().retain(session, live)
}

/// Drop every cached observation for one link in one session (removal). The
/// add-time baseline goes with it: it belongs to the lifetime that just ended,
/// so a re-add must establish its own. A lifetime token is left in its place,
/// which is how that session's running watcher learns that the baseline it
/// holds no longer describes a live link.
///
/// The chip cache is process-wide (one link, one observation) and is cleared
/// for everyone; only the LIFETIME below is per session, because only the
/// lifetime describes one session's row.
pub(crate) fn forget(session: &str, kind: &str, url: &str) {
    // The caller names the link however they like (`#discussion` fragment, a
    // differently-cased owner); the entry it has to drop is the canonical
    // one, exactly like the add that created it.
    let canonical = crate::session_store::canonical_ref_url(url).unwrap_or_else(|_| url.to_owned());
    let Some(target) = target(kind, &canonical) else {
        return;
    };
    cache().forget(target.key());
    baselines().forget(session, target.key());
}

/// Status for one link at `now`: a fresh entry is reused, otherwise exactly
/// one `gh` call happens and its result — success OR failure — is cached, so
/// neither a burst of clients nor a rate-limited repository becomes a
/// fan-out storm. Concurrent callers for the same link wait for that one
/// call instead of starting their own.
#[cfg(test)]
pub(crate) async fn status(cache: &StatusCache, target: &Target, now: Instant) -> LinkStatus {
    // A watch that gave up on this link knows its reads can never be whole.
    // The chip has to say so: the `UNKNOWN` of a failed read would claim the
    // link was merely never observed, and asking GitHub again could only
    // repeat a read that cannot succeed.
    if let Some(detail) = crate::ref_watch::unreadable(target.key()) {
        return LinkStatus::unreadable(detail);
    }
    status_with(cache, target, now, || gh_status(target)).await
}

/// A user-requested refresh for ONE link: never answers from the existing
/// cache. Concurrent refreshes for the same link coalesce on the same gate: a
/// caller that waited for another fetch returns that just-stored answer
/// instead of issuing a second `gh` call. This is the per-link retry path and
/// the stack path, so its detailed reads stay as they are.
pub(crate) async fn refresh(cache: &StatusCache, target: &Target, now: Instant) -> LinkStatus {
    // A manual refresh is the ONE retry a stopped link gets. It leaves the
    // request where that session's watcher picks it up on its next poll: the
    // watch clears its stopped state, reads the link again, and a still
    // incomplete answer resumes the count at one instead of firing a second
    // notice. This does not wake the watcher; only a manual check does.
    crate::ref_watch::resume(target.key());
    status_force(cache, target, now, || gh_status(target)).await
}

/// Refresh a whole-table manual request's PR and issue links in 32-link
/// `gh api graphql` batches — the SAME document, response parsing and alias
/// error attribution the notification refresh uses.
///
/// The manual contract is preserved:
/// - every target's stopped watch is resumed (the one retry a manual check
///   gives it);
/// - a whole-alias/malformed/missing failure is `unknown` and IS stored,
///   unlike the notification path which keeps the last known answer and
///   writes only successes. A `reviewThreads`-only GraphQL error or missing
///   thread page keeps the main state/checks/review and leaves ONLY the
///   thread count unknown (the old staged-read rule); the notification path
///   still skips such an alias strictly;
/// - a PR whose batch answer advertised another `reviewThreads` page or
///   another check-context page is re-read through the old detailed single-PR
///   path only, so the 500-thread walk and the full check list are never
///   lost; the rest of the batch is not re-queried. If that overflow detail
///   read fails, the valid batch status with its floor/pending floor is kept;
/// - non-detail results are committed as soon as the batch document arrives,
///   before any overflow detail read can wait. A delayed detail result (and a
///   failed batch) is written only when no observation that STARTED later is
///   cached; when superseded, the newer cached answer is returned and the
///   stale result is NOT recorded as a manual completion, so a subsequent
///   waiter takes a fresh full read instead of coalescing on a regressed
///   answer;
/// - concurrent manual refreshes of a link coalesce on that link's in-flight
///   gate: the gate records the manual completion time and result under that
///   same gate. An arbitrary cache write (notification, automatic
///   first-screen/prewarm) never satisfies a manual full read. A batch
///   acquires its gates in ascending key order (one gate per distinct key),
///   never holds the map lock across an await, and sweeps only abandoned
///   map entries, so overlapping requests cannot deadlock, delete a live
///   gate, or overwrite each other;
/// - observations are ordered by the instant their read STARTED, never by
///   cache write time: a later-started observation stays newer even when an
///   earlier-started one lands first. `written_at` (`now.max(Instant::now())`)
///   remains the age/eviction stamp.
///
/// `targets` are in caller order and the returned vector is 1:1 with them.
pub(crate) async fn refresh_batch(
    cache: &StatusCache,
    targets: &[Target],
    now: Instant,
) -> Vec<LinkStatus> {
    refresh_batch_with(cache, &gh_program(), targets, now).await
}

async fn refresh_batch_with(
    cache: &StatusCache,
    program: &str,
    targets: &[Target],
    now: Instant,
) -> Vec<LinkStatus> {
    let begun = Instant::now();
    // The manual retry clears a stopped watch before the answer decides what
    // the chip claims next — batched links get the same one retry.
    for target in targets {
        crate::ref_watch::resume(target.key());
    }
    let mut statuses = vec![LinkStatus::unknown(); targets.len()];
    let mut batchable = Vec::new();
    for (index, target) in targets.iter().enumerate() {
        // Stacks are routed to the single-link read by every caller and are
        // never part of a batch.
        if !matches!(target.kind, Kind::Pr | Kind::Issue) {
            continue;
        }
        if graphql_parts(target).is_some() {
            batchable.push(index);
        } else {
            // An illegal/non-GraphQL link is isolated from the batch: it can
            // never poison other aliases, and its manual answer is `unknown`
            // without spending a command.
            let written_at = now.max(Instant::now());
            let (_, effective) = cache.store_unless_superseded(
                target.key(),
                begun,
                written_at,
                LinkStatus::unknown(),
            );
            statuses[index] = effective;
        }
    }
    for chunk in batchable.chunks(STATUS_BATCH) {
        let entries: Vec<&Target> = chunk.iter().map(|&index| &targets[index]).collect();
        let mut held = lock_batch_gates(cache, &entries).await;
        let mut fetch = Vec::new();
        for &index in chunk {
            let target = &targets[index];
            // Only a MANUAL completion recorded under this same gate (from a
            // concurrent manual refresh that began before it landed) is our
            // answer. A cache write from any other path never satisfies a
            // manual full read; nor does a completion the cache has already
            // superseded.
            if let Some(status) = held_gate(&held, target.key()).reusable_completion(cache, begun) {
                statuses[index] = status;
            } else {
                fetch.push((index, target));
            }
        }
        if !fetch.is_empty() {
            let fetch_targets: Vec<Target> =
                fetch.iter().map(|(_, target)| (*target).clone()).collect();
            let started = Instant::now();
            if let Some(doc) = batch_response(program, &fetch_targets).await {
                let failures = alias_failures(&doc, fetch_targets.len());
                let mut delayed: Vec<(usize, &Target, LinkStatus)> = Vec::new();
                for (position, (index, target)) in fetch.iter().enumerate() {
                    let failure = failures[position];
                    let status = match failure {
                        AliasFailure::Whole => LinkStatus::unknown(),
                        failure => match manual_batch_status(&doc, position, target, failure) {
                            // Truncated detail: only the overflow PR pays for
                            // the old complete read (all thread pages, full
                            // check rollup). Notification keeps its floor.
                            Some(mapped) if mapped.truncated && target.is_pr() => {
                                delayed.push((*index, *target, mapped.status));
                                continue;
                            }
                            Some(mapped) => mapped.status,
                            None => LinkStatus::unknown(),
                        },
                    };
                    // Parse-and-commit: every non-detail answer lands BEFORE
                    // an overflow detail read can wait behind `gh`.
                    statuses[*index] =
                        commit_manual_status(cache, &mut held, target, started, now, status);
                }
                for (index, target, snapshot) in delayed {
                    let detail_started = Instant::now();
                    let detail = gh_status_with(program, target).await;
                    let completed_at = Instant::now();
                    let written_at = now.max(completed_at);
                    let (written, effective) = if detail.state == UNKNOWN {
                        // The whole detail failed: fall back to the batch
                        // snapshot, ordered from the batch read's start.
                        cache.store_unless_superseded(target.key(), started, written_at, snapshot)
                    } else {
                        // The main detail success is ordered from its own
                        // read start, not the batch snapshot's.
                        cache.store_detail_unless_superseded(
                            target.key(),
                            started,
                            detail_started,
                            written_at,
                            &snapshot,
                            detail,
                        )
                    };
                    statuses[index] =
                        finish_manual_write(&mut held, target, completed_at, written, effective);
                }
            } else {
                // A failed batch stores `unknown` for its links (the manual
                // failure contract) and never fans out into per-link retries.
                for (index, target) in &fetch {
                    statuses[*index] = commit_manual_status(
                        cache,
                        &mut held,
                        target,
                        started,
                        now,
                        LinkStatus::unknown(),
                    );
                }
            }
        }
        drop(held);
        cache.sweep_in_flight().await;
    }
    // A newer observation that landed while another target was waiting (for
    // example a notification/check write during an overflow detail read)
    // wins the returned answer too: the HTTP response must not paint an
    // older value back over the cache.
    for (index, target) in targets.iter().enumerate() {
        if !matches!(target.kind, Kind::Pr | Kind::Issue) {
            continue;
        }
        if let Some(current) = cache.latest(target.key())
            && current != statuses[index]
        {
            statuses[index] = current;
        }
    }
    statuses
}

fn held_gate<'a>(held: &'a [HeldGate], key: &str) -> &'a HeldGate {
    held.iter()
        .find(|held| held.key == key)
        .expect("every batch target has a held gate")
}

fn held_gate_mut<'a>(held: &'a mut [HeldGate], key: &str) -> &'a mut HeldGate {
    held.iter_mut()
        .find(|held| held.key == key)
        .expect("every batch target has a held gate")
}

fn finish_manual_write(
    held: &mut [HeldGate],
    target: &Target,
    completed_at: Instant,
    written: bool,
    effective: LinkStatus,
) -> LinkStatus {
    if written {
        held_gate_mut(held, target.key()).record_manual_completion(completed_at, &effective);
    }
    effective
}

fn commit_manual_status(
    cache: &StatusCache,
    held: &mut [HeldGate],
    target: &Target,
    started: Instant,
    now: Instant,
    status: LinkStatus,
) -> LinkStatus {
    let completed_at = Instant::now();
    let written_at = now.max(completed_at);
    let (written, effective) =
        cache.store_unless_superseded(target.key(), started, written_at, status);
    finish_manual_write(held, target, completed_at, written, effective)
}

/// One in-flight gate per DISTINCT key, acquired in ascending key order so
/// two overlapping batches cannot wait on each other in opposite orders. The
/// map lock is dropped before any gate is awaited; duplicate keys share one
/// guard so a batch can never lock the same gate twice.
async fn lock_batch_gates(cache: &StatusCache, targets: &[&Target]) -> Vec<HeldGate> {
    let mut keys: Vec<String> = targets
        .iter()
        .map(|target| target.key().to_owned())
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let mut gates = Vec::with_capacity(keys.len());
    {
        let mut in_flight = cache.in_flight.lock().await;
        in_flight.retain(|_, gate| Arc::strong_count(gate) > 1);
        for key in &keys {
            let gate = in_flight
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
                .clone();
            gates.push((key.clone(), gate));
        }
    }
    let mut held = Vec::with_capacity(gates.len());
    for (key, gate) in gates {
        let turn = gate.lock_owned().await;
        held.push(HeldGate { key, turn });
    }
    held
}

/// Refresh the display cache for delivered GitHub notification PRs. `urls`
/// are canonical PR URLs; the result is the input URLs actually written (in
/// order, duplicates collapsed).
///
/// One small batch is ONE `gh api graphql` document with a `pN: repository`
/// alias per PR (cross-repo), typed variables for every owner/name/number,
/// [`GH_TIMEOUT`] and `kill_on_drop`. The answer goes through the same
/// [`pr_status`], `reviewThreads` ([`thread_page`]) and check parsers as the
/// chip, filling every original chip field from the LAST commit's
/// `statusCheckRollup.contexts` and the PR's `reviewThreads`:
/// - threads: FIRST page only; another page is `unresolved_capped` (a floor),
///   while missing/damaged `reviewThreads` abandons the alias (old kept);
/// - checks: first contexts page; a next page adds a pending sentinel, so a
///   truncated rollup is a floor and can never be green;
/// - a failed/malformed alias writes NOTHING (last known kept), while valid
///   aliases from a non-zero `gh` exit are still read;
/// - no stopped watch is resumed and no add-time watcher baseline is touched;
/// - an observation that started after this refresh began (a manual refresh) wins.
#[cfg(not(test))]
pub(crate) async fn refresh_notification_prs(urls: &[String]) -> Vec<String> {
    refresh_notification_prs_with(&gh_program(), urls).await
}

async fn refresh_notification_prs_with(program: &str, urls: &[String]) -> Vec<String> {
    let targets = notification_targets(urls);
    let mut written = Vec::new();
    for batch in targets.chunks(STATUS_BATCH) {
        // Any observation that STARTED strictly after this chunk's request
        // began (a manual refresh) is newer than this batch's answer.
        let started = Instant::now();
        let batch_targets: Vec<Target> = batch.iter().map(|(_, target)| target.clone()).collect();
        let Some(doc) = batch_response(program, &batch_targets).await else {
            continue;
        };
        let failed = failed_aliases(&doc, batch.len());
        for (index, (input, target)) in batch.iter().enumerate() {
            if failed[index] {
                continue;
            }
            let Some(mapped) = batch_status(&doc, index, target) else {
                continue;
            };
            if store_watch_status(target, started, mapped.status) {
                written.push(input.clone());
            }
        }
    }
    written
}

/// Only canonical GitHub PRs with safe GraphQL parts are read; anything else
/// has no cache entry to refresh and is skipped.
fn notification_targets(urls: &[String]) -> Vec<(String, Target)> {
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for raw in urls {
        let Some(target) = target("pr", raw) else {
            continue;
        };
        if graphql_parts(&target).is_none() || !seen.insert(target.key().to_owned()) {
            continue;
        }
        targets.push((raw.clone(), target));
    }
    targets
}

/// Split a PR/issue target into safe GraphQL parts: a stack has no batched
/// status document, and a part that could break out of an alias/variable is
/// refused instead of interpolated. Public for the watcher's later reuse.
pub(crate) fn graphql_parts(target: &Target) -> Option<(String, String, u64)> {
    if !matches!(target.kind, Kind::Pr | Kind::Issue) {
        return None;
    }
    let (owner, name) = target.repo.split_once('/')?;
    let safe = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let number = target
        .number
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0 && *number <= i32::MAX as u64)?;
    (safe(owner) && safe(name)).then(|| (owner.to_owned(), name.to_owned(), number))
}

/// The PR chip fields one batched node asks for. Kept as ONE fragment
/// definition instead of being repeated in every `pN` alias, so a 32-link
/// document stays far below platform command-line limits.
pub(crate) fn pr_status_fields() -> String {
    format!(
        "state isDraft mergedAt title reviewDecision mergeStateStatus headRefOid \
         additions deletions changedFiles \
         reviewThreads(first: {THREAD_PAGE}) \
         {{ pageInfo {{ hasNextPage endCursor }} nodes {{ isResolved }} }} \
         commits(last: 1) {{ nodes {{ commit {{ statusCheckRollup {{ \
         contexts(first: {CONTEXT_PAGE}) {{ pageInfo {{ hasNextPage }} nodes {{ \
         __typename ... on CheckRun {{ name status conclusion }} \
         ... on StatusContext {{ context state }} }} }} }} }} }} }}"
    )
}

/// One alias per target over the repository field, with every
/// owner/name/number supplied as a GraphQL variable (never interpolated into
/// the document). PR aliases share [`pr_status_fields`] through a fragment;
/// issue aliases ask only for `state` and `title`.
fn batch_query(targets: &[Target]) -> Option<String> {
    if targets.is_empty() {
        return None;
    }
    let mut selections = String::new();
    let mut has_pr = false;
    for (i, target) in targets.iter().enumerate() {
        graphql_parts(target)?;
        if !selections.is_empty() {
            selections.push(' ');
        }
        match target.kind {
            Kind::Pr => {
                has_pr = true;
                selections.push_str(&format!(
                    "p{i}: repository(owner: $owner{i}, name: $name{i}) \
                     {{ pullRequest(number: $number{i}) {{ ...PrStatusFields }} }}"
                ));
            }
            Kind::Issue => selections.push_str(&format!(
                "p{i}: repository(owner: $owner{i}, name: $name{i}) \
                 {{ issue(number: $number{i}) {{ state title }} }}"
            )),
            Kind::Stack => return None,
        }
    }
    let variables = (0..targets.len())
        .map(|i| format!("$owner{i}: String!, $name{i}: String!, $number{i}: Int!"))
        .collect::<Vec<_>>()
        .join(", ");
    // GraphQL validation rejects an unused fragment, so an issue-only batch
    // carries no PR fragment at all.
    let fragment = if has_pr {
        format!(
            " fragment PrStatusFields on PullRequest {{ {} }}",
            pr_status_fields()
        )
    } else {
        String::new()
    };
    Some(format!(
        "query StatusBatchRefresh({variables}) {{ {selections} }}{fragment}"
    ))
}

/// Run one `gh api graphql` batched status document. `gh` exits non-zero when
/// a document carries GraphQL errors even though stdout can still hold the
/// successful aliases, so the exit status is deliberately not consulted here.
async fn batch_response(program: &str, targets: &[Target]) -> Option<Value> {
    let query = batch_query(targets)?;
    let mut command = tokio::process::Command::new(program);
    command.kill_on_drop(true);
    command
        .arg("api")
        .arg("graphql")
        .arg("--hostname")
        .arg("github.com");
    command.arg("-f").arg(format!("query={query}"));
    for (i, target) in targets.iter().enumerate() {
        let (owner, name, number) = graphql_parts(target)?;
        command
            .arg("-f")
            .arg(format!("owner{i}={owner}"))
            .arg("-f")
            .arg(format!("name{i}={name}"))
            .arg("-F")
            .arg(format!("number{i}={number}"));
    }
    let Ok(Ok(output)) = tokio::time::timeout(GH_TIMEOUT, command.output()).await else {
        return None;
    };
    serde_json::from_slice(&output.stdout).ok()
}

/// How one alias was affected by the document's GraphQL errors. The strict
/// notification/watcher API treats every non-`None` as failed; the manual
/// path can keep the main status of a `reviewThreads`-only error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AliasFailure {
    None,
    /// Only `pullRequest.reviewThreads` failed: main state/checks/review stay
    /// valid, only the thread count is unknown.
    ThreadsOnly,
    /// The alias (or an unattributable document error) failed as a whole.
    Whole,
}

/// The ONE attribution walk shared by `failed_aliases` and manual batches:
/// an error under `pN` belongs to that alias (thread-only when its path goes
/// through `pullRequest.reviewThreads`), and any error that cannot be
/// attributed makes the whole document unreadable.
fn alias_failures(doc: &Value, count: usize) -> Vec<AliasFailure> {
    let mut failed = vec![AliasFailure::None; count];
    let errors = match doc.get("errors") {
        None | Some(Value::Null) => return failed,
        Some(Value::Array(errors)) => errors,
        Some(_) => return vec![AliasFailure::Whole; count],
    };
    for error in errors {
        let path = error.get("path").and_then(Value::as_array);
        let index = path
            .and_then(|path| path.first())
            .and_then(Value::as_str)
            .and_then(|alias| alias.strip_prefix('p'))
            .and_then(|index| index.parse::<usize>().ok());
        let Some(index) = index.filter(|index| *index < count) else {
            return vec![AliasFailure::Whole; count];
        };
        let threads_only = path.is_some_and(|path| {
            path.get(1).and_then(Value::as_str) == Some("pullRequest")
                && path.get(2).and_then(Value::as_str) == Some("reviewThreads")
        });
        failed[index] = match (failed[index], threads_only) {
            (AliasFailure::Whole, _) | (_, false) => AliasFailure::Whole,
            (AliasFailure::None, true) => AliasFailure::ThreadsOnly,
            (AliasFailure::ThreadsOnly, true) => AliasFailure::ThreadsOnly,
        };
    }
    failed
}

/// An error whose path starts at alias `pN` fails that link; any error that
/// cannot be attributed to one alias makes the whole document unreadable.
/// This is the strict notification/watcher projection of [`alias_failures`].
/// Public for the watcher's later reuse.
pub(crate) fn failed_aliases(doc: &Value, count: usize) -> Vec<bool> {
    alias_failures(doc, count)
        .into_iter()
        .map(|failure| failure != AliasFailure::None)
        .collect()
}

/// Store a batched observation through the watcher/notification supersede
/// guard: an observation that STARTED strictly after `started` (a manual
/// refresh that overlapped this read) wins, and the result says whether this
/// write landed.
pub(crate) fn store_watch_status(target: &Target, started: Instant, status: LinkStatus) -> bool {
    cache()
        .store_unless_superseded(target.key(), started, Instant::now(), status)
        .0
}

/// One batch alias mapped onto the chip's [`LinkStatus`]. `truncated` means
/// the batch document advertised more `reviewThreads` or check-context pages:
/// notification keeps its floor, while manual re-reads JUST that PR through
/// the detailed CLI path.
pub(crate) struct BatchStatus {
    pub(crate) status: LinkStatus,
    pub(crate) truncated: bool,
}

/// Map one alias (`data.pN`) onto the same [`LinkStatus`] the single-link
/// chip path builds. Strict: a missing/damaged node OR missing/damaged
/// `reviewThreads` is `None` (notification skips the whole alias, keeping
/// the old complete status).
pub(crate) fn batch_status(doc: &Value, index: usize, target: &Target) -> Option<BatchStatus> {
    match target.kind {
        Kind::Pr => batch_pr_status_with(doc, index, true, false),
        Kind::Issue => batch_issue_status(doc, index),
        Kind::Stack => None,
    }
}

/// The watcher's chip-store mapping: like [`batch_status`] for the main
/// fields, but a missing or damaged `reviewThreads` read leaves only the
/// unresolved count unknown instead of dropping the whole alias. The strict
/// notification rule (`batch_status`) is unchanged.
pub(crate) fn watch_batch_status(doc: &Value, index: usize, target: &Target) -> Option<LinkStatus> {
    manual_batch_status(doc, index, target, AliasFailure::None).map(|mapped| mapped.status)
}

fn batch_issue_status(doc: &Value, index: usize) -> Option<BatchStatus> {
    let issue = doc.pointer(&format!("/data/p{index}/issue"))?;
    let status = issue_status(issue);
    (status.state != UNKNOWN).then_some(BatchStatus {
        status,
        truncated: false,
    })
}

/// Manual mapping: keep the main PR status whenever it is readable; a
/// missing/damaged thread page (`threads_unknown` false) or a
/// `reviewThreads`-only GraphQL error (`threads_unknown` true) leaves only
/// the unresolved count unknown instead of failing the whole alias.
fn manual_batch_status(
    doc: &Value,
    index: usize,
    target: &Target,
    failure: AliasFailure,
) -> Option<BatchStatus> {
    match target.kind {
        Kind::Pr => batch_pr_status_with(doc, index, false, failure == AliasFailure::ThreadsOnly),
        Kind::Issue if failure == AliasFailure::None => batch_issue_status(doc, index),
        Kind::Issue | Kind::Stack => None,
    }
}

/// Map one PR alias (`data.pN.pullRequest`) onto a flat document
/// [`pr_status`] reads, with the LAST commit's contexts reinserted and the
/// first thread page filled in. `strict_threads` is the notification rule
/// (missing/damaged threads -> `None`); `threads_unknown` is the manual rule
/// for a `reviewThreads`-only GraphQL error (skip the thread read, keep the
/// main status).
fn batch_pr_status_with(
    doc: &Value,
    index: usize,
    strict_threads: bool,
    threads_unknown: bool,
) -> Option<BatchStatus> {
    let pr = doc.pointer(&format!("/data/p{index}/pullRequest"))?;
    let (rollup, more_checks) = graphql_check_rollup(pr)?;
    let mut flat = pr.as_object()?.clone();
    flat.insert("statusCheckRollup".to_owned(), rollup);
    let mut status = pr_status(&Value::Object(flat));
    if status.state == UNKNOWN {
        return None;
    }
    let mut threads_truncated = false;
    if !threads_unknown {
        let page = pr.get("reviewThreads").and_then(|threads| {
            let wrapper = serde_json::json!({
                "data": {"repository": {"pullRequest": {"reviewThreads": threads.clone()}}}
            });
            thread_page(&wrapper)
        });
        match page {
            Some(page) => {
                let (unresolved, capped) = (Some(page.unresolved), page.next.is_some());
                status.unresolved = unresolved;
                status.unresolved_capped = capped;
                if let Some(watch) = &mut status.watch {
                    watch.unresolved = unresolved;
                    watch.unresolved_capped = capped;
                }
                threads_truncated = capped;
            }
            None if strict_threads => return None,
            // Manual: the old staged-read rule. Missing/damaged threads leave
            // the count unknown while state/checks/review stay valid.
            None => {}
        }
    }
    Some(BatchStatus {
        status,
        truncated: threads_truncated || more_checks,
    })
}

/// Adopt an overflow PR's detailed read without losing the valid batch
/// information when that read failed: `unknown` keeps the batch status, and
/// a successful detail read that could not read threads keeps the batch's
/// floor/count only when `allow_batch_threads` says no newer-than-batch
/// observation exists to respect.
fn merge_overflow_detail(
    batch: &LinkStatus,
    detail: LinkStatus,
    allow_batch_threads: bool,
) -> LinkStatus {
    if detail.state == UNKNOWN {
        return batch.clone();
    }
    let mut detail = detail;
    if allow_batch_threads && detail.unresolved.is_none() && batch.unresolved.is_some() {
        detail.unresolved = batch.unresolved;
        detail.unresolved_capped = batch.unresolved_capped;
        if let Some(watch) = &mut detail.watch {
            watch.unresolved = batch.unresolved;
            watch.unresolved_capped = batch.unresolved_capped;
        }
    }
    detail
}

/// The check rollup of the LAST commit as the flat array [`pr_status`] reads,
/// plus whether GitHub advertised another contexts page. Only an EXPLICIT
/// `statusCheckRollup: null` is "no checks": a missing field or an empty
/// `commits.nodes` is `None` (skip the PR, keep the last known), never an
/// empty rollup that could turn an old failing status green. An advertised
/// next contexts page adds an unknown/pending node so a truncated list can
/// never look green either.
fn graphql_check_rollup(pr: &Value) -> Option<(Value, bool)> {
    let commits = pr.pointer("/commits/nodes")?.as_array()?;
    let last = commits.last()?;
    let commit = last.get("commit").filter(|value| value.is_object())?;
    let rollup = match commit.get("statusCheckRollup")? {
        Value::Null => return Some((Value::Array(Vec::new()), false)),
        rollup => rollup,
    };
    let contexts = rollup.get("contexts")?;
    let more = contexts.pointer("/pageInfo/hasNextPage")?.as_bool()?;
    let mut items = contexts.get("nodes")?.as_array()?.clone();
    if more {
        items.push(serde_json::json!({"__typename": "StatusCheckRollupTruncated"}));
    }
    Some((Value::Array(items), more))
}

/// Capture one add-time baseline: reuse an observation that landed AT OR
/// AFTER the add (a concurrent refresh's answer), otherwise fetch — a hit
/// from before the add may describe a state the user never added. The answer
/// (including a failure) always fills the announced slot, so a waiting
/// watcher never waits for something that already happened.
#[cfg(test)]
async fn prewarm_with<F, Fut>(
    target: &Target,
    added: Instant,
    slot: Option<tokio::sync::watch::Sender<Option<LinkStatus>>>,
    fetch: F,
) -> LinkStatus
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = LinkStatus>,
{
    let key = target.key().to_owned();
    let status = match cache().stamped(&key) {
        Some((stored_at, status)) if stored_at >= added => status,
        _ => {
            let begun = Instant::now();
            let gate = cache().acquire_gate(&key).await;
            let guard = lock_gate(&gate).await;
            let status =
                if let Some(status) = reusable_manual_completion(cache(), &key, &guard, begun) {
                    status
                } else {
                    let started = Instant::now();
                    let status = fetch().await;
                    let completed_at = Instant::now();
                    let (_, effective) =
                        cache().store_unless_superseded(&key, started, completed_at, status);
                    effective
                };
            drop(guard);
            drop(gate);
            cache().sweep_in_flight().await;
            status
        }
    };
    if let Some(slot) = slot {
        let _ = slot.send(Some(status.clone()));
    }
    status
}

/// `fetch` and `now` are the test seams: a counter-backed fixture instead of
/// the real CLI, and an injected clock instead of `sleep`.
#[cfg(test)]
async fn status_with<F, Fut>(
    cache: &StatusCache,
    target: &Target,
    now: Instant,
    fetch: F,
) -> LinkStatus
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = LinkStatus>,
{
    let key = target.key().to_owned();
    if let Some(hit) = cache.fresh(&key, now) {
        return hit;
    }
    let gate = cache.acquire_gate(&key).await;
    let guard = lock_gate(&gate).await;
    if let Some(hit) = cache.fresh(&key, now) {
        drop(guard);
        drop(gate);
        cache.sweep_in_flight().await;
        return hit;
    }
    let status = fetch().await;
    cache.store(&key, now, status.clone());
    drop(guard);
    drop(gate);
    cache.sweep_in_flight().await;
    status
}

/// A MANUAL refresh: its completion is recorded on the gate so only another
/// manual caller waiting on the same gate can coalesce on it, and its result
/// is written only when no later-started observation is cached. On a
/// supersede, the newer cached answer is returned and the stale one is not
/// recorded as a manual completion.
async fn status_force<F, Fut>(
    cache: &StatusCache,
    target: &Target,
    now: Instant,
    fetch: F,
) -> LinkStatus
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = LinkStatus>,
{
    let key = target.key().to_owned();
    let begun = Instant::now();
    let gate = cache.acquire_gate(&key).await;
    let mut guard = lock_gate(&gate).await;
    // Only a manual completion recorded under THIS same gate — and still
    // matching the cache — is a coalesced manual answer. A merely warm entry,
    // or any other cache write that landed while we waited (notification,
    // automatic first-screen/prewarm), is not a manual full read, so the
    // fetch still happens.
    let status = if let Some(status) = reusable_manual_completion(cache, &key, &guard, begun) {
        status
    } else {
        let started = Instant::now();
        let status = fetch().await;
        let completed_at = Instant::now();
        // `written_at` feeds age/eviction; observation ordering compares the
        // read's own `started` instant.
        let written_at = now.max(completed_at);
        let (written, effective) = cache.store_unless_superseded(&key, started, written_at, status);
        if written {
            record_manual_completion(&mut guard, completed_at, &effective);
        }
        effective
    };
    drop(guard);
    drop(gate);
    cache.sweep_in_flight().await;
    cache.latest(&key).unwrap_or(status)
}

/// A DISPLAY observation only — exactly what a chip read or a manual refresh
/// stores. It is never an add-time baseline.
#[cfg(test)]
pub(crate) fn seed_for_test(kind: &str, url: &str, status: LinkStatus) {
    let Some(target) = target(kind, url) else {
        return;
    };
    cache().store(target.key(), Instant::now(), status);
}

/// The same observation, stamped with an EXPLICIT fetch instant: the only way
/// a test can look at a cache entry that is past [`CACHE_TTL`] without
/// sleeping for a minute. `stored_at` in the past is an old observation.
#[cfg(test)]
pub(crate) fn seed_at_for_test(kind: &str, url: &str, stored_at: Instant, status: LinkStatus) {
    let Some(target) = target(kind, url) else {
        return;
    };
    cache().store(target.key(), stored_at, status);
}

/// Record an add-time baseline without a fetch, the way `prewarm` does for a
/// session that added the link: the slot is announced and answered at once.
#[cfg(test)]
pub(crate) fn seed_baseline_for_test(session: &str, kind: &str, url: &str, status: LinkStatus) {
    seed_baseline_at_for_test(session, kind, url, Utc::now(), status);
}

/// The same, with the ADD INSTANT spelled out: the baseline boundary is what
/// decides which second's comments are history.
#[cfg(test)]
pub(crate) fn seed_baseline_at_for_test(
    session: &str,
    kind: &str,
    url: &str,
    at: DateTime<Utc>,
    status: LinkStatus,
) {
    let Some(target) = target(kind, url) else {
        return;
    };
    let slot = baselines().announce_at(session, target.key(), at);
    let _ = slot.send(Some(status));
}

/// The test seam for one add: `fetch` plays `gh`, and the result fills this
/// session's pending baseline. The slot is announced HERE, synchronously, so
/// a watcher that runs before the spawned task does still sees a pending add.
#[cfg(test)]
pub(crate) fn prewarm_for_test<F, Fut>(
    session: &str,
    kind: &str,
    url: &str,
    fetch: F,
) -> Option<tokio::task::JoinHandle<()>>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = LinkStatus> + Send + 'static,
{
    let target = target(kind, url)?;
    let added = Instant::now();
    let slot = baselines().announce(session, target.key());
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    Some(runtime.spawn(async move {
        prewarm_with(&target, added, Some(slot), fetch).await;
    }))
}

/// How many pending adds and removal tokens this session still holds. A
/// long-running server keeps neither: an add is consumed by the watch it
/// seeds (or cancelled by a failed insert), and a removal token dies with the
/// watch (or terminal marker) it invalidated.
#[cfg(test)]
pub(crate) fn bookkeeping_for_test(session: &str) -> (usize, usize) {
    let baselines = baselines();
    let pending = baselines
        .entries
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .keys()
        .filter(|added| added.session == session)
        .count();
    let removed = baselines
        .removed
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .iter()
        .filter(|added| added.session == session)
        .count();
    (pending, removed)
}

#[cfg(test)]
pub(crate) fn status_for_test(
    state: &'static str,
    terminal: Option<&'static str>,
    failing: Vec<String>,
    review: Option<&'static str>,
) -> LinkStatus {
    let mut status = LinkStatus::new(state, Vec::new(), None);
    status.watch = Some(WatchBaseline {
        terminal,
        failing,
        review: review.and_then(ReviewDecision::from_token),
        unresolved: None,
        unresolved_capped: false,
    });
    status
}

#[cfg(test)]
impl LinkStatus {
    /// The same observation with the FIRST `reviewThreads` page, for the
    /// watcher tests that need an add-time baseline which already saw
    /// unresolved comments. `more` is the floor flag the page advertised. Both
    /// halves are written: the chip's badge and the watcher's baseline are one
    /// observation, never two numbers.
    pub(crate) fn with_unresolved_page(mut self, unresolved: u32, more: bool) -> Self {
        self.unresolved = Some(unresolved);
        self.unresolved_capped = more;
        if let Some(watch) = &mut self.watch {
            watch.unresolved = Some(unresolved);
            watch.unresolved_capped = more;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Three green checks, one red, one still running.
    fn mixed_checks() -> Value {
        json!([
            {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "SUCCESS"},
            {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "NEUTRAL"},
            {"__typename": "StatusContext", "state": "SUCCESS"},
            {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "FAILURE"},
            {"__typename": "CheckRun", "status": "IN_PROGRESS", "conclusion": ""}
        ])
    }

    fn green_checks() -> Value {
        json!([
            {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "SUCCESS"},
            {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "SUCCESS"},
            {"__typename": "StatusContext", "state": "SUCCESS"}
        ])
    }

    /// Everything green except one check that is still running: not ready,
    /// but nothing failed either.
    fn pending_checks() -> Value {
        json!([
            {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "SUCCESS"},
            {"__typename": "CheckRun", "status": "IN_PROGRESS", "conclusion": ""}
        ])
    }

    /// Two NAMED failing checks around one green one: the names live in
    /// `LinkStatus::failing`, so the one line must not repeat them.
    fn named_failing_checks() -> Value {
        json!([
            {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "FAILURE"},
            {"__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "FAILURE"},
            {"__typename": "CheckRun", "name": "lint", "status": "COMPLETED", "conclusion": "SUCCESS"}
        ])
    }

    /// One completed `CheckRun` node, the three fields the bucket reads.
    fn completed(name: &str, conclusion: &str) -> Value {
        json!({
            "__typename": "CheckRun",
            "name": name,
            "status": "COMPLETED",
            "conclusion": conclusion,
        })
    }

    /// A `gh pr view --json …` document shaped like the real one.
    fn pr_fixture(
        state: &str,
        draft: bool,
        merged_at: Option<&str>,
        review: Option<&str>,
        merge: Option<&str>,
        checks: Value,
    ) -> Value {
        json!({
            "state": state,
            "isDraft": draft,
            "mergedAt": merged_at,
            "title": "One identity for a link",
            "reviewDecision": review,
            "mergeStateStatus": merge,
            "headRefOid": "255e5c0deadbeefcafe",
            "statusCheckRollup": checks,
        })
    }

    /// `greptimeteam/greptimedb#10721` as `gh pr view --json …` reported it:
    /// a re-run superseded one `Semantic PR title` run (CANCELLED) while three
    /// other runs of the SAME name succeeded, every other check is green or
    /// skipped, and `BLOCKED` comes only from the missing review. The chip
    /// called this `检查失败 · checks 49✓/1✗`.
    fn real_cancelled_pr() -> Value {
        let mut rollup = vec![completed("Semantic PR title", "CANCELLED")];
        rollup.extend((0..3).map(|_| completed("Semantic PR title", "SUCCESS")));
        // The other 46 checks: green, or skipped on a path this PR skips.
        rollup.extend((0..44).map(|n| completed(&format!("ci job {n}"), "SUCCESS")));
        rollup.push(completed("license/cla", "SKIPPED"));
        rollup.push(completed("docs", "SKIPPED"));
        pr_fixture(
            "OPEN",
            false,
            None,
            Some("REVIEW_REQUIRED"),
            Some("BLOCKED"),
            json!(rollup),
        )
    }

    fn target_of(kind: &str, url: &str) -> Target {
        target(kind, url).expect("a GitHub target")
    }

    #[test]
    fn maps_the_state_dot_from_the_owner_palette() {
        let open = |review, merge, checks| {
            pr_status(&pr_fixture("OPEN", false, None, review, merge, checks)).state
        };
        // Green: OPEN, merge CLEAN, every check settled and green.
        assert_eq!(open(None, Some("CLEAN"), green_checks()), READY);
        assert_eq!(open(None, Some("CLEAN"), json!([])), READY);
        // A green PR stays green when the review is approved: "but not yet
        // green" is exactly what makes an approved PR blue.
        assert_eq!(open(Some("APPROVED"), Some("CLEAN"), green_checks()), READY);
        // Blue: approved, but not green — pending checks here, BEHIND there.
        assert_eq!(
            open(Some("APPROVED"), Some("CLEAN"), pending_checks()),
            APPROVED
        );
        assert_eq!(
            open(Some("APPROVED"), Some("BEHIND"), green_checks()),
            APPROVED
        );
        // Blue too: open and in flight (awaiting review, merge state unknown).
        assert_eq!(open(None, Some("BLOCKED"), green_checks()), OPEN);
        assert_eq!(open(None, None, green_checks()), OPEN);
        // There is no orange STATE any more: a blocker is the second axis, so
        // the state stays what the link is — open in flight, or even ready
        // when only the review is asking for changes.
        assert_eq!(open(None, Some("DIRTY"), green_checks()), OPEN);
        assert_eq!(open(None, Some("CLEAN"), mixed_checks()), OPEN);
        // A review asking for changes comes with `mergeStateStatus = BLOCKED`
        // upstream, never `CLEAN`: the PR is in flight, and the blocker is the
        // other axis.
        assert_eq!(
            open(Some("CHANGES_REQUESTED"), Some("BLOCKED"), green_checks()),
            OPEN
        );
        // Grey: a draft, blocked or not — work in progress keeps its own word.
        let draft = |merge| {
            pr_status(&pr_fixture(
                "OPEN",
                true,
                None,
                None,
                Some(merge),
                green_checks(),
            ))
            .state
        };
        assert_eq!(draft("CLEAN"), DRAFT);
        assert_eq!(draft("DIRTY"), DRAFT);
        // Purple / dark red: terminal states.
        let terminal = |merged_at, checks| {
            pr_status(&pr_fixture("CLOSED", false, merged_at, None, None, checks)).state
        };
        assert_eq!(terminal(Some("2026-01-02T03:04:05Z"), json!([])), MERGED);
        assert_eq!(terminal(None, json!([])), CLOSED);
        // The `gh api …/pulls/N` shape carries a `merged` bool instead.
        assert_eq!(
            pr_status(&json!({"state": "closed", "merged": true})).state,
            MERGED
        );
        // `gh pr view --json state` uses GitHub's three PR states; MERGED is
        // a real terminal state, not an interpretation.
        assert_eq!(pr_status(&json!({"state": "MERGED"})).state, MERGED);
        // Never an interpretation: a missing state, a wrong type, or a state
        // GitHub grows later is `unknown` (and paints no dot).
        for garbage in [json!({}), json!({"state": 7}), json!({"state": null})] {
            assert_eq!(pr_status(&garbage).state, UNKNOWN, "{garbage}");
        }
        // Issues: open/closed only.
        assert_eq!(
            issue_status(&json!({"state": "OPEN", "title": "t"})).state,
            OPEN
        );
        assert_eq!(issue_status(&json!({"state": "closed"})).state, CLOSED);
        assert_eq!(issue_status(&json!({"state": "OPENED"})).state, UNKNOWN);
        assert_eq!(issue_status(&json!({})).state, UNKNOWN);
    }

    /// `state` and `blocked` are two answers, and both are always reported:
    /// the state says what the link IS, `blocked` says what stands in the way.
    /// A blocked draft therefore keeps `draft` (work in progress is not a
    /// request for the reader) while `blocked` says why, so a frontend can
    /// paint the combination instead of one token outranking the other.
    #[test]
    fn a_blocker_travels_beside_the_state_instead_of_replacing_the_draft() {
        let pr = |draft: bool, review: Option<&str>, merge: Option<&str>, checks: Value| {
            pr_status(&pr_fixture("OPEN", draft, None, review, merge, checks))
        };

        // draft + DIRTY: still a draft, and the blocker is reported with it.
        let draft_conflict = pr(true, None, Some("DIRTY"), green_checks());
        assert_eq!(draft_conflict.state, DRAFT);
        assert!(draft_conflict.blocked);
        // The word stays `草稿` and the reasons follow it: not just "草稿".
        assert_eq!(
            draft_conflict.state_line,
            "草稿 · 合并冲突 · checks 3✓ · head 255e5c0"
        );
        assert_eq!(
            draft_conflict.detail,
            "草稿 · 合并冲突 · checks 3✓ · head 255e5c0 · One identity for a link"
        );
        // A non-draft with the same blocker keeps the lifecycle token — the
        // PR is open and in flight — and `blocked` says what is in the way.
        let open_conflict = pr(false, None, Some("DIRTY"), green_checks());
        assert_eq!(open_conflict.state, OPEN);
        assert!(open_conflict.blocked);
        assert_eq!(
            open_conflict.state_line,
            "进行中 · 合并冲突 · checks 3✓ · head 255e5c0"
        );

        // Each of the three blockers counts on its own, draft or not.
        for blocked in [
            pr(true, None, Some("CLEAN"), mixed_checks()),
            pr(
                true,
                Some("CHANGES_REQUESTED"),
                Some("CLEAN"),
                green_checks(),
            ),
            pr(false, None, Some("CLEAN"), mixed_checks()),
            pr(
                false,
                Some("CHANGES_REQUESTED"),
                Some("CLEAN"),
                green_checks(),
            ),
        ] {
            assert!(blocked.blocked, "{}", blocked.state_line);
        }
        // Terminal: the AXIS still reports what GitHub says — a closed or
        // merged PR can keep answering `DIRTY` — but neither the line nor the
        // dot's ring shows it. `blocked` is data; "a merged PR is not asking
        // you for anything" is the presentation rule built on top of it.
        for (merged_at, expected) in [(Some("2026-01-02T03:04:05Z"), MERGED), (None, CLOSED)] {
            let terminal = pr_status(&pr_fixture(
                "CLOSED",
                false,
                merged_at,
                None,
                Some("DIRTY"),
                green_checks(),
            ));
            assert_eq!(terminal.state, expected);
            assert!(terminal.blocked, "the data layer keeps the axis");
            assert!(
                terminal.blockers.is_empty(),
                "a terminal line lists no reason: {}",
                terminal.state_line
            );
            assert_eq!(
                terminal.state_line,
                format!("{} · checks 3✓ · head 255e5c0", word(expected)),
                "a terminal line says nothing about blockers"
            );
            let wire = serde_json::to_value(&terminal).expect("a serializable status");
            assert_eq!(wire["blocked"], json!(true), "{wire}");
        }

        let draft_failed = pr(true, None, Some("CLEAN"), mixed_checks());
        assert_eq!(draft_failed.state, DRAFT);
        assert_eq!(
            draft_failed.state_line,
            "草稿 · 检查失败 · merge clean · checks 3✓/1✗/1 pending · head 255e5c0"
        );

        // Nothing in the way: the field is false, and the JSON path every
        // other answer already had gains no key at all.
        let draft_clean = pr(true, None, Some("CLEAN"), green_checks());
        assert_eq!(draft_clean.state, DRAFT);
        assert!(!draft_clean.blocked);
        assert_eq!(
            draft_clean.state_line,
            "草稿 · merge clean · checks 3✓ · head 255e5c0"
        );
        let clean_json = serde_json::to_value(&draft_clean).expect("a serializable status");
        assert!(
            clean_json.get("blocked").is_none(),
            "a status with nothing in the way gains no field: {clean_json}"
        );
        assert_eq!(clean_json["state"], DRAFT);
        let blocked_json = serde_json::to_value(&draft_conflict).expect("a serializable status");
        assert_eq!(blocked_json["blocked"], json!(true), "{blocked_json}");
        assert_eq!(blocked_json["state"], DRAFT);
        // The other states are unchanged and unblocked: the second axis adds
        // nothing where no blocker was reported.
        for open in [
            pr(false, None, Some("CLEAN"), green_checks()),
            pr(false, Some("APPROVED"), None, pending_checks()),
            pr(false, None, None, green_checks()),
        ] {
            assert!(
                matches!(open.state, READY | APPROVED | OPEN),
                "{}",
                open.state
            );
            assert!(!open.blocked, "{}", open.state);
        }
        // A status nobody observed is not blocked either (and says so in JSON
        // by saying nothing).
        for unobserved in [LinkStatus::unknown(), LinkStatus::unreadable("无法读取")] {
            assert!(!unobserved.blocked);
            assert!(
                serde_json::to_value(&unobserved)
                    .expect("a serializable status")
                    .get("blocked")
                    .is_none()
            );
        }
    }

    /// A terminal link is not asking for anything, so its line says NOTHING
    /// about blockers — not the UI's words, and not the GitHub tokens that
    /// would restate them (`merge dirty`, `review changes requested`, a `✗`
    /// count). What is left is what a reader can still act on: the state, the
    /// head, and an all-green rollup.
    #[test]
    fn a_terminal_line_says_nothing_about_blockers() {
        let done = |merged_at: Option<&str>, merge: Option<&str>, checks: Value| {
            pr_status(&pr_fixture(
                "CLOSED",
                false,
                merged_at,
                Some("CHANGES_REQUESTED"),
                merge,
                checks,
            ))
        };
        // Every blocker at once: conflict, two failing checks, a review asking
        // for changes.
        let merged = done(
            Some("2026-01-02T03:04:05Z"),
            Some("DIRTY"),
            named_failing_checks(),
        );
        assert_eq!(merged.state, MERGED);
        assert!(
            merged.blocked,
            "the data layer still records what GitHub said"
        );
        assert!(merged.blockers.is_empty(), "but nothing is listed");
        assert_eq!(merged.state_line, "已合并 · head 255e5c0");
        for absent in [
            "合并冲突",
            "检查失败",
            "评审要求修改",
            "merge dirty",
            "review changes requested",
            "✗",
            "build",
            "test",
        ] {
            assert!(
                !merged.state_line.contains(absent),
                "{absent} must not survive on a terminal line: {}",
                merged.state_line
            );
        }
        // Closed without merging: the same silence.
        let closed = done(None, Some("DIRTY"), named_failing_checks());
        assert_eq!(closed.state, CLOSED);
        assert_eq!(closed.state_line, "已关闭 · head 255e5c0");
        assert!(!closed.state_line.contains("merge dirty"), "{closed:?}");
        // Non-blocking information is NOT thrown away: a clean merge state and
        // an all-green rollup still say what they say.
        let clean = pr_status(&pr_fixture(
            "CLOSED",
            false,
            Some("2026-01-02T03:04:05Z"),
            None,
            Some("CLEAN"),
            green_checks(),
        ));
        assert!(!clean.blocked, "nothing is in the way here");
        assert_eq!(
            clean.state_line,
            "已合并 · merge clean · checks 3✓ · head 255e5c0"
        );
    }

    /// `gh` keeps `isDraft: true` on a PR that was closed (or merged) while
    /// still a draft. Closed is closed: a terminal state wins over the flag,
    /// because nothing about that PR is work in progress any more.
    #[test]
    fn a_terminal_state_wins_over_the_draft_flag() {
        let closed_draft = pr_status(&pr_fixture(
            "CLOSED",
            true,
            None,
            None,
            Some("DIRTY"),
            green_checks(),
        ));
        assert_eq!(closed_draft.state, CLOSED, "{}", closed_draft.state_line);
        let merged_draft = pr_status(&pr_fixture(
            "CLOSED",
            true,
            Some("2026-01-02T03:04:05Z"),
            None,
            None,
            json!([]),
        ));
        assert_eq!(merged_draft.state, MERGED);
        // An OPEN draft is still a draft: the flag only loses to a terminal.
        assert_eq!(
            pr_status(&pr_fixture(
                "OPEN",
                true,
                None,
                None,
                Some("CLEAN"),
                green_checks()
            ))
            .state,
            DRAFT
        );
    }

    #[test]
    fn the_detail_line_carries_state_merge_review_checks_head_and_title() {
        assert_eq!(
            pr_status(&pr_fixture(
                "OPEN",
                false,
                None,
                Some("APPROVED"),
                Some("CLEAN"),
                mixed_checks()
            ))
            .detail,
            "已批准 · 检查失败 · merge clean · review approved · \
             checks 3✓/1✗/1 pending · head 255e5c0 · One identity for a link"
        );
        // Only what was obtained: an issue has no merge, review, checks, or head.
        assert_eq!(
            issue_status(&json!({"state": "OPEN", "title": "Crash on start"})).detail,
            "进行中 · Crash on start"
        );
        let pr = pr_status(&pr_fixture(
            "OPEN",
            false,
            None,
            Some("APPROVED"),
            Some("CLEAN"),
            mixed_checks(),
        ));
        assert_eq!(
            pr.state_line,
            "已批准 · 检查失败 · merge clean · review approved · \
             checks 3✓/1✗/1 pending · head 255e5c0"
        );
        assert_eq!(pr.title.as_deref(), Some("One identity for a link"));
        assert_eq!(pr.head.as_deref(), Some("255e5c0deadbeefcafe"));
        // Nothing obtained: one word, no placeholder fields, no invented links.
        assert_eq!(LinkStatus::unknown().detail, "未知");
        assert_eq!(LinkStatus::unknown().state_line, "未知");
        assert_eq!(LinkStatus::unknown().title, None);
        assert_eq!(LinkStatus::unknown().head, None);
        // A link whose watch gave up is a THIRD thing: the dot stays the muted
        // `unknown` one (nothing could be observed), but the ONE line states
        // why — never the bare `UNKNOWN` of a link nobody looked at.
        let stopped = LinkStatus::unreadable("无法完整读取：列表超过可读取上限（已停止监视）");
        assert_eq!(stopped.state, UNKNOWN);
        assert_eq!(
            stopped.detail,
            "无法完整读取：列表超过可读取上限（已停止监视）"
        );
        assert_eq!(stopped.state_line, stopped.detail);
        assert_ne!(stopped.detail, LinkStatus::unknown().detail);
        assert!(stopped.watch.is_none());
        // An absent rollup is not the same as an empty one.
        assert!(checks(None).is_none());
        assert!(checks(Some(&Value::Null)).is_none());
        assert_eq!(checks(Some(&json!([]))).unwrap().label(), "no checks");
        let only_green = json!([{"__typename": "StatusContext", "state": "SUCCESS"}]);
        assert_eq!(checks(Some(&only_green)).unwrap().label(), "checks 1✓");
    }

    /// The popover's diff row is DATA beside the one line, never part of it:
    /// a PR document that answered `additions`/`deletions`/`changedFiles`
    /// carries the three numbers (a real `0` included), a document that did
    /// not answer leaves them `None` (no row, never `+0 / −0`), and an issue
    /// — whose field list does not even request them — never sets them.
    #[test]
    fn the_diff_size_is_data_the_state_line_never_prints() {
        let green = || pr_fixture("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let line = "可合 · merge clean · checks 3✓ · head 255e5c0";
        let plain = pr_status(&green());
        assert_eq!(
            (plain.additions, plain.deletions, plain.changed_files),
            (None, None, None),
            "a document without the fields claims nothing"
        );
        assert_eq!(plain.state_line, line);

        let mut sized = green();
        sized["additions"] = json!(1234);
        sized["deletions"] = json!(567);
        sized["changedFiles"] = json!(12);
        let pr = pr_status(&sized);
        assert_eq!(
            (pr.additions, pr.deletions, pr.changed_files),
            (Some(1234), Some(567), Some(12))
        );
        // The one line is the same with and without the diff: the row is
        // separate data, not a fifth dimension of `detail`.
        assert_eq!(pr.state_line, plain.state_line);
        assert_eq!(pr.detail, plain.detail);
        // `0` is an answer, not an absence: a tiny PR (a README line) still
        // prints a row, and only an unanswered field stays `None`.
        let mut tiny = green();
        tiny["additions"] = json!(1);
        tiny["deletions"] = json!(0);
        tiny["changedFiles"] = json!(1);
        let tiny = pr_status(&tiny);
        assert_eq!(tiny.deletions, Some(0));
        assert_eq!(tiny.additions, Some(1));
        assert_eq!(tiny.changed_files, Some(1));

        // An issue is never asked for them — `gh issue view` has no such
        // fields — so its status leaves all three unset.
        let issue = issue_status(&json!({"state": "OPEN", "title": "Crash on start"}));
        assert_eq!(
            (issue.additions, issue.deletions, issue.changed_files),
            (None, None, None)
        );
    }

    /// A blocked line must say WHAT is in the way: the owner's chip was red
    /// while the line read `merge dirty` — GitHub jargon that never named the
    /// blocker, and one word shared by three different blockers. The state word
    /// leads (it says what the link IS), the blocker words follow it, and the
    /// `merge`/`review` token each restates is dropped.
    #[test]
    fn a_blocked_line_names_its_blockers_after_the_state_word() {
        let blocked = |review: Option<&str>, merge: Option<&str>, checks: Value| {
            let status = pr_status(&pr_fixture("OPEN", false, None, review, merge, checks));
            assert!(status.blocked, "{}", status.state_line);
            // The popover builds its rows from the SAME observation: detail is
            // `state_line` plus the title, never a second opinion.
            assert_eq!(
                status.detail,
                format!("{} · One identity for a link", status.state_line)
            );
            status.state_line
        };
        // The state word leads, the conflict follows, and the `merge dirty`
        // token restating it is gone. `head` always stays.
        let conflict = blocked(None, Some("DIRTY"), green_checks());
        assert!(conflict.contains("合并冲突"), "{conflict}");
        assert!(!conflict.contains("merge dirty"), "{conflict}");
        assert_eq!(conflict, "进行中 · 合并冲突 · checks 3✓ · head 255e5c0");
        // A failing check is the reason; its NAMES stay in the `failing` field
        // (the popover's own `检查失败 …` row), not in this line.
        let failed = pr_status(&pr_fixture(
            "OPEN",
            false,
            None,
            None,
            Some("CLEAN"),
            named_failing_checks(),
        ));
        assert_eq!(
            failed.state_line,
            "进行中 · 检查失败 · merge clean · checks 1✓/2✗ · head 255e5c0"
        );
        assert_eq!(failed.failing, ["build", "test"]);
        assert!(
            !failed.state_line.contains("build") && !failed.state_line.contains("test"),
            "{}",
            failed.state_line
        );
        // Changes requested likewise drops the token it restates. The state is
        // the in-flight `进行中`: GitHub reports `mergeStateStatus = BLOCKED`
        // for a review asking for changes, so only the second axis says WHY.
        let changes = blocked(Some("CHANGES_REQUESTED"), Some("BLOCKED"), green_checks());
        assert_eq!(
            changes,
            "进行中 · 评审要求修改 · merge blocked · checks 3✓ · head 255e5c0"
        );
        assert!(!changes.contains("review changes requested"), "{changes}");
        // `merge behind` is not a restatement of any reason, so it stays.
        let behind = blocked(None, Some("BEHIND"), named_failing_checks());
        assert_eq!(
            behind,
            "进行中 · 检查失败 · merge behind · checks 1✓/2✗ · head 255e5c0"
        );
        // All three: conflict first (it blocks the merge outright), then the
        // failing check, then the review.
        let all = blocked(
            Some("CHANGES_REQUESTED"),
            Some("DIRTY"),
            named_failing_checks(),
        );
        assert_eq!(
            all,
            "进行中 · 合并冲突 · 检查失败 · 评审要求修改 · \
             checks 1✓/2✗ · head 255e5c0"
        );
        let at = |reason: &str| all.find(reason).unwrap_or_else(|| panic!("{reason}"));
        assert!(at("合并冲突") < at("检查失败"));
        assert!(at("检查失败") < at("评审要求修改"));
    }

    /// Every line LEADS with its state word — a blocker never replaces it, it
    /// follows — and no line says "needs you": that vocabulary died with the
    /// `needs` token.
    #[test]
    fn every_state_line_leads_with_the_state_word_and_no_line_says_needs() {
        let statuses = [
            pr_status(&pr_fixture(
                "OPEN",
                false,
                None,
                None,
                Some("CLEAN"),
                green_checks(),
            )),
            pr_status(&pr_fixture(
                "OPEN",
                false,
                None,
                Some("APPROVED"),
                Some("CLEAN"),
                pending_checks(),
            )),
            pr_status(&pr_fixture(
                "OPEN",
                false,
                None,
                None,
                Some("BLOCKED"),
                green_checks(),
            )),
            pr_status(&pr_fixture(
                "OPEN",
                false,
                None,
                Some("CHANGES_REQUESTED"),
                Some("DIRTY"),
                mixed_checks(),
            )),
            pr_status(&pr_fixture(
                "OPEN",
                true,
                None,
                None,
                Some("CLEAN"),
                green_checks(),
            )),
            pr_status(&pr_fixture(
                "CLOSED",
                false,
                Some("2026-01-02T03:04:05Z"),
                None,
                None,
                json!([]),
            )),
            pr_status(&pr_fixture("CLOSED", false, None, None, None, json!([]))),
            LinkStatus::unknown(),
        ];
        // Every state the palette can paint, so the assertion below really is
        // "for any state" and not for the one shape that was convenient. A
        // blocked status (the fourth) paints the same token as its unblocked
        // sibling: the blocker is the other axis.
        assert_eq!(
            statuses
                .iter()
                .map(|status| status.state)
                .collect::<Vec<_>>(),
            [READY, APPROVED, OPEN, OPEN, DRAFT, MERGED, CLOSED, UNKNOWN]
        );
        for status in &statuses {
            assert!(
                // The word the dot's colour stands for comes first, every time.
                status.state_line.starts_with(word(status.state)),
                "{}: {}",
                status.state,
                status.state_line
            );
            assert!(
                !status.state_line.to_ascii_uppercase().contains("NEEDS"),
                "{}: {}",
                status.state,
                status.detail
            );
            assert!(
                !status.detail.to_ascii_uppercase().contains("NEEDS"),
                "{}: {}",
                status.state,
                status.detail
            );
        }
        // The blocked ones are blocked, and the terminal ones are not painted
        // as a request for anything.
        assert_eq!(
            statuses.iter().filter(|status| status.blocked).count(),
            1,
            "only the CHANGES_REQUESTED + DIRTY fixture is blocked; the states \
             themselves are the seven lifecycle tokens, unchanged by it"
        );
        for terminal in &statuses[5..7] {
            assert!(
                !is_terminal(terminal.state) || terminal.blockers.is_empty(),
                "{}: {}",
                terminal.state,
                terminal.state_line
            );
        }
    }

    /// A CANCELLED (or STALE) run did not finish — usually superseded by a
    /// later run of the same name — so it is not a failing check: it paints no
    /// orange and enters no watcher baseline. Real shape:
    /// `greptimeteam/greptimedb#10721`.
    #[test]
    fn a_cancelled_run_is_not_a_failing_check() {
        let status = pr_status(&real_cancelled_pr());
        assert_eq!(status.failing, Vec::<String>::new());
        assert_eq!(
            status.watch.expect("a watched PR").failing,
            Vec::<String>::new()
        );
        // Nothing in the way: no `检查失败` blocker word, no `✗`, and the
        // state is the in-flight `open` of a PR whose only open question is
        // its review.
        assert!(!status.blocked, "{}", status.state_line);
        assert_eq!(status.state, OPEN);
        assert_eq!(
            status.state_line,
            "进行中 · merge blocked · review review required · checks 50✓ · head 255e5c0"
        );
        assert!(!status.state_line.contains('✗'), "{}", status.state_line);
        assert!(
            !status.state_line.contains("检查失败"),
            "{}",
            status.state_line
        );
        // The same rollup the chip paints is the watcher's observation: no
        // false "check started failing" notification either.
        let rollup = real_cancelled_pr()["statusCheckRollup"].clone();
        let counts = checks(Some(&rollup)).expect("a rollup");
        assert_eq!((counts.good, counts.failed, counts.pending), (50, 0, 0));
        assert_eq!(counts.label(), "checks 50✓");
    }

    /// The superseded run alone: four runs of one name, one CANCELLED and
    /// three SUCCESS, is four good checks and a green PR.
    #[test]
    fn a_superseded_run_leaves_the_rollup_green() {
        let rollup = json!([
            completed("Semantic PR title", "CANCELLED"),
            completed("Semantic PR title", "SUCCESS"),
            completed("Semantic PR title", "SUCCESS"),
            completed("Semantic PR title", "SUCCESS"),
        ]);
        let counts = checks(Some(&rollup)).expect("a rollup");
        assert_eq!((counts.good, counts.failed, counts.pending), (4, 0, 0));
        assert_eq!(counts.label(), "checks 4✓");
        assert!(failing_names(Some(&rollup)).is_empty());
        let status = pr_status(&pr_fixture(
            "OPEN",
            false,
            None,
            Some("APPROVED"),
            Some("CLEAN"),
            rollup,
        ));
        assert!(!status.blocked, "{}", status.state_line);
        assert_eq!(status.state, READY);
        assert!(status.failing.is_empty());
    }

    /// A real failure next to a cancelled run: exactly the real one is named,
    /// so the popover and the baseline still point at what broke.
    #[test]
    fn a_real_failure_beside_a_cancelled_run_is_the_only_failing_name() {
        let rollup = json!([
            completed("Semantic PR title", "CANCELLED"),
            completed("Semantic PR title", "SUCCESS"),
            completed("Semantic PR title", "SUCCESS"),
            completed("Semantic PR title", "SUCCESS"),
            completed("build", "FAILURE"),
        ]);
        assert_eq!(failing_names(Some(&rollup)), ["build"]);
        let counts = checks(Some(&rollup)).expect("a rollup");
        assert_eq!((counts.good, counts.failed, counts.pending), (4, 1, 0));
        let status = pr_status(&pr_fixture(
            "OPEN",
            false,
            None,
            Some("REVIEW_REQUIRED"),
            Some("BLOCKED"),
            rollup,
        ));
        assert_eq!(status.state, OPEN);
        assert!(status.blocked);
        assert_eq!(
            status.state_line,
            "进行中 · 检查失败 · merge blocked · review review required · \
             checks 4✓/1✗ · head 255e5c0"
        );
        assert_eq!(status.failing, ["build"]);
        assert_eq!(status.watch.expect("a watched PR").failing, ["build"]);
    }

    /// A lone CANCELLED or STALE run is completed-and-not-blocking: neither
    /// failed nor pending, so it does not keep an otherwise green PR from
    /// being green.
    #[test]
    fn a_lone_cancelled_or_stale_run_is_neither_failed_nor_pending() {
        for conclusion in ["CANCELLED", "STALE"] {
            let rollup = json!([completed("Semantic PR title", conclusion)]);
            let counts = checks(Some(&rollup)).expect("a rollup");
            assert_eq!(
                (counts.good, counts.failed, counts.pending),
                (1, 0, 0),
                "{conclusion}"
            );
            assert!(failing_names(Some(&rollup)).is_empty(), "{conclusion}");
            let status = pr_status(&pr_fixture(
                "OPEN",
                false,
                None,
                None,
                Some("CLEAN"),
                rollup,
            ));
            assert!(!status.blocked, "{conclusion}");
            assert_eq!(status.state, READY, "{conclusion}");
            assert_eq!(
                status.state_line, "可合 · merge clean · checks 1✓ · head 255e5c0",
                "{conclusion}"
            );
        }
    }

    /// Only a completed run that genuinely failed is a failing check; the
    /// baseline list is otherwise unchanged.
    #[test]
    fn only_genuine_failures_are_failing_names() {
        for conclusion in ["FAILURE", "TIMED_OUT", "ACTION_REQUIRED", "STARTUP_FAILURE"] {
            let rollup = json!([completed("build", conclusion)]);
            assert_eq!(failing_names(Some(&rollup)), ["build"], "{conclusion}");
            assert_eq!(checks(Some(&rollup)).expect("a rollup").failed, 1);
        }
        // Still running: pending, never failed.
        for status in ["IN_PROGRESS", "QUEUED", "WAITING", "PENDING", ""] {
            let rollup = json!([{
                "__typename": "CheckRun",
                "name": "build",
                "status": status,
                "conclusion": "",
            }]);
            assert!(failing_names(Some(&rollup)).is_empty(), "{status}");
            assert_eq!(checks(Some(&rollup)).expect("a rollup").pending, 1);
        }
        // A status context keeps its own vocabulary.
        for (state, failed) in [
            ("ERROR", true),
            ("FAILURE", true),
            ("PENDING", false),
            ("EXPECTED", false),
            ("SUCCESS", false),
        ] {
            let rollup = json!([{
                "__typename": "StatusContext",
                "context": "cla/google",
                "state": state,
            }]);
            let counts = checks(Some(&rollup)).expect("a rollup");
            assert_eq!(counts.failed, u32::from(failed), "{state}");
            assert_eq!(
                failing_names(Some(&rollup)),
                if failed {
                    vec!["cla/google"]
                } else {
                    Vec::new()
                },
                "{state}"
            );
        }
    }

    #[test]
    fn only_github_pr_and_issue_urls_have_a_target() {
        assert!(target_of("pr", "https://github.com/acme/widget/pull/27").is_pr());
        assert!(!target_of("issue", "https://github.com/acme/widget/issues/22").is_pr());
        assert!(!target_of("stack", "https://github.com/acme/widget/stack/10811").is_pr());
        assert_eq!(
            target_of("pr", "https://github.com/acme/widget/pull/27").key(),
            "https://github.com/acme/widget/pull/27"
        );
        for (kind, url) in [
            ("link", "https://github.com/acme/widget/pull/27"),
            ("pr", "https://gitlab.com/acme/widget/pull/27"),
            ("pr", "https://github.com/acme/widget/compare/main...dev"),
            ("pr", "https://github.com/acme/widget/pull/27/files"),
            ("pr", "https://github.com/acme/widget/pull/not-a-number"),
            ("issue", "https://github.com/acme/widget/pull/27"),
        ] {
            assert!(target(kind, url).is_none(), "{kind} {url}");
        }
    }

    /// A stack is its OWN object with its OWN number space: `/stack/N` is a
    /// target of kind `stack`, `/pulls/N` answers 404 for that number, and
    /// nothing about the shape may be guessed. Every refusal below is a shape
    /// that would otherwise file a chip (and a cached observation) against an
    /// object that does not exist.
    #[test]
    fn only_github_stack_urls_have_a_stack_target() {
        let stack = target_of("stack", "https://github.com/acme/widget/stack/10811");
        assert_eq!(stack.kind, Kind::Stack);
        assert_eq!(stack.repo, "acme/widget");
        assert_eq!(stack.number, "10811");
        assert_eq!(stack.key(), "https://github.com/acme/widget/stack/10811");
        // `/stacks/N` is the API spelling of the same object, and the host is
        // matched like every other object's.
        assert!(target("stack", "https://github.com/acme/widget/stacks/10811").is_some());
        assert!(target("stack", "https://www.github.com/acme/widget/stack/10811").is_some());
        for url in [
            // another forge, a port, a nested path, a non-numeric number
            "https://gitlab.com/acme/widget/stack/10811",
            "https://github.com:8443/acme/widget/stack/10811",
            "https://github.com/acme/widget/stack/10811/files",
            "https://github.com/acme/widget/stack/not-a-number",
            "https://github.com/acme/widget/pull/10811",
            "https://github.com/acme/widget",
        ] {
            assert!(target("stack", url).is_none(), "{url}");
        }
    }

    /// The two number spaces never trade markers: a stack number is `⧉10811`,
    /// and a PR/issue number keeps its `#`.
    #[test]
    fn a_stack_number_wears_its_own_marker() {
        let none = crate::config::RefAbbr::default();
        let stack = "https://github.com/acme/widget/stack/10811";
        assert_eq!(
            ref_short("stack", stack, Some("acme/widget"), &none).as_deref(),
            Some("\u{29c9}10811")
        );
        assert_eq!(ref_short("stack", stack, Some("acme/other"), &none), None);
        assert_eq!(number_marker("stack"), "\u{29c9}");
        assert_eq!(number_marker("pr"), "#");
        assert_eq!(number_marker("issue"), "#");
    }

    #[test]
    fn only_the_sessions_own_repository_is_shortened() {
        let none = crate::config::RefAbbr::default();
        let url = "https://github.com/acme/widget/pull/27";
        assert_eq!(
            ref_short("pr", url, Some("acme/widget"), &none).as_deref(),
            Some("#27")
        );
        assert_eq!(ref_short("pr", url, Some("acme/other"), &none), None);
        // No resolvable origin: no claim of "same repository".
        assert_eq!(ref_short("pr", url, None, &none), None);
        // A plain link or a foreign host is never shortened.
        assert_eq!(
            ref_short(
                "link",
                "https://acme/widget/pull/27",
                Some("acme/widget"),
                &none
            ),
            None
        );
    }

    /// `[ref_abbr]` replaces exactly the `owner/repo` prefix — a configured
    /// repository reads `EE#27` / `EE⧉10811`, an unconfigured one keeps `None`
    /// (the caller then prints the full label), and the session's OWN
    /// repository keeps the bare number even when it is abbreviated.
    #[test]
    fn a_configured_abbreviation_replaces_the_repository_prefix() {
        let abbr = crate::config::RefAbbr::parse(
            &[
                ("EE".to_owned(), "acme/widget".to_owned()),
                (
                    "gt".to_owned(),
                    "https://github.com/GreptimeTeam/greptimedb".to_owned(),
                ),
            ]
            .into_iter()
            .collect(),
        )
        .unwrap();
        assert_eq!(
            ref_short("pr", "https://github.com/acme/widget/pull/123", None, &abbr).as_deref(),
            Some("EE#123")
        );
        assert_eq!(
            ref_short(
                "pr",
                "https://github.com/acme/widget/pull/123",
                Some("acme/else"),
                &abbr
            )
            .as_deref(),
            Some("EE#123")
        );
        // The session's own repository beats the abbreviation: `same_repo`
        // is what makes a branch's own `#27` readable.
        assert_eq!(
            ref_short(
                "pr",
                "https://github.com/acme/widget/pull/123",
                Some("Acme/Widget"),
                &abbr
            )
            .as_deref(),
            Some("#123")
        );
        assert_eq!(
            ref_short(
                "stack",
                "https://github.com/greptimeteam/greptimedb/stack/66",
                None,
                &abbr
            )
            .as_deref(),
            Some("gt\u{29c9}66")
        );
        // A third repository with no configured name keeps the full label.
        assert_eq!(
            ref_short("pr", "https://github.com/acme/other/pull/5", None, &abbr),
            None
        );
    }

    /// One stack document shaped like `gh api repos/{o}/{r}/stacks/{n}`
    /// returns it: `open` is the stack's own flag, and each layer carries the
    /// three fields the mapper reads (`state`, `draft`, `merged_at`).
    fn stack_fixture(open: bool, layers: &[(u64, &str, bool, bool)]) -> Value {
        json!({
            "number": 10811,
            "open": open,
            "base": {"ref": "main"},
            "pull_requests": layers
                .iter()
                .map(|(number, state, draft, merged)| {
                    json!({
                        "number": number,
                        "state": state,
                        "draft": draft,
                        // REST reports a merged PR as `state: "closed"` PLUS
                        // `merged_at`, so these two are read together.
                        "merged_at": if *merged { json!("2026-11-24T22:39:52Z") } else { Value::Null },
                        "head": {"ref": format!("fix/{number}")},
                    })
                })
                .collect::<Vec<_>>(),
        })
    }

    /// The layer numbers of one observation, bottom → top.
    fn layer_numbers(status: &LinkStatus) -> Vec<u64> {
        status
            .layers
            .as_ref()
            .expect("a stack observation carries its layers")
            .iter()
            .map(|layer| layer.number)
            .collect()
    }

    /// The real documents, exactly as `gh api repos/{owner}/{repo}/stacks/{N}`
    /// returned them (greptimeteam/greptimedb 10811/10802/10494 and
    /// cli/cli 13956). A hand-written fixture would only test the shape this
    /// code ALREADY believes in.
    fn real_stack(number: &str) -> Value {
        serde_json::from_str(match number {
            "10811" => include_str!("../tests/fixtures/stacks/10811.json"),
            "10802" => include_str!("../tests/fixtures/stacks/10802.json"),
            "10494" => include_str!("../tests/fixtures/stacks/10494.json"),
            "13956" => include_str!("../tests/fixtures/stacks/13956.json"),
            other => panic!("no fixture for stack {other}"),
        })
        .expect("a real stack document is JSON")
    }

    /// The chip's dot for a stack, decided by its LAYERS and never by a second
    /// read: all merged is merged, all closed is closed, a partly landed stack
    /// is in flight, and a stack of open layers is described by its BOTTOM one.
    #[test]
    fn a_stack_state_comes_from_its_layers_and_never_from_a_guess() {
        let state = |open, layers: &[(u64, &str, bool, bool)]| {
            stack_status(&stack_fixture(open, layers)).state
        };
        // Every layer landed: merged, whatever the stack's own flag says.
        assert_eq!(
            state(
                false,
                &[(1, "closed", false, true), (2, "closed", false, true)]
            ),
            MERGED
        );
        // Every layer closed WITHOUT merging: closed (and blocked).
        assert_eq!(
            state(
                false,
                &[(1, "closed", false, false), (2, "closed", false, false)]
            ),
            CLOSED
        );
        // One landed, one in flight: the stack is being landed layer by layer.
        assert_eq!(
            state(
                true,
                &[(1, "closed", false, true), (2, "open", false, false)]
            ),
            OPEN
        );
        // A real stack that ended with one merged layer and one closed one:
        // the stack's OWN `open: false` is the only thing that can say so.
        assert_eq!(
            state(
                false,
                &[(1, "closed", false, true), (2, "closed", false, false)]
            ),
            CLOSED
        );
        // Every layer open: the BOTTOM one decides, because nothing above it
        // can merge first. A draft on top does not hold the stack back.
        assert_eq!(state(true, &[(1, "open", true, false)]), DRAFT);
        assert_eq!(
            state(true, &[(1, "open", true, false), (2, "open", true, false)]),
            DRAFT
        );
        assert_eq!(
            state(true, &[(1, "open", false, false), (2, "open", true, false)]),
            OPEN
        );
        // A three-layer stack whose bottom has already merged: the FIRST layer
        // that has not landed decides, exactly like an all-open stack — the
        // merged one below it changes nothing about what happens next.
        assert_eq!(
            state(
                true,
                &[
                    (1, "closed", false, true),
                    (2, "open", true, false),
                    (3, "open", false, false),
                ]
            ),
            DRAFT
        );
        assert_eq!(
            state(
                true,
                &[
                    (1, "closed", false, true),
                    (2, "open", false, false),
                    (3, "open", true, false),
                ]
            ),
            OPEN,
            "a draft ABOVE the deciding layer holds nothing back"
        );
    }

    /// The dot and the detail row are the SAME answer: whatever layer the state
    /// was read from is the layer the line names, so a stack cannot be painted
    /// `进行中` over a row that says `底层 #2 草稿`.
    #[test]
    fn a_stacks_dot_and_its_detail_row_never_disagree() {
        let status = stack_status(&stack_fixture(
            true,
            &[
                (10803, "closed", false, true),
                (10804, "open", true, false),
                (10691, "open", false, false),
            ],
        ));
        assert_eq!(status.state, DRAFT, "the draft layer is what happens next");
        assert!(
            status.state_line.starts_with("草稿"),
            "the line leads with the same word: {}",
            status.state_line
        );
        assert!(
            status.state_line.contains("底层 #10804 草稿"),
            "and names that very layer: {}",
            status.state_line
        );
        // A terminal stack has no deciding layer, so no `底层` row either.
        let merged = stack_status(&stack_fixture(
            false,
            &[(1, "closed", false, true), (2, "closed", false, true)],
        ));
        assert_eq!(merged.state, MERGED);
        assert!(
            !merged.state_line.contains("底层"),
            "a fully landed stack names no next layer: {}",
            merged.state_line
        );
    }

    /// A layer closed without being merged is the ONE blocker a stack document
    /// can show, and it is reported as such: the word rides in the line (a
    /// live stack) and in `blockers`, which is what the chip's tooltip and the
    /// `link_ref` tool read.
    #[test]
    fn a_closed_layer_blocks_the_stack_and_says_so() {
        let status = stack_status(&stack_fixture(
            true,
            &[
                (10803, "open", false, false),
                (10804, "closed", false, false),
                (10691, "open", false, false),
            ],
        ));
        assert_eq!(status.state, OPEN);
        assert!(status.blocked);
        assert_eq!(status.blockers, vec![LAYER_CLOSED]);
        assert!(
            status.state_line.starts_with("进行中 · 层已关闭"),
            "the reason follows the state word: {}",
            status.state_line
        );
        assert!(
            status.state_line.contains("3 层") && status.state_line.contains("底层 #10803"),
            "{}",
            status.state_line
        );
        // A TERMINAL stack lists no reason (the same rule a merged PR has),
        // while the `blocked` AXIS keeps what the document said.
        let closed = stack_status(&real_stack("13956"));
        assert_eq!(closed.state, CLOSED);
        assert!(closed.blocked, "a closed layer is still what happened");
        assert!(closed.blockers.is_empty(), "{}", closed.state_line);
        assert!(!closed.state_line.contains(LAYER_CLOSED));
        // Nothing closed: nothing in the way.
        let draft = stack_status(&real_stack("10811"));
        assert!(!draft.blocked && draft.blockers.is_empty());
    }

    /// A layer whose document carries no `title` / `head.ref` keeps both
    /// fields ABSENT — "not read" is not an empty string, and the wire does
    /// not gain a field nobody answered.
    #[test]
    fn a_layer_without_a_title_or_head_keeps_them_absent() {
        // A layer document that carries NEITHER field: both stay absent.
        let bare = json!({
            "number": 1,
            "open": true,
            "pull_requests": [{"number": 10803, "state": "open", "draft": true, "merged_at": null}],
        });
        let status = stack_status(&bare);
        let layer = &status.layers.as_ref().expect("layers")[0];
        assert_eq!(layer.title, None);
        assert_eq!(layer.head_ref, None);
        let json = serde_json::to_value(&status).unwrap();
        assert!(
            json["layers"][0].get("title").is_none() && json["layers"][0].get("head_ref").is_none(),
            "{json}"
        );
        // A blank title is not a title either.
        let blank = json!({
            "number": 1,
            "open": true,
            "pull_requests": [{
                "number": 7, "state": "open", "draft": false, "merged_at": null,
                "title": "   ", "head": {"ref": ""},
            }],
        });
        let blank_status = stack_status(&blank);
        let layer = &blank_status.layers.as_ref().expect("layers")[0];
        assert_eq!(layer.title, None, "a blank title was never read");
        assert_eq!(layer.head_ref, None, "a blank branch was never read");
    }

    /// `merged_at` is THREE-valued, and the third answer is "cannot tell": a
    /// closed layer whose merge time is missing, blank, not a string, or not an
    /// RFC 3339 timestamp (`not-a-date`) makes the WHOLE stack `unknown` — ANY
    /// non-blank string is not a merge time. Believing an unreadable field would
    /// report a closed layer as "closed without merging" (a blocker nobody saw)
    /// or, worse, call the whole stack `merged` on the strength of a typo, and
    /// an open layer that also carries a merge time is a document contradicting
    /// itself, while a state token this does not know must never be classified
    /// from the merge time alone.
    #[test]
    fn a_layer_whose_merge_state_is_unreadable_makes_the_whole_stack_unknown() {
        let layer = |extra: Value| {
            let mut entry = json!({"number": 7, "draft": false});
            if let (Some(entry), Some(extra)) = (entry.as_object_mut(), extra.as_object()) {
                for (key, value) in extra {
                    entry.insert(key.clone(), value.clone());
                }
            }
            json!({"number": 1, "open": true, "pull_requests": [entry]})
        };
        for unreadable in [
            // `merged_at` absent, blank, numeric, an object, a list, a bool.
            layer(json!({"state": "closed"})),
            layer(json!({"state": "closed", "merged_at": ""})),
            layer(json!({"state": "closed", "merged_at": 1_700_000_000})),
            layer(json!({"state": "closed", "merged_at": {"at": "x"}})),
            layer(json!({"state": "closed", "merged_at": ["x"]})),
            layer(json!({"state": "closed", "merged_at": false})),
            // A string that is not a timestamp is not a merge time: `merged`
            // for the whole stack on the strength of a typo is the failure this
            // answer exists to prevent.
            layer(json!({"state": "closed", "merged_at": "not-a-date"})),
            layer(json!({"state": "closed", "merged_at": "2026-11-24"})),
            layer(json!({"state": "closed", "merged_at": "2026-11-24T22:39:52"})),
            // A state GitHub does not use for a pull request, reachable only
            // if the merge time were trusted first.
            layer(json!({"state": "locked", "merged_at": "2026-11-24T22:39:52Z"})),
            layer(json!({"state": "merged", "merged_at": "2026-11-24T22:39:52Z"})),
            // An OPEN layer carrying a merge time contradicts itself.
            layer(json!({"state": "open", "merged_at": "2026-11-24T22:39:52Z"})),
        ] {
            assert_eq!(
                stack_status(&unreadable),
                LinkStatus::unknown(),
                "{unreadable}"
            );
        }
        // The two READABLE answers still work: an explicit `null` is "closed
        // without merging" (that is what makes it a blocker), and a timestamp
        // is "merged".
        let closed = stack_status(&layer(json!({"state": "closed", "merged_at": null})));
        assert_eq!(closed.state, CLOSED);
        assert!(closed.blocked, "explicitly unmerged: {closed:?}");
        let merged = stack_status(&layer(
            json!({"state": "closed", "merged_at": "2026-08-04T11:47:12Z"}),
        ));
        assert_eq!(merged.state, MERGED);
        assert!(!merged.blocked);
        // A timestamp with an offset (not just `Z`) is a timestamp too.
        let offset = stack_status(&layer(
            json!({"state": "closed", "merged_at": "2026-08-04T19:47:12+08:00"}),
        ));
        assert_eq!(offset.state, MERGED);
    }

    /// A document this cannot read is `unknown` — no dot, no layers, no claim.
    #[test]
    fn an_unreadable_stack_document_is_unknown() {
        for broken in [
            json!({}),
            json!({"number": 10811, "open": true}),
            json!({"number": 10811, "pull_requests": {}}),
            // No layers: nothing to describe.
            json!({"number": 10811, "open": true, "pull_requests": []}),
            // A layer without a boolean `draft` cannot be classified.
            json!({"number": 10811, "pull_requests": [{"number": 1, "state": "open"}]}),
            // A state token a pull request never has.
            json!({"number": 10811, "pull_requests": [
                {"number": 1, "state": "open", "draft": false},
                {"number": 2, "state": "locked", "draft": false},
            ]}),
            // A layer without a number is not a layer.
            json!({"number": 10811, "pull_requests": [{"state": "open", "draft": false}]}),
        ] {
            assert_eq!(stack_status(&broken), LinkStatus::unknown(), "{broken}");
        }
    }

    /// The wire shape: a stack carries `layers`, a pull request does not — and
    /// neither gains a field the other already had.
    #[test]
    fn a_stack_serializes_its_layers_and_a_pr_does_not() {
        let stack = stack_status(&real_stack("10811"));
        let json = serde_json::to_value(&stack).unwrap();
        assert_eq!(json["state"], DRAFT);
        let layers = json["layers"].as_array().expect("a stack has layers");
        assert_eq!(layers.len(), 4);
        assert_eq!(layers[0]["number"], 10803);
        assert_eq!(layers[0]["state"], DRAFT);
        assert_eq!(layers[0]["draft"], true);
        // The stack document carries each layer's own title and head branch,
        // so BOTH travel with the layer, byte for byte as GitHub wrote them
        // (the chip does not render them; nothing here is re-typed).
        assert_eq!(
            layers[0]["title"],
            "feat(mito2,query): read each row by the cursor of the piece it belongs to"
        );
        assert_eq!(layers[0]["head_ref"], "fix/seqrange-per-piece-reads");
        assert_eq!(
            layers[3]["head_ref"], "rebuild/scan-identity-on-c",
            "the TOP layer keeps its own branch: {layers:?}"
        );
        assert!(json.get("blocked").is_none(), "nothing blocked: {json}");
        let pr = serde_json::to_value(pr_status(&pr_fixture(
            "OPEN",
            false,
            None,
            None,
            Some("CLEAN"),
            green_checks(),
        )))
        .unwrap();
        assert!(pr.get("layers").is_none(), "a PR has no layers: {pr}");
        assert_eq!(pr["state"], READY, "the PR shape is unchanged: {pr}");
    }

    /// The real stacks, mapped. These are the numbers a human reads off the
    /// chip, checked against documents GitHub actually served.
    #[test]
    fn real_stacks_map_to_the_state_a_human_sees() {
        // greptimeteam/greptimedb#10811: four draft layers, nothing merged.
        let status = stack_status(&real_stack("10811"));
        assert_eq!(status.state, DRAFT);
        assert!(!status.blocked);
        assert_eq!(layer_numbers(&status), [10803, 10804, 10691, 10810]);
        assert!(
            status
                .state_line
                .starts_with("草稿 · 4 层 · 4 草稿 · 底层 #10803 草稿"),
            "{}",
            status.state_line
        );
        // #10802: two open layers, then a draft on TOP — the bottom layer is
        // not a draft, so the stack is in flight, not a draft.
        let status = stack_status(&real_stack("10802"));
        assert_eq!(status.state, OPEN);
        assert!(!status.blocked);
        assert_eq!(layer_numbers(&status), [10797, 10798, 10799]);
        // #10494: one merged layer and two in flight.
        let status = stack_status(&real_stack("10494"));
        assert_eq!(status.state, OPEN);
        assert!(!status.blocked);
        assert_eq!(layer_numbers(&status), [10109, 10493, 10632]);
        assert_eq!(status.layers.as_ref().unwrap()[0].state, MERGED);
        assert!(
            status.state_line.contains("1 已合并"),
            "{}",
            status.state_line
        );
    }

    /// The command path: ONE `gh api repos/{owner}/{repo}/stacks/{N}` read for
    /// the whole stack. The layers come from that same document, so a stack
    /// never fans out into one PR read per layer (which would be N times the
    /// rate limit for one chip). A refused or unreadable answer is `unknown`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stack_is_one_api_read_and_fails_closed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let path = dir.path().join("gh");
        let body = format!(
            "echo \"$@\" >> '{log}'\ncat <<'EOF'\n{stack}\nEOF",
            log = log.display(),
            stack = real_stack("10811"),
        );
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = path.display().to_string();
        let target = target_of(
            "stack",
            "https://github.com/greptimeteam/greptimedb/stack/10811",
        );
        let status = gh_status_with(&program, &target).await;
        assert_eq!(status.state, DRAFT);
        assert_eq!(layer_numbers(&status), [10803, 10804, 10691, 10810]);
        let asked = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            asked.lines().collect::<Vec<_>>(),
            ["api repos/greptimeteam/greptimedb/stacks/10811"],
            "one read for the whole stack, never one per layer"
        );
        // A 404 (a stack number is not a PR number) and a non-JSON answer are
        // both `unknown`, exactly like a PR's.
        let refused = "#!/bin/sh\necho 'gh: Not Found (HTTP 404)' >&2; exit 1\n";
        std::fs::write(&path, refused).unwrap();
        assert_eq!(
            gh_status_with(&program, &target).await,
            LinkStatus::unknown()
        );
        std::fs::write(&path, "#!/bin/sh\necho 'not json'\n").unwrap();
        assert_eq!(
            gh_status_with(&program, &target).await,
            LinkStatus::unknown()
        );
    }

    /// A missing CLI (or one that is not executable) is `unknown`, not a
    /// failed request.
    #[tokio::test]
    async fn a_missing_gh_is_unknown() {
        let target = target_of("pr", "https://github.com/acme/widget/pull/27");
        let status = gh_status_with("/nonexistent/gh-for-e-agent-tests", &target).await;
        assert_eq!(status, LinkStatus::unknown());
    }

    /// The real command path: parse a fixture answer, and fail closed on a
    /// non-zero exit or on a non-JSON answer.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_command_path_parses_gh_and_fails_closed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
        };
        let target = target_of("pr", "https://github.com/acme/widget/pull/27");
        let answer = pr_fixture("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let ok = script("gh-ok", &format!("cat <<'EOF'\n{answer}\nEOF"));
        assert_eq!(gh_status_with(&ok, &target).await.state, READY);
        let refused = script("gh-refused", "echo 'gh: Not Found (HTTP 404)' >&2; exit 1");
        assert_eq!(gh_status_with(&refused, &target).await.state, UNKNOWN);
        let noisy = script("gh-noisy", "echo 'not json'");
        assert_eq!(gh_status_with(&noisy, &target).await.state, UNKNOWN);
    }

    /// What `gh` is actually asked: the PR field list carries the diff size
    /// (the popover's `+N / −M` row), and the ISSUE field list does not — `gh`
    /// rejects a `--json` field the object does not have, so an issue can
    /// never be asked for `additions`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pr_is_asked_for_its_diff_size_and_an_issue_is_not() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let path = dir.path().join("gh");
        let body = format!(
            "echo \"$@\" >> '{log}'\n\
             case \"$1\" in\n\
               pr) cat <<'EOF'\n{pr}\nEOF\n    ;;\n\
               issue) cat <<'EOF'\n{issue}\nEOF\n    ;;\n\
               *) echo 'not json' ;;\n\
             esac",
            log = log.display(),
            pr = pr_fixture("OPEN", false, None, None, Some("CLEAN"), green_checks()),
            issue = json!({"state": "OPEN", "title": "Crash on start"}),
        );
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = path.display().to_string();
        let pr = target_of("pr", "https://github.com/acme/widget/pull/27");
        assert_eq!(gh_status_with(&program, &pr).await.state, READY);
        let issue = target_of("issue", "https://github.com/acme/widget/issues/22");
        assert_eq!(gh_status_with(&program, &issue).await.state, OPEN);

        let args = std::fs::read_to_string(&log).unwrap();
        let line = |what: &str| {
            args.lines()
                .find(|line| line.starts_with(&format!("{what} ")))
                .unwrap_or_default()
                .to_owned()
        };
        let asked_pr = line("pr");
        assert!(
            asked_pr.contains("additions,deletions,changedFiles"),
            "{asked_pr}"
        );
        let asked_issue = line("issue");
        assert!(asked_issue.contains("state,title"), "{asked_issue}");
        assert!(
            !asked_issue.contains("additions"),
            "an issue has no diff size to ask about: {asked_issue}"
        );
    }

    /// A `gh` fixture whose `$1` says which call this is: `pr`/`issue` (the
    /// document view) or `api` (the staged GraphQL read), so one script can
    /// answer a whole staged observation.
    #[cfg(unix)]
    fn staged_fixture(dir: &std::path::Path, name: &str, pr: &Value, api: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        let body = format!(
            "case \"$1\" in\n  api)\n{api}\n    ;;\n  *)\n    cat <<'EOF'\n{pr}\nEOF\n    ;;\nesac"
        );
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    /// One `reviewThreads` page as `gh api -i` prints it: status line, headers,
    /// blank line, GraphQL body.
    fn thread_answer(nodes: Value, has_next: bool) -> String {
        let doc = json!({"data": {"repository": {"pullRequest": {"reviewThreads": {
            "pageInfo": {"hasNextPage": has_next, "endCursor": "CURSOR"},
            "nodes": nodes,
        }}}}});
        format!("printf 'HTTP/2.0 200 OK\\r\\n\\r\\n%s' '{doc}'")
    }

    /// The pure half of the thread read: one page maps onto its unresolved
    /// count and its continuation, and a page that cannot be read is `None` —
    /// the caller's "unknown", never zero.
    #[test]
    fn a_thread_page_maps_the_unresolved_count_and_its_continuation() {
        let page = |nodes: Value, has_next: bool| {
            json!({"data": {"repository": {"pullRequest": {"reviewThreads": {
                "pageInfo": {"hasNextPage": has_next, "endCursor": "CURSOR"},
                "nodes": nodes,
            }}}}})
        };
        // Zero unresolved: every thread is resolved, or there are no threads.
        assert_eq!(
            thread_page(&page(
                json!([{"isResolved": true}, {"isResolved": true}]),
                false
            )),
            Some(ThreadPage {
                unresolved: 0,
                next: None
            })
        );
        assert_eq!(
            thread_page(&page(json!([]), false)),
            Some(ThreadPage {
                unresolved: 0,
                next: None
            })
        );
        // Several unresolved: only the `isResolved: false` nodes count.
        assert_eq!(
            thread_page(&page(
                json!([
                    {"isResolved": false},
                    {"isResolved": true},
                    {"isResolved": false},
                    {"isResolved": false},
                ]),
                false
            )),
            Some(ThreadPage {
                unresolved: 3,
                next: None
            })
        );
        // `hasNextPage` keeps the cursor: the caller must follow it, and the
        // count is not exact until a page says there is no next one.
        assert_eq!(
            thread_page(&page(
                json!([{"isResolved": false}, {"isResolved": true}]),
                true
            )),
            Some(ThreadPage {
                unresolved: 1,
                next: Some("CURSOR".to_owned())
            })
        );
        // A malformed node makes the page unusable: the thread it failed on
        // could have been an unresolved one.
        for broken in [
            json!([{"isResolved": true}, {"isResolved": "false"}]),
            json!([{"isResolved": true}, {"resolved": false}]),
            json!([{"isResolved": true}, null]),
        ] {
            assert_eq!(thread_page(&page(broken, false)), None);
        }
        // A missing field is not "no threads": the whole read is unknown.
        assert_eq!(thread_page(&json!({"data": {"repository": null}})), None);
        assert_eq!(
            thread_page(&json!({"data": {"repository": {"pullRequest": {}}}})),
            None
        );
        // A `200` carrying GraphQL `errors` is a failed read.
        assert_eq!(
            thread_page(&json!({"errors": [{"message": "rate limited"}]})),
            None
        );
    }

    /// The staged walk: pages are followed to their end, and the count is the
    /// sum of the unresolved nodes.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_unresolved_count_follows_every_thread_page() {
        let dir = tempfile::tempdir().unwrap();
        let pr = pr_fixture(
            "OPEN",
            false,
            None,
            Some("APPROVED"),
            Some("CLEAN"),
            green_checks(),
        );
        let first = thread_answer(json!([{"isResolved": false}, {"isResolved": true}]), true);
        let second = thread_answer(json!([{"isResolved": false}, {"isResolved": false}]), false);
        let api = format!(
            "    case \"$*\" in\n      *after:*) {second} ;;\n      *) {first} ;;\n    esac"
        );
        let gh = staged_fixture(dir.path(), "gh-threads", &pr, &api);
        let target = target_of("pr", "https://github.com/acme/widget/pull/27");
        let status = gh_status_with(&gh, &target).await;
        assert_eq!(
            status.unresolved,
            Some(3),
            "1 unresolved on page one + 2 on page two"
        );
        assert!(
            !status.unresolved_capped,
            "the last page said there is none more"
        );
        // The badge counts EVERY page, but the watcher reads only the first
        // one — so the baseline must be that page (`1`, with more advertised),
        // never the `3` the badge shows: a total would look like a change on
        // the add's first poll.
        let watch = status.watch.as_ref().expect("a PR has a baseline");
        assert_eq!(
            watch.unresolved,
            Some(1),
            "the watcher baselines the FIRST thread page, not the badge total"
        );
        assert!(
            watch.unresolved_capped,
            "page one advertised another page, so that count is a floor"
        );
        // The rest of the observation is untouched by the second read.
        assert_eq!(status.state, READY);
        assert!(status.state_line.contains("review approved"));
    }

    /// The cap is a FLOOR, not a failure and not an exact count: the walk
    /// stops after `MAX_THREAD_PAGES` pages and says so.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_thread_walk_that_hits_the_cap_reports_a_floor() {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let pr = pr_fixture("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let page = thread_answer(json!([{"isResolved": false}]), true);
        let api = format!("    echo call >> '{}'\n    {page}", calls.display());
        let gh = staged_fixture(dir.path(), "gh-capped", &pr, &api);
        let target = target_of("pr", "https://github.com/acme/widget/pull/27");
        let status = gh_status_with(&gh, &target).await;
        assert_eq!(
            status.unresolved,
            Some(MAX_THREAD_PAGES as u32),
            "one unresolved thread per page, and the walk stopped at the cap"
        );
        assert!(
            status.unresolved_capped,
            "another page was still advertised"
        );
        let walked = std::fs::read_to_string(&calls).unwrap().lines().count();
        assert_eq!(walked, MAX_THREAD_PAGES, "the cap bounds the walk");
        assert_eq!(status.state, READY, "the floor still keeps the state");
    }

    /// A thread read that fails leaves the count UNKNOWN — never `Some(0)` —
    /// and does not throw away the observation the first read already made.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_thread_read_keeps_the_observation_and_says_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let pr = pr_fixture(
            "OPEN",
            false,
            None,
            Some("APPROVED"),
            Some("CLEAN"),
            green_checks(),
        );
        let refused = staged_fixture(
            dir.path(),
            "gh-threadless",
            &pr,
            "    echo 'gh: API rate limit exceeded (HTTP 403)' >&2; exit 1",
        );
        let target = target_of("pr", "https://github.com/acme/widget/pull/27");
        let status = gh_status_with(&refused, &target).await;
        assert_eq!(status.unresolved, None, "not read is not zero");
        assert!(!status.unresolved_capped, "an unread count is no floor");
        // State, checks, and the review decision still landed.
        assert_eq!(status.state, READY);
        assert!(
            status.state_line.contains("checks 3✓"),
            "{}",
            status.state_line
        );
        assert!(status.state_line.contains("review approved"));
        assert_eq!(
            status
                .watch
                .expect("the baseline still describes the observation")
                .review,
            Some(ReviewDecision::Approved)
        );
    }

    #[tokio::test]
    async fn the_cache_hits_inside_sixty_seconds_and_refetches_after() {
        let cache = StatusCache::default();
        let pr = target_of("pr", "https://github.com/acme/widget/pull/27");
        let other = target_of("pr", "https://github.com/acme/widget/pull/28");
        let calls = AtomicUsize::new(0);
        let fetch = || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { LinkStatus::new(OPEN, vec!["fixture".into()], None) }
        };
        let base = Instant::now();
        for now in [base, base + Duration::from_secs(59)] {
            assert_eq!(status_with(&cache, &pr, now, &fetch).await.state, OPEN);
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "two reads inside 60 seconds are one fetch"
        );
        assert_eq!(status_with(&cache, &other, base, &fetch).await.state, OPEN);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a different link is a different entry"
        );
        assert_eq!(
            status_with(&cache, &pr, base + CACHE_TTL, &fetch)
                .await
                .state,
            OPEN
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "after expiry the status is fetched again"
        );
    }

    /// A rate limit must not become a burst of retries: a failed fetch is
    /// cached like any other answer.
    #[tokio::test]
    async fn a_failed_fetch_is_cached_as_unknown() {
        let cache = StatusCache::default();
        let issue = target_of("issue", "https://github.com/acme/widget/issues/29");
        let calls = AtomicUsize::new(0);
        let failing = || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { LinkStatus::unknown() }
        };
        let now = Instant::now();
        for _ in 0..3 {
            assert_eq!(
                status_with(&cache, &issue, now, &failing).await.state,
                UNKNOWN
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn cached_state_separates_not_looked_from_looked_and_failed() {
        let url = "https://github.com/cache-probe/widget/pull/41";
        // A unique URL: the process-wide cache has no entry for it.
        assert_eq!(cached_state("pr", url), None, "a cold cache is silent");
        seed_for_test("pr", url, status_for_test(READY, None, Vec::new(), None));
        assert_eq!(cached_state("pr", url), Some(READY));
        seed_for_test("pr", url, LinkStatus::unknown());
        assert_eq!(
            cached_state("pr", url),
            Some(UNKNOWN),
            "a failed observation is not a cold cache"
        );
        forget("cache-probe", "pr", url);
        assert_eq!(cached_state("pr", url), None, "removal drops the entry");
        assert!(
            baselines()
                .entries
                .lock()
                .unwrap()
                .get(&Added::new("cache-probe", target_of("pr", url).key()))
                .is_none(),
            "a display observation is never an add-time baseline"
        );
        // A plain link can never have a status.
        assert_eq!(cached_state("link", "https://example.org/x"), None);
    }

    /// The sidebar regression: a link observed once and never re-checked kept
    /// its colour for exactly [`CACHE_TTL`] and then went grey, because the
    /// list endpoint read the chip's fresh-only cache. The chip window may
    /// still expire — that is what `fresh` is for — but the LIST's last known
    /// state must keep answering, with the age that says how old it is.
    #[test]
    fn last_known_state_survives_the_chip_window_with_its_age() {
        let url = "https://github.com/ttl-probe/widget/pull/51";
        let target = target_of("pr", url);
        // A cold cache is "never observed", not "observed long ago".
        assert_eq!(last_known_state("pr", url), None, "a cold cache is silent");

        // Stored 300 s ago: far past the 60 s chip window.
        let stored_at = Instant::now()
            .checked_sub(Duration::from_secs(300))
            .expect("this machine has been up for more than 300 s");
        seed_at_for_test(
            "pr",
            url,
            stored_at,
            status_for_test(READY, None, Vec::new(), None),
        );

        assert!(
            cache().fresh(target.key(), Instant::now()).is_none(),
            "the chip window has expired — this is the 60 s cliff"
        );
        assert_eq!(cached_state("pr", url), None, "the chip path stays strict");

        let known = last_known_state("pr", url).expect("the last known state is still there");
        assert_eq!(
            known.state, READY,
            "the colour does not disappear because the observation got old"
        );
        assert!(
            !known.blocked,
            "and neither axis is invented on the way out"
        );
        assert!(known.blockers.is_empty(), "nor a reason");
        assert!(
            (300..360).contains(&known.age_secs),
            "the age is reported: {}",
            known.age_secs
        );

        // The age arithmetic itself, with no clock involved: an entry stored
        // 185 s before `now` is 185 s old.
        let cache = StatusCache::default();
        let now = Instant::now();
        let mut blocked = status_for_test(OPEN, None, Vec::new(), None);
        blocked.blocked = true;
        blocked.blockers = vec![BLOCKER_WORDS[1]];
        cache.store("owner/repo#1 (pr)", now, blocked);
        let known = cache
            .last_known("owner/repo#1 (pr)", now + Duration::from_secs(185))
            .expect("observed once");
        assert_eq!(
            (known.state, known.blocked, known.age_secs),
            (OPEN, true, 185),
            "the state, the blocker axis and the age are one answer, never three reads"
        );
        assert_eq!(
            known.blockers,
            vec![BLOCKER_WORDS[1]],
            "and the REASON comes from that same entry, in the row that paints the ring"
        );
        assert_eq!(
            cache.last_known("owner/repo#2 (pr)", now),
            None,
            "a link nobody observed has no state, however long the process ran"
        );
    }

    /// The chip's cache-only read and the sidebar's list read are ONE fact:
    /// the same entry, the same state and the same age. Without this the chip
    /// could repaint its dot from a newer answer while its popover still
    /// printed the previous state word, checks and comment count.
    #[test]
    fn the_full_last_known_observation_carries_the_sidebar_s_age() {
        let cache = StatusCache::default();
        let now = Instant::now();
        let mut status = status_for_test(OPEN, None, Vec::new(), None);
        status.blocked = true;
        status.blockers = vec![BLOCKER_WORDS[1]];
        status.failing = vec!["build".to_owned()];
        status.unresolved = Some(2);
        cache.store("owner/repo#7 (pr)", now, status);
        let later = now + Duration::from_secs(185);

        assert_eq!(
            cache
                .last_known("owner/repo#7 (pr)", later)
                .map(|known| { (known.state, known.blocked, known.blockers, known.age_secs) }),
            Some((OPEN, true, vec![BLOCKER_WORDS[1]], 185)),
            "the sidebar's reader: both axes, the reason and the age"
        );
        let (full, age) = cache
            .last_known_full("owner/repo#7 (pr)", later)
            .expect("the same entry answers the chip's cache-only read");
        assert_eq!(
            (full.state, full.blocked, age),
            (OPEN, true, 185),
            "same state, same blocker axis, same age"
        );
        // The whole observation travels: a dot repainted from a new answer
        // must not sit above a popover printing an older one.
        assert_eq!(full.failing, ["build"], "the failing checks travel");
        assert_eq!(full.unresolved, Some(2), "the comment count travels");
        assert_eq!(
            cache.last_known_full("owner/repo#8 (pr)", later),
            None,
            "no observation is no answer for either reader — never an age of 0"
        );
    }

    /// The add-time baseline is captured ONCE: a later display refresh (the
    /// chip, a manual refresh) rewrites the 60-second window and leaves the
    /// baseline alone, so a change between the add and the watcher's first
    /// poll stays reportable. A hit older than the add is fetched again.
    #[tokio::test]
    async fn an_add_captures_its_own_baseline_and_a_refresh_never_replaces_it() {
        let url = "https://github.com/prewarm-probe/widget/pull/42";
        let target = target_of("pr", url);
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let green = status_for_test(READY, None, Vec::new(), None);
        let handle = prewarm_for_test("s1", "pr", url, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            let green = green.clone();
            async move { green }
        })
        .expect("a link is prewarmed");
        handle.await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one add, one fetch");
        assert_eq!(cached_state("pr", url), Some(READY));

        // A manual refresh (or an add from another session) stores the CHIP
        // value only: this session's baseline still says green.
        status_force(cache(), &target, Instant::now(), || async {
            status_for_test(OPEN, None, vec!["build".into()], None)
        })
        .await;
        assert_eq!(cached_state("pr", url), Some(OPEN));
        assert_eq!(
            take_add("s1", &target)
                .await
                .map(|(_, status)| status.state),
            Some(READY),
            "a refresh never replaces the add-time baseline"
        );

        // A hit that landed AFTER the add is a real add-time observation and
        // is reused, so an immediate re-add does not spend a second `gh` call.
        let added = Instant::now();
        let refreshed = status_force(cache(), &target, Instant::now(), || async {
            status_for_test(APPROVED, None, Vec::new(), None)
        })
        .await;
        assert_eq!(refreshed.state, APPROVED);
        let slot = baselines().announce("s2", target.key());
        let reused = prewarm_with(&target, added, Some(slot), || async {
            panic!("a hit stamped after the add is reused");
        })
        .await;
        assert_eq!(reused.state, APPROVED);
        assert_eq!(
            take_add("s2", &target)
                .await
                .map(|(_, status)| status.state),
            Some(APPROVED)
        );

        // A cache hit from BEFORE a new add cannot seed it: the add fetches.
        let later = Instant::now();
        let handle = prewarm_for_test("s3", "pr", url, || async {
            status_for_test(OPEN, None, Vec::new(), None)
        })
        .expect("an add always captures a baseline");
        handle.await.unwrap();
        assert!(
            cache().stamped(target.key()).unwrap().0 >= later,
            "the pre-add hit was replaced by a fresh observation"
        );
        assert_eq!(
            take_add("s3", &target)
                .await
                .map(|(_, status)| status.state),
            Some(OPEN)
        );
        forget("s3", "pr", url);
    }

    /// The add-time hand-off is a SLOT, not a value: the row is published
    /// before `gh` answers, so the watcher must be able to wait for the
    /// observation instead of baselining on its own later read. A pending add
    /// that never answers falls back to "no baseline at all" (the watcher's
    /// own read), and a removal invalidates everything the link owned.
    #[tokio::test]
    async fn a_pending_add_is_waited_for_and_a_removal_invalidates_it() {
        let baselines = Arc::new(AddBaselines::default());
        let key = "https://github.com/pending-probe/widget/pull/27";

        // In flight: the wait answers from the slot instead of reporting none.
        let slot = baselines.announce("s", key);
        let waiter = baselines.clone();
        let key_owned = key.to_owned();
        let waiting = tokio::spawn(async move {
            let wait = waiter.claim("s", &key_owned)?;
            wait.resolve().await
        });
        // The entry is gone from the map once claimed, so this is the only
        // reader; answering it is what unblocks the wait.
        slot.send(Some(status_for_test(READY, None, Vec::new(), None)))
            .unwrap();
        let (at, status) = waiting
            .await
            .unwrap()
            .expect("a pending add answers its baseline");
        assert_eq!(status.state, READY);
        assert!(at <= Utc::now());

        // A restart (no announcement) has no baseline to claim.
        assert!(baselines.claim("s", key).is_none());

        // A FAILED add answers with `unknown`, which is not a baseline: the
        // watcher takes its own silent read instead of seeding silence.
        let slot = baselines.announce("s", key);
        slot.send(Some(LinkStatus::unknown())).unwrap();
        assert!(
            baselines
                .claim("s", key)
                .expect("the entry is still there")
                .resolve()
                .await
                .is_none()
        );

        // A removal drops the pending add and leaves the lifetime token a
        // watch compares itself against. This half uses the PROCESS-wide
        // baseline store `forget` writes, on a URL no other test touches.
        let url = "https://github.com/pending-probe/widget/pull/31";
        let target = target_of("pr", url);
        assert!(!unlinked("removed", target.key()));
        seed_baseline_for_test(
            "removed",
            "pr",
            url,
            status_for_test(READY, None, Vec::new(), None),
        );
        forget("removed", "pr", url);
        assert!(
            unlinked("removed", target.key()),
            "removal marks the lifetime that ended"
        );
        assert!(
            take_add("removed", &target).await.is_none(),
            "a removed link can never seed a re-add"
        );
        consume_unlink("removed", target.key());
        assert!(!unlinked("removed", target.key()), "the token is consumed");
        let _ = &baselines;
    }

    /// A removal names the link the same way an add does: any alias of the
    /// stored URL drops the ONE canonical cache entry and leaves the lifetime
    /// token on the canonical key.
    #[test]
    fn an_unlink_by_an_alias_clears_the_canonical_entry() {
        let url = "https://github.com/alias-forget/widget/pull/73";
        seed_for_test("pr", url, status_for_test(READY, None, Vec::new(), None));
        assert_eq!(cached_state("pr", url), Some(READY));
        forget(
            "alias-forget",
            "pr",
            "https://github.com/Alias-Forget/Widget/pulls/73/#discussion_r2",
        );
        assert_eq!(cached_state("pr", url), None, "the one entry is gone");
        assert!(
            unlinked("alias-forget", url),
            "the lifetime token is on the canonical key"
        );
        consume_unlink("alias-forget", url);
    }

    /// Item E, the deadline half: the wait for an add-time observation is
    /// bounded by THAT ADD's deadline, not by a fresh one. A reservation whose
    /// deadline has already gone answers at once, so a stalled add falls back
    /// to the watcher's own silent read instead of blocking the poll.
    #[tokio::test]
    async fn a_stalled_add_falls_back_at_its_own_deadline() {
        let (_keep, pending) = tokio::sync::watch::channel::<Option<LinkStatus>>(None);
        let stale = AddWait {
            at: Utc::now() - chrono::TimeDelta::minutes(5),
            announced: Utc::now() - chrono::TimeDelta::minutes(5),
            answer: pending,
        };
        let begun = Instant::now();
        assert!(stale.resolve().await.is_none(), "no observation arrived");
        assert!(
            begun.elapsed() < BASELINE_WAIT / 2,
            "an add past its deadline is not waited out again"
        );
    }

    #[tokio::test]
    async fn a_dropped_reservation_releases_its_waiter() {
        let key = "https://github.com/reserve-probe/widget/pull/71";
        let baselines = AddBaselines::default();
        let reservation = baselines.announce("reserve-probe", key);
        let wait = baselines.claim("reserve-probe", key).unwrap();
        drop(reservation);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), wait.resolve())
                .await
                .expect("a cancelled slot releases its waiter instead of leaking it")
                .is_none()
        );
        assert!(baselines.claim("reserve-probe", key).is_none());
    }

    /// One session's unlink is one session's row. The chip cache is shared
    /// (one link, one observation), but the LIFETIME a watch compares itself
    /// against belongs to the session that unlinked: unlinking in A must not
    /// re-baseline B's watch for the same pull request, which is how a change
    /// B never asked to forget used to disappear.
    #[tokio::test]
    async fn a_removal_in_one_session_leaves_another_sessions_link_alone() {
        let url = "https://github.com/removal-scope/widget/pull/44";
        let target = target_of("pr", url);
        seed_baseline_for_test(
            "session-a",
            "pr",
            url,
            status_for_test(READY, None, Vec::new(), None),
        );
        seed_baseline_for_test(
            "session-b",
            "pr",
            url,
            status_for_test(READY, None, Vec::new(), None),
        );
        assert!(!unlinked("session-b", target.key()));

        forget("session-a", "pr", url);

        assert!(unlinked("session-a", target.key()), "A's link ended");
        assert!(
            !unlinked("session-b", target.key()),
            "B's link is a different row and still runs"
        );
        assert!(
            take_add("session-a", &target).await.is_none(),
            "A's link was removed: it can never seed a re-add"
        );
        assert!(
            take_add("session-b", &target).await.is_some(),
            "B's own add-time baseline is untouched by A's unlink"
        );
        // The token is per session: a third session never unlinked it.
        assert!(!unlinked("session-c", target.key()));
    }

    #[tokio::test]
    async fn concurrent_status_reads_share_one_fetch() {
        let cache = StatusCache::default();
        let target = target_of("pr", "https://github.com/single-flight/widget/pull/43");
        let calls = AtomicUsize::new(0);
        let ready = status_for_test(READY, None, Vec::new(), None);
        let fetch = |calls: &AtomicUsize, ready: &LinkStatus| {
            calls.fetch_add(1, Ordering::SeqCst);
            let ready = ready.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                ready
            }
        };
        let now = Instant::now();
        let (first, second) = tokio::join!(
            status_with(&cache, &target, now, || fetch(&calls, &ready)),
            status_with(&cache, &target, now, || fetch(&calls, &ready)),
        );
        assert_eq!(first.state, READY);
        assert_eq!(second.state, READY);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one link, one gh call");
    }

    /// Blocker 8: `gh pr view --json state` reports GitHub's three PR
    /// states, and a real merged PR answers `MERGED` — not `CLOSED`. The
    /// real response shape keeps its MERGED dot instead of falling back to
    /// `unknown`.
    #[test]
    fn a_merged_pr_from_the_cli_keeps_its_merged_dot() {
        // Exactly what `gh pr view <url> --json state,isDraft,mergedAt,title,
        // reviewDecision,statusCheckRollup,headRefOid,mergeStateStatus`
        // prints for a merged PR.
        let merged = json!({
            "state": "MERGED",
            "isDraft": false,
            "mergedAt": "2026-01-02T03:04:05Z",
            "title": "One identity for a link",
            "reviewDecision": "APPROVED",
            "mergeStateStatus": "UNKNOWN",
            "headRefOid": "255e5c0deadbeefcafe",
            "statusCheckRollup": [],
        });
        let status = pr_status(&merged);
        assert_eq!(status.state, MERGED);
        assert!(
            status.state_line.starts_with("已合并"),
            "{}",
            status.state_line
        );
        assert_eq!(
            status.watch.expect("a merged PR is a terminal baseline"),
            WatchBaseline {
                terminal: Some("merged"),
                failing: Vec::new(),
                review: Some(ReviewDecision::Approved),
                unresolved: None,
                unresolved_capped: false,
            }
        );
        // Without `mergedAt` the state alone still says merged.
        assert_eq!(pr_status(&json!({"state": "MERGED"})).state, MERGED);
        assert_eq!(pr_status(&json!({"state": "CLOSED"})).state, CLOSED);
    }

    /// Blocker 5: a long-lived process must not accumulate one entry per link
    /// it ever read. An observation is no longer evicted on time (the sidebar
    /// reads it as the last known state), so the bound is a CAPACITY: past
    /// `MAX_KNOWN` the oldest entry goes. An add-time baseline nobody can use
    /// is still dropped on the next put.
    #[tokio::test]
    async fn churned_cache_and_baselines_stay_bounded() {
        let cache = StatusCache::default();
        let now = Instant::now();
        let url = |number: u32| format!("https://github.com/acme/widget/pull/{number}");
        for number in 1..=200 {
            let target = target_of("pr", &url(number));
            cache.store(target.key(), now, LinkStatus::unknown());
        }
        assert_eq!(cache.entries.lock().unwrap().len(), 200);

        // One TTL later those windows are unusable for the CHIP, but they are
        // still the last known state the sidebar paints: they stay.
        let later = now + CACHE_TTL + Duration::from_secs(1);
        let first = target_of("pr", &url(1));
        cache.store(first.key(), later, LinkStatus::unknown());
        assert_eq!(
            cache.entries.lock().unwrap().len(),
            200,
            "an expired window is kept as the last known state"
        );
        assert!(
            cache.fresh(first.key(), later + CACHE_TTL).is_none(),
            "the chip window still expires"
        );

        // The bound is `MAX_KNOWN` entries, evicting the OLDEST first, so the
        // entries just written survive and the oldest churn does not.
        for number in 0..MAX_KNOWN {
            cache.store(
                &format!("churn#{number}"),
                // +1 ms so no churn entry ties with `first` (which is
                // stamped exactly at `later`) and eviction is deterministic.
                later + Duration::from_millis(number as u64 + 1),
                LinkStatus::unknown(),
            );
        }
        {
            let entries = cache.entries.lock().unwrap();
            assert_eq!(entries.len(), MAX_KNOWN, "the cache stays bounded");
            assert!(
                !entries.contains_key(first.key()),
                "the oldest observations are the ones evicted"
            );
            assert!(
                entries.contains_key(&format!("churn#{}", MAX_KNOWN - 1)),
                "the newest observation survives its own insert"
            );
        }

        let baselines = AddBaselines::default();
        let (answer, pending) = tokio::sync::watch::channel(None);
        baselines.entries.lock().unwrap().insert(
            Added::new("s1", "acme/widget#1 (pr)"),
            AddPending {
                at: Utc::now(),
                announced: Utc::now() - chrono::TimeDelta::hours(2),
                answer: pending,
            },
        );
        let _ = baselines.announce("s1", "acme/widget#2 (pr)");
        assert!(
            baselines
                .entries
                .lock()
                .unwrap()
                .get(&Added::new("s1", "acme/widget#1 (pr)"))
                .is_none(),
            "an add nobody can use any more is dropped on the next announce"
        );
        assert!(
            baselines
                .entries
                .lock()
                .unwrap()
                .contains_key(&Added::new("s1", "acme/widget#2 (pr)"))
        );
        drop(answer);
    }

    #[cfg(unix)]
    fn notify_script(
        dir: &std::path::Path,
        name: &str,
        log: Option<&std::path::Path>,
        body: &str,
    ) -> String {
        use std::os::unix::fs::PermissionsExt;
        let log = log
            .map(|log| format!("printf '%s\\n' \"$*\" >> '{}'\n", log.display()))
            .unwrap_or_default();
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{log}{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    #[cfg(unix)]
    fn notify_echo(
        dir: &std::path::Path,
        name: &str,
        log: Option<&std::path::Path>,
        doc: &Value,
        nonzero: bool,
    ) -> String {
        let end = if nonzero { "\nexit 1" } else { "" };
        let body = format!("cat <<'EOF'\n{doc}\nEOF{end}");
        notify_script(dir, name, log, &body)
    }

    #[cfg(unix)]
    async fn wait_for_file(path: &std::path::Path) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fixture gate file appeared");
    }

    /// A `repository.pullRequest` node shaped like the batched GraphQL answer
    /// (`data.pN.pullRequest`): every chip field, thread page and last commit.
    #[cfg(unix)]
    fn graphql_pr(
        state: &str,
        draft: bool,
        merged_at: Option<&str>,
        review: Option<&str>,
        merge: Option<&str>,
        contexts: Value,
    ) -> Value {
        json!({
            "state": state,
            "isDraft": draft,
            "mergedAt": merged_at,
            "title": "One identity for a link",
            "reviewDecision": review,
            "mergeStateStatus": merge,
            "headRefOid": "255e5c0deadbeefcafe",
            "additions": 12,
            "deletions": 3,
            "changedFiles": 4,
            "reviewThreads": {
                "pageInfo": {"hasNextPage": false, "endCursor": null},
                "nodes": [],
            },
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": {
                "pageInfo": {"hasNextPage": false},
                "nodes": contexts,
            }}}}]}
        })
    }

    #[cfg(unix)]
    fn graphql_batch(entries: &[Value]) -> Value {
        let data = entries
            .iter()
            .enumerate()
            .map(|(i, pr)| (format!("p{i}"), json!({"pullRequest": pr.clone()})))
            .collect::<serde_json::Map<String, Value>>();
        json!({"data": data})
    }

    #[cfg(unix)]
    fn flat_pr(review: Value, merge: &str, contexts: Value) -> Value {
        json!({
            "state": "OPEN",
            "isDraft": false,
            "mergedAt": null,
            "title": "One identity for a link",
            "reviewDecision": review,
            "mergeStateStatus": merge,
            "headRefOid": "255e5c0deadbeefcafe",
            "additions": 12,
            "deletions": 3,
            "changedFiles": 4,
            "statusCheckRollup": contexts,
        })
    }

    #[cfg(unix)]
    fn with_threads(mut status: LinkStatus, unresolved: u32, capped: bool) -> LinkStatus {
        status.unresolved = Some(unresolved);
        status.unresolved_capped = capped;
        if let Some(watch) = &mut status.watch {
            watch.unresolved = Some(unresolved);
            watch.unresolved_capped = capped;
        }
        status
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notification_batch_matches_every_chip_field_and_crosses_repos() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let url_a = "https://github.com/notify-field/widget/pull/27";
        let url_b = "https://github.com/notify-other/lib/pull/5";
        let contexts = json!([
            {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS"},
            {"__typename": "StatusContext", "context": "ci/unit", "state": "SUCCESS"},
            {"__typename": "CheckRun", "name": "lint", "status": "COMPLETED", "conclusion": "FAILURE"},
        ]);
        let mut pr_a = graphql_pr(
            "OPEN",
            false,
            None,
            Some("APPROVED"),
            Some("BLOCKED"),
            contexts.clone(),
        );
        pr_a["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": [{"isResolved": false}, {"isResolved": true}],
        });
        let pr_b = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let gh = notify_echo(
            dir.path(),
            "gh-fields",
            Some(&log),
            &graphql_batch(&[pr_a, pr_b]),
            false,
        );
        let written =
            refresh_notification_prs_with(&gh, &[url_a.to_owned(), url_b.to_owned()]).await;
        assert_eq!(written, vec![url_a.to_owned(), url_b.to_owned()]);
        assert_eq!(
            cached_status("pr", url_a).expect("written"),
            with_threads(
                pr_status(&flat_pr(json!("APPROVED"), "BLOCKED", contexts)),
                1,
                false
            )
        );
        assert_eq!(
            cached_status("pr", url_b).expect("written"),
            with_threads(
                pr_status(&flat_pr(Value::Null, "CLEAN", green_checks())),
                0,
                false
            )
        );
        let args = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = args.lines().collect();
        assert_eq!(calls.len(), 1, "one batch call covers both repositories");
        for expected in [
            "owner0=notify-field",
            "name0=widget",
            "number0=27",
            "owner1=notify-other",
            "name1=lib",
            "number1=5",
            "p0: repository",
            "p1: repository",
        ] {
            assert!(
                calls[0].contains(expected),
                "missing {expected} in {}",
                calls[0]
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notification_batches_split_across_small_cross_repo_calls() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let gh = notify_echo(
            dir.path(),
            "gh-batches",
            Some(&log),
            &json!({"data": {}}),
            false,
        );
        let urls: Vec<String> = (0..=STATUS_BATCH)
            .map(|i| format!("https://github.com/notify-batch-{i}/repo/pull/{}", i + 1))
            .collect();
        assert!(refresh_notification_prs_with(&gh, &urls).await.is_empty());
        let args = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = args.lines().collect();
        assert_eq!(calls.len(), 2, "one gh call per small batch");
        assert!(calls[0].contains("owner0=notify-batch-0"), "{}", calls[0]);
        let last = STATUS_BATCH - 1;
        assert!(
            calls[0].contains(&format!("owner{last}=notify-batch-{last}")),
            "{}",
            calls[0]
        );
        assert!(
            !calls[0].contains(&format!("owner{}=", STATUS_BATCH)),
            "{}",
            calls[0]
        );
        assert!(
            calls[0].contains(&format!("p{last}: repository")),
            "{}",
            calls[0]
        );
        assert!(
            calls[1].contains(&format!("owner0=notify-batch-{}", STATUS_BATCH)),
            "{}",
            calls[1]
        );
        assert!(!calls[1].contains("p1: repository"), "{}", calls[1]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notification_errors_keep_last_known_and_accept_partial_data() {
        let dir = tempfile::tempdir().unwrap();
        let url_ok = "https://github.com/notify-err/ok/pull/8";
        let url_err = "https://github.com/notify-err/partial/pull/9";
        let url_bad = "https://github.com/notify-err/malformed/pull/10";
        let url_shape = "https://github.com/notify-err/shape/pull/11";
        let url_missing = "https://github.com/notify-err/missing/pull/12";
        let url_no_threads = "https://github.com/notify-err/no-threads/pull/13";
        let url_bad_threads = "https://github.com/notify-err/bad-threads/pull/14";
        let prior = status_for_test(OPEN, None, vec!["old".into()], None);
        let bad = [
            url_err,
            url_bad,
            url_shape,
            url_missing,
            url_no_threads,
            url_bad_threads,
        ];
        for url in bad {
            seed_for_test("pr", url, prior.clone());
        }
        let good = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let mut doc = graphql_batch(&vec![good; 7]);
        doc["data"]["p1"] = Value::Null;
        doc["data"]["p2"]["pullRequest"]["state"] = json!("SOMETHING_BAD");
        doc["data"]["p3"] = json!({"pullRequest": {"state": "OPEN"}});
        doc["data"]["p4"]["pullRequest"]["commits"]["nodes"][0]["commit"] = json!({});
        doc["data"]["p5"]["pullRequest"]
            .as_object_mut()
            .unwrap()
            .remove("reviewThreads");
        doc["data"]["p6"]["pullRequest"]["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": [{"isResolved": "not-a-bool"}],
        });
        doc["errors"] = json!([{"path": ["p1", "pullRequest"], "message": "partial failure"}]);
        let gh = notify_echo(dir.path(), "gh-errors", None, &doc, true);
        let written = refresh_notification_prs_with(
            &gh,
            &[
                url_ok.to_owned(),
                url_err.to_owned(),
                url_bad.to_owned(),
                url_shape.to_owned(),
                url_missing.to_owned(),
                url_no_threads.to_owned(),
                url_bad_threads.to_owned(),
            ],
        )
        .await;
        assert_eq!(written, vec![url_ok.to_owned()]);
        assert_eq!(
            cached_status("pr", url_ok)
                .expect("partial ok written")
                .state,
            READY
        );
        for url in bad {
            assert_eq!(
                cached_status("pr", url).expect("last known kept"),
                prior,
                "{url}"
            );
        }
        let broken = notify_script(dir.path(), "gh-broken", None, "echo 'not json'");
        assert!(
            refresh_notification_prs_with(&broken, &[url_ok.to_owned(), url_err.to_owned()])
                .await
                .is_empty()
        );
        assert_eq!(cached_status("pr", url_ok).expect("kept").state, READY);
        assert_eq!(cached_status("pr", url_err).expect("kept"), prior);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notification_truncation_is_explicit_never_green_and_reads_last_commit() {
        let dir = tempfile::tempdir().unwrap();
        let url_threads = "https://github.com/notify-trunc/threads/pull/1";
        let url_checks = "https://github.com/notify-trunc/checks/pull/2";
        let url_failing = "https://github.com/notify-trunc/failing/pull/3";
        let mut pr_threads = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        pr_threads["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": true, "endCursor": "CURSOR"},
            "nodes": [{"isResolved": false}],
        });
        let mut pr_checks = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        pr_checks["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["pageInfo"]["hasNextPage"] =
            json!(true);
        let mut pr_failing = graphql_pr(
            "OPEN",
            false,
            None,
            None,
            Some("CLEAN"),
            json!([
                {"__typename": "CheckRun", "name": "broken", "status": "COMPLETED", "conclusion": "FAILURE"},
                {"__typename": "CheckRun", "name": "ok", "status": "COMPLETED", "conclusion": "SUCCESS"},
            ]),
        );
        pr_failing["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["pageInfo"]
            ["hasNextPage"] = json!(true);
        let gh = notify_echo(
            dir.path(),
            "gh-trunc",
            None,
            &graphql_batch(&[pr_threads, pr_checks, pr_failing]),
            false,
        );
        let written = refresh_notification_prs_with(
            &gh,
            &[
                url_threads.to_owned(),
                url_checks.to_owned(),
                url_failing.to_owned(),
            ],
        )
        .await;
        assert_eq!(written.len(), 3);
        let threads = cached_status("pr", url_threads).unwrap();
        assert_eq!(threads.unresolved, Some(1));
        assert!(threads.unresolved_capped);
        let watch = threads.watch.as_ref().expect("baseline");
        assert_eq!((watch.unresolved, watch.unresolved_capped), (Some(1), true));
        assert_eq!(threads.state, READY);
        let checks = cached_status("pr", url_checks).unwrap();
        assert_ne!(checks.state, READY);
        assert!(
            checks.state_line.contains("pending"),
            "{}",
            checks.state_line
        );
        let failing = cached_status("pr", url_failing).unwrap();
        assert_ne!(failing.state, READY);
        assert_eq!(failing.failing, ["broken"]);
        assert!(failing.blocked);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notification_older_response_never_overwrites_newer_manual_result() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://github.com/notify-stale/manual/pull/11";
        let prior = status_for_test(READY, None, Vec::new(), None);
        seed_at_for_test(
            "pr",
            url,
            Instant::now() + Duration::from_secs(60),
            prior.clone(),
        );
        let pr = graphql_pr(
            "OPEN",
            false,
            None,
            Some("CHANGES_REQUESTED"),
            Some("DIRTY"),
            green_checks(),
        );
        let gh = notify_echo(dir.path(), "gh-stale", None, &graphql_batch(&[pr]), false);
        assert!(
            refresh_notification_prs_with(&gh, &[url.to_owned()])
                .await
                .is_empty()
        );
        assert_eq!(cached_status("pr", url).expect("manual retained"), prior);
        let old = "https://github.com/notify-stale/old/pull/12";
        seed_at_for_test(
            "pr",
            old,
            Instant::now() - Duration::from_secs(10),
            status_for_test(DRAFT, None, Vec::new(), None),
        );
        assert_eq!(
            refresh_notification_prs_with(&gh, &[old.to_owned()]).await,
            vec![old.to_owned()]
        );
        assert_eq!(cached_status("pr", old).expect("replaced").state, OPEN);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notification_batch_cannot_overwrite_a_manual_write_that_raced_it() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let gate = dir.path().join("gate");
        let url = "https://github.com/notify-race/manual/pull/15";
        let target = target_of("pr", url);
        let pr = graphql_pr(
            "OPEN",
            false,
            None,
            Some("CHANGES_REQUESTED"),
            Some("DIRTY"),
            green_checks(),
        );
        let body = format!(
            "touch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.01; done\ncat <<'EOF'\n{}\nEOF",
            started.display(),
            gate.display(),
            graphql_batch(&[pr]),
        );
        let gh = notify_script(dir.path(), "gh-race", None, &body);
        // A full manual refresh captured its `now` before the notification
        // request started, but writes this PR after the notification began.
        let manual_now = Instant::now();
        let task =
            tokio::spawn(
                async move { refresh_notification_prs_with(&gh, &[url.to_owned()]).await },
            );
        tokio::time::timeout(Duration::from_secs(5), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the notification gh command started");
        let manual = status_for_test(READY, None, Vec::new(), None);
        let fetched = manual.clone();
        let written =
            status_force(cache(), &target, manual_now, move || async move { fetched }).await;
        assert_eq!(written, manual);
        assert_eq!(cached_status("pr", url).expect("manual written"), manual);
        std::fs::write(&gate, b"go").unwrap();
        let notification_written = task.await.unwrap();
        assert!(
            notification_written.is_empty(),
            "older batch response must not be cached"
        );
        assert_eq!(cached_status("pr", url).expect("manual retained"), manual);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notification_refresh_keeps_stopped_and_watcher_baseline_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://github.com/notify-baseline/watch/pull/13";
        let target = target_of("pr", url);
        let baseline = status_for_test(DRAFT, None, vec!["baseline".into()], None);
        seed_baseline_for_test("notify-session", "pr", url, baseline.clone());
        crate::ref_watch::stop_for_test("pr", url, true);
        let pr = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let gh = notify_echo(
            dir.path(),
            "gh-baseline",
            None,
            &graphql_batch(&[pr]),
            false,
        );
        assert_eq!(
            refresh_notification_prs_with(&gh, &[url.to_owned()]).await,
            vec![url.to_owned()]
        );
        assert!(
            watch_stopped("pr", url).is_some(),
            "stopped watch must not resume"
        );
        crate::ref_watch::clear_stop_for_test("pr", url);
        let (_, taken) = take_add("notify-session", &target)
            .await
            .expect("baseline present");
        assert_eq!(
            taken, baseline,
            "display refresh leaves the watcher baseline alone"
        );
    }

    #[tokio::test]
    async fn notification_refresh_skips_non_pr_inputs_without_running_gh() {
        let urls: Vec<String> = [
            "https://github.com/notify-empty/widget/issues/7",
            "https://example.com/notify-empty/widget/pull/7",
            "not a url",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert!(
            refresh_notification_prs_with("/nonexistent/gh-for-e-agent-tests", &urls)
                .await
                .is_empty()
        );
    }

    /// A whole-table manual refresh sends its PRs and issues through ONE
    /// GraphQL call (mixed aliases), maps issue `CLOSED`/`title` exactly, and
    /// stores every result under its canonical link identity.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_batch_refreshes_mixed_prs_and_issues_in_one_call() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let pr_url = "https://github.com/manual-mixed/widget/pull/1";
        let issue_url = "https://github.com/manual-mixed/widget/issues/2";
        let pr_second = "https://github.com/manual-mixed/other/pull/3";
        let pr = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let doc = json!({"data": {
            "p0": {"pullRequest": pr.clone()},
            "p1": {"issue": {"state": "CLOSED", "title": "Crash on start"}},
            "p2": {"pullRequest": pr},
        }});
        let gh = notify_echo(dir.path(), "gh-manual-mixed", Some(&log), &doc, false);
        let targets = vec![
            target_of("pr", pr_url),
            target_of("issue", issue_url),
            target_of("pr", pr_second),
        ];
        let statuses = refresh_batch_with(cache(), &gh, &targets, Instant::now()).await;
        assert_eq!(statuses.len(), 3);
        assert_eq!(statuses[0].state, READY);
        assert_eq!(statuses[1].state, CLOSED);
        assert_eq!(statuses[1].title.as_deref(), Some("Crash on start"));
        assert_eq!(
            statuses[1].watch.as_ref().and_then(|watch| watch.terminal),
            Some("closed")
        );
        assert_eq!(statuses[2].state, READY);
        assert_eq!(cached_status("pr", pr_url).expect("PR cached").state, READY);
        assert_eq!(
            cached_status("issue", issue_url)
                .expect("issue cached")
                .state,
            CLOSED
        );
        let args = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = args.lines().collect();
        assert_eq!(calls.len(), 1, "one call covers mixed PRs and issues");
        for expected in [
            "owner0=manual-mixed",
            "number1=2",
            "p0: repository",
            "p1: repository",
            "pullRequest(number: $number0)",
            "issue(number: $number1) { state title }",
            "fragment PrStatusFields on PullRequest",
        ] {
            assert!(
                calls[0].contains(expected),
                "missing {expected} in {}",
                calls[0]
            );
        }
    }

    /// Truncated batch pages keep the manual contract: only the PR whose
    /// batch alias advertised another `reviewThreads` or check-context page
    /// pays for the old detailed CLI read (all thread pages and full checks),
    /// while the normal PR stays on the single batched answer.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_batch_pages_and_keeps_detail_only_for_overflowed_prs() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let url_plain = "https://github.com/manual-overflow/plain/pull/1";
        let url_threads = "https://github.com/manual-overflow/threads/pull/2";
        let url_checks = "https://github.com/manual-overflow/checks/pull/3";
        let mut pr_plain = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        pr_plain["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": [],
        });
        let mut pr_threads = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        pr_threads["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": true, "endCursor": "CURSOR"},
            "nodes": [{"isResolved": false}],
        });
        let mut pr_checks = graphql_pr(
            "OPEN",
            false,
            None,
            None,
            Some("CLEAN"),
            json!([
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS"},
            ]),
        );
        pr_checks["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": [],
        });
        pr_checks["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["pageInfo"]["hasNextPage"] =
            json!(true);
        let batch = graphql_batch(&[pr_plain, pr_threads, pr_checks]);
        let flat = pr_fixture(
            "OPEN",
            false,
            None,
            Some("APPROVED"),
            Some("CLEAN"),
            green_checks(),
        );
        let page = |nodes: Value, has_next: bool| {
            json!({"data": {"repository": {"pullRequest": {"reviewThreads": {
                "pageInfo": {"hasNextPage": has_next, "endCursor": "CURSOR"},
                "nodes": nodes,
            }}}}})
            .to_string()
        };
        let first = page(json!([{"isResolved": false}]), true);
        let second = page(json!([{"isResolved": false}, {"isResolved": false}]), false);
        let body = format!(
            "printf '%s\\n' \"$*\" >> '{log}'\n\
             case \"$*\" in\n\
               *\"pr view\"*)\n\
                 cat <<'EOF'\n{flat}\nEOF\n\
                 ;;\n\
               *RefThreads*after:*)\n\
                 printf 'HTTP/2.0 200 OK\\r\\n\\r\\n%s' '{second}'\n\
                 ;;\n\
               *RefThreads*)\n\
                 printf 'HTTP/2.0 200 OK\\r\\n\\r\\n%s' '{first}'\n\
                 ;;\n\
               *StatusBatchRefresh*)\n\
                 cat <<'EOF'\n{batch}\nEOF\n\
                 ;;\n\
             esac",
            log = log.display(),
        );
        let gh = notify_script(dir.path(), "gh-manual-overflow", None, &body);
        let targets = vec![
            target_of("pr", url_plain),
            target_of("pr", url_threads),
            target_of("pr", url_checks),
        ];
        let statuses = refresh_batch_with(cache(), &gh, &targets, Instant::now()).await;
        assert_eq!(statuses.len(), 3);
        assert_eq!(statuses[0].state, READY);
        assert_eq!(statuses[0].unresolved, Some(0));
        assert!(!statuses[0].unresolved_capped);
        assert_eq!(statuses[1].state, READY);
        assert_eq!(
            statuses[1].unresolved,
            Some(3),
            "the thread walk follows every page"
        );
        assert!(!statuses[1].unresolved_capped);
        assert_eq!(
            statuses[2].state, READY,
            "the full check list is not a pending floor"
        );
        assert!(
            !statuses[2].state_line.contains("pending"),
            "{}",
            statuses[2].state_line
        );
        let args = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = args.lines().collect();
        assert_eq!(
            calls
                .iter()
                .filter(|line| line.contains("StatusBatchRefresh"))
                .count(),
            1,
            "one batch call stays the only status batch"
        );
        let views: Vec<&str> = calls
            .iter()
            .copied()
            .filter(|line| line.contains("pr view"))
            .collect();
        assert_eq!(
            views.len(),
            2,
            "only the two overflow PRs take the detail path"
        );
        assert!(views.iter().any(|line| line.contains(url_threads)));
        assert!(views.iter().any(|line| line.contains(url_checks)));
        assert!(views.iter().all(|line| !line.contains(url_plain)));
    }

    /// Manual failure writes `unknown` and resumes a stopped watch; the same
    /// partial document through the notification path writes only successes
    /// and keeps the last known state plus the stopped watch.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_batch_failure_is_unknown_where_notification_keeps_last_known() {
        let dir = tempfile::tempdir().unwrap();
        let url_ok = "https://github.com/manual-fail/ok/pull/1";
        let url_err = "https://github.com/manual-fail/err/pull/2";
        let url_issue = "https://github.com/manual-fail/issues/issues/3";
        let pr = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let mut doc = graphql_batch(&[pr.clone(), pr.clone(), pr]);
        doc["data"]["p1"] = Value::Null;
        doc["data"]["p2"] = json!({"issue": {"state": "CLOSED", "title": "kept issue"}});
        doc["errors"] = json!([{"path": ["p1", "pullRequest"], "message": "partial failure"}]);
        let gh = notify_echo(dir.path(), "gh-manual-fail", None, &doc, true);
        let prior = status_for_test(DRAFT, None, vec!["old".into()], None);
        seed_for_test("pr", url_err, prior.clone());
        crate::ref_watch::stop_for_test("pr", url_err, true);
        let targets = vec![
            target_of("pr", url_ok),
            target_of("pr", url_err),
            target_of("issue", url_issue),
        ];
        let statuses = refresh_batch_with(cache(), &gh, &targets, Instant::now()).await;
        assert_eq!(statuses.len(), 3);
        assert_eq!(statuses[0].state, READY);
        assert_eq!(statuses[1].state, UNKNOWN, "manual failure is unknown");
        assert_eq!(statuses[2].state, CLOSED);
        assert_eq!(
            cached_status("pr", url_err)
                .expect("manual unknown stored")
                .state,
            UNKNOWN
        );
        assert!(
            watch_stopped("pr", url_err).is_none(),
            "manual refresh clears the stopped watch"
        );
        assert_eq!(
            cached_status("issue", url_issue)
                .expect("issue stored")
                .state,
            CLOSED
        );

        // Same partial document on the notification path: only the good PR
        // is written; the failed PR keeps its last known state and its stop.
        seed_for_test("pr", url_err, prior.clone());
        crate::ref_watch::stop_for_test("pr", url_err, true);
        let written =
            refresh_notification_prs_with(&gh, &[url_ok.to_owned(), url_err.to_owned()]).await;
        assert_eq!(written, vec![url_ok.to_owned()]);
        assert_eq!(
            cached_status("pr", url_err).expect("last known kept"),
            prior
        );
        assert!(
            watch_stopped("pr", url_err).is_some(),
            "notification refresh never resumes a stopped watch"
        );
        crate::ref_watch::clear_stop_for_test("pr", url_err);
    }

    /// A manual batch larger than `STATUS_BATCH` splits into bounded mixed
    /// calls (32 + remainder) and still answers every target 1:1.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_batches_split_across_bounded_calls() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let gh = notify_echo(
            dir.path(),
            "gh-manual-split",
            Some(&log),
            &json!({"data": {}}),
            false,
        );
        let targets: Vec<Target> = (0..=STATUS_BATCH)
            .map(|i| {
                let (kind, path) = if i % 2 == 0 {
                    ("pr", "pull")
                } else {
                    ("issue", "issues")
                };
                target_of(
                    kind,
                    &format!("https://github.com/manual-batch-{i}/repo/{path}/{}", i + 1),
                )
            })
            .collect();
        let statuses = refresh_batch_with(cache(), &gh, &targets, Instant::now()).await;
        assert_eq!(statuses.len(), STATUS_BATCH + 1);
        assert!(statuses.iter().all(|status| status.state == UNKNOWN));
        let args = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = args.lines().collect();
        assert_eq!(calls.len(), 2, "one gh call per 32-link batch");
        let last = STATUS_BATCH - 1;
        assert!(calls[0].contains("owner0=manual-batch-0"), "{}", calls[0]);
        assert!(
            calls[0].contains(&format!("owner{last}=manual-batch-{last}")),
            "{}",
            calls[0]
        );
        assert!(
            calls[0].contains(&format!("p{last}: repository")),
            "{}",
            calls[0]
        );
        assert!(
            !calls[0].contains(&format!("owner{}=", STATUS_BATCH)),
            "{}",
            calls[0]
        );
        assert!(
            calls[1].contains(&format!("owner0=manual-batch-{}", STATUS_BATCH)),
            "{}",
            calls[1]
        );
        assert!(!calls[1].contains("p1: repository"), "{}", calls[1]);
    }

    /// A 32-PR document stays comfortably below the Windows command-line
    /// limit (32767): the PR field selection is one fragment, not 32 copies.
    #[test]
    fn batch_query_stays_below_platform_command_line_budget() {
        let targets: Vec<Target> = (0..STATUS_BATCH)
            .map(|i| {
                target_of(
                    "pr",
                    &format!("https://github.com/budget-{i}/widget/pull/{}", i + 1),
                )
            })
            .collect();
        let query = batch_query(&targets).expect("a PR batch has a document");
        assert!(query.len() < 12_000, "query is {} bytes", query.len());
        assert_eq!(query.matches("state isDraft").count(), 1, "one fragment");
        assert_eq!(
            query.matches("pullRequest(number: $number").count(),
            STATUS_BATCH
        );
    }

    /// Overlapping manual batches for the same link coalesce on the in-flight
    /// gate: one `gh` call, both callers get that answer, no deadlock.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_batches_coalesce_overlapping_refreshes() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let url = "https://github.com/manual-coalesce/widget/pull/1";
        let pr = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let doc = graphql_batch(&[pr]);
        let body = format!("sleep 0.05\ncat <<'EOF'\n{doc}\nEOF");
        let gh = notify_script(dir.path(), "gh-manual-coalesce", Some(&log), &body);
        let target = target_of("pr", url);
        let (first, second) = tokio::join!(
            refresh_batch_with(cache(), &gh, std::slice::from_ref(&target), Instant::now()),
            refresh_batch_with(cache(), &gh, std::slice::from_ref(&target), Instant::now()),
        );
        assert_eq!(first[0].state, READY);
        assert_eq!(second[0].state, READY);
        let calls = std::fs::read_to_string(&log).unwrap().lines().count();
        assert_eq!(calls, 1, "overlapping manual batches share one gh call");
    }

    /// A manual write keeps its REAL write instant even when the caller's
    /// `now` predates a notification batch: the notification's supersede
    /// guard must see the manual answer as newer and leave it alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_batch_write_after_notification_batch_start_wins() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let gate = dir.path().join("gate");
        let url = "https://github.com/manual-race/widget/pull/1";
        let target = target_of("pr", url);
        let notification_pr = graphql_pr(
            "OPEN",
            false,
            None,
            Some("CHANGES_REQUESTED"),
            Some("DIRTY"),
            green_checks(),
        );
        let notify_body = format!(
            "touch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.01; done\ncat <<'EOF'\n{}\nEOF",
            started.display(),
            gate.display(),
            graphql_batch(&[notification_pr]),
        );
        let notify_gh = notify_script(dir.path(), "gh-manual-race-notify", None, &notify_body);
        let manual_pr = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let manual_gh = notify_echo(
            dir.path(),
            "gh-manual-race-manual",
            None,
            &graphql_batch(&[manual_pr]),
            false,
        );
        let manual_now = Instant::now();
        let task = tokio::spawn(async move {
            refresh_notification_prs_with(&notify_gh, &[url.to_owned()]).await
        });
        tokio::time::timeout(Duration::from_secs(15), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the notification gh command started");
        let statuses = refresh_batch_with(
            cache(),
            &manual_gh,
            std::slice::from_ref(&target),
            manual_now,
        )
        .await;
        assert_eq!(statuses[0].state, READY);
        assert_eq!(
            cached_status("pr", url)
                .expect("manual batch written")
                .state,
            READY
        );
        std::fs::write(&gate, b"go").unwrap();
        assert!(
            task.await.unwrap().is_empty(),
            "the older notification answer must not overwrite the manual batch"
        );
        assert_eq!(
            cached_status("pr", url).expect("manual retained").state,
            READY
        );
    }

    /// The in-flight map sweeps only abandoned (map-only) gates: a waiter
    /// keeps its gate, a fresh generation carries no stale completion, and
    /// dropping every holder lets the entry go.
    #[tokio::test]
    async fn gate_sweep_only_drops_abandoned_map_entries() {
        let cache = StatusCache::default();
        let key = "https://github.com/gate-sweep/widget/pull/1";
        let gate = cache.acquire_gate(key).await;
        let waiter = gate.clone();
        drop(gate);
        cache.sweep_in_flight().await;
        assert!(
            cache.in_flight.lock().await.contains_key(key),
            "a gate a waiter still holds is never swept"
        );
        drop(waiter);
        cache.sweep_in_flight().await;
        assert!(
            !cache.in_flight.lock().await.contains_key(key),
            "only the map-only leftover is swept"
        );
        let fresh = cache.acquire_gate(key).await;
        assert!(
            lock_gate(&fresh).await.is_none(),
            "a fresh acquisition starts with no completion"
        );
        drop(fresh);
        cache.sweep_in_flight().await;
        assert!(!cache.in_flight.lock().await.contains_key(key));
    }

    /// Two overlapping batches whose target order is reversed must acquire
    /// their shared gates in the same ascending order: while A is held, the
    /// batch that names B first must still wait on A without holding B, and
    /// both complete once A is released.
    #[tokio::test]
    async fn reverse_order_batch_gates_do_not_hold_each_other_back() {
        use std::task::{Context, Poll, Waker};
        let cache = StatusCache::default();
        let a = target_of("pr", "https://github.com/gate-order/a/pull/1");
        let b = target_of("pr", "https://github.com/gate-order/b/pull/2");
        let gate_a = cache.acquire_gate(a.key()).await;
        let held_a = lock_gate(&gate_a).await;
        let first_targets = [&a, &b];
        let second_targets = [&b, &a];
        let mut first = Box::pin(lock_batch_gates(&cache, &first_targets));
        let mut second = Box::pin(lock_batch_gates(&cache, &second_targets));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(std::future::Future::poll(first.as_mut(), &mut cx).is_pending());
        assert!(std::future::Future::poll(second.as_mut(), &mut cx).is_pending());
        let probe_b = cache.acquire_gate(b.key()).await;
        assert!(
            probe_b.try_lock().is_ok(),
            "a batch waiting on A must not have locked B"
        );
        drop(probe_b);
        drop(held_a);
        drop(gate_a);
        let mut first_done = false;
        let mut second_done = false;
        for _ in 0..4 {
            if !first_done
                && let Poll::Ready(held) = std::future::Future::poll(first.as_mut(), &mut cx)
            {
                drop(held);
                first_done = true;
            }
            if !second_done
                && let Poll::Ready(held) = std::future::Future::poll(second.as_mut(), &mut cx)
            {
                drop(held);
                second_done = true;
            }
            if first_done && second_done {
                break;
            }
        }
        assert!(
            first_done && second_done,
            "both reverse-order batches acquire and finish"
        );
    }

    /// Cancelling a batch that awaits its second gate drops the first guard
    /// and leaves map-only leftovers that the next sweep removes, while a
    /// live gate someone still holds is never deleted.
    #[tokio::test]
    async fn cancelled_gate_wait_sweeps_abandoned_entries_without_deleting_live_ones() {
        use std::task::{Context, Waker};
        let cache = StatusCache::default();
        let a = target_of("pr", "https://github.com/gate-cancel/a/pull/1");
        let b = target_of("pr", "https://github.com/gate-cancel/b/pull/2");
        let gate_b = cache.acquire_gate(b.key()).await;
        let held_b = lock_gate(&gate_b).await;
        let targets = [&a, &b];
        let mut task = Box::pin(lock_batch_gates(&cache, &targets));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(std::future::Future::poll(task.as_mut(), &mut cx).is_pending());
        drop(task);
        cache.sweep_in_flight().await;
        {
            let in_flight = cache.in_flight.lock().await;
            assert!(
                !in_flight.contains_key(a.key()),
                "the cancelled request's abandoned gate is swept"
            );
            assert!(
                in_flight.contains_key(b.key()),
                "a live gate is never deleted by cancellation"
            );
        }
        drop(held_b);
        drop(gate_b);
        cache.sweep_in_flight().await;
        assert!(!cache.in_flight.lock().await.contains_key(b.key()));
    }

    /// A manual request waiting on a gate must NOT coalesce on an automatic
    /// or otherwise unrelated cache write that lands while it waits. Only a
    /// manual completion recorded under the same gate counts.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_refresh_ignores_non_manual_cache_writes_while_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let url = "https://github.com/manual-interleave/widget/pull/1";
        let target = target_of("pr", url);
        let pr = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let gh = notify_echo(
            dir.path(),
            "gh-manual-interleave",
            Some(&log),
            &graphql_batch(&[pr]),
            false,
        );
        let gate = cache().acquire_gate(target.key()).await;
        let guard = lock_gate(&gate).await;
        let task = {
            let gh = gh.clone();
            let target = target.clone();
            tokio::spawn(async move {
                refresh_batch_with(cache(), &gh, std::slice::from_ref(&target), Instant::now())
                    .await
            })
        };
        tokio::task::yield_now().await;
        seed_at_for_test(
            "pr",
            url,
            Instant::now(),
            status_for_test(DRAFT, None, Vec::new(), None),
        );
        drop(guard);
        drop(gate);
        let statuses = task.await.unwrap();
        assert_eq!(
            statuses[0].state, READY,
            "an arbitrary cache write cannot satisfy a manual full read"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().lines().count(),
            1,
            "the manual request really fetched"
        );
    }

    /// A `reviewThreads`-only error or missing thread page keeps the manual
    /// PR's main state/checks/review and leaves only the count unknown; a
    /// whole-alias error is unknown. The notification path still skips every
    /// failed/missing alias strictly.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_batch_keeps_main_status_for_thread_failures_only() {
        let dir = tempfile::tempdir().unwrap();
        let url_thread_err = "https://github.com/manual-partial/thread-err/pull/1";
        let url_missing = "https://github.com/manual-partial/missing/pull/2";
        let url_whole = "https://github.com/manual-partial/whole/pull/3";
        let good = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let mut pr_missing = good.clone();
        pr_missing.as_object_mut().unwrap().remove("reviewThreads");
        let doc = json!({
            "data": {
                "p0": {"pullRequest": good.clone()},
                "p1": {"pullRequest": pr_missing},
                "p2": {"pullRequest": good},
            },
            "errors": [
                {"path": ["p0", "pullRequest", "reviewThreads"], "message": "threads failed"},
                {"path": ["p2", "pullRequest"], "message": "whole alias failed"},
            ],
        });
        let gh = notify_echo(dir.path(), "gh-manual-partial", None, &doc, true);
        let prior = status_for_test(DRAFT, None, Vec::new(), None);
        let urls = [url_thread_err, url_missing, url_whole];
        for url in urls {
            seed_for_test("pr", url, prior.clone());
        }
        let targets: Vec<Target> = urls.iter().map(|url| target_of("pr", url)).collect();
        let statuses = refresh_batch_with(cache(), &gh, &targets, Instant::now()).await;
        assert_eq!(
            statuses[0].state, READY,
            "reviewThreads-only error keeps main state"
        );
        assert_eq!(statuses[0].unresolved, None, "only the count is unknown");
        assert_eq!(
            statuses[1].state, READY,
            "missing reviewThreads keeps main state"
        );
        assert_eq!(statuses[1].unresolved, None);
        assert_eq!(statuses[2].state, UNKNOWN, "a whole-alias error is unknown");

        for url in urls {
            seed_for_test("pr", url, prior.clone());
        }
        let written = refresh_notification_prs_with(
            &gh,
            &urls.iter().map(|url| (*url).to_owned()).collect::<Vec<_>>(),
        )
        .await;
        assert!(
            written.is_empty(),
            "notification skips failed and missing-thread aliases strictly"
        );
        for url in urls {
            assert_eq!(
                cached_status("pr", url).expect("prior kept").state,
                DRAFT,
                "{url}"
            );
        }
    }

    /// When an overflow PR's detailed follow-up fails, the valid batch
    /// status and its floor/pending floor are preserved instead of becoming
    /// `unknown`.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_overflow_detail_failure_keeps_batch_floor_and_pending() {
        let dir = tempfile::tempdir().unwrap();
        let url_threads = "https://github.com/manual-overflow-fail/threads/pull/1";
        let url_checks = "https://github.com/manual-overflow-fail/checks/pull/2";
        let mut pr_threads = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        pr_threads["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": true, "endCursor": "CURSOR"},
            "nodes": [{"isResolved": false}],
        });
        let mut pr_checks = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        pr_checks["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": [],
        });
        pr_checks["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["pageInfo"]["hasNextPage"] =
            json!(true);
        let doc = graphql_batch(&[pr_threads, pr_checks]);
        let body = format!(
            "case \"$*\" in\n  *\"pr view\"*) printf 'not json' ;;\n  *) cat <<'EOF'\n{doc}\nEOF\n    ;;\nesac"
        );
        let gh = notify_script(dir.path(), "gh-overflow-fail", None, &body);
        let targets = vec![target_of("pr", url_threads), target_of("pr", url_checks)];
        let statuses = refresh_batch_with(cache(), &gh, &targets, Instant::now()).await;
        assert_eq!(
            statuses[0].state, READY,
            "a failed overflow detail keeps the valid batch state"
        );
        assert_eq!(statuses[0].unresolved, Some(1));
        assert!(
            statuses[0].unresolved_capped,
            "the batch thread floor survives a failed detail read"
        );
        assert_ne!(
            statuses[1].state, READY,
            "the truncated checks keep their pending floor"
        );
        assert!(
            statuses[1].state_line.contains("pending"),
            "{}",
            statuses[1].state_line
        );
    }

    #[test]
    fn graphql_parts_requires_positive_int32_number() {
        for url in [
            "https://github.com/acme/widget/pull/0",
            "https://github.com/acme/widget/pull/2147483648",
            "https://github.com/acme/widget/pull/18446744073709551615",
        ] {
            let target = target_of("pr", url);
            assert!(graphql_parts(&target).is_none(), "{url}");
        }
        assert!(graphql_parts(&target_of("pr", "https://github.com/acme/widget/pull/1")).is_some());
        assert!(
            graphql_parts(&target_of(
                "pr",
                "https://github.com/acme/widget/pull/2147483647"
            ))
            .is_some()
        );
    }

    /// An illegal number stays out of the batch (and spends no command), so
    /// it cannot poison the other links; the valid PR in the same request
    /// still refreshes in one batch call.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_batch_isolates_illegal_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let valid = "https://github.com/manual-isolate/valid/pull/1";
        let illegal = "https://github.com/manual-isolate/illegal/pull/0";
        let pr = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let gh = notify_echo(
            dir.path(),
            "gh-manual-isolate",
            Some(&log),
            &graphql_batch(&[pr]),
            false,
        );
        let targets = vec![target_of("pr", valid), target_of("pr", illegal)];
        let statuses = refresh_batch_with(cache(), &gh, &targets, Instant::now()).await;
        assert_eq!(statuses[0].state, READY);
        assert_eq!(statuses[1].state, UNKNOWN);
        assert_eq!(
            cached_status("pr", illegal)
                .expect("manual unknown stored")
                .state,
            UNKNOWN
        );
        let args = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = args.lines().collect();
        assert_eq!(calls.len(), 1, "the illegal link spends no command");
        assert!(calls[0].contains("owner0=manual-isolate"), "{}", calls[0]);
        assert!(!calls[0].contains("owner1="), "{}", calls[0]);
    }

    /// A single-link manual refresh whose fetch is delayed does not overwrite
    /// a newer observation written while it was running: the cache and the
    /// returned answer both keep the newer value.
    #[tokio::test]
    async fn single_manual_refresh_keeps_newer_write_made_during_its_fetch() {
        let cache = Arc::new(StatusCache::default());
        let target = target_of("pr", "https://github.com/single-race/widget/pull/1");
        let key = target.key().to_owned();
        let newer = status_for_test(CLOSED, Some("closed"), Vec::new(), None);
        let stale = status_for_test(OPEN, None, Vec::new(), None);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let task = {
            let cache = cache.clone();
            let target = target.clone();
            let stale = stale.clone();
            tokio::spawn(async move {
                status_force(
                    cache.as_ref(),
                    &target,
                    Instant::now(),
                    move || async move {
                        let _ = entered_tx.send(());
                        let _ = release_rx.await;
                        stale
                    },
                )
                .await
            })
        };
        entered_rx.await.unwrap();
        cache.store(&key, Instant::now(), newer.clone());
        release_tx.send(()).unwrap();
        let got = task.await.unwrap();
        assert_eq!(got, newer, "a superseded fetch result must not be returned");
        assert_eq!(cache.latest(&key).expect("cached"), newer);
    }

    /// Reverse ordering for one link: an earlier-started observation that
    /// lands while this manual read is running is older than the manual
    /// observation, so the later manual result still wins.
    #[tokio::test]
    async fn single_manual_refresh_keeps_later_observation_when_earlier_one_lands_first() {
        let cache = Arc::new(StatusCache::default());
        let target = target_of("pr", "https://github.com/single-reverse/widget/pull/1");
        let key = target.key().to_owned();
        let earlier = Instant::now();
        let early = status_for_test(OPEN, None, Vec::new(), None);
        let manual = status_for_test(MERGED, Some("merged"), Vec::new(), None);
        let fetched = manual.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let task = {
            let cache = cache.clone();
            let target = target.clone();
            tokio::spawn(async move {
                status_force(
                    cache.as_ref(),
                    &target,
                    Instant::now(),
                    move || async move {
                        let _ = entered_tx.send(());
                        let _ = release_rx.await;
                        fetched
                    },
                )
                .await
            })
        };
        entered_rx.await.unwrap();
        let (written, effective) =
            cache.store_unless_superseded(&key, earlier, Instant::now(), early.clone());
        assert!(written);
        assert_eq!(effective, early);
        release_tx.send(()).unwrap();
        let got = task.await.unwrap();
        assert_eq!(got, manual, "the later-started manual observation must win");
        assert_eq!(cache.latest(&key).expect("cached"), manual);
    }

    /// A recorded manual completion that the cache has since superseded is
    /// not reused by a waiter: it takes its own fresh manual read instead of
    /// returning the regressed answer.
    #[cfg(unix)]
    #[tokio::test]
    async fn stale_manual_gate_completion_is_not_reused_after_newer_cache_write() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let url = "https://github.com/gate-stale/widget/pull/1";
        let target = target_of("pr", url);
        let cache = Arc::new(StatusCache::default());
        let key = target.key().to_owned();
        let stale = status_for_test(READY, None, Vec::new(), None);
        let newer = status_for_test(OPEN, None, Vec::new(), None);
        let pr = graphql_pr(
            "CLOSED",
            false,
            Some("2026-01-02T03:04:05Z"),
            None,
            None,
            green_checks(),
        );
        let gh = notify_echo(
            dir.path(),
            "gh-gate-stale",
            Some(&log),
            &graphql_batch(&[pr]),
            false,
        );
        let gate = cache.acquire_gate(&key).await;
        let mut guard = lock_gate(&gate).await;
        let task = {
            let cache = cache.clone();
            let gh = gh.clone();
            let target = target.clone();
            tokio::spawn(async move {
                refresh_batch_with(
                    cache.as_ref(),
                    &gh,
                    std::slice::from_ref(&target),
                    Instant::now(),
                )
                .await
            })
        };
        // A completion that would look newer than the waiter's start, plus a
        // newer cache observation that invalidates it.
        record_manual_completion(&mut guard, Instant::now() + Duration::from_secs(1), &stale);
        cache.store(&key, Instant::now(), newer);
        drop(guard);
        drop(gate);
        let statuses = task.await.unwrap();
        assert_eq!(
            statuses[0].state, MERGED,
            "the stale completion must not be reused"
        );
        assert_eq!(cache.latest(&key).expect("cached").state, MERGED);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().lines().count(),
            1,
            "the waiter fetched its own full read"
        );
    }

    /// #142: a manual batch takes an A+B(+C) snapshot; while A's overflow
    /// pagination is waiting, a notification writes newer answers. Neither
    /// the old snapshots nor a delayed detail may write older values back.
    /// C adds the mixed timing: the auto observation starts after the batch
    /// snapshot but before C's detail read, whose main state (MERGED) succeeds
    /// while its thread read fails. C's main state must still win, without
    /// backfilling the old batch thread floor.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_batch_snapshot_never_overwrites_newer_results_during_paged_detail() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let release = dir.path().join("release");
        let url_a = "https://github.com/manual-stale/a/pull/1";
        let url_b = "https://github.com/manual-stale/b/pull/2";
        let url_c = "https://github.com/manual-stale/c/pull/3";
        let target_a = target_of("pr", url_a);
        let target_b = target_of("pr", url_b);
        let target_c = target_of("pr", url_c);
        let mut pr_a_batch = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        pr_a_batch["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": true, "endCursor": "CURSOR"},
            "nodes": [{"isResolved": false}],
        });
        let pr_b_batch = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let mut pr_c_batch = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        pr_c_batch["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": true, "endCursor": "CURSOR"},
            "nodes": [{"isResolved": false}],
        });
        let batch = graphql_batch(&[pr_a_batch, pr_b_batch, pr_c_batch]);
        let flat_a = pr_fixture("OPEN", false, None, None, Some("CLEAN"), green_checks());
        let flat_c = pr_fixture(
            "CLOSED",
            false,
            Some("2026-01-02T03:04:05Z"),
            None,
            None,
            green_checks(),
        );
        let body = format!(
            "case \"$*\" in\n\
               *StatusBatchRefresh*) cat <<'EOF'\n{batch}\nEOF\n ;;\n\
               *\"pr view\"*manual-stale/c/pull/3*)\n\
                 cat <<'EOF'\n{flat_c}\nEOF\n ;;\n\
               *\"pr view\"*)\n\
                 touch '{started}'\n\
                 while [ ! -f '{release}' ]; do sleep 0.01; done\n\
                 cat <<'EOF'\n{flat_a}\nEOF\n ;;\n\
               *RefThreads*) printf 'HTTP/2.0 500 Internal Server Error\\r\\n\\r\\n' ;;\n\
             esac",
            started = started.display(),
            release = release.display(),
        );
        let gh = notify_script(dir.path(), "gh-manual-stale", None, &body);
        let newer = graphql_pr(
            "CLOSED",
            false,
            Some("2026-01-02T03:04:05Z"),
            None,
            None,
            green_checks(),
        );
        let mut auto_c = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        auto_c["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": [
                {"isResolved": false},
                {"isResolved": false},
                {"isResolved": false},
                {"isResolved": false}
            ],
        });
        let notify_gh = notify_echo(
            dir.path(),
            "gh-manual-stale-notify",
            None,
            &graphql_batch(&[newer.clone(), newer, auto_c]),
            false,
        );
        let task = {
            let gh = gh.clone();
            let targets = vec![target_a.clone(), target_b.clone(), target_c.clone()];
            tokio::spawn(
                async move { refresh_batch_with(cache(), &gh, &targets, Instant::now()).await },
            )
        };
        wait_for_file(&started).await;
        assert_eq!(
            refresh_notification_prs_with(
                &notify_gh,
                &[url_a.to_owned(), url_b.to_owned(), url_c.to_owned()]
            )
            .await,
            vec![url_a.to_owned(), url_b.to_owned(), url_c.to_owned()]
        );
        std::fs::write(&release, b"go").unwrap();
        let statuses = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("manual batch finished")
            .unwrap();
        assert_eq!(statuses.len(), 3);
        for (status, url) in statuses[..2].iter().zip([url_a, url_b]) {
            assert_eq!(
                status.state, MERGED,
                "the HTTP answer must not regress: {url}"
            );
            assert_eq!(
                cached_status("pr", url).expect("cached").state,
                MERGED,
                "the old batch snapshot must not overwrite a newer write: {url}"
            );
        }
        assert_eq!(
            statuses[2].state, MERGED,
            "C's successful detail main read must beat the older auto observation"
        );
        let cached_c = cached_status("pr", url_c).expect("cached");
        assert_eq!(cached_c.state, MERGED);
        for status in [&statuses[2], &cached_c] {
            assert_ne!(
                status.unresolved,
                Some(1),
                "the old batch thread floor must not be backfilled"
            );
            assert!(!status.unresolved_capped);
            let watch = status.watch.as_ref().expect("watch baseline");
            assert_ne!(watch.unresolved, Some(1));
            assert!(!watch.unresolved_capped);
        }
    }

    /// No-race overflow detail keeps the batch floor/watch only when no
    /// newer-than-batch observation exists; otherwise threads stay unknown.
    #[test]
    fn overflow_detail_backfills_batch_threads_only_without_newer_observation() {
        let batch = status_for_test(OPEN, None, Vec::new(), None).with_unresolved_page(1, true);
        let detail = status_for_test(MERGED, Some("merged"), Vec::new(), None);
        let with_floor = merge_overflow_detail(&batch, detail.clone(), true);
        assert_eq!(with_floor.state, MERGED);
        assert_eq!(with_floor.unresolved, Some(1));
        assert!(with_floor.unresolved_capped);
        let watch = with_floor.watch.as_ref().expect("watch");
        assert_eq!((watch.unresolved, watch.unresolved_capped), (Some(1), true));
        let unknown = merge_overflow_detail(&batch, detail, false);
        assert_eq!(unknown.state, MERGED);
        assert_eq!(unknown.unresolved, None);
        assert!(!unknown.unresolved_capped);
        let watch = unknown.watch.as_ref().expect("watch");
        assert_eq!((watch.unresolved, watch.unresolved_capped), (None, false));
    }

    /// Reverse ordering for a batch: an earlier-started watch observation
    /// lands while this manual batch waits on its thread pagination, but the
    /// later-started manual detail must still win cache and answer.
    #[cfg(unix)]
    #[tokio::test]
    async fn manual_batch_later_observation_beats_earlier_landed_write() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let release = dir.path().join("release");
        let url = "https://github.com/manual-reverse/widget/pull/1";
        let target = target_of("pr", url);
        let early = Instant::now();
        let early_status = status_for_test(OPEN, None, Vec::new(), None);
        let mut pr_batch = graphql_pr("OPEN", false, None, None, Some("CLEAN"), green_checks());
        pr_batch["reviewThreads"] = json!({
            "pageInfo": {"hasNextPage": true, "endCursor": "CURSOR"},
            "nodes": [{"isResolved": false}],
        });
        let batch = graphql_batch(&[pr_batch]);
        let flat_manual = pr_fixture(
            "CLOSED",
            false,
            Some("2026-01-02T03:04:05Z"),
            None,
            None,
            green_checks(),
        );
        let thread_doc = thread_answer(json!([]), false);
        let body = format!(
            "case \"$*\" in\n\
               *StatusBatchRefresh*) cat <<'EOF'\n{batch}\nEOF\n ;;\n\
               *\"pr view\"*)\n\
                 touch '{started}'\n\
                 while [ ! -f '{release}' ]; do sleep 0.01; done\n\
                 cat <<'EOF'\n{flat_manual}\nEOF\n ;;\n\
               *RefThreads*) {thread_doc} ;;\n\
             esac",
            started = started.display(),
            release = release.display(),
        );
        let gh = notify_script(dir.path(), "gh-manual-reverse", None, &body);
        let task = {
            let gh = gh.clone();
            let target = target.clone();
            tokio::spawn(async move {
                refresh_batch_with(cache(), &gh, std::slice::from_ref(&target), Instant::now())
                    .await
            })
        };
        wait_for_file(&started).await;
        assert!(store_watch_status(&target, early, early_status));
        std::fs::write(&release, b"go").unwrap();
        let statuses = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("manual batch finished")
            .unwrap();
        assert_eq!(statuses[0].state, MERGED);
        assert_eq!(
            cached_status("pr", url).expect("cached").state,
            MERGED,
            "the later-started manual observation must win"
        );
    }

    /// `watch_batch_status` tolerates a missing thread read (leaving only the
    /// count unknown) while `batch_status` keeps the notification/watcher
    /// strict policy unchanged.
    #[test]
    fn watch_batch_status_allows_unknown_threads_without_loosening_notification() {
        let pr = json!({
            "state": "OPEN",
            "isDraft": false,
            "mergedAt": null,
            "title": "Threads unknown",
            "reviewDecision": null,
            "mergeStateStatus": "CLEAN",
            "headRefOid": "255e5c0deadbeefcafe",
            "additions": 0,
            "deletions": 0,
            "changedFiles": 0,
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": {
                "pageInfo": {"hasNextPage": false},
                "nodes": [
                    {"__typename": "StatusContext", "context": "ci/unit", "state": "SUCCESS"},
                ]
            }}}}]}
        });
        let doc = json!({"data": {"p0": {"pullRequest": pr}}});
        let target = target_of("pr", "https://github.com/watch-map/widget/pull/5");
        assert!(
            batch_status(&doc, 0, &target).is_none(),
            "notification skips a missing thread read strictly"
        );
        let watched = watch_batch_status(&doc, 0, &target).expect("watch keeps the main status");
        assert_eq!(watched.state, READY);
        assert_eq!(watched.unresolved, None);
        let issue_target = target_of("issue", "https://github.com/watch-map/widget/issues/5");
        let issue_doc = json!({"data": {"p0": {"issue": {"state": "CLOSED", "title": "t"}}}});
        assert_eq!(
            watch_batch_status(&issue_doc, 0, &issue_target)
                .expect("issue mapped")
                .state,
            CLOSED
        );
        let stack = target_of("stack", "https://github.com/watch-map/widget/stack/5");
        assert!(watch_batch_status(&issue_doc, 0, &stack).is_none());
    }
}
