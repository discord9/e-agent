//! Logical transcript history. An omitted scope normalizes to the current
//! session; list/search/read all take the scoped path with provenance.

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agent::{Message, SessionEntry, Tool, ToolOutput, ToolSpec};
use crate::output_receipt::FieldId;
use crate::session_store::{
    HISTORY_KIND_NAMES, HISTORY_SCAN_MAX_ROWS, HistoryEntry, HistoryKind, HistoryQuery,
    HistoryWindowExhausted, SessionStore, derive_workspace_id, hit_kind,
};

pub const HISTORY_DEFAULT_LIMIT: usize = 20;
pub const HISTORY_MAX_LIMIT: usize = 100;
/// A bounded search keeps one runaway global scan from occupying a turn for
/// minutes. On expiry the caller gets an explicit error, never a partial or
/// empty result page.
const HISTORY_SEARCH_TIMEOUT: Duration = Duration::from_secs(60);
/// One hit's snippet budget in CHARS. A whole page of hits has to survive the
/// provider's 12 KiB request-side truncation, so a hit carries a bounded
/// match-centred excerpt plus its provenance — never the full entry (the body
/// is one `read` away).
pub const HISTORY_SNIPPET_CHARS: usize = 200;
/// Floor the page budget shrinks a snippet to before the page itself is cut
/// short: a hit must always show some of the text it matched.
const HISTORY_SNIPPET_MIN_CHARS: usize = 96;
/// Target size of one WHOLE tool response — the outer object, every hit and
/// `next_cursor` — comfortably under the 12 KiB provider copy bound.
///
/// It is measured on the final serialized body, so the outer object, the cursor
/// and a caller's long query all count against it and a page that does not fit
/// ends early on its cursor. The one thing it cannot bound is a SINGLE hit whose
/// own provenance is already that big: a pathological `workspace_id` (a very
/// long path, or one whose characters escape to 3-6 bytes in JSON) is returned
/// as-is — a response can never be smaller than its one hit — and the provider's
/// own head/tail bound then applies. Real ids are far below that.
const HISTORY_RESPONSE_BYTES: usize = 9 * 1024;
/// One `read` body budget in BYTES before it is served as an explicit
/// `read_output ref=…` hint instead. `read` exists to hand back the body, so
/// the budget is far more generous than a hit's snippet and stays under the
/// 12 KiB provider copy bound.
pub const HISTORY_READ_BYTES: usize = 8 * 1024;

pub struct History;

#[async_trait]
impl Tool for History {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "history".into(),
            description: "Read logical transcripts. Per action: `read` requires `seq` and only `session` scope; `search` requires `query`; `limit` and `cursor` apply only to `list`/`search`. An omitted `scope` means `session`; omitted `workspace_id`/`session_id` default to the current workspace/session (in session scope, a `workspace_id` other than the current workspace requires `session_id`). `list`/`search` return lightweight hits — `workspace_id`, `session_id`, `seq`, `kind` and a bounded `snippet` — plus `next_cursor`; the body is one `read` away, so pass the hit's `workspace_id`, `session_id` and `seq` to `read`, which reads exactly that entry and never substitutes another workspace's row. Only when `workspace_id` is omitted does `read` fall back: the current workspace first, then a store-wide lookup by session and that exact `seq`, which reports an ambiguity error instead of choosing one when several workspaces hold it. A page can carry fewer hits than `limit` and still have `next_cursor` (the page is byte-budgeted and snippets shrink first): keep paging until `next_cursor` is null. `read` returns the entry body (a background completion's `output`, a message's text). A body over 8 KiB that IS a single persisted field of the CURRENT session's entry is served head+tail with a `read_output ref=…` that pages the rest; any other long body — another session's, or a projection of several fields — is returned whole as `text` with a `note`, because `read_output` refs only resolve against this session. `global` searches this configured store only. `search` matches `query` literally and case-sensitively over User content, Assistant text and tool calls (tool name plus the unparsed argument JSON), Notice text, and background-completion output and label; it does not search tool results, reasoning, compaction summaries, or other fields. A search is bounded to 60 seconds and to a fixed scan window: a timeout or an exhausted window is an explicit error, never an empty or partial result. `kind` (`list`/`search` only, never `read`) keeps only hits of ONE kind — the same lowercase value a hit's `kind` shows, with the accepted values enumerated in the schema. It filters BEFORE `limit`: with no `query`, `list` in the `session` scope returns that kind's newest N hits (the newest-N guarantee is scoped to one session); wider scopes keep the order the store already returns, because the filter never re-sorts a page. The page byte budget still applies, so a page can carry fewer hits than `limit` and a `next_cursor`; on Greptime and JSONL the filter spends the same bounded candidate scan window (an exhausted window is an explicit error, never a short page). A cursor continues only the same `kind`: reusing one with a different or missing `kind` is an error. An unknown kind is an error naming the accepted ones.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "read", "search"],
                        "description": "`list` returns lightweight hits; `read` returns one entry body; `search` finds entries matching `query`."
                    },
                    "seq": {
                        "type": "integer",
                        "description": "`read` only, and required there: exact sequence id of the entry to read."
                    },
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "description": "`search` only, and required there: literal, case-sensitive query."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "`list`/`search` only: maximum hits per page (default 20)."
                    },
                    "kind": {
                        "type": "string",
                        "enum": known_kinds(),
                        "description": "`list`/`search` only: keep only hits of this kind (exactly a hit's `kind`, lowercase). Filtered before `limit`."
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["global", "workspace", "session"],
                        "description": "Defaults to `session`. `read` supports only `session`; `list`/`search` support all three."
                    },
                    "workspace_id": {"type": "string", "minLength": 1},
                    "session_id": {"type": "string", "minLength": 1},
                    "cursor": {
                        "type": "string",
                        "minLength": 1,
                        "description": "`list`/`search` only: opaque `next_cursor` from the previous page."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        }
    }
    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("history is executed by the session runner".into())
    }
}

/// Every accepted `kind` value, straight from the one vocabulary a hit's
/// `kind` also comes from (so the schema, the error text and the filter can
/// never drift apart).
fn known_kinds() -> Vec<&'static str> {
    HISTORY_KIND_NAMES.to_vec()
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Scope {
    Global,
    Workspace,
    Session,
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    action: String,
    scope: Scope,
    workspace_id: Option<String>,
    session_id: Option<String>,
    /// Digest of the request's query, never the query itself: a cursor must not
    /// carry kilobytes of needle text into a byte-budgeted response.
    #[serde(default)]
    query_hash: Option<String>,
    /// The `kind` this page was filtered by: a cursor continues exactly the
    /// filter that produced it, never a different (or unfiltered) walk.
    /// Omitted when there was no filter, so an unfiltered cursor keeps the
    /// exact shape it always had and a cursor written before this field
    /// existed still deserializes (and still matches an unfiltered request).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    after_workspace: String,
    after_session: String,
    after_seq: i64,
    #[serde(default)]
    after_event_time: Option<chrono::NaiveDateTime>,
}

struct Args {
    action: String,
    limit: usize,
    seq: Option<i64>,
    query: Option<String>,
    kind: Option<HistoryKind>,
    scope: Option<Scope>,
    workspace_id: Option<String>,
    session_id: Option<String>,
    cursor: Option<String>,
}

pub async fn execute(
    store: &SessionStore,
    root: &std::path::Path,
    session: &str,
    arguments: &Value,
) -> Result<String, String> {
    let args = parse_arguments(arguments)?;
    let selectors = resolve_selectors(root, session, &args)?;
    if args.action == "search" {
        return search_with_timeout(
            HISTORY_SEARCH_TIMEOUT,
            execute_scoped(store, root, session, selectors, args),
        )
        .await;
    }
    execute_scoped(store, root, session, selectors, args).await
}

/// Bound a search without turning a timeout into an empty result page: an
/// unfinished scan is reported as an error so it can never be mistaken for
/// "no matches". `limit` only caps returned entries, not scan work, so the
/// error points at narrowing the scope/query instead.
async fn search_with_timeout<F>(timeout: Duration, search: F) -> Result<String, String>
where
    F: std::future::Future<Output = Result<String, String>>,
{
    tokio::time::timeout(timeout, search).await.map_err(|_| {
        format!(
            "history search timed out after {}s and was stopped; no results were returned. \
             This is a timeout, not an empty result. Narrow the search: use scope \"session\" or \
             \"workspace\" instead of \"global\", or a more specific literal query fragment.",
            timeout.as_secs_f64()
        )
    })?
}

/// Effective selectors after defaults. An omitted scope means `session`; an
/// omitted `workspace_id` means the current workspace; an omitted
/// `session_id` means the current session only while the selected workspace
/// is the current one. A foreign workspace must name its session.
struct Selectors {
    scope: Scope,
    workspace_id: Option<String>,
    session_id: Option<String>,
}

fn resolve_selectors(
    root: &std::path::Path,
    current_session: &str,
    args: &Args,
) -> Result<Selectors, String> {
    let scope = args.scope.unwrap_or(Scope::Session);
    let current_workspace = derive_workspace_id(root);
    match scope {
        Scope::Global => Ok(Selectors {
            scope,
            workspace_id: None,
            session_id: None,
        }),
        Scope::Workspace => Ok(Selectors {
            scope,
            workspace_id: Some(args.workspace_id.clone().unwrap_or(current_workspace)),
            session_id: None,
        }),
        Scope::Session => {
            let workspace_id = args
                .workspace_id
                .clone()
                .unwrap_or_else(|| current_workspace.clone());
            let session_id = match args.session_id.clone() {
                Some(id) => id,
                None if workspace_id == current_workspace => current_session.to_owned(),
                None => {
                    return Err(
                        "history requires `session_id` when `workspace_id` is not the current workspace"
                            .into(),
                    );
                }
            };
            Ok(Selectors {
                scope,
                workspace_id: Some(workspace_id),
                session_id: Some(session_id),
            })
        }
    }
}

async fn execute_scoped(
    store: &SessionStore,
    root: &std::path::Path,
    session: &str,
    selectors: Selectors,
    args: Args,
) -> Result<String, String> {
    let Selectors {
        scope,
        workspace_id,
        session_id,
    } = selectors;
    if args.action == "read" && scope != Scope::Session {
        return Err("history read requires scope `session` or no scope".into());
    }
    if args.action == "read" {
        return read_entry(store, root, session, workspace_id, session_id, &args).await;
    }
    let cursor = args
        .cursor
        .as_deref()
        .map(|raw| {
            serde_json::from_str::<Cursor>(raw).map_err(|_| "invalid history cursor".to_owned())
        })
        .transpose()?;
    if let Some(cursor) = &cursor {
        if cursor.action != args.action
            || cursor.scope != scope
            || cursor.workspace_id != workspace_id
            || cursor.session_id != session_id
            || cursor.query_hash != query_digest(args.query.as_deref())
            || cursor.kind.as_deref() != args.kind.map(|kind| kind.name)
        {
            return Err("history cursor does not match this request".into());
        }
        if cursor.after_workspace.is_empty()
            || cursor.after_session.is_empty()
            || (store.history_query_uses_event_time_keyset() && cursor.after_event_time.is_none())
        {
            return Err("invalid history cursor".into());
        }
        crate::session::validate_session_name(&cursor.after_session)
            .map_err(|_| "invalid history cursor")?;
        if workspace_id
            .as_ref()
            .is_some_and(|id| id != &cursor.after_workspace)
            || session_id
                .as_ref()
                .is_some_and(|id| id != &cursor.after_session)
        {
            return Err("history cursor is outside selected scope".into());
        }
    }
    let mut page = Vec::new();
    let mut more = false;
    if store.supports_history_query() {
        let entries = store
            .query_history(&HistoryQuery {
                workspace_id: workspace_id.clone(),
                session_id: session_id.clone(),
                query: args.query.clone(),
                kind: args.kind,
                after: cursor.as_ref().map(|c| {
                    (
                        c.after_workspace.clone(),
                        c.after_session.clone(),
                        c.after_seq,
                    )
                }),
                after_event_time: cursor.as_ref().and_then(|c| c.after_event_time),
                exact_seq: None,
                limit: args.limit + 1,
            })
            .await
            .map_err(history_load_error)?;
        more = entries.len() > args.limit;
        page.extend(entries.into_iter().take(args.limit));
    } else {
        // JSONL has no query surface: scan its session files newest-first,
        // one bounded window at a time, and stop at the same explicit scan cap
        // the SQL backends use so a huge workspace reports an exhausted window
        // instead of returning a page that pretends the log ended.
        let mut after = cursor
            .as_ref()
            .map(|c| (c.after_workspace.clone(), c.after_session.clone()));
        let mut pending_cursor = cursor.as_ref();
        let mut scanned = 0usize;
        'scan: loop {
            let keys = if let Some(cursor) = pending_cursor.take() {
                vec![(cursor.after_workspace.clone(), cursor.after_session.clone())]
            } else {
                store
                    .history_session_keys(
                        root,
                        workspace_id.as_deref(),
                        session_id.as_deref(),
                        after.as_ref().map(|(w, s)| (w.as_str(), s.as_str())),
                        32,
                    )
                    .await
                    .map_err(history_load_error)?
            };
            if keys.is_empty() {
                break;
            }
            for (workspace, session) in keys {
                let loaded = store
                    .load_history_session(root, &workspace, &session)
                    .await
                    .map_err(history_load_error)?;
                for (seq, entry) in ordered_entries(&loaded) {
                    // Rows at or above the cursor were delivered by an earlier
                    // page: skip them BEFORE counting, so resuming near the end
                    // of a long session never spends the scan window on rows
                    // this request may not return.
                    if cursor.as_ref().is_some_and(|c| {
                        c.after_workspace == workspace
                            && c.after_session == session
                            && seq >= c.after_seq
                    }) {
                        continue;
                    }
                    scanned += 1;
                    if scanned > HISTORY_SCAN_MAX_ROWS {
                        return Err(window_exhausted(scanned));
                    }
                    // Filtered BEFORE search and page fill, matching the SQL
                    // backends' filter-before-limit behavior.
                    if args.kind.is_some_and(|kind| hit_kind(entry) != kind.name) {
                        continue;
                    }
                    if args.action == "search"
                        && !searchable_content(entry).is_some_and(|text| {
                            text.contains(args.query.as_deref().expect("search query"))
                        })
                    {
                        continue;
                    }
                    page.push(HistoryEntry {
                        workspace_id: workspace.clone(),
                        session_id: session.clone(),
                        seq,
                        event_time: None,
                        entry: entry.clone(),
                    });
                    if page.len() > args.limit {
                        more = true;
                        break 'scan;
                    }
                }
                after = Some((workspace, session));
            }
        }
    }
    page.truncate(args.limit);
    let cursor_for = |rendered: &[HistoryEntry]| {
        next_cursor_for(&args, scope, &workspace_id, &session_id, rendered)
    };
    Ok(render_page(&page, args.query.as_deref(), more, &cursor_for))
}

/// Read one hit's body. A hit carries its full provenance — `workspace_id`,
/// `session_id` and `seq` — and `read` looks up EXACTLY that entry; it never
/// substitutes another workspace's row. The only convenience for a caller that
/// names just `session_id` is a narrow fallback: the current workspace first,
/// then a store-wide lookup by session + that exact seq, which REFUSES to choose
/// when several workspaces hold it (an ambiguity error names them).
async fn read_entry(
    store: &SessionStore,
    root: &std::path::Path,
    session: &str,
    workspace_id: Option<String>,
    session_id: Option<String>,
    args: &Args,
) -> Result<String, String> {
    let seq = args.seq.expect("validated");
    let scoped = load_exact(store, root, workspace_id, session_id.clone(), seq, 1).await?;
    if let Some(entry) = scoped.into_iter().next() {
        return Ok(render_read(&entry, root, session));
    }
    if args.workspace_id.is_some() || !store.supports_history_query() {
        return Err(NOT_FOUND.into());
    }
    // Only a session id was given: look that exact seq up store-wide, but never
    // pick one of several matches.
    let found = load_exact(store, root, None, session_id, seq, 2).await?;
    match found.as_slice() {
        [] => Err(NOT_FOUND.into()),
        [entry] => Ok(render_read(entry, root, session)),
        many => {
            let mut workspaces = many
                .iter()
                .map(|entry| entry.workspace_id.as_str())
                .collect::<Vec<_>>();
            workspaces.sort_unstable();
            Err(format!(
                "history entry is ambiguous: seq {seq} of session `{}` exists in {} workspaces ({}); \
                 pass the hit's `workspace_id` to choose one",
                many[0].session_id,
                workspaces.len(),
                workspaces.join(", ")
            ))
        }
    }
}

/// The model-facing miss: name what the hit actually carries.
const NOT_FOUND: &str =
    "history entry not found (pass the hit's `workspace_id` and `session_id` with `seq`)";

/// Select the logical entries for exactly `seq` within `session_id`, folded to
/// the newest physical version per workspace. With `workspace_id = None` the
/// result holds one entry per matching workspace (the caller decides whether
/// that is a unique hit or an ambiguous one); with a workspace it holds at most
/// one.
async fn load_exact(
    store: &SessionStore,
    root: &std::path::Path,
    workspace_id: Option<String>,
    session_id: Option<String>,
    seq: i64,
    limit: usize,
) -> Result<Vec<HistoryEntry>, String> {
    if store.supports_history_query() {
        return store
            .query_history(&HistoryQuery {
                workspace_id,
                session_id,
                query: None,
                kind: None,
                after: None,
                after_event_time: None,
                exact_seq: Some(seq),
                limit,
            })
            .await
            .map_err(history_load_error);
    }
    let (workspace_id, session_id) = (
        workspace_id.expect("session workspace"),
        session_id.expect("session id"),
    );
    let entries = store
        .load_history_session(root, &workspace_id, &session_id)
        .await
        .map_err(history_load_error)?;
    Ok(entries
        .into_iter()
        .find(|(n, _)| *n == seq)
        .map(|(seq, entry)| HistoryEntry {
            workspace_id,
            session_id,
            seq,
            event_time: None,
            entry,
        })
        .into_iter()
        .collect())
}

/// One `read` result: provenance plus the entry's readable body (a background
/// completion's `output`, a message's text, …). A body too long to inline is
/// served as an explicit head+tail projection that names the `read_output` ref
/// paging the rest, so `read` can never be silently cut by the provider's copy
/// bound. The ref is emitted only for an entry of THIS session: `read_output`
/// resolves refs against the runner's own store, so a foreign ref would read
/// the wrong row — a foreign long body is served whole and the ordinary
/// provider-side bound carries its own (resolvable) tool-result ref.
fn render_read(entry: &HistoryEntry, root: &std::path::Path, session: &str) -> String {
    let (body, field) = read_body(&entry.entry);
    // A `read_output` ref pages ONE persisted field of THIS session's entry: it
    // resolves against the runner's own store, so it is offered only when the
    // entry belongs to the current workspace AND session and the body IS that
    // single field. Nothing here is portable across sessions, and the tool
    // description says so.
    let here = entry.workspace_id == derive_workspace_id(root) && entry.session_id == session;
    let reference = here
        .then_some(field)
        .flatten()
        .map(|field| crate::output_receipt::direct_ref(entry.seq, field));
    let long = body.len() > HISTORY_READ_BYTES;
    let mut value = json!({
        "workspace_id": entry.workspace_id,
        "session_id": entry.session_id,
        "seq": entry.seq,
        "kind": hit_kind(&entry.entry),
        "bytes": body.len(),
    });
    match reference {
        Some(reference) if long => {
            value["text"] = json!(bound_body(&body, &reference));
            value["truncated"] = json!(true);
            value["read_output"] = json!(reference);
        }
        _ => {
            value["text"] = json!(body);
            if long {
                // Say why no ref came with it instead of implying the text was
                // paged somewhere.
                value["note"] = json!(format!(
                    "body returned whole ({} bytes): a read_output ref pages only a single persisted \
                     field of the CURRENT session's entry, so none is offered for this one",
                    body.len()
                ));
            }
        }
    }
    value.to_string()
}

/// UTF-8-safe head+tail projection of a long `read` body: the omitted byte
/// count is always explicit, and `reference` names the field that pages it.
fn bound_body(body: &str, reference: &str) -> String {
    const HEAD: usize = 5 * 1024;
    const TAIL: usize = 2 * 1024;
    let head = crate::output_receipt::utf8_back_boundary(body.as_bytes(), HEAD);
    let tail = crate::output_receipt::utf8_front_boundary(body.as_bytes(), body.len() - TAIL);
    if tail <= head {
        return format!(
            "{}\n[truncated: {} bytes omitted; read_output ref={reference}]\n",
            &body[..head],
            body.len() - head
        );
    }
    format!(
        "{}\n[truncated: {} bytes omitted; read_output ref={reference}]\n{}",
        &body[..head],
        tail - head,
        &body[tail..]
    )
}

/// The readable body of one entry and the persisted field that carries it (the
/// field a `read_output` ref pages). A background completion's body is its
/// `output`; entries with no pageable field carry no ref.
fn read_body(entry: &SessionEntry) -> (String, Option<FieldId>) {
    match entry {
        SessionEntry::Message {
            message: Message::User { content, .. },
        } => (content.clone(), Some(FieldId::UserContent)),
        SessionEntry::Message {
            message: Message::Assistant(assistant),
        } => (
            searchable_content(entry).unwrap_or_default(),
            assistant
                .tool_calls
                .is_empty()
                .then_some(FieldId::AssistantContent),
        ),
        SessionEntry::Message {
            message: Message::Tool { content, .. },
        } => (content.clone(), Some(FieldId::ToolContent)),
        SessionEntry::Message {
            message: Message::System { content },
        } => (content.clone(), None),
        SessionEntry::Notice { text } => (text.clone(), Some(FieldId::NoticeText)),
        SessionEntry::BackgroundCompletion { output, .. } => {
            (output.clone(), Some(FieldId::BgOutput))
        }
        SessionEntry::Compaction { summary, .. } => {
            (summary.clone(), Some(FieldId::CompactionSummary))
        }
        SessionEntry::Error { text } => (text.clone(), None),
        SessionEntry::ForkedFrom { .. } => (entry.forked_from_text().unwrap_or_default(), None),
        SessionEntry::GoalUpdated { goal } => (
            goal.as_ref()
                .map(|goal| serde_json::to_string(goal).unwrap_or_default())
                .unwrap_or_else(|| "goal cleared".to_owned()),
            None,
        ),
        SessionEntry::GoalContinuation { continuation } => {
            ("continuation ".to_owned() + &continuation.describe(), None)
        }
    }
}

/// Render one page's response: lightweight hits plus the continuation cursor,
/// aiming at [`HISTORY_RESPONSE_BYTES`]. The budget is measured on the FINAL
/// serialized body, so the outer object and the cursor are paid for too. The
/// snippet shrinks first (down to a floor that still shows the match) and only
/// then does the page end early — a cut page keeps the cursor of its last
/// RENDERED hit, so nothing is dropped or repeated. The single-hit case is the
/// documented exception: a hit whose provenance alone exceeds the budget is
/// returned whole rather than mangled.
fn render_page(
    page: &[HistoryEntry],
    query: Option<&str>,
    more: bool,
    cursor_for: &dyn Fn(&[HistoryEntry]) -> Option<String>,
) -> String {
    let mut chars = HISTORY_SNIPPET_CHARS;
    let mut take = page.len();
    loop {
        let hits = page[..take]
            .iter()
            .map(|entry| hit_value(entry, query, chars))
            .collect::<Vec<_>>();
        let cursor = (more || take < page.len())
            .then(|| cursor_for(&page[..take]))
            .flatten();
        let body = json!({"entries": hits, "next_cursor": cursor}).to_string();
        if body.len() <= HISTORY_RESPONSE_BYTES || (chars <= HISTORY_SNIPPET_MIN_CHARS && take <= 1)
        {
            return body;
        }
        if chars > HISTORY_SNIPPET_MIN_CHARS {
            chars = (chars * 3 / 4).max(HISTORY_SNIPPET_MIN_CHARS);
        } else {
            take = take.saturating_sub(1);
        }
    }
}

fn hit_value(entry: &HistoryEntry, query: Option<&str>, snippet_chars: usize) -> Value {
    let text = match query {
        Some(_) => searchable_content(&entry.entry).unwrap_or_else(|| preview_text(&entry.entry)),
        None => preview_text(&entry.entry),
    };
    json!({
        "workspace_id": entry.workspace_id,
        "session_id": entry.session_id,
        "seq": entry.seq,
        "kind": hit_kind(&entry.entry),
        "snippet": snippet(&text, query, snippet_chars),
    })
}

/// A VERBATIM window of `text` around the actual match, at most `max_chars`
/// CHARACTERS, with `…` on each side that was elided.
///
/// The window is positioned from the match's REAL offset in `text` — never from
/// a re-rendered copy whose offsets have shifted — so the hit that made this row
/// match is inside it. A marker character is reserved only on a side that
/// actually loses text, so a one-character match at the very end of the text
/// still appears instead of being eaten by a trailing `…`.
fn snippet(text: &str, needle: Option<&str>, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    if total <= max_chars {
        return text.to_owned();
    }
    let budget = max_chars.max(3);
    let at = match_offset(text, needle);
    let lead = (budget / 3).min(60);
    let start = at.saturating_sub(lead);
    let head_cut = start > 0;
    let room = budget - usize::from(head_cut);
    let available = total - start;
    let tail_cut = available > room;
    let content = if tail_cut { room - 1 } else { available }
        .max(1)
        .min(available);
    let end = start + content;
    let mut out = String::with_capacity(budget);
    if head_cut {
        out.push('…');
    }
    out.extend(chars[start..end].iter());
    if tail_cut {
        out.push('…');
    }
    out
}

/// The match's offset in CHARACTERS within the ORIGINAL text. A needle that
/// only matched across a projected field join has no contiguous occurrence, so
/// its longest non-empty line is used instead; with no needle (a `list` hit) the
/// window starts at the top.
fn match_offset(text: &str, needle: Option<&str>) -> usize {
    needle
        .and_then(|needle| {
            text.find(needle)
                .or_else(|| longest_line(needle).and_then(|line| text.find(line)))
        })
        .map_or(0, |byte| text[..byte].chars().count())
}

/// The first 16 hex digits of the request's query: a cursor carries this instead
/// of the query text, so paging never spends the response budget on the needle.
fn query_digest(query: Option<&str>) -> Option<String> {
    query.map(|query| crate::agent::image_sha256(query.as_bytes())[..16].to_owned())
}

fn longest_line(needle: &str) -> Option<&str> {
    needle
        .split('\n')
        .filter(|line| !line.is_empty())
        .max_by_key(|line| line.len())
}

/// The store-independent `list` snippet source: every kind's readable text,
/// including the kinds `search` deliberately skips (tool results, summaries,
/// harness errors), because `list` is browsing rather than matching.
fn preview_text(entry: &SessionEntry) -> String {
    match entry {
        SessionEntry::Message {
            message: Message::Tool { content, .. },
        } => content.clone(),
        SessionEntry::Message {
            message: Message::System { content },
        } => content.clone(),
        SessionEntry::Error { text } => text.clone(),
        SessionEntry::ForkedFrom { .. } => entry.forked_from_text().unwrap_or_default(),
        other => searchable_content(other).unwrap_or_default(),
    }
}

/// The continuation cursor for the LAST RENDERED hit, so a page cut by the byte
/// budget continues exactly where it stopped (no repeats, no gaps).
fn next_cursor_for(
    args: &Args,
    scope: Scope,
    workspace_id: &Option<String>,
    session_id: &Option<String>,
    rendered: &[HistoryEntry],
) -> Option<String> {
    rendered.last().map(|entry| {
        serde_json::to_string(&Cursor {
            action: args.action.clone(),
            scope,
            workspace_id: workspace_id.clone(),
            session_id: session_id.clone(),
            query_hash: query_digest(args.query.as_deref()),
            kind: args.kind.map(|kind| kind.name.to_owned()),
            after_workspace: entry.workspace_id.clone(),
            after_session: entry.session_id.clone(),
            after_seq: entry.seq,
            after_event_time: entry.event_time,
        })
        .expect("cursor serializes")
    })
}

fn window_exhausted(scanned: usize) -> String {
    HistoryWindowExhausted { scanned }.to_string()
}

fn history_load_error(error: anyhow::Error) -> String {
    if let Some(exhausted) = error.downcast_ref::<HistoryWindowExhausted>() {
        // Already model-facing and path-free: an exhausted bounded scan is an
        // explicit error, never an empty or short page.
        return exhausted.to_string();
    }
    tracing::error!("history: cannot load entries: {error:#}");
    "cannot load session history".into()
}

fn ordered_entries(entries: &[(i64, SessionEntry)]) -> Vec<(i64, &SessionEntry)> {
    let mut out = entries
        .iter()
        .map(|(seq, entry)| (*seq, entry))
        .collect::<Vec<_>>();
    out.sort_by_key(|a| std::cmp::Reverse(a.0));
    out
}
/// Searchable text projection: User content, Assistant content plus every
/// tool call's name and raw argument string, Notice text, and a background
/// completion's `output` plus its `label`.
///
/// A background completion is included because its `output` is the only copy of
/// a subagent's final receipt in the parent transcript — dropping it made the
/// child's conclusion unfindable. Tool result content, reasoning, compaction
/// summaries and system text stay out: a summary is a model-written paraphrase
/// of entries that are each still persisted and searchable at their source, so
/// indexing it would return a paraphrase where the user's actual words exist.
pub(crate) fn searchable_content(entry: &SessionEntry) -> Option<String> {
    match entry {
        SessionEntry::Message {
            message: Message::User { content, .. },
        } => Some(content.clone()),
        SessionEntry::Message {
            message: Message::Assistant(a),
        } => {
            let mut text = a.content.clone().unwrap_or_default();
            for call in &a.tool_calls {
                text.push('\n');
                text.push_str(&call.name);
                text.push('\n');
                text.push_str(&call.arguments);
            }
            (!text.is_empty()).then_some(text)
        }
        SessionEntry::Notice { text } => Some(text.clone()),
        SessionEntry::BackgroundCompletion { output, label, .. } => {
            let mut text = output.clone();
            if let Some(label) = label {
                text.push('\n');
                text.push_str(label);
            }
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// Accept a JSON integer or a numeric string. Models routinely stringify
/// integers (`"limit": "40"`); the schema still declares an integer, but a
/// value that parses cleanly should not turn the call into a tool error.
fn integer_arg(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
}

fn parse_arguments(arguments: &Value) -> Result<Args, String> {
    let object = arguments
        .as_object()
        .ok_or("history arguments must be a JSON object")?;
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .ok_or("history requires `action` (`list`, `read`, or `search`)")?
        .to_owned();
    if !matches!(action.as_str(), "list" | "read" | "search") {
        return Err(format!(
            "unknown history action `{action}` (known: list, read, search)"
        ));
    }
    let allowed: &[&str] = match action.as_str() {
        "list" => &[
            "action",
            "limit",
            "kind",
            "scope",
            "workspace_id",
            "session_id",
            "cursor",
        ],
        "read" => &["action", "seq", "scope", "workspace_id", "session_id"],
        _ => &[
            "action",
            "query",
            "limit",
            "kind",
            "scope",
            "workspace_id",
            "session_id",
            "cursor",
        ],
    };
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("history received unknown field `{key}`"));
    }
    let scope = match object.get("scope") {
        None => None,
        Some(value) => Some(serde_json::from_value(value.clone()).map_err(|_| {
            "history `scope` must be `global`, `workspace`, or `session`".to_owned()
        })?),
    };
    let id = |key: &str| -> Result<Option<String>, String> {
        match object.get(key) {
            None => Ok(None),
            Some(v) => v
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .map(Some)
                .ok_or_else(|| format!("history `{key}` must be a non-empty string")),
        }
    };
    let limit = match object.get("limit") {
        None => HISTORY_DEFAULT_LIMIT,
        Some(v) => {
            usize::try_from(integer_arg(v).ok_or("history `limit` must be a non-negative integer")?)
                .map_err(|_| "history `limit` must be a non-negative integer")?
        }
    };
    if !(1..=HISTORY_MAX_LIMIT).contains(&limit) {
        return Err(format!(
            "history `limit` must be between 1 and {HISTORY_MAX_LIMIT}"
        ));
    }
    let seq = object
        .get("seq")
        .map(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                .ok_or("history `seq` must be an integer")
        })
        .transpose()?;
    let query = object
        .get("query")
        .map(|v| {
            v.as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or("history `query` must be a non-empty string")
        })
        .transpose()?;
    // Exactly one of the schema's lowercase values, matched verbatim — the
    // schema `enum` and this check accept the same set, so anything else
    // (another case, padding, an unknown word) is a tool error naming the
    // accepted ones, never a silently empty page.
    let kind = object
        .get("kind")
        .map(|v| {
            let raw = v
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("history `kind` must be a non-empty string")?;
            HistoryKind::parse(raw).ok_or_else(|| {
                format!(
                    "unknown history kind `{raw}` (accepted kinds: {})",
                    known_kinds().join(", ")
                )
            })
        })
        .transpose()?;
    if action == "read" && seq.is_none() {
        return Err("history read requires `seq` (an integer)".into());
    }
    if action == "search" && query.is_none() {
        return Err("history search requires `query` (a non-empty string)".into());
    }
    let workspace_id = id("workspace_id")?;
    let session_id = id("session_id")?;
    let cursor = id("cursor")?;
    if let Some(id) = &session_id {
        crate::session::validate_session_name(id).map_err(|_| "invalid history session_id")?;
    }
    match scope {
        Some(Scope::Global) if workspace_id.is_some() || session_id.is_some() => {
            return Err("global history does not accept workspace_id or session_id".into());
        }
        Some(Scope::Workspace) if session_id.is_some() => {
            return Err("workspace history does not accept session_id".into());
        }
        _ => {}
    }
    if action == "read" && scope.is_some_and(|scope| scope != Scope::Session) {
        return Err("history read requires scope session or no scope".into());
    }
    Ok(Args {
        action,
        limit,
        seq,
        query,
        kind,
        scope,
        workspace_id,
        session_id,
        cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AssistantMessage, SessionEntry, ToolCall};

    fn notice(text: &str) -> SessionEntry {
        SessionEntry::Notice { text: text.into() }
    }

    fn user(content: &str) -> SessionEntry {
        SessionEntry::Message {
            message: Message::User {
                content: content.into(),
                images: vec![],
            },
        }
    }

    fn assistant(content: &str) -> SessionEntry {
        SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: Some(content.into()),
                tool_calls: vec![],
                reasoning: None,
            }),
        }
    }

    fn assistant_with_tool_calls(content: Option<&str>, calls: &[(&str, &str)]) -> SessionEntry {
        SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: content.map(str::to_owned),
                tool_calls: calls
                    .iter()
                    .enumerate()
                    .map(|(index, (name, arguments))| ToolCall {
                        id: format!("call_{index}"),
                        name: (*name).into(),
                        arguments: (*arguments).into(),
                    })
                    .collect(),
                reasoning: None,
            }),
        }
    }

    #[test]
    fn schema_preserves_actions_and_adds_explicit_selectors() {
        let parameters = History.spec().parameters;
        assert_eq!(parameters["type"], json!("object"));
        assert_eq!(parameters["additionalProperties"], json!(false));
        assert_eq!(parameters["required"], json!(["action"]));
        for keyword in ["oneOf", "anyOf", "allOf", "enum", "const", "not"] {
            assert!(
                parameters.get(keyword).is_none(),
                "history top-level schema must not use `{keyword}`"
            );
        }
        let properties = parameters["properties"].as_object().unwrap();
        assert_eq!(properties["action"]["type"], json!("string"));
        assert_eq!(
            properties["action"]["enum"],
            json!(["list", "read", "search"])
        );
        assert!(properties.get("workspace").is_none());
        assert!(properties.get("session_id").is_some());
        assert!(properties.get("scope").is_some());
        assert_eq!(
            properties["scope"]["enum"],
            json!(["global", "workspace", "session"])
        );
        assert_eq!(properties["seq"]["type"], json!("integer"));
        assert_eq!(properties["query"]["minLength"], json!(1));
        assert_eq!(properties["limit"]["minimum"], json!(1));
        assert_eq!(properties["limit"]["maximum"], json!(100));
        assert_eq!(properties["cursor"]["minLength"], json!(1));
    }

    #[test]
    fn description_states_the_action_contract() {
        let description = History.spec().description;
        for phrase in [
            "`read` requires `seq` and only `session` scope",
            "`search` requires `query`",
            "`limit` and `cursor` apply only to `list`/`search`",
        ] {
            assert!(description.contains(phrase), "{description}");
        }
    }

    #[test]
    fn description_states_the_search_matching_contract() {
        let description = History.spec().description;
        for phrase in [
            "literally and case-sensitively",
            "User content",
            "Assistant text and tool calls",
            "unparsed argument JSON",
            "Notice text",
            "does not search tool results, reasoning",
        ] {
            assert!(description.contains(phrase), "{description}");
        }
    }

    #[test]
    fn action_specific_validation_rejects_invalid_fields() {
        assert!(parse_arguments(&json!({"action": "list", "seq": 1})).is_err());
        assert!(parse_arguments(&json!({"action": "read", "seq": 1, "limit": 2})).is_err());
        assert!(parse_arguments(&json!({"action": "search", "query": "x", "seq": 1})).is_err());
        assert!(parse_arguments(&json!({"action": "search", "query": ""})).is_err());
        assert!(parse_arguments(&json!({"action": "search"})).is_err());
        assert!(parse_arguments(&json!({"action": "search", "query": "x", "limit": 0})).is_err());
        assert!(parse_arguments(&json!({"action": "read"})).is_err());
    }

    #[tokio::test]
    async fn list_is_newest_first_provenanced_and_cursor_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let entries: Vec<_> = (0..25).map(|index| notice(&index.to_string())).collect();
        SessionStore::Jsonl
            .append(temp.path(), "current", &entries)
            .await
            .unwrap();
        let result: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action": "list", "limit": 3}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            result["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["seq"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![24, 23, 22]
        );
        assert_eq!(
            result["entries"][0]["workspace_id"],
            json!(derive_workspace_id(temp.path()))
        );
        assert_eq!(result["entries"][0]["session_id"], json!("current"));
        assert!(result["next_cursor"].is_string());
        assert!(result.get("has_more").is_none());
        // A page that covers the whole session ends with a null cursor.
        let all: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action": "list", "limit": 100}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(all["entries"].as_array().unwrap().len(), 25);
        assert!(all["next_cursor"].is_null());
    }

    #[tokio::test]
    async fn search_timeout_is_an_error_never_an_empty_page() {
        let error = search_with_timeout(
            std::time::Duration::from_millis(10),
            std::future::pending::<Result<String, String>>(),
        )
        .await
        .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(error.contains("not an empty result"), "{error}");
        assert!(!error.contains("\"entries\""), "{error}");
        // A search that finishes inside the budget passes straight through.
        let done = search_with_timeout(std::time::Duration::from_secs(1), async {
            Ok("{\"entries\":[]}".to_owned())
        })
        .await
        .unwrap();
        assert_eq!(done, "{\"entries\":[]}");
    }

    #[tokio::test]
    async fn search_is_literal_whitelisted_bounded_ordered_and_limited() {
        let temp = tempfile::tempdir().unwrap();
        let mut entries = vec![user("old needle")];
        entries.extend((1..100).map(|index| {
            if index == 99 {
                notice("older needle")
            } else if index == 98 {
                notice("another needle")
            } else {
                notice(&format!("filler {index}"))
            }
        }));
        entries.push(user("new NEEDLE literal"));
        entries.push(assistant("needle assistant"));
        let excluded_start = entries.len() as i64;
        entries.push(SessionEntry::Message {
            message: Message::Tool {
                call_id: "tool".into(),
                name: "tool".into(),
                content: "needle excluded".into(),
                images: vec![],
                is_error: false,
                synthetic: false,
            },
        });
        entries.push(SessionEntry::Compaction {
            summary: "needle excluded".into(),
            retained: vec![],
            current_prompt_at: None,
            no_current_prompt: false,
        });
        entries.push(SessionEntry::BackgroundCompletion {
            subagent_session_id: None,
            archived_only: false,
            id: 1,
            output: "needle excluded".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        });
        entries.push(SessionEntry::Error {
            text: "needle excluded".into(),
        });
        entries.push(SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![],
                reasoning: Some("needle excluded".into()),
            }),
        });
        // Assistant tool calls are searchable: the arguments string is matched
        // literally, without parsing it.
        entries.push(assistant_with_tool_calls(
            None,
            &[(
                "write_file",
                r#"{"path":"/tmp/a.txt","content":"needle in tool arguments"}"#,
            )],
        ));
        // A turn with both text and tool calls matches on either segment: a
        // first-non-empty-wins projection would hide the arguments here.
        entries.push(assistant_with_tool_calls(
            Some("needle in assistant content"),
            &[(
                "edit_file",
                r#"{"path":"/tmp/b.txt","content":"argonlymarker"}"#,
            )],
        ));
        SessionStore::Jsonl
            .append(temp.path(), "current", &entries)
            .await
            .unwrap();

        let result: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action": "search", "query": "needle", "limit": 2}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let found = result["entries"].as_array().unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0]["seq"], json!(108)); // assistant text + tool calls
        assert_eq!(found[1]["seq"], json!(107)); // tool-call arguments only
        assert_eq!(found[0]["kind"], json!("assistant"));
        assert_eq!(found[1]["kind"], json!("assistant"));
        // A hit is lightweight: provenance, kind and a snippet — never the
        // entry body (that is one `read` away).
        let mut keys: Vec<&str> = found[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["kind", "seq", "session_id", "snippet", "workspace_id"]
        );
        assert!(
            found[0]["snippet"].as_str().unwrap().contains("needle"),
            "a search hit's snippet keeps the match: {}",
            found[0]["snippet"]
        );
        // More matches exist, so the page carries a continuation cursor.
        assert!(result["next_cursor"].is_string());

        let all_matches: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action": "search", "query": "needle", "limit": 100}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let all_matches = all_matches["entries"].as_array().unwrap();
        // Old contract, now flipped: a background completion's `output` IS
        // searchable (it is the only copy of a subagent's final receipt), so
        // only the tool result, compaction summary, harness error and
        // reasoning stay out.
        let background = excluded_start + 2;
        let excluded_seqs = [
            excluded_start,
            excluded_start + 1,
            excluded_start + 3,
            excluded_start + 4,
        ];
        assert!(
            all_matches
                .iter()
                .all(|entry| { !excluded_seqs.contains(&entry["seq"].as_i64().unwrap()) })
        );
        assert_eq!(
            all_matches
                .iter()
                .map(|entry| (
                    entry["seq"].as_i64().unwrap(),
                    entry["kind"].as_str().unwrap().to_owned(),
                ))
                .collect::<Vec<_>>(),
            vec![
                // The whole session is searched: the seq-0 "old needle"
                // survives now that no newest-100 scan window applies.
                (108, "assistant".to_owned()),
                (107, "assistant".to_owned()),
                (background, "background_completion".to_owned()),
                (101, "assistant".to_owned()),
                (99, "notice".to_owned()),
                (98, "notice".to_owned()),
                (0, "user".to_owned()),
            ]
        );

        // The tool-call argument fragment matches on its own, even though the
        // turn's text does not contain it.
        let arguments_only: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action": "search", "query": "argonlymarker"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            arguments_only["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["seq"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![108]
        );

        // Cross-backend contract: a needle with real quotes matches the raw
        // (deserialized) arguments string, never an escaped JSON rendering.
        let quoted_arguments: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action": "search", "query": r#""path":"/tmp/a.txt""#}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            quoted_arguments["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["seq"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![107]
        );

        let empty: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action": "search", "query": "NEEDLE"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(empty["entries"].as_array().unwrap().len(), 1);
        assert_eq!(empty["entries"][0]["seq"], json!(100));
    }

    #[tokio::test]
    async fn read_returns_the_body_and_not_found_and_empty_list() {
        let temp = tempfile::tempdir().unwrap();
        // An 8 KiB body still fits inline (with room for the JSON wrapper);
        // anything longer is served as head+tail plus a `read_output` ref.
        let body = "x".repeat(HISTORY_READ_BYTES - 1024);
        let readable = notice(&body);
        SessionStore::Jsonl
            .append(temp.path(), "current", std::slice::from_ref(&readable))
            .await
            .unwrap();
        let read: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action": "read", "seq": 0}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read["text"], json!(body));
        assert_eq!(read["kind"], json!("notice"));
        assert_eq!(read["bytes"], json!(body.len()));
        assert!(read.get("truncated").is_none());
        assert_eq!(
            read["workspace_id"],
            json!(derive_workspace_id(temp.path()))
        );
        assert_eq!(read["session_id"], json!("current"));
        assert!(
            execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action": "read", "seq": 9})
            )
            .await
            .unwrap_err()
            .starts_with("history entry not found")
        );
        let empty: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "empty",
                &json!({"action": "list"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(empty, json!({"entries": [], "next_cursor": null}));
    }

    #[tokio::test]
    async fn selector_fields_are_rejected_before_store_access_for_each_session() {
        let temp = tempfile::tempdir().unwrap();
        for session in ["one", "two"] {
            let error = execute(
                &SessionStore::Jsonl,
                temp.path(),
                session,
                &json!({
                    "action": "list", "workspace": "other", "session": "other",
                }),
            )
            .await
            .unwrap_err();
            assert!(error.contains("unknown field"));
        }
    }
    #[tokio::test]
    async fn session_scope_with_omitted_ids_defaults_to_current_binding() {
        let temp = tempfile::tempdir().unwrap();
        let mut entries = vec![notice("9276 old marker")];
        entries.extend((0..120).map(|i| notice(&format!("filler {i}"))));
        SessionStore::Jsonl
            .append(temp.path(), "current", &entries)
            .await
            .unwrap();
        let ws = derive_workspace_id(temp.path());
        // The originally failing call shape: `scope: session` without IDs.
        let result: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action":"search","query":"9276","scope":"session","limit":20}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let found = result["entries"].as_array().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0]["seq"],
            json!(0),
            "marker is older than 100 entries"
        );
        assert!(
            found[0]["snippet"]
                .as_str()
                .unwrap()
                .contains("9276 old marker")
        );
        assert_eq!(found[0]["workspace_id"], json!(ws));
        assert_eq!(found[0]["session_id"], json!("current"));
        assert!(result["next_cursor"].is_null());
        // Omitted workspace, explicit current workspace, and fully explicit
        // selectors select the same session.
        for arguments in [
            json!({"action":"search","query":"9276","scope":"session"}),
            json!({"action":"search","query":"9276","scope":"session","workspace_id":ws}),
            json!({"action":"search","query":"9276","scope":"session","workspace_id":ws,"session_id":"current"}),
            json!({"action":"search","query":"9276","limit":20}),
            json!({"action":"search","query":"9276","session_id":"current"}),
        ] {
            let value: Value = serde_json::from_str(
                &execute(&SessionStore::Jsonl, temp.path(), "current", &arguments)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                value["entries"][0]["seq"],
                json!(0),
                "equivalent selectors {arguments} must select the current session"
            );
        }
    }

    #[tokio::test]
    async fn no_scope_and_explicit_session_selectors_are_equivalent() {
        let temp = tempfile::tempdir().unwrap();
        let entries = vec![
            notice("9276 first"),
            notice("filler"),
            notice("9276 second"),
        ];
        SessionStore::Jsonl
            .append(temp.path(), "current", &entries)
            .await
            .unwrap();
        let ws = derive_workspace_id(temp.path());
        let list_no_scope = execute(
            &SessionStore::Jsonl,
            temp.path(),
            "current",
            &json!({"action":"list","limit":2}),
        )
        .await
        .unwrap();
        let list_scoped = execute(
            &SessionStore::Jsonl,
            temp.path(),
            "current",
            &json!({"action":"list","scope":"session","limit":2}),
        )
        .await
        .unwrap();
        let list_explicit = execute(
            &SessionStore::Jsonl,
            temp.path(),
            "current",
            &json!({"action":"list","scope":"session","workspace_id":ws,"session_id":"current","limit":2}),
        )
        .await
        .unwrap();
        assert_eq!(list_no_scope, list_scoped);
        assert_eq!(list_no_scope, list_explicit);
        let search_no_scope = execute(
            &SessionStore::Jsonl,
            temp.path(),
            "current",
            &json!({"action":"search","query":"9276"}),
        )
        .await
        .unwrap();
        let search_scoped = execute(
            &SessionStore::Jsonl,
            temp.path(),
            "current",
            &json!({"action":"search","query":"9276","scope":"session","workspace_id":ws,"session_id":"current"}),
        )
        .await
        .unwrap();
        assert_eq!(search_no_scope, search_scoped);
        let read_no_scope = execute(
            &SessionStore::Jsonl,
            temp.path(),
            "current",
            &json!({"action":"read","seq":0}),
        )
        .await
        .unwrap();
        let read_scoped = execute(
            &SessionStore::Jsonl,
            temp.path(),
            "current",
            &json!({"action":"read","scope":"session","workspace_id":ws,"session_id":"current","seq":0}),
        )
        .await
        .unwrap();
        assert_eq!(read_no_scope, read_scoped);
        let read: Value = serde_json::from_str(&read_no_scope).unwrap();
        assert_eq!(read["text"], json!("9276 first"));
    }

    #[tokio::test]
    async fn paged_search_recovers_every_match_then_terminates() {
        let temp = tempfile::tempdir().unwrap();
        let entries = (0..11)
            .map(|i| {
                if i % 2 == 0 {
                    notice(&format!("needle {i}"))
                } else {
                    notice(&format!("filler {i}"))
                }
            })
            .collect::<Vec<_>>();
        SessionStore::Jsonl
            .append(temp.path(), "pages", &entries)
            .await
            .unwrap();
        let mut arguments = json!({"action":"search","query":"needle","limit":2});
        let mut found = Vec::new();
        let mut pages = 0;
        loop {
            let value: Value = serde_json::from_str(
                &execute(&SessionStore::Jsonl, temp.path(), "pages", &arguments)
                    .await
                    .unwrap(),
            )
            .unwrap();
            pages += 1;
            assert!(pages <= 6, "paging must terminate");
            for item in value["entries"].as_array().unwrap() {
                found.push(item["seq"].as_i64().unwrap());
            }
            if value["next_cursor"].is_null() {
                break;
            }
            arguments["cursor"] = value["next_cursor"].clone();
        }
        assert!(pages > 1, "more than one result page was required");
        assert_eq!(found, vec![10, 8, 6, 4, 2, 0]);
    }

    #[tokio::test]
    async fn current_session_search_excludes_other_session_markers() {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::Jsonl;
        store
            .append(temp.path(), "current", &[notice("9276 current")])
            .await
            .unwrap();
        store
            .append(temp.path(), "other", &[notice("9276 other")])
            .await
            .unwrap();
        let value: Value = serde_json::from_str(
            &execute(
                &store,
                temp.path(),
                "current",
                &json!({"action":"search","query":"9276","scope":"session"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let found = value["entries"].as_array().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["snippet"], json!("9276 current"));
        assert_eq!(found[0]["session_id"], json!("current"));
        let foreign: Value = serde_json::from_str(
            &execute(
                &store,
                temp.path(),
                "current",
                &json!({"action":"search","query":"9276","scope":"session","session_id":"other"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(foreign["entries"].as_array().unwrap().len(), 1);
        assert_eq!(foreign["entries"][0]["snippet"], json!("9276 other"));
    }

    #[tokio::test]
    async fn cursor_interops_between_omitted_and_explicit_selectors() {
        let temp = tempfile::tempdir().unwrap();
        let entries = (0..5)
            .map(|i| notice(&format!("entry {i}")))
            .collect::<Vec<_>>();
        SessionStore::Jsonl
            .append(temp.path(), "cur", &entries)
            .await
            .unwrap();
        let ws = derive_workspace_id(temp.path());
        let page1: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "cur",
                &json!({"action":"list","limit":2}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let cursor = page1["next_cursor"].as_str().unwrap().to_owned();
        // A no-scope cursor keeps working under the equivalent explicit selectors.
        let page1_explicit: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "cur",
                &json!({"action":"list","scope":"session","workspace_id":ws,"session_id":"cur","limit":2}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(page1, page1_explicit);
        // ...and the cursor from the explicit page continues the no-scope page.
        let explicit_cursor = page1_explicit["next_cursor"].as_str().unwrap().to_owned();
        let next_no_scope: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "cur",
                &json!({"action":"list","limit":2,"cursor":cursor}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let next_explicit: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "cur",
                &json!({"action":"list","scope":"session","limit":2,"cursor":explicit_cursor}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(next_no_scope, next_explicit);
        assert_eq!(
            next_no_scope["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["seq"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![2, 1]
        );
        // A changed selector or query invalidates the cursor.
        assert!(
            execute(
                &SessionStore::Jsonl,
                temp.path(),
                "cur",
                &json!({"action":"list","cursor":cursor,"session_id":"other"}),
            )
            .await
            .unwrap_err()
            .contains("cursor")
        );
        assert!(
            execute(
                &SessionStore::Jsonl,
                temp.path(),
                "cur",
                &json!({"action":"list","cursor":cursor,"scope":"workspace"}),
            )
            .await
            .unwrap_err()
            .contains("cursor")
        );
        let search_page: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "cur",
                &json!({"action":"search","query":"entry","limit":2}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let search_cursor = search_page["next_cursor"].as_str().unwrap().to_owned();
        assert!(
            execute(
                &SessionStore::Jsonl,
                temp.path(),
                "cur",
                &json!({"action":"search","query":"other","cursor":search_cursor}),
            )
            .await
            .unwrap_err()
            .contains("cursor")
        );
    }

    #[tokio::test]
    async fn foreign_workspace_without_session_id_is_rejected_before_store_read() {
        let temp = tempfile::tempdir().unwrap();
        SessionStore::Jsonl
            .append(temp.path(), "current", &[notice("9276 current")])
            .await
            .unwrap();
        for arguments in [
            json!({"action":"search","query":"9276","scope":"session","workspace_id":"/foreign"}),
            json!({"action":"list","scope":"session","workspace_id":"/foreign"}),
            json!({"action":"read","seq":0,"scope":"session","workspace_id":"/foreign"}),
            json!({"action":"search","query":"9276","workspace_id":"/foreign"}),
        ] {
            let error = execute(&SessionStore::Jsonl, temp.path(), "current", &arguments)
                .await
                .unwrap_err();
            assert!(
                error.contains("requires `session_id`") && !error.contains("cannot load"),
                "foreign workspace without session_id must be rejected before any store read: {arguments} -> {error}"
            );
        }
        // The current workspace may be supplied explicitly with the session
        // still omitted.
        let ws = derive_workspace_id(temp.path());
        let value: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action":"search","query":"9276","scope":"session","workspace_id":ws}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(value["entries"][0]["session_id"], json!("current"));
    }

    #[tokio::test]
    async fn invalid_ids_and_missing_sessions_never_fall_back() {
        let temp = tempfile::tempdir().unwrap();
        SessionStore::Jsonl
            .append(temp.path(), "current", &[notice("9276 current")])
            .await
            .unwrap();
        for arguments in [
            json!({"action":"list","scope":"session","session_id":"bad/name"}),
            json!({"action":"search","query":"9276","session_id":"bad/name"}),
            json!({"action":"read","seq":0,"session_id":"bad/name"}),
        ] {
            let error = execute(&SessionStore::Jsonl, temp.path(), "current", &arguments)
                .await
                .unwrap_err();
            assert!(
                error.contains("session_id"),
                "invalid ids must reject: {arguments} -> {error}"
            );
        }
        // A missing but valid session is an empty selection, never the
        // current session.
        for arguments in [
            json!({"action":"list","scope":"session","session_id":"ghost"}),
            json!({"action":"search","query":"9276","scope":"session","session_id":"ghost"}),
        ] {
            let value: Value = serde_json::from_str(
                &execute(&SessionStore::Jsonl, temp.path(), "current", &arguments)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(value, json!({"entries": [], "next_cursor": null}));
        }
        assert!(
            execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action":"read","seq":0,"scope":"session","session_id":"ghost"}),
            )
            .await
            .unwrap_err()
            .starts_with("history entry not found")
        );
    }
    #[tokio::test]
    async fn scoped_workspace_paginates_and_keeps_provenance() {
        let temp = tempfile::tempdir().unwrap();
        SessionStore::Jsonl
            .append(temp.path(), "one", &[notice("needle")])
            .await
            .unwrap();
        SessionStore::Jsonl
            .append(temp.path(), "two", &[notice("needle")])
            .await
            .unwrap();
        let ws = derive_workspace_id(temp.path());
        let first: Value = serde_json::from_str(&execute(&SessionStore::Jsonl,temp.path(),"one",&json!({"action":"search","scope":"workspace","workspace_id":ws,"query":"needle","limit":1})).await.unwrap()).unwrap();
        assert_eq!(first["entries"].as_array().unwrap().len(), 1);
        assert!(first["entries"][0].get("workspace_id").is_some());
        let second: Value = serde_json::from_str(&execute(&SessionStore::Jsonl,temp.path(),"one",&json!({"action":"search","scope":"workspace","workspace_id":ws,"query":"needle","limit":1,"cursor":first["next_cursor"]})).await.unwrap()).unwrap();
        assert_ne!(
            first["entries"][0]["session_id"],
            second["entries"][0]["session_id"]
        );
    }
    #[test]
    fn numeric_strings_are_accepted_for_limit_and_seq() {
        let args = parse_arguments(&json!({"action":"search","query":"x","limit":"40"})).unwrap();
        assert_eq!(args.limit, 40);
        let args = parse_arguments(&json!({"action":"read","seq":"7"})).unwrap();
        assert_eq!(args.seq, Some(7));
        assert!(parse_arguments(&json!({"action":"search","query":"x","limit":"nope"})).is_err());
        assert!(parse_arguments(&json!({"action":"read","seq":"1.5"})).is_err());
    }
    #[test]
    fn ids_without_scope_are_accepted_and_scope_restrictions_stay() {
        // IDs without a scope normalize to `session` instead of rejecting.
        let args = parse_arguments(&json!({"action":"list","session_id":"x"})).unwrap();
        assert!(args.scope.is_none());
        assert_eq!(args.session_id.as_deref(), Some("x"));
        assert!(parse_arguments(&json!({"action":"list","scope":"bad"})).is_err());
        assert!(parse_arguments(&json!({"action":"read","scope":"workspace","seq":1})).is_err());
        assert!(
            parse_arguments(&json!({"action":"list","scope":"workspace","session_id":"x"}))
                .is_err()
        );
        assert!(
            parse_arguments(&json!({"action":"list","scope":"global","workspace_id":"w"})).is_err()
        );
        assert!(
            parse_arguments(&json!({"action":"list","scope":"session","session_id":"bad/name"}))
                .is_err()
        );
    }
    #[tokio::test]
    async fn scoped_pages_cross_sessions_without_missing_entries_or_sidecars() {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::Jsonl;
        for session in ["a", "b", "c"] {
            store
                .append(
                    temp.path(),
                    session,
                    &[
                        notice("needle old"),
                        notice("not a match"),
                        notice("needle new"),
                    ],
                )
                .await
                .unwrap();
        }
        std::fs::write(
            temp.path().join(".e-agent/sessions/a.meta.jsonl"),
            "not a transcript",
        )
        .unwrap();
        let mut args = json!({"action":"search","scope":"global","query":"needle","limit":1});
        let mut found = Vec::new();
        for _ in 0..10 {
            let value: Value = serde_json::from_str(
                &execute(&store, temp.path(), "current", &args)
                    .await
                    .unwrap(),
            )
            .unwrap();
            for item in value["entries"].as_array().unwrap() {
                found.push((
                    item["session_id"].as_str().unwrap().to_owned(),
                    item["seq"].as_i64().unwrap(),
                ));
            }
            if value["next_cursor"].is_null() {
                break;
            }
            args["cursor"] = value["next_cursor"].clone();
        }
        assert_eq!(
            found,
            vec![
                ("a".into(), 2),
                ("a".into(), 0),
                ("b".into(), 2),
                ("b".into(), 0),
                ("c".into(), 2),
                ("c".into(), 0)
            ]
        );
    }

    #[tokio::test]
    async fn explicit_search_finds_old_entries_and_binds_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::Jsonl;
        let text = format!("needle {}", "x".repeat(5000));
        let mut entries = vec![notice(&text)];
        entries.extend((0..105).map(|_| notice("filler")));
        store.append(temp.path(), "a", &entries).await.unwrap();
        let args = json!({"action":"search","scope":"session","session_id":"a","query":"needle"});
        let value: Value =
            serde_json::from_str(&execute(&store, temp.path(), "other", &args).await.unwrap())
                .unwrap();
        assert_eq!(value["entries"][0]["seq"], 0);
        assert!(
            value["entries"][0]["snippet"]
                .as_str()
                .unwrap()
                .contains("needle")
        );
        let mut list = json!({"action":"list","scope":"session","session_id":"a","limit":1});
        let first: Value =
            serde_json::from_str(&execute(&store, temp.path(), "other", &list).await.unwrap())
                .unwrap();
        list["cursor"] = first["next_cursor"].clone();
        list["session_id"] = json!("other");
        assert!(
            execute(&store, temp.path(), "other", &list)
                .await
                .unwrap_err()
                .contains("cursor")
        );
        assert!(
            execute(
                &store,
                temp.path(),
                "other",
                &json!({"action":"list","scope":"workspace","workspace_id":"/foreign"})
            )
            .await
            .is_err()
        );
    }
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_scopes_page_workspace_identity_and_logical_winners() {
        use crate::config::SessionBackend;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("history.db");
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let backend = SessionBackend::Sqlite {
            path: Some(db.to_str().unwrap().to_owned()),
        };
        let current = SessionStore::connect(&backend, &a, "same").await.unwrap();
        current
            .append(&a, "same", &[notice("needle a0"), notice("needle a1")])
            .await
            .unwrap();
        let foreign = SessionStore::connect(&backend, &b, "same").await.unwrap();
        foreign
            .append(&b, "same", &[notice("needle b0")])
            .await
            .unwrap();
        let third = SessionStore::connect(&backend, &b, "z").await.unwrap();
        third.append(&b, "z", &[notice("needle z0")]).await.unwrap();
        let raw_db = turso::Builder::new_local(db.to_str().unwrap())
            .build()
            .await
            .unwrap();
        let raw = raw_db.connect().unwrap();
        let ws_a = derive_workspace_id(&a);
        let ws_b = derive_workspace_id(&b);
        // This newer version must suppress the old matching payload.
        raw.execute("INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload) VALUES (?1,'same',1,9000000000000000,'notice',?2)",
            (ws_a.as_str(),serde_json::to_string(&notice("replacement")).unwrap())).await.unwrap();
        let mut args = json!({"action":"search","scope":"global","query":"needle","limit":1});
        let mut found = Vec::new();
        for _ in 0..6 {
            let value: Value =
                serde_json::from_str(&execute(&current, &a, "same", &args).await.unwrap()).unwrap();
            for item in value["entries"].as_array().unwrap() {
                found.push((
                    item["workspace_id"].as_str().unwrap().to_owned(),
                    item["session_id"].as_str().unwrap().to_owned(),
                    item["seq"].as_i64().unwrap(),
                ));
            }
            if value["next_cursor"].is_null() {
                break;
            }
            args["cursor"] = value["next_cursor"].clone();
        }
        assert_eq!(
            found,
            vec![
                (ws_a.clone(), "same".into(), 0),
                (ws_b.clone(), "same".into(), 0),
                (ws_b.clone(), "z".into(), 0)
            ]
        );
        let second_page: Value = serde_json::from_str(&execute(&current, &a, "same", &json!({"action":"search","scope":"global","query":"needle","limit":1,"cursor":serde_json::to_string(&Cursor { action: "search".into(), scope: Scope::Global, workspace_id: None, session_id: None, query_hash: query_digest(Some("needle")), kind: None, after_workspace: ws_a.clone(), after_session: "same".into(), after_seq: 0, after_event_time: None }) .unwrap()})).await.unwrap()).unwrap();
        assert!(!second_page["entries"].as_array().unwrap().is_empty());
        let selected: Value = serde_json::from_str(&execute(&current,&a,"same",&json!({"action":"read","scope":"session","workspace_id":ws_b,"session_id":"same","seq":0})).await.unwrap()).unwrap();
        assert_eq!(selected["text"], "needle b0");
        let default: Value = serde_json::from_str(
            &execute(&current, &a, "same", &json!({"action":"read","seq":0}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(default["text"], "needle a0");
    }

    /// Temp SQLite only: the original scoped-session call defaults to the
    /// bound session/workspace, scans the full logical history (no legacy
    /// window), and pages with session-bound cursors.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_session_scope_defaults_scan_and_page_full_history() {
        use crate::config::SessionBackend;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("defaults.db");
        let root = temp.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let backend = SessionBackend::Sqlite {
            path: Some(db.to_str().unwrap().to_owned()),
        };
        let store = SessionStore::connect(&backend, &root, "same")
            .await
            .unwrap();
        let mut entries = vec![notice("9276 old marker")];
        entries.extend((0..120).map(|i| notice(&format!("filler {i}"))));
        store.append(&root, "same", &entries).await.unwrap();
        let ws = derive_workspace_id(&root);
        let original: Value = serde_json::from_str(
            &execute(
                &store,
                &root,
                "same",
                &json!({"action":"search","query":"9276","scope":"session","limit":20}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let found = original["entries"].as_array().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0]["seq"],
            json!(0),
            "marker is older than 100 entries"
        );
        assert_eq!(found[0]["workspace_id"], json!(ws));
        assert_eq!(found[0]["session_id"], json!("same"));
        assert!(original["next_cursor"].is_null());
        // No-scope and fully explicit equivalent selectors match.
        let no_scope = execute(
            &store,
            &root,
            "same",
            &json!({"action":"search","query":"9276"}),
        )
        .await
        .unwrap();
        let explicit = execute(
            &store,
            &root,
            "same",
            &json!({"action":"search","query":"9276","scope":"session","workspace_id":ws,"session_id":"same"}),
        )
        .await
        .unwrap();
        assert_eq!(no_scope, explicit);

        // Session-scoped cursor paging returns every match exactly once.
        let store = SessionStore::connect(&backend, &root, "paged")
            .await
            .unwrap();
        let entries = (0..11)
            .map(|i| {
                if i % 2 == 0 {
                    notice(&format!("9276 {i}"))
                } else {
                    notice(&format!("filler {i}"))
                }
            })
            .collect::<Vec<_>>();
        store.append(&root, "paged", &entries).await.unwrap();
        let mut arguments = json!({"action":"search","query":"9276","limit":2});
        let mut seen = Vec::new();
        let mut pages = 0;
        loop {
            let value: Value =
                serde_json::from_str(&execute(&store, &root, "paged", &arguments).await.unwrap())
                    .unwrap();
            pages += 1;
            assert!(pages <= 6, "paging must terminate");
            for item in value["entries"].as_array().unwrap() {
                seen.push(item["seq"].as_i64().unwrap());
            }
            if value["next_cursor"].is_null() {
                break;
            }
            arguments["cursor"] = value["next_cursor"].clone();
        }
        assert!(pages > 1, "more than one result page was required");
        assert_eq!(seen, vec![10, 8, 6, 4, 2, 0]);
    }

    /// The contract this shape exists for: a full 100-hit page must arrive
    /// WHOLE. The old page returned 20 full entries (~36 KiB), so the provider
    /// copy truncated it and the model saw only its newest few rows. Every hit
    /// now carries provenance + a bounded snippet, the page is byte-budgeted,
    /// and the cursor continues — nothing is dropped, repeated, or truncated.
    #[tokio::test]
    async fn a_full_page_of_hits_stays_under_12kib_with_snippets() {
        let temp = tempfile::tempdir().unwrap();
        let entries = (0..120)
            .map(|index| notice(&format!("needle {index} {}", "x".repeat(120))))
            .collect::<Vec<_>>();
        SessionStore::Jsonl
            .append(temp.path(), "wide", &entries)
            .await
            .unwrap();

        let mut arguments = json!({"action":"search","query":"needle","limit":100});
        let mut seen = Vec::new();
        let mut pages = 0;
        loop {
            let body = execute(&SessionStore::Jsonl, temp.path(), "wide", &arguments)
                .await
                .unwrap();
            pages += 1;
            assert!(pages <= 8, "paging must terminate");
            assert!(
                body.len() < 12 * 1024,
                "page {pages} is {} bytes: a hit page must stay far under the \
                 12 KiB provider copy bound",
                body.len()
            );
            let value: Value = serde_json::from_str(&body).unwrap();
            let hits = value["entries"].as_array().unwrap();
            assert!(!hits.is_empty(), "a page is never empty before the end");
            for hit in hits {
                let snippet = hit["snippet"].as_str().unwrap();
                assert!(!snippet.is_empty(), "every hit carries a snippet");
                assert!(
                    snippet.chars().count() <= HISTORY_SNIPPET_CHARS,
                    "snippet stays within its char bound: {snippet}"
                );
                assert!(
                    snippet.contains("needle"),
                    "the snippet keeps the match context: {snippet}"
                );
                seen.push(hit["seq"].as_i64().unwrap());
            }
            if value["next_cursor"].is_null() {
                break;
            }
            arguments["cursor"] = value["next_cursor"].clone();
        }
        assert!(
            pages > 1,
            "the byte budget must split the request into pages"
        );
        let expected = (0..120).rev().collect::<Vec<_>>();
        assert_eq!(
            seen, expected,
            "paging over the byte-budgeted pages returns every hit exactly once, newest first"
        );
    }

    /// Root cause C: a subagent's final receipt is persisted as a
    /// `BackgroundCompletion`, and its `output` was NOT searchable — so the
    /// child's conclusion could not be found from the parent session at all.
    #[tokio::test]
    async fn background_completion_output_is_searchable_and_read_returns_it() {
        let temp = tempfile::tempdir().unwrap();
        let receipt = "child receipt: the fix is in src/tools/history.rs";
        let entries = vec![
            notice("filler"),
            SessionEntry::BackgroundCompletion {
                subagent_session_id: None,
                archived_only: false,
                id: 7,
                output: receipt.into(),
                label: Some("review the diff".into()),
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: None,
                cancellation_source: None,
            },
        ];
        SessionStore::Jsonl
            .append(temp.path(), "parent", &entries)
            .await
            .unwrap();

        for query in ["child receipt", "review the diff"] {
            let value: Value = serde_json::from_str(
                &execute(
                    &SessionStore::Jsonl,
                    temp.path(),
                    "parent",
                    &json!({"action":"search","query":query}),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            let hits = value["entries"].as_array().unwrap();
            assert_eq!(hits.len(), 1, "`{query}` must find the receipt: {value}");
            assert_eq!(hits[0]["seq"], json!(1));
            assert_eq!(hits[0]["kind"], json!("background_completion"));
            assert!(hits[0]["snippet"].as_str().unwrap().contains(query));
        }

        let read: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "parent",
                &json!({"action":"read","seq":1}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read["text"], json!(receipt), "read returns its `output`");
        assert_eq!(read["kind"], json!("background_completion"));
    }

    /// A long body is not silently cut: `read` names the exact `read_output`
    /// ref that pages the rest, and that ref resolves for THIS session.
    #[tokio::test]
    async fn long_read_bodies_name_a_working_read_output_ref() {
        let temp = tempfile::tempdir().unwrap();
        let output = format!("head-marker\n{}\ntail-marker", "y".repeat(12 * 1024));
        let entry = SessionEntry::BackgroundCompletion {
            subagent_session_id: None,
            archived_only: false,
            id: 9,
            output: output.clone(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        };
        SessionStore::Jsonl
            .append(temp.path(), "current", std::slice::from_ref(&entry))
            .await
            .unwrap();
        let read: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "current",
                &json!({"action":"read","seq":0}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read["bytes"], json!(output.len()));
        assert_eq!(read["truncated"], json!(true));
        let reference = read["read_output"].as_str().unwrap().to_owned();
        assert!(reference.starts_with("eout1."), "{reference}");
        let text = read["text"].as_str().unwrap();
        assert!(
            text.len() < HISTORY_READ_BYTES,
            "the inline body stays bounded"
        );
        assert!(text.contains("head-marker") && text.contains("tail-marker"));
        assert!(text.contains(&format!("read_output ref={reference}")));
        // The ref is real: read_output pages the persisted `output`.
        let page = crate::tools::output::execute(
            &SessionStore::Jsonl,
            temp.path(),
            "current",
            &reference,
            0,
            16 * 1024,
        )
        .await
        .unwrap();
        let page: Value = serde_json::from_str(&page).unwrap();
        assert_eq!(page["total_bytes"], json!(output.len()));
        assert_eq!(page["text"], json!(output));
    }

    /// A bounded scan that cannot fill the page is an explicit error, never an
    /// empty page and never a page that pretends the transcript ended.
    #[tokio::test]
    async fn exhausted_scan_window_is_an_explicit_error() {
        let temp = tempfile::tempdir().unwrap();
        let entries = (0..crate::session_store::HISTORY_SCAN_MAX_ROWS + 8)
            .map(|index| notice(&format!("filler {index}")))
            .collect::<Vec<_>>();
        SessionStore::Jsonl
            .append(temp.path(), "big", &entries)
            .await
            .unwrap();
        let error = execute(
            &SessionStore::Jsonl,
            temp.path(),
            "big",
            &json!({"action":"search","query":"no-such-needle","limit":20}),
        )
        .await
        .unwrap_err();
        assert!(
            error.contains(crate::session_store::HISTORY_WINDOW_EXHAUSTED),
            "an exhausted window must say so: {error}"
        );
        assert!(
            error.contains("not an empty result"),
            "it must not read as 'no matches': {error}"
        );
        assert!(!error.contains("\"entries\""), "{error}");
    }

    /// Root cause C's second half: a hit from another workspace must be
    /// readable. The hit carries `workspace_id`, `read` follows it there, and a
    /// caller that dropped `workspace_id` still reaches the body because a miss
    /// in the current workspace retries store-wide by session id.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn foreign_workspace_hits_are_readable() {
        use crate::config::SessionBackend;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("foreign.db");
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let backend = SessionBackend::Sqlite {
            path: Some(db.to_str().unwrap().to_owned()),
        };
        let current = SessionStore::connect(&backend, &a, "mine").await.unwrap();
        current
            .append(&a, "mine", &[notice("mine only")])
            .await
            .unwrap();
        let foreign = SessionStore::connect(&backend, &b, "theirs").await.unwrap();
        foreign
            .append(&b, "theirs", &[notice("foreign body")])
            .await
            .unwrap();

        let value: Value = serde_json::from_str(
            &execute(
                &current,
                &a,
                "mine",
                &json!({"action":"search","scope":"global","query":"foreign body"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let hit = &value["entries"][0];
        let workspace = hit["workspace_id"].as_str().unwrap().to_owned();
        let session = hit["session_id"].as_str().unwrap().to_owned();
        let seq = hit["seq"].as_i64().unwrap();
        assert_eq!(workspace, derive_workspace_id(&b));

        let read: Value = serde_json::from_str(
            &execute(
                &current,
                &a,
                "mine",
                &json!({"action":"read","workspace_id":workspace,"session_id":session,"seq":seq}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read["text"], json!("foreign body"));
        assert_eq!(read["workspace_id"], json!(workspace));

        let fallback: Value = serde_json::from_str(
            &execute(
                &current,
                &a,
                "mine",
                &json!({"action":"read","session_id":session,"seq":seq}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(fallback["text"], json!("foreign body"));
    }

    /// A hit's `seq` is exact: reading a workspace that does not hold it is a
    /// miss, never another workspace's row (the old store-wide retry dropped the
    /// seq predicate and could return a different entry entirely).
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn read_never_substitutes_a_different_seq_or_workspace() {
        use crate::config::SessionBackend;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("exact.db");
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let backend = SessionBackend::Sqlite {
            path: Some(db.to_str().unwrap().to_owned()),
        };
        let current = SessionStore::connect(&backend, &a, "mine").await.unwrap();
        current
            .append(&a, "mine", &[notice("mine 0"), notice("mine 1")])
            .await
            .unwrap();
        let foreign = SessionStore::connect(&backend, &b, "theirs").await.unwrap();
        foreign
            .append(&b, "theirs", &[notice("theirs 0")])
            .await
            .unwrap();
        let ws_b = derive_workspace_id(&b);

        // `theirs` has seq 0 only: seq 5 must NOT resolve to another seq.
        let missing = execute(
            &current,
            &a,
            "mine",
            &json!({"action":"read","workspace_id":ws_b,"session_id":"theirs","seq":5}),
        )
        .await
        .unwrap_err();
        assert!(
            missing.contains("not found"),
            "a missing seq is a miss, got: {missing}"
        );
        // The same miss without a workspace must not fall back to the current
        // workspace's `mine` session either.
        let wrong_session = execute(
            &current,
            &a,
            "mine",
            &json!({"action":"read","session_id":"theirs","seq":5}),
        )
        .await
        .unwrap_err();
        assert!(wrong_session.contains("not found"), "{wrong_session}");
        // seq 0 of `theirs` is the real entry, in ITS workspace.
        let exact: Value = serde_json::from_str(
            &execute(
                &current,
                &a,
                "mine",
                &json!({"action":"read","workspace_id":ws_b,"session_id":"theirs","seq":0}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(exact["text"], json!("theirs 0"));
        assert_eq!(exact["workspace_id"], json!(ws_b));
    }

    /// The same session id + seq in two OTHER workspaces is an ambiguity error
    /// that names them; it is never "the first row wins".
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn read_reports_an_ambiguous_cross_workspace_hit() {
        use crate::config::SessionBackend;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("ambiguous.db");
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        let c = temp.path().join("c");
        for root in [&a, &b, &c] {
            std::fs::create_dir_all(root).unwrap();
        }
        let backend = SessionBackend::Sqlite {
            path: Some(db.to_str().unwrap().to_owned()),
        };
        let current = SessionStore::connect(&backend, &a, "mine").await.unwrap();
        current.append(&a, "mine", &[notice("mine")]).await.unwrap();
        for (root, text) in [(&b, "from b"), (&c, "from c")] {
            let store = SessionStore::connect(&backend, root, "dup").await.unwrap();
            store.append(root, "dup", &[notice(text)]).await.unwrap();
        }
        let error = execute(
            &current,
            &a,
            "mine",
            &json!({"action":"read","session_id":"dup","seq":0}),
        )
        .await
        .unwrap_err();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(
            error.contains(&derive_workspace_id(&b)) && error.contains(&derive_workspace_id(&c)),
            "the error names every workspace holding it: {error}"
        );
        // Naming the workspace resolves it (no ambiguity, no guessing).
        let chosen: Value = serde_json::from_str(
            &execute(
                &current,
                &a,
                "mine",
                &json!({"action":"read","workspace_id":derive_workspace_id(&c),"session_id":"dup","seq":0}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(chosen["text"], json!("from c"));
    }

    /// Root cause for the paging cost: the scan window counts the rows THIS
    /// request examines. Rows at or above the cursor belong to earlier pages and
    /// must not spend it, so a long session whose every row matches still pages
    /// to the end without a false "window exhausted".
    #[tokio::test]
    async fn resuming_near_the_end_of_a_long_session_does_not_exhaust_the_window() {
        let temp = tempfile::tempdir().unwrap();
        let rows = crate::session_store::HISTORY_SCAN_MAX_ROWS + 200;
        let entries = (0..rows)
            .map(|index| notice(&format!("needle {index}")))
            .collect::<Vec<_>>();
        SessionStore::Jsonl
            .append(temp.path(), "long", &entries)
            .await
            .unwrap();
        let mut arguments = json!({"action":"search","query":"needle","limit":100});
        let mut seen = 0usize;
        let mut pages = 0usize;
        loop {
            pages += 1;
            assert!(pages <= 64, "paging must terminate");
            let body = execute(&SessionStore::Jsonl, temp.path(), "long", &arguments)
                .await
                .unwrap_or_else(|error| panic!("page {pages} failed: {error}"));
            let value: Value = serde_json::from_str(&body).unwrap();
            seen += value["entries"].as_array().unwrap().len();
            if value["next_cursor"].is_null() {
                break;
            }
            arguments["cursor"] = value["next_cursor"].clone();
        }
        assert_eq!(seen, rows, "every row is reachable, exactly once");
    }

    /// The page budget is measured on the FINAL response, so a long query can
    /// never be smuggled through the cursor and blow the provider bound.
    #[tokio::test]
    async fn a_long_query_cannot_overflow_the_response_budget() {
        let temp = tempfile::tempdir().unwrap();
        let needle = "q".repeat(6 * 1024);
        let entries = (0..120)
            .map(|index| notice(&format!("{index} {needle} tail")))
            .collect::<Vec<_>>();
        SessionStore::Jsonl
            .append(temp.path(), "wide", &entries)
            .await
            .unwrap();
        let arguments = json!({"action":"search","query":needle,"limit":100});
        let body = execute(&SessionStore::Jsonl, temp.path(), "wide", &arguments)
            .await
            .unwrap();
        assert!(
            body.len() < 12 * 1024,
            "the response is {} bytes with a {} byte query",
            body.len(),
            needle.len()
        );
        let value: Value = serde_json::from_str(&body).unwrap();
        let cursor = value["next_cursor"].as_str().expect("more hits remain");
        assert!(
            cursor.len() < 512,
            "the cursor carries a query digest, not the query: {} bytes",
            cursor.len()
        );
        assert!(!value["entries"].as_array().unwrap().is_empty());
    }

    /// A long body from ANOTHER session is returned whole and says why it has no
    /// `read_output` ref (that ref only resolves against this session's store).
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_foreign_long_body_is_whole_and_says_why_it_is_not_pageable() {
        use crate::config::SessionBackend;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("foreign-long.db");
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let backend = SessionBackend::Sqlite {
            path: Some(db.to_str().unwrap().to_owned()),
        };
        let current = SessionStore::connect(&backend, &a, "mine").await.unwrap();
        current.append(&a, "mine", &[notice("mine")]).await.unwrap();
        let output = format!("head\n{}\ntail", "z".repeat(12 * 1024));
        let foreign = SessionStore::connect(&backend, &b, "theirs").await.unwrap();
        foreign
            .append(
                &b,
                "theirs",
                &[SessionEntry::BackgroundCompletion {
                    subagent_session_id: None,
                    archived_only: false,
                    id: 3,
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
            )
            .await
            .unwrap();
        let read: Value = serde_json::from_str(
            &execute(
                &current,
                &a,
                "mine",
                &json!({"action":"read","workspace_id":derive_workspace_id(&b),"session_id":"theirs","seq":0}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read["text"], json!(output), "the body is not truncated");
        assert!(read.get("read_output").is_none());
        assert!(
            read["note"].as_str().unwrap().contains("CURRENT session"),
            "the note explains the ref is session-local: {}",
            read["note"]
        );
    }

    /// The snippet maps its window from the match's REAL position in the entry
    /// text: a long prefix cannot push the match out, and a match at the very end
    /// is not eaten by the trailing ellipsis.
    #[tokio::test]
    async fn snippets_keep_the_match_at_both_ends_of_a_long_entry() {
        let temp = tempfile::tempdir().unwrap();
        // One character, as the very last char of the text.
        let trailing = format!("{}Z", "x".repeat(6000));
        let double_space = format!("{}foo  bar{}", "y".repeat(6000), "w".repeat(200));
        SessionStore::Jsonl
            .append(
                temp.path(),
                "edges",
                &[notice(&trailing), notice(&double_space)],
            )
            .await
            .unwrap();

        let tail: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "edges",
                &json!({"action":"search","query":"Z"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let snippet = tail["entries"][0]["snippet"].as_str().unwrap();
        assert!(
            snippet.ends_with('Z'),
            "a one-character match at the very end must survive, got: {snippet}"
        );
        assert!(
            !snippet.ends_with("…"),
            "no trailing ellipsis when nothing follows the match: {snippet}"
        );

        let spaced: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "edges",
                &json!({"action":"search","query":"foo  bar"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let snippet = spaced["entries"][0]["snippet"].as_str().unwrap();
        assert!(
            snippet.contains("foo  bar"),
            "the snippet is verbatim around the match, got: {snippet}"
        );
        assert!(snippet.starts_with('…'), "{snippet}");
    }

    /// A REAL cursor is bound to the query that produced it: reusing it for a
    /// different search is rejected instead of silently paging another needle.
    #[tokio::test]
    async fn a_real_cursor_rejects_a_different_query() {
        let temp = tempfile::tempdir().unwrap();
        let entries = (0..6)
            .map(|index| notice(&format!("needle {index} and haystack {index}")))
            .collect::<Vec<_>>();
        SessionStore::Jsonl
            .append(temp.path(), "cursor", &entries)
            .await
            .unwrap();
        let first: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "cursor",
                &json!({"action":"search","query":"needle","limit":2}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let cursor = first["next_cursor"].as_str().unwrap().to_owned();
        // Same cursor, same scope, DIFFERENT query.
        let error = execute(
            &SessionStore::Jsonl,
            temp.path(),
            "cursor",
            &json!({"action":"search","query":"haystack","limit":2,"cursor":cursor}),
        )
        .await
        .unwrap_err();
        assert!(
            error.contains("does not match this request"),
            "a cursor from another query must be rejected, got: {error}"
        );
        // The original query keeps working with its own cursor.
        let next: Value = serde_json::from_str(
            &execute(
                &SessionStore::Jsonl,
                temp.path(),
                "cursor",
                &json!({"action":"search","query":"needle","limit":2,"cursor":cursor}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(next["entries"].as_array().unwrap().len(), 2);
    }

    /// The page budget bounds the WHOLE response for realistic ids — including a
    /// long workspace path — and the documented exception is a single hit whose
    /// own provenance alone exceeds it (a response can never be smaller than its
    /// one hit).
    #[tokio::test]
    async fn the_page_budget_handles_a_long_workspace_path() {
        // A real (if unlikely) deep workspace path.
        let long_workspace = format!("/tmp/{}/workspace", "d".repeat(180));
        let page = (0..40)
            .map(|index| HistoryEntry {
                workspace_id: long_workspace.clone(),
                session_id: "s".repeat(40),
                seq: index,
                event_time: None,
                entry: notice(&format!("needle {index} {}", "x".repeat(400))),
            })
            .collect::<Vec<_>>();
        let cursor_for = |rendered: &[HistoryEntry]| {
            rendered.last().map(|entry| {
                serde_json::to_string(&Cursor {
                    action: "search".into(),
                    scope: Scope::Workspace,
                    workspace_id: Some(long_workspace.clone()),
                    session_id: None,
                    query_hash: query_digest(Some("needle")),
                    kind: None,
                    after_workspace: entry.workspace_id.clone(),
                    after_session: entry.session_id.clone(),
                    after_seq: entry.seq,
                    after_event_time: None,
                })
                .expect("cursor serializes")
            })
        };
        let body = render_page(&page, Some("needle"), true, &cursor_for);
        assert!(
            body.len() <= HISTORY_RESPONSE_BYTES,
            "a long-but-real path still fits the budget: {} bytes",
            body.len()
        );
        let value: Value = serde_json::from_str(&body).unwrap();
        assert!(value["next_cursor"].is_string());
        assert!(!value["entries"].as_array().unwrap().is_empty());

        // The documented boundary: one hit whose provenance alone blows the
        // budget is returned whole rather than mangled.
        let huge = HistoryEntry {
            workspace_id: "w".repeat(HISTORY_RESPONSE_BYTES + 1024),
            session_id: "s".into(),
            seq: 0,
            event_time: None,
            entry: notice("needle"),
        };
        let body = render_page(std::slice::from_ref(&huge), Some("needle"), false, &|_| {
            None
        });
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            value["entries"].as_array().unwrap().len(),
            1,
            "the single oversized hit is still returned, with its snippet"
        );
        assert!(value["entries"][0]["snippet"].is_string());
    }

    fn tool_result(content: &str) -> SessionEntry {
        SessionEntry::Message {
            message: Message::Tool {
                call_id: "call".into(),
                name: "bash".into(),
                content: content.into(),
                images: vec![],
                is_error: false,
                synthetic: false,
            },
        }
    }

    /// Every kind interleaved (`index % 4`), every payload carrying `needle`: a
    /// kind filter has to skip the other three quarters of the rows, so a page
    /// that filtered AFTER `limit` would come back short or empty.
    fn interleaved_kinds(count: usize) -> Vec<SessionEntry> {
        (0..count)
            .map(|index| match index % 4 {
                0 => user(&format!("needle user {index}")),
                1 => assistant(&format!("needle assistant {index}")),
                2 => tool_result(&format!("needle tool {index}")),
                _ => notice(&format!("needle notice {index}")),
            })
            .collect()
    }

    /// The tool-error text for an argument object (a `Result` whose `Ok` side
    /// carries no `Debug`).
    fn parse_error(value: &Value) -> String {
        match parse_arguments(value) {
            Ok(_) => panic!("expected a tool error for {value}"),
            Err(error) => error,
        }
    }

    fn hit_seqs(value: &Value) -> Vec<i64> {
        value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["seq"].as_i64().unwrap())
            .collect()
    }

    /// One `history` call, parsed. Replaces the repeated `execute(..).await`
    /// plus `serde_json::from_str` chain in the tests below.
    async fn run(
        store: &SessionStore,
        root: &std::path::Path,
        session: &str,
        arguments: &Value,
    ) -> Value {
        serde_json::from_str(&execute(store, root, session, arguments).await.unwrap()).unwrap()
    }

    /// Follow a page's own `next_cursor` to the end and return every hit's
    /// `(seq, kind)`, so a test only has to say what it seeded.
    async fn walk_pages(
        store: &SessionStore,
        root: &std::path::Path,
        session: &str,
        mut arguments: Value,
    ) -> Vec<(i64, String)> {
        let mut found = Vec::new();
        let mut pages = 0;
        loop {
            let value = run(store, root, session, &arguments).await;
            pages += 1;
            assert!(pages <= 8, "paging must terminate");
            for hit in value["entries"].as_array().unwrap() {
                found.push((
                    hit["seq"].as_i64().unwrap(),
                    hit["kind"].as_str().unwrap().to_owned(),
                ));
            }
            if value["next_cursor"].is_null() {
                return found;
            }
            arguments["cursor"] = value["next_cursor"].clone();
        }
    }

    /// The accepted `kind` values are the schema `enum` verbatim — matched
    /// exactly, so another case or padding is an error like any unknown word —
    /// and `read` has no `kind` at all.
    #[test]
    fn kind_is_one_known_lowercase_value_and_read_rejects_it() {
        let listed = History.spec().parameters["properties"]["kind"]["enum"].clone();
        assert_eq!(listed, json!(HISTORY_KIND_NAMES));
        for name in HISTORY_KIND_NAMES {
            let kind = HistoryKind::parse(name).unwrap();
            let list = parse_arguments(&json!({"action": "list", "kind": name})).unwrap();
            assert_eq!(list.kind, Some(kind), "{name}");
            let search =
                parse_arguments(&json!({"action": "search", "query": "x", "kind": name})).unwrap();
            assert_eq!(search.kind, Some(kind), "{name}");
        }
        // A value no hit can report is an explicit error naming the accepted
        // ones — never a silently empty page — and so is another case or
        // padding: the value is matched verbatim.
        for (value, literal) in [
            ("tool_call", "tool_call"),
            (" User ", " User "),
            ("User", "User"),
        ] {
            let error = parse_error(&json!({"action": "search", "query": "x", "kind": value}));
            assert!(
                error.contains(&format!("unknown history kind `{literal}`")),
                "{error}"
            );
            for name in HISTORY_KIND_NAMES {
                assert!(error.contains(name), "`{name}` missing: {error}");
            }
        }
        assert!(parse_arguments(&json!({"action": "list", "kind": ""})).is_err());
        assert!(parse_arguments(&json!({"action": "list", "kind": 7})).is_err());
        assert!(parse_arguments(&json!({"action": "list", "kind": ["user"]})).is_err());
        assert!(parse_arguments(&json!({"action": "search", "query": "x", "kind": null})).is_err());
        // `read` never gains a `kind` (its semantics are unchanged).
        let error = parse_error(&json!({"action": "read", "seq": 1, "kind": "user"}));
        assert!(error.contains("unknown field `kind`"), "{error}");
    }

    /// `list` with a `kind` and NO query: that kind's newest entries, found
    /// through newer noise. Filtered BEFORE `limit`, so every page is full (a
    /// limit-then-filter walk would come back short or empty), and paging with
    /// the cursor neither repeats nor skips a match across the noise. Wider
    /// scopes keep the store's own order — here, session keys ascending with
    /// the newest entry first inside each session.
    #[tokio::test]
    async fn kind_filter_lists_the_newest_entries_of_one_kind_through_noise() {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::Jsonl;
        store
            .append(temp.path(), "noisy", &interleaved_kinds(61))
            .await
            .unwrap();
        // Without `kind` nothing changed: the two newest entries, any kind.
        let latest = run(
            &store,
            temp.path(),
            "noisy",
            &json!({"action":"list","limit":2}),
        )
        .await;
        assert_eq!(hit_seqs(&latest), vec![60, 59]);

        let first = run(
            &store,
            temp.path(),
            "noisy",
            &json!({"action":"list","kind":"user","limit":2}),
        )
        .await;
        assert_eq!(
            hit_seqs(&first),
            vec![60, 56],
            "the two newest `user` entries, not a page trimmed by the noise"
        );
        assert!(
            first["entries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|hit| hit["kind"] == json!("user"))
        );
        assert!(
            first["entries"][0]["snippet"]
                .as_str()
                .unwrap()
                .contains("needle user 60")
        );

        let walked = walk_pages(
            &store,
            temp.path(),
            "noisy",
            json!({"action":"list","kind":"user","limit":2}),
        )
        .await;
        assert_eq!(
            walked.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            (0..16).map(|page| 60 - 4 * page).collect::<Vec<_>>()
        );
        assert!(walked.iter().all(|(_, kind)| kind.as_str() == "user"));

        // Workspace scope: the kind filter pages across sessions in the
        // store's existing order instead of merging them into a newest-first.
        store
            .append(
                temp.path(),
                "second",
                &[
                    user("needle user b0"),
                    notice("noise b1"),
                    user("needle user b2"),
                ],
            )
            .await
            .unwrap();
        let wide = walk_pages(
            &store,
            temp.path(),
            "noisy",
            json!({"action":"list","scope":"workspace","kind":"user","limit":3}),
        )
        .await;
        let mut expected = (0..16).map(|page| 60 - 4 * page).collect::<Vec<_>>();
        expected.extend([2, 0]);
        assert_eq!(
            wide.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            expected,
            "`noisy` (session key ascending) then `second`, newest first in each"
        );
        assert!(wide.iter().all(|(_, kind)| kind.as_str() == "user"));
    }

    /// `search` with a `kind` only narrows: the needle matches the same
    /// projection, it just has to be a hit of that kind — a kind filter can
    /// neither invent a match for a kind `search` never indexes (tool results)
    /// nor turn "no match" into an error.
    #[tokio::test]
    async fn search_with_kind_matches_only_that_kind() {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::Jsonl;
        store
            .append(temp.path(), "kindsearch", &interleaved_kinds(4))
            .await
            .unwrap();
        // Without a `kind`, search still skips the tool result (its content is
        // not part of the search projection): the three searchable kinds.
        let all = run(
            &store,
            temp.path(),
            "kindsearch",
            &json!({"action":"search","query":"needle"}),
        )
        .await;
        assert_eq!(hit_seqs(&all), vec![3, 1, 0]);

        let notices = run(
            &store,
            temp.path(),
            "kindsearch",
            &json!({"action":"search","query":"needle","kind":"notice"}),
        )
        .await;
        assert_eq!(hit_seqs(&notices), vec![3]);
        assert_eq!(notices["entries"][0]["snippet"], json!("needle notice 3"));
        assert!(notices["next_cursor"].is_null());

        let users = run(
            &store,
            temp.path(),
            "kindsearch",
            &json!({"action":"search","query":"needle","kind":"user"}),
        )
        .await;
        assert_eq!(hit_seqs(&users), vec![0]);

        // Tool results stay out of the search projection: a `kind` filter
        // cannot reach them, and an empty match set is a normal empty page.
        let tools = run(
            &store,
            temp.path(),
            "kindsearch",
            &json!({"action":"search","query":"needle","kind":"tool"}),
        )
        .await;
        assert!(tools["entries"].as_array().unwrap().is_empty());
        assert!(tools["next_cursor"].is_null());
    }

    /// A cursor continues exactly the filter that produced it: reusing it with
    /// another kind, with no kind, or a kind-less cursor under a kind is
    /// rejected instead of silently walking a different result set.
    #[tokio::test]
    async fn cursor_is_bound_to_the_kind_filter() {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::Jsonl;
        store
            .append(temp.path(), "kinds", &interleaved_kinds(6))
            .await
            .unwrap();
        let page = run(
            &store,
            temp.path(),
            "kinds",
            &json!({"action":"list","kind":"user","limit":1}),
        )
        .await;
        assert_eq!(hit_seqs(&page), vec![4]);
        let cursor = page["next_cursor"].as_str().unwrap().to_owned();

        for arguments in [
            json!({"action":"list","kind":"notice","limit":1,"cursor":cursor.clone()}),
            json!({"action":"list","limit":1,"cursor":cursor.clone()}),
        ] {
            let error = execute(&store, temp.path(), "kinds", &arguments)
                .await
                .unwrap_err();
            assert!(
                error.contains("does not match this request"),
                "a cursor from another kind must be rejected, got: {error}"
            );
        }

        let plain = run(
            &store,
            temp.path(),
            "kinds",
            &json!({"action":"list","limit":1}),
        )
        .await;
        let plain_cursor = plain["next_cursor"].as_str().unwrap().to_owned();
        let error = execute(
            &store,
            temp.path(),
            "kinds",
            &json!({"action":"list","kind":"user","limit":1,"cursor":plain_cursor}),
        )
        .await
        .unwrap_err();
        assert!(
            error.contains("does not match this request"),
            "an unfiltered cursor must not be adoptable by a kind filter, got: {error}"
        );

        // The page's own cursor keeps walking the same kind.
        let next = run(
            &store,
            temp.path(),
            "kinds",
            &json!({"action":"list","kind":"user","limit":1,"cursor":cursor}),
        )
        .await;
        assert_eq!(hit_seqs(&next), vec![0]);
        assert_eq!(next["entries"][0]["kind"], json!("user"));
    }

    /// Adding `kind` to the cursor must not disturb an unfiltered walk: the
    /// cursor JSON keeps exactly the shape it always had (no `kind` key), and a
    /// cursor written before the field existed still reads and continues the
    /// same page chain.
    #[tokio::test]
    async fn an_unfiltered_cursor_keeps_its_shape_and_old_cursors_still_read() {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::Jsonl;
        let entries = (0..3)
            .map(|index| notice(&format!("entry {index}")))
            .collect::<Vec<_>>();
        store.append(temp.path(), "shape", &entries).await.unwrap();
        let page = run(
            &store,
            temp.path(),
            "shape",
            &json!({"action":"list","limit":2}),
        )
        .await;
        assert_eq!(hit_seqs(&page), vec![2, 1]);
        let cursor = page["next_cursor"].as_str().unwrap().to_owned();
        assert!(
            !cursor.contains("\"kind\""),
            "an unfiltered cursor must not grow a `kind` field: {cursor}"
        );
        // A cursor written before `kind` existed is that same JSON (same
        // fields, no `kind`): it still deserializes and continues the chain.
        let workspace = derive_workspace_id(temp.path());
        let legacy = json!({
            "action": "list",
            "scope": "session",
            "workspace_id": workspace.as_str(),
            "session_id": "shape",
            "query_hash": null,
            "after_workspace": workspace.as_str(),
            "after_session": "shape",
            "after_seq": 1,
            "after_event_time": null,
        })
        .to_string();
        let next = run(
            &store,
            temp.path(),
            "shape",
            &json!({"action":"list","limit":2,"cursor":legacy}),
        )
        .await;
        assert_eq!(hit_seqs(&next), vec![0]);
        assert!(next["next_cursor"].is_null());
    }

    /// SQLite pushes the kind filter into the SQL itself (the winner's
    /// `entry_kind` column plus the message ROLE read from its payload), so
    /// `LIMIT` counts matches only and a superseded version's kind can never
    /// decide a page. With four kinds interleaved, a small page is still full,
    /// paging reaches every match exactly once in `session`, `workspace` and
    /// `global` scope, and a same-`seq` replacement is judged by its winner.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_kind_filter_applies_in_sql_before_the_page_limit() {
        use crate::config::SessionBackend;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("kind.db");
        let root = temp.path().join("ws");
        let other_root = temp.path().join("other");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&other_root).unwrap();
        let backend = SessionBackend::Sqlite {
            path: Some(db.to_str().unwrap().to_owned()),
        };
        let store = SessionStore::connect(&backend, &root, "kinds")
            .await
            .unwrap();
        let mut entries = interleaved_kinds(40);
        entries.push(SessionEntry::Message {
            message: Message::System {
                content: "system role".into(),
            },
        });
        store.append(&root, "kinds", &entries).await.unwrap();
        let other = SessionStore::connect(&backend, &other_root, "kinds")
            .await
            .unwrap();
        other
            .append(&other_root, "kinds", &[user("needle user o0")])
            .await
            .unwrap();

        let invalid = store
            .query_history(&HistoryQuery {
                workspace_id: None,
                session_id: Some("kinds".into()),
                query: None,
                kind: HistoryKind::parse("user"),
                after: None,
                after_event_time: None,
                exact_seq: Some(0),
                limit: 1,
            })
            .await;
        assert!(
            invalid
                .unwrap_err()
                .to_string()
                .contains("exact_seq and kind")
        );

        let page = run(
            &store,
            &root,
            "kinds",
            &json!({"action":"list","kind":"user","limit":2}),
        )
        .await;
        assert_eq!(
            hit_seqs(&page),
            vec![36, 32],
            "the two newest `user` rows, not a page shortened by the noise"
        );
        assert!(
            page["entries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|hit| hit["kind"] == json!("user"))
        );
        let walked = walk_pages(
            &store,
            &root,
            "kinds",
            json!({"action":"list","kind":"user","limit":5}),
        )
        .await;
        assert_eq!(
            walked.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            (0..10).map(|page| 36 - 4 * page).collect::<Vec<_>>()
        );
        assert!(walked.iter().all(|(_, kind)| kind.as_str() == "user"));

        // The role refinement is real: `assistant`, `tool` and `system` are
        // `entry_kind = 'message'` rows, distinguished only by the payload.
        for (kind, seq) in [
            ("assistant", 37),
            ("tool", 38),
            ("notice", 39),
            ("system", 40),
        ] {
            let one = run(
                &store,
                &root,
                "kinds",
                &json!({"action":"list","kind":kind,"limit":1}),
            )
            .await;
            assert_eq!(hit_seqs(&one), vec![seq], "{kind}");
        }
        // Search and kind compose: the needle is in every entry, the kind
        // decides which rows may answer.
        let notices = run(
            &store,
            &root,
            "kinds",
            &json!({"action":"search","query":"needle","kind":"notice","limit":2}),
        )
        .await;
        assert_eq!(hit_seqs(&notices), vec![39, 35]);
        // A kind with no rows is an empty page, never an error.
        let none = run(
            &store,
            &root,
            "kinds",
            &json!({"action":"list","kind":"compaction"}),
        )
        .await;
        assert!(none["entries"].as_array().unwrap().is_empty());
        assert!(none["next_cursor"].is_null());

        // A newer physical version of an existing `seq` wins: the stale
        // `notice` form of seq 100 must NOT answer a `notice` filter, and the
        // winning `user` form must answer a `user` filter.
        let raw_db = turso::Builder::new_local(db.to_str().unwrap())
            .build()
            .await
            .unwrap();
        let raw = raw_db.connect().unwrap();
        let workspace = derive_workspace_id(&root);
        for (event_time_us, kind, payload) in [
            (
                1i64,
                "notice",
                serde_json::to_string(&notice("needle stale notice")).unwrap(),
            ),
            (
                9_000_000_000_000_000i64,
                "message",
                serde_json::to_string(&user("needle winner user")).unwrap(),
            ),
        ] {
            raw.execute(
                "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload) VALUES (?1,'kinds',100,?2,?3,?4)",
                (
                    workspace.as_str(),
                    event_time_us,
                    kind,
                    payload.as_str(),
                ),
            )
            .await
            .unwrap();
        }
        let winners = run(
            &store,
            &root,
            "kinds",
            &json!({"action":"list","kind":"user","limit":1}),
        )
        .await;
        assert_eq!(hit_seqs(&winners), vec![100]);
        let stale = run(
            &store,
            &root,
            "kinds",
            &json!({"action":"list","kind":"notice","limit":1}),
        )
        .await;
        assert_eq!(
            hit_seqs(&stale),
            vec![39],
            "the superseded notice at seq 100 is not a notice any more"
        );

        // Workspace scope: only this workspace, the same newest-first order.
        let workspace_scope = walk_pages(
            &store,
            &root,
            "kinds",
            json!({"action":"list","scope":"workspace","kind":"user","limit":3}),
        )
        .await;
        let mut expected = vec![100];
        expected.extend((0..10).map(|page| 36 - 4 * page));
        assert_eq!(
            workspace_scope
                .iter()
                .map(|(seq, _)| *seq)
                .collect::<Vec<_>>(),
            expected
        );
        // Global scope: both workspaces, every `user` row once — the page order
        // across workspaces is the store's own, so only the set is asserted.
        let global_scope = walk_pages(
            &store,
            &root,
            "kinds",
            json!({"action":"list","scope":"global","kind":"user","limit":3}),
        )
        .await;
        assert!(global_scope.iter().all(|(_, kind)| kind.as_str() == "user"));
        let mut global_hits = global_scope.iter().map(|(seq, _)| *seq).collect::<Vec<_>>();
        assert_eq!(global_hits.len(), expected.len() + 1);
        global_hits.sort_unstable_by(|a, b| b.cmp(a));
        let mut expected_global = expected.clone();
        expected_global.push(0);
        expected_global.sort_unstable_by(|a, b| b.cmp(a));
        assert_eq!(global_hits, expected_global);
    }
}
