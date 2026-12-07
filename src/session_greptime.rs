//! GreptimeDB-backed session storage. Optional runtime-selectable
//! backend via `[session] backend = "greptime"`. Still experimental.
//! Uses tokio-postgres for both read and write against the
//! `session_entries` transcript table and the `running_tasks` state table.
//!
//! Non-goals: no Storage trait, no migration of existing JSONL sessions.

use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use tokio_postgres::NoTls;

use crate::agent::SessionEntry;
use crate::output_receipt::{
    ReceiptError, ReceiptErrorKind, VerifiedRef, field_bytes, validate_location_for_store,
};
use crate::session_store::{
    EntryLocation, HISTORY_SCAN_MAX_ROWS, HistoryEntry, HistoryQuery, HistoryWindowExhausted,
    LocatedKey, SessionMeta, UsageRow, datetime_to_us, dedup_finished_rows, dedup_raw_entries,
    dedup_raw_located, entry_kind, entry_payload_hash, format_conflict_error, is_error,
    next_event_time_us, process_identity, us_to_datetime, workspace_id_fingerprint,
};
// Public path preserved for `src/bin/import_jsonl.rs` (was a `pub fn`
// defined here before the shared-helper extraction).
pub use crate::session_store::derive_workspace_id;

/// DDL for the session table. Idempotent.
const CREATE_TABLE: &str = r#"
CREATE TABLE IF NOT EXISTS session_entries (
    workspace_id STRING NOT NULL,
    session_id STRING NOT NULL,
    seq BIGINT NOT NULL,
    event_time TIMESTAMP(9) NOT NULL TIME INDEX,
    entry_kind STRING NOT NULL,
    payload STRING NOT NULL,
    schema_version INT NOT NULL DEFAULT 1,
    is_error BOOLEAN NOT NULL DEFAULT FALSE,
    appended_at TIMESTAMP(9) NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, session_id)
) WITH (
    append_mode = 'true',
    sst_format = 'flat',
)
"#;

/// DDL for the background-task state table. Idempotent. One row per
/// in-flight background task (bash or delegate), scoped to
/// (workspace, session) like `session_entries`; `subagent_session_id`
/// links delegate rows back to the subagent session they spawned for linkage
/// and display.
///
/// Rows are consumed (DELETE) on completion (`clear_task`) or on resume
/// (`take_unfinished_tasks`), so a surviving row is an unfinished/stale
/// candidate. Unlike `session_entries` this is a state
/// table, not a log: default (non-append) mode, because GreptimeDB forbids
/// DELETE under `append_mode = 'true'` and last-write-wins per primary key
/// is exactly the semantics a task registry wants (`task_id` is the
/// per-process background counter and may repeat across restarts — the new
/// row simply overwrites the old one).
const CREATE_TABLE_RUNNING_TASKS: &str = r#"
CREATE TABLE IF NOT EXISTS running_tasks (
    workspace_id STRING NOT NULL,
    session_id STRING NOT NULL,
    task_id BIGINT NOT NULL,
    label STRING NOT NULL,
    full_command STRING NULL,
    subagent_session_id STRING NULL,
    started_at TIMESTAMP(9) NOT NULL TIME INDEX,
    PRIMARY KEY (workspace_id, session_id, task_id)
) WITH (
    sst_format = 'flat',
)
"#;

/// DDL for the session PR/issue link table. Idempotent. One row per
/// (workspace, session, normalised url): the URL ALONE is the identity and
/// `kind` is an attribute of it, so linking one URL as a plain `link` and
/// again as a `pr` is one link and an unlink by URL needs no kind.
/// `created_at_us` is the TIME INDEX and is therefore part of the row
/// identity, so it is DERIVED FROM THE URL ([`session_ref_time_us`]) instead
/// of the wall clock: the same URL always maps to the same row, which is what
/// makes a repeated add a rewrite and a removal exact. This is a separate row
/// table on purpose: links are not session metadata, so writes never touch
/// the `sessions` snapshot log.
///
/// The column is `ref_url`, NOT `url`: `url` is a reserved keyword in
/// GreptimeDB 1.2 and the SQL parser rejects an unquoted `url` identifier
/// BEFORE `IF NOT EXISTS` is evaluated, so a `url` column made every connect
/// fail (`cannot create session_refs table`). Renaming removes the landmine;
/// quoting it would only hide it. Only the SQL column name changed — the Rust
/// API still returns `(kind, url)`.
const CREATE_TABLE_SESSION_REFS: &str = r#"
CREATE TABLE IF NOT EXISTS session_refs (
    workspace_id STRING NOT NULL,
    session_id STRING NOT NULL,
    ref_url STRING NOT NULL,
    kind STRING NOT NULL,
    created_at_us TIMESTAMP(9) NOT NULL TIME INDEX,
    PRIMARY KEY (workspace_id, session_id, ref_url)
) WITH (
    sst_format = 'flat',
)
"#;

/// DDL for the sessions metadata table. Idempotent. NOT `append_mode`
/// (unlike `session_entries`): rows are never deleted, so the engine has no
/// reason to keep the table append-only.
///
/// Semantics: an append-only lifecycle AUDIT log, not a one-row-per-session
/// upsert table. Every create/touch appends a COMPLETE snapshot row
/// (created_at/model/role/parent/entry_count/title/pinned/archived all
/// carried on every row) at a fresh `last_active_at`; the TIME INDEX keeps
/// the rows ordered, and the list view deduplicates per primary key taking
/// the latest `last_active_at` (explicitly in SQL — the query is correct
/// whether or not the engine auto-dedups same-PK rows). Because each row
/// is a full snapshot, a touch can never wipe immutable columns: there is
/// no partial-row rewrite at all.
///
/// `title` is the user-assigned session name (manual, never auto-generated;
/// `NULL` = unnamed, the frontend shows the id). `pinned` is the user pin
/// flag (`NULL` = never touched, reads as unpinned; the list sorts pinned
/// sessions first). `archived` is the user archive flag (`NULL` = never
/// touched, reads as unarchived; archived sessions are hidden from the
/// default list and folded into the sidebar's archived group). All are
/// added to pre-existing tables by the idempotent migration in `connect` —
/// see the `ALTER TABLE` comment there.
///
/// `writer` is the process identity of the process that wrote this snapshot
/// row (the most recent `insert_meta`'s stamping process, `pid@hostname#nonce`
/// — see [`process_identity`]). It serves two purposes: an audit trail of
/// who wrote each snapshot, and a best-effort hint in concurrent-write
/// conflict errors (the "recent snapshot writer", which may not be the
/// conflicting writer — see the conflict bail). Added to pre-existing
/// tables by the same idempotent migration as `title`/`pinned`/`archived`.
const CREATE_TABLE_SESSIONS: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    workspace_id STRING NOT NULL,
    session_id STRING NOT NULL,
    created_at TIMESTAMP(9) NOT NULL,
    last_active_at TIMESTAMP(9) NOT NULL,
    model STRING NULL,
    "role" STRING NULL,
    title STRING NULL,
    pinned BOOLEAN NULL,
    archived BOOLEAN NULL,
    writer STRING NULL,
    acp_session_id STRING NULL,
    entry_count BIGINT NOT NULL DEFAULT 0,
    parent_session_id STRING NULL,
    parent_task_id BIGINT NULL,
    TIME INDEX (last_active_at),
    PRIMARY KEY (workspace_id, session_id)
)
"#;

/// DDL for the token-usage statistics table. Idempotent. One row per model
/// call whose usage is worth accounting (regular turns, compactions, the
/// desktop-pet summarizer), scoped to (workspace, session) like
/// `session_entries`. `append_mode` (same as `session_entries`): the
/// primary key `(workspace_id, session_id, seq)` never repeats in practice
/// and append mode keeps a same-PK retry from silently overwriting. For
/// "regular"/"compact" rows `seq` is the just-committed assistant/compaction
/// entry's actual `session_entries.seq` (threaded from the runner's commit
/// result); "summarizer" rows have no committed entry and fall back to the
/// strictly monotonic per-process microsecond clock ([`next_event_time_us`]).
/// The read path is a plain `GROUP BY session_id,
/// model, kind` aggregate ([`Self::usage_summary`]).
///
/// The per-call enrichment columns (`cache_hit_tokens`/`cache_miss_tokens`/
/// `reasoning_tokens`/`finish_reason`) are nullable and were added after
/// the table shipped (same probe-then-ALTER migration as `sessions.title`
/// etc.): old rows read them back as NULL. `seq` carries the ACTUAL
/// `session_entries.seq` of the assistant/compaction entry the usage row
/// corresponds to (exact equality join for "regular"/"compact" — see
/// [`Self::append_usage`]).
const CREATE_TABLE_USAGE: &str = r#"
CREATE TABLE IF NOT EXISTS usage_entries (
    workspace_id STRING NOT NULL,
    session_id STRING NOT NULL,
    seq BIGINT NOT NULL,
    event_time TIMESTAMP(9) NOT NULL TIME INDEX,
    model STRING NOT NULL,
    kind STRING NOT NULL,
    input_tokens BIGINT NOT NULL,
    output_tokens BIGINT NOT NULL,
    cache_hit_tokens BIGINT NULL,
    cache_miss_tokens BIGINT NULL,
    reasoning_tokens BIGINT NULL,
    finish_reason STRING NULL,
    PRIMARY KEY (workspace_id, session_id, seq)
) WITH (
    append_mode = 'true',
    sst_format = 'flat',
)
"#;

fn advance_cursor(cursor: &AtomicI64, next: i64) {
    cursor.fetch_max(next, Ordering::AcqRel);
}

/// Epoch of the derived link timestamps: 2020-01-01T00:00:00Z in µs.
const SESSION_REF_EPOCH_US: i64 = 1_577_836_800_000_000;

/// The stable TIME INDEX of one session link.
///
/// A Greptime row is identified by (primary key, time index), so a fresh
/// wall-clock `created_at_us` per insert made two adds of the same URL two
/// distinct rows. Deriving the time index from the URL alone pins each
/// logical link to one row: a repeated add — under any `kind`, which is only
/// an attribute — rewrites the same row, and an unlink by URL matches it.
/// Link order is therefore the URL order, not creation order — links have no
/// meaningful creation order.
fn session_ref_time_us(url: &str) -> i64 {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(url.as_bytes());
    let digest = hasher.finalize();
    let offset = u64::from_be_bytes(digest[..8].try_into().expect("sha256 digest prefix"));
    SESSION_REF_EPOCH_US + (offset % 1_000_000_000) as i64
}

/// One stored link row: (session, url, kind, created_at_us).
type StoredLinkRow = (String, String, String, i64);

/// One step of the connect-time link normalization, in execution order.
/// `created_us` is the row identity's time index, so a delete names exactly
/// one stored row and can never take out the survivor an insert just wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RefRewrite {
    Insert {
        session: String,
        url: String,
        kind: String,
        created_us: i64,
    },
    Delete {
        session: String,
        url: String,
        created_us: i64,
    },
}

/// The steps that collapse `stored` onto one row per (session, canonical url):
/// the rule SQLite applies on connect
/// ([`crate::session_sqlite`]'s `normalize_session_ref_urls`).
///
/// A row written before URLs became the link identity can spell the object
/// non-canonically (`…/pull/27#discussion`, `…/Acme/Widget/pull/27`). The
/// unlink is an EXACT url match, so such a row could not be removed from its
/// chip, and re-adding the object left a second row for it.
///
/// Three properties this order is built around:
/// - INSERT before DELETE within one object, so an interrupted run leaves the
///   link readable under its old spelling (the next connect collapses it) and
///   no link can ever be lost.
/// - The survivor keeps the EARLIEST `created_at_us` row's `kind` — the chip
///   keeps the kind the human first linked it as — and is written at the time
///   index derived from its canonical URL, which is exactly the row identity a
///   later add or unlink of that object computes. That also re-pins a row whose
///   legacy wall-clock index is not derived yet: the index is part of the row
///   identity, so a stale one would make the next add of that link a second row.
/// - A row already at its canonical URL AND at its derived time index produces
///   no step at all: a connect on a normalized table only reads.
fn session_ref_rewrite(stored: &[StoredLinkRow]) -> Vec<RefRewrite> {
    // Keyed by the stored ROW identity (canonical url, created_at_us) so merge
    // lag that leaves physical duplicates collapses here; the key order
    // (session, canonical url, created_at_us, stored url) puts each object's
    // earliest row first, which is the survivor.
    let mut rows: std::collections::BTreeMap<(String, String, i64, String), String> =
        std::collections::BTreeMap::new();
    for (session, url, kind, created) in stored {
        let canonical =
            crate::session_store::canonical_ref_url(url).unwrap_or_else(|_| url.clone());
        rows.insert(
            (session.clone(), canonical, *created, url.clone()),
            kind.clone(),
        );
    }
    let entries: Vec<_> = rows.into_iter().collect();
    let mut steps = Vec::new();
    let mut index = 0;
    while index < entries.len() {
        let session = entries[index].0.0.clone();
        let canonical = entries[index].0.1.clone();
        let stored_kind = entries[index].1.clone();
        // A kind the URL contradicts is repaired on the survivor: a stack
        // stored as a plain `link` before stacks existed becomes a `stack`
        // (see `session_store::upgraded_ref_kind`). That is the ONE re-kind,
        // and it alone is a reason to write a row whose url and time index are
        // already canonical.
        let survivor_kind = crate::session_store::upgraded_ref_kind(&stored_kind, &canonical)
            .map(str::to_owned)
            .unwrap_or_else(|| stored_kind.clone());
        let kind_changed = survivor_kind != stored_kind;
        let created_us = session_ref_time_us(&canonical);
        let mut replaced = Vec::new();
        while index < entries.len()
            && entries[index].0.0 == session
            && entries[index].0.1 == canonical
        {
            let (_, _, created, url) = &entries[index].0;
            if url != &canonical || *created != created_us {
                replaced.push((url.clone(), *created));
            }
            index += 1;
        }
        if replaced.is_empty() && !kind_changed {
            continue;
        }
        steps.push(RefRewrite::Insert {
            session: session.clone(),
            url: canonical,
            kind: survivor_kind,
            created_us,
        });
        steps.extend(
            replaced
                .into_iter()
                .map(|(url, created_us)| RefRewrite::Delete {
                    session: session.clone(),
                    url,
                    created_us,
                }),
        );
    }
    steps
}

pub struct GreptimeSession {
    client: tokio_postgres::Client,
    /// Next sequence number for appends within this session.
    next_seq: AtomicI64,
    workspace_id: String,
    session_id: String,
    /// Hex SHA-256 of the backend-instance identity (backend kind + the
    /// connection string). Receipts carry this hash — never the connection
    /// string — and `read_field` rejects a receipt bound to another
    /// GreptimeDB instance before querying.
    backend_fp: String,
    /// The session's latest metadata snapshot, cached at connect time so
    /// every touch carries the immutable columns (created_at/model/role/
    /// parent/title/pinned) without re-reading them. `None` = no row yet
    /// (brand-new session, or a subagent whose parent has not written its
    /// row yet).
    /// Interior mutability because every touch path takes `&self`.
    cached_meta: std::sync::Mutex<Option<SessionMeta>>,
}

impl GreptimeSession {
    async fn connect_client(conn: &str) -> Result<tokio_postgres::Client> {
        let (client, connection) = tokio_postgres::connect(conn, NoTls)
            .await
            .context("cannot connect to GreptimeDB")?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                tracing::warn!("greptime session connection error: {e}");
            }
        });
        Ok(client)
    }

    /// Connect a workspace/session-bound reader without running any setup.
    /// This is intentionally only a connection and driver spawn: no DDL,
    /// migration, schema probe, backfill, or write is performed.
    pub async fn connect_read_only(
        conn: &str,
        workspace_id: &str,
        session_id: &str,
    ) -> Result<Self> {
        let client = Self::connect_client(conn).await?;
        let backend_fp = crate::session_store::backend_instance_fingerprint("greptime", conn);
        Ok(Self {
            client,
            next_seq: AtomicI64::new(0),
            workspace_id: workspace_id.to_owned(),
            session_id: session_id.to_owned(),
            backend_fp,
            cached_meta: std::sync::Mutex::new(None),
        })
    }

    /// Connect and ensure the table exists. `conn` is a tokio-postgres
    /// connection string, e.g. "host=127.0.0.1 port=4002 dbname=public".
    /// `workspace_id` is derived from the canonical workspace root and
    /// scopes sessions to their workspace.
    pub async fn connect(conn: &str, workspace_id: &str, session_id: &str) -> Result<Self> {
        let client = Self::connect_client(conn).await?;
        client
            .execute(CREATE_TABLE, &[])
            .await
            .context("cannot create session_entries table")?;
        client
            .execute(CREATE_TABLE_RUNNING_TASKS, &[])
            .await
            .context("cannot create running_tasks table")?;
        client
            .execute(CREATE_TABLE_SESSION_REFS, &[])
            .await
            .context("cannot create session_refs table")?;
        client
            .execute(CREATE_TABLE_SESSIONS, &[])
            .await
            .context("cannot create sessions table")?;
        client
            .execute(CREATE_TABLE_USAGE, &[])
            .await
            .context("cannot create usage_entries table")?;

        // Idempotent schema migration for the `title`, `pinned`,
        // `archived` and `writer` columns — a table-structure evolution:
        // `sessions` shipped without them, so pre-existing databases need
        // an ALTER (fresh databases already have them via
        // CREATE_TABLE_SESSIONS above). There are no historical rows to
        // backfill: old rows simply read the columns back as NULL (the
        // read path treats them as `Option`). A failed migration must NOT
        // block the connection (GreptimeDB's pg-wire supports
        // `ALTER TABLE ... ADD COLUMN`, but if it errors anyway — e.g. an
        // ancient engine — we keep running with the feature degraded: the
        // meta-row cache below is skipped and later column-bearing queries
        // fail loudly with context; transcript operations are unaffected).
        let mut title_available = true;
        let mut pinned_available = true;
        let mut archived_available = true;
        let mut writer_available = true;
        let mut acp_available = true;
        let columns: Vec<String> = client
            .query(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_name = 'sessions'",
                &[],
            )
            .await
            .context("cannot inspect sessions table schema")?
            .iter()
            .map(|row| row.get("column_name"))
            .collect();
        if !columns.iter().any(|c| c == "title") {
            match client
                .execute("ALTER TABLE sessions ADD COLUMN title STRING NULL", &[])
                .await
            {
                Ok(_) => {}
                Err(error) => {
                    title_available = false;
                    tracing::warn!(
                        "e-agent: cannot add sessions.title column (session titles unavailable): \
                         {error:#}"
                    );
                }
            }
        }
        if !columns.iter().any(|c| c == "pinned") {
            match client
                .execute("ALTER TABLE sessions ADD COLUMN pinned BOOLEAN NULL", &[])
                .await
            {
                Ok(_) => {}
                Err(error) => {
                    pinned_available = false;
                    tracing::warn!(
                        "e-agent: cannot add sessions.pinned column (session pinning unavailable): \
                         {error:#}"
                    );
                }
            }
        }
        if !columns.iter().any(|c| c == "archived") {
            match client
                .execute("ALTER TABLE sessions ADD COLUMN archived BOOLEAN NULL", &[])
                .await
            {
                Ok(_) => {}
                Err(error) => {
                    archived_available = false;
                    tracing::warn!(
                        "e-agent: cannot add sessions.archived column (session archiving unavailable): \
                         {error:#}"
                    );
                }
            }
        }
        if !columns.iter().any(|c| c == "acp_session_id") {
            match client
                .execute(
                    "ALTER TABLE sessions ADD COLUMN acp_session_id STRING NULL",
                    &[],
                )
                .await
            {
                Ok(_) => {}
                Err(error) => {
                    acp_available = false;
                    tracing::warn!(
                        "e-agent: cannot add sessions.acp_session_id column (ACP session reuse \
                         unavailable): {error:#}"
                    );
                }
            }
        }
        if !columns.iter().any(|c| c == "writer") {
            match client
                .execute("ALTER TABLE sessions ADD COLUMN writer STRING NULL", &[])
                .await
            {
                Ok(_) => {}
                Err(error) => {
                    writer_available = false;
                    tracing::warn!(
                        "e-agent: cannot add sessions.writer column (writer audit unavailable): \
                         {error:#}"
                    );
                }
            }
        }

        {
            let task_columns: Vec<String> = client
                .query(
                    "SELECT column_name FROM information_schema.columns \
                     WHERE table_name = 'running_tasks'",
                    &[],
                )
                .await
                .context("cannot inspect running_tasks table schema")?
                .iter()
                .map(|row| row.get("column_name"))
                .collect();

            // Same probe-then-ALTER for the `full_command` column (the
            // full untruncated bash command, added after the table shipped
            // so the UI can show it after a restart). Pre-existing
            // databases need the ALTER; fresh databases already have the
            // column via CREATE_TABLE_RUNNING_TASKS above. Old rows read
            // the column back as NULL, which `task_full_command` reports
            // as `None`. A failed ALTER does NOT block the connection: the
            // feature degrades — `record_task_start` fails loudly on the
            // missing column, transcript operations are unaffected (same
            // same migration philosophy).
            if !task_columns.iter().any(|c| c == "full_command") {
                match client
                    .execute(
                        "ALTER TABLE running_tasks ADD COLUMN full_command STRING NULL",
                        &[],
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(
                            "e-agent: cannot add running_tasks.full_command column \
                             (background-task full-command persistence unavailable): {error:#}"
                        );
                    }
                }
            }
        }

        // Same probe-then-ALTER migration for the per-call usage
        // enrichment columns of `usage_entries` (cache/reasoning/finish
        // reason, added after the table shipped). Pre-existing databases
        // need the ALTER; fresh databases already have the columns via
        // CREATE_TABLE_USAGE above. Old rows read the columns back as NULL
        // (the read path treats them as `Option`). A failed ALTER does NOT
        // block the connection: the feature degrades — `append_usage`
        // fails loudly on the missing column, transcript operations and
        // the aggregate usage read are unaffected (same philosophy as the
        // sessions migration above).
        {
            let usage_columns: Vec<String> = client
                .query(
                    "SELECT column_name FROM information_schema.columns \
                     WHERE table_name = 'usage_entries'",
                    &[],
                )
                .await
                .context("cannot inspect usage_entries table schema")?
                .iter()
                .map(|row| row.get("column_name"))
                .collect();
            for (column, feature) in [
                ("cache_hit_tokens", "usage cache-hit tokens"),
                ("cache_miss_tokens", "usage cache-miss tokens"),
                ("reasoning_tokens", "usage reasoning tokens"),
            ] {
                if usage_columns.iter().any(|c| c == column) {
                    continue;
                }
                if let Err(error) = client
                    .execute(
                        &format!("ALTER TABLE usage_entries ADD COLUMN {column} BIGINT NULL"),
                        &[],
                    )
                    .await
                {
                    tracing::warn!(
                        "e-agent: cannot add usage_entries.{column} column ({feature} unavailable): \
                         {error:#}"
                    );
                }
            }
            if !usage_columns.iter().any(|c| c == "finish_reason") {
                match client
                    .execute(
                        "ALTER TABLE usage_entries ADD COLUMN finish_reason STRING NULL",
                        &[],
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(
                            "e-agent: cannot add usage_entries.finish_reason column \
                             (usage finish reason unavailable): {error:#}"
                        );
                    }
                }
            }
        }

        // Cache the session's latest metadata snapshot (if any) so later
        // touches rewrite complete rows without re-reading immutable
        // columns. The table is append-only; the newest row per session
        // wins (ORDER BY last_active_at DESC LIMIT 1).
        let cached_meta = if title_available
            && pinned_available
            && archived_available
            && writer_available
            && acp_available
        {
            let meta_row = client
                    .query_opt(
                        "SELECT created_at, last_active_at, model, \"role\", entry_count, \
                            parent_session_id, parent_task_id, title, pinned, archived, writer, acp_session_id \
                     FROM sessions \
                     WHERE workspace_id = $1 AND session_id = $2 \
                     ORDER BY last_active_at DESC LIMIT 1",
                        &[&workspace_id, &session_id],
                    )
                    .await
                    .context("cannot query session metadata")?;
            meta_row.map(|row| SessionMeta {
                session_id: session_id.to_string(),
                created_at: row.get("created_at"),
                last_active_at: row.get("last_active_at"),
                model: row.get("model"),
                role: row.get("role"),
                entry_count: row.get("entry_count"),
                parent_session_id: row.get("parent_session_id"),
                parent_task_id: row.get("parent_task_id"),
                title: row.get("title"),
                pinned: row.get("pinned"),
                archived: row.get("archived"),
                acp_session_id: row.get("acp_session_id"),
                writer: row.get("writer"),
                label: None, // label lives in running_tasks, resolved at list time
            })
        } else {
            None
        };

        let backend_fp = crate::session_store::backend_instance_fingerprint("greptime", conn);
        let session = Self {
            client,
            next_seq: AtomicI64::new(0),
            workspace_id: workspace_id.to_string(),
            session_id: session_id.to_string(),
            backend_fp,
            cached_meta: std::sync::Mutex::new(cached_meta),
        };

        // Seed next_seq from the DB's current max seq (see db_max_seq).
        let max_seq = session.db_max_seq().await?;
        session.advance_next_seq(max_seq.checked_add(1).context(format!(
            "max_seq overflow in connect for session '{session_id}'"
        ))?);
        // Collapse link rows written before URLs became the link identity —
        // the repair SQLite already does on connect.
        session.normalize_session_refs().await;
        Ok(session)
    }

    /// Query the current DB max seq for this session
    /// (`COALESCE(MAX(seq), -1)` → `-1` for an empty partition). Scans the
    /// full session partition, acceptable because sessions are append-only
    /// and bounded by typical turn counts. Used to seed `next_seq` at
    /// connect and to detect concurrent writers before every append.
    async fn db_max_seq(&self) -> Result<i64> {
        let row = self
            .client
            .query_one(
                "SELECT COALESCE(MAX(seq), -1)::BIGINT AS max_seq \
                 FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2",
                &[&self.workspace_id, &self.session_id],
            )
            .await
            .context("cannot query max seq")?;
        Ok(row.get("max_seq"))
    }

    /// Advance next_seq from a snapshot length (the number of contiguous
    /// seq 0..N entries that were just loaded).
    ///
    /// - Rejects `len < current next_seq` (rewind / monotonicity violation).
    /// - Rejects lengths that overflow `i64` (impossible for a real session).
    /// - The caller must have verified that the loaded snapshot is a
    ///   complete 0..N range so that `len` is the correct next seq
    ///   (importer TOCTOU re-read pattern).
    pub fn advance_next_seq_from_snapshot_len(&mut self, len: usize) -> Result<()> {
        let next: i64 = i64::try_from(len)
            .context("snapshot length overflowed i64 (impossible for a real session)")?;
        if next < self.next_seq.load(Ordering::Acquire) {
            anyhow::bail!(
                "next_seq rewind: current={}, requested={}; \
                 monotonic advance only (use snapshot length, not DB row count)",
                self.next_seq.load(Ordering::Acquire),
                next,
            );
        }
        self.advance_next_seq(next);
        Ok(())
    }

    /// Advance the append cursor without allowing a concurrent append to
    /// publish a newer value and then be regressed by this operation.
    #[inline]
    fn advance_next_seq(&self, next: i64) {
        advance_cursor(&self.next_seq, next);
    }

    /// The session's live entry count (`next_seq` = `MAX(seq)+1`,
    /// maintained in memory on every append). Cheap metadata for the
    /// sessions list — no DB query, unlike the sessions-table
    /// `entry_count` snapshot which only refreshes on touch.
    pub fn entry_count(&self) -> i64 {
        self.next_seq.load(Ordering::Acquire)
    }

    /// Load all entries for this session, deduplicated by seq (latest
    /// event_time wins) and sorted by winning event_time ASC, then seq ASC.
    /// Delegates to `load_with_seq`.
    pub async fn load(&self) -> Result<Vec<SessionEntry>> {
        self.load_with_seq()
            .await
            .map(|v| v.into_iter().map(|(_, e)| e).collect())
    }

    /// Load entries paired with their sequence numbers, deduplicated by
    /// seq (latest event_time wins per seq) and sorted by winning event_time
    /// ASC, then seq ASC. The seq remains available as identity and integrity
    /// metadata.
    ///
    /// **Duplicate handling per seq**:
    ///
    /// 1. Among all physical rows for a given seq, only the row(s) with
    ///    the **latest** `event_time` are retained. Older rows are silently
    ///    discarded (they are considered overwritten).
    ///
    /// 2. If the latest event_time has **multiple** physical rows (same
    ///    seq, same max event_time), their payloads are deserialised and
    ///    compared.  If all are identical (idempotent retry at the same
    ///    microsecond), they are folded into one logical entry.  If **any**
    ///    differ, this returns an error with the seq, event_time, session
    ///    id, and manual-inspection guidance.
    ///
    /// 3. Output is ordered by the winning event_time ASC, then seq ASC.
    pub async fn load_with_seq(&self) -> Result<Vec<(i64, SessionEntry)>> {
        self.load_history_with_seq(&self.workspace_id, &self.session_id)
            .await
    }

    /// Read one explicitly scoped transcript using this existing connection;
    /// no schema setup, migration, or write is performed.
    pub async fn load_history_with_seq(
        &self,
        workspace_id: &str,
        session_id: &str,
    ) -> Result<Vec<(i64, SessionEntry)>> {
        let rows = self.client.query(
            "SELECT seq, event_time, payload FROM session_entries WHERE workspace_id = $1 AND session_id = $2 ORDER BY event_time ASC, seq ASC",
            &[&workspace_id, &session_id],
        ).await.context("cannot load session entries")?;
        let raw = rows
            .iter()
            .map(|r| {
                let seq: i64 = r.get("seq");
                let event_time: chrono::NaiveDateTime = r.get("event_time");
                let payload: String = r.get("payload");
                (seq, event_time, payload)
            })
            .collect::<Vec<_>>();
        dedup_raw_entries(&raw, session_id, workspace_id, "event_time").map_err(anyhow::Error::msg)
    }

    /// Upper bound on one candidate fetch; exact filtering can shorten a
    /// page, so the loop keeps fetching until `limit` matches or the scan is
    /// exhausted.
    const HISTORY_CANDIDATE_PAGE: i64 = 64;

    /// Direct logical-record history search.
    ///
    /// Two invariants define the semantics:
    ///
    /// - **One row per logical entry, decided before it counts.** Append mode
    ///   keeps every superseded physical version of a `(workspace, session,
    ///   seq)`, and an idempotent retry can leave several rows at the SAME
    ///   maximum `event_time`. Every row that would be RETURNED is first
    ///   resolved against its own group with the load path's rule
    ///   ([`dedup_raw_located`] via [`Self::resolve_logical_entry`]): identical
    ///   payloads at the newest timestamp fold into one entry, divergent ones are
    ///   an error (fail closed), older versions are dropped. Only a confirmed
    ///   winner is counted toward `limit`, and a logical key is emitted at most
    ///   ONCE per page (a retried row resolves to the same winner, so counting
    ///   it twice would spend `limit+1` on one entry and invent a `next_cursor`).
    ///   A superseded version that happens to match can therefore neither
    ///   duplicate an entry nor cost an extra empty page.
    ///   The resolution is per candidate row on purpose: folding in SQL
    ///   (`NOT EXISTS`/`DISTINCT ON` over the whole scope) cost 2x on the first
    ///   page, and folding only inside the keyset window is WRONG for a group
    ///   that straddles the cursor (it would crown the older version).
    /// - **Candidates are a superset, never a subset.** For EACH term the
    ///   predicate is that term's JSON-escaped longest non-empty line PLUS the
    ///   fixed `\uXXXX` / `\/` patterns, so a payload written as
    ///   `"\u0041BC"` is still a candidate for the needle `ABC`; the per-term
    ///   clauses are joined by the request's AND/OR rule, and Rust then keeps
    ///   exactly [`crate::tools::history::terms_match`] matches over
    ///   [`crate::tools::history::searchable_content`]. With
    ///   [`HistoryQuery::main_sessions_only`] subagent transcripts are dropped
    ///   in SQL as well.
    ///
    /// Paging is keyset-only on `(event_time, workspace_id, session_id, seq)`,
    /// in both session and session-less scope: a continuation never re-walks the
    /// rows it already returned (no `OFFSET`). "No repeat, no skip" holds for a
    /// FIXED SNAPSHOT: a concurrent append between two pages can still land a
    /// newer version of an entry behind the cursor. One scan is bounded by
    /// [`HISTORY_SCAN_MAX_ROWS`]; hitting that bound is
    /// [`HistoryWindowExhausted`], never a short page. Malformed payloads stay
    /// unsearchable; the exact-seq read path keeps its decode error.
    pub async fn query_history(&self, query: &HistoryQuery) -> Result<Vec<HistoryEntry>> {
        let workspace = query.workspace_id.as_deref();
        let session = query.session_id.as_deref();
        let limit = query.limit as i64;
        if let (Some(session), Some(seq)) = (session, query.exact_seq) {
            // Exact logical lookup: `seq` is part of the SQL, so this can never
            // return a different entry. `DISTINCT ON (workspace_id)` picks the
            // NEWEST physical version of the entry in each workspace BEFORE any
            // row is decoded or counted, so (a) no number of superseded versions
            // can hide a second workspace from the two-row ambiguity window, and
            // (b) a stale bad payload in an older version can never mask the
            // good winner. With `workspace_id = None` the caller gets one winner
            // per matching workspace and reports the ambiguity itself.
            let rows = self
                .client
                .query(
                    "SELECT DISTINCT ON (workspace_id) workspace_id,session_id,seq,event_time,payload \
                     FROM session_entries \
                     WHERE ($1::string IS NULL OR workspace_id=$1::string) AND session_id=$2::string AND seq=$3::bigint \
                     ORDER BY workspace_id ASC, event_time DESC LIMIT $4::bigint",
                    &[&workspace, &session, &seq, &limit.max(1)],
                )
                .await
                .context("cannot query session history")?;
            // Fold each selected winner through the SAME rule the search path
            // uses: a retry that left identical rows at the winner's timestamp
            // folds into one entry, and DIVERGENT rows there fail closed instead
            // of silently keeping whichever one `DISTINCT ON` happened to pick.
            let mut out = Vec::with_capacity(rows.len());
            for row in &rows {
                let workspace_id: String = row.get("workspace_id");
                let session_id: String = row.get("session_id");
                let seq: i64 = row.get("seq");
                let event_time: chrono::NaiveDateTime = row.get("event_time");
                match self
                    .resolve_logical_entry(&workspace_id, &session_id, seq, event_time)
                    .await?
                {
                    Some(entry) => out.push(HistoryEntry {
                        workspace_id,
                        session_id,
                        seq,
                        event_time: Some(event_time),
                        entry,
                    }),
                    // Unreachable in practice (the row IS the newest version);
                    // keep the row's own decode error surface if it ever is not.
                    None => out.push(decode_history_row(row)?),
                }
            }
            return Ok(out);
        }
        let needle = query.terms.as_slice();
        // One fixed candidate PER TERM: the JSON-escaped longest non-empty
        // needle line occurs in every canonically written exact match's raw
        // payload, even when a real newline joins two fields (each side keeps
        // its own line). An all-newline needle has no line, stays a full scan,
        // and Rust decides exactly.
        let candidates = needle
            .iter()
            .map(|needle| {
                let longest = needle
                    .split('\n')
                    .filter(|line| !line.is_empty())
                    .max_by_key(|line| line.len())
                    .unwrap_or("");
                let escaped = serde_json::to_string(longest).expect("a string always serializes");
                escaped[1..escaped.len() - 1].to_owned()
            })
            .collect::<Vec<_>>();
        // Candidate pages stay bounded (Rust filters them); a plain list keeps
        // its single fetch because every row is a result.
        let page = if needle.is_empty() {
            limit.max(1)
        } else {
            Self::HISTORY_CANDIDATE_PAGE
        };
        let predicate = history_candidate_predicate(needle, query.match_all);
        // Parameter numbering follows the term count: `$1` workspace, `$2`
        // session, `$3..` one candidate per term, then the keyset cursor (up to
        // four), and the page size.
        let after = needle.len() + 3;
        let (after_time_at, after_workspace_at, after_session_at) = (after, after + 1, after + 2);
        let after_seq_at = after + 3;
        let page_at = after + 4;
        // Main-session filtering is a CONSTANT predicate (no bound value), so it
        // never moves a `$k` placeholder: terms and the keyset cursor keep their
        // numbering whether or not subagent transcripts are in scope.
        let main_only =
            crate::session_store::main_session_filter("e.session_id", query.main_sessions_only);
        // One keyset SQL for both scopes: the `(event_time, workspace_id,
        // session_id, seq)` order is the page order, and every row that would
        // be returned is then checked against a newer version of its own
        // `(workspace, session, seq)` (see `is_newest_version`), so the results
        // are logical entries and a page boundary can neither repeat nor skip
        // one.
        let sql = format!(
            r#"SELECT e.workspace_id,e.session_id,e.seq,e.event_time,e.payload FROM session_entries e
WHERE ($1::string IS NULL OR e.workspace_id=$1::string) AND ($2::string IS NULL OR e.session_id=$2::string){main_only}{predicate}
AND (${after_time_at}::timestamp(9) IS NULL
 OR e.event_time<${after_time_at}::timestamp(9)
 OR (e.event_time=${after_time_at}::timestamp(9) AND (e.workspace_id<${after_workspace_at}::string
 OR (e.workspace_id=${after_workspace_at}::string AND (e.session_id<${after_session_at}::string
 OR (e.session_id=${after_session_at}::string AND e.seq<${after_seq_at}::bigint))))))
ORDER BY e.event_time DESC,e.workspace_id DESC,e.session_id DESC,e.seq DESC LIMIT ${page_at}::bigint"#
        );
        let mut out = Vec::new();
        let mut after_time = query.after_event_time;
        let mut after_workspace = query.after.as_ref().map(|entry| entry.0.clone());
        let mut after_session = query.after.as_ref().map(|entry| entry.1.clone());
        let mut after_seq = query.after.as_ref().map(|entry| entry.2);
        let mut scanned = 0usize;
        loop {
            // `Option<&str>` temporaries need a named home before they are
            // borrowed into the parameter list.
            let (after_workspace_ref, after_session_ref) =
                (after_workspace.as_deref(), after_session.as_deref());
            let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
                vec![&workspace, &session];
            params.extend(
                candidates
                    .iter()
                    .map(|candidate| candidate as &(dyn tokio_postgres::types::ToSql + Sync)),
            );
            params.extend([
                &after_time as &(dyn tokio_postgres::types::ToSql + Sync),
                &after_workspace_ref,
                &after_session_ref,
                &after_seq,
                &page,
            ]);
            let rows = self
                .client
                .query(&sql, &params)
                .await
                .context("cannot query session history")?;
            let fetched = rows.len();
            scanned += fetched;
            if let Some(last) = rows.last() {
                // Continue strictly after the last CANDIDATE row (not the last
                // match): a page that filtering made short must still reach the
                // rows after it.
                after_time = Some(last.get("event_time"));
                after_workspace = Some(last.get("workspace_id"));
                after_session = Some(last.get("session_id"));
                after_seq = Some(last.get("seq"));
            }
            for row in rows {
                if out.len() as i64 >= limit {
                    break;
                }
                if !needle.is_empty() {
                    let payload: String = row.get("payload");
                    if !history_payload_matches(&payload, needle, query.match_all) {
                        continue;
                    }
                }
                // Logical-entry semantics: resolve this row's own group FIRST
                // (superseded versions are dropped here, and divergent payloads
                // at the newest timestamp fail closed there), then count it only
                // if this PAGE has not emitted that logical key yet. An
                // idempotent retry leaves several IDENTICAL rows at the same
                // `(workspace, session, seq, event_time)`; each of them resolves
                // to the same winner, so without this guard `limit+1` would be
                // spent twice on one entry and hand out a phantom `next_cursor`.
                // Rows of a tied group are all at the same key, so the keyset
                // keeps the rest of the group behind the cursor on later pages.
                let (row_workspace, row_session, row_seq): (String, String, i64) = (
                    row.get("workspace_id"),
                    row.get("session_id"),
                    row.get("seq"),
                );
                let Some(entry) = self
                    .resolve_logical_entry(
                        &row_workspace,
                        &row_session,
                        row_seq,
                        row.get("event_time"),
                    )
                    .await?
                else {
                    continue;
                };
                if page_already_emits(&out, &row_workspace, &row_session, row_seq) {
                    continue;
                }
                out.push(HistoryEntry {
                    workspace_id: row_workspace,
                    session_id: row_session,
                    seq: row_seq,
                    event_time: Some(row.get("event_time")),
                    entry,
                });
            }
            if fetched < page as usize || out.len() as i64 >= limit {
                break;
            }
            if scanned >= HISTORY_SCAN_MAX_ROWS {
                return Err(anyhow::Error::new(HistoryWindowExhausted { scanned }));
            }
        }
        Ok(out)
    }

    /// Page transcript identities, including transcripts without metadata.
    pub async fn history_session_keys(
        &self,
        workspace_id: Option<&str>,
        session_id: Option<&str>,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<(String, String)>> {
        let mut sql =
            "SELECT DISTINCT workspace_id, session_id FROM session_entries WHERE TRUE".to_owned();
        let mut values = Vec::<String>::new();
        for (column, value) in [("workspace_id", workspace_id), ("session_id", session_id)] {
            if let Some(value) = value {
                values.push(value.to_owned());
                sql.push_str(&format!(" AND {column} = ${}", values.len()));
            }
        }
        if let Some((workspace, session)) = after {
            let w = values.len() + 1;
            let s = w + 1;
            values.extend([workspace.to_owned(), session.to_owned()]);
            sql.push_str(&format!(
                " AND (workspace_id > ${w} OR (workspace_id = ${w} AND session_id > ${s}))"
            ));
        }
        // The only interpolated value is an internal integer bound, never text.
        sql.push_str(&format!(
            " ORDER BY workspace_id, session_id LIMIT {}",
            limit.min(100)
        ));
        let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = values
            .iter()
            .map(|value| value as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = self
            .client
            .query(&sql, &params)
            .await
            .context("cannot enumerate session history")?;
        Ok(rows
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect())
    }

    /// Load every entry paired with its EXACT physical located key
    /// (`seq` + winning `event_time` + payload hash), deduplicated and
    /// ordered exactly like [`Self::load_with_seq`]. The located key pins
    /// the winning physical row: GreptimeDB's append mode keeps older
    /// same-seq rows, and a receipt issued against `(seq, event_time)`
    /// reads exactly that physical version — a same-seq later write never
    /// retargets it (`read_field` re-checks the payload hash too).
    pub async fn load_located(&self) -> Result<Vec<(EntryLocation, SessionEntry)>> {
        let rows = self
            .client
            .query(
                "SELECT seq, event_time, payload FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 \
                 ORDER BY event_time ASC, seq ASC",
                &[&self.workspace_id, &self.session_id],
            )
            .await
            .context("cannot load session entries")?;

        let raw: Vec<(i64, chrono::NaiveDateTime, String)> = rows
            .iter()
            .map(|r| {
                let seq: i64 = r.get("seq");
                let et: chrono::NaiveDateTime = r.get("event_time");
                let p: String = r.get("payload");
                (seq, et, p)
            })
            .collect();

        let fingerprint = workspace_id_fingerprint(&self.workspace_id);
        let located = dedup_raw_located(&raw, &self.session_id, &self.workspace_id, "event_time")
            .map_err(anyhow::Error::msg)?
            .into_iter()
            .map(|(seq, event_time, entry, raw_payload)| {
                let location = EntryLocation {
                    backend: "greptime",
                    fingerprint: fingerprint.clone(),
                    backend_fp: self.backend_fp.clone(),
                    session: self.session_id.clone(),
                    key: LocatedKey::Greptime {
                        seq,
                        event_time_us: datetime_to_us(event_time),
                    },
                    // Hash the EXACT winning raw payload bytes (the
                    // persisted `payload` string) — the same bytes
                    // `read_field` re-hashes, so a whitespace/key-order
                    // variant can never desync a receipt.
                    entry_hash: entry_payload_hash(&raw_payload),
                };
                Ok((location, entry))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(located)
    }

    /// Direct current-session read by logical seq, selecting the newest row.
    pub async fn read_field_direct(
        &self,
        seq: i64,
        field: crate::output_receipt::FieldId,
    ) -> Result<Vec<u8>> {
        let rows = self.client.query(
            "SELECT payload FROM session_entries WHERE workspace_id = $1 AND session_id = $2 AND seq = $3 ORDER BY event_time DESC LIMIT 1",
            &[&self.workspace_id, &self.session_id, &seq],
        ).await.context("cannot read entry")?;
        let payload: String = rows
            .first()
            .ok_or_else(|| anyhow::anyhow!("entry not found"))?
            .get("payload");
        let entry: SessionEntry = serde_json::from_str(&payload).context("cannot decode entry")?;
        field_bytes(&entry, field).ok_or_else(|| anyhow::anyhow!("entry does not carry that field"))
    }

    /// Exact-version field read: verify the receipt binding against this
    /// store (backend kind, workspace fingerprint, backend-instance
    /// fingerprint, session), SELECT every physical row at the pinned
    /// `seq` + `event_time` (never latest-wins — append mode keeps every
    /// physical row, and identical idempotent-retry duplicates may share
    /// the exact key), select the row whose payload hash matches the
    /// receipt's signed hash (identical duplicates fold), and reject
    /// divergent rows / no match. Re-checks the entry hash, extracts the
    /// field, and rejects total-size drift.
    pub async fn read_field(&self, verified: &VerifiedRef) -> Result<Vec<u8>> {
        let location = &verified.location;
        validate_location_for_store(
            location,
            "greptime",
            &self.workspace_id,
            &self.session_id,
            &self.backend_fp,
        )
        .map_err(anyhow::Error::msg)?;
        let LocatedKey::Greptime { seq, event_time_us } = location.key else {
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                "receipt key shape does not match the greptime backend",
            )
            .into());
        };
        let rows = self
            .client
            .query(
                "SELECT payload FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 AND seq = $3 AND event_time = $4",
                &[
                    &self.workspace_id,
                    &self.session_id,
                    &seq,
                    &us_to_datetime(event_time_us),
                ],
            )
            .await
            .context("cannot read pinned entry")?;
        // Fold identical duplicates at the pinned key and select the row
        // matching the receipt's signed entry hash. `query_opt` would pick
        // an ARBITRARY row: with an identical-payload idempotent retry at
        // the same microsecond any row is correct, but a divergent row at
        // the same key must not be able to shadow the signed one (or be
        // silently served).
        let mut signed: Option<String> = None;
        let mut saw_divergent = false;
        for row in &rows {
            let payload: String = row.get("payload");
            if entry_payload_hash(&payload) == location.entry_hash {
                signed = Some(payload);
            } else {
                saw_divergent = true;
            }
        }
        let Some(payload) = signed else {
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                format!(
                    "entry not found at pinned location (seq {seq}, event_time_us {event_time_us}) \
                     or its payload changed since the receipt was issued"
                ),
            )
            .into());
        };
        if saw_divergent {
            // The signed row exists, but so does a DIVERGENT row at the
            // exact same key — a foreign writer collided on the same
            // (seq, event_time). Serving the signed row would hide the
            // ambiguity; fail closed instead.
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                format!(
                    "pinned location (seq {seq}, event_time_us {event_time_us}) has divergent \
                     physical duplicates; refusing to read an ambiguous entry"
                ),
            )
            .into());
        }
        let entry: SessionEntry = serde_json::from_str(&payload).map_err(|error| {
            ReceiptError::new(
                ReceiptErrorKind::Integrity,
                format!("cannot decode pinned entry: {error}"),
            )
        })?;
        let bytes = field_bytes(&entry, verified.field).ok_or_else(|| {
            ReceiptError::new(
                ReceiptErrorKind::Integrity,
                "pinned entry no longer carries the receipt's field",
            )
        })?;
        if bytes.len() != verified.total {
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                format!(
                    "field size changed since the receipt was issued ({} != {})",
                    bytes.len(),
                    verified.total
                ),
            )
            .into());
        }
        Ok(bytes)
    }

    /// Load only the newest compaction segment: the last `Compaction` entry
    /// and everything after it. This is the segment the agent context
    /// actually needs on resume (`Agent::context` sends only the last
    /// compaction's summary + retained + everything after it), so loading
    /// just this slice keeps startup cheap on very long sessions.
    ///
    /// Segment boundary semantics (shared with [`Self::load_older`]):
    ///
    /// - head = `[last_comp, ∞)` — the last compaction row rides with its
    ///   following segment;
    /// - `load_older(before)` = `[prev_comp, before)` — the compaction row
    ///   that opens a segment rides with that segment;
    /// - the oldest segment = `[0, before)` and `load_older` returns `None`
    ///   as its cursor, meaning nothing older exists.
    ///
    /// Every row is loaded exactly once across the head + older chain.
    ///
    /// When the session has no compaction entries at all, the whole session
    /// is a single head segment and the full [`Self::load`] result is
    /// returned (behavior identical to the pre-segmentation load).
    pub async fn load_head(&self) -> Result<Vec<SessionEntry>> {
        let row = self
            .client
            .query_opt(
                "SELECT MAX(seq) AS max_seq FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 AND entry_kind = 'compaction'",
                &[&self.workspace_id, &self.session_id],
            )
            .await
            .context("cannot query last compaction seq")?;
        let last_comp: Option<i64> = row.and_then(|r| r.get("max_seq"));
        let Some(last_comp) = last_comp else {
            return self.load().await;
        };

        let rows = self
            .client
            .query(
                "SELECT seq, event_time, payload FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 AND seq >= $3 \
                 ORDER BY event_time ASC, seq ASC",
                &[&self.workspace_id, &self.session_id, &last_comp],
            )
            .await
            .context("cannot load head segment")?;
        let raw: Vec<(i64, chrono::NaiveDateTime, String)> = rows
            .iter()
            .map(|r| {
                let seq: i64 = r.get("seq");
                let et: chrono::NaiveDateTime = r.get("event_time");
                let p: String = r.get("payload");
                (seq, et, p)
            })
            .collect();

        dedup_raw_entries(&raw, &self.session_id, &self.workspace_id, "event_time")
            .map_err(anyhow::Error::msg)
            .map(|v| v.into_iter().map(|(_, e)| e).collect())
    }

    /// The backend seq of the newest compaction entry — the first seq of
    /// the head segment returned by [`Self::load_head`]. `None` when the
    /// session has no compaction at all, i.e. the whole session is one
    /// head segment and there is nothing older to load. The TUI uses this
    /// to seed the first [`Self::load_older`] call:
    /// `load_older(head_seq)` fetches the segment immediately before the
    /// head.
    pub async fn head_seq(&self) -> Result<Option<i64>> {
        let row = self
            .client
            .query_opt(
                "SELECT MAX(seq) AS max_seq FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 AND entry_kind = 'compaction'",
                &[&self.workspace_id, &self.session_id],
            )
            .await
            .context("cannot query last compaction seq")?;
        Ok(row.and_then(|r| r.get("max_seq")))
    }

    /// Load the compaction segment immediately older than `before_seq`:
    /// seq ∈ `[prev_comp, before)` where `prev_comp` is the newest
    /// compaction with `seq < before_seq`. The compaction row that opens
    /// the segment rides with it.
    ///
    /// `limit` enables fixed-size intra-segment paging: when `Some(n)`, the
    /// `n` physical rows closest to `before_seq` (the segment's tail, i.e.
    /// the newest of the segment) are returned instead of the whole segment,
    /// and the cursor is the seq of the oldest row in the page — feed it
    /// back as the next `before_seq` to fetch the next older page *within
    /// the same segment*. Rust best-effort deduplication may leave fewer
    /// logical entries than `n`. This keeps the wire size bounded (~`limit` rows)
    /// on very long sessions instead of shipping a whole compaction segment
    /// (potentially hundreds of entries) per request. `n == 0` is treated
    /// as "no limit" (whole segment).
    ///
    /// Returns `(entries, cursor)` where:
    ///
    /// - `limit = None`: `cursor` is `Some(prev_comp)` when an older
    ///   segment exists (pass it as the next `before_seq`) and `None` when
    ///   this is the oldest segment (`[0, before)` — the full remaining
    ///   history was returned and nothing older exists).
    /// - `limit = Some(n)`: `cursor` is `Some(oldest page seq)` to continue
    ///   paging. When a page reaches the segment's opening compaction row
    ///   (`prev_comp`) the cursor is `Some(prev_comp)` — the next call
    ///   crosses into the older segment, exactly like the `limit = None`
    ///   chain. The cursor is `None` only when the page reaches seq `0` /
    ///   the oldest segment: nothing older exists.
    ///
    /// So the cursor contract is identical with or without a limit:
    /// `next_before_seq = null` ⇔ no older entries exist, and every row is
    /// loaded exactly once across the head + older chain.
    ///
    /// Segment boundary semantics (shared with [`Self::load_head`]):
    ///
    /// - head = `[last_comp, ∞)`;
    /// - `load_older(before)` = `[prev_comp, before)`;
    /// - the oldest segment = `[0, before)`.
    ///
    /// `limit` counts physical rows, not distinct seqs. Paging uses
    /// `seq >= start AND seq < before_seq ORDER BY seq DESC, event_time DESC
    /// LIMIT n` (the tail of the segment) and reverses the page to ascending
    /// order. Rust then performs best-effort deduplication among the rows
    /// present in that page. Same-seq retries can therefore reduce the
    /// displayed logical entries below `n`; if a page boundary cuts a retry
    /// group, later rows for that seq may be skipped by the seq cursor. This
    /// is acceptable because they represent the same logical entry. The
    /// paged path makes no cross-page exhaustive divergent-tie guarantee.
    /// The newest `goal_updated` row at or below `seq` (the fork cut), as a
    /// decoded [`crate::agent::SessionEntry`]. One bounded row, never the
    /// transcript: a fork must resolve the goal that applies AT ITS CUT, and a
    /// `GoalUpdated` is never embedded in a compaction summary.
    pub async fn latest_goal_before(&self, seq: i64) -> Result<Option<crate::agent::SessionEntry>> {
        let row = self
            .client
            .query_opt(
                "SELECT payload FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 \
                 AND entry_kind = 'goal_updated' AND seq <= $3 \
                 ORDER BY seq DESC, event_time DESC LIMIT 1",
                &[&self.workspace_id, &self.session_id, &seq],
            )
            .await
            .context("cannot query the fork cut goal")?;
        let Some(row) = row else {
            return Ok(None);
        };
        let payload: String = row.get("payload");
        let entry = serde_json::from_str::<crate::agent::SessionEntry>(&payload)
            .context("cannot decode the fork cut goal")?;
        Ok(Some(entry))
    }

    pub async fn load_older_located(
        &self,
        before_seq: i64,
        limit: Option<usize>,
    ) -> Result<(Vec<(EntryLocation, SessionEntry)>, Option<i64>)> {
        let row = self
            .client
            .query_opt(
                "SELECT MAX(seq) AS max_seq FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 \
                 AND entry_kind = 'compaction' AND seq < $3",
                &[&self.workspace_id, &self.session_id, &before_seq],
            )
            .await
            .context("cannot query previous compaction seq")?;
        let prev_comp: Option<i64> = row.and_then(|r| r.get("max_seq"));
        let page = limit.filter(|&n| n > 0);

        let mut raw: Vec<(i64, chrono::NaiveDateTime, String)> = match prev_comp {
            // Middle segment: [prev_comp, before).
            Some(prev) => {
                let rows = if let Some(n) = page {
                    self.client
                        .query(
                            "SELECT seq, event_time, payload \
                             FROM session_entries \
                             WHERE workspace_id = $1 AND session_id = $2 \
                             AND seq >= $3 AND seq < $4 \
                             ORDER BY seq DESC, event_time DESC LIMIT $5",
                            &[
                                &self.workspace_id,
                                &self.session_id,
                                &prev,
                                &before_seq,
                                &(n as i64),
                            ],
                        )
                        .await
                        .context("cannot load middle segment page")?
                } else {
                    self.client
                        .query(
                            "SELECT seq, event_time, payload FROM session_entries \
                             WHERE workspace_id = $1 AND session_id = $2 \
                             AND seq >= $3 AND seq < $4 \
                             ORDER BY event_time ASC, seq ASC",
                            &[&self.workspace_id, &self.session_id, &prev, &before_seq],
                        )
                        .await
                        .context("cannot load middle segment")?
                };
                rows.iter()
                    .map(|r| {
                        let seq: i64 = r.get("seq");
                        let et: chrono::NaiveDateTime = r.get("event_time");
                        let p: String = r.get("payload");
                        (seq, et, p)
                    })
                    .collect()
            }
            // Oldest segment: [0, before). Nothing older follows.
            None => {
                let rows = if let Some(n) = page {
                    self.client
                        .query(
                            "SELECT seq, event_time, payload \
                             FROM session_entries \
                             WHERE workspace_id = $1 AND session_id = $2 AND seq < $3 \
                             ORDER BY seq DESC, event_time DESC LIMIT $4",
                            &[
                                &self.workspace_id,
                                &self.session_id,
                                &before_seq,
                                &(n as i64),
                            ],
                        )
                        .await
                        .context("cannot load oldest segment page")?
                } else {
                    self.client
                        .query(
                            "SELECT seq, event_time, payload FROM session_entries \
                             WHERE workspace_id = $1 AND session_id = $2 AND seq < $3 \
                             ORDER BY event_time ASC, seq ASC",
                            &[&self.workspace_id, &self.session_id, &before_seq],
                        )
                        .await
                        .context("cannot load oldest segment")?
                };
                rows.iter()
                    .map(|r| {
                        let seq: i64 = r.get("seq");
                        let et: chrono::NaiveDateTime = r.get("event_time");
                        let p: String = r.get("payload");
                        (seq, et, p)
                    })
                    .collect()
            }
        };

        // Paged fetch: rows came back newest-first (ORDER BY seq DESC);
        // flip to ascending and derive the next cursor = the oldest seq of
        // the page. `Some(seq)` keeps paging (within the segment, or across
        // the segment boundary when seq == prev_comp); `None` only when the
        // page reaches seq 0 — the true start of the session.
        let cursor = if page.is_some() {
            let oldest = raw.last().map(|(seq, _, _)| *seq).filter(|&seq| seq > 0);
            raw.reverse();
            oldest
        } else {
            prev_comp
        };

        let fingerprint = workspace_id_fingerprint(&self.workspace_id);
        let rows = dedup_raw_located(&raw, &self.session_id, &self.workspace_id, "event_time")
            .map_err(anyhow::Error::msg)?
            .into_iter()
            .map(|(seq, event_time, entry, raw_payload)| {
                let location = EntryLocation {
                    backend: "greptime",
                    fingerprint: fingerprint.clone(),
                    backend_fp: self.backend_fp.clone(),
                    session: self.session_id.clone(),
                    key: LocatedKey::Greptime {
                        seq,
                        event_time_us: datetime_to_us(event_time),
                    },
                    entry_hash: entry_payload_hash(&raw_payload),
                };
                (location, entry)
            })
            .collect();
        Ok((rows, cursor))
    }

    /// Whether this session's LOGICAL rows include a `ForkedFrom` marker at
    /// ANY position — the origin probe behind the subagent `.git` guard.
    ///
    /// Only a `forked_from` row can make a session a fork, so the candidate
    /// keys are the session's DISTINCT marker `seq`s (a session stores a
    /// single-digit number of them), and EVERY candidate is judged — never just
    /// the first, so a marker whose own `seq` was overwritten cannot hide
    /// another one that survived. For each candidate seq, every physical
    /// version is folded by the load path's own winner rule
    /// ([`dedup_raw_entries`], max `event_time` per seq, with divergent ties
    /// failing closed) — the same fold [`Self::load_first`] uses: this table
    /// keeps every same-seq row, so an obsolete marker version must not answer
    /// for its seq once a newer version superseded it.
    ///
    /// Never a transcript load, and independent of where (or whether) the
    /// session compacted.
    pub async fn has_fork_marker(&self) -> Result<bool> {
        let candidates = self
            .client
            .query(
                "SELECT DISTINCT seq FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 AND entry_kind = 'forked_from' \
                 ORDER BY seq ASC",
                &[&self.workspace_id, &self.session_id],
            )
            .await
            .context("cannot query the fork marker")?;
        for row in candidates {
            let seq = row.get::<_, i64>("seq");
            let rows = self
                .client
                .query(
                    "SELECT seq, event_time, payload FROM session_entries \
                     WHERE workspace_id = $1 AND session_id = $2 AND seq = $3",
                    &[&self.workspace_id, &self.session_id, &seq],
                )
                .await
                .context("cannot query the fork marker")?;
            let raw: Vec<(i64, chrono::NaiveDateTime, String)> = rows
                .iter()
                .map(|row| {
                    (
                        row.get::<_, i64>("seq"),
                        row.get::<_, chrono::NaiveDateTime>("event_time"),
                        row.get::<_, String>("payload"),
                    )
                })
                .collect();
            let winners =
                dedup_raw_entries(&raw, &self.session_id, &self.workspace_id, "event_time")
                    .map_err(anyhow::Error::msg)?;
            if winners
                .iter()
                .any(|(_, entry)| matches!(entry, SessionEntry::ForkedFrom { .. }))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The first `n` LOGICAL stored entries (oldest first) — a BOUNDED probe
    /// for the zero-copy fork marker.
    ///
    /// Canonical key selection first: the first `n` logical keys
    /// `(seq, MAX(event_time))` over the WHOLE session, ordered by
    /// `MAX(event_time) ASC, seq ASC, LIMIT n`. That aggregates keys only — no
    /// payloads, no numeric `seq` cutoff — so the probe stays bounded however
    /// long the transcript is, sparse sequences (a child can store its
    /// `GoalUpdated` at seq 0 and its `ForkedFrom` at seq 10) are ordered
    /// correctly, and a page-local fold can never let an obsolete version win.
    ///
    /// The winning payloads are then fetched with EVERY physical version of
    /// each selected key, so the shared [`dedup_raw_entries`] winner fold sees
    /// complete tie groups and divergent same-key ties still fail closed. A
    /// shortfall (a selected key without exactly one logical winner) is an
    /// error, never a partial result the caller could read as "no marker".
    pub async fn load_first(&self, n: usize) -> Result<Vec<SessionEntry>> {
        if n == 0 {
            return Ok(Vec::new());
        }
        // 1. Canonical keys: winning event_time per seq, oldest first.
        let keys = self
            .client
            .query(
                "SELECT seq, MAX(event_time) AS me FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 \
                 GROUP BY seq ORDER BY me ASC, seq ASC LIMIT $3",
                &[&self.workspace_id, &self.session_id, &(n as i64)],
            )
            .await
            .context("cannot select the oldest entry keys")?;
        let seqs: Vec<i64> = keys.iter().map(|row| row.get("seq")).collect();
        if seqs.is_empty() {
            return Ok(Vec::new());
        }
        // 2. Every physical version of those keys, so the tie check is
        //    complete (Greptime keeps every same-seq row).
        let mut raw: Vec<(i64, chrono::NaiveDateTime, String)> = Vec::new();
        for seq in &seqs {
            let rows = self
                .client
                .query(
                    "SELECT seq, event_time, payload FROM session_entries \
                     WHERE workspace_id = $1 AND session_id = $2 AND seq = $3",
                    &[&self.workspace_id, &self.session_id, seq],
                )
                .await
                .context("cannot load oldest entries")?;
            raw.extend(rows.iter().map(|r| {
                let seq: i64 = r.get("seq");
                let et: chrono::NaiveDateTime = r.get("event_time");
                let payload: String = r.get("payload");
                (seq, et, payload)
            }));
        }
        // 3. Shared winner fold: max event_time per seq wins, divergent ties
        //    fail closed.
        let mut entries =
            dedup_raw_entries(&raw, &self.session_id, &self.workspace_id, "event_time")
                .map_err(anyhow::Error::msg)?;
        entries.truncate(n);
        anyhow::ensure!(
            entries.len() == seqs.len(),
            "cannot resolve the oldest {} logical entries of session {}: {} winning keys \
             yielded {} logical rows",
            n,
            self.session_id,
            seqs.len(),
            entries.len()
        );
        Ok(entries.into_iter().map(|(_, entry)| entry).collect())
    }

    /// Load the selected bounded segment without physical locations.
    pub async fn load_older(
        &self,
        before_seq: i64,
        limit: Option<usize>,
    ) -> Result<(Vec<SessionEntry>, Option<i64>)> {
        self.load_older_located(before_seq, limit)
            .await
            .map(|(rows, cursor)| (rows.into_iter().map(|(_, entry)| entry).collect(), cursor))
    }

    /// Load the oldest compaction segment: everything before the first
    /// `Compaction` entry — seq ∈ `[0, first_comp)`. The oldest segment
    /// never contains a compaction row itself.
    ///
    /// Returns `(entries, cursor)` where `cursor` is `Some(first_comp_seq)`
    /// when the session has compaction entries — pass it as the first
    /// `after_seq` to [`Self::load_newer`] — and `None` when the session
    /// has no compaction at all (the whole session is a single head
    /// segment, already loaded by [`Self::load_head`], and there is
    /// nothing older or in between to load).
    ///
    /// Segment boundary semantics (shared with [`Self::load_head`],
    /// [`Self::load_older`] and [`Self::load_newer`]):
    ///
    /// - oldest = `[0, first_comp)`;
    /// - `load_newer(after)` = `[after, next_comp)` — the compaction row
    ///   that opens a segment rides with that segment;
    /// - head = `[last_comp, ∞)` (loaded by [`Self::load_head`];
    ///   `load_newer` never returns the head segment).
    ///
    /// Every row is loaded exactly once across the oldest + newer + head
    /// chain.
    pub async fn load_oldest(&self) -> Result<(Vec<SessionEntry>, Option<i64>)> {
        let row = self
            .client
            .query_opt(
                "SELECT MIN(seq) AS min_seq FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 AND entry_kind = 'compaction'",
                &[&self.workspace_id, &self.session_id],
            )
            .await
            .context("cannot query first compaction seq")?;
        let first_comp: Option<i64> = row.and_then(|r| r.get("min_seq"));
        let Some(first_comp) = first_comp else {
            // No compaction at all: the head segment covers the whole
            // session, so there is nothing older to load.
            return Ok((Vec::new(), None));
        };

        let rows = self
            .client
            .query(
                "SELECT seq, event_time, payload FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 AND seq < $3 \
                 ORDER BY event_time ASC, seq ASC",
                &[&self.workspace_id, &self.session_id, &first_comp],
            )
            .await
            .context("cannot load oldest segment")?;
        let raw: Vec<(i64, chrono::NaiveDateTime, String)> = rows
            .iter()
            .map(|r| {
                let seq: i64 = r.get("seq");
                let et: chrono::NaiveDateTime = r.get("event_time");
                let p: String = r.get("payload");
                (seq, et, p)
            })
            .collect();

        let entries = dedup_raw_entries(&raw, &self.session_id, &self.workspace_id, "event_time")
            .map_err(anyhow::Error::msg)?
            .into_iter()
            .map(|(_, e)| e)
            .collect();
        Ok((entries, Some(first_comp)))
    }

    /// Load the compaction segment immediately newer than `after_seq`:
    /// seq ∈ `[after, next_comp)` where `next_comp` is the oldest
    /// compaction with `seq > after_seq`. The compaction row at
    /// `after_seq` rides with the returned segment (a segment opens with
    /// its compaction).
    ///
    /// Returns `(entries, cursor)` where `cursor` is `Some(next_comp)`
    /// when another middle segment exists (pass it as the next
    /// `after_seq`) and `None` when no compaction follows `after_seq` —
    /// the head segment (`[last_comp, ∞)`, loaded by [`Self::load_head`])
    /// has been reached and there is nothing new to fetch. `load_newer`
    /// never returns the head segment itself; the caller already holds it.
    ///
    /// Cursor chain: [`Self::load_oldest`] returns the first compaction
    /// seq; feeding it here walks the middle segments forward (first →
    /// next → … → last), ending with `None` right before the head.
    pub async fn load_newer(&self, after_seq: i64) -> Result<(Vec<SessionEntry>, Option<i64>)> {
        let row = self
            .client
            .query_opt(
                "SELECT MIN(seq) AS min_seq FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 \
                 AND entry_kind = 'compaction' AND seq > $3",
                &[&self.workspace_id, &self.session_id, &after_seq],
            )
            .await
            .context("cannot query next compaction seq")?;
        let next_comp: Option<i64> = row.and_then(|r| r.get("min_seq"));

        let raw: Vec<(i64, chrono::NaiveDateTime, String)> = match next_comp {
            // Middle segment: [after, next_comp).
            Some(next) => {
                let rows = self
                    .client
                    .query(
                        "SELECT seq, event_time, payload FROM session_entries \
                         WHERE workspace_id = $1 AND session_id = $2 \
                         AND seq >= $3 AND seq < $4 \
                         ORDER BY event_time ASC, seq ASC",
                        &[&self.workspace_id, &self.session_id, &after_seq, &next],
                    )
                    .await
                    .context("cannot load middle segment")?;
                rows.iter()
                    .map(|r| {
                        let seq: i64 = r.get("seq");
                        let et: chrono::NaiveDateTime = r.get("event_time");
                        let p: String = r.get("payload");
                        (seq, et, p)
                    })
                    .collect()
            }
            // Nothing newer: the caller already holds the head segment.
            None => Vec::new(),
        };

        let entries = dedup_raw_entries(&raw, &self.session_id, &self.workspace_id, "event_time")
            .map_err(anyhow::Error::msg)?
            .into_iter()
            .map(|(_, e)| e)
            .collect();
        Ok((entries, next_comp))
    }

    /// Append new entries, returning the exact physical located key of
    /// every appended entry (`seq` + `event_time`, pinned at INSERT time;
    /// GreptimeDB's append mode keeps every physical row, so a receipt
    /// against the returned key always reads exactly this version).
    ///
    /// GreptimeDB's pg-wire does not support transactions, so atomicity
    /// is per statement: a single multi-row INSERT either commits all N rows
    /// or commits zero. Serialization happens before any DB write.
    ///
    /// Chunking: tokio-postgres / pg-wire allows at most 65535 bound
    /// parameters. With 7 params per row, max row count is 65535/7 = 9362.
    /// We use 9000 to leave headroom. >9000-entry appends can partially
    /// commit across chunks; acceptable, turns are far smaller.
    ///
    /// `next_seq` is computed once before any chunk loop. On failure
    /// `next_seq` is unchanged, so retries of the same slice reuse the same
    /// seq range. Identical-payload duplicates from a fully-committed-then-retried
    /// batch are folded by the read path, and the returned located keys stay
    /// exact on that idempotent-retry path (they are re-read from the
    /// committed rows, never freshly generated).
    ///
    /// **Concurrent-write detection (best-effort, fail-closed)**: before
    /// any DB write the current DB max seq is re-read (see
    /// [`Self::db_max_seq`]) and compared against our cursor. GreptimeDB's
    /// pg-wire has NO transactions and NO conditional-write/lease
    /// mechanism, so the pre-check cannot be atomic with the INSERT — a
    /// foreign writer can still race the window. This backend therefore
    /// VERIFIES AFTER committing: every committed row in the written range
    /// is re-read and must still be the physical winner for its seq
    /// (latest `event_time`, identical duplicates folded). If a foreign
    /// writer superseded or diverged any row, the append FAILS CLOSED with
    /// a `concurrent write conflict` error instead of silently
    /// latest-winning or advertising a location that the logical read path
    /// would not pick. This is the strongest guarantee this backend can
    /// provide: the ambiguity is detected and reported, never hidden.
    pub async fn append_located(&self, entries: &[SessionEntry]) -> Result<Vec<EntryLocation>> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let n = entries.len();

        // Validate the complete write range before any DB write.
        // All seqs from base_seq..base_seq+n must be representable as i64
        // and the final cursor must also be in range.
        let base_seq = self.next_seq.load(Ordering::Acquire);
        let n_i64 = i64::try_from(n).context("append count overflowed i64")?;
        let final_cursor = base_seq.checked_add(n_i64).ok_or_else(|| {
            anyhow::anyhow!(
                "seq range overflow: base_seq={base_seq} count={n};                  max seq would exceed i64::MAX"
            )
        })?;

        // Serialize all entries upfront so serialization errors happen
        // before any database write. The event_time pins are generated
        // here too; they become the actual physical values of the INSERTED
        // rows (locations are only built AFTER the commit, from the real
        // physical rows, so a full/partial overlap can never advertise a
        // freshly generated key that was never committed).
        let fingerprint = workspace_id_fingerprint(&self.workspace_id);
        let mut prepped: Vec<(i64, chrono::NaiveDateTime, String, String, bool)> =
            Vec::with_capacity(n);
        for (i, entry) in entries.iter().enumerate() {
            let seq = base_seq + i as i64;
            let payload = serde_json::to_string(entry)
                .with_context(|| format!("cannot serialize entry seq {seq}"))?;
            let kind = entry_kind(entry).to_string();
            let err = is_error(entry);
            let ts = us_to_datetime(next_event_time_us());
            prepped.push((seq, ts, kind, payload, err));
        }

        // Concurrent-write detection: re-read the DB max seq before any
        // write. db_max < base_seq → nothing above our cursor, normal path.
        // db_max >= base_seq → rows already exist in [base_seq, db_max];
        // fold the overlapping part and compare with this batch.
        let db_max = self.db_max_seq().await?;
        if db_max >= base_seq {
            let overlap_hi = db_max.min(final_cursor - 1);
            let overlap_len = (overlap_hi - base_seq + 1) as usize;
            let conflict_seq = self
                .overlap_conflict_seq(&prepped, base_seq, overlap_hi)
                .await?;
            if let Some(seq) = conflict_seq {
                // Best-effort writer hint for the error message: read the
                // latest metadata snapshot's writer from the sessions audit
                // table. The hint is labeled "latest metadata writer"
                // because snapshot timing is not guaranteed to match the
                // conflicting append exactly — two writers could in theory
                // touch within the same nanosecond, and snapshots never
                // overwrite (append-only). In practice, though, the latest
                // writer is almost always the adversary: the losing writer
                // B's touch runs after its own (conflicting) append, so B
                // re-stamps the row with B's identity after A's last
                // snapshot. A failed or empty lookup falls back to the
                // plain message (the `concurrent write conflict` substring
                // is preserved — `friendly_failure` depends on it).
                let writer_hint = self
                    .client
                    .query_opt(
                        "SELECT writer FROM sessions                          WHERE workspace_id = $1 AND session_id = $2                          ORDER BY last_active_at DESC LIMIT 1",
                        &[&self.workspace_id, &self.session_id],
                    )
                    .await
                    .ok()
                    .flatten()
                    .and_then(|row| row.get::<_, Option<String>>("writer"));
                anyhow::bail!(
                    "{}",
                    format_conflict_error(
                        &self.session_id,
                        db_max,
                        base_seq,
                        seq,
                        writer_hint.as_deref(),
                    )
                );
            }
            // The whole overlap matches this batch: it is our own earlier
            // commit (committed-then-errored append whose next_seq never
            // advanced). Treat it as already written — the returned
            // locations are the ACTUAL committed physical rows, re-read
            // from the database (never freshly generated).
            if overlap_len == n {
                let committed = self.read_winning_rows(base_seq, overlap_hi).await?;
                // The DB may have advanced beyond our batch (foreign rows);
                // resume past the true max so we never reuse foreign seqs.
                self.advance_next_seq(db_max.checked_add(1).context(format!(
                    "max_seq overflow advancing next_seq after idempotent retry in session '{}'",
                    self.session_id
                ))?);
                return Ok(committed);
            }
            // Partial overlap: the matching prefix stays committed; insert
            // only the remainder. prepped seqs are base_seq+i, so
            // prepped[overlap_len..] continues contiguously from db_max+1
            // and needs no re-serialization.
            self.insert_prepped(&prepped[overlap_len..]).await?;
            // FAIL-CLOSED post-insert verification: re-read the whole
            // written range and confirm our rows are still the physical
            // winners. A foreign writer that raced the pre-check and
            // committed at our seqs would otherwise leave our advertised
            // locations pointing at rows the logical read path never picks.
            if let Some(seq) = self
                .overlap_conflict_seq(&prepped, base_seq, final_cursor - 1)
                .await?
            {
                anyhow::bail!(
                    "{}",
                    format_conflict_error(&self.session_id, db_max, base_seq, seq, None,)
                );
            }
            // Locations: the accepted prefix comes from the ACTUAL
            // committed rows; the inserted suffix from the exact prepped
            // values (which are the committed physical values).
            let mut committed = self.read_winning_rows(base_seq, overlap_hi).await?;
            committed.extend(prepped_locations(
                &prepped[overlap_len..],
                &fingerprint,
                &self.backend_fp,
                &self.session_id,
            ));
            self.advance_next_seq(final_cursor);
            return Ok(committed);
        }

        self.insert_prepped(&prepped).await?;

        // FAIL-CLOSED post-insert verification (see the partial-overlap
        // path above): our rows must be the physical winners of the whole
        // written range, or the append fails closed.
        if let Some(seq) = self
            .overlap_conflict_seq(&prepped, base_seq, final_cursor - 1)
            .await?
        {
            anyhow::bail!(
                "{}",
                format_conflict_error(&self.session_id, db_max, base_seq, seq, None)
            );
        }

        // Advance next_seq only after all chunks succeed, so a partial
        // failure does not shift sequence numbers on retry.
        self.advance_next_seq(final_cursor);

        // The prepped rows ARE the committed physical rows (no overlap).
        Ok(prepped_locations(
            &prepped,
            &fingerprint,
            &self.backend_fp,
            &self.session_id,
        ))
    }

    /// Append new entries, discarding the located keys (plain-append call
    /// sites that do not issue receipts). See [`Self::append_located`].
    pub async fn append(&self, entries: &[SessionEntry]) -> Result<()> {
        self.append_located(entries).await.map(|_| ())
    }

    /// Insert prepped rows in chunked multi-row INSERTs (see [`Self::append`]
    /// for the chunk-size rationale). Atomicity is per statement: a chunk
    /// either commits all its rows or none.
    async fn insert_prepped(
        &self,
        prepped: &[(i64, chrono::NaiveDateTime, String, String, bool)],
    ) -> Result<()> {
        const CHUNK_SIZE: usize = 9000;
        let wid = &self.workspace_id;
        let sid = &self.session_id;
        for chunk in prepped.chunks(CHUNK_SIZE) {
            let sql = build_multi_row_insert(chunk.len());

            // Flatten params: workspace_id, session_id, seq, ts, kind, payload, is_error per row.
            let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> =
                Vec::with_capacity(chunk.len() * 7);
            for (seq, ts, kind, payload, err) in chunk {
                params.push(Box::new(wid.as_str()));
                params.push(Box::new(sid.as_str()));
                params.push(Box::new(*seq));
                params.push(Box::new(*ts));
                params.push(Box::new(kind.as_str()));
                params.push(Box::new(payload.as_str()));
                params.push(Box::new(*err));
            }

            let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
                .iter()
                .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
                .collect();
            self.client
                .execute(&sql, &param_refs)
                .await
                .context("cannot append chunk to session_entries")?;
        }
        Ok(())
    }

    /// Insert one token-usage row into the `usage_entries` table. `kind`
    /// is one of "regular" | "compact" | "summarizer".
    ///
    /// TRUE relationship to `session_entries`: `seq` is the `session_entries.seq`
    /// of the just-committed assistant / compaction entry this usage belongs
    /// to (the runner threads it from the commit result), so
    /// `usage_entries.seq == session_entries.seq` is an exact equality join
    /// for "regular" and "compact" rows — NOT a best-effort heuristic. The
    /// row's `event_time` stays the strictly monotonic per-process
    /// microsecond clock ([`next_event_time_us`]) for event-time ordering.
    ///
    /// When `seq` is `None` (the "summarizer" kind has no committed
    /// session entry, and callers may defensively pass `None` on backends
    /// without a usable seq), the event-time clock is used as the seq
    /// instead: the row is event-time-ordered but is NOT seq-joinable to
    /// `session_entries`. The primary key `(workspace_id, session_id, seq)`
    /// stays collision-free within one process (see the `CREATE_TABLE_USAGE`
    /// comment).
    ///
    /// `workspace_id`/`session_id` are explicit parameters (not the bound
    /// session's) so the workspace-scoped meta store can record usage for
    /// any session id, and the store facade passes them through.
    pub async fn append_usage(
        &self,
        workspace_id: &str,
        session_id: &str,
        model: &str,
        kind: &str,
        seq: Option<i64>,
        usage: &crate::agent::Usage,
    ) -> Result<()> {
        let seq = seq.unwrap_or_else(next_event_time_us);
        let ts = us_to_datetime(next_event_time_us());
        self.client
            .execute(
                "INSERT INTO usage_entries \
                 (workspace_id, session_id, seq, event_time, model, kind, input_tokens, \
                  output_tokens, cache_hit_tokens, cache_miss_tokens, reasoning_tokens, \
                  finish_reason) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                &[
                    &workspace_id,
                    &session_id,
                    &seq,
                    &ts,
                    &model,
                    &kind,
                    &(usage.input_tokens as i64),
                    &(usage.output_tokens as i64),
                    &usage.cache_hit_tokens.map(|v| v as i64),
                    &usage.cache_miss_tokens.map(|v| v as i64),
                    &usage.reasoning_tokens.map(|v| v as i64),
                    &usage.finish_reason.as_deref(),
                ],
            )
            .await
            .context("cannot insert token usage")?;
        Ok(())
    }

    /// List the most recent finished background tasks for the workspace,
    /// newest first, from `session_entries` rows of
    /// `entry_kind = 'background_completion'` (the authoritative record —
    /// no separate finished-task store). `finished_at` is the row's
    /// `event_time`; `limit` caps the physical rows read (e.g. 100). Rust
    /// best-effort deduplication and fail-closed conflict detection happen
    /// only within that physical-row window, so the result may contain fewer
    /// than `limit` rows and ties outside the window are not inspected. The
    /// payload JSON
    /// deserializes through the same serde shape as `load`, so legacy rows
    /// without the trace fields read back with them `None`.
    pub async fn finished_tasks(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<crate::session_store::FinishedTask>> {
        use crate::session_store::FinishedTask;
        // LIMIT applies to physical rows before the best-effort logical-row
        // fold. A retry or duplicate may consume a slot, and a superseded
        // row may be present in the window; this bounds the expensive query.
        let limit_i64 =
            i64::try_from(limit).context("finished task limit does not fit in BIGINT")?;
        let rows = self
            .client
            .query(
                "SELECT session_id, seq, event_time, payload FROM session_entries \
                 WHERE workspace_id = $1 AND entry_kind = 'background_completion' \
                 ORDER BY event_time DESC, seq DESC LIMIT $2",
                &[&workspace_id, &limit_i64],
            )
            .await
            .context("cannot query finished background tasks")?;
        let raw: Vec<(String, i64, chrono::NaiveDateTime, String)> = rows
            .iter()
            .map(|row| {
                (
                    row.get("session_id"),
                    row.get("seq"),
                    row.get("event_time"),
                    row.get("payload"),
                )
            })
            .collect();
        let deduped = dedup_finished_rows(workspace_id, &raw).map_err(anyhow::Error::msg)?;
        let mut out = Vec::with_capacity(deduped.len());
        for (session_id, seq, event_time, payload) in deduped {
            let entry: crate::agent::SessionEntry = serde_json::from_str(&payload)
                .context("cannot decode finished background task payload")?;
            let crate::agent::SessionEntry::BackgroundCompletion {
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
                ..
            } = entry
            else {
                continue;
            };
            out.push(FinishedTask {
                session_id,
                seq,
                finished_at_us: datetime_to_us(event_time),
                id,
                output: crate::session_store::task_output_preview(&output),
                label,
                started_at_ms,
                duration_ms,
                exit_code,
                signal,
                status,
                kind,
                cancellation_source,
            });
        }
        Ok(out)
    }

    /// Aggregate token usage per (session_id, model, kind) for this
    /// workspace: totals plus the first/last event timestamps (µs since
    /// epoch) of each group, newest activity first.
    pub async fn usage_summary(&self) -> Result<Vec<UsageRow>> {
        let rows = self
            .client
            .query(
                "SELECT session_id, model, kind, \
                        SUM(input_tokens) AS input_tokens, SUM(output_tokens) AS output_tokens, \
                        MIN(event_time) AS first_ts, MAX(event_time) AS last_ts \
                 FROM usage_entries \
                 WHERE workspace_id = $1 \
                 GROUP BY session_id, model, kind \
                 ORDER BY last_ts DESC",
                &[&self.workspace_id],
            )
            .await
            .context("cannot query token usage")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(UsageRow {
                session_id: row.get("session_id"),
                model: row.get("model"),
                kind: row.get("kind"),
                input_tokens: u64::try_from(row.get::<_, i64>("input_tokens"))
                    .context("cannot query token usage: input_tokens is negative")?,
                output_tokens: u64::try_from(row.get::<_, i64>("output_tokens"))
                    .context("cannot query token usage: output_tokens is negative")?,
                first_ts: datetime_to_us(row.get::<_, chrono::NaiveDateTime>("first_ts")),
                last_ts: datetime_to_us(row.get::<_, chrono::NaiveDateTime>("last_ts")),
            });
        }
        Ok(out)
    }

    /// Aggregate token usage per (session_id, model, kind) restricted to
    /// the given session ids (the session itself plus its subagent
    /// children, for the web UI's persisted usage line). Same row shape as
    /// [`usage_summary`]; an empty `session_ids` slice short-circuits to
    /// an empty vector (no query).
    pub async fn usage_for_sessions(&self, session_ids: &[String]) -> Result<Vec<UsageRow>> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        // $1 = workspace_id，$2.. 依次绑定各会话 id（绑定参数，无注入面）；
        // 同会话+子会话只有个位数 id，语句很短。
        let mut placeholders = String::new();
        for i in 0..session_ids.len() {
            if i > 0 {
                placeholders.push_str(", ");
            }
            placeholders.push_str(&format!("${}", i + 2));
        }
        let sql = format!(
            "SELECT session_id, model, kind, \
                    SUM(input_tokens) AS input_tokens, SUM(output_tokens) AS output_tokens, \
                    MIN(event_time) AS first_ts, MAX(event_time) AS last_ts \
             FROM usage_entries \
             WHERE workspace_id = $1 AND session_id IN ({placeholders}) \
             GROUP BY session_id, model, kind \
             ORDER BY last_ts DESC"
        );
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            Vec::with_capacity(1 + session_ids.len());
        params.push(&self.workspace_id);
        for id in session_ids {
            params.push(id);
        }
        let rows = self
            .client
            .query(&sql, &params)
            .await
            .context("cannot query token usage")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(UsageRow {
                session_id: row.get("session_id"),
                model: row.get("model"),
                kind: row.get("kind"),
                input_tokens: u64::try_from(row.get::<_, i64>("input_tokens"))
                    .context("cannot query token usage: input_tokens is negative")?,
                output_tokens: u64::try_from(row.get::<_, i64>("output_tokens"))
                    .context("cannot query token usage: output_tokens is negative")?,
                first_ts: datetime_to_us(row.get::<_, chrono::NaiveDateTime>("first_ts")),
                last_ts: datetime_to_us(row.get::<_, chrono::NaiveDateTime>("last_ts")),
            });
        }
        Ok(out)
    }

    /// Dashboard aggregate: one row per session/model/kind/time bucket.
    pub async fn usage_dashboard(
        &self,
        session_ids: &[String],
        from_us: i64,
        to_us: i64,
        bucket_us: i64,
    ) -> Result<Vec<crate::session_store::UsageDashboardRow>> {
        let mut placeholders = String::new();
        for i in 0..session_ids.len() {
            if i > 0 {
                placeholders.push_str(", ");
            }
            placeholders.push_str(&format!("${}", i + 5));
        }
        let from = chrono::DateTime::<chrono::Utc>::from_timestamp(
            from_us.div_euclid(1_000_000),
            (from_us.rem_euclid(1_000_000) * 1000) as u32,
        )
        .ok_or_else(|| anyhow::anyhow!("invalid usage window"))?
        .naive_utc();
        let to = chrono::DateTime::<chrono::Utc>::from_timestamp(
            to_us.div_euclid(1_000_000),
            (to_us.rem_euclid(1_000_000) * 1000) as u32,
        )
        .ok_or_else(|| anyhow::anyhow!("invalid usage window"))?
        .naive_utc();
        let scope = if session_ids.is_empty() {
            String::new()
        } else {
            format!("AND session_id IN ({placeholders})")
        };
        let sql = format!(
            "SELECT session_id, model, kind, \
                    CAST(FLOOR(EXTRACT(EPOCH FROM event_time) * 1000000.0 / $4::DOUBLE PRECISION) * $4::DOUBLE PRECISION AS BIGINT) AS bucket_start, \
                    COUNT(*)::BIGINT AS call_count, SUM(input_tokens)::BIGINT AS input_tokens, \
                    SUM(output_tokens)::BIGINT AS output_tokens, SUM(cache_hit_tokens)::BIGINT AS cache_hit_tokens, \
                    SUM(cache_miss_tokens)::BIGINT AS cache_miss_tokens, SUM(reasoning_tokens)::BIGINT AS reasoning_tokens, \
                    COUNT(cache_hit_tokens)::BIGINT AS cache_hit_reported_calls, \
                    COUNT(cache_miss_tokens)::BIGINT AS cache_miss_reported_calls, \
                    COUNT(reasoning_tokens)::BIGINT AS reasoning_reported_calls \
             FROM usage_entries WHERE workspace_id = $1 AND event_time >= $2 AND event_time < $3 \
                    {scope} GROUP BY session_id, model, kind, bucket_start"
        );
        // Match the FLOAT8 type declared by the SQL cast (hours/days are exact).
        let bucket_us_f64 = bucket_us as f64;
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            vec![&self.workspace_id, &from, &to, &bucket_us_f64];
        for id in session_ids {
            params.push(id);
        }
        let rows = self
            .client
            .query(&sql, &params)
            .await
            .context("cannot query usage dashboard")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let metric = |name: &str| -> Result<u64> {
                u64::try_from(row.get::<_, i64>(name))
                    .context(format!("cannot query usage dashboard: {name} is negative"))
            };
            let optional = |name: &str| -> Result<Option<u64>> {
                row.try_get::<_, Option<i64>>(name)
                    .context("cannot query usage dashboard")?
                    .map(|n| {
                        u64::try_from(n).context("cannot query usage dashboard: negative metric")
                    })
                    .transpose()
            };
            out.push(crate::session_store::UsageDashboardRow {
                session_id: row.get("session_id"),
                model: row.get("model"),
                kind: row.get("kind"),
                bucket_start: row.get("bucket_start"),
                call_count: metric("call_count")?,
                input_tokens: metric("input_tokens")?,
                output_tokens: metric("output_tokens")?,
                cache_hit_tokens: optional("cache_hit_tokens")?,
                cache_miss_tokens: optional("cache_miss_tokens")?,
                reasoning_tokens: optional("reasoning_tokens")?,
                cache_hit_reported_calls: metric("cache_hit_reported_calls")?,
                cache_miss_reported_calls: metric("cache_miss_reported_calls")?,
                reasoning_reported_calls: metric("reasoning_reported_calls")?,
            });
        }
        Ok(out)
    }

    /// Compare the DB rows already present in the overlapping seq window
    /// `[base_seq, overlap_hi]` against this batch's prepped rows for the
    /// same seqs.
    ///
    /// Folds per seq to the latest `event_time` (matching the read path's
    /// dedup semantics) and compares the winning payload against the
    /// prepped payload:
    ///
    /// - All match → our own earlier commit (idempotent retry) → `Ok(None)`.
    /// - Any payload differs → a foreign writer → `Ok(Some(seq))` with the
    ///   first divergent seq.
    ///
    /// A window with missing seqs (fewer rows than the window width) is
    /// also reported as a conflict: our own commits are contiguous
    /// multi-row INSERTs, so a hole can only have been left by a foreign
    /// writer that advanced seqs without writing them.
    async fn overlap_conflict_seq(
        &self,
        prepped: &[(i64, chrono::NaiveDateTime, String, String, bool)],
        base_seq: i64,
        overlap_hi: i64,
    ) -> Result<Option<i64>> {
        let rows = self
            .client
            .query(
                "SELECT seq, event_time, payload FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 \
                 AND seq >= $3 AND seq <= $4 \
                 ORDER BY seq ASC, event_time ASC",
                &[&self.workspace_id, &self.session_id, &base_seq, &overlap_hi],
            )
            .await
            .context("cannot read back seq range for concurrent-write check")?;

        // Group by seq, keeping only the row(s) with the latest event_time.
        let mut per_seq: std::collections::HashMap<i64, (chrono::NaiveDateTime, Vec<String>)> =
            std::collections::HashMap::with_capacity(rows.len().min(64));
        for row in &rows {
            let seq: i64 = row.get("seq");
            let et: chrono::NaiveDateTime = row.get("event_time");
            let payload: String = row.get("payload");
            let entry = per_seq.entry(seq).or_insert((et, Vec::new()));
            match et.cmp(&entry.0) {
                std::cmp::Ordering::Greater => {
                    entry.0 = et;
                    entry.1 = vec![payload];
                }
                std::cmp::Ordering::Equal => entry.1.push(payload),
                std::cmp::Ordering::Less => {}
            }
        }

        // Missing seqs in the window → a foreign writer owns (parts of) it.
        let window_len = (overlap_hi - base_seq + 1) as usize;
        if per_seq.len() < window_len {
            for seq in base_seq..=overlap_hi {
                if !per_seq.contains_key(&seq) {
                    return Ok(Some(seq));
                }
            }
        }

        for (seq, (_, payloads)) in per_seq {
            let idx = (seq - base_seq) as usize;
            let want = &prepped[idx].3;
            if payloads.iter().any(|p| p != want) {
                return Ok(Some(seq));
            }
        }
        Ok(None)
    }

    /// Read the WINNING physical row of every seq in `[base_seq, overlap_hi]`
    /// (latest `event_time` per seq, identical duplicates folded) and
    /// return its exact location (`seq`, winning `event_time`, hash of the
    /// winning raw payload), ordered by seq. Used by the overlap paths of
    /// [`Self::append_located`] so the returned locations are the ACTUAL
    /// committed physical rows — never freshly generated keys.
    async fn read_winning_rows(
        &self,
        base_seq: i64,
        overlap_hi: i64,
    ) -> Result<Vec<EntryLocation>> {
        let fingerprint = workspace_id_fingerprint(&self.workspace_id);
        let rows = self
            .client
            .query(
                "SELECT seq, event_time, payload FROM session_entries \
                 WHERE workspace_id = $1 AND session_id = $2 \
                 AND seq >= $3 AND seq <= $4 \
                 ORDER BY seq ASC, event_time ASC",
                &[&self.workspace_id, &self.session_id, &base_seq, &overlap_hi],
            )
            .await
            .context("cannot read back committed seq range")?;

        // Group by seq, keeping only the row(s) with the latest event_time.
        let mut per_seq: std::collections::HashMap<i64, (chrono::NaiveDateTime, Vec<String>)> =
            std::collections::HashMap::with_capacity(rows.len().min(64));
        for row in &rows {
            let seq: i64 = row.get("seq");
            let et: chrono::NaiveDateTime = row.get("event_time");
            let payload: String = row.get("payload");
            let entry = per_seq.entry(seq).or_insert((et, Vec::new()));
            match et.cmp(&entry.0) {
                std::cmp::Ordering::Greater => {
                    entry.0 = et;
                    entry.1 = vec![payload];
                }
                std::cmp::Ordering::Equal => entry.1.push(payload),
                std::cmp::Ordering::Less => {}
            }
        }

        let mut located: Vec<EntryLocation> = per_seq
            .into_iter()
            .map(|(seq, (event_time, payloads))| EntryLocation {
                backend: "greptime",
                fingerprint: fingerprint.clone(),
                backend_fp: self.backend_fp.clone(),
                session: self.session_id.clone(),
                key: LocatedKey::Greptime {
                    seq,
                    event_time_us: datetime_to_us(event_time),
                },
                entry_hash: entry_payload_hash(&payloads[0]),
            })
            .collect();
        located.sort_unstable_by_key(|location| match location.key {
            LocatedKey::Greptime { seq, .. } => seq,
            _ => unreachable!("greptime location"),
        });
        Ok(located)
    }

    // ------------------------------------------------------------------
    // sessions — metadata audit table
    // ------------------------------------------------------------------
    //
    // Greptime has no UPDATE: "upsert" is a same-PK INSERT and
    // last-write-wins by the TIME INDEX. The sessions table is an
    // append-only lifecycle audit log: every create/touch appends a
    // COMPLETE snapshot row (created_at/model/role/parent/entry_count/
    // title/pinned/archived all carried on every row), and the list view
    // deduplicates per session taking the latest last_active_at. There is
    // no partial-row rewrite, so a touch can never wipe immutable columns.

    /// Latest metadata snapshot for one session, or `None` when the
    /// session has no row yet (brand-new session, or a subagent whose
    /// parent has not written its row yet). Also the existence check the
    /// session-link write path uses.
    pub(crate) async fn load_meta_row(&self, session_id: &str) -> Result<Option<SessionMeta>> {
        let row = self
            .client
            .query_opt(
                "SELECT created_at, last_active_at, model, \"role\", entry_count, \
                        parent_session_id, parent_task_id, title, pinned, archived, writer, acp_session_id \
                 FROM sessions \
                 WHERE workspace_id = $1 AND session_id = $2 \
                 ORDER BY last_active_at DESC LIMIT 1",
                &[&self.workspace_id, &session_id],
            )
            .await
            .context("cannot query session metadata")?;
        Ok(row.map(|row| SessionMeta {
            session_id: session_id.to_owned(),
            created_at: row.get("created_at"),
            last_active_at: row.get("last_active_at"),
            model: row.get("model"),
            role: row.get("role"),
            entry_count: row.get("entry_count"),
            parent_session_id: row.get("parent_session_id"),
            parent_task_id: row.get("parent_task_id"),
            title: row.get("title"),
            pinned: row.get("pinned"),
            archived: row.get("archived"),
            acp_session_id: row.get("acp_session_id"),
            writer: row.get("writer"),
            label: None, // label lives in running_tasks, resolved at list time
        }))
    }

    async fn insert_meta(&self, meta: &mut SessionMeta) -> Result<()> {
        // Stamp the writer identity at insert time, not at construction
        // (P3): every snapshot row records the process that actually wrote
        // it, and a cross-process resume never replays a stale identity
        // from a row cached by another process. Callers construct with
        // `writer: None`; the stamped value is what lands in the column.
        meta.writer = Some(process_identity().to_owned());
        self.client
            .execute(
                "INSERT INTO sessions \
                 (workspace_id, session_id, created_at, last_active_at, model, \"role\", \
                  entry_count, parent_session_id, parent_task_id, title, pinned, archived, writer, \
                  acp_session_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
                &[
                    &self.workspace_id,
                    &meta.session_id,
                    &meta.created_at,
                    &meta.last_active_at,
                    &meta.model,
                    &meta.role,
                    &meta.entry_count,
                    &meta.parent_session_id,
                    &meta.parent_task_id,
                    &meta.title,
                    &meta.pinned,
                    &meta.archived,
                    &meta.writer,
                    &meta.acp_session_id,
                ],
            )
            .await
            .context("cannot insert session metadata")?;
        Ok(())
    }

    /// Read the current full snapshot for the bound session. Mutations read
    /// the database even when this instance has a cache: another
    /// GreptimeSession may have deleted or replaced the row while this
    /// instance was idle. Metadata writes intentionally use the database's
    /// optimistic last-write-wins semantics. Delete-vs-touch races remain a
    /// documented limitation until database-level conditional/versioned
    /// writes are available.
    async fn effective_meta(&self) -> Result<Option<SessionMeta>> {
        match self.load_meta_row(&self.session_id).await? {
            Some(meta) => {
                *self.cached_meta.lock().unwrap() = Some(meta.clone());
                Ok(Some(meta))
            }
            None => {
                *self.cached_meta.lock().unwrap() = None;
                Ok(None)
            }
        }
    }

    /// Snapshot that backfills a parent link onto a session whose first
    /// meta row was written by `SessionFactory::build` (parent = None).
    /// The append-only sessions table has no UPDATE, so the link lands as
    /// a fresh audit row with a newer `last_active_at` (the list view
    /// takes max `last_active_at` per session and therefore picks it up);
    /// immutable columns are carried over from the existing snapshot, and
    /// caller-supplied `model`/`role` win over the existing values.
    /// `parent_session_id`/`parent_task_id` are `Option` so a model-only
    /// backfill (pre-table rows written by [`Self::backfill_sessions`]
    /// have `model = NULL`) leaves the existing links untouched.
    /// Pure — unit-testable without a live DB.
    fn backfill_meta_snapshot(
        existing: &SessionMeta,
        now: chrono::NaiveDateTime,
        model: Option<&str>,
        role: Option<&str>,
        parent_session_id: Option<&str>,
        parent_task_id: Option<i64>,
    ) -> SessionMeta {
        SessionMeta {
            session_id: existing.session_id.clone(),
            created_at: existing.created_at,
            last_active_at: now,
            model: model.map(str::to_owned).or_else(|| existing.model.clone()),
            role: role.map(str::to_owned).or_else(|| existing.role.clone()),
            entry_count: existing.entry_count,
            parent_session_id: parent_session_id
                .map(str::to_owned)
                .or_else(|| existing.parent_session_id.clone()),
            parent_task_id: parent_task_id.or(existing.parent_task_id),
            title: existing.title.clone(),
            acp_session_id: existing.acp_session_id.clone(),
            pinned: existing.pinned,
            archived: existing.archived,
            writer: None, // stamped by insert_meta with the writing process
            label: None,  // label lives in running_tasks, resolved at list time
        }
    }

    /// Create the session's first metadata snapshot row. Synchronous
    /// (awaited by the caller) so the list sees the session immediately.
    ///
    /// Idempotent per session: when a row already exists this is a resume,
    /// not a creation, so nothing is appended (a second creation snapshot
    /// would rewrite `created_at` and pollute the audit log). The one
    /// exception is the metadata backfill: a btw/subagent session's first
    /// row can be written without the parent link (unknown at build time)
    /// and/or without a model (pre-table rows from
    /// [`Self::backfill_sessions`] carry `model = NULL`); the caller's
    /// later `create_meta` — the parent process at spawn time, or
    /// `SessionFactory::build` on resume — records what is missing via
    /// [`Self::backfill_meta_snapshot`] — one fresh snapshot, appended
    /// once (a second call finds the field already set and appends
    /// nothing).
    ///
    /// `model` / `role` / parent links are supplied by the caller — the
    /// parent process writes subagent rows at spawn time; the main
    /// session's row is written by `SessionFactory::build`. `title`
    /// names the session at CREATION time only (delegate / btw subagents
    /// pass their task-panel label; main sessions pass `None`): on the
    /// existing-row backfill path an existing title is preserved, so a
    /// resume never rewrites a title.
    pub async fn create_meta(
        &self,
        session_id: &str,
        model: Option<&str>,
        role: Option<&str>,
        parent_session_id: Option<&str>,
        parent_task_id: Option<i64>,
        title: Option<&str>,
    ) -> Result<()> {
        if let Some(existing) = self.load_meta_row(session_id).await? {
            // Row already exists (resume, or a btw/subagent row whose
            // parent link was unknown at build time): only ever backfill
            // what is MISSING — the parent link and/or a model — never
            // UPDATE/DELETE, never overwrite an existing link or model,
            // and never append without something to record.
            let backfill_parent =
                parent_session_id.is_some() && existing.parent_session_id.is_none();
            let backfill_model = model.is_some() && existing.model.is_none();
            if backfill_parent || backfill_model {
                let mut meta = Self::backfill_meta_snapshot(
                    &existing,
                    us_to_datetime(next_event_time_us()),
                    model,
                    role,
                    parent_session_id,
                    parent_task_id,
                );
                self.insert_meta(&mut meta).await?;
                *self.cached_meta.lock().unwrap() = Some(meta);
            }
            return Ok(());
        }
        let now = us_to_datetime(next_event_time_us());
        let mut meta = SessionMeta {
            session_id: session_id.to_owned(),
            created_at: now,
            last_active_at: now,
            model: model.map(str::to_owned),
            role: role.map(str::to_owned),
            entry_count: self.next_seq.load(Ordering::Acquire),
            parent_session_id: parent_session_id.map(str::to_owned),
            parent_task_id,
            title: title.map(str::to_owned), // a fresh session may be named at creation (subagent label)
            acp_session_id: None,            // no ACP conversation until `acp_prompt` runs
            pinned: None,                    // a fresh session is unpinned until the user pins it
            archived: None, // a fresh session is unarchived until the user archives it
            writer: None,   // stamped by insert_meta with the writing process
            label: None,    // label lives in running_tasks, resolved at list time
        };
        self.insert_meta(&mut meta).await?;
        *self.cached_meta.lock().unwrap() = Some(meta);
        Ok(())
    }

    /// Append one activity snapshot for the bound session: a full row with
    /// a fresh `last_active_at` and `entry_count = next_seq` — the next
    /// sequence number from connect/append (R2), never a physical row
    /// count, which same-seq retries would overcount.
    ///
    /// Never self-creates (R3): when no row exists yet (no cache and no
    /// row in the table — e.g. a subagent whose parent has not written its
    /// row), the touch is skipped so a subagent can never fabricate its
    /// own row. Callers run this fire-and-forget at turn boundaries (R4);
    /// losing the final touch at process exit is acceptable.
    pub async fn touch_meta(&self) -> Result<()> {
        let Some(meta) = self.effective_meta().await? else {
            return Ok(());
        };
        let mut meta = meta;
        meta.last_active_at = us_to_datetime(next_event_time_us());
        meta.entry_count = self.next_seq.load(Ordering::Acquire);
        self.insert_meta(&mut meta).await?;
        *self.cached_meta.lock().unwrap() = Some(meta);
        Ok(())
    }

    /// Manually name a session: append one full snapshot row carrying the
    /// new `title` and a fresh `last_active_at` (the audit log keeps the
    /// previous title in earlier rows; the list view shows the newest).
    /// `title = None` clears the name (stored as NULL = unnamed).
    ///
    /// Never self-creates (R3, mirroring `touch_meta`): when the session
    /// has no metadata row yet, returns `Ok` and writes nothing. In
    /// practice the server's lazily built sessions always have a row
    /// (`build` → `create_meta`); the no-op guard only protects callers
    /// against racing a session that was never created.
    ///
    /// `session_id` is explicit (like [`Self::set_pinned`]) so a
    /// workspace-scoped meta store can rename historical sessions it is
    /// not bound to; for the bound session the cached snapshot is used
    /// (and refreshed) so the rename is immediately visible to later
    /// touches.
    pub async fn set_title(&self, session_id: &str, title: Option<&str>) -> Result<()> {
        let meta = if session_id == self.session_id {
            self.effective_meta().await?
        } else {
            self.load_meta_row(session_id).await?
        };
        let Some(mut meta) = meta else {
            return Ok(());
        };
        meta.title = title.map(str::to_owned);
        meta.last_active_at = us_to_datetime(next_event_time_us());
        self.insert_meta(&mut meta).await?;
        if session_id == self.session_id {
            *self.cached_meta.lock().unwrap() = Some(meta);
        }
        Ok(())
    }

    /// The ACP session id this session last used, or `None` when it never
    /// ran `acp_prompt` (also `None` for a session with no metadata row).
    pub async fn acp_session_id(&self, session_id: &str) -> Result<Option<String>> {
        Ok(self
            .load_meta_row(session_id)
            .await?
            .and_then(|meta| meta.acp_session_id))
    }

    /// Record (or clear) the ACP session id: appends one full snapshot row
    /// with the new value and a fresh `last_active_at`, exactly like
    /// [`Self::set_title`]. Never self-creates (R3): a session with no
    /// metadata row is a no-op `Ok`.
    pub async fn set_acp_session_id(
        &self,
        session_id: &str,
        acp_session_id: Option<&str>,
    ) -> Result<()> {
        let meta = if session_id == self.session_id {
            self.effective_meta().await?
        } else {
            self.load_meta_row(session_id).await?
        };
        let Some(mut meta) = meta else {
            return Ok(());
        };
        meta.acp_session_id = acp_session_id.map(str::to_owned);
        meta.last_active_at = us_to_datetime(next_event_time_us());
        self.insert_meta(&mut meta).await?;
        if session_id == self.session_id {
            *self.cached_meta.lock().unwrap() = Some(meta);
        }
        Ok(())
    }

    /// Pin or unpin a session: append one full snapshot row carrying the
    /// new `pinned` flag and a fresh `last_active_at` (the audit log keeps
    /// the previous state in earlier rows; the list view shows the newest
    /// and sorts pinned sessions first). `pinned = false` stores
    /// `Some(false)` — explicitly unpinned, distinct from the `None` of a
    /// never-touched session (both read as unpinned).
    ///
    /// Never self-creates (R3, mirroring `set_title` / `touch_meta`):
    /// when the session has no metadata row yet, returns `Ok` and writes
    /// nothing.
    ///
    /// `session_id` is explicit (like [`Self::set_title`]) so a
    /// workspace-scoped meta store can pin/unpin historical sessions it is
    /// not bound to; for the bound session the cached snapshot is used
    /// (and refreshed) so the change is immediately visible to later
    /// touches.
    pub async fn set_pinned(&self, session_id: &str, pinned: bool) -> Result<()> {
        let meta = if session_id == self.session_id {
            self.effective_meta().await?
        } else {
            self.load_meta_row(session_id).await?
        };
        let Some(mut meta) = meta else {
            return Ok(());
        };
        meta.pinned = Some(pinned);
        meta.last_active_at = us_to_datetime(next_event_time_us());
        self.insert_meta(&mut meta).await?;
        if session_id == self.session_id {
            *self.cached_meta.lock().unwrap() = Some(meta);
        }
        Ok(())
    }

    /// Archive or restore a session: append one full snapshot row carrying
    /// the new `archived` flag and a fresh `last_active_at` (the audit log
    /// keeps the previous state in earlier rows; the list view shows the
    /// newest and sorts unarchived sessions before archived ones).
    /// `archived = false` stores `Some(false)` — explicitly restored,
    /// distinct from the `None` of a never-touched session (both read as
    /// unarchived).
    ///
    /// Never self-creates (R3, mirroring `set_pinned` / `set_title` /
    /// `touch_meta`): when the session has no metadata row yet, returns
    /// `Ok` and writes nothing.
    ///
    /// `session_id` is explicit (like [`Self::set_pinned`]) so a
    /// workspace-scoped meta store can archive/restore historical sessions
    /// it is not bound to; for the bound session the cached snapshot is
    /// used (and refreshed) so the change is immediately visible to later
    /// touches.
    pub async fn set_archived(&self, session_id: &str, archived: bool) -> Result<()> {
        let meta = if session_id == self.session_id {
            self.effective_meta().await?
        } else {
            self.load_meta_row(session_id).await?
        };
        let Some(mut meta) = meta else {
            return Ok(());
        };
        meta.archived = Some(archived);
        meta.last_active_at = us_to_datetime(next_event_time_us());
        self.insert_meta(&mut meta).await?;
        if session_id == self.session_id {
            *self.cached_meta.lock().unwrap() = Some(meta);
        }
        Ok(())
    }

    /// Return sessions whose latest metadata snapshot points at `parent_session_id`.
    ///
    /// This is intentionally narrower than [`Self::list_meta`]: callers that
    /// only need child ids must not scan and decode every workspace session.
    /// The parent predicate is applied after selecting each session's latest
    /// snapshot, so an older parent link cannot make a session a child.
    pub async fn child_session_ids(&self, parent_session_id: &str) -> Result<Vec<String>> {
        let rows = self
            .client
            .query(
                "SELECT session_id FROM sessions WHERE workspace_id=$1::string GROUP BY session_id HAVING last_value(ARRAY[parent_session_id] ORDER BY last_active_at)[1]=$2::string",
                &[&self.workspace_id, &parent_session_id],
            )
            .await
            .context("cannot query child session metadata")?;
        Ok(rows.iter().map(|row| row.get("session_id")).collect())
    }

    /// Fetch the dashboard's narrow metadata projection for selected sessions.
    pub async fn usage_dashboard_metadata(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<crate::session_store::UsageDashboardMetadata>> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = (0..session_ids.len())
            .map(|i| format!("${}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT session_id, \"role\", title FROM (\
                SELECT session_id,\
                  last_value(ARRAY[\"role\"] ORDER BY last_active_at)[1] AS \"role\",\
                  last_value(ARRAY[title] ORDER BY last_active_at)[1] AS title \
                FROM sessions WHERE workspace_id = $1 AND session_id IN ({placeholders}) \
                GROUP BY session_id) current"
        );
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&self.workspace_id];
        for id in session_ids {
            params.push(id);
        }
        let rows = self
            .client
            .query(&sql, &params)
            .await
            .context("cannot query usage dashboard metadata")?;
        Ok(rows
            .into_iter()
            .map(|row| crate::session_store::UsageDashboardMetadata {
                session_id: row.get("session_id"),
                role: row.get("role"),
                title: row.get("title"),
            })
            .collect())
    }

    /// Latest metadata snapshot per session, newest activity first.
    ///
    /// The table is append-only, so one session has many rows; ordered selectors
    /// avoid the aggregate self-join and its two full scans.
    pub async fn list_meta(&self) -> Result<Vec<SessionMeta>> {
        Ok(self.list_meta_diagnostic(None).await?.0)
    }

    /// Latest metadata snapshot per session, newest activity first, with the
    /// optional sidebar filter (`?exclude=archived_children`).
    ///
    /// `sidebar_filter` is the server's live-session id set plus the
    /// workspace-scoped "live" signal for the sidebar: `Some` restricts the
    /// result to the sidebar's default set — pinned sessions, unarchived
    /// roots, and live sessions (main or child) — so the database returns
    /// only the rows the sidebar needs. The predicate runs on the CURRENT
    /// (deduplicated) snapshot values, never on raw audit rows: the table
    /// is an append-only log, so filtering rows before dedup would
    /// resurrect the older unarchived/parent state of a session archived or
    /// adopted after it was first written.
    pub async fn list_meta_diagnostic(
        &self,
        sidebar_filter: Option<&HashSet<String>>,
    ) -> Result<(Vec<SessionMeta>, crate::session_store::ListMetaDiagnostics)> {
        let query_started = std::time::Instant::now();
        let (filter_clause, live_ids) = sidebar_filter_clause(sidebar_filter);
        let sql = format!(
            "SELECT session_id, created_at, last_active_at, model, \"role\", entry_count, \
                    parent_session_id, parent_task_id, title, pinned, archived, writer \
             FROM ( \
                 SELECT \
                     session_id, \
                     last_value(ARRAY[created_at] ORDER BY last_active_at)[1] AS created_at, \
                     last_value(ARRAY[last_active_at] ORDER BY last_active_at)[1] AS last_active_at, \
                     last_value(ARRAY[model] ORDER BY last_active_at)[1] AS model, \
                     last_value(ARRAY[\"role\"] ORDER BY last_active_at)[1] AS \"role\", \
                     last_value(ARRAY[entry_count] ORDER BY last_active_at)[1] AS entry_count, \
                     last_value(ARRAY[parent_session_id] ORDER BY last_active_at)[1] AS parent_session_id, \
                     last_value(ARRAY[parent_task_id] ORDER BY last_active_at)[1] AS parent_task_id, \
                     last_value(ARRAY[title] ORDER BY last_active_at)[1] AS title, \
                     last_value(ARRAY[pinned] ORDER BY last_active_at)[1] AS pinned, \
                     last_value(ARRAY[archived] ORDER BY last_active_at)[1] AS archived, \
                     last_value(ARRAY[writer] ORDER BY last_active_at)[1] AS writer \
                 FROM sessions \
                 WHERE workspace_id = $1 \
                 GROUP BY session_id \
             ) current{filter_clause} \
             ORDER BY current.last_active_at DESC"
        );
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&self.workspace_id];
        for id in &live_ids {
            params.push(id);
        }
        let rows = self
            .client
            .query(&sql, &params)
            .await
            .context("cannot list session metadata")?;
        let query_ms = query_started.elapsed().as_millis();
        let decode_started = std::time::Instant::now();
        let out = rows
            .iter()
            .map(|row| SessionMeta {
                session_id: row.get("session_id"),
                created_at: row.get("created_at"),
                last_active_at: row.get("last_active_at"),
                model: row.get("model"),
                role: row.get("role"),
                entry_count: row.get("entry_count"),
                parent_session_id: row.get("parent_session_id"),
                parent_task_id: row.get("parent_task_id"),
                title: row.get("title"),
                pinned: row.get("pinned"),
                archived: row.get("archived"),
                // The list projection aggregates a fixed column set and does
                // not carry the ACP session id.
                acp_session_id: None,
                writer: row.get("writer"),
                label: None, // label lives in running_tasks, resolved at list time
            })
            .collect::<Vec<_>>();
        let decode_ms = decode_started.elapsed().as_millis();
        Ok((
            out.clone(),
            crate::session_store::ListMetaDiagnostics {
                backend: "greptime",
                query_ms,
                row_decode_ms: decode_ms,
                logical_rows: out.len(),
                ..Default::default()
            },
        ))
    }

    /// The full lifecycle trace of one session: every snapshot row, oldest
    /// activity first. This is the audit view — [`Self::list_meta`] shows
    /// only the latest snapshot per session.
    pub async fn audit_meta(&self, session_id: &str) -> Result<Vec<SessionMeta>> {
        let rows = self
            .client
            .query(
                "SELECT created_at, last_active_at, model, \"role\", entry_count, \
                        parent_session_id, parent_task_id, title, pinned, archived, writer, acp_session_id \
                 FROM sessions \
                 WHERE workspace_id = $1 AND session_id = $2 \
                 ORDER BY last_active_at ASC",
                &[&self.workspace_id, &session_id],
            )
            .await
            .context("cannot load session metadata audit trail")?;
        Ok(rows
            .iter()
            .map(|row| SessionMeta {
                session_id: session_id.to_owned(),
                created_at: row.get("created_at"),
                last_active_at: row.get("last_active_at"),
                model: row.get("model"),
                role: row.get("role"),
                entry_count: row.get("entry_count"),
                parent_session_id: row.get("parent_session_id"),
                parent_task_id: row.get("parent_task_id"),
                title: row.get("title"),
                pinned: row.get("pinned"),
                archived: row.get("archived"),
                acp_session_id: row.get("acp_session_id"),
                writer: row.get("writer"),
                label: None, // label lives in running_tasks, resolved at list time
            })
            .collect())
    }

    /// One-time bootstrap migration: aggregate `session_entries` per
    /// session — `MAX(seq)+1` as entry_count (never COUNT, same-seq
    /// retries would overcount) and MIN/MAX(event_time) as the lifecycle
    /// bounds — and insert a snapshot row only for sessions that have NO
    /// metadata row yet. Idempotent: a second run finds every session
    /// already has a row and inserts nothing, so results are identical.
    /// Called once by the server bootstrap; never from `connect` (L3) and
    /// never gated on table emptiness (M1).
    pub async fn backfill_sessions(&self) -> Result<()> {
        let existing: Vec<String> = self
            .client
            .query(
                "SELECT DISTINCT session_id FROM sessions WHERE workspace_id = $1",
                &[&self.workspace_id],
            )
            .await
            .context("cannot query existing session metadata")?
            .iter()
            .map(|row| row.get("session_id"))
            .collect();
        let aggregates = self
            .client
            .query(
                "SELECT session_id, MAX(seq) + 1 AS entry_count, \
                        MIN(event_time) AS created_at, MAX(event_time) AS last_active_at \
                 FROM session_entries \
                 WHERE workspace_id = $1 \
                 GROUP BY session_id",
                &[&self.workspace_id],
            )
            .await
            .context("cannot aggregate session_entries for metadata backfill")?;
        for row in aggregates {
            let session_id: String = row.get("session_id");
            if existing.iter().any(|id| id == &session_id) {
                continue;
            }
            self.insert_meta(&mut SessionMeta {
                session_id,
                created_at: row.get("created_at"),
                last_active_at: row.get("last_active_at"),
                model: None,
                role: None,
                entry_count: row.get("entry_count"),
                parent_session_id: None,
                parent_task_id: None,
                title: None,          // pre-table sessions have no user-assigned name
                pinned: None,         // pre-table sessions are unpinned
                archived: None,       // pre-table sessions are unarchived
                acp_session_id: None, // pre-table sessions have no ACP conversation
                writer: None,         // stamped by insert_meta with the writing process
                label: None,          // label lives in running_tasks, resolved at list time
            })
            .await?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // running_tasks — background-task state table
    // ------------------------------------------------------------------
    //
    // These are the GreptimeDB counterpart of the JSONL
    // `*.background.jsonl` record files (`session::Session`). Unlike the
    // transcript, they are keyed by the *recording* session (the one whose
    // task list owns the row) and may be written by a store bound to a
    // different transcript session (a delegate row lives under the parent
    // session, with the subagent session id in `subagent_session_id`).
    // That is why every method takes the session id explicitly instead of
    // reusing the bound `self.session_id`.

    /// Record a freshly started background task for later unfinished-task
    /// recovery;
    ///
    /// `full_command` 是完整命令原文（bash 任务传 `Some`，delegate 无命令传
    /// `None`），持久化到 `running_tasks.full_command`，供 `/api/tasks`
    /// 在 live registry 缺失时回退取用。
    pub async fn record_task_start(
        &self,
        session_id: &str,
        task_id: u64,
        label: &str,
        full_command: Option<&str>,
        subagent_session_id: Option<&str>,
    ) -> Result<()> {
        let started_at = us_to_datetime(next_event_time_us());
        let task_id =
            i64::try_from(task_id).context("background task id does not fit in BIGINT")?;
        self.client
            .execute(
                "INSERT INTO running_tasks \
                 (workspace_id, session_id, task_id, label, full_command, subagent_session_id, started_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &self.workspace_id,
                    &session_id,
                    &task_id,
                    &label,
                    &full_command,
                    &subagent_session_id,
                    &started_at,
                ],
            )
            .await
            .context("cannot record background task start")?;
        Ok(())
    }

    /// Forget one task: its completion arrived while the process was alive.
    pub async fn clear_task(&self, session_id: &str, task_id: u64) -> Result<()> {
        let task_id =
            i64::try_from(task_id).context("background task id does not fit in BIGINT")?;
        self.client
            .execute(
                "DELETE FROM running_tasks \
                 WHERE workspace_id = $1 AND session_id = $2 AND task_id = $3",
                &[&self.workspace_id, &session_id, &task_id],
            )
            .await
            .context("cannot clear background task")?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Session links (`session_refs` row table)
    // ------------------------------------------------------------------
    //
    // Links are keyed by the session id passed explicitly (a workspace-
    // scoped `meta_store` can serve historical sessions the same way).

    /// Every (kind, url) link for one session, in URL order. `GROUP BY` makes
    /// the read one row per logical link even if merge lag leaves same-URL
    /// rows in the table for a while.
    pub async fn session_refs(&self, session_id: &str) -> Result<Vec<(String, String)>> {
        let rows = self
            .client
            .query(
                "SELECT kind, ref_url FROM session_refs \
                 WHERE workspace_id = $1 AND session_id = $2 \
                 GROUP BY kind, ref_url \
                 ORDER BY ref_url",
                &[&self.workspace_id, &session_id],
            )
            .await
            .context("cannot load session links")?;
        Ok(rows
            .iter()
            .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
            .collect())
    }

    /// Every link of the WORKSPACE as `(session_id, url, kind)` in
    /// per-session URL order — ONE statement for the whole session list
    /// ([`crate::session_store::SessionStore::all_refs`]), never one query
    /// per session. The tuple order is the ONE `all_refs` destructures and
    /// the one the SQLite backend answers with: url before kind, so a reader
    /// can never bind `kind` to a URL field (the columns are read in SELECT
    /// order — `session_id, ref_url, kind`).
    ///
    /// `GROUP BY` collapses same-url rows merge lag may leave visible, the
    /// same way the per-session read does. Rows whose `kind` differs (an old
    /// time-indexed row next to a freshly added one) still group into two
    /// rows for one URL; that is left alone because the sidebar dedupes by
    /// URL, so the user sees one link either way.
    pub async fn all_session_refs(&self) -> Result<Vec<(String, String, String)>> {
        let rows = self
            .client
            .query(
                "SELECT session_id, ref_url, kind FROM session_refs \
                 WHERE workspace_id = $1 \
                 GROUP BY session_id, ref_url, kind \
                 ORDER BY session_id, ref_url",
                &[&self.workspace_id],
            )
            .await
            .context("cannot load session links")?;
        Ok(rows
            .iter()
            .map(|row| {
                (
                    row.get::<_, String>(0),
                    row.get::<_, String>(1),
                    row.get::<_, String>(2),
                )
            })
            .collect())
    }

    /// Candidate `(session, url)` links for one GitHub object number: the cheap
    /// `LIKE` half of the search only
    /// ([`crate::session_store::ref_url_number_suffix`]). It never decides —
    /// [`crate::session_store::ref_url_matches_number`] does, for both backends.
    /// `GROUP BY` (not `DISTINCT`) collapses same-url rows merge lag may leave
    /// visible, the same way the per-session read does.
    pub async fn session_ref_candidates(&self, number: u64) -> Result<Vec<(String, String)>> {
        let suffix = crate::session_store::ref_url_number_suffix(number);
        let rows = self
            .client
            .query(
                "SELECT session_id, ref_url FROM session_refs \
                 WHERE workspace_id = $1 AND ref_url LIKE $2 \
                 GROUP BY session_id, ref_url",
                &[&self.workspace_id, &suffix],
            )
            .await
            .context("cannot search session links")?;
        Ok(rows
            .iter()
            .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
            .collect())
    }

    /// Insert one link. The time index is derived from the URL, so re-adding
    /// the same URL (under any `kind`) writes the SAME row: one link survives
    /// and its `kind` attribute is the one last stated.
    pub async fn add_session_ref(&self, session_id: &str, kind: &str, url: &str) -> Result<()> {
        let created_at = us_to_datetime(session_ref_time_us(url));
        self.client
            .execute(
                "INSERT INTO session_refs \
                 (workspace_id, session_id, ref_url, kind, created_at_us) \
                 VALUES ($1, $2, $3, $4, $5)",
                &[&self.workspace_id, &session_id, &url, &kind, &created_at],
            )
            .await
            .context("cannot record session link")?;
        Ok(())
    }

    /// Delete one link by URL. `kind` is an attribute, so an unlink neither
    /// infers nor needs it. Absent rows are a no-op.
    pub async fn remove_session_ref(&self, session_id: &str, url: &str) -> Result<()> {
        self.client
            .execute(
                "DELETE FROM session_refs \
                 WHERE workspace_id = $1 AND session_id = $2 AND ref_url = $3",
                &[&self.workspace_id, &session_id, &url],
            )
            .await
            .context("cannot remove session link")?;
        Ok(())
    }

    /// Rewrite every non-canonical link row of this WORKSPACE as the object it
    /// denotes, once per connect ([`session_ref_rewrite`] decides the steps and
    /// their order). Workspace-scoped rather than session-scoped because the
    /// table is one table: a meta store (`META_STORE_SENTINEL`) serves the
    /// workspace's historical sessions, and the chips of any of them read the
    /// same rows.
    ///
    /// Best effort, like the ALTER migrations in `connect`: a repair must never
    /// make a session unopenable, and an un-normalized row only degrades that
    /// one link's chip (it stays readable; it cannot be unlinked by URL).
    async fn normalize_session_refs(&self) {
        let rows = match self
            .client
            .query(
                "SELECT session_id, ref_url, kind, created_at_us FROM session_refs \
                 WHERE workspace_id = $1",
                &[&self.workspace_id],
            )
            .await
        {
            Ok(rows) => rows
                .iter()
                .map(|row| {
                    (
                        row.get::<_, String>("session_id"),
                        row.get::<_, String>("ref_url"),
                        row.get::<_, String>("kind"),
                        datetime_to_us(row.get::<_, chrono::NaiveDateTime>("created_at_us")),
                    )
                })
                .collect::<Vec<StoredLinkRow>>(),
            Err(error) => {
                tracing::warn!(
                    "e-agent: cannot read session links for normalization \
                     (non-canonical link spellings stay): {error:#}"
                );
                return;
            }
        };
        for step in session_ref_rewrite(&rows) {
            let outcome = match &step {
                RefRewrite::Insert {
                    session,
                    url,
                    kind,
                    created_us,
                } => {
                    let created_at = us_to_datetime(*created_us);
                    self.client
                        .execute(
                            "INSERT INTO session_refs \
                             (workspace_id, session_id, ref_url, kind, created_at_us) \
                             VALUES ($1, $2, $3, $4, $5)",
                            &[&self.workspace_id, session, url, kind, &created_at],
                        )
                        .await
                }
                RefRewrite::Delete {
                    session,
                    url,
                    created_us,
                } => {
                    let created_at = us_to_datetime(*created_us);
                    self.client
                        .execute(
                            "DELETE FROM session_refs \
                             WHERE workspace_id = $1 AND session_id = $2 AND ref_url = $3 \
                               AND created_at_us = $4",
                            &[&self.workspace_id, session, url, &created_at],
                        )
                        .await
                }
            };
            if let Err(error) = outcome {
                tracing::warn!(
                    "e-agent: cannot normalize session link {step:?} \
                     (non-canonical link spellings stay): {error:#}"
                );
                return;
            }
        }
    }

    /// Look up one surviving row's full command by task id (the `/api/tasks`
    /// fallback when the live registry lacks it). `None` when the row is
    /// gone (consumed/completed) or its `full_command` is NULL (delegate
    /// rows, pre-migration rows — 缺失 → None 兼容旧数据).
    pub async fn task_full_command(
        &self,
        session_id: &str,
        task_id: u64,
    ) -> Result<Option<String>> {
        let task_id =
            i64::try_from(task_id).context("background task id does not fit in BIGINT")?;
        let rows = self
            .client
            .query(
                "SELECT full_command FROM running_tasks \
                 WHERE workspace_id = $1 AND session_id = $2 AND task_id = $3",
                &[&self.workspace_id, &session_id, &task_id],
            )
            .await
            .context("cannot load background task full command")?;
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(rows[0].get("full_command"))
    }

    /// Surviving unfinished/stale task candidates. Consumes (deletes) all
    /// rows for the session and returns labels for the recovery notice.
    /// Rows scoped to another session are untouched.
    pub(crate) async fn peek_unfinished_tasks(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::session::UnfinishedTask>> {
        let rows = self.client.query("SELECT task_id, label, subagent_session_id, started_at FROM running_tasks WHERE workspace_id = $1 AND session_id = $2", &[&self.workspace_id, &session_id]).await.context("cannot load unfinished background tasks")?;
        Ok(rows
            .iter()
            .map(|row| crate::session::UnfinishedTask {
                task_id: row.get::<_, i64>("task_id").max(0) as u64,
                label: row.get("label"),
                subagent_session_id: row.get("subagent_session_id"),
                started_at: Some(crate::session_store::datetime_to_us(row.get("started_at"))),
                raw: None,
            })
            .collect())
    }

    pub(crate) async fn consume_unfinished_tasks(
        &self,
        session_id: &str,
        tasks: &[crate::session::UnfinishedTask],
    ) -> Result<(), String> {
        for task in tasks {
            let started_at = crate::session_store::us_to_datetime(
                task.started_at
                    .ok_or("unfinished task missing started_at")?,
            );
            let changed = match task.subagent_session_id.as_deref() {
                Some(subagent_session_id) => {
                    let subagent_session_id = subagent_session_id.to_owned();
                    self.client
                        .execute(
                            "DELETE FROM running_tasks \
                             WHERE workspace_id = $1 AND session_id = $2 AND task_id = $3 \
                             AND label = $4 \
                             AND subagent_session_id = $5 \
                             AND started_at = $6",
                            &[
                                &self.workspace_id,
                                &session_id,
                                &(task.task_id as i64),
                                &task.label,
                                &subagent_session_id,
                                &started_at,
                            ],
                        )
                        .await
                }
                None => {
                    self.client
                        .execute(
                            "DELETE FROM running_tasks \
                             WHERE workspace_id = $1 AND session_id = $2 AND task_id = $3 \
                             AND label = $4 \
                             AND subagent_session_id IS NULL \
                             AND started_at = $5",
                            &[
                                &self.workspace_id,
                                &session_id,
                                &(task.task_id as i64),
                                &task.label,
                                &started_at,
                            ],
                        )
                        .await
                }
            }
            .map_err(|e| format!("cannot clear unfinished background tasks: {e}"))?;
            if changed == 0 {
                return Err("unfinished background task consume matched no row".into());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub async fn take_unfinished_tasks(&self, id: &str) -> Result<Vec<String>> {
        let tasks = self.peek_unfinished_tasks(id).await?;
        let labels = tasks
            .iter()
            .map(|task| {
                crate::session::format_unfinished(
                    task.task_id,
                    &task.label,
                    task.subagent_session_id.as_deref(),
                )
            })
            .collect();
        if !tasks.is_empty() {
            self.consume_unfinished_tasks(id, &tasks)
                .await
                .map_err(anyhow::Error::msg)?;
        }
        Ok(labels)
    }

    /// The task-panel label for a subagent session: the label of the newest
    /// `running_tasks` row whose `subagent_session_id` matches. A subagent
    /// can have several rows (one per delegate task, possibly from
    /// different parents); the most recently started survives. Rows are
    /// consumed when the task completes, so this returns `None` for a
    /// subagent with no live delegate task. Non-destructive (unlike the
    /// `take_unfinished_*` lookups) — called from `/api/sessions` listing.
    pub async fn label_for_subagent(&self, subagent_session_id: &str) -> Result<Option<String>> {
        let row = self
            .client
            .query_opt(
                "SELECT label FROM running_tasks \
                 WHERE workspace_id = $1 AND subagent_session_id = $2 \
                 ORDER BY started_at DESC LIMIT 1",
                &[&self.workspace_id, &subagent_session_id],
            )
            .await
            .context("cannot look up subagent task label")?;
        Ok(row.map(|row| row.get("label")))
    }

    /// The batched form of [`Self::label_for_subagent`], used by the
    /// sessions list to resolve every subagent label in ONE query instead
    /// of a per-subagent N+1. Returns the full
    /// `subagent_session_id → label` map in a single scan. A subagent can
    /// have several rows (one per delegate task, possibly from different
    /// parents); rows are inserted oldest→newest so each later insert
    /// overwrites the previous one and `ORDER BY started_at ASC` makes
    /// the newest label the final (winning) value — the same "newest
    /// wins" rule as the per-session lookup. Non-destructive (unlike the
    /// `take_unfinished_*` lookups) — called from `/api/sessions`
    /// listing. A subagent with no live delegate task is simply absent
    /// from the map (the caller reads it as `None`).
    pub async fn all_subagent_labels(&self) -> Result<HashMap<String, Option<String>>> {
        let rows = self
            .client
            .query(
                "SELECT subagent_session_id, label FROM running_tasks \
                 WHERE workspace_id = $1 AND subagent_session_id IS NOT NULL \
                 ORDER BY started_at ASC",
                &[&self.workspace_id],
            )
            .await
            .context("cannot load all subagent task labels")?;
        let mut labels = HashMap::new();
        for row in rows {
            let Some(subagent_session_id) = row.get::<_, Option<String>>("subagent_session_id")
            else {
                // NULL subagent_session_id is excluded by the WHERE clause;
                // skip defensively instead of failing the whole batch.
                continue;
            };
            let label = row.get::<_, Option<String>>("label");
            labels.insert(subagent_session_id, label);
        }
        Ok(labels)
    }

    /// The LOGICAL entry for `(workspace_id, session_id, seq)` as of the row at
    /// `event_time`: `Some(entry)` when that row is the newest physical version,
    /// `None` when it is superseded.
    ///
    /// Append mode keeps every superseded version, and an idempotent retry can
    /// leave SEVERAL rows at the same maximum `event_time`. This resolves the
    /// group with the load path's own rule ([`dedup_raw_located`]): identical
    /// payloads at the newest timestamp fold into one entry, divergent ones are
    /// an error (fail closed). That is what keeps a page cut inside a tied group
    /// from returning the same entry twice, and it decides the version BEFORE
    /// anything is decoded, so a stale bad payload cannot mask the winner.
    async fn resolve_logical_entry(
        &self,
        workspace_id: &str,
        session_id: &str,
        seq: i64,
        event_time: chrono::NaiveDateTime,
    ) -> Result<Option<SessionEntry>> {
        let rows = self
            .client
            .query(
                "SELECT seq,event_time,payload FROM session_entries \
                 WHERE workspace_id=$1::string AND session_id=$2::string AND seq=$3::bigint \
                 AND event_time>=$4::timestamp(9) ORDER BY event_time ASC",
                &[&workspace_id, &session_id, &seq, &event_time],
            )
            .await
            .context("cannot verify the history entry version")?;
        let raw = rows
            .iter()
            .map(|row| {
                let seq: i64 = row.get("seq");
                let event_time: chrono::NaiveDateTime = row.get("event_time");
                let payload: String = row.get("payload");
                (seq, event_time, payload)
            })
            .collect::<Vec<_>>();
        let folded = dedup_raw_located(&raw, session_id, workspace_id, "event_time")
            .map_err(anyhow::Error::msg)?;
        // `dedup_raw_located` returns one row per seq, oldest first, already
        // folded onto its maximum `event_time`.
        let Some((_, newest, entry, _)) = folded.into_iter().last() else {
            return Ok(None);
        };
        Ok((newest == event_time).then_some(entry))
    }
}

/// Whether this PAGE already emitted the logical entry
/// `(workspace, session, seq)`.
///
/// An idempotent retry leaves several IDENTICAL physical rows at the same
/// `(workspace, session, seq, event_time)`; each of them resolves to the same
/// winner, so without this guard a page would count the same entry twice, spend
/// the tool's `limit+1` extra slot on it and hand out a `next_cursor` that leads
/// to a repeat. Rows of a tied group share the key, so the keyset keeps the rest
/// of the group behind the cursor on later pages.
fn page_already_emits(
    out: &[HistoryEntry],
    workspace_id: &str,
    session_id: &str,
    seq: i64,
) -> bool {
    out.iter().any(|known| {
        known.workspace_id == workspace_id && known.session_id == session_id && known.seq == seq
    })
}

/// The SQL candidate predicate for a search's literal terms, one `$k`
/// placeholder per term starting at `$3` (after `$1` workspace and `$2`
/// session).
///
/// Each term's clause must be a SUPERSET of that term's exact matches, never a
/// subset: the escaped term line covers every canonically written payload, and
/// the unconditional `\u` / `\/` alternatives cover the other legal JSON
/// spellings of the same text (a writer may emit `"\u0041BC"` where the needle
/// is `ABC`). Gating them on the needle's own characters would drop such a row
/// BEFORE Rust can decide, i.e. turn the candidate set into a subset — the false
/// negatives this predicate exists to prevent. The per-term clauses are joined
/// by AND for `match_all` and OR otherwise, mirroring the exact filter.
///
/// No terms (a plain list) is an empty predicate: no term placeholder exists,
/// so the cursor parameters keep their `$3..` numbering.
fn history_candidate_predicate(terms: &[String], match_all: bool) -> String {
    if terms.is_empty() {
        return String::new();
    }
    let clauses = terms
        .iter()
        .enumerate()
        .map(|(index, _)| {
            let k = index + 3;
            format!(
                "(strpos(e.payload,${k}::string)>0 OR strpos(e.payload,chr(92)||'u')>0 OR strpos(e.payload,chr(92)||'/')>0)"
            )
        })
        .collect::<Vec<_>>();
    format!(
        " AND ({})",
        clauses.join(if match_all { " AND " } else { " OR " })
    )
}

/// Decode one candidate payload and keep it only when the exact search
/// surface (the projection every backend shares) satisfies the terms under the
/// same AND/OR rule as the SQL. Undecodable payloads are unsearchable, exactly
/// like the other backends.
fn history_payload_matches(payload: &str, terms: &[String], match_all: bool) -> bool {
    serde_json::from_str::<SessionEntry>(payload)
        .ok()
        .and_then(|entry| crate::tools::history::searchable_content(&entry))
        .is_some_and(|text| crate::tools::history::terms_match(&text, terms, match_all))
}

/// Decode one selected physical row; the error text is the read path's
/// unchanged failure surface.
fn decode_history_row(row: &tokio_postgres::Row) -> Result<HistoryEntry> {
    let workspace_id: String = row.get("workspace_id");
    let session_id: String = row.get("session_id");
    let seq: i64 = row.get("seq");
    let event_time: chrono::NaiveDateTime = row.get("event_time");
    let payload: String = row.get("payload");
    let entry = serde_json::from_str(&payload).map_err(|error| {
        anyhow::anyhow!(
            "cannot decode session {session_id} (seq {seq} event_time {event_time}): {error}"
        )
    })?;
    Ok(HistoryEntry {
        workspace_id,
        session_id,
        seq,
        event_time: Some(event_time),
        entry,
    })
}

/// The `WHERE` fragment for the sidebar's `?exclude=archived_children` set,
/// appended after the latest-snapshot subquery in
/// [`GreptimeSession::list_meta_diagnostic`]. Keeps pinned sessions,
/// unarchived roots, and the live session ids (main or child) — evaluated
/// on the CURRENT deduplicated values, because the metadata table is an
/// append-only audit log and a raw-row filter would resurrect older
/// archived/parent state. Returns the fragment plus the ids to bind in
/// placeholder order (empty when the filter is off); placeholders start at
/// `$2`, after the workspace id.
fn sidebar_filter_clause(sidebar_filter: Option<&HashSet<String>>) -> (String, Vec<String>) {
    let Some(ids) = sidebar_filter else {
        return (String::new(), Vec::new());
    };
    let mut clause = " WHERE current.pinned = true \
                      OR (current.archived IS NOT true AND current.parent_session_id IS NULL)"
        .to_owned();
    let live_ids: Vec<String> = ids.iter().cloned().collect();
    if !live_ids.is_empty() {
        let placeholders = (0..live_ids.len())
            .map(|i| format!("${}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        clause.push_str(&format!(" OR current.session_id IN ({placeholders})"));
    }
    (clause, live_ids)
}

/// Build a multi-row INSERT with 7 bound parameters per row (workspace_id,
/// session_id, seq, event_time, entry_kind, payload, is_error);
/// schema_version is hardcoded as 1.
/// Example (1 row):
/// `INSERT INTO session_entries (workspace_id, session_id, seq, event_time,
///  entry_kind, payload, schema_version, is_error) VALUES ($1,$2,$3,$4,$5,$6,1,$7)`
fn build_multi_row_insert(row_count: usize) -> String {
    let mut sql = String::with_capacity(200 + row_count * 50);
    sql.push_str(
        "INSERT INTO session_entries \
         (workspace_id, session_id, seq, event_time, entry_kind, payload, \
          schema_version, is_error) VALUES ",
    );
    for i in 0..row_count {
        if i > 0 {
            sql.push(',');
        }
        let b = i * 7;
        sql.push_str(&format!(
            "(${b1},${b2},${b3},${b4},${b5},${b6},1,${b7})",
            b1 = b + 1,
            b2 = b + 2,
            b3 = b + 3,
            b4 = b + 4,
            b5 = b + 5,
            b6 = b + 6,
            b7 = b + 7
        ));
    }
    sql
}

/// Build the exact locations of prepped rows that were INSERTED with those
/// exact values (the prepped `seq`/`event_time`/`payload` ARE the committed
/// physical row values). `backend_fp` is the store's instance fingerprint.
fn prepped_locations(
    prepped: &[(i64, chrono::NaiveDateTime, String, String, bool)],
    fingerprint: &str,
    backend_fp: &str,
    session_id: &str,
) -> Vec<EntryLocation> {
    prepped
        .iter()
        .map(|(seq, ts, _, payload, _)| EntryLocation {
            backend: "greptime",
            fingerprint: fingerprint.to_owned(),
            backend_fp: backend_fp.to_owned(),
            session: session_id.to_owned(),
            key: LocatedKey::Greptime {
                seq: *seq,
                event_time_us: datetime_to_us(*ts),
            },
            entry_hash: entry_payload_hash(payload),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AssistantMessage, Message};
    use std::path::Path;

    #[test]
    fn greptime_session_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<GreptimeSession>();
    }

    #[test]
    fn located_paged_queries_are_bounded_by_sql_limit() {
        let source = include_str!("session_greptime.rs");
        assert!(source.contains("ORDER BY seq DESC, event_time DESC LIMIT $5"));
        assert!(source.contains("ORDER BY seq DESC, event_time DESC LIMIT $4"));
        assert!(source.contains("pub async fn load_older_located"));
    }

    /// The link time index is derived from the URL, so one URL always maps
    /// to the same (primary key, time index) row — that is what makes a
    /// repeated add a rewrite instead of a second row, and what lets an
    /// unlink name only the URL.
    #[test]
    fn session_ref_time_index_is_derived_from_the_url() {
        let first = session_ref_time_us("https://github.com/acme/widget/pull/25");
        assert_eq!(
            first,
            session_ref_time_us("https://github.com/acme/widget/pull/25"),
            "the same link must land on the same row"
        );
        assert!(first >= SESSION_REF_EPOCH_US);
        assert!(first < SESSION_REF_EPOCH_US + 1_000_000_000);
        // Different URLs stay different timestamps.
        for url in [
            "https://github.com/acme/widget/pull/26",
            "https://example.com/docs/x",
        ] {
            assert_ne!(first, session_ref_time_us(url), "{url}");
        }
    }

    /// Every `"`-delimited string literal in `source`. Escapes are skipped so
    /// a `\"` cannot end a literal early; a raw string's body is returned
    /// from its opening quote (the SQL here has no `"` inside except the
    /// pre-existing `"role"` quoting, which merely splits one literal in two).
    fn string_literals(source: &str) -> Vec<&str> {
        let bytes = source.as_bytes();
        let mut out = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] != b'"' {
                index += 1;
                continue;
            }
            let start = index + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end] != b'"' {
                if bytes[end] == b'\\' {
                    end += 1;
                }
                end += 1;
            }
            if let Some(literal) = source.get(start..end) {
                out.push(literal);
            }
            index = end + 1;
        }
        out
    }

    /// `url` is a reserved keyword in GreptimeDB 1.2: an unquoted `url`
    /// column name fails the SQL PARSER, which runs before `IF NOT EXISTS`, so
    /// one bad identifier made every `connect` fail on an otherwise empty
    /// database. The link table's column is `ref_url`.
    ///
    /// This inspects statement TEXT, not a live parser (no server needed): no
    /// SQL literal in this file may carry a bare `url` identifier, and every
    /// statement against `session_refs` must name `ref_url`.
    #[test]
    fn link_sql_never_uses_the_reserved_url_keyword_as_a_column() {
        fn tokens(literal: &str) -> Vec<&str> {
            literal
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .filter(|token| !token.is_empty())
                .collect()
        }
        fn is_sql(literal: &str) -> bool {
            let text = literal.trim_start();
            [
                "CREATE TABLE",
                "ALTER TABLE",
                "SELECT ",
                "INSERT INTO",
                "DELETE FROM",
                "UPDATE ",
            ]
            .iter()
            .any(|verb| text.starts_with(verb))
        }

        let source = include_str!("session_greptime.rs");
        let sql: Vec<&str> = string_literals(source)
            .into_iter()
            .filter(|literal| is_sql(literal))
            .collect();
        let refs: Vec<&str> = sql
            .iter()
            .copied()
            .filter(|literal| tokens(literal).contains(&"session_refs"))
            .collect();

        for statement in &sql {
            assert!(
                !tokens(statement).contains(&"url"),
                "unquoted `url` identifier (reserved in GreptimeDB) in: {statement}"
            );
        }
        // The DDL plus the read, add, remove and two normalize statements, plus
        // the live test's read-back: fewer means the scan missed a statement.
        assert!(
            refs.len() >= 7,
            "expected every session_refs statement to be scanned, got {}",
            refs.len()
        );
        for statement in &refs {
            assert!(
                tokens(statement).contains(&"ref_url"),
                "session_refs statement must use the ref_url column: {statement}"
            );
        }
        assert!(tokens(CREATE_TABLE_SESSION_REFS).contains(&"ref_url"));
        assert!(
            sql.iter()
                .any(|statement| statement.contains("session_refs"))
        );
    }

    /// The sidebar filter's number query, as TEXT (runs without a server): the
    /// SQL only NARROWS candidates on the number suffix and never names
    /// `pull`/`issues` — GreptimeDB's `LIKE` is case-sensitive while SQLite's
    /// is not, so the answer comes from the shared
    /// [`crate::session_store::ref_url_matches_number`] predicate instead of
    /// from whichever engine runs it.
    #[test]
    fn the_number_search_sql_only_narrows_and_never_decides() {
        let suffix = crate::session_store::ref_url_number_suffix(29);
        assert_eq!(suffix, "%/29");
        assert!(!suffix.ends_with('%'), "a trailing % would match 290");
        assert!(!suffix.contains("pull") && !suffix.contains("issues"));

        let source = include_str!("session_greptime.rs");
        let query = source
            .split("pub async fn session_ref_candidates")
            .nth(1)
            .and_then(|rest| rest.split("pub async fn add_session_ref").next())
            .expect("the number query must be in this file");
        assert!(query.contains("ref_url LIKE $2"), "{query}");
        assert!(
            !query.contains("pull") && !query.contains("issues"),
            "which object a url denotes is the shared predicate's call, \
             not this SQL's: {query}"
        );
        assert!(
            !query.contains("LIKE '%29"),
            "the number is never baked into the literal SQL: {query}"
        );
    }

    /// Against a live database (skipped without `GREPTIME_PG`): the same rows
    /// the SQLite store test uses must answer identically here — `29` finds
    /// exactly the session linking `…/pull/29`, while a look-alike query
    /// parameter, an extra path segment and `/PULL/29` (which SQLite's
    /// case-insensitive `LIKE` would have accepted) are all "not that object".
    /// A fresh workspace id keeps the answer independent of rows left in the
    /// shared database.
    #[tokio::test]
    async fn sessions_linking_finds_only_the_exact_object_number() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = derive_workspace_id(Path::new(&format!(
            "/tmp/e-agent-test-refsearch-{}",
            crate::session::new_id()
        )));
        let sid = format!("test-gt-refsearch-{}", crate::session::new_id());
        let session =
            std::sync::Arc::new(GreptimeSession::connect(&conn, &wid, &sid).await.unwrap());
        let store = crate::session_store::SessionStore::Greptime {
            session: session.clone(),
            conn: conn.clone(),
        };
        let root = Path::new("/tmp");
        let (exact, neighbour, none) = ("gt-ref-29", "gt-ref-129", "gt-ref-none");
        let lookalikes = [
            ("gt-ref-lookalike", "https://example.com/?next=/pull/29"),
            (
                "gt-ref-extra",
                "https://github.com/acme/widget/pull/29/files",
            ),
            ("gt-ref-upper", "https://github.com/acme/widget/PULL/29"),
        ];
        session
            .add_session_ref(exact, "pr", "https://github.com/acme/widget/pull/29")
            .await
            .unwrap();
        // Both object forms of the number count, and one session is one id.
        session
            .add_session_ref(exact, "issue", "https://github.com/acme/widget/issues/29")
            .await
            .unwrap();
        session
            .add_session_ref(neighbour, "pr", "https://github.com/acme/widget/pull/129")
            .await
            .unwrap();
        for (owner, url) in lookalikes {
            session.add_session_ref(owner, "link", url).await.unwrap();
        }

        assert_eq!(
            store.sessions_linking(root, 29).await.unwrap(),
            vec![exact.to_string()],
            ".../pull/129, ?next=/pull/29, .../pull/29/files and /PULL/29 \
             must not answer 29"
        );
        assert_eq!(
            store.sessions_linking(root, 129).await.unwrap(),
            vec![neighbour.to_string()]
        );
        assert!(
            !store
                .sessions_linking(root, 29)
                .await
                .unwrap()
                .contains(&none.to_string()),
            "the session with no link is never a hit"
        );
        assert!(store.sessions_linking(root, 291).await.unwrap().is_empty());
        for (target, url) in [
            (exact, "https://github.com/acme/widget/pull/29"),
            (exact, "https://github.com/acme/widget/issues/29"),
            (neighbour, "https://github.com/acme/widget/pull/129"),
        ] {
            session.remove_session_ref(target, url).await.unwrap();
        }
        for (owner, url) in lookalikes {
            session.remove_session_ref(owner, url).await.unwrap();
        }
    }

    /// The sidebar's ONE batched link read against a live database (skipped
    /// without `GREPTIME_PG`): every link must reach the response with the URL
    /// on the URL field, the kind on the kind field and the label derived from
    /// both. The read's `(session_id, url, kind)` tuple is the shape
    /// `SessionStore::all_refs` destructures, so a backend that answered
    /// `(session_id, kind, url)` would show up HERE as `pr` labelled
    /// `https://…` — which is exactly the confusion this pins down.
    #[tokio::test]
    async fn all_refs_binds_url_kind_and_label_for_every_link() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = derive_workspace_id(Path::new(&format!(
            "/tmp/e-agent-test-allrefs-{}",
            crate::session::new_id()
        )));
        let sid = format!("test-gt-allrefs-{}", crate::session::new_id());
        let other = format!("test-gt-allrefs-b-{}", crate::session::new_id());
        let session =
            std::sync::Arc::new(GreptimeSession::connect(&conn, &wid, &sid).await.unwrap());
        let store = crate::session_store::SessionStore::Greptime {
            session: session.clone(),
            conn: conn.clone(),
        };
        let root = Path::new("/tmp");
        let issue = "https://github.com/acme/widget/issues/30";
        let pr = "https://github.com/acme/widget/pull/31";
        let plain = "https://example.com/docs/y";
        session.add_session_ref(&sid, "pr", pr).await.unwrap();
        session.add_session_ref(&sid, "issue", issue).await.unwrap();
        session
            .add_session_ref(&other, "link", plain)
            .await
            .unwrap();

        let links = store.all_refs(root).await.unwrap();
        let mine = links.get(&sid).expect("the session's links are in the map");
        // Per-session URL order: `…/issues/30` sorts before `…/pull/31`.
        assert_eq!(
            mine.iter()
                .map(|link| (link.url.as_str(), link.kind.as_str(), link.label.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (issue, "issue", "acme/widget#30"),
                (pr, "pr", "acme/widget#31")
            ],
            "url and kind must land on their own fields; the label derives from them"
        );
        let theirs = links.get(&other).expect("the other session is in the map");
        assert_eq!(theirs.len(), 1);
        assert_eq!(
            (
                theirs[0].url.as_str(),
                theirs[0].kind.as_str(),
                theirs[0].label.as_str()
            ),
            (plain, "link", "example.com/docs/y"),
            "a non-GitHub link keeps the whole label (never a bare number)"
        );

        for (target, url) in [
            (sid.as_str(), issue),
            (sid.as_str(), pr),
            (other.as_str(), plain),
        ] {
            session.remove_session_ref(target, url).await.unwrap();
        }
    }

    /// A fake `session_refs` table for tests without a server: it applies the
    /// SAME row effects the connect-time rewrite's INSERT and DELETE issue
    /// (both keyed by the exact row identity url + time index), so the plan can
    /// be replayed — and interrupted at every step — without a live database.
    #[derive(Default)]
    struct FakeRefTable {
        /// (url, kind, created_at_us)
        rows: Vec<(String, String, i64)>,
    }

    impl FakeRefTable {
        fn apply(&mut self, step: &RefRewrite) {
            match step {
                RefRewrite::Insert {
                    url,
                    kind,
                    created_us,
                    ..
                } => {
                    self.rows
                        .retain(|(stored, _, created)| !(stored == url && created == created_us));
                    self.rows.push((url.clone(), kind.clone(), *created_us));
                }
                RefRewrite::Delete {
                    url, created_us, ..
                } => self
                    .rows
                    .retain(|(stored, _, created)| !(stored == url && created == created_us)),
            }
        }

        /// The kinds a chip list would show for one object: every row whose
        /// stored spelling can be canonicalized to it. Empty = the link is
        /// GONE; more than one = the same object shown twice.
        fn object_kinds(&self, canonical: &str) -> Vec<String> {
            self.rows
                .iter()
                .filter(|(url, _, _)| {
                    crate::session_store::canonical_ref_url(url).is_ok_and(|url| url == canonical)
                })
                .map(|(_, kind, _)| kind.clone())
                .collect()
        }
    }

    /// Connect-time normalization of pre-canonicalization link rows. A stored
    /// spelling that is not the object (`#discussion…`, `pulls`, the owner's
    /// casing) is collapsed onto the canonical URL; in a GreptimeDB where the
    /// unlink is an EXACT url match, such a row could not be removed from its
    /// chip and re-adding the object left a second row for it.
    ///
    /// Replayed against [`FakeRefTable`] because there is no server here: the
    /// survivor is written BEFORE its old spellings are dropped, so a crash
    /// between the two statements leaves the link readable (the next connect
    /// collapses it again) instead of losing it.
    #[test]
    fn link_rewrite_collapses_legacy_spellings_without_losing_the_link() {
        let canonical = "https://github.com/acme/widget/pull/27";
        let fragment = "https://github.com/Acme/Widget/pull/27#discussion_r1729";
        let pulls = "https://github.com/acme/widget/pulls/27";
        let derived = session_ref_time_us(canonical);
        // Two spellings of ONE object, the earliest one a `pr`: the survivor
        // keeps that kind, not the `link` stated last.
        let stored: Vec<StoredLinkRow> = vec![
            ("s".into(), fragment.into(), "pr".into(), 100),
            ("s".into(), pulls.into(), "link".into(), 200),
        ];

        let steps = session_ref_rewrite(&stored);
        assert_eq!(
            steps,
            vec![
                RefRewrite::Insert {
                    session: "s".into(),
                    url: canonical.into(),
                    kind: "pr".into(),
                    created_us: derived,
                },
                RefRewrite::Delete {
                    session: "s".into(),
                    url: fragment.into(),
                    created_us: 100,
                },
                RefRewrite::Delete {
                    session: "s".into(),
                    url: pulls.into(),
                    created_us: 200,
                },
            ],
            "the survivor is inserted first, at the time index a later add of \
             the object computes; then the rows it replaces are deleted"
        );

        let mut table = FakeRefTable {
            rows: stored
                .iter()
                .map(|(_, url, kind, created)| (url.clone(), kind.clone(), *created))
                .collect(),
        };
        assert_eq!(
            table.object_kinds(canonical),
            ["pr", "link"],
            "the legacy table shows one object twice"
        );
        for (index, step) in steps.iter().enumerate() {
            table.apply(step);
            assert!(
                !table.object_kinds(canonical).is_empty(),
                "interrupted after step {index} ({step:?}): the link is gone"
            );
        }
        assert_eq!(
            table.rows,
            vec![(canonical.to_string(), "pr".to_string(), derived)],
            "one row, one chip: the exact row a later add or unlink of the \
             object names"
        );

        // A second connect only reads: the repair is idempotent.
        let normalized: Vec<StoredLinkRow> = table
            .rows
            .iter()
            .map(|(url, kind, created)| ("s".to_string(), url.clone(), kind.clone(), *created))
            .collect();
        assert!(session_ref_rewrite(&normalized).is_empty());
        // A link with no canonical spelling to change (`example.org`) still
        // needs its LEGACY time index re-pinned to the derived one — it is part
        // of the row identity, so a wall-clock index would make the next add of
        // that link a second row. Nothing else is touched: another session's
        // normalized row yields no step.
        let plain = "https://example.org/docs/x";
        let stale: Vec<StoredLinkRow> = vec![
            ("s".into(), plain.into(), "link".into(), 7),
            ("t".into(), canonical.into(), "pr".into(), derived),
        ];
        assert_eq!(
            session_ref_rewrite(&stale),
            vec![
                RefRewrite::Insert {
                    session: "s".into(),
                    url: plain.into(),
                    kind: "link".into(),
                    created_us: session_ref_time_us(plain),
                },
                RefRewrite::Delete {
                    session: "s".into(),
                    url: plain.into(),
                    created_us: 7,
                },
            ]
        );
        // Already-normalized rows (canonical url at the derived index) are
        // only read, whatever their kind or session.
        let normalized_plain: Vec<StoredLinkRow> = vec![(
            "s".into(),
            plain.into(),
            "link".into(),
            session_ref_time_us(plain),
        )];
        assert!(session_ref_rewrite(&normalized_plain).is_empty());

        // A stack stored as a plain `link` is the ONE row that is written for
        // its KIND alone: the url and the time index are already canonical, so
        // nothing else would produce a step, and without this one the row would
        // stay a plain link for ever (an add of the same URL returns it as is).
        let stack = "https://github.com/acme/widget/stack/10811";
        let legacy_stack: Vec<StoredLinkRow> = vec![(
            "s".into(),
            stack.into(),
            "link".into(),
            session_ref_time_us(stack),
        )];
        assert_eq!(
            session_ref_rewrite(&legacy_stack),
            vec![RefRewrite::Insert {
                session: "s".into(),
                url: stack.into(),
                kind: "stack".into(),
                created_us: session_ref_time_us(stack),
            }],
            "a canonical stack row is re-kinded in place"
        );
        // And once it says `stack`, the repair is done: a second connect reads.
        let repaired: Vec<StoredLinkRow> = vec![(
            "s".into(),
            stack.into(),
            "stack".into(),
            session_ref_time_us(stack),
        )];
        assert!(session_ref_rewrite(&repaired).is_empty());
        // A canonical `link` that is NOT a stack keeps its kind: no step.
        assert!(session_ref_rewrite(&normalized_plain).is_empty());
    }

    /// Against a live database: the same URL added once as `link` and once
    /// as `pr` leaves exactly ONE row (the URL is the identity, `kind` is an
    /// attribute), and unlink by URL clears it without knowing the kind.
    #[tokio::test]
    async fn session_ref_double_add_keeps_one_row() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-refs-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        let url = "https://github.com/acme/widget/pull/25";
        session.add_session_ref(&sid, "link", url).await.unwrap();
        session.add_session_ref(&sid, "pr", url).await.unwrap();
        assert_eq!(
            session.session_refs(&sid).await.unwrap(),
            vec![("pr".to_string(), url.to_string())],
            "one URL, one row, the last stated kind"
        );
        let rows = session
            .client
            .query(
                "SELECT kind, ref_url FROM session_refs \
                 WHERE workspace_id = $1 AND session_id = $2",
                &[&wid, &sid],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "one logical link = one physical row");
        session.remove_session_ref(&sid, url).await.unwrap();
        assert!(session.session_refs(&sid).await.unwrap().is_empty());
    }

    #[test]
    fn cursor_advancement_is_monotonic_under_concurrency() {
        use std::sync::Arc;
        let cursor = Arc::new(AtomicI64::new(0));
        std::thread::scope(|scope| {
            for next in [3, 11, 7, 19, 5, 23, 13, 29] {
                let cursor = Arc::clone(&cursor);
                scope.spawn(move || advance_cursor(&cursor, next));
            }
        });
        assert_eq!(cursor.load(Ordering::Acquire), 29);
    }

    /// The SQL WHERE clause pushed into `list_meta_diagnostic` when the
    /// sidebar filter is active: pinned OR unarchived root OR a live id
    /// (bound placeholders, never interpolated). `None` and an empty live
    /// set degrade to the non-live disjuncts only.
    #[test]
    fn sidebar_filter_clause_keeps_pinned_roots_and_live_ids() {
        assert_eq!(sidebar_filter_clause(None), (String::new(), Vec::new()));

        let empty = HashSet::new();
        let (clause, live) = sidebar_filter_clause(Some(&empty));
        assert!(clause.starts_with(" WHERE current.pinned = true"));
        assert!(clause.contains("current.archived IS NOT true"));
        assert!(clause.contains("current.parent_session_id IS NULL"));
        assert!(!clause.contains(" IN ("), "empty live set emits no IN list");
        assert!(live.is_empty());

        let live_set: HashSet<String> = ["s1", "s2"].into_iter().map(str::to_owned).collect();
        let (clause, live) = sidebar_filter_clause(Some(&live_set));
        assert!(
            clause.contains("current.session_id IN ($2, $3)"),
            "live ids are bound placeholders: {clause}"
        );
        assert_eq!(live.len(), 2);
        assert!(live.iter().all(|id| live_set.contains(id)));
    }

    fn conn_str() -> String {
        std::env::var("GREPTIME_PG").unwrap_or_else(|_| {
            // No env var = no live DB; exit(0) means skip for the
            // connection integration tests, but unit tests below still pass.
            "skipped".into()
        })
    }

    fn workspace_id() -> String {
        derive_workspace_id(Path::new("/tmp/e-agent-test"))
    }

    fn finished_workspace_id() -> String {
        derive_workspace_id(Path::new(&format!(
            "/tmp/e-agent-test-finished-{}",
            crate::session::new_id()
        )))
    }

    /// A workspace id no other run can share. Tests whose assertions count rows
    /// the store returns WORKSPACE-WIDE (`usage_summary`, `all_subagent_labels`)
    /// must use this: the upgrade rehearsal runs the same suite twice against one
    /// database, and a fixed workspace would show the first phase's rows to the
    /// second one's "empty at start" / exact-count assertions.
    fn unique_workspace_id() -> String {
        derive_workspace_id(Path::new(&format!(
            "/tmp/e-agent-test-{}",
            crate::session::new_id()
        )))
    }

    fn test_entries() -> Vec<SessionEntry> {
        vec![
            Message::System {
                content: "You are an agent".into(),
            }
            .into(),
            Message::User {
                content: "hello world".into(),
                images: vec![],
            }
            .into(),
            Message::Assistant(AssistantMessage {
                content: Some("answer".into()),
                tool_calls: vec![],
                reasoning: Some("thinking step".into()),
            })
            .into(),
            Message::Tool {
                call_id: "call_1".into(),
                name: "bash".into(),
                content: "exit code: 0\nstdout:\nok\n".into(),
                is_error: false,
                synthetic: false,
                images: vec![],
            }
            .into(),
            Message::Tool {
                call_id: "call_err".into(),
                name: "bash".into(),
                content: "command not found".into(),
                is_error: true,
                synthetic: false,
                images: vec![],
            }
            .into(),
            SessionEntry::Compaction {
                summary: "## summary text".into(),
                retained: vec![
                    Message::User {
                        content: "retained user".into(),
                        images: vec![],
                    },
                    Message::Assistant(AssistantMessage {
                        content: Some("retained assistant".into()),
                        tool_calls: vec![],
                        reasoning: None,
                    }),
                ],
                current_prompt_at: None,
                no_current_prompt: false,
            },
            SessionEntry::Notice {
                text: "[background task 1 completed]\nexit: 0".into(),
            },
            SessionEntry::BackgroundCompletion {
                id: 2,
                output: "exit code: 0\nstdout:\nbuilt successfully\nstderr:\n".into(),
                label: None,
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: None,
                cancellation_source: None,
            },
            // Entry with a label to verify serde roundtrip with label.
            SessionEntry::BackgroundCompletion {
                id: 3,
                output: "some output".into(),
                label: Some("build project".into()),
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: None,
                cancellation_source: None,
            },
            Message::User {
                content: "你好世界👋\n多行".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "'); DROP TABLE session_entries; --".into(),
                images: vec![],
            }
            .into(),
        ]
    }

    #[tokio::test]
    async fn roundtrip() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        let entries = test_entries();
        session.append(&entries).await.unwrap();

        let loaded = session.load().await.unwrap();
        assert_eq!(loaded.len(), entries.len());
        for (got, want) in loaded.iter().zip(entries.iter()) {
            assert_eq!(got, want);
        }
    }

    #[tokio::test]
    async fn finished_tasks_reads_background_completion_entries_newest_first() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = finished_workspace_id();
        let sid = format!("test-gt-finished-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        let entries = vec![
            SessionEntry::BackgroundCompletion {
                id: 1,
                output: "old".into(),
                label: None,
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: None,
                cancellation_source: None,
            },
            SessionEntry::BackgroundCompletion {
                id: 2,
                output: "exit code: 3\nstdout:\n\nstderr:\n".into(),
                label: Some("build".into()),
                started_at_ms: Some(1_700_000_000_000),
                duration_ms: Some(500),
                exit_code: Some(3),
                signal: None,
                status: Some("failed".into()),
                kind: Some("bash".into()),
                cancellation_source: None,
            },
        ];
        session.append(&entries).await.unwrap();

        let finished = session.finished_tasks(&wid, 100).await.unwrap();
        assert_eq!(finished.len(), 2);
        assert_eq!(finished[0].id, 2, "newest first");
        assert_eq!(finished[0].exit_code, Some(3));
        assert_eq!(finished[0].status.as_deref(), Some("failed"));
        assert_eq!(finished[0].kind.as_deref(), Some("bash"));
        assert_eq!(finished[0].duration_ms, Some(500));
        assert_eq!(finished[1].exit_code, None, "legacy row reads back NULL");
        assert_eq!(finished[1].status, None);
        let limited = session.finished_tasks(&wid, 1).await.unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].id, 2);
    }

    #[tokio::test]
    async fn finished_tasks_dedups_retried_and_superseded_rows() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = finished_workspace_id();
        let sid = format!("test-gt-finished-dedup-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // One logical completion (id=1), then a superseded retry of the
        // SAME seq: the retry commit writes a newer physical row for seq 0
        // with a different payload (id=2). A second completion lands at
        // seq 1. Physical rows for seq 0: 2 (one superseded, one winning).
        let first = serde_json::to_string(&SessionEntry::BackgroundCompletion {
            id: 1,
            output: "v1".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: Some("completed".into()),
            kind: Some("bash".into()),
            cancellation_source: None,
        })
        .unwrap();
        let retried = serde_json::to_string(&SessionEntry::BackgroundCompletion {
            id: 2,
            output: "v2".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: Some(3),
            signal: None,
            status: Some("failed".into()),
            kind: Some("bash".into()),
            cancellation_source: None,
        })
        .unwrap();
        let second = serde_json::to_string(&SessionEntry::BackgroundCompletion {
            id: 3,
            output: "latest".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: Some(0),
            signal: None,
            status: Some("completed".into()),
            kind: Some("bash".into()),
            cancellation_source: None,
        })
        .unwrap();
        let _ = &first;
        // Write rows directly so we control seqs/event_times: an older
        // event_time for seq 0 (superseded), a NEWER event_time for seq 0
        // (the retry that wins), and seq 1 (newest completion).
        let sql = "INSERT INTO session_entries                    (workspace_id, session_id, seq, event_time, entry_kind, payload,                     schema_version, is_error)                    VALUES ($1, $2, $3, $4, $5, $6, 1, false)";
        session
            .client
            .execute(
                sql,
                &[
                    &wid,
                    &sid,
                    &0i64,
                    &crate::session_store::us_to_datetime(1_700_000_000_000_000i64),
                    &"background_completion",
                    &first,
                ],
            )
            .await
            .unwrap();
        session
            .client
            .execute(
                sql,
                &[
                    &wid,
                    &sid,
                    &0i64,
                    &crate::session_store::us_to_datetime(1_700_000_000_001_000i64),
                    &"background_completion",
                    &retried,
                ],
            )
            .await
            .unwrap();
        session
            .client
            .execute(
                sql,
                &[
                    &wid,
                    &sid,
                    &1i64,
                    &crate::session_store::us_to_datetime(1_700_000_000_002_000i64),
                    &"background_completion",
                    &second,
                ],
            )
            .await
            .unwrap();

        // Dedup folds the two seq-0 physical rows into one LOGICAL row;
        // the superseded id=1 row must never appear.
        let finished = session.finished_tasks(&wid, 100).await.unwrap();
        assert_eq!(finished.len(), 2, "3 physical rows -> 2 logical rows");
        assert_eq!(finished[0].id, 3, "newest first");
        assert_eq!(
            finished[1].id, 2,
            "retry winner at seq 0, NOT the superseded id=1"
        );
        assert_eq!(finished[1].status.as_deref(), Some("failed"));
        assert_eq!(finished[1].exit_code, Some(3));

        // The physical window contains the newest row, so limit=1 still
        // returns the newest completion. A superseded row outside that
        // window is not guaranteed to be discovered by this best-effort fold.
        let limited = session.finished_tasks(&wid, 1).await.unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].id, 3);
    }

    #[tokio::test]
    async fn usage_entries_append_and_summarize() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        // `usage_summary()` aggregates over the WHOLE workspace, so the test owns
        // a fresh one: otherwise a second run against the same database (an
        // upgrade rehearsal) starts with the previous run's groups.
        let wid = unique_workspace_id();
        let sid = format!("test-gt-usage-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // 空表 → 空汇总。
        assert!(session.usage_summary().await.unwrap().is_empty());

        // 同一 (session, model, kind) 多行聚合；不同 model/kind 维度分行。
        session
            .append_usage(
                &wid,
                &sid,
                "model-a",
                "regular",
                None,
                &crate::agent::Usage {
                    input_tokens: 100,
                    output_tokens: 50,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        session
            .append_usage(
                &wid,
                &sid,
                "model-a",
                "regular",
                None,
                &crate::agent::Usage {
                    input_tokens: 200,
                    output_tokens: 30,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        session
            .append_usage(
                &wid,
                &sid,
                "model-a",
                "compact",
                None,
                &crate::agent::Usage {
                    input_tokens: 1000,
                    output_tokens: 200,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        session
            .append_usage(
                &wid,
                &sid,
                "model-b",
                "regular",
                None,
                &crate::agent::Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let rows = session.usage_summary().await.unwrap();
        assert_eq!(rows.len(), 3);
        let regular_a = rows
            .iter()
            .find(|r| r.model == "model-a" && r.kind == "regular")
            .expect("regular/model-a group");
        assert_eq!(regular_a.session_id, sid);
        assert_eq!(regular_a.input_tokens, 300);
        assert_eq!(regular_a.output_tokens, 80);
        assert!(regular_a.first_ts <= regular_a.last_ts);
        let compact_a = rows
            .iter()
            .find(|r| r.model == "model-a" && r.kind == "compact")
            .expect("compact/model-a group");
        assert_eq!(compact_a.input_tokens, 1000);
        let regular_b = rows
            .iter()
            .find(|r| r.model == "model-b" && r.kind == "regular")
            .expect("regular/model-b group");
        assert_eq!(regular_b.input_tokens, 10);
        assert_eq!(regular_b.output_tokens, 5);
    }

    #[tokio::test]
    async fn usage_seq_is_the_committed_session_entry_seq() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-usage-seq-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // Commit an assistant entry through the normal located path and
        // recover its ACTUAL session_entries.seq.
        let entry = SessionEntry::Message {
            message: crate::agent::Message::Assistant(crate::agent::AssistantMessage {
                content: Some("hi".into()),
                tool_calls: vec![],
                reasoning: None,
            }),
        };
        let locations = session.append_located(&[entry]).await.unwrap();
        let LocatedKey::Greptime { seq, .. } = locations[0].key else {
            panic!("greptime location must carry a seq");
        };

        // append_usage with the threaded seq: usage_entries.seq must EQUAL
        // the assistant entry's session_entries.seq (exact join), while
        // event_time is an independent event-time clock value.
        session
            .append_usage(
                &wid,
                &sid,
                "model-x",
                "regular",
                Some(seq),
                &crate::agent::Usage {
                    input_tokens: 5,
                    output_tokens: 6,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let rows = session
            .client
            .query(
                "SELECT seq, event_time FROM usage_entries WHERE workspace_id = $1 AND session_id = $2",
                &[&wid, &sid],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let usage_seq: i64 = rows[0].get("seq");
        assert_eq!(usage_seq, seq, "usage_entries.seq == session_entries.seq");
        let event_time_us = datetime_to_us(rows[0].get::<_, chrono::NaiveDateTime>("event_time"));
        assert!(
            event_time_us != usage_seq,
            "event_time stays an independent clock, not the session seq"
        );

        // None (summarizer / no committed entry): seq falls back to the
        // event-time clock — ordered but NOT joinable to session_entries.
        session
            .append_usage(
                &wid,
                &sid,
                "model-x",
                "summarizer",
                None,
                &crate::agent::Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let rows = session
            .client
            .query(
                "SELECT seq FROM usage_entries WHERE workspace_id = $1 AND session_id = $2 AND kind = 'summarizer'",
                &[&wid, &sid],
            )
            .await
            .unwrap();
        let fallback_seq: i64 = rows[0].get("seq");
        assert!(
            fallback_seq >= 1_700_000_000_000_000,
            "None fallback uses the event-time clock, got {fallback_seq}"
        );
    }

    #[tokio::test]
    async fn append_after_reconnect() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-reconn-{}", crate::session::new_id());
        let entries = test_entries();

        let s1 = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        s1.append(&entries[..3]).await.unwrap();
        drop(s1);

        let s2 = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        s2.append(&entries[3..]).await.unwrap();

        let loaded = s2.load().await.unwrap();
        assert_eq!(loaded.len(), entries.len());
        for (got, want) in loaded.iter().zip(entries.iter()) {
            assert_eq!(got, want);
        }
    }

    #[tokio::test]
    async fn retry_latest_event_time_wins_per_seq() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-retry-{}", crate::session::new_id());
        let entries = test_entries();
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // First write: seq 0..3
        session.append(&entries[..3]).await.unwrap();
        // Simulate reconnect-retry: same seq range, but new event_times
        session.next_seq.store(0, Ordering::Release);
        session.append(&entries[..3]).await.unwrap();

        // With the new dedup (group by seq, latest event_time wins), each
        // retried seq should keep only the newer write → 3 entries.
        let loaded = session.load().await.unwrap();
        assert_eq!(
            loaded.len(),
            3,
            "retry at different event_times: latest per seq wins (expected 3, got {})",
            loaded.len(),
        );
        // Content assertion: retry wrote the same entries, so all match.
        for (got, want) in loaded.iter().zip(entries[..3].iter()) {
            assert_eq!(got, want, "retry content mismatch");
        }
    }

    #[tokio::test]
    async fn retry_different_payload_rejected_as_conflict() {
        // Same-instance retry with a DIFFERENT payload over an already
        // written seq range is indistinguishable from a concurrent writer
        // (the DB records no writer identity), so the new append-time
        // detection rejects it as a conflict instead of silently
        // overwriting. Read-path latest-event_time folding for divergent
        // payloads is still covered by the dedup_raw_entries unit tests;
        // the write path now refuses to produce such rows.
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-payload-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // First write: seq 0 with "old_content"
        let old_entry: SessionEntry = Message::User {
            content: "old_content".into(),
            images: vec![],
        }
        .into();
        let new_entry: SessionEntry = Message::User {
            content: "new_content".into(),
            images: vec![],
        }
        .into();

        session
            .append(std::slice::from_ref(&old_entry))
            .await
            .unwrap();
        // Retry same seq 0 with a different payload → conflict error.
        session.next_seq.store(0, Ordering::Release);
        let err = session
            .append(std::slice::from_ref(&new_entry))
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("concurrent write conflict"), "got: {msg}");
        assert!(msg.contains(&sid), "got: {msg}");

        // Nothing was written by the rejected attempt; the original row
        // survives intact.
        let loaded = session.load().await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded[0], old_entry,
            "rejected retry must not alter the row"
        );
    }

    #[tokio::test]
    async fn append_detects_concurrent_writer() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-conflict-{}", crate::session::new_id());
        let entries = test_entries();

        // Writer A: writes seqs 0..2 (2 entries).
        let writer_a = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        writer_a.append(&entries[..2]).await.unwrap();
        assert_eq!(writer_a.next_seq.load(Ordering::Acquire), 2);
        // A metadata snapshot row (any writer path — create_meta/touch/
        // set_title/set_pinned/backfill — stamps the writer identity), so
        // the conflict error below can name the latest snapshot writer.
        writer_a
            .create_meta(&sid, Some("m"), None, None, None, None)
            .await
            .unwrap();
        drop(writer_a);

        // Writer A2: a second concurrent writer (fresh connect, as a TUI +
        // Web pair or a second process would do) appends seqs 2..4.
        let writer_a2 = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        writer_a2.append(&entries[2..4]).await.unwrap();
        assert_eq!(writer_a2.next_seq.load(Ordering::Acquire), 4);
        drop(writer_a2);

        // Writer B holds a stale next_seq (=2, from before A2's write) and
        // appends DIFFERENT content for seqs 2..4 → must be a conflict.
        let writer_b = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        writer_b.next_seq.store(2, Ordering::Release);
        let foreign: Vec<SessionEntry> = vec![
            Message::User {
                content: "b-writer divergent 2".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "b-writer divergent 3".into(),
                images: vec![],
            }
            .into(),
        ];
        let err = writer_b.append(&foreign).await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("concurrent write conflict"), "got: {msg}");
        assert!(msg.contains(&sid), "error must name the session: {msg}");
        assert!(
            msg.contains("max seq") && msg.contains("expected to start"),
            "error must report both the DB max seq and this writer's start seq: {msg}"
        );
        assert!(
            msg.contains("latest metadata writer") && msg.contains(process_identity()),
            "conflict message must name the latest snapshot writer (all snapshots \
             were written by this process in the test): {msg}"
        );

        // The rejected attempt wrote nothing (detection happens before any
        // INSERT), so the DB is untouched.
        let loaded = writer_b.load().await.unwrap();
        assert_eq!(loaded.len(), 4, "rejected attempt must not write rows");

        // Idempotent retry: writer B re-appends A2's EXACT seqs 2..4 →
        // Ok (folded as its own earlier commit), no duplicate rows.
        writer_b.next_seq.store(2, Ordering::Release);
        writer_b.append(&entries[2..4]).await.unwrap();
        assert_eq!(
            writer_b.next_seq.load(Ordering::Acquire),
            4,
            "cursor resumes past the committed rows"
        );
        let loaded = writer_b.load().await.unwrap();
        assert_eq!(loaded.len(), 4, "idempotent retry must not duplicate rows");
        for (got, want) in loaded.iter().zip(entries[..4].iter()) {
            assert_eq!(got, want, "content mismatch after idempotent retry");
        }
    }

    #[tokio::test]
    async fn append_reuses_own_retry() {
        // Same instance: write seqs 0..2, then simulate a
        // "committed but the caller saw an error" retry — the append's
        // next_seq never advanced, so the caller re-appends the exact same
        // entries over the same seq range. The overlap matches this batch
        // exactly, so it is folded as idempotent: Ok, nothing written,
        // read path stays duplicate-free.
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-ownretry-{}", crate::session::new_id());
        let entries = test_entries();
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // First append: seqs 0..2.
        session.append(&entries[..2]).await.unwrap();
        assert_eq!(session.next_seq.load(Ordering::Acquire), 2);
        // Retry with the cursor the caller still holds after the (errored)
        // first attempt: same seqs, same payloads.
        session.next_seq.store(0, Ordering::Release);
        session.append(&entries[..2]).await.unwrap();
        assert_eq!(
            session.next_seq.load(Ordering::Acquire),
            2,
            "idempotent retry keeps the cursor"
        );

        let loaded = session.load().await.unwrap();
        assert_eq!(
            loaded.len(),
            2,
            "idempotent retry must fold, not duplicate (expected 2, got {})",
            loaded.len(),
        );
        for (got, want) in loaded.iter().zip(entries[..2].iter()) {
            assert_eq!(got, want, "content mismatch after idempotent retry");
        }
    }

    #[tokio::test]
    async fn append_partial_overlap_resumes_remainder() {
        // Partial overlap: a chunked append commits its first chunk (seqs
        // 2..4) but the caller sees an error, so next_seq stays at 2; the
        // retry re-appends the whole 4-entry slice (seqs 2..6). The
        // committed prefix [2,4) matches → folded; the remainder [4,6) is
        // inserted contiguously from db_max+1. No data loss, no duplicates.
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-partial-{}", crate::session::new_id());
        let entries = test_entries();

        // Writer A: seqs 0..2.
        let writer_a = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        writer_a.append(&entries[..2]).await.unwrap();
        drop(writer_a);

        // The "first chunk" of writer B's slice: seqs 2..4 committed by
        // another connection (same content B will retry).
        let writer_b = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        writer_b.next_seq.store(2, Ordering::Release);
        writer_b.append(&entries[2..4]).await.unwrap();
        assert_eq!(writer_b.next_seq.load(Ordering::Acquire), 4);
        // Simulate the error: B still holds the pre-append cursor.
        writer_b.next_seq.store(2, Ordering::Release);

        // Retry the full 4-entry slice: overlap [2,4) matches, remainder
        // [4,6) is inserted at seqs 4,5.
        writer_b.append(&entries[2..6]).await.unwrap();
        assert_eq!(
            writer_b.next_seq.load(Ordering::Acquire),
            6,
            "cursor advances past the remainder"
        );

        let loaded = writer_b.load().await.unwrap();
        assert_eq!(
            loaded.len(),
            6,
            "prefix folded + remainder inserted = 6 entries, no duplicates (got {})",
            loaded.len(),
        );
        for (got, want) in loaded.iter().zip(entries[..6].iter()) {
            assert_eq!(got, want, "content mismatch after partial-overlap retry");
        }
    }

    #[tokio::test]
    async fn toctou_sync_next_seq_from_load() {
        // Simulate: connect → concurrent writer appends → load + advance_next_seq_from_snapshot_len → safe append.
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-toctou-{}", crate::session::new_id());
        let entries = test_entries();

        // Writer A: write seq 0..2 (3 entries)
        let writer_a = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        writer_a.append(&entries[..3]).await.unwrap();
        drop(writer_a);

        // Writer B: connect (reads max_seq=2, sets next_seq=3).
        let mut writer_b = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // Simulate concurrent writer A' appending seq 3..4 between connect and load.
        let writer_a2 = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        writer_a2.append(&entries[3..5]).await.unwrap();
        drop(writer_a2);

        // Now writer B loads — gets 5 entries (0..4) even though its next_seq
        // is still 3 (stale from connect).  This is the TOCTOU re-read.
        let loaded = writer_b.load_with_seq().await.unwrap();
        assert_eq!(
            loaded.len(),
            5,
            "writer B sees all 5 entries despite stale next_seq"
        );

        // Sync next_seq from the loaded snapshot (what the importer does
        // after TOCTOU check).  Next seq should be 5.
        writer_b
            .advance_next_seq_from_snapshot_len(loaded.len())
            .unwrap();
        assert_eq!(
            writer_b.next_seq.load(Ordering::Acquire),
            5,
            "next_seq updated from loaded snapshot"
        );

        // Now append 2 more entries; they should get seq 5..6, not overlap.
        writer_b.append(&entries[5..7]).await.unwrap();
        let all = writer_b.load().await.unwrap();
        assert_eq!(all.len(), 7, "all 7 entries present, no overlap");
        for (got, want) in all.iter().zip(entries[..7].iter()) {
            assert_eq!(got, want, "content mismatch after TOCTOU-safe append");
        }
    }

    #[tokio::test]
    async fn append_appends_with_contiguous_seq() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-seq-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        let entries = test_entries();

        // Append a slice of 5 entries in one call; verify all 5 recovered.
        session.append(&entries[..5]).await.unwrap();
        let loaded = session.load().await.unwrap();
        assert_eq!(loaded.len(), 5);
        for (got, want) in loaded.iter().zip(entries[..5].iter()) {
            assert_eq!(got, want);
        }

        // Append 2 more; verify all 7 entries recovered.
        session.append(&entries[5..7]).await.unwrap();
        let loaded = session.load().await.unwrap();
        assert_eq!(loaded.len(), 7);
        for (got, want) in loaded.iter().zip(entries[..7].iter()) {
            assert_eq!(got, want);
        }
    }

    #[tokio::test]
    async fn same_session_name_different_workspaces_are_isolated() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid_a = derive_workspace_id(Path::new("/tmp/e-agent-workspace-a"));
        let wid_b = derive_workspace_id(Path::new("/tmp/e-agent-workspace-b"));
        let sid = format!("shared-session-name-{}", crate::session::new_id());

        let sa = GreptimeSession::connect(&conn, &wid_a, &sid).await.unwrap();
        let sb = GreptimeSession::connect(&conn, &wid_b, &sid).await.unwrap();

        let user_msg = Message::User {
            content: "only in workspace A".into(),
            images: vec![],
        };
        sa.append(&[user_msg.clone().into()]).await.unwrap();

        // workspace B should have zero entries despite using the same session name
        let loaded_b = sb.load().await.unwrap();
        assert!(
            loaded_b.is_empty(),
            "workspace B must not see workspace A's entries"
        );

        let loaded_a = sa.load().await.unwrap();
        assert_eq!(loaded_a.len(), 1);
    }

    /// Exact-version semantics through the Greptime backend (requires a live
    /// DB, `GREPTIME_PG`): `append_located` pins (seq, event_time, payload
    /// hash); a same-seq later version (a newer event_time row appended
    /// directly — append mode keeps every physical row) never retargets an
    /// old ref; `read_field` re-checks the pinned event_time + hash.
    #[tokio::test]
    async fn located_append_load_read_exact_version() {
        use crate::output_receipt::{FieldId, issue_legacy_for_test, verify_legacy_for_test};
        use crate::session_store::LocatedKey;

        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-located-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        let entry_a = Message::User {
            content: "version-A".into(),
            images: vec![],
        }
        .into();
        let locations = session
            .append_located(std::slice::from_ref(&entry_a))
            .await
            .unwrap();
        assert_eq!(locations.len(), 1);
        let loc_a = locations[0].clone();
        assert_eq!(loc_a.backend, "greptime");
        assert_eq!(loc_a.session, sid);
        assert_eq!(loc_a.fingerprint.len(), 32);
        assert_eq!(loc_a.entry_hash.len(), 64);
        let LocatedKey::Greptime { seq, event_time_us } = loc_a.key else {
            panic!("greptime location expected");
        };

        // Same-seq later version with different payload (direct insert).
        let entry_b: SessionEntry = Message::User {
            content: "version-B".into(),
            images: vec![],
        }
        .into();
        let payload_b = serde_json::to_string(&entry_b).unwrap();
        session
            .client
            .execute(
                "INSERT INTO session_entries \
                 (workspace_id, session_id, seq, event_time, entry_kind, payload, schema_version, is_error) \
                 VALUES ($1, $2, $3, $4, 'message', $5, 1, false)",
                &[
                    &wid,
                    &sid,
                    &seq,
                    &us_to_datetime(event_time_us + 1),
                    &payload_b,
                ],
            )
            .await
            .unwrap();

        // Read path dedups to the newest (latest event_time wins).
        let loaded = session.load().await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(matches!(
            &loaded[0],
            SessionEntry::Message { message: Message::User { content, .. } } if content == "version-B"
        ));
        // load_located reports the winning physical location.
        let located = session.load_located().await.unwrap();
        assert_eq!(located.len(), 1);
        let new_loc = located[0].0.clone();
        assert!(matches!(
            new_loc.key,
            LocatedKey::Greptime { seq: s, event_time_us: et } if s == seq && et == event_time_us + 1
        ));

        // The OLD receipt still reads the OLD physical row (pinned
        // event_time + hash), never the retargeted newer version.
        let old_ref = issue_legacy_for_test(&loc_a, FieldId::UserContent, "version-A".len());
        let bytes = session
            .read_field(&verify_legacy_for_test(&old_ref).unwrap())
            .await
            .unwrap();
        assert_eq!(bytes, b"version-A");
        // A receipt for the new location reads version B.
        let new_ref = issue_legacy_for_test(&new_loc, FieldId::UserContent, "version-B".len());
        let bytes = session
            .read_field(&verify_legacy_for_test(&new_ref).unwrap())
            .await
            .unwrap();
        assert_eq!(bytes, b"version-B");
        // Tampering the pinned hash fails with integrity.
        let mut tampered = loc_a.clone();
        tampered.entry_hash = "0".repeat(64);
        let bad_ref = issue_legacy_for_test(&tampered, FieldId::UserContent, "version-A".len());
        let err = session
            .read_field(&verify_legacy_for_test(&bad_ref).unwrap())
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("integrity"),
            "hash drift must be integrity: {err:#}"
        );
    }

    /// Full-overlap idempotent retry returns the ACTUAL committed physical
    /// rows (same seq, event_time, hash) — never freshly generated keys.
    #[tokio::test]
    async fn append_full_overlap_returns_actual_committed_locations() {
        use crate::output_receipt::{FieldId, issue_legacy_for_test, verify_legacy_for_test};
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-fullov-{}", crate::session::new_id());
        let entries: Vec<SessionEntry> = vec![
            Message::User {
                content: "first".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "second".into(),
                images: vec![],
            }
            .into(),
        ];

        let writer_a = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        let locs_a = writer_a.append_located(&entries).await.unwrap();
        assert_eq!(locs_a.len(), 2);
        drop(writer_a);

        let writer_b = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        writer_b.next_seq.store(0, Ordering::Release); // committed-then-errored retry reuses seqs
        let locs_b = writer_b.append_located(&entries).await.unwrap();

        assert_eq!(locs_a, locs_b, "retry must return the committed rows");

        // Every returned location resolves through read_field.
        for (i, loc) in locs_b.iter().enumerate() {
            let content = &["first", "second"][i];
            let receipt = issue_legacy_for_test(loc, FieldId::UserContent, content.len());
            let bytes = writer_b
                .read_field(&verify_legacy_for_test(&receipt).unwrap())
                .await
                .unwrap();
            assert_eq!(bytes, content.as_bytes(), "location must resolve");
        }
    }

    /// Partial-overlap retry returns the ACTUAL committed rows for the
    /// accepted prefix and the exact inserted rows for the suffix.
    #[tokio::test]
    async fn append_partial_overlap_returns_actual_locations() {
        use crate::output_receipt::{FieldId, issue_legacy_for_test, verify_legacy_for_test};
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-partov-{}", crate::session::new_id());
        let entries: Vec<SessionEntry> = vec![
            Message::User {
                content: "a".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "b".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "c".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "d".into(),
                images: vec![],
            }
            .into(),
        ];

        let writer_a = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        writer_a.append(&entries[..2]).await.unwrap();
        drop(writer_a);

        let writer_b = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        let locs_first = writer_b.append_located(&entries[2..4]).await.unwrap();
        writer_b.next_seq.store(2, Ordering::Release); // errored retry
        let mut more: Vec<SessionEntry> = entries[2..].to_vec();
        more.push(
            Message::User {
                content: "e".into(),
                images: vec![],
            }
            .into(),
        );
        let locs_retry = writer_b.append_located(&more).await.unwrap();
        assert_eq!(locs_retry.len(), 3);
        // Prefix (seqs 2,3): the ACTUAL committed rows — identical to B's
        // own first commit's locations.
        assert_eq!(
            &locs_retry[..2],
            &locs_first[..],
            "accepted prefix must re-read the actual committed rows"
        );
        // Suffix (seq 4): contiguous, resolves via read_field.
        let contents = ["c", "d", "e"];
        for (i, loc) in locs_retry.iter().enumerate() {
            let receipt = issue_legacy_for_test(loc, FieldId::UserContent, contents[i].len());
            let bytes = writer_b
                .read_field(&verify_legacy_for_test(&receipt).unwrap())
                .await
                .unwrap();
            assert_eq!(bytes, contents[i].as_bytes(), "location must resolve");
        }
    }

    /// The post-insert fail-closed detection (finding: Greptime has no
    /// transactions/leases, so after committing we re-read the written
    /// range and require OUR rows to be the physical winners) — a foreign
    /// row superseding ours at the same seq is detected by the exact
    /// comparison the append runs after every insert.
    #[tokio::test]
    async fn post_insert_fail_closed_detects_superseded_foreign_row() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-failclosed-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        let entry: SessionEntry = Message::User {
            content: "mine".into(),
            images: vec![],
        }
        .into();
        // Normal append: the post-insert check runs and passes.
        let locs = session
            .append_located(std::slice::from_ref(&entry))
            .await
            .unwrap();
        assert_eq!(locs.len(), 1);
        let crate::session_store::LocatedKey::Greptime { seq, event_time_us } = locs[0].key else {
            panic!("greptime location");
        };

        // A foreign writer races the window and commits a LATER row at the
        // same seq with a DIFFERENT payload — exactly the committed
        // ambiguity the post-insert verification must fail closed on.
        let foreign: SessionEntry = Message::User {
            content: "foreign".into(),
            images: vec![],
        }
        .into();
        let payload_foreign = serde_json::to_string(&foreign).unwrap();
        session
            .client
            .execute(
                "INSERT INTO session_entries \
                 (workspace_id, session_id, seq, event_time, entry_kind, payload, schema_version, is_error) \
                 VALUES ($1, $2, $3, $4, 'message', $5, 1, false)",
                &[
                    &wid,
                    &sid,
                    &seq,
                    &us_to_datetime(event_time_us + 1),
                    &payload_foreign,
                ],
            )
            .await
            .unwrap();

        // The exact post-insert comparison (overlap_conflict_seq over the
        // written range) must report the seq: our row is no longer the
        // winner. append_located would fail closed with a conflict instead
        // of advertising a location the read path would not pick.
        let prepped = vec![(
            seq,
            us_to_datetime(event_time_us),
            "message".to_owned(),
            serde_json::to_string(&entry).unwrap(),
            false,
        )];
        let conflict = session
            .overlap_conflict_seq(&prepped, seq, seq)
            .await
            .unwrap();
        assert_eq!(conflict, Some(seq), "superseded row must fail closed");
        // The logical read path agrees: the foreign row wins.
        let loaded = session.load().await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(matches!(
            &loaded[0],
            SessionEntry::Message { message: Message::User { content, .. } } if content == "foreign"
        ));
    }

    /// Exact-key read with multiple physical rows at the pinned key:
    /// identical duplicates fold and resolve; a DIVERGENT duplicate fails
    /// closed with integrity even though the signed row exists (the
    /// arbitrary-row `query_opt` behavior would be ambiguous).
    #[tokio::test]
    async fn read_field_exact_key_folds_identical_and_rejects_divergent_duplicates() {
        use crate::output_receipt::{FieldId, issue_legacy_for_test, verify_legacy_for_test};
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-exactdup-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        let entry: SessionEntry = Message::User {
            content: "dup".into(),
            images: vec![],
        }
        .into();
        let locs = session
            .append_located(std::slice::from_ref(&entry))
            .await
            .unwrap();
        let loc = locs[0].clone();
        let crate::session_store::LocatedKey::Greptime { seq, event_time_us } = loc.key else {
            panic!("greptime location");
        };
        let payload = serde_json::to_string(&entry).unwrap();

        // Identical duplicate at the exact same key (idempotent retry at
        // the same microsecond): folds, receipt resolves.
        session
            .client
            .execute(
                "INSERT INTO session_entries \
                 (workspace_id, session_id, seq, event_time, entry_kind, payload, schema_version, is_error) \
                 VALUES ($1, $2, $3, $4, 'message', $5, 1, false)",
                &[&wid, &sid, &seq, &us_to_datetime(event_time_us), &payload],
            )
            .await
            .unwrap();
        let receipt = issue_legacy_for_test(&loc, FieldId::UserContent, "dup".len());
        let bytes = session
            .read_field(&verify_legacy_for_test(&receipt).unwrap())
            .await
            .unwrap();
        assert_eq!(bytes, b"dup");

        // A DIVERGENT duplicate at the exact same key: the signed row
        // exists, but the key is ambiguous — fail closed.
        let foreign: SessionEntry = Message::User {
            content: "divergent".into(),
            images: vec![],
        }
        .into();
        session
            .client
            .execute(
                "INSERT INTO session_entries \
                 (workspace_id, session_id, seq, event_time, entry_kind, payload, schema_version, is_error) \
                 VALUES ($1, $2, $3, $4, 'message', $5, 1, false)",
                &[
                    &wid,
                    &sid,
                    &seq,
                    &us_to_datetime(event_time_us),
                    &serde_json::to_string(&foreign).unwrap(),
                ],
            )
            .await
            .unwrap();
        let err = session
            .read_field(&verify_legacy_for_test(&receipt).unwrap())
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("divergent"),
            "divergent duplicates must fail closed: {err:#}"
        );
    }

    /// The located loader hashes the EXACT raw stored payload bytes (the
    /// same bytes `read_field` re-hashes): a whitespace/key-order variant
    /// stored in the DB must still produce a receipt that resolves.
    #[tokio::test]
    async fn load_located_hashes_exact_raw_payload_bytes() {
        use crate::output_receipt::{FieldId, issue_legacy_for_test, verify_legacy_for_test};
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-rawhash-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // Externally-tagged Message inside an internally-tagged entry:
        // reordered keys + whitespace, same entry, different raw bytes.
        let raw = r#"{ "message": { "User": { "images": [ ], "content": "variant" } }, "type": "message" }"#;
        session
            .client
            .execute(
                "INSERT INTO session_entries \
                 (workspace_id, session_id, seq, event_time, entry_kind, payload, schema_version, is_error) \
                 VALUES ($1, $2, 0, $3, 'message', $4, 1, false)",
                &[
                    &wid,
                    &sid,
                    &us_to_datetime(next_event_time_us()),
                    &raw,
                ],
            )
            .await
            .unwrap();

        let located = session.load_located().await.unwrap();
        assert_eq!(located.len(), 1);
        let (loc, entry) = &located[0];
        assert!(
            matches!(
                entry,
                SessionEntry::Message { message: Message::User { content, .. } } if content == "variant"
            ),
            "variant must deserialize to the same entry"
        );
        assert_eq!(
            loc.entry_hash,
            crate::session_store::entry_payload_hash(raw),
            "loader must hash the exact raw stored payload"
        );
        // A receipt issued against that location resolves (under the old
        // re-serialization hashing it would fail integrity).
        let receipt = issue_legacy_for_test(loc, FieldId::UserContent, "variant".len());
        let bytes = session
            .read_field(&verify_legacy_for_test(&receipt).unwrap())
            .await
            .unwrap();
        assert_eq!(bytes, b"variant");
    }

    /// The tolerances of the direct history search, on raw stored payloads:
    ///
    /// - a needle carrying `%`, `_`, a backslash, a real newline and a
    ///   multi-byte character still matches EXACTLY — the SQL side is only a
    ///   candidate superset (JSON-escaped lines plus the `\u` / `\/` spellings),
    ///   and Rust decides;
    /// - a payload that is not JSON at all (seq 9) neither breaks the query nor
    ///   matches: it is simply unsearchable, while an EXACT `seq` read of it
    ///   still reports the decode error;
    /// - logical-entry semantics hold: seq 4 keeps an older needle-matching
    ///   version and a newer `replacement`, and only the WINNER can be a
    ///   result — so the superseded match must not surface (the sibling
    ///   `history_search_does_not_count_a_superseded_match` pins the same rule).
    #[tokio::test]
    async fn history_search_matches_escapes_tolerates_bad_json_and_keeps_winners() {
        let conn = conn_str();
        if conn == "skipped" {
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-history-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        let needle = "Needle % _ \\ line\n☃";
        session
            .append(&[Message::User {
                content: needle.into(),
                images: vec![],
            }
            .into()])
            .await
            .unwrap();
        session.client.execute(
            "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,9,$3,'message',$4,1,false)",
            &[&wid,&sid,&us_to_datetime(next_event_time_us()),&"not json"],
        ).await.unwrap();
        // Two physical versions of seq 4: the OLD one carries the needle, the NEW
        // one is `replacement`. Append mode keeps both rows, but a search returns
        // LOGICAL entries, so only the winner can match — and it does not.
        let old = us_to_datetime(next_event_time_us());
        let new = us_to_datetime(next_event_time_us());
        session.client.execute(
            "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,4,$3,'message',$4,1,false),($1,$2,4,$5,'message',$6,1,false)",
            &[&wid,&sid,&old,&r#"{"type":"message","message":{"User":{"content":"Needle % _ \\ line\n☃"}}}"#,&new,&r#"{"type":"message","message":{"User":{"content":"replacement"}}}"#],
        ).await.unwrap();
        let tied = us_to_datetime(next_event_time_us());
        let notice = r#"{"type":"notice","text":"Needle % _ \\ line\n☃"}"#;
        let assistant = serde_json::to_string(&SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: Some(needle.into()),
                tool_calls: vec![],
                reasoning: None,
            }),
        })
        .unwrap();
        session.client.execute(
            "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,3,$3,'notice',$4,1,false),($1,$2,2,$5,'message',$6,1,false),($1,$2,1,$7,'notice',$4,1,false),($1,$2,1,$7,'notice',$4,1,false)",
            &[&wid,&sid,&us_to_datetime(next_event_time_us()),&notice,&us_to_datetime(next_event_time_us()),&assistant,&tied],
        ).await.unwrap();
        let found = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec![needle.into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 5,
            })
            .await
            .unwrap();
        // Every matching, non-superseded entry is present exactly once — seq 3's
        // notice, seq 2's assistant text, the folded tied pair at seq 1 and the
        // appended User turn at seq 0 — while the superseded needle version at
        // seq 4 and the undecodable row at seq 9 are not. The page is ordered by
        // event time (this session's timestamps are allocated by the test), so
        // the assertion is on the SET, not on that incidental order.
        let mut found_seqs = found.iter().map(|entry| entry.seq).collect::<Vec<_>>();
        found_seqs.sort_unstable();
        assert_eq!(
            found_seqs,
            vec![0, 1, 2, 3],
            "exactly the logical winners of the matching entries are returned, once each"
        );
        assert!(
            !found.iter().any(|entry| entry.seq == 4),
            "a superseded version never stands in for its winner"
        );
        assert!(
            !found.iter().any(|entry| entry.seq == 9),
            "an undecodable payload is unsearchable, not a result"
        );
        let first = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec![needle.into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 1,
            })
            .await
            .unwrap();
        let second = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec![needle.into()],
                match_all: true,
                main_sessions_only: false,
                after: Some((wid.clone(), sid.clone(), first[0].seq)),
                after_event_time: first[0].event_time,
                exact_seq: None,
                limit: 1,
            })
            .await
            .unwrap();
        assert_ne!(second[0].seq, first[0].seq);
        let other_workspace = format!("{wid}-other");
        session.client.execute(
            "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,'other',0,$2,'notice',$3,1,false)",
            &[&other_workspace, &us_to_datetime(next_event_time_us()), &notice],
        ).await.unwrap();
        let cross_first = session
            .query_history(&HistoryQuery {
                workspace_id: None,
                session_id: None,
                terms: vec![needle.into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 1,
            })
            .await
            .unwrap();
        let cross_second = session
            .query_history(&HistoryQuery {
                workspace_id: None,
                session_id: None,
                terms: vec![needle.into()],
                match_all: true,
                main_sessions_only: false,
                after: Some((
                    cross_first[0].workspace_id.clone(),
                    cross_first[0].session_id.clone(),
                    cross_first[0].seq,
                )),
                after_event_time: cross_first[0].event_time,
                exact_seq: None,
                limit: 1,
            })
            .await
            .unwrap();
        assert_ne!(cross_first[0].event_time, cross_second[0].event_time);

        // `json_get_string` cannot render the tool_calls array itself (a
        // container renders as NULL, verified against GreptimeDB 1.2.0), so
        // the projection reads each call BY INDEX, which returns the stored
        // `name`/`arguments` strings verbatim — the exact JSONL/SQLite
        // search surface. The turn also carries text, so an argument-only
        // match proves the projection does not stop at the first non-empty
        // segment.
        let tool_call = serde_json::to_string(&SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: Some("contentonlymarker".into()),
                tool_calls: vec![crate::agent::ToolCall {
                    id: "call_1".into(),
                    name: "write_file".into(),
                    arguments: r#"{"path":"/tmp/x","content":"toolneedle"}"#.into(),
                }],
                reasoning: Some(r#"reasononly "quoted reasoning""#.into()),
            }),
        })
        .unwrap();
        let tool_result = serde_json::to_string(&SessionEntry::Message {
            message: Message::Tool {
                call_id: "call_1".into(),
                name: "write_file".into(),
                content: "toolneedle".into(),
                images: vec![],
                is_error: false,
                synthetic: false,
            },
        })
        .unwrap();
        session
            .client
            .execute(
                "INSERT INTO session_entries (workspace_id, session_id, seq, event_time, entry_kind, payload, schema_version, is_error) VALUES ($1,$2,12,$3,'message',$4,1,false),($1,$2,13,$5,'message',$6,1,false)",
                &[
                    &wid,
                    &sid,
                    &us_to_datetime(next_event_time_us()),
                    &tool_call,
                    &us_to_datetime(next_event_time_us()),
                    &tool_result,
                ],
            )
            .await
            .unwrap();
        let rendered = session
            .client
            .query(
                "SELECT json_get_string(TRY_CAST(payload AS BYTEA),'message.Assistant.tool_calls') AS array_text, json_get_string(TRY_CAST(payload AS BYTEA),'message.Assistant.tool_calls[0].name') AS first_name, json_get_string(TRY_CAST(payload AS BYTEA),'message.Assistant.tool_calls[0].arguments') AS first_argument FROM session_entries WHERE workspace_id=$1 AND session_id=$2 AND seq=12",
                &[&wid, &sid],
            )
            .await
            .unwrap();
        let array_text: Option<String> = rendered[0].get("array_text");
        assert!(
            array_text.is_none(),
            "json_get_string must still render the tool_calls array as NULL: {array_text:?}"
        );
        let first_name: Option<String> = rendered[0].get("first_name");
        assert_eq!(
            first_name.as_deref(),
            Some("write_file"),
            "indexed extraction must return the stored call name"
        );
        let first_argument: Option<String> = rendered[0].get("first_argument");
        assert_eq!(
            first_argument.as_deref(),
            Some(r#"{"path":"/tmp/x","content":"toolneedle"}"#),
            "indexed extraction must return the stored argument string unescaped"
        );

        let tool_calls = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec!["toolneedle".into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap();
        assert_eq!(
            tool_calls.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![12],
            "argument-only fragment matches the turn that also has text; the Tool result with the same word does not"
        );
        // Real quotes match the stored argument string literally, the same
        // way JSONL/SQLite do (no escaped-needle compensation needed).
        let quoted_argument = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec![r#""path":"/tmp/x""#.into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap();
        assert_eq!(
            quoted_argument
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![12],
            "quoted argument fragment matches literally"
        );
        // Field names and call ids are not part of the search surface: the
        // serialized Assistant object used to expose both, so a marker living
        // only in `tool_calls[].id` matched, and a bare `content` needle hit
        // the `"content":null` field name of every assistant turn. This turn
        // is tool-call-only and its stored arguments contain neither word.
        let id_only_turn = serde_json::to_string(&SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![crate::agent::ToolCall {
                    id: "idonlymarker".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"echo hi"}"#.into(),
                }],
                reasoning: None,
            }),
        })
        .unwrap();
        session
            .client
            .execute(
                "INSERT INTO session_entries (workspace_id, session_id, seq, event_time, entry_kind, payload, schema_version, is_error) VALUES ($1,$2,11,$3,'message',$4,1,false)",
                &[
                    &wid,
                    &sid,
                    &us_to_datetime(next_event_time_us()),
                    &id_only_turn,
                ],
            )
            .await
            .unwrap();
        let id_only = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec!["idonlymarker".into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap();
        assert!(
            id_only.is_empty(),
            "a marker that only exists in tool_calls[].id must not be searchable"
        );
        let field_names = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec!["tool_calls".into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap();
        assert!(
            field_names.is_empty(),
            "the `tool_calls` field name must not be searchable"
        );
        // Seq 12 stores the word `content` (assistant text and arguments);
        // seq 11 is tool-call-only, so its `"content":null` field name must
        // not put it on this list.
        let content_word = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec!["content".into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap();
        assert_eq!(
            content_word
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![12],
            "the bare word `content` matches only turns that genuinely store it"
        );
        // The stored argument string must be searchable verbatim.
        // Re-rendering the whole Assistant object doubles every `\` and every
        // `\n`, so the normal write_file payload (a Windows path, an escaped
        // newline) stopped matching while JSONL/SQLite still matched it.
        let windows_call = serde_json::to_string(&SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![crate::agent::ToolCall {
                    id: "call_win".into(),
                    name: "write_file".into(),
                    arguments: r#"{"path":"C:\\Users\\me\\new.txt","content":"line1\nline2"}"#
                        .into(),
                }],
                reasoning: None,
            }),
        })
        .unwrap();
        session
            .client
            .execute(
                "INSERT INTO session_entries (workspace_id, session_id, seq, event_time, entry_kind, payload, schema_version, is_error) VALUES ($1,$2,14,$3,'message',$4,1,false)",
                &[
                    &wid,
                    &sid,
                    &us_to_datetime(next_event_time_us()),
                    &windows_call,
                ],
            )
            .await
            .unwrap();
        for (needle, what) in [
            (
                r#"C:\\Users\\me\\new.txt"#,
                "a Windows path with escaped backslashes",
            ),
            (r#"line1\nline2"#, "an escaped newline"),
        ] {
            let verbatim = session
                .query_history(&HistoryQuery {
                    workspace_id: Some(wid.clone()),
                    session_id: Some(sid.clone()),
                    terms: vec![needle.into()],
                    match_all: true,
                    main_sessions_only: false,
                    after: None,
                    after_event_time: None,
                    exact_seq: None,
                    limit: 4,
                })
                .await
                .unwrap();
            assert_eq!(
                verbatim.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
                vec![14],
                "{what} must match the stored argument string verbatim"
            );
        }
        let content_only = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec!["contentonlymarker".into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap();
        assert_eq!(
            content_only
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![12],
            "the same turn's assistant text stays searchable"
        );
        let reasoning = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec!["reasononly".into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap();
        assert!(
            reasoning.is_empty(),
            "reasoning stays out of the search projection"
        );
        // Reasoning never enters the projection at all (no regexp stripping
        // step), so neither a bare nor a quoted reasoning fragment matches.
        let quoted_reasoning = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec![r#""quoted reasoning""#.into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap();
        assert!(
            quoted_reasoning.is_empty(),
            "quoted reasoning stays out of the search projection"
        );

        let selected_bad = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid),
                session_id: Some(sid),
                terms: vec![],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: Some(9),
                limit: 1,
            })
            .await
            .unwrap_err();
        assert!(selected_bad.to_string().contains("cannot decode"));
    }

    /// A store-wide exact read must reach the SECOND workspace even when the
    /// first one carries dozens of superseded versions: winners are resolved in
    /// SQL (`DISTINCT ON (workspace_id)`), so the two-row ambiguity window can
    /// never be filled up by one workspace's history.
    #[tokio::test]
    async fn history_exact_read_sees_every_workspace_through_many_versions() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let first = format!("{}-a", workspace_id());
        let second = format!("{}-b", workspace_id());
        let sid = format!("test-gt-history-amb-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &first, &sid).await.unwrap();
        // The FIRST workspace gets 70 superseded versions of seq 0 …
        for version in 0..70i64 {
            session
                .client
                .execute(
                    "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,0,$3,'notice',$4,1,false)",
                    &[
                        &first,
                        &sid,
                        &us_to_datetime(1_000_000 + version),
                        &serde_json::to_string(&SessionEntry::Notice {
                            text: format!("old {version}"),
                        })
                        .unwrap(),
                    ],
                )
                .await
                .unwrap();
        }
        // … plus the winner, and the SECOND workspace holds the same seq once.
        for (workspace, text) in [(&first, "first winner"), (&second, "second winner")] {
            session
                .client
                .execute(
                    "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,0,$3,'notice',$4,1,false)",
                    &[
                        workspace,
                        &sid,
                        &us_to_datetime(next_event_time_us()),
                        &serde_json::to_string(&SessionEntry::Notice {
                            text: (*text).to_owned(),
                        })
                        .unwrap(),
                    ],
                )
                .await
                .unwrap();
        }

        let store_wide = session
            .query_history(&HistoryQuery {
                workspace_id: None,
                session_id: Some(sid.clone()),
                terms: vec![],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: Some(0),
                limit: 2,
            })
            .await
            .unwrap();
        let mut workspaces = store_wide
            .iter()
            .map(|entry| entry.workspace_id.clone())
            .collect::<Vec<_>>();
        workspaces.sort();
        assert_eq!(
            workspaces,
            vec![first.clone(), second.clone()],
            "both workspaces must be visible, so the caller can report the ambiguity"
        );
        // And each of them is that workspace's NEWEST version, not an old one.
        for entry in &store_wide {
            let SessionEntry::Notice { text } = &entry.entry else {
                panic!("expected a notice");
            };
            assert!(
                text.ends_with("winner"),
                "a superseded version must never win: {text}"
            );
        }
        // Naming the workspace selects exactly its own winner.
        let scoped = session
            .query_history(&HistoryQuery {
                workspace_id: Some(second.clone()),
                session_id: Some(sid.clone()),
                terms: vec![],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: Some(0),
                limit: 1,
            })
            .await
            .unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].workspace_id, second);
    }

    /// An exact read decides the WINNER before anything is decoded: a stale bad
    /// payload in an older version of the same seq must not mask the good one.
    #[tokio::test]
    async fn history_exact_read_ignores_a_stale_bad_payload() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-history-bad-old-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        session
            .client
            .execute(
                "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,0,$3,'notice',$4,1,false)",
                &[&wid, &sid, &us_to_datetime(1_000_000), &"not json"],
            )
            .await
            .unwrap();
        session
            .client
            .execute(
                "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,0,$3,'notice',$4,1,false)",
                &[
                    &wid,
                    &sid,
                    &us_to_datetime(next_event_time_us()),
                    &serde_json::to_string(&SessionEntry::Notice {
                        text: "good winner".into(),
                    })
                    .unwrap(),
                ],
            )
            .await
            .unwrap();
        let found = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec![],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: Some(0),
                limit: 1,
            })
            .await
            .unwrap();
        assert_eq!(found.len(), 1, "the good winner must be readable");
        let SessionEntry::Notice { text } = &found[0].entry else {
            panic!("expected a notice");
        };
        assert_eq!(text, "good winner");
    }

    /// A superseded version can MATCH while its winner does not. It must be
    /// dropped before it counts, so paging never ends with a trailing empty
    /// page (the old code counted such a row toward `limit+1`).
    #[tokio::test]
    async fn history_search_does_not_count_a_superseded_match() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-history-lastold-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        // seq 0 and 1: newest versions match the needle.
        for seq in 0..2i64 {
            session
                .client
                .execute(
                    "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,$3,$4,'notice',$5,1,false)",
                    &[
                        &wid,
                        &sid,
                        &seq,
                        &us_to_datetime(next_event_time_us()),
                        &serde_json::to_string(&SessionEntry::Notice {
                            text: format!("needle {seq}"),
                        })
                        .unwrap(),
                    ],
                )
                .await
                .unwrap();
        }
        // seq 2: the OLD version matches, the newest one does not.
        session
            .client
            .execute(
                "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,2,$3,'notice',$4,1,false)",
                &[
                    &wid,
                    &sid,
                    &us_to_datetime(1_000_000),
                    &serde_json::to_string(&SessionEntry::Notice {
                        text: "needle stale".into(),
                    })
                    .unwrap(),
                ],
            )
            .await
            .unwrap();
        session
            .client
            .execute(
                "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,2,$3,'notice',$4,1,false)",
                &[
                    &wid,
                    &sid,
                    &us_to_datetime(next_event_time_us()),
                    &serde_json::to_string(&SessionEntry::Notice {
                        text: "rewritten without the marker".into(),
                    })
                    .unwrap(),
                ],
            )
            .await
            .unwrap();

        let mut after: Option<(String, String, i64)> = None;
        let mut after_time = None;
        let mut seen = Vec::new();
        let mut pages = 0;
        loop {
            pages += 1;
            assert!(pages <= 6, "paging must terminate");
            let page = session
                .query_history(&HistoryQuery {
                    workspace_id: Some(wid.clone()),
                    session_id: Some(sid.clone()),
                    terms: vec!["needle".into()],
                    match_all: true,
                    main_sessions_only: false,
                    after: after.clone(),
                    after_event_time: after_time,
                    exact_seq: None,
                    limit: 1,
                })
                .await
                .unwrap();
            assert!(
                !page.is_empty(),
                "page {pages} is empty: a superseded match must not cost an extra page"
            );
            let last = page.last().expect("non-empty page");
            seen.extend(page.iter().map(|entry| entry.seq));
            if seen == vec![1, 0] {
                break;
            }
            after = Some((last.workspace_id.clone(), last.session_id.clone(), last.seq));
            after_time = last.event_time;
        }
        assert_eq!(
            seen,
            vec![1, 0],
            "only newest versions count; the stale match at seq 2 never appears"
        );
    }

    /// Rows tied on the whole `(workspace, session, seq, event_time)` key: an
    /// idempotent retry folds into ONE logical entry (never a duplicate across a
    /// `limit=1` page boundary), and DIVERGENT payloads at that key fail closed
    /// with the load path's own rule instead of silently picking one.
    #[tokio::test]
    async fn history_search_folds_tied_four_tuple_rows() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let same_sid = format!("test-gt-history-tied-{}", crate::session::new_id());
        let same = GreptimeSession::connect(&conn, &wid, &same_sid)
            .await
            .unwrap();
        let tied = us_to_datetime(next_event_time_us());
        for seq in 0..3i64 {
            // Two IDENTICAL rows at the same timestamp: an idempotent retry.
            for _ in 0..2 {
                same.client
                    .execute(
                        "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,$3,$4,'notice',$5,1,false)",
                        &[
                            &wid,
                            &same_sid,
                            &seq,
                            &tied,
                            &serde_json::to_string(&SessionEntry::Notice {
                                text: format!("tied {seq}"),
                            })
                            .unwrap(),
                        ],
                    )
                    .await
                    .unwrap();
            }
        }
        let mut after: Option<(String, String, i64)> = None;
        let mut after_time = None;
        let mut seen = Vec::new();
        for _ in 0..6 {
            let page = same
                .query_history(&HistoryQuery {
                    workspace_id: Some(wid.clone()),
                    session_id: Some(same_sid.clone()),
                    terms: vec![],
                    match_all: true,
                    main_sessions_only: false,
                    after: after.clone(),
                    after_event_time: after_time,
                    exact_seq: None,
                    limit: 1,
                })
                .await
                .unwrap();
            let Some(last) = page.last() else { break };
            seen.extend(page.iter().map(|entry| entry.seq));
            after = Some((last.workspace_id.clone(), last.session_id.clone(), last.seq));
            after_time = last.event_time;
        }
        assert_eq!(
            seen,
            vec![2, 1, 0],
            "identical tied rows fold to one entry and a one-row page never repeats"
        );

        // The counting bug shows with a page big enough to hold BOTH tied rows:
        // `limit = 2` must still be [2, 1], not [2, 2].
        let two = same
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(same_sid.clone()),
                terms: vec![],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 2,
            })
            .await
            .unwrap();
        assert_eq!(
            two.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![2, 1],
            "a retried row must not occupy a second slot of the page"
        );

        // And through the tool: a page with room for all three logical entries
        // (the tool asks for limit+1) carries no phantom `next_cursor`.
        let root = std::path::Path::new("/tmp/e-agent-test");
        let store = crate::session_store::SessionStore::connect(
            &crate::config::SessionBackend::Greptime { conn: conn.clone() },
            root,
            &same_sid,
        )
        .await
        .unwrap();
        let body: serde_json::Value = serde_json::from_str(
            &crate::tools::history::execute(
                &store,
                root,
                &same_sid,
                &serde_json::json!({"action":"list","session_id":same_sid,"limit":3}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["entries"].as_array().unwrap().len(),
            3,
            "three logical entries, not six physical rows: {body}"
        );
        assert!(
            body["next_cursor"].is_null(),
            "a retried row must not invent a next page: {body}"
        );

        // Divergent payloads at the very same key: fail closed.
        let divergent_sid = format!("test-gt-history-div-{}", crate::session::new_id());
        let divergent = GreptimeSession::connect(&conn, &wid, &divergent_sid)
            .await
            .unwrap();
        let tied = us_to_datetime(next_event_time_us());
        for text in ["variant a", "variant b"] {
            divergent
                .client
                .execute(
                    "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,0,$3,'notice',$4,1,false)",
                    &[
                        &wid,
                        &divergent_sid,
                        &tied,
                        &serde_json::to_string(&SessionEntry::Notice {
                            text: text.to_owned(),
                        })
                        .unwrap(),
                    ],
                )
                .await
                .unwrap();
        }
        let error = divergent
            .query_history(&HistoryQuery {
                workspace_id: Some(wid),
                session_id: Some(divergent_sid),
                terms: vec![],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("divergent physical duplicates"),
            "a tied key with different payloads must fail closed: {error}"
        );
    }

    /// `exact_seq` is enforced IN SQL: without the workspace it must still
    /// return only that seq (one row per matching workspace), never "the newest
    /// row of the session" — which is what a read used to get back.
    #[tokio::test]
    async fn history_exact_seq_never_returns_another_seq() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-history-exact-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        let entries = (0..4)
            .map(|seq| {
                (
                    seq,
                    us_to_datetime(next_event_time_us()),
                    "notice".to_owned(),
                    serde_json::to_string(&SessionEntry::Notice {
                        text: format!("row {seq}"),
                    })
                    .unwrap(),
                    false,
                )
            })
            .collect::<Vec<_>>();
        session.insert_prepped(&entries).await.unwrap();

        let scoped = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec![],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: Some(1),
                limit: 1,
            })
            .await
            .unwrap();
        assert_eq!(
            scoped.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![1]
        );
        // No workspace named: still exactly seq 1, one row per workspace.
        let store_wide = session
            .query_history(&HistoryQuery {
                workspace_id: None,
                session_id: Some(sid.clone()),
                terms: vec![],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: Some(1),
                limit: 2,
            })
            .await
            .unwrap();
        assert_eq!(
            store_wide.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![1],
            "an unqualified exact read must not fall back to another seq"
        );
        assert_eq!(store_wide[0].workspace_id, wid);
    }

    /// Append mode keeps superseded versions of a `(workspace, session, seq)`.
    /// The SQL folds each group onto its newest `event_time`, so paging returns
    /// LOGICAL entries: a page boundary can neither repeat nor skip one.
    #[tokio::test]
    async fn history_search_pages_logical_entries_across_superseded_versions() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-history-fold-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        for seq in 0..6i64 {
            for version in 0..2u8 {
                let payload = serde_json::to_string(&SessionEntry::Notice {
                    text: format!("entry {seq} v{version}"),
                })
                .unwrap();
                session
                    .client
                    .execute(
                        "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,$3,$4,'notice',$5,1,false)",
                        &[
                            &wid,
                            &sid,
                            &seq,
                            &us_to_datetime(next_event_time_us()),
                            &payload,
                        ],
                    )
                    .await
                    .unwrap();
            }
        }
        let mut after: Option<(String, String, i64)> = None;
        let mut after_time = None;
        let mut seen = Vec::new();
        let mut pages = 0;
        loop {
            pages += 1;
            assert!(pages <= 12, "paging must terminate");
            let page = session
                .query_history(&HistoryQuery {
                    workspace_id: Some(wid.clone()),
                    session_id: Some(sid.clone()),
                    terms: vec![],
                    match_all: true,
                    main_sessions_only: false,
                    after: after.clone(),
                    after_event_time: after_time,
                    exact_seq: None,
                    limit: 4,
                })
                .await
                .unwrap();
            let Some(last) = page.last() else { break };
            for entry in &page {
                seen.push(entry.seq);
            }
            if page.len() < 4 {
                break;
            }
            after = Some((last.workspace_id.clone(), last.session_id.clone(), last.seq));
            after_time = last.event_time;
        }
        assert_eq!(
            seen,
            vec![5, 4, 3, 2, 1, 0],
            "each logical entry appears exactly once, newest first"
        );
    }

    /// One PAGE emits a logical key once, however many identical retried rows
    /// resolve to it — the guard that keeps a duplicate from spending the
    /// tool's `limit+1` extra slot and inventing a `next_cursor`.
    #[test]
    fn a_page_emits_one_logical_key_once() {
        let entry = |workspace: &str, session: &str, seq: i64| HistoryEntry {
            workspace_id: workspace.to_owned(),
            session_id: session.to_owned(),
            seq,
            event_time: None,
            entry: SessionEntry::Notice {
                text: format!("{workspace}/{session}/{seq}"),
            },
        };
        let mut page = Vec::new();
        assert!(!page_already_emits(&page, "w", "s", 7));
        page.push(entry("w", "s", 7));
        assert!(
            page_already_emits(&page, "w", "s", 7),
            "the retried row of the same logical entry must be skipped"
        );
        // Neighbours are untouched: another seq, another session, another
        // workspace are different logical entries.
        assert!(!page_already_emits(&page, "w", "s", 6));
        assert!(!page_already_emits(&page, "w", "other", 7));
        assert!(!page_already_emits(&page, "other", "s", 7));
    }

    /// The candidate predicate is a SUPERSET of the exact matches: it always
    /// carries the `\uXXXX` / `\/` alternatives, so an alternately encoded
    /// payload (`"\u0041BC"` for `ABC`) still reaches the Rust filter. Gating
    /// them on the needle's own characters would silently drop those rows.
    #[test]
    fn candidate_predicate_never_loses_alt_encodings() {
        let terms = vec!["ABC".to_owned()];
        let predicate = history_candidate_predicate(&terms, true);
        for required in [
            "strpos(e.payload,$3::string)>0",
            "chr(92)||'u'",
            "chr(92)||'/'",
        ] {
            assert!(
                predicate.contains(required),
                "the candidate set must stay a superset, missing {required}: {predicate}"
            );
        }
        // A plain list has no term placeholder at all, so the cursor keeps its
        // `$3..` numbering.
        assert_eq!(history_candidate_predicate(&[], true), "");
        // Each further term gets its own numbered clause, joined by the
        // request's AND/OR rule.
        let pairs = vec!["tsid".to_owned(), "hash".to_owned()];
        let and = history_candidate_predicate(&pairs, true);
        let or = history_candidate_predicate(&pairs, false);
        for predicate in [&and, &or] {
            assert!(
                predicate.contains("strpos(e.payload,$3::string)>0"),
                "{predicate}"
            );
            assert!(
                predicate.contains("strpos(e.payload,$4::string)>0"),
                "{predicate}"
            );
        }
        assert!(and.contains(") AND (strpos(e.payload,$4"), "{and}");
        assert!(or.contains(") OR (strpos(e.payload,$4"), "{or}");
        // Every term's clause carries the escape alternatives on its own; a
        // shared `\u` alternative would make OR stricter than the exact filter.
        assert_eq!(and.matches("chr(92)||'u'").count(), 2, "{and}");
        assert_eq!(or.matches("chr(92)||'/").count(), 2, "{or}");
    }

    /// `terms` + `match_all` are the AND/OR join of the same exact literals: the
    /// SQL candidate clauses are joined identically, and the Rust exact filter
    /// reproduces it. A term-count change moves every cursor/page placeholder, so
    /// this also pins the `$k` numbering.
    ///
    /// Every paging case carries the row's `after_event_time` as well as its
    /// `(workspace, session, seq)`: the keyset is event-time ordered, so a cursor
    /// without the timestamp has `$n::timestamp(9) IS NULL` true and is ignored
    /// entirely — a real caller always has both, and this test must too.
    #[tokio::test]
    async fn history_search_joins_terms_with_and_or() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-history-terms-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        let rows = [
            "tsid hash both",
            "tsid only",
            "hash only",
            "neither",
            "TSID HASH upper",
        ];
        for (seq, text) in rows.iter().enumerate() {
            session
                .client
                .execute(
                    "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,$3,$4,'notice',$5,1,false)",
                    &[
                        &wid,
                        &sid,
                        &(seq as i64),
                        &us_to_datetime(next_event_time_us()),
                        &serde_json::to_string(&SessionEntry::Notice {
                            text: (*text).to_owned(),
                        })
                        .unwrap(),
                    ],
                )
                .await
                .unwrap();
        }
        // One bounded page of ENTRIES, so a cursor can reuse the last hit's
        // exact `(workspace, session, seq, event_time)` key.
        async fn page(
            session: &GreptimeSession,
            wid: &str,
            sid: &str,
            terms: &[&str],
            match_all: bool,
            after: Option<&HistoryEntry>,
            limit: usize,
        ) -> Vec<HistoryEntry> {
            session
                .query_history(&HistoryQuery {
                    workspace_id: Some(wid.to_owned()),
                    session_id: Some(sid.to_owned()),
                    terms: terms.iter().map(|term| (*term).to_owned()).collect(),
                    match_all,
                    main_sessions_only: false,
                    after: after
                        .map(|hit| (hit.workspace_id.clone(), hit.session_id.clone(), hit.seq)),
                    after_event_time: after.and_then(|hit| hit.event_time),
                    exact_seq: None,
                    limit,
                })
                .await
                .unwrap()
        }
        async fn seqs(
            session: &GreptimeSession,
            wid: &str,
            sid: &str,
            terms: &[&str],
            match_all: bool,
        ) -> Vec<i64> {
            page(session, wid, sid, terms, match_all, None, 8)
                .await
                .iter()
                .map(|entry| entry.seq)
                .collect()
        }
        let both = ["tsid", "hash"];
        assert_eq!(
            seqs(&session, &wid, &sid, &both, true).await,
            vec![0],
            "AND keeps only the row carrying every literal"
        );
        assert_eq!(
            seqs(&session, &wid, &sid, &both, false).await,
            vec![2, 1, 0],
            "OR keeps every row carrying either literal"
        );
        assert_eq!(
            seqs(&session, &wid, &sid, &["tsid"], true).await,
            vec![1, 0],
            "a single term is unchanged by the join mode"
        );
        assert_eq!(
            seqs(&session, &wid, &sid, &["TSID", "HASH"], true).await,
            vec![4],
            "terms stay case-sensitive"
        );
        // The cursor keeps working when the term count grows: the `$k`
        // numbering follows the terms instead of reusing fixed positions.
        let newest = page(&session, &wid, &sid, &["tsid"], true, None, 1).await;
        assert_eq!(newest.len(), 1);
        assert_eq!(newest[0].seq, 1);
        let rest = page(&session, &wid, &sid, &["tsid"], true, Some(&newest[0]), 8).await;
        assert_eq!(
            rest.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![0],
            "the cursor resumes strictly after the row it names"
        );
        let rest = page(&session, &wid, &sid, &both, false, Some(&newest[0]), 8).await;
        assert_eq!(
            rest.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![0],
            "the same cursor is valid for a two-term OR page"
        );
        // The main-session filter is a constant predicate: with it ON, the same
        // two-term page still resolves every `$k` correctly.
        let filtered = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: both.iter().map(|term| (*term).to_owned()).collect(),
                match_all: false,
                main_sessions_only: true,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 8,
            })
            .await
            .unwrap();
        assert_eq!(
            filtered.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![2, 1, 0],
            "a main-session search is unchanged for main-session rows"
        );
    }

    /// A workspace/global search covers MAIN sessions unless the caller asks for
    /// subagents: the `SUBAGENT_SESSION_PREFIX` fragment is a constant predicate,
    /// so the `$k` numbering of the term candidates and the keyset cursor is
    /// identical either way (this test runs the same two-term page both ways).
    #[tokio::test]
    async fn history_search_hides_subagent_sessions_by_default() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let marker = format!("mainonly-{}", crate::session::new_id());
        let parent = format!("test-gt-main-{}", crate::session::new_id());
        let child = format!("sub-gt-child-{}", crate::session::new_id());
        // Same name with a capital `S`: the convention is case-sensitive, so this
        // is a MAIN session even though it reads like an agent one. (A main
        // session may be NAMED anything, `sub-…` included: the prefix is a
        // convention, not an identity.)
        let capital = format!("Sub-gt-main-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &parent)
            .await
            .unwrap();
        for sid in [&parent, &child, &capital] {
            session
                .client
                .execute(
                    "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,0,$3,'notice',$4,1,false)",
                    &[
                        &wid,
                        sid,
                        &us_to_datetime(next_event_time_us()),
                        &serde_json::to_string(&SessionEntry::Notice {
                            text: format!("{marker} main"),
                        })
                        .unwrap(),
                    ],
                )
                .await
                .unwrap();
        }
        let scan = |main_sessions_only: bool, include_term: bool| {
            let session = &session;
            let marker = marker.clone();
            let wid = wid.clone();
            async move {
                session
                    .query_history(&HistoryQuery {
                        workspace_id: Some(wid),
                        session_id: None,
                        terms: if include_term {
                            vec![marker, "main".to_owned()]
                        } else {
                            vec![marker]
                        },
                        match_all: true,
                        main_sessions_only,
                        after: None,
                        after_event_time: None,
                        exact_seq: None,
                        limit: 8,
                    })
                    .await
                    .unwrap()
                    .iter()
                    .map(|entry| entry.session_id.clone())
                    // The page order is event-time first; compare as a set so a
                    // timestamp tie cannot make this test flaky.
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
            }
        };
        let mut mains = [parent.clone(), capital.clone()];
        mains.sort();
        let mut all = [parent.clone(), child.clone(), capital.clone()];
        all.sort();
        assert_eq!(
            scan(true, false).await,
            mains.to_vec(),
            "a default page holds the main sessions — including the capital-`S`              name — and no subagent transcript"
        );
        assert_eq!(
            scan(false, false).await,
            all.to_vec(),
            "subagent transcripts are back when they are requested"
        );
        // Two terms: the fragment must not disturb the numbered candidates.
        assert_eq!(scan(true, true).await, mains.to_vec());
        assert_eq!(
            scan(false, true).await,
            all.to_vec(),
            "the constant filter leaves the candidate numbering untouched"
        );
        // A session-scoped read names its session, so the filter is not applied
        // there — a `sub-` session's own entries stay readable.
        let named = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid),
                session_id: Some(child),
                terms: vec![marker],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 8,
            })
            .await
            .unwrap();
        assert_eq!(named.len(), 1, "a named subagent session is still readable");
    }

    /// A payload written with `\uXXXX` escapes stays searchable for the plain
    /// needle — the exact-match filter must never see a smaller candidate set
    /// than the real matches.
    #[tokio::test]
    async fn history_search_finds_alt_escaped_payloads() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let marker = format!("alt-{}", crate::session::new_id());
        let sid = format!("test-gt-history-alt-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        // `"\u0041BC-<marker>"` decodes to `ABC-<marker>`; the needle therefore
        // only exists in the payload in its ESCAPED spelling.
        session
            .client
            .execute(
                "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,0,$3,'message',$4,1,false)",
                &[
                    &wid,
                    &sid,
                    &us_to_datetime(next_event_time_us()),
                    &format!(r#"{{"type":"message","message":{{"User":{{"content":"ABC-{marker}"}}}}}}"#),
                ],
            )
            .await
            .unwrap();
        let found = session
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(sid.clone()),
                terms: vec![format!("ABC-{marker}")],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap();
        assert_eq!(
            found.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![0],
            "an ASCII needle must still match its \\uXXXX spelling"
        );

        // The oracle's exact case: the stored payload holds `\u0041BC` and the
        // needle is the bare `ABC`. A dedicated session keeps the assertion
        // independent of everything else in the shared workspace.
        let bare_sid = format!("test-gt-history-alt-bare-{}", crate::session::new_id());
        let bare = GreptimeSession::connect(&conn, &wid, &bare_sid)
            .await
            .unwrap();
        bare.client
            .execute(
                "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,0,$3,'message',$4,1,false)",
                &[
                    &wid,
                    &bare_sid,
                    &us_to_datetime(next_event_time_us()),
                    &r#"{"type":"message","message":{"User":{"content":"\u0041BC"}}}"#,
                ],
            )
            .await
            .unwrap();
        let bare_found = bare
            .query_history(&HistoryQuery {
                workspace_id: Some(wid.clone()),
                session_id: Some(bare_sid.clone()),
                terms: vec!["ABC".into()],
                match_all: true,
                main_sessions_only: false,
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap();
        assert_eq!(
            bare_found.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![0],
            "a payload written as \\u0041BC must match the plain needle ABC"
        );
    }

    /// Regression for the broad-candidate / exact-filter search: the SQL side
    /// is only a superset (JSON-escaped needle lines against the raw payload),
    /// so the Rust pass must reproduce the shared `searchable_content` surface
    /// exactly — a raw-payload match in reasoning, a call id, a tool result, a
    /// system/compaction/background entry or a field name is not a result —
    /// while argument and name matches beyond the former 8-index projection
    /// still are, and a full candidate page of false positives never hides an
    /// older real hit.
    #[tokio::test]
    async fn history_search_filters_broad_candidates_exactly() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let prep = |entries: &[SessionEntry]| {
            entries
                .iter()
                .enumerate()
                .map(|(seq, entry)| {
                    (
                        seq as i64,
                        us_to_datetime(next_event_time_us()),
                        entry_kind(entry).to_string(),
                        serde_json::to_string(entry).unwrap(),
                        is_error(entry),
                    )
                })
                .collect::<Vec<_>>()
        };
        async fn search(
            session: &GreptimeSession,
            wid: &str,
            sid: &str,
            query: &str,
            limit: usize,
        ) -> Vec<i64> {
            session
                .query_history(&HistoryQuery {
                    workspace_id: Some(wid.to_owned()),
                    session_id: Some(sid.to_owned()),
                    terms: vec![query.to_owned()],
                    match_all: true,
                    main_sessions_only: false,
                    after: None,
                    after_event_time: None,
                    exact_seq: None,
                    limit,
                })
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.seq)
                .collect()
        }

        // ---- The exact surface with the matches at tool-call index 9 and
        // index 19 out of 20 calls (the former projection stopped at index 7):
        // 0  assistant, call 9 arguments (escaped path + literal \n + marker)
        //    and call 19 name carry the only real matches
        // 1  tool result  — raw candidate, never searchable
        // 2  assistant    — marker only in reasoning and in the call id
        // 3  system       — system content is not searchable
        // 4  compaction   — summaries are not searchable
        // 5  background   — completions ARE searchable (the only copy of a
        //                   subagent's final receipt)
        // 6  user         — real match
        // 7  notice       — real match
        let marker = format!("exact-{}", crate::session::new_id());
        let name_marker = format!("name-{}", crate::session::new_id());
        let cross = format!("cross-{}", crate::session::new_id());
        let escaped = r#"C:\\tmp\\dir"#;
        let escaped_needle = format!(r#""path":"{escaped}""#);
        let verbatim_needle = r#"line1\nline2"#;
        let calls = (0..20)
            .map(|index| crate::agent::ToolCall {
                id: format!("call-{index}"),
                name: if index == 19 {
                    format!("tool-{name_marker}")
                } else {
                    format!("tool-{index}")
                },
                arguments: if index == 9 {
                    format!(
                        r#"{{"path":"{escaped}","content":"line1\nline2","payload":"{marker}"}}"#
                    )
                } else {
                    format!(r#"{{"command":"echo {index}"}}"#)
                },
            })
            .collect::<Vec<_>>();
        let entries = vec![
            SessionEntry::Message {
                message: Message::Assistant(AssistantMessage {
                    content: Some("plain".into()),
                    tool_calls: calls,
                    reasoning: None,
                }),
            },
            SessionEntry::Message {
                message: Message::Tool {
                    call_id: "call-x".into(),
                    name: "bash".into(),
                    content: format!("{marker} {name_marker} {escaped_needle} {verbatim_needle}"),
                    is_error: false,
                    synthetic: false,
                    images: vec![],
                },
            },
            SessionEntry::Message {
                message: Message::Assistant(AssistantMessage {
                    content: Some("unrelated".into()),
                    tool_calls: vec![crate::agent::ToolCall {
                        id: format!("call-{marker}"),
                        name: "bash".into(),
                        arguments: r#"{"command":"echo hi"}"#.into(),
                    }],
                    reasoning: Some(format!("{marker} {name_marker}")),
                }),
            },
            SessionEntry::Message {
                message: Message::System {
                    content: format!("{marker} {name_marker}"),
                },
            },
            SessionEntry::Compaction {
                summary: format!("{marker} {name_marker}"),
                retained: vec![],
                current_prompt_at: None,
                no_current_prompt: false,
            },
            SessionEntry::BackgroundCompletion {
                id: 7,
                output: format!("{marker} {name_marker}"),
                label: None,
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: None,
                cancellation_source: None,
            },
            SessionEntry::Message {
                message: Message::User {
                    content: marker.clone(),
                    images: vec![],
                },
            },
            SessionEntry::Notice {
                text: marker.clone(),
            },
            // 8: the only match for the cross-field needle below is the
            // newline JOIN between this turn's content and its call name —
            // the raw payload never holds that needle contiguously.
            SessionEntry::Message {
                message: Message::Assistant(AssistantMessage {
                    content: Some(format!("alpha-{cross}")),
                    tool_calls: vec![crate::agent::ToolCall {
                        id: "call-cross".into(),
                        name: format!("beta-{cross}"),
                        arguments: "{}".into(),
                    }],
                    reasoning: None,
                }),
            },
        ];
        let sid = format!("test-gt-history-exact-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        session.insert_prepped(&prep(&entries)).await.unwrap();

        assert_eq!(
            search(&session, &wid, &sid, &marker, 10).await,
            vec![7, 6, 5, 0],
            "notice text, user content, the background completion's output and the index-9 \
             call argument match; tool results, reasoning, system text and summaries do not"
        );
        assert_eq!(
            search(&session, &wid, &sid, &name_marker, 10).await,
            vec![5, 0],
            "the index-19 call name and the completion's output stay searchable while reasoning \
             and call ids do not"
        );
        assert_eq!(
            search(&session, &wid, &sid, &escaped_needle, 10).await,
            vec![0],
            "the escaped argument text matches verbatim at a high call index"
        );
        assert_eq!(
            search(&session, &wid, &sid, verbatim_needle, 10).await,
            vec![0],
            "a literal \\n in the stored argument string matches verbatim"
        );
        // A real newline needle that only matches across the content + call
        // name boundary: its two lines live in different payload fields, so
        // the candidate predicate must keep both of them searchable.
        assert_eq!(
            search(
                &session,
                &wid,
                &sid,
                &format!("alpha-{cross}\nbeta-{cross}"),
                10
            )
            .await,
            vec![8],
            "a needle joining content and tool name across the newline still matches"
        );

        // ---- A malformed payload whose raw text contains the needle is a
        // candidate but never a result: the search stays an empty result, not
        // a decode failure (the exact-seq read path below keeps that error).
        let malformed_marker = format!("malformed-{}", crate::session::new_id());
        session
            .client
            .execute(
                "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,99,$3,'message',$4,1,false)",
                &[&wid, &sid, &us_to_datetime(next_event_time_us()), &format!(r#"{{"type":"message","message":{{"User":{{"content":"{malformed_marker}"#)],
            )
            .await
            .unwrap();
        assert_eq!(
            search(&session, &wid, &sid, &malformed_marker, 10).await,
            Vec::<i64>::new(),
            "a malformed payload is unsearchable, never a failed search"
        );

        // ---- Alternate valid JSON encodings an external writer can produce:
        // the canonical needle misses `\uXXXX` and an escaped `\/`, so the
        // fixed `\u` / `\/` patterns keep those raw rows as candidates and
        // Rust still decides exactly. A row holding literal `\u` text is one
        // such candidate but never a match for an unrelated decoded needle.
        let ext_unicode = format!("extuni-{}", crate::session::new_id());
        let ext_slash = format!("extslash-{}", crate::session::new_id());
        let ext_ctrl = format!("extctrl-{}", crate::session::new_id());
        let lit_backslash = format!("lit-{}", crate::session::new_id());
        for (seq, payload) in [
            (
                200i64,
                format!(
                    r#"{{"type":"message","message":{{"User":{{"content":"\u4f60\u597d-{ext_unicode}"}}}}}}"#
                ),
            ),
            (
                201,
                format!(
                    r#"{{"type":"message","message":{{"User":{{"content":"{ext_slash}\/file"}}}}}}"#
                ),
            ),
            (
                202,
                format!(
                    r#"{{"type":"message","message":{{"User":{{"content":"{ext_ctrl}A\u000aB"}}}}}}"#
                ),
            ),
            (
                203,
                format!(
                    r#"{{"type":"message","message":{{"User":{{"content":"\\u0061-{lit_backslash}"}}}}}}"#
                ),
            ),
        ] {
            session
                .client
                .execute(
                    "INSERT INTO session_entries (workspace_id,session_id,seq,event_time,entry_kind,payload,schema_version,is_error) VALUES ($1,$2,$3,$4,'message',$5,1,false)",
                    &[
                        &wid,
                        &sid,
                        &seq,
                        &us_to_datetime(next_event_time_us()),
                        &payload,
                    ],
                )
                .await
                .unwrap();
        }
        assert_eq!(
            search(&session, &wid, &sid, &format!("你好-{ext_unicode}"), 10).await,
            vec![200],
            "a \\uXXXX-escaped external payload stays searchable"
        );
        assert_eq!(
            search(&session, &wid, &sid, &format!("{ext_slash}/file"), 10).await,
            vec![201],
            "an escaped-solidus external payload stays searchable"
        );
        assert_eq!(
            search(&session, &wid, &sid, &format!("{ext_ctrl}A\nB"), 10).await,
            vec![202],
            "a \\u000a-escaped control char stays searchable"
        );
        // Seq 203 is a candidate for the needle above (its raw text holds
        // `\\u`) yet is not an exact match; its literal text stays
        // searchable as text.
        assert_eq!(
            search(
                &session,
                &wid,
                &sid,
                &format!(r"\u0061-{lit_backslash}"),
                10
            )
            .await,
            vec![203],
            "literal backslash-u text is searchable as text, not as an escape"
        );

        // ---- A full candidate page of false positives must not end the
        // scan: the only real hit is older than 70 reasoning-only candidates,
        // so one bounded fetch (page = 64) would come back empty.
        let page_marker = format!("page-{}", crate::session::new_id());
        let paging_sid = format!("test-gt-history-page-{}", crate::session::new_id());
        let paging = GreptimeSession::connect(&conn, &wid, &paging_sid)
            .await
            .unwrap();
        let mut paging_entries = vec![SessionEntry::Message {
            message: Message::User {
                content: page_marker.clone(),
                images: vec![],
            },
        }];
        for _ in 0..70 {
            paging_entries.push(SessionEntry::Message {
                message: Message::Assistant(AssistantMessage {
                    content: Some("unrelated".into()),
                    tool_calls: vec![],
                    reasoning: Some(page_marker.clone()),
                }),
            });
        }
        paging.insert_prepped(&prep(&paging_entries)).await.unwrap();
        assert_eq!(
            search(&paging, &wid, &paging_sid, &page_marker, 64).await,
            vec![0],
            "70 newer candidate-only rows must not hide the older real hit"
        );
    }

    /// The `history` tool's cursor contract over Greptime: both the session
    /// keyset cursor and the session-less exact-match offset must walk
    /// interleaved false-positive candidates without skipping or repeating a
    /// real match, and must terminate with a null cursor.
    #[tokio::test]
    async fn history_search_cursor_pages_exact_matches_in_both_scopes() {
        use crate::config::SessionBackend;
        use crate::session_store::SessionStore;

        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let root = Path::new("/tmp/e-agent-test");
        let sid = format!("test-gt-history-cursor-{}", crate::session::new_id());
        let store =
            SessionStore::connect(&SessionBackend::Greptime { conn: conn.clone() }, root, &sid)
                .await
                .unwrap();
        let marker = format!("cursor-{}", crate::session::new_id());
        let real = |seq: i64| SessionEntry::Message {
            message: Message::User {
                content: format!("{marker} {seq}"),
                images: vec![],
            },
        };
        let fake = SessionEntry::Message {
            message: Message::Assistant(AssistantMessage {
                content: Some("unrelated".into()),
                tool_calls: vec![],
                reasoning: Some(marker.clone()),
            }),
        };
        // Exact matches, newest first: seq 5, 3, 1 — every gap is a candidate
        // that fails the exact filter.
        let entries = vec![
            fake.clone(),
            real(1),
            fake.clone(),
            real(3),
            fake.clone(),
            real(5),
        ];
        store.append(root, &sid, &entries).await.unwrap();
        for scope in ["session", "workspace", "global"] {
            let mut found = Vec::new();
            let mut cursor: Option<String> = None;
            for _ in 0..6 {
                let mut args = serde_json::json!({
                    "action": "search",
                    "query": marker,
                    "limit": 2,
                    "scope": scope,
                });
                // `session` scope needs an explicit id; `workspace` scope
                // rejects one.
                if scope == "session" {
                    args["session_id"] = serde_json::json!(sid.as_str());
                }
                if let Some(cursor) = cursor.take() {
                    args["cursor"] = serde_json::json!(cursor);
                }
                let value: serde_json::Value = serde_json::from_str(
                    &crate::tools::history::execute(&store, root, &sid, &args)
                        .await
                        .unwrap(),
                )
                .unwrap();
                for item in value["entries"].as_array().unwrap() {
                    found.push(item["seq"].as_i64().unwrap());
                }
                assert!(
                    !value["next_cursor"].is_null() || found.len() == 3,
                    "{scope} scope: paging stopped before every exact match"
                );
                if value["next_cursor"].is_null() {
                    break;
                }
                cursor = Some(value["next_cursor"].as_str().unwrap().to_owned());
            }
            assert_eq!(
                found,
                vec![5, 3, 1],
                "{scope} cursor paging must return each exact match exactly once"
            );
            assert!(
                cursor.is_none(),
                "{scope} scope: a terminal page must not hand out another cursor"
            );
        }

        // A plain session-less list keeps its historical SQL OFFSET paging.
        // A dedicated workspace keeps the assertion independent of other
        // tests sharing `/tmp/e-agent-test`.
        let list_root = std::path::PathBuf::from(format!(
            "/tmp/e-agent-test-list-{}",
            crate::session::new_id()
        ));
        let list_sid = format!("test-gt-history-list-{}", crate::session::new_id());
        let list_store = SessionStore::connect(
            &SessionBackend::Greptime { conn: conn.clone() },
            &list_root,
            &list_sid,
        )
        .await
        .unwrap();
        let listed_entries = (1..=6).map(real).collect::<Vec<_>>();
        list_store
            .append(&list_root, &list_sid, &listed_entries)
            .await
            .unwrap();
        let mut listed = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..6 {
            let mut args = serde_json::json!({
                "action": "list",
                "limit": 2,
                "scope": "workspace",
            });
            if let Some(cursor) = cursor.take() {
                args["cursor"] = serde_json::json!(cursor);
            }
            let value: serde_json::Value = serde_json::from_str(
                &crate::tools::history::execute(&list_store, &list_root, &list_sid, &args)
                    .await
                    .unwrap(),
            )
            .unwrap();
            for item in value["entries"].as_array().unwrap() {
                listed.push(item["seq"].as_i64().unwrap());
            }
            if value["next_cursor"].is_null() {
                break;
            }
            cursor = Some(value["next_cursor"].as_str().unwrap().to_owned());
        }
        assert_eq!(
            listed,
            vec![5, 4, 3, 2, 1, 0],
            "session-less list paging must walk every row exactly once"
        );
    }

    #[tokio::test]
    async fn load_head_and_load_older_segmented() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-seg-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        let early: Vec<SessionEntry> = vec![
            Message::User {
                content: "early 1".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "early 2".into(),
                images: vec![],
            }
            .into(),
        ];
        let comp1 = SessionEntry::Compaction {
            summary: "compaction 1".into(),
            retained: vec![Message::User {
                content: "retained 1".into(),
                images: vec![],
            }],
            current_prompt_at: None,
            no_current_prompt: false,
        };
        let middle: Vec<SessionEntry> = vec![
            Message::User {
                content: "middle 1".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "middle 2".into(),
                images: vec![],
            }
            .into(),
        ];
        let comp2 = SessionEntry::Compaction {
            summary: "compaction 2".into(),
            retained: vec![Message::User {
                content: "retained 2".into(),
                images: vec![],
            }],
            current_prompt_at: None,
            no_current_prompt: false,
        };
        let latest: Vec<SessionEntry> = vec![
            Message::User {
                content: "latest 1".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "latest 2".into(),
                images: vec![],
            }
            .into(),
        ];

        let mut all = Vec::new();
        all.extend(early.iter().cloned());
        all.push(comp1.clone());
        all.extend(middle.iter().cloned());
        all.push(comp2.clone());
        all.extend(latest.iter().cloned());
        session.append(&all).await.unwrap();

        // Append order = contiguous seqs: early=0,1, comp1=2, middle=3,4,
        // comp2=5, latest=6,7.
        let comp1_seq = 2i64;
        let comp2_seq = 5i64;

        // Head segment: [comp2, ∞) = comp2 + latest only.
        let head = session.load_head().await.unwrap();
        assert_eq!(
            head.len(),
            1 + latest.len(),
            "head must contain comp2 + latest, got {} entries",
            head.len(),
        );
        assert_eq!(head[0], comp2, "head opens with the last compaction");
        for (got, want) in head.iter().skip(1).zip(latest.iter()) {
            assert_eq!(got, want, "head tail mismatch");
        }

        // Middle segment: load_older(comp2_seq, None) = [comp1, comp2) =
        // comp1 + middle, cursor = comp1_seq.
        let (seg, cursor) = session.load_older(comp2_seq, None).await.unwrap();
        assert_eq!(
            cursor,
            Some(comp1_seq),
            "middle segment cursor must be comp1's seq"
        );
        assert_eq!(
            seg.len(),
            1 + middle.len(),
            "middle segment must contain comp1 + middle, got {} entries",
            seg.len(),
        );
        assert_eq!(seg[0], comp1, "middle segment opens with comp1");
        for (got, want) in seg.iter().skip(1).zip(middle.iter()) {
            assert_eq!(got, want, "middle segment tail mismatch");
        }

        // Oldest segment: load_older(comp1_seq, None) = [0, comp1) = early,
        // and cursor None (nothing older).
        let (oldest, cursor) = session.load_older(comp1_seq, None).await.unwrap();
        assert_eq!(cursor, None, "oldest segment cursor must be None");
        assert_eq!(
            oldest, early,
            "oldest segment must contain only early entries"
        );

        // Exactly-once coverage across the chain: head + middle + oldest
        // accounts for every appended entry, with each compaction row in
        // exactly one segment.
        let total: usize = head.len() + seg.len() + oldest.len();
        assert_eq!(total, all.len(), "segments must cover the whole session");
    }

    /// Intra-segment paging: with `limit` set, `load_older` returns only
    /// the `limit` entries closest to `before_seq` (the segment tail) and a
    /// cursor pointing at the page's oldest entry, so the caller pages
    /// backward through a long segment in fixed-size chunks. The cursor
    /// stays `Some` across a middle segment's compaction boundary (the next
    /// call crosses into the older segment) and becomes `None` only at the
    /// true start of the session; every entry is returned exactly once.
    #[tokio::test]
    async fn load_older_pages_within_segment() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-paged-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        let early: Vec<SessionEntry> = vec![
            Message::User {
                content: "early 1".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "early 2".into(),
                images: vec![],
            }
            .into(),
        ];
        let comp1 = SessionEntry::Compaction {
            summary: "compaction 1".into(),
            retained: vec![],
            current_prompt_at: None,
            no_current_prompt: false,
        };
        // 7 middle entries: enough that one segment needs several 2-entry
        // pages.
        let middle: Vec<SessionEntry> = (0..7)
            .map(|i| {
                Message::User {
                    content: format!("middle {i}"),
                    images: vec![],
                }
                .into()
            })
            .collect();
        let comp2 = SessionEntry::Compaction {
            summary: "compaction 2".into(),
            retained: vec![],
            current_prompt_at: None,
            no_current_prompt: false,
        };
        let latest: Vec<SessionEntry> = vec![
            Message::User {
                content: "latest 1".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "latest 2".into(),
                images: vec![],
            }
            .into(),
        ];

        let mut all = Vec::new();
        all.extend(early.iter().cloned());
        all.push(comp1.clone());
        all.extend(middle.iter().cloned());
        all.push(comp2.clone());
        all.extend(latest.iter().cloned());
        session.append(&all).await.unwrap();

        // Append order = contiguous seqs: early=0,1, comp1=2, middle=3..9,
        // comp2=10, latest=11,12. So middle[i] sits at seq 3+i, comp1 at 2,
        // comp2 at 10.
        let comp1_seq = 2i64;
        let comp2_seq = 10i64;

        // Page 1 of the middle segment [2,10): the 2 entries closest to
        // comp2 (tail) = seqs 9,8 → ascending [middle 5, middle 6];
        // cursor = oldest page seq = 8 (still inside the segment).
        let (page1, cursor1) = session.load_older(comp2_seq, Some(2)).await.unwrap();
        assert_eq!(
            page1,
            vec![middle[5].clone(), middle[6].clone()],
            "first page must be the segment tail (newest entries), ascending"
        );
        assert_eq!(
            cursor1,
            Some(8),
            "cursor must point at the page's oldest entry"
        );

        // Page 2: [2,8) tail = seqs 7,6 → [middle 3, middle 4]; cursor 6.
        let (page2, cursor2) = session.load_older(cursor1.unwrap(), Some(2)).await.unwrap();
        assert_eq!(
            page2,
            vec![middle[3].clone(), middle[4].clone()],
            "second page must be the next older 2 entries"
        );
        assert_eq!(cursor2, Some(6));

        // Page 3: [2,6) tail = seqs 5,4 → [middle 1, middle 2]; cursor 4.
        let (page3, cursor3) = session.load_older(cursor2.unwrap(), Some(2)).await.unwrap();
        assert_eq!(
            page3,
            vec![middle[1].clone(), middle[2].clone()],
            "third page must be the next older 2 entries"
        );
        assert_eq!(cursor3, Some(4));

        // Page 4: [2,4) = seqs 3,2 → [comp1, middle 0]; the page reaches
        // the segment's opening compaction row (seq 2 = prev_comp), so the
        // cursor stays Some(2) and the next call crosses into the older
        // segment.
        let (page4, cursor4) = session.load_older(cursor3.unwrap(), Some(2)).await.unwrap();
        assert_eq!(
            page4,
            vec![comp1.clone(), middle[0].clone()],
            "last page of the middle segment must reach its compaction row"
        );
        assert_eq!(
            cursor4,
            Some(comp1_seq),
            "cursor must stay Some at the segment's compaction boundary"
        );

        // Page 5 (oldest segment [0,2) = early): 2 entries ≤ limit → whole
        // segment, cursor None — nothing older exists.
        let (page5, cursor5) = session.load_older(cursor4.unwrap(), Some(2)).await.unwrap();
        assert_eq!(page5, early, "oldest segment must come back whole");
        assert_eq!(cursor5, None, "cursor must be None at the true start");

        // Exactly-once coverage across the paged chain: every appended
        // entry appears in exactly one page (head + 5 pages).
        let head = session.load_head().await.unwrap();
        let total: usize =
            head.len() + page1.len() + page2.len() + page3.len() + page4.len() + page5.len();
        assert_eq!(total, all.len(), "paged chain must cover the whole session");
    }

    /// A paged query is limited by physical rows. Rust deduplicates only the
    /// rows returned by that page, so same-seq retries can make the logical
    /// page smaller than its physical-row limit. The cursor still advances
    /// from the oldest seq present in the physical page.
    #[tokio::test]
    async fn load_older_physical_page_order_and_cursor() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-physical-page-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        let user = |i: u32| SessionEntry::Message {
            message: Message::User {
                content: format!("m{i}"),
                images: vec![],
            },
        };
        let plain: Vec<SessionEntry> = (0..6).map(user).collect();
        session.append(&plain).await.unwrap();

        // The page's three physical rows are seq 5 twice and seq 4 once.
        // Rust deduplication leaves two logical entries, rather than filling
        // the page to three distinct seqs.
        let prepped: Vec<(i64, chrono::NaiveDateTime, String, String, bool)> = [4i64, 5i64]
            .into_iter()
            .map(|seq| {
                let entry = user(seq as u32);
                (
                    seq,
                    us_to_datetime(next_event_time_us()),
                    entry_kind(&entry).to_string(),
                    serde_json::to_string(&entry).unwrap(),
                    is_error(&entry),
                )
            })
            .collect();
        session.insert_prepped(&prepped).await.unwrap();

        let (page1, cursor1) = session.load_older(i64::MAX, Some(3)).await.unwrap();
        assert_eq!(page1, vec![user(4), user(5)]);
        assert_eq!(cursor1, Some(4));

        // Cursor progression uses seq bounds, and ordinary unique-seq rows
        // continue in direct descending SQL order (returned ascending).
        let (page2, cursor2) = session.load_older(cursor1.unwrap(), Some(3)).await.unwrap();
        assert_eq!(page2, vec![user(1), user(2), user(3)]);
        assert_eq!(cursor2, Some(1));

        let (page3, cursor3) = session.load_older(cursor2.unwrap(), Some(3)).await.unwrap();
        assert_eq!(page3, vec![user(0)]);
        assert_eq!(cursor3, None);
    }

    /// Store-level `load_head_page` (the `GET /history` initial-render
    /// path): the bounded head page must never strand the truncated part
    /// of the head segment — the returned cursor feeds straight back into
    /// `load_older` and the whole chain covers every entry exactly once.
    #[tokio::test]
    async fn store_load_head_page_pages_without_losing_segments() {
        use crate::config::SessionBackend;
        use crate::session_store::SessionStore;
        use std::path::Path;

        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let root = Path::new("/tmp/e-agent-test");

        let user = |i: u32| SessionEntry::Message {
            message: Message::User {
                content: format!("m{i}"),
                images: vec![],
            },
        };
        let comp = |summary: &str| SessionEntry::Compaction {
            summary: summary.into(),
            retained: vec![],
            current_prompt_at: None,
            no_current_prompt: false,
        };

        // ---- No compaction: whole session is one head segment. No limit
        // → whole session + None cursor; bounded page → newest `limit`
        // entries with a cursor that pages through the rest (nothing
        // stranded).
        let session_a = format!("test-gt-head-a-{}", crate::session::new_id());
        let store_a = SessionStore::connect(
            &SessionBackend::Greptime { conn: conn.clone() },
            root,
            &session_a,
        )
        .await
        .unwrap();
        let plain = vec![user(1), user(2), user(3)];
        store_a.append(root, &session_a, &plain).await.unwrap();
        let (page, cursor) = store_a
            .load_head_page(root, &session_a, None)
            .await
            .expect("load_head_page without limit");
        assert_eq!(page, plain, "no-compaction session returned whole");
        assert_eq!(cursor, None, "no compaction → no older cursor");
        let (page, cursor) = store_a
            .load_head_page(root, &session_a, Some(2))
            .await
            .expect("load_head_page with limit");
        assert_eq!(page, vec![user(2), user(3)], "newest limit entries");
        assert_eq!(cursor, Some(1), "cursor = oldest seq of the page");
        let (rest, cursor) = store_a
            .load_older(root, &session_a, cursor.unwrap(), Some(2))
            .await
            .expect("load_older");
        assert_eq!(rest, vec![user(1)], "remaining entry reachable");
        assert_eq!(cursor, None, "seq 0 page → nothing older");

        // ---- Compaction with head ≤ limit: whole head segment + cursor
        // = the opening compaction's seq.
        // seqs: 0,1 early; 2 comp1; 3,4 middle; 5 comp2; 6,7 latest.
        let session_b = format!("test-gt-head-b-{}", crate::session::new_id());
        let store_b = SessionStore::connect(
            &SessionBackend::Greptime { conn: conn.clone() },
            root,
            &session_b,
        )
        .await
        .unwrap();
        let mut all = vec![user(1), user(2)];
        all.push(comp("c1"));
        all.extend([user(3), user(4)]);
        all.push(comp("c2"));
        all.extend([user(5), user(6)]);
        store_b.append(root, &session_b, &all).await.unwrap();
        let (page, cursor) = store_b
            .load_head_page(root, &session_b, Some(3))
            .await
            .expect("load_head_page with limit");
        assert_eq!(
            page,
            vec![comp("c2"), user(5), user(6)],
            "head ≤ limit → whole head segment"
        );
        assert_eq!(cursor, Some(5), "cursor = opening compaction seq");

        // ---- Compaction with head > limit: newest `limit` entries, cursor
        // = oldest seq of the page; paging back with that cursor reaches
        // the cut-off part, then crosses compaction boundaries — every
        // entry is covered exactly once.
        // seqs: 0,1 early; 2 comp1; 3,4 middle; 5 comp2; 6..9 latest.
        let session_c = format!("test-gt-head-c-{}", crate::session::new_id());
        let store_c = SessionStore::connect(
            &SessionBackend::Greptime { conn: conn.clone() },
            root,
            &session_c,
        )
        .await
        .unwrap();
        let mut all = vec![user(1), user(2)];
        all.push(comp("c1"));
        all.extend([user(3), user(4)]);
        all.push(comp("c2"));
        all.extend([user(5), user(6), user(7), user(8)]);
        store_c.append(root, &session_c, &all).await.unwrap();

        let mut paged: Vec<SessionEntry> = Vec::new();
        let mut cursor: Option<i64> = Some(i64::MAX); // head open sentinel
        loop {
            let (entries, next) = match cursor {
                Some(i64::MAX) => store_c
                    .load_head_page(root, &session_c, Some(2))
                    .await
                    .expect("head page"),
                Some(before) => store_c
                    .load_older(root, &session_c, before, Some(2))
                    .await
                    .expect("older page"),
                None => break,
            };
            paged.extend(entries);
            cursor = next;
        }
        // Verify exactly-once coverage: the paged chain must contain every
        // session entry, with no gaps and no duplicates. Page boundaries
        // depend on the compaction layout (the opening compaction rides with
        // each page), so compare as multisets — the newest-first page order
        // and per-page chronological order are already spot-checked below.
        assert_eq!(
            paged.len(),
            all.len(),
            "paged chain must not lose or duplicate entries"
        );
        for want in &all {
            assert!(paged.contains(want), "paged chain missing entry: {want:?}");
        }

        // Spot-check the boundary page explicitly: the first page is the
        // newest 2 of the head, and its cursor pages into the cut-off head
        // part (not past the head into older segments).
        let (page, cursor) = store_c
            .load_head_page(root, &session_c, Some(2))
            .await
            .expect("head page C");
        assert_eq!(page, vec![user(7), user(8)], "newest 2 of head");
        let (next, _) = store_c
            .load_older(root, &session_c, cursor.unwrap(), Some(2))
            .await
            .expect("older page C");
        assert_eq!(
            next,
            vec![user(5), user(6)],
            "cut-off head part reachable via cursor"
        );
    }

    #[tokio::test]
    async fn load_oldest_and_load_newer_segmented() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-newer-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        let early: Vec<SessionEntry> = vec![
            Message::User {
                content: "early 1".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "early 2".into(),
                images: vec![],
            }
            .into(),
        ];
        let comp1 = SessionEntry::Compaction {
            summary: "compaction 1".into(),
            retained: vec![Message::User {
                content: "retained 1".into(),
                images: vec![],
            }],
            current_prompt_at: None,
            no_current_prompt: false,
        };
        let middle: Vec<SessionEntry> = vec![
            Message::User {
                content: "middle 1".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "middle 2".into(),
                images: vec![],
            }
            .into(),
        ];
        let comp2 = SessionEntry::Compaction {
            summary: "compaction 2".into(),
            retained: vec![Message::User {
                content: "retained 2".into(),
                images: vec![],
            }],
            current_prompt_at: None,
            no_current_prompt: false,
        };
        let latest: Vec<SessionEntry> = vec![
            Message::User {
                content: "latest 1".into(),
                images: vec![],
            }
            .into(),
            Message::User {
                content: "latest 2".into(),
                images: vec![],
            }
            .into(),
        ];

        let mut all = Vec::new();
        all.extend(early.iter().cloned());
        all.push(comp1.clone());
        all.extend(middle.iter().cloned());
        all.push(comp2.clone());
        all.extend(latest.iter().cloned());
        session.append(&all).await.unwrap();

        // Append order = contiguous seqs: early=0,1, comp1=2, middle=3,4,
        // comp2=5, latest=6,7.
        let comp1_seq = 2i64;
        let comp2_seq = 5i64;

        // Oldest segment: load_oldest() = [0, comp1) = early, cursor =
        // comp1 (the load_newer starting point).
        let (oldest, cursor) = session.load_oldest().await.unwrap();
        assert_eq!(
            cursor,
            Some(comp1_seq),
            "oldest cursor must be the first compaction seq"
        );
        assert_eq!(
            oldest, early,
            "oldest segment must contain only the early entries"
        );

        // Middle segment: load_newer(comp1) = [comp1, comp2) = comp1 +
        // middle, cursor = comp2.
        let (middle_seg, cursor) = session.load_newer(comp1_seq).await.unwrap();
        assert_eq!(
            cursor,
            Some(comp2_seq),
            "middle segment cursor must be the next compaction seq"
        );
        assert_eq!(
            middle_seg.len(),
            1 + middle.len(),
            "middle segment must contain comp1 + middle, got {} entries",
            middle_seg.len(),
        );
        assert_eq!(middle_seg[0], comp1, "middle segment opens with comp1");
        for (got, want) in middle_seg.iter().skip(1).zip(middle.iter()) {
            assert_eq!(got, want, "middle segment tail mismatch");
        }

        // Head boundary: load_newer(comp2) must return nothing — the head
        // segment [comp2, ∞) is already loaded by load_head and must not
        // be duplicated.
        let (after, cursor) = session.load_newer(comp2_seq).await.unwrap();
        assert_eq!(cursor, None, "no compaction after comp2 → cursor None");
        assert!(
            after.is_empty(),
            "load_newer must never return the head segment"
        );

        // Exactly-once coverage across the chain: oldest + middle + head
        // accounts for every appended entry.
        let head = session.load_head().await.unwrap();
        let total: usize = oldest.len() + middle_seg.len() + head.len();
        assert_eq!(total, all.len(), "segments must cover the whole session");

        // A session with no compaction at all: load_oldest reports nothing
        // older (the head segment already covers everything).
        let sid_none = format!("test-gt-nocomp-{}", crate::session::new_id());
        let no_comp = GreptimeSession::connect(&conn, &wid, &sid_none)
            .await
            .unwrap();
        no_comp.append(&early).await.unwrap();
        let (entries, cursor) = no_comp.load_oldest().await.unwrap();
        assert!(entries.is_empty(), "no compaction → nothing older to load");
        assert_eq!(cursor, None, "no compaction → cursor None");
        // And load_newer from a cursor that cannot exist in that session
        // still behaves (no compaction after any seq → None).
        let (entries, cursor) = no_comp.load_newer(0).await.unwrap();
        assert!(entries.is_empty());
        assert_eq!(cursor, None);
    }

    // ------------------------------------------------------------------
    // dedup_raw_entries — pure unit tests (no live DB)
    // ------------------------------------------------------------------

    fn et(sec: i64) -> chrono::NaiveDateTime {
        chrono::DateTime::from_timestamp(sec, 0)
            .unwrap()
            .naive_utc()
    }

    fn msg_entry(content: &str) -> String {
        serde_json::to_string(&SessionEntry::from(Message::User {
            content: content.to_owned(),
            images: vec![],
        }))
        .unwrap()
    }

    // --- older overwritten ---

    #[test]
    fn dedup_older_overwritten_different_payload() {
        // Same seq=5, older event_time with payload "old" gets overwritten
        // by newer event_time with payload "new" → only "new" survives.
        let raw = vec![
            (5i64, et(2000), msg_entry("new")),
            (5i64, et(1000), msg_entry("old")),
        ];
        let result =
            dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, 5);
        let payload = serde_json::to_string(&result[0].1).unwrap();
        assert_eq!(payload, msg_entry("new"));
    }

    #[test]
    fn dedup_older_overwritten_three_versions() {
        // Three event_times for same seq; only the latest survives.
        let raw = vec![
            (1i64, et(3000), msg_entry("v3")),
            (1i64, et(1000), msg_entry("v1")),
            (1i64, et(2000), msg_entry("v2")),
        ];
        let result =
            dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time").unwrap();
        assert_eq!(result.len(), 1);
        let payload = serde_json::to_string(&result[0].1).unwrap();
        assert_eq!(payload, msg_entry("v3"));
    }

    #[test]
    fn dedup_older_overwritten_identical_payload() {
        // Same seq, older and newer but same payload → only one entry (no conflict).
        let raw = vec![
            (5i64, et(2000), msg_entry("hello")),
            (5i64, et(1000), msg_entry("hello")),
        ];
        let result =
            dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time").unwrap();
        assert_eq!(result.len(), 1);
    }

    // --- latest tie identical folded ---

    #[test]
    fn dedup_latest_tie_identical_folded() {
        // Two rows with same (seq=3, event_time) and same payload → folded
        let raw = vec![
            (3i64, et(500), msg_entry("hello")),
            (3i64, et(500), msg_entry("hello")),
        ];
        let result =
            dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, 3);
    }

    #[test]
    fn dedup_latest_tie_three_identical_folded() {
        // Three rows with same (seq=7, event_time, payload) → folded
        let raw = vec![
            (7i64, et(999), msg_entry("triple")),
            (7i64, et(999), msg_entry("triple")),
            (7i64, et(999), msg_entry("triple")),
        ];
        let result =
            dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time").unwrap();
        assert_eq!(result.len(), 1);
    }

    // --- latest tie divergent rejected ---

    #[test]
    fn dedup_latest_tie_divergent_rejected() {
        // Same (seq=3, event_time=500) but different payloads → conflict error
        let raw = vec![
            (3i64, et(500), msg_entry("hello")),
            (3i64, et(500), msg_entry("world")),
        ];
        let err =
            dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("divergent physical duplicates"), "got: {msg}");
        assert!(msg.contains("seq 3"), "got: {msg}");
    }

    #[test]
    fn dedup_latest_tie_divergent_with_older_rows() {
        // seq=5 has two rows at max event_time (divergent), plus an older row.
        // The older row is discarded but the conflict at max ET is still detected.
        let raw = vec![
            (5i64, et(2000), msg_entry("new_a")),
            (5i64, et(2000), msg_entry("new_b")), // divergent!
            (5i64, et(1000), msg_entry("old")),
        ];
        let err =
            dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("divergent physical duplicates"), "got: {msg}");
        assert!(msg.contains("seq 5"), "got: {msg}");
    }

    // --- canonical output order ---

    #[test]
    fn dedup_output_winning_event_time_precedes_seq() {
        // Winning event_time defines conversation order even when it conflicts
        // with seq order; seq remains attached as identity metadata.
        let raw = vec![
            (10i64, et(3000), msg_entry("ten")),
            (5i64, et(1000), msg_entry("five")),
            (1i64, et(2000), msg_entry("one")),
        ];
        let result =
            dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time").unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].0, 5, "earliest winning event_time first");
        assert_eq!(result[1].0, 1, "middle winning event_time second");
        assert_eq!(result[2].0, 10, "latest winning event_time last");
    }

    #[test]
    fn dedup_output_seq_tiebreaks_same_event_time() {
        // seq is the deterministic tie-breaker for equal winning event_time.
        let raw = vec![
            (20i64, et(1000), msg_entry("seq20")),
            (5i64, et(1000), msg_entry("seq5")),
        ];
        let result =
            dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time").unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].0, 5, "lower seq first");
        assert_eq!(result[1].0, 20, "higher seq second");
    }

    #[test]
    fn dedup_versions_use_winning_time_for_canonical_order() {
        // The older physical version must neither survive nor determine order.
        let raw = vec![
            (0i64, et(100), msg_entry("seq0-old")),
            (0i64, et(400), msg_entry("seq0-new")),
            (0i64, et(400), msg_entry("seq0-new")), // winning tie folds
            (1i64, et(300), msg_entry("seq1")),
        ];
        let result =
            dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time").unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].0, 1);
        assert_eq!(result[1].0, 0);
        assert_eq!(
            serde_json::to_string(&result[1].1).unwrap(),
            msg_entry("seq0-new")
        );
    }

    // --- edge cases ---

    #[test]
    fn dedup_empty_input() {
        let result =
            dedup_raw_entries(&[], "test-session", "test-workspace", "event_time").unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn dedup_multi_seq_mixed_older_latest() {
        // Mix of seqs with various age relationships.
        let raw = vec![
            (1i64, et(100), msg_entry("seq1-old")),
            (1i64, et(300), msg_entry("seq1-latest")),
            (2i64, et(200), msg_entry("seq2-only")),
            (3i64, et(150), msg_entry("seq3-only")),
            (3i64, et(150), msg_entry("seq3-only")), // folded: same et, same payload
        ];
        let result =
            dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time").unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].0, 3);
        assert_eq!(result[1].0, 2);
        assert_eq!(result[2].0, 1);
        assert_eq!(
            serde_json::to_string(&result[2].1).unwrap(),
            msg_entry("seq1-latest")
        );
    }

    #[test]
    fn workspace_id_is_stable() {
        let a = derive_workspace_id(Path::new("/tmp/ws"));
        let b = derive_workspace_id(Path::new("/tmp/ws"));
        assert_eq!(a, b);
    }

    /// The writer identity is computed once per process (OnceLock) and has
    /// the `pid@hostname#nonce` shape: `@` and `#` present, pid is ours,
    /// hostname never empty (HOSTNAME → COMPUTERNAME → "unknown"), nonce
    /// never empty.
    #[test]
    fn process_identity_is_stable_and_wellformed() {
        let first = process_identity();
        let second = process_identity();
        assert_eq!(
            first, second,
            "OnceLock: identity is computed once per process"
        );
        assert!(
            first.contains('@'),
            "expected pid@hostname#nonce, got: {first}"
        );
        assert!(
            first.contains('#'),
            "expected pid@hostname#nonce, got: {first}"
        );
        let (pid_part, rest) = first.split_once('@').expect("has @ separator");
        assert_eq!(
            pid_part,
            std::process::id().to_string(),
            "pid must be the current process pid: {first}"
        );
        let (hostname, nonce) = rest.split_once('#').expect("has # separator");
        assert!(
            !hostname.is_empty(),
            "hostname fallback must never be empty: {first}"
        );
        assert!(!nonce.is_empty(), "nonce must never be empty: {first}");
    }

    /// The metadata-backfill snapshot (btw/subagent rows first written
    /// without a parent link, and pre-table rows written by
    /// `backfill_sessions` without a model) must carry a fresh
    /// `last_active_at` so the list view (max `last_active_at` per
    /// session) picks it up, preserve the immutable columns, prefer the
    /// caller's `model`/`role` when supplied, and leave `writer` unstamped
    /// (insert_meta stamps it at write time). `None` parent/model leave
    /// the existing links/values untouched (model-only backfill case).
    #[test]
    fn backfill_meta_snapshot_preserves_immutable_columns() {
        let created = us_to_datetime(next_event_time_us());
        let existing = SessionMeta {
            session_id: "btw-abc123".into(),
            created_at: created,
            last_active_at: created,
            model: Some("model-x".into()),
            role: Some("main".into()),
            entry_count: 3,
            parent_session_id: None,
            parent_task_id: None,
            title: Some("a title".into()),
            pinned: Some(true),
            archived: Some(true),
            acp_session_id: None,
            writer: None,
            label: None,
        };
        let now = us_to_datetime(next_event_time_us());
        let backfilled = GreptimeSession::backfill_meta_snapshot(
            &existing,
            now,
            Some("model-y"),
            None,
            Some("parent-1"),
            Some(7),
        );
        assert_eq!(backfilled.session_id, "btw-abc123");
        assert_eq!(
            backfilled.created_at, created,
            "backfill must preserve the original creation time"
        );
        assert_eq!(
            backfilled.last_active_at, now,
            "backfill must carry a fresh last_active_at so the list picks it up"
        );
        assert_eq!(
            backfilled.model.as_deref(),
            Some("model-y"),
            "caller-supplied model wins over the existing value"
        );
        assert_eq!(
            backfilled.role.as_deref(),
            Some("main"),
            "existing role kept when the caller passes none"
        );
        assert_eq!(backfilled.entry_count, 3, "entry_count preserved");
        assert_eq!(backfilled.parent_session_id.as_deref(), Some("parent-1"));
        assert_eq!(backfilled.parent_task_id, Some(7));
        assert_eq!(backfilled.title.as_deref(), Some("a title"));
        assert_eq!(backfilled.pinned, Some(true));
        assert_eq!(backfilled.archived, Some(true));
        assert_eq!(
            backfilled.writer, None,
            "writer is stamped by insert_meta, never by the constructor"
        );

        // Model-only backfill: a caller with a model but no parent fills
        // the missing model and leaves the (absent) links untouched.
        let no_parent = SessionMeta {
            session_id: "btw-abc123".into(),
            created_at: created,
            last_active_at: created,
            model: None,
            role: None,
            entry_count: 3,
            parent_session_id: None,
            parent_task_id: None,
            title: None,
            pinned: None,
            archived: None,
            acp_session_id: None,
            writer: None,
            label: None,
        };
        let now2 = us_to_datetime(next_event_time_us());
        let model_only = GreptimeSession::backfill_meta_snapshot(
            &no_parent,
            now2,
            Some("model-z"),
            None,
            None,
            None,
        );
        assert_eq!(model_only.model.as_deref(), Some("model-z"));
        assert_eq!(model_only.parent_session_id, None, "no parent injected");
        assert_eq!(model_only.parent_task_id, None);
    }

    // ------------------------------------------------------------------
    // advance_next_seq_from_snapshot_len — fallible monotonic advance
    // ------------------------------------------------------------------
    // Pure-unit testing is deferred because GreptimeSession owns a
    // tokio_postgres::Client that cannot be cheaply constructed without
    // a real or mock connection.  The two scenarios below are exercised
    // via integration tests (require GREPTIME_PG).

    #[tokio::test]
    async fn advance_next_seq_rewind_rejected_integration() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-rewind-{}", crate::session::new_id());
        let mut session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        // After connect, next_seq is 0 (empty session → max_seq=-1 → +1 = 0).

        // Advance to 5, then try to rewind to 3.
        session.advance_next_seq_from_snapshot_len(5).unwrap();
        let err = session.advance_next_seq_from_snapshot_len(3).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("rewind"), "got: {msg}");
    }

    #[tokio::test]
    async fn advance_next_seq_toctou_refresh_integration() {
        // This is the same test as toctou_sync_next_seq_from_load but
        // focused specifically on advance_next_seq_from_snapshot_len
        // normal-advance behavior.
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-seqadv-{}", crate::session::new_id());
        let entries = test_entries();
        let mut s = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        s.append(&entries[..3]).await.unwrap();
        assert_eq!(s.next_seq.load(Ordering::Acquire), 3);

        // Normal advance: 3 → 10
        s.advance_next_seq_from_snapshot_len(10).unwrap();
        assert_eq!(s.next_seq.load(Ordering::Acquire), 10);

        // Same value is allowed (no-op advance).
        s.advance_next_seq_from_snapshot_len(10).unwrap();
        assert_eq!(s.next_seq.load(Ordering::Acquire), 10);
    }

    // ------------------------------------------------------------------
    // running_tasks — background-task state table (integration)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn running_tasks_lifecycle() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-rt-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // Nothing recorded: nothing to report.
        assert!(
            session
                .take_unfinished_tasks(&sid)
                .await
                .unwrap()
                .is_empty()
        );

        session
            .record_task_start(&sid, 1, "sleep 100", Some("sleep 100"), None)
            .await
            .unwrap();
        assert_eq!(
            session.task_full_command(&sid, 1).await.unwrap().as_deref(),
            Some("sleep 100")
        );
        session
            .record_task_start(&sid, 2, "cargo build", None, Some("sub-probe"))
            .await
            .unwrap();

        // Records are scoped per session: another session sees none.
        let other = format!("test-gt-rt-other-{}", crate::session::new_id());
        assert!(
            session
                .take_unfinished_tasks(&other)
                .await
                .unwrap()
                .is_empty()
        );

        // Task 1 completes while we are alive: only task 2 stays on record.
        session.clear_task(&sid, 1).await.unwrap();
        assert_eq!(
            session.take_unfinished_tasks(&sid).await.unwrap(),
            vec!["task 2: cargo build (session: sub-probe)".to_string(),]
        );

        // take consumes the rows: a second launch has nothing to report.
        assert!(
            session
                .take_unfinished_tasks(&sid)
                .await
                .unwrap()
                .is_empty()
        );

        // Task ids restart per process: re-inserting id 1 after the delete
        // tombstone must remain visible (fresh started_at wins).
        session
            .record_task_start(&sid, 1, "restarted", None, None)
            .await
            .unwrap();
        assert_eq!(
            session.take_unfinished_tasks(&sid).await.unwrap(),
            vec!["task 1: restarted".to_string()]
        );
    }

    #[tokio::test]
    async fn running_tasks_consume_matches_application_precision_and_replacement() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let child = format!("test-gt-rt-child-{}", crate::session::new_id());
        let parent = format!("test-gt-rt-parent-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &child).await.unwrap();
        let task_id = 901i64;
        let started_at = us_to_datetime(next_event_time_us());
        // The exact token covers rows emitted by the application's
        // microsecond clock; external sub-microsecond manual rows are
        // outside that application contract.
        // A peek token must not consume a replacement with the same primary
        // key; started_at is the observed-row generation comparison.
        let race_session = format!("test-gt-rt-race-{}", crate::session::new_id());
        session
            .record_task_start(&race_session, 900, "old race", None, None)
            .await
            .unwrap();
        let old_race = session.peek_unfinished_tasks(&race_session).await.unwrap();
        assert_eq!(old_race.len(), 1);
        let replacement_started_at = us_to_datetime(
            old_race[0]
                .started_at
                .expect("Greptime peek includes started_at"),
        )
        .checked_add_signed(chrono::TimeDelta::seconds(1))
        .expect("replacement timestamp is in range");
        let replacement_label = "old race";
        let replacement_command: Option<&str> = None;
        let replacement_subagent: Option<&str> = None;
        session
            .client
            .execute(
                "INSERT INTO running_tasks \
                 (workspace_id, session_id, task_id, label, full_command, \
                  subagent_session_id, started_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &wid,
                    &race_session,
                    &900i64,
                    &replacement_label,
                    &replacement_command,
                    &replacement_subagent,
                    &replacement_started_at,
                ],
            )
            .await
            .unwrap();
        let replacement = session
            .client
            .query_opt(
                "SELECT label, full_command, subagent_session_id, started_at, \
                        task_id FROM running_tasks \
                 WHERE workspace_id = $1 AND session_id = $2 AND task_id = $3 \
                 ORDER BY started_at DESC LIMIT 1",
                &[&wid, &race_session, &900i64],
            )
            .await
            .unwrap()
            .expect("replacement row is visible before consume");
        assert_eq!(replacement.get::<_, String>("label"), replacement_label);
        assert_eq!(
            replacement
                .get::<_, Option<String>>("full_command")
                .as_deref(),
            replacement_command
        );
        assert_eq!(
            replacement
                .get::<_, Option<String>>("subagent_session_id")
                .as_deref(),
            replacement_subagent
        );
        assert_eq!(
            replacement.get::<_, chrono::NaiveDateTime>("started_at"),
            replacement_started_at
        );
        session
            .consume_unfinished_tasks(&race_session, &old_race)
            .await
            .unwrap();
        let replacement = session
            .client
            .query_opt(
                "SELECT label, started_at FROM running_tasks \
                 WHERE workspace_id = $1 AND session_id = $2 AND task_id = $3 \
                 ORDER BY started_at DESC LIMIT 1",
                &[&wid, &race_session, &900i64],
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replacement.get::<_, String>("label"), replacement_label);
        assert_eq!(
            replacement.get::<_, chrono::NaiveDateTime>("started_at"),
            replacement_started_at
        );

        let own_label = "own task";
        let no_command: Option<&str> = None;
        let no_subagent: Option<&str> = None;
        session
            .client
            .execute(
                "INSERT INTO running_tasks \
                 (workspace_id, session_id, task_id, label, full_command, subagent_session_id, started_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &wid,
                    &child,
                    &task_id,
                    &own_label,
                    &no_command,
                    &no_subagent,
                    &started_at,
                ],
            )
            .await
            .unwrap();

        // This inbound delegate row has the same task id but a different
        // recording session, so consuming the child's exact primary key must
        // leave it untouched.
        let parent_started_at = started_at
            .checked_add_signed(chrono::TimeDelta::microseconds(1))
            .unwrap();
        let parent_label = "inbound task";
        let child_subagent = Some(child.as_str());
        session
            .client
            .execute(
                "INSERT INTO running_tasks \
                 (workspace_id, session_id, task_id, label, full_command, subagent_session_id, started_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &wid,
                    &parent,
                    &task_id,
                    &parent_label,
                    &no_command,
                    &child_subagent,
                    &parent_started_at,
                ],
            )
            .await
            .unwrap();

        let tasks = session.peek_unfinished_tasks(&child).await.unwrap();
        assert_eq!(tasks.len(), 1, "peek returns only the child's own row");
        assert_eq!(tasks[0].task_id, task_id as u64);
        assert_eq!(tasks[0].label, own_label);
        session
            .consume_unfinished_tasks(&child, &tasks)
            .await
            .unwrap();

        let own = session
            .client
            .query_opt(
                "SELECT task_id FROM running_tasks \
                 WHERE workspace_id = $1 AND session_id = $2 AND task_id = $3",
                &[&wid, &child, &task_id],
            )
            .await
            .unwrap();
        assert!(own.is_none(), "the exact own primary-key row is gone");

        // Exercise the typed Some(subagent_session_id) consume branch too.
        session
            .record_task_start(&child, 902, "linked task", None, Some(&parent))
            .await
            .unwrap();
        let linked = session.peek_unfinished_tasks(&child).await.unwrap();
        assert_eq!(linked.len(), 1);
        assert_eq!(
            linked[0].subagent_session_id.as_deref(),
            Some(parent.as_str())
        );
        session
            .consume_unfinished_tasks(&child, &linked)
            .await
            .unwrap();
        assert!(
            session
                .peek_unfinished_tasks(&child)
                .await
                .unwrap()
                .is_empty()
        );

        let inbound = session
            .client
            .query_opt(
                "SELECT task_id, subagent_session_id FROM running_tasks \
                 WHERE workspace_id = $1 AND session_id = $2 AND task_id = $3",
                &[&wid, &parent, &task_id],
            )
            .await
            .unwrap()
            .expect("distinct inbound parent row remains");
        let inbound_task_id: i64 = inbound.get("task_id");
        assert_eq!(inbound_task_id, task_id);
        assert_eq!(
            inbound
                .get::<_, Option<String>>("subagent_session_id")
                .as_deref(),
            Some(child.as_str())
        );
    }

    #[tokio::test]
    async fn running_tasks_label_for_subagent_returns_latest() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let subagent = format!("sub-label-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &subagent)
            .await
            .unwrap();
        assert_eq!(
            session.label_for_subagent(&subagent).await.unwrap(),
            None,
            "no rows yet → no label"
        );

        // Two delegate tasks for the same subagent; the newest started_at wins.
        let parent = format!("parent-label-{}", crate::session::new_id());
        session
            .record_task_start(&parent, 20, "first label", None, Some(&subagent))
            .await
            .unwrap();
        session
            .record_task_start(&parent, 21, "latest label", None, Some(&subagent))
            .await
            .unwrap();
        assert_eq!(
            session
                .label_for_subagent(&subagent)
                .await
                .unwrap()
                .as_deref(),
            Some("latest label"),
            "newest running_tasks row wins"
        );

        // Another subagent's rows never leak into this lookup.
        let other = format!("other-label-{}", crate::session::new_id());
        assert_eq!(session.label_for_subagent(&other).await.unwrap(), None);

        // Completing the delegate rows removes the display label.
        session.clear_task(&parent, 20).await.unwrap();
        session.clear_task(&parent, 21).await.unwrap();
        assert_eq!(session.label_for_subagent(&subagent).await.unwrap(), None);
    }

    #[tokio::test]
    async fn running_tasks_all_subagent_labels_returns_latest_per_subagent() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        // `all_subagent_labels()` reads every row of the workspace, so this test
        // owns a fresh one and cannot see another run's labels.
        let wid = unique_workspace_id();
        let subagent = format!("sub-all-labels-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &subagent)
            .await
            .unwrap();
        assert!(
            session.all_subagent_labels().await.unwrap().is_empty(),
            "no rows yet → empty map"
        );

        // Two delegate tasks for the same subagent; the newest started_at
        // wins (record_task_start timestamps are strictly increasing).
        let parent = format!("parent-all-labels-{}", crate::session::new_id());
        session
            .record_task_start(&parent, 20, "first label", None, Some(&subagent))
            .await
            .unwrap();
        session
            .record_task_start(&parent, 21, "latest label", None, Some(&subagent))
            .await
            .unwrap();
        let labels = session.all_subagent_labels().await.unwrap();
        assert_eq!(
            labels.get(&subagent).and_then(|label| label.as_deref()),
            Some("latest label"),
            "newest running_tasks row wins"
        );

        // Another subagent's rows are in the map too, and rows without a
        // subagent id never leak into it.
        let other = format!("other-all-labels-{}", crate::session::new_id());
        session
            .record_task_start(&parent, 30, "other label", None, Some(&other))
            .await
            .unwrap();
        session
            .record_task_start(&parent, 40, "no subagent", None, None)
            .await
            .unwrap();
        let labels = session.all_subagent_labels().await.unwrap();
        assert_eq!(
            labels.get(&other).and_then(|label| label.as_deref()),
            Some("other label")
        );
        assert_eq!(labels.len(), 2, "rows without a subagent id are excluded");
    }

    // ------------------------------------------------------------------
    // sessions — metadata audit table (integration)
    // ------------------------------------------------------------------

    /// `list_meta_diagnostic(Some(live))` (the `?exclude=archived_children`
    /// pushdown) keeps only pinned sessions, unarchived roots, and live ids,
    /// evaluated on each session's LATEST snapshot: an archive or a late
    /// parent-link backfill must not be undone by older rows. Runs only
    /// with GREPTIME_PG set, against a fresh workspace id.
    #[tokio::test]
    async fn sessions_meta_sidebar_filter_keeps_current_snapshot_state() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = derive_workspace_id(Path::new(&format!(
            "/tmp/e-agent-test-sidebar-{}",
            crate::session::new_id()
        )));
        let sid = format!("gt-sidebar-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        for (id, parent) in [
            ("keep-main", None),
            ("arch-main", None),
            ("pin-arch", None),
            ("idle-child", Some("keep-main")),
            ("live-child", Some("keep-main")),
            ("late-child", None),
        ] {
            session
                .create_meta(id, None, None, parent, None, None)
                .await
                .unwrap();
        }
        session.set_archived("arch-main", true).await.unwrap();
        session
            .set_title("arch-main", Some("archived rename"))
            .await
            .unwrap();
        session.set_archived("pin-arch", true).await.unwrap();
        session.set_pinned("pin-arch", true).await.unwrap();
        session
            .create_meta(
                "late-child",
                Some("model-late"),
                None,
                Some("keep-main"),
                None,
                None,
            )
            .await
            .unwrap();

        let (all, _) = session.list_meta_diagnostic(None).await.unwrap();
        assert_eq!(all.len(), 6, "unfiltered list unchanged");

        let live: HashSet<String> = ["live-child".to_owned()].into_iter().collect();
        let (rows, diagnostic) = session.list_meta_diagnostic(Some(&live)).await.unwrap();
        let mut ids: Vec<&str> = rows.iter().map(|m| m.session_id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["keep-main", "live-child", "pin-arch"]);
        assert_eq!(diagnostic.logical_rows, 3);

        let empty = HashSet::new();
        let (rows, _) = session.list_meta_diagnostic(Some(&empty)).await.unwrap();
        let mut ids: Vec<&str> = rows.iter().map(|m| m.session_id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["keep-main", "pin-arch"]);
    }

    #[tokio::test]
    async fn sessions_meta_create_list_touch_audit() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-meta-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // create → the list sees it immediately (synchronous create).
        session
            .create_meta(
                &sid,
                Some("model-x"),
                Some("main"),
                None,
                None,
                Some("delegate label"),
            )
            .await
            .unwrap();
        let list = session.list_meta().await.unwrap();
        let created = list
            .iter()
            .find(|m| m.session_id == sid)
            .expect("created session must be listed");
        assert_eq!(created.model.as_deref(), Some("model-x"));
        assert_eq!(created.role.as_deref(), Some("main"));
        assert_eq!(created.entry_count, 0);
        assert_eq!(
            created.title.as_deref(),
            Some("delegate label"),
            "a title supplied at creation is recorded"
        );

        // create is idempotent: a second create appends nothing, and a
        // different title on resume never overwrites the creation title.
        session
            .create_meta(
                &sid,
                Some("model-x"),
                Some("main"),
                None,
                None,
                Some("resume title"),
            )
            .await
            .unwrap();
        assert_eq!(
            session.audit_meta(&sid).await.unwrap().len(),
            1,
            "re-create must not append a second creation snapshot"
        );
        let list = session.list_meta().await.unwrap();
        assert_eq!(
            list.iter()
                .find(|m| m.session_id == sid)
                .unwrap()
                .title
                .as_deref(),
            Some("delegate label"),
            "resume keeps the creation title"
        );

        // touch twice → audit trail has 3 rows (create + 2 touches), the
        // list still returns one latest snapshot, created_at survives.
        session.touch_meta().await.unwrap();
        session.touch_meta().await.unwrap();
        let trail = session.audit_meta(&sid).await.unwrap();
        assert_eq!(trail.len(), 3, "create + 2 touches = 3 audit rows");
        let list = session.list_meta().await.unwrap();
        let latest = list
            .iter()
            .find(|m| m.session_id == sid)
            .expect("session still listed after touches");
        assert_eq!(
            latest.created_at, created.created_at,
            "touch must preserve created_at"
        );
        assert!(
            latest.last_active_at > created.last_active_at,
            "touch must advance last_active_at"
        );
    }

    /// Every snapshot row is stamped with the writing process's identity
    /// (`pid@hostname#nonce`): after create_meta + touch, both the list
    /// (latest snapshot) and the audit trail (every row) carry
    /// `writer == process_identity()`.
    #[tokio::test]
    async fn sessions_meta_writer_is_process_identity() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-meta-writer-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // create → the snapshot row is stamped with this process's identity.
        session
            .create_meta(&sid, Some("model-x"), None, None, None, None)
            .await
            .unwrap();
        session.touch_meta().await.unwrap();
        session.touch_meta().await.unwrap();

        // The list view (latest snapshot per session) carries the writer.
        let list = session.list_meta().await.unwrap();
        let latest = list
            .iter()
            .find(|m| m.session_id == sid)
            .expect("created session must be listed");
        assert_eq!(
            latest.writer.as_deref(),
            Some(process_identity()),
            "latest snapshot writer must be this process's identity"
        );

        // The audit trail stamps every row, not just the newest.
        for row in session.audit_meta(&sid).await.unwrap() {
            assert_eq!(
                row.writer.as_deref(),
                Some(process_identity()),
                "every audit row is stamped with the writing process"
            );
        }

        // A fresh connect re-reads the stamped writer from the DB (the
        // cached row is built from the table, not reconstructed).
        let resumed = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        let resumed_latest = resumed
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("resumed session must still be listed");
        assert_eq!(
            resumed_latest.writer.as_deref(),
            Some(process_identity()),
            "reconnect must read the writer back from the snapshot row"
        );
    }

    #[tokio::test]
    async fn sessions_meta_entry_count_is_next_seq() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-meta-seq-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        let entries = test_entries();

        // entry_count = next_seq (MAX(seq)+1 at connect, advanced by
        // append) — not a physical row count.
        session.append(&entries[..3]).await.unwrap();
        assert_eq!(session.next_seq.load(Ordering::Acquire), 3);
        session
            .create_meta(&sid, Some("m"), None, None, None, None)
            .await
            .unwrap();
        let list = session.list_meta().await.unwrap();
        let meta = list
            .iter()
            .find(|m| m.session_id == sid)
            .expect("created session must be listed");
        assert_eq!(meta.entry_count, 3, "create carries next_seq");

        // A touch after more appends carries the advanced next_seq.
        session.append(&entries[3..5]).await.unwrap();
        assert_eq!(session.next_seq.load(Ordering::Acquire), 5);
        session.touch_meta().await.unwrap();
        let list = session.list_meta().await.unwrap();
        let latest = list
            .iter()
            .find(|m| m.session_id == sid)
            .expect("session still listed after touch");
        assert_eq!(latest.entry_count, 5, "touch carries next_seq");
    }

    #[tokio::test]
    async fn child_session_ids_uses_latest_parent_snapshot() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let root = format!("test-gt-child-root-{}", crate::session::new_id());
        let other = format!("test-gt-child-other-{}", crate::session::new_id());
        let old_root_to_null = format!("test-gt-child-old-root-{}", crate::session::new_id());
        let other_to_root = format!("test-gt-child-other-root-{}", crate::session::new_id());
        let latest_other = format!("test-gt-child-latest-other-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &root).await.unwrap();

        // Each pair is an append-only metadata history. The query must use
        // only the latest parent: old root -> NULL is excluded, other ->
        // root is included, and root -> other is excluded.
        for (child_id, parent) in [
            (&old_root_to_null, Some(root.as_str())),
            (&old_root_to_null, None),
            (&other_to_root, Some(other.as_str())),
            (&other_to_root, Some(root.as_str())),
            (&latest_other, Some(root.as_str())),
            (&latest_other, Some(other.as_str())),
        ] {
            let timestamp = us_to_datetime(next_event_time_us());
            session
                .client
                .execute(
                    "INSERT INTO sessions \
                     (workspace_id, session_id, created_at, last_active_at, entry_count, parent_session_id) \
                     VALUES ($1, $2, $3, $4, $5, $6)",
                    &[&wid, child_id, &timestamp, &timestamp, &0i64, &parent],
                )
                .await
                .unwrap();
        }

        let mut children = session.child_session_ids(&root).await.unwrap();
        children.sort();
        assert_eq!(children, vec![other_to_root.clone()]);
    }

    #[tokio::test]
    async fn sessions_meta_touch_never_self_creates() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-meta-nocreate-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // No row exists (fresh subagent whose parent has not written yet):
        // a touch must skip, never fabricate its own row (R3).
        session.touch_meta().await.unwrap();
        assert!(
            session.audit_meta(&sid).await.unwrap().is_empty(),
            "touch must not self-create a row"
        );

        // Once the parent's row lands, the next touch reads it back
        // (read-on-miss) and appends a complete snapshot carrying the
        // immutable columns.
        session
            .create_meta(
                &sid,
                Some("sub-model"),
                Some("fixer"),
                Some("parent-x"),
                Some(7),
                None,
            )
            .await
            .unwrap();
        session.touch_meta().await.unwrap();
        let trail = session.audit_meta(&sid).await.unwrap();
        assert_eq!(trail.len(), 2, "parent create + subagent touch");
        let latest = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("session listed");
        assert_eq!(latest.model.as_deref(), Some("sub-model"));
        assert_eq!(latest.role.as_deref(), Some("fixer"));
        assert_eq!(latest.parent_session_id.as_deref(), Some("parent-x"));
        assert_eq!(latest.parent_task_id, Some(7));
    }

    /// btw/subagent parent-link backfill: `SessionFactory::build` writes
    /// the first row with parent = None, and the parent process's later
    /// `create_meta` records the real link by appending ONE fresh snapshot
    /// (append-only, never UPDATE). The backfill is idempotent — re-
    /// recording the same session appends nothing once the link is set —
    /// and an existing parent link is never overwritten.
    #[tokio::test]
    async fn sessions_meta_backfills_parent_link_once() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-meta-backfill-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // 1. build writes the first row with parent = None.
        session
            .create_meta(&sid, Some("model-x"), Some("main"), None, None, None)
            .await
            .unwrap();
        let trail = session.audit_meta(&sid).await.unwrap();
        assert_eq!(trail.len(), 1);
        assert_eq!(trail[0].parent_session_id, None);
        let original_created_at = trail[0].created_at;

        // 2. the parent records the real link → one fresh row is appended,
        //    the old row is kept, and the latest snapshot carries the link.
        session
            .create_meta(
                &sid,
                Some("model-x"),
                Some("main"),
                Some("parent-1"),
                Some(7),
                None,
            )
            .await
            .unwrap();
        let trail = session.audit_meta(&sid).await.unwrap();
        assert_eq!(trail.len(), 2, "backfill appends one row, old row kept");
        let latest = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("session listed");
        assert_eq!(latest.parent_session_id.as_deref(), Some("parent-1"));
        assert_eq!(latest.parent_task_id, Some(7));
        assert_eq!(
            latest.created_at, original_created_at,
            "backfill must preserve the original creation time"
        );

        // 3. idempotent: re-recording the same parent appends nothing.
        session
            .create_meta(
                &sid,
                Some("model-x"),
                Some("main"),
                Some("parent-1"),
                Some(7),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            session.audit_meta(&sid).await.unwrap().len(),
            2,
            "re-backfill with the same parent must not append"
        );

        // 4. a different parent never overwrites the recorded link.
        session
            .create_meta(
                &sid,
                Some("model-x"),
                Some("main"),
                Some("parent-2"),
                Some(8),
                None,
            )
            .await
            .unwrap();
        let trail = session.audit_meta(&sid).await.unwrap();
        assert_eq!(
            trail.len(),
            2,
            "existing parent link must not be overwritten"
        );
        let latest = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("session listed");
        assert_eq!(
            latest.parent_session_id.as_deref(),
            Some("parent-1"),
            "the first recorded link wins"
        );

        // 5. create_meta without a parent over an existing parent-less row
        //    appends nothing (the plain resume path stays a no-op).
        let sid2 = format!(
            "test-gt-meta-backfill-noparent-{}",
            crate::session::new_id()
        );
        let session2 = GreptimeSession::connect(&conn, &wid, &sid2).await.unwrap();
        session2
            .create_meta(&sid2, Some("model-x"), Some("main"), None, None, None)
            .await
            .unwrap();
        session2
            .create_meta(&sid2, Some("model-x"), Some("main"), None, None, None)
            .await
            .unwrap();
        assert_eq!(
            session2.audit_meta(&sid2).await.unwrap().len(),
            1,
            "parent-less create over an existing parent-less row must not append"
        );
    }

    /// Missing-model backfill: rows written by `backfill_sessions`
    /// (pre-table era) carry `model = NULL`; the next `create_meta` that
    /// knows the model (the parent process at btw/subagent spawn, or
    /// `SessionFactory::build` on a main-session resume) appends ONE fresh
    /// snapshot filling the model. Idempotent — once the model is set, a
    /// later create_meta appends nothing; an existing model is never
    /// overwritten.
    #[tokio::test]
    async fn sessions_meta_backfills_missing_model_once() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-meta-model-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // 1. a pre-table row: model NULL, no parent (backfill_sessions
        //    signature — create_meta with model/parent None).
        session
            .create_meta(&sid, None, None, None, None, None)
            .await
            .unwrap();
        let trail = session.audit_meta(&sid).await.unwrap();
        assert_eq!(trail.len(), 1);
        assert_eq!(trail[0].model, None);
        let original_created_at = trail[0].created_at;

        // 2. btw spawn's create_meta (model + parent) → one fresh row fills
        //    both; old row kept; latest snapshot carries model + parent.
        session
            .create_meta(&sid, Some("model-y"), None, Some("parent-1"), Some(7), None)
            .await
            .unwrap();
        let trail = session.audit_meta(&sid).await.unwrap();
        assert_eq!(trail.len(), 2, "backfill appends one row, old row kept");
        let latest = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("session listed");
        assert_eq!(latest.model.as_deref(), Some("model-y"));
        assert_eq!(latest.parent_session_id.as_deref(), Some("parent-1"));
        assert_eq!(latest.parent_task_id, Some(7));
        assert_eq!(
            latest.created_at, original_created_at,
            "backfill must preserve the original creation time"
        );

        // 3. idempotent: re-recording with the same model appends nothing.
        session
            .create_meta(&sid, Some("model-y"), None, Some("parent-1"), Some(7), None)
            .await
            .unwrap();
        assert_eq!(
            session.audit_meta(&sid).await.unwrap().len(),
            2,
            "re-backfill with the model already set must not append"
        );

        // 4. a different model never overwrites the recorded one.
        session
            .create_meta(&sid, Some("model-z"), None, Some("parent-1"), Some(7), None)
            .await
            .unwrap();
        let latest = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("session listed");
        assert_eq!(
            latest.model.as_deref(),
            Some("model-y"),
            "the first recorded model wins"
        );
    }

    #[tokio::test]
    async fn sessions_meta_set_title_persists_and_survives_touch() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-title-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // set_title on a session with no row yet is a no-op Ok (R3: never
        // self-create), mirroring touch_meta.
        session.set_title(&sid, Some("ghost title")).await.unwrap();
        assert!(
            session.audit_meta(&sid).await.unwrap().is_empty(),
            "set_title must not self-create a row"
        );

        session
            .create_meta(&sid, Some("model-x"), Some("main"), None, None, None)
            .await
            .unwrap();

        // Rename → the list shows the new title, the audit trail appends
        // one snapshot, created_at survives.
        session.set_title(&sid, Some("My Session")).await.unwrap();
        let list = session.list_meta().await.unwrap();
        let renamed = list
            .iter()
            .find(|m| m.session_id == sid)
            .expect("session still listed after rename");
        assert_eq!(renamed.title.as_deref(), Some("My Session"));
        assert_eq!(
            renamed.model.as_deref(),
            Some("model-x"),
            "rename preserves other columns"
        );
        assert_eq!(
            session.audit_meta(&sid).await.unwrap().len(),
            2,
            "create + rename = 2 audit rows"
        );

        // touch carries the title: the append-only snapshot semantics mean
        // the newest row still has it.
        session.touch_meta().await.unwrap();
        let latest = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("session listed after touch");
        assert_eq!(
            latest.title.as_deref(),
            Some("My Session"),
            "touch preserves title"
        );
        assert_eq!(
            latest.created_at, renamed.created_at,
            "touch must preserve created_at"
        );

        // Clearing (None) stores NULL and is visible on the read path.
        session.set_title(&sid, None).await.unwrap();
        let latest = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("session listed after clear");
        assert_eq!(latest.title, None, "clear stores NULL");
    }

    #[tokio::test]
    async fn sessions_meta_set_pinned_persists_and_survives_touch() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-pin-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // set_pinned on a session with no row yet is a no-op Ok (R3: never
        // self-create), mirroring set_title / touch_meta.
        session.set_pinned(&sid, true).await.unwrap();
        assert!(
            session.audit_meta(&sid).await.unwrap().is_empty(),
            "set_pinned must not self-create a row"
        );

        session
            .create_meta(&sid, Some("model-x"), Some("main"), None, None, None)
            .await
            .unwrap();
        let created = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("created session must be listed");
        assert_eq!(
            created.pinned, None,
            "a fresh session reads as never-touched (None)"
        );

        // Pin → the list shows pinned=true, the audit trail appends one
        // snapshot, created_at survives.
        session.set_pinned(&sid, true).await.unwrap();
        let list = session.list_meta().await.unwrap();
        let pinned = list
            .iter()
            .find(|m| m.session_id == sid)
            .expect("session still listed after pin");
        assert_eq!(pinned.pinned, Some(true));
        assert_eq!(
            pinned.model.as_deref(),
            Some("model-x"),
            "pin preserves other columns"
        );
        assert_eq!(
            session.audit_meta(&sid).await.unwrap().len(),
            2,
            "create + pin = 2 audit rows"
        );

        // touch carries the pin: the append-only snapshot semantics mean
        // the newest row still has it.
        session.touch_meta().await.unwrap();
        let latest = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("session listed after touch");
        assert_eq!(latest.pinned, Some(true), "touch preserves the pin flag");
        assert_eq!(
            latest.created_at, pinned.created_at,
            "touch must preserve created_at"
        );

        // Unpin stores Some(false) — distinct from the None of a
        // never-touched session, both read as unpinned.
        session.set_pinned(&sid, false).await.unwrap();
        let latest = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("session listed after unpin");
        assert_eq!(latest.pinned, Some(false), "unpin stores Some(false)");
    }

    #[tokio::test]
    async fn sessions_meta_set_archived_persists_and_survives_touch() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        let wid = workspace_id();
        let sid = format!("test-gt-archive-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();

        // set_archived on a session with no row yet is a no-op Ok (R3:
        // never self-create), mirroring set_pinned / set_title / touch_meta.
        session.set_archived(&sid, true).await.unwrap();
        assert!(
            session.audit_meta(&sid).await.unwrap().is_empty(),
            "set_archived must not self-create a row"
        );

        session
            .create_meta(&sid, Some("model-x"), Some("main"), None, None, None)
            .await
            .unwrap();
        let created = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("created session must be listed");
        assert_eq!(
            created.archived, None,
            "a fresh session reads as never-touched (None)"
        );

        // Archive → the list shows archived=true, the audit trail appends
        // one snapshot, created_at survives.
        session.set_archived(&sid, true).await.unwrap();
        let list = session.list_meta().await.unwrap();
        let archived = list
            .iter()
            .find(|m| m.session_id == sid)
            .expect("session still listed after archive");
        assert_eq!(archived.archived, Some(true));
        assert_eq!(
            archived.model.as_deref(),
            Some("model-x"),
            "archive preserves other columns"
        );
        assert_eq!(
            session.audit_meta(&sid).await.unwrap().len(),
            2,
            "create + archive = 2 audit rows"
        );

        // touch carries the archived flag: the append-only snapshot
        // semantics mean the newest row still has it.
        session.touch_meta().await.unwrap();
        let latest = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("session listed after touch");
        assert_eq!(
            latest.archived,
            Some(true),
            "touch preserves the archived flag"
        );
        assert_eq!(
            latest.created_at, archived.created_at,
            "touch must preserve created_at"
        );

        // Restore stores Some(false) — distinct from the None of a
        // never-touched session, both read as unarchived.
        session.set_archived(&sid, false).await.unwrap();
        let latest = session
            .list_meta()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("session listed after restore");
        assert_eq!(latest.archived, Some(false), "restore stores Some(false)");
    }

    #[tokio::test]
    async fn sessions_meta_backfill_is_idempotent() {
        let conn = conn_str();
        if conn == "skipped" {
            eprintln!("skipping: GREPTIME_PG not set");
            return;
        }
        // Isolated workspace: backfill aggregates per workspace and the
        // other tests share the default workspace id.
        let wid = derive_workspace_id(Path::new("/tmp/e-agent-backfill-test"));
        let sid = format!("test-gt-bf-{}", crate::session::new_id());
        let session = GreptimeSession::connect(&conn, &wid, &sid).await.unwrap();
        let entries = test_entries();

        // Pre-table session: transcript rows, no metadata rows.
        session.append(&entries[..3]).await.unwrap();
        assert!(session.audit_meta(&sid).await.unwrap().is_empty());

        session.backfill_sessions().await.unwrap();
        let list = session.list_meta().await.unwrap();
        // Scoped to this session, not the whole workspace: `backfill_sessions`
        // aggregates per workspace, and earlier runs of this very test leave
        // `session_entries` behind (there is no entries-deletion API), so a
        // repeat run on the same DB re-creates their meta rows and the
        // workspace is never empty.
        let mine: Vec<_> = list.iter().filter(|m| m.session_id == sid).collect();
        assert_eq!(
            mine.len(),
            1,
            "backfill created exactly one row for this session"
        );
        let meta = mine[0];
        assert_eq!(meta.entry_count, 3, "MAX(seq)+1, not COUNT");
        assert_eq!(meta.model, None, "pre-table sessions have no model");

        // Idempotent: a second run inserts nothing; this session's row is
        // identical.
        session.backfill_sessions().await.unwrap();
        let list = session.list_meta().await.unwrap();
        let mine: Vec<_> = list.iter().filter(|m| m.session_id == sid).collect();
        assert_eq!(mine.len(), 1, "second backfill adds no second row");
        assert_eq!(mine[0].entry_count, 3);
        assert_eq!(mine[0].created_at, meta.created_at);
        assert_eq!(mine[0].last_active_at, meta.last_active_at);
        assert_eq!(
            session.audit_meta(&sid).await.unwrap().len(),
            1,
            "second backfill appends nothing"
        );
    }
}
