//! SQLite/turso-backed session storage. Optional runtime-selectable
//! backend via `[session] backend = "sqlite"`. Uses the pure-Rust turso
//! engine (a SQLite-compatible in-process database, no C toolchain) for
//! the `session_entries` transcript table, the `running_tasks` state table
//! and the `sessions` metadata audit table — the same three-table layout
//! and behavioral contracts as the GreptimeDB backend (see
//! [`crate::session_greptime`]), against a local database file
//! (`:memory:` works for tests) instead of a remote database.
//!
//! Timestamps are stored as INTEGER microseconds-since-epoch
//! (`event_time_us` / `last_active_at` / `started_at_us`) and converted
//! back to `chrono::NaiveDateTime` on the read path, so callers see
//! exactly the types the Greptime backend returns.
//!
//! Non-goals: no Storage trait, no migration of existing JSONL sessions.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use crate::agent::SessionEntry;
use crate::output_receipt::{
    ReceiptError, ReceiptErrorKind, VerifiedRef, field_bytes, validate_location_for_store,
};
use crate::session_store::{
    EntryLocation, HistoryEntry, HistoryQuery, LocatedKey, SessionMeta, UsageRow, datetime_to_us,
    decode_history_rows, dedup_raw_entries, dedup_raw_located, entry_kind, entry_payload_hash,
    format_conflict_error, is_error, next_event_time_us, process_identity, us_to_datetime,
    workspace_id_fingerprint,
};
// Public path preserved for symmetry with `session_greptime` (the function
// was a `pub fn` defined here before the shared-helper extraction).
pub use crate::session_store::derive_workspace_id;

/// DDL for the session entries table. Idempotent. The primary key carries
/// `seq` + `event_time_us` so same-seq retries (a new `event_time_us`
/// every write, see [`next_event_time_us`]) append a NEW physical row
/// instead of colliding; the read path deduplicates per seq keeping the
/// latest event_time (see [`dedup_raw_entries`]) — exactly Greptime's
/// contract, with the append log modeled on a real row-level PK instead of
/// the engine's append mode.
const CREATE_TABLE: &str = r#"
CREATE TABLE IF NOT EXISTS session_entries (
    workspace_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    event_time_us INTEGER NOT NULL,
    entry_kind TEXT NOT NULL,
    payload TEXT NOT NULL,
    schema_version INTEGER NOT NULL DEFAULT 1,
    is_error INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (workspace_id, session_id, seq, event_time_us),
    -- Schema-level maxLength for session ids, mirroring
    -- `MAX_SESSION_ID_LEN` (the receipt payload validation and the
    -- `validate_session_name` callers enforce the same bound).
    CHECK (length(session_id) <= 128)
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
/// table, not a log: real UPDATE/DELETE is allowed, and `record_task_start`
/// upserts (`INSERT ... ON CONFLICT DO UPDATE`), so re-recording a
/// `task_id` (the per-process background counter may repeat across
/// restarts) simply overwrites the old row.
const CREATE_TABLE_RUNNING_TASKS: &str = r#"
CREATE TABLE IF NOT EXISTS running_tasks (
    workspace_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    task_id INTEGER NOT NULL,
    label TEXT NOT NULL,
    full_command TEXT NULL,
    subagent_session_id TEXT NULL,
    started_at_us INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, session_id, task_id)
)
"#;

/// DDL for the session PR/issue link table. Idempotent. One row per
/// (workspace, session, url): the URL ALONE is the identity, and `kind` is an
/// attribute of that URL — linking the same URL once as a plain `link` and
/// once as a `pr` is one link, and an unlink by URL needs no kind. The url is
/// stored CANONICAL (the GitHub object it denotes, see
/// [`crate::session_store::canonical_ref_url`]), so one pull request can only
/// ever be one row.
/// `created_at_us` orders the chips oldest-first; a re-add keeps its original
/// position. This is a separate row table on purpose: links are not
/// session metadata, so writes never touch the `sessions` snapshot log.
const CREATE_TABLE_SESSION_REFS: &str = r#"
CREATE TABLE IF NOT EXISTS session_refs (
    workspace_id TEXT NOT NULL,
    session_id   TEXT NOT NULL,
    url          TEXT NOT NULL,
    kind         TEXT NOT NULL,
    created_at_us INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, session_id, url)
)
"#;

/// The session_refs URL-identity rebuild, in order, as ONE unit: each
/// statement is only correct together with the others. An interrupted run
/// that kept the rename would leave every link in
/// `session_refs_legacy_kind`, and the next `connect` — which creates the
/// new-key table before it probes it — would find the right schema, skip the
/// migration, and strand those links forever. See
/// [`rebuild_session_refs_url_identity`].
const MIGRATE_SESSION_REFS_URL_IDENTITY: [&str; 4] = [
    "ALTER TABLE session_refs RENAME TO session_refs_legacy_kind",
    CREATE_TABLE_SESSION_REFS,
    "INSERT OR REPLACE INTO session_refs \
     (workspace_id, session_id, url, kind, created_at_us) \
     SELECT workspace_id, session_id, url, kind, created_at_us \
     FROM session_refs_legacy_kind ORDER BY created_at_us ASC",
    "DROP TABLE session_refs_legacy_kind",
];

// Test seam: the statement index after which
// `rebuild_session_refs_url_identity` behaves as if the process died there, so
// a test can prove an interrupted migration strands nothing. Thread-local so
// parallel tests on other connections are unaffected.
#[cfg(test)]
thread_local! {
    static MIGRATION_INTERRUPT_AFTER: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Set (or clear) the interruption point for THIS thread's next connect.
#[cfg(test)]
pub(crate) fn interrupt_refs_migration_after(statement: Option<usize>) {
    MIGRATION_INTERRUPT_AFTER.with(|after| after.set(statement));
}

/// DDL for the sessions metadata table. Idempotent.
///
/// Semantics: an append-only lifecycle AUDIT log, not a one-row-per-session
/// upsert table. Every create/touch appends a COMPLETE snapshot row
/// (created_at/model/role/parent/entry_count/title/pinned/archived/writer
/// all carried on every row) at a fresh `last_active_at`; the list view
/// keeps the newest `last_active_at` per session. Because each row is a
/// full snapshot, a touch can never wipe immutable columns: there is no
/// partial-row rewrite at all.
///
/// `title` is the user-assigned session name (manual, never auto-generated;
/// `NULL` = unnamed, the frontend shows the id). `pinned` is the user pin
/// flag (`NULL` = never touched, reads as unpinned; the list sorts pinned
/// sessions first). `archived` is the user archive flag (`NULL` = never
/// touched, reads as unarchived; archived sessions are hidden from the
/// default list and folded into the sidebar's archived group). `writer` is
/// the process identity of the process that wrote this snapshot row
/// (`pid@hostname#nonce`, see [`process_identity`]): an audit trail of who
/// wrote each snapshot, and a best-effort hint in concurrent-write
/// conflict errors.
///
/// Unlike Greptime's `TIME INDEX (last_active_at)`, the SQLite primary key
/// carries `last_active_at` as well, so two snapshots of the same session
/// written in the same microsecond collide loudly (a real INSERT error)
/// instead of silently overwriting. [`next_event_time_us`] is strictly
/// monotonic per process, so this can only ever happen across processes
/// sharing one database file.
const CREATE_TABLE_SESSIONS: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    workspace_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_active_at INTEGER NOT NULL,
    model TEXT NULL,
    "role" TEXT NULL,
    entry_count INTEGER NOT NULL DEFAULT 0,
    parent_session_id TEXT NULL,
    parent_task_id INTEGER NULL,
    title TEXT NULL,
    pinned INTEGER NULL,
    archived INTEGER NULL,
    writer TEXT NULL,
    acp_session_id TEXT NULL,
    PRIMARY KEY (workspace_id, session_id, last_active_at)
)
"#;

/// DDL for the token-usage statistics table. Idempotent. One row per model
/// call whose usage is worth accounting (regular turns, compactions, the
/// desktop-pet summarizer), scoped to (workspace, session) like
/// `session_entries`. The primary key carries only `(workspace_id,
/// session_id, seq)` (no `event_time_us`). For "regular"/"compact" rows `seq`
/// is the just-committed assistant/compaction entry's actual
/// `session_entries.seq` (threaded from the runner's commit result);
/// "summarizer" rows have no committed entry and fall back to the strictly
/// monotonic per-process microsecond clock ([`next_event_time_us`]), so within
/// one process no two rows of the same session can collide. Across processes
/// sharing one database file a same-seq write would collide loudly (a real
/// INSERT error) — the write is best-effort and the runner is single-writer
/// per session, so this is acceptable, exactly like the `sessions` snapshot PK.
///
/// The read path is a plain `GROUP BY session_id, model, kind` aggregate
/// ([`Self::usage_summary`]); no per-seq dedup is needed.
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
    workspace_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    event_time_us INTEGER NOT NULL,
    model TEXT NOT NULL,
    kind TEXT NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_hit_tokens INTEGER NULL,
    cache_miss_tokens INTEGER NULL,
    reasoning_tokens INTEGER NULL,
    finish_reason TEXT NULL,
    PRIMARY KEY (workspace_id, session_id, seq)
)
"#;

/// One `backfill_sessions` aggregate row:
/// `(session_id, entry_count, created_at_us, last_active_at_us)`.
type BackfillRow = (String, i64, i64, i64);

pub struct SqliteSession {
    /// The shared turso connection, guarded by an async mutex so every
    /// `&self` method can serialize its statements against concurrent
    /// callers (the store hands the session out behind a tokio Mutex, and
    /// the delegate's closure-based persistence path shares it further).
    conn: Arc<tokio::sync::Mutex<turso::Connection>>,
    /// Next sequence number for appends within this session. Interior
    /// mutability because every append path takes `&self` while the store
    /// hands the session out behind a tokio Mutex.
    next_seq: std::sync::Mutex<i64>,
    workspace_id: String,
    session_id: String,
    /// Hex SHA-256 of the backend-instance identity (backend kind +
    /// normalized database path). Receipts carry this hash — never the
    /// path — and `read_field` rejects a receipt bound to another database
    /// file before querying.
    backend_fp: String,
    /// The session's latest metadata snapshot, cached at connect time so
    /// every touch carries the immutable columns (created_at/model/role/
    /// parent/title/pinned) without re-reading them. `None` = no row yet
    /// (brand-new session, or a subagent whose parent has not written its
    /// row yet).
    /// Interior mutability because every touch path takes `&self`.
    cached_meta: std::sync::Mutex<Option<SessionMeta>>,
    /// `sessions.acp_session_id` exists (its migration at connect succeeded).
    /// When it does not, metadata reads project `NULL` in its place and writes
    /// omit the column: ordinary session creation keeps working, while
    /// [`Self::set_acp_session_id`] fails instead of reporting a write it
    /// cannot make (the ACP layer treats `Ok` as "the id is durable").
    acp_available: bool,
}

/// The shared `sessions` metadata projection, in [`row_to_meta`] order.
const META_COLUMNS: &str = "created_at, last_active_at, model, \"role\", entry_count, \
     parent_session_id, parent_task_id, title, pinned, archived, writer, acp_session_id";

/// The same projection for a database whose `sessions.acp_session_id`
/// migration failed: `NULL` stands in for the missing column, so the column
/// layout — and therefore [`row_to_meta`], `create_meta`, and every other
/// metadata read — is unchanged and only the ACP reuse feature degrades.
const META_COLUMNS_WITHOUT_ACP: &str = "created_at, last_active_at, model, \"role\", \
     entry_count, parent_session_id, parent_task_id, title, pinned, archived, writer, \
     NULL AS acp_session_id";

/// Ensure the parent directory of the database file exists before turso
/// opens it, so a configured `path = "~/.local/share/e-agent/sessions.db"`-style
/// location works even when the directory has never been created (e.g. on
/// a fresh Windows install where `D:/.e-agent/` does not exist yet).
///
/// Idempotent: `create_dir_all` is a no-op once the directory exists, so
/// multiple workspaces sharing one database file each calling this at
/// connect time is fine — nothing is re-created. `:memory:` and bare file
/// names (`sessions.db` with no parent) are skipped.
fn ensure_db_parent_dir(db_path: &str) -> Result<(), String> {
    let path = Path::new(db_path);
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "cannot create parent directory '{}' for SQLite database '{db_path}': {e}",
                    parent.display()
                )
            })
        }
        _ => Ok(()),
    }
}

/// Rebuild `session_refs` under the URL identity in ONE transaction.
///
/// The statements rename the legacy (kind-keyed) table away, create the
/// URL-keyed one, copy every row across and drop the old table. Run
/// separately, a crash between two of them is indistinguishable from success
/// on the next start: the schema probe sees a URL-keyed `session_refs` and
/// never looks for the leftover legacy table, so a rename-without-copy
/// silently loses every link in the database. In one transaction those
/// intermediate states are unobservable — a failure rolls the rebuild back,
/// leaving the legacy table intact, and a process death leaves the write
/// lock's transaction to SQLite's own recovery, which discards it the same
/// way. The next `connect` then retries the whole rebuild from the top.
async fn rebuild_session_refs_url_identity(conn: &mut turso::Connection) -> Result<(), String> {
    // BEGIN IMMEDIATE, like `append_located`: reserve the write lock before
    // the probe-and-copy window instead of upgrading a read snapshot in the
    // middle of it.
    let tx = conn
        .transaction_with_behavior(turso::transaction::TransactionBehavior::Immediate)
        .await
        .map_err(|e| format!("cannot begin session_refs migration: {e}"))?;
    let outcome: Result<(), String> = async {
        for (index, sql) in MIGRATE_SESSION_REFS_URL_IDENTITY.iter().enumerate() {
            tx.execute(sql, ())
                .await
                .map_err(|e| format!("cannot migrate session_refs to URL identity: {e}"))?;
            #[cfg(not(test))]
            let _ = index;
            #[cfg(test)]
            if MIGRATION_INTERRUPT_AFTER.with(std::cell::Cell::get) == Some(index) {
                // Stand-in for the process dying here: the loop stops, no
                // COMMIT is issued, and unwinding drops the connection.
                panic!("simulated process death after session_refs migration statement {index}");
            }
        }
        Ok(())
    }
    .await;
    match outcome {
        Ok(()) => tx
            .commit()
            .await
            .map_err(|e| format!("cannot commit session_refs migration: {e}")),
        Err(error) => {
            // Explicit rollback: turso's Transaction drop defers the ROLLBACK
            // to the connection's next operation, which would leave the write
            // lock held across the error return.
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

/// One stored link row: (workspace, session, url, kind, created_at_us).
type StoredRef = (String, String, String, String, i64);

/// Every stored link row, in no particular order.
async fn stored_refs(conn: &turso::Connection) -> Result<Vec<StoredRef>, String> {
    let mut rows = conn
        .query(
            "SELECT workspace_id, session_id, url, kind, created_at_us FROM session_refs",
            (),
        )
        .await
        .map_err(|e| format!("cannot read session links: {e}"))?;
    let mut stored = Vec::new();
    while let Some(row) = rows
        .next()
        .await
        .map_err(|e| format!("cannot read session links: {e}"))?
    {
        let text = |index: usize| -> Result<String, String> {
            Ok(row
                .get_value(index)
                .map_err(|e| format!("cannot read session links: {e}"))?
                .as_text()
                .cloned()
                .unwrap_or_default())
        };
        let created = row
            .get_value(4)
            .map_err(|e| format!("cannot read session links: {e}"))?
            .as_integer()
            .copied()
            .unwrap_or_default();
        stored.push((text(0)?, text(1)?, text(2)?, text(3)?, created));
    }
    stored.sort();
    Ok(stored)
}

/// The same rows with every URL replaced by the canonical URL of the object
/// it denotes ([`crate::session_store::canonical_ref_url`]), one row per
/// (workspace, session, canonical url). Two rows that collapse into one keep
/// the EARLIEST `created_at_us` — and that row's kind — so a chip keeps the
/// position the human first saw it in.
///
/// A row whose kind the URL contradicts is repaired on the way
/// ([`crate::session_store::upgraded_ref_kind`]): a stack stored as a plain
/// `link` before stacks existed becomes a `stack`, which is the ONLY
/// transition — every other row keeps the kind it holds.
fn canonical_refs(stored: &[StoredRef]) -> Vec<StoredRef> {
    let mut merged: std::collections::BTreeMap<(String, String, String), (String, i64)> =
        std::collections::BTreeMap::new();
    for (workspace, session, url, kind, created) in stored {
        let url = crate::session_store::canonical_ref_url(url).unwrap_or_else(|_| url.clone());
        let kind = crate::session_store::upgraded_ref_kind(kind, &url)
            .map(str::to_owned)
            .unwrap_or_else(|| kind.clone());
        let slot = merged
            .entry((workspace.clone(), session.clone(), url))
            .or_insert_with(|| (kind.clone(), *created));
        if *created < slot.1 {
            *slot = (kind, *created);
        }
    }
    merged
        .into_iter()
        .map(|((workspace, session, url), (kind, created))| {
            (workspace, session, url, kind, created)
        })
        .collect()
}

/// Rewrite stored links as their canonical object URL, once. A database that
/// already says what it means is only READ: the repair takes the write lock
/// (and rewrites the table in ONE transaction) only when a row needs it.
///
/// The first `stored_refs` is a scan of the WHOLE `session_refs` table — it
/// has no workspace predicate, because a canonical form is a property of the
/// URL, not of the workspace — so every `connect` pays it. That is why the
/// session LIST request reads through the server's one already-opened store
/// (`crate::server`'s `list_store`) instead of connecting per read phase.
async fn normalize_session_ref_urls(conn: &mut turso::Connection) -> Result<(), String> {
    #[cfg(test)]
    crate::session_store::note_connect_ref_scan();
    let stored = stored_refs(conn).await?;
    if canonical_refs(&stored) == stored {
        return Ok(());
    }
    // Re-read inside the write transaction: the repair must not drop a link
    // another process added between the probe and the rewrite.
    let tx = conn
        .transaction_with_behavior(turso::transaction::TransactionBehavior::Immediate)
        .await
        .map_err(|e| format!("cannot begin session_refs normalization: {e}"))?;
    let outcome: Result<(), String> = async {
        let stored = stored_refs(&tx).await?;
        tx.execute("DELETE FROM session_refs", ())
            .await
            .map_err(|e| format!("cannot normalize session links: {e}"))?;
        for (workspace, session, url, kind, created) in canonical_refs(&stored) {
            tx.execute(
                "INSERT INTO session_refs \
                 (workspace_id, session_id, url, kind, created_at_us) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                (
                    workspace.as_str(),
                    session.as_str(),
                    url.as_str(),
                    kind.as_str(),
                    created,
                ),
            )
            .await
            .map_err(|e| format!("cannot normalize session links: {e}"))?;
        }
        Ok(())
    }
    .await;
    match outcome {
        Ok(()) => tx
            .commit()
            .await
            .map_err(|e| format!("cannot commit session_refs normalization: {e}")),
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

impl SqliteSession {
    /// Connect to the SQLite/turso database file and ensure the tables
    /// exist. `db_path` is a path to a SQLite-compatible database file
    /// (`:memory:` works for tests); `workspace_id` is derived from the
    /// canonical workspace root (see [`derive_workspace_id`]) and scopes
    /// sessions to their workspace; `session_id` binds this store to one
    /// session (like the Greptime backend, the store is per-session).
    ///
    /// Sets `PRAGMA journal_mode=WAL` (a no-op for `:memory:`) and
    /// `PRAGMA busy_timeout=5000` so processes sharing one file wait out
    /// short writer locks instead of failing, seeds `next_seq` from
    /// `MAX(seq)` and caches the session's latest metadata snapshot.
    pub async fn connect(
        db_path: &str,
        workspace_id: &str,
        session_id: &str,
    ) -> Result<Self, String> {
        ensure_db_parent_dir(db_path)?;
        let db = turso::Builder::new_local(db_path)
            .build()
            .await
            .map_err(|e| format!("cannot open SQLite database '{db_path}': {e}"))?;
        let mut conn = db
            .connect()
            .map_err(|e| format!("cannot connect to SQLite database '{db_path}': {e}"))?;

        // `PRAGMA journal_mode=WAL` is a row-returning pragma (turso's
        // `execute` rejects statements that return rows; `:memory:` answers
        // "memory" and file databases switch to WAL). Drain the result row.
        {
            let mut rows = conn
                .query("PRAGMA journal_mode=WAL", ())
                .await
                .map_err(|e| format!("cannot set journal_mode=WAL on '{db_path}': {e}"))?;
            while rows
                .next()
                .await
                .map_err(|e| format!("cannot set journal_mode=WAL on '{db_path}': {e}"))?
                .is_some()
            {}
        }
        // Wait out short writer locks from other processes sharing the file
        // (e.g. a TUI + Web pair) instead of failing immediately.
        conn.busy_timeout(std::time::Duration::from_millis(5000))
            .map_err(|e| format!("cannot set busy_timeout on '{db_path}': {e}"))?;

        conn.execute(CREATE_TABLE, ())
            .await
            .map_err(|e| format!("cannot create session_entries table: {e}"))?;
        // Index for the `entry_kind`-filtered probes (last compaction seq,
        // latest goal before a fork cut, fork marker detection, unfinished
        // background lookup): without it each is a full scan of the
        // session's entries. Idempotent, so an existing database picks it
        // up on its next connect. A failed CREATE INDEX does NOT block the
        // connection — the probes stay correct, just unindexed (same
        // philosophy as the ALTER migrations above).
        if let Err(error) = conn
            .execute(
                "CREATE INDEX IF NOT EXISTS idx_session_entries_kind \
                 ON session_entries (workspace_id, session_id, entry_kind, seq, event_time_us)",
                (),
            )
            .await
        {
            tracing::warn!(
                "e-agent: cannot create session_entries kind index \
                 (kind-filtered session lookups remain unindexed): {error}"
            );
        }
        conn.execute(CREATE_TABLE_RUNNING_TASKS, ())
            .await
            .map_err(|e| format!("cannot create running_tasks table: {e}"))?;
        conn.execute(CREATE_TABLE_SESSION_REFS, ())
            .await
            .map_err(|e| format!("cannot create session_refs table: {e}"))?;
        conn.execute(CREATE_TABLE_SESSIONS, ())
            .await
            .map_err(|e| format!("cannot create sessions table: {e}"))?;
        conn.execute(CREATE_TABLE_USAGE, ())
            .await
            .map_err(|e| format!("cannot create usage_entries table: {e}"))?;

        // The URL is the link identity now. Databases created before that
        // change still key session_refs by (workspace, session, kind, url);
        // `CREATE TABLE IF NOT EXISTS` cannot change a primary key, so probe
        // and rebuild once. The rebuild is ONE transaction, so an
        // interruption cannot leave the links in the legacy table where
        // nothing would ever read them again.
        {
            let mut rows = conn
                .query("PRAGMA table_info(session_refs)", ())
                .await
                .map_err(|e| format!("cannot inspect session_refs table schema: {e}"))?;
            let mut kind_is_key = false;
            while let Some(row) = rows
                .next()
                .await
                .map_err(|e| format!("cannot inspect session_refs table schema: {e}"))?
            {
                let name = row
                    .get_value(1)
                    .map_err(|e| format!("cannot inspect session_refs table schema: {e}"))?
                    .as_text()
                    .cloned()
                    .unwrap_or_default();
                let pk = row
                    .get_value(5)
                    .map_err(|e| format!("cannot inspect session_refs table schema: {e}"))?
                    .as_integer()
                    .copied()
                    .unwrap_or(0);
                if name == "kind" && pk > 0 {
                    kind_is_key = true;
                }
            }
            if kind_is_key {
                rebuild_session_refs_url_identity(&mut conn).await?;
            }
        }
        // The stored URL is the OBJECT's canonical URL now, so the fragment
        // and casing spellings an older build stored are folded into the one
        // row they always denoted (earliest `created_at_us` wins). Without
        // this a database would silently keep duplicates that a re-add of the
        // canonical URL can no longer reach.
        normalize_session_ref_urls(&mut conn).await?;

        // Idempotent schema migration for the `title`, `pinned`,
        // `archived` and `writer` columns — a table-structure evolution:
        // the `sessions` table shipped without them, so pre-existing
        // databases need an ALTER (fresh databases already have them via
        // CREATE_TABLE_SESSIONS above; `CREATE TABLE IF NOT EXISTS` never
        // adds columns, so without this the shared column-bearing SELECTs
        // would hard-error on an old database file — the same failure
        // mode `pinned` would have hit, and which `archived` — a newer
        // column — definitely hits). There are no historical rows to
        // backfill: old rows simply read the columns back as NULL (the
        // read path treats them as `Option`).
        //
        // Mirrors the Greptime backend's probe-then-ALTER pattern
        // (session_greptime.rs): probe `PRAGMA table_info(sessions)` for
        // each column, `ALTER TABLE sessions ADD COLUMN` when missing
        // (the ALTER deliberately omits an explicit NULL constraint —
        // see the turso quirk note below). A failed migration must NOT
        // block the connection — if ALTER errors anyway we keep running
        // with the feature degraded: the meta-row cache below is skipped
        // and later column-bearing queries fail loudly with context;
        // transcript operations are unaffected.
        let mut title_available = true;
        let mut pinned_available = true;
        let mut archived_available = true;
        let mut writer_available = true;
        let mut acp_available = true;
        {
            let mut rows = conn
                .query("PRAGMA table_info(sessions)", ())
                .await
                .map_err(|e| format!("cannot inspect sessions table schema: {e}"))?;
            let mut columns: Vec<String> = Vec::new();
            while let Some(row) = rows
                .next()
                .await
                .map_err(|e| format!("cannot inspect sessions table schema: {e}"))?
            {
                // PRAGMA table_info columns: cid, name, type, notnull,
                // dflt_value, pk — the name is index 1.
                if let Some(name) = row
                    .get_value(1)
                    .map_err(|e| format!("cannot inspect sessions table schema: {e}"))?
                    .as_text()
                {
                    columns.push(name.clone());
                }
            }
            // Keep the added column types identical to CREATE_TABLE_SESSIONS
            // (TEXT for title/writer, INTEGER for the boolean flags) so a
            // migrated old database and a fresh database share one schema.
            // NOTE: turso's ALTER TABLE ADD COLUMN mis-parses an explicit
            // trailing `NULL` as NOT NULL (CREATE TABLE is unaffected —
            // fresh DBs keep nullable columns), so the ALTER must OMIT the
            // constraint; ADD COLUMN defaults to nullable anyway.
            let migrations: [(&str, &str, &str, &mut bool); 5] = [
                ("title", "TEXT", "session titles", &mut title_available),
                (
                    "pinned",
                    "INTEGER",
                    "session pinning",
                    &mut pinned_available,
                ),
                (
                    "archived",
                    "INTEGER",
                    "session archiving",
                    &mut archived_available,
                ),
                ("writer", "TEXT", "writer audit", &mut writer_available),
                (
                    "acp_session_id",
                    "TEXT",
                    "ACP session reuse",
                    &mut acp_available,
                ),
            ];
            for (name, sql_type, feature, available) in migrations {
                if columns.iter().any(|c| c == name) {
                    continue; // column already present (fresh DB or migrated)
                }
                let sql = format!("ALTER TABLE sessions ADD COLUMN {name} {sql_type}");
                if let Err(error) = conn.execute(&sql, ()).await {
                    *available = false;
                    tracing::warn!(
                        "e-agent: cannot add sessions.{name} column ({feature} unavailable): \
                         {error}"
                    );
                }
            }
        }

        {
            let mut rows = conn
                .query("PRAGMA table_info(running_tasks)", ())
                .await
                .map_err(|e| format!("cannot inspect running_tasks table schema: {e}"))?;
            let mut columns: Vec<String> = Vec::new();
            while let Some(row) = rows
                .next()
                .await
                .map_err(|e| format!("cannot inspect running_tasks table schema: {e}"))?
            {
                if let Some(name) = row
                    .get_value(1)
                    .map_err(|e| format!("cannot inspect running_tasks table schema: {e}"))?
                    .as_text()
                {
                    columns.push(name.clone());
                }
            }

            // Same probe-then-ALTER for the `full_command` column of the
            // `running_tasks` table (the full untruncated bash command,
            // added after the table shipped so the UI can show it after a
            // restart). Pre-existing databases need the ALTER; fresh
            // databases already have the column via
            // CREATE_TABLE_RUNNING_TASKS above. Old rows read the column
            // back as NULL, which `task_full_command` reports as `None`
            // ("no full command on record"). A failed ALTER does NOT block
            // the connection: the feature degrades — `record_task_start`
            // fails loudly on the missing column, transcript operations
            // are unaffected (the same migration philosophy).
            if !columns.iter().any(|c| c == "full_command")
                && let Err(error) = conn
                    .execute("ALTER TABLE running_tasks ADD COLUMN full_command TEXT", ())
                    .await
            {
                tracing::warn!(
                    "e-agent: cannot add running_tasks.full_command column \
                     (background-task full-command persistence unavailable): {error}"
                );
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
            let mut rows = conn
                .query("PRAGMA table_info(usage_entries)", ())
                .await
                .map_err(|e| format!("cannot inspect usage_entries table schema: {e}"))?;
            let mut columns: Vec<String> = Vec::new();
            while let Some(row) = rows
                .next()
                .await
                .map_err(|e| format!("cannot inspect usage_entries table schema: {e}"))?
            {
                // PRAGMA table_info columns: cid, name, type, notnull,
                // dflt_value, pk — the name is index 1.
                if let Some(name) = row
                    .get_value(1)
                    .map_err(|e| format!("cannot inspect usage_entries table schema: {e}"))?
                    .as_text()
                {
                    columns.push(name.clone());
                }
            }
            // Keep the added column types identical to
            // CREATE_TABLE_USAGE (INTEGER for the token counts, TEXT for
            // finish_reason). NOTE: same turso quirk as the sessions
            // migration — omit the explicit NULL constraint; ADD COLUMN
            // defaults to nullable anyway.
            let migrations: [(&str, &str, &str); 4] = [
                ("cache_hit_tokens", "INTEGER", "usage cache-hit tokens"),
                ("cache_miss_tokens", "INTEGER", "usage cache-miss tokens"),
                ("reasoning_tokens", "INTEGER", "usage reasoning tokens"),
                ("finish_reason", "TEXT", "usage finish reason"),
            ];
            for (name, sql_type, feature) in migrations {
                if columns.iter().any(|c| c == name) {
                    continue; // column already present (fresh DB or migrated)
                }
                let sql = format!("ALTER TABLE usage_entries ADD COLUMN {name} {sql_type}");
                if let Err(error) = conn.execute(&sql, ()).await {
                    tracing::warn!(
                        "e-agent: cannot add usage_entries.{name} column ({feature} unavailable): \
                         {error}"
                    );
                }
            }
        }

        // Index for the batched subagent-label lookup: `/api/sessions`
        // resolves every subagent label with ONE `all_subagent_labels`
        // query instead of a per-subagent N+1, and without an index that
        // query is a full table scan. Idempotent; a failed CREATE INDEX
        // does NOT block the connection — the feature degrades back to the
        // per-item `label_for_subagent` loop (same philosophy as the ALTER
        // migrations above).
        if let Err(error) = conn
            .execute(
                "CREATE INDEX IF NOT EXISTS idx_running_tasks_subagent \
                 ON running_tasks (workspace_id, subagent_session_id)",
                (),
            )
            .await
        {
            tracing::warn!(
                "e-agent: cannot create running_tasks subagent index \
                 (batched subagent-label lookup unavailable): {error}"
            );
        }

        // Cache the session's latest metadata snapshot (if any) so later
        // touches rewrite complete rows without re-reading immutable
        // columns. The table is append-only; the newest row per session
        // wins (ORDER BY last_active_at DESC LIMIT 1). Skipped when a
        // feature column is unavailable (failed migration): the cache
        // query references the columns and would error on an unmigrated
        // table, exactly like Greptime's degraded mode.
        let cached_meta = if title_available
            && pinned_available
            && archived_available
            && writer_available
            && acp_available
        {
            let mut rows = conn
                    .query(
                        "SELECT created_at, last_active_at, model, \"role\", entry_count, \
                                parent_session_id, parent_task_id, title, pinned, archived, writer, acp_session_id \
                         FROM sessions \
                         WHERE workspace_id = ?1 AND session_id = ?2 \
                         ORDER BY last_active_at DESC LIMIT 1",
                        (workspace_id, session_id),
                    )
                    .await
                    .map_err(|e| format!("cannot query session metadata: {e}"))?;
            match rows
                .next()
                .await
                .map_err(|e| format!("cannot query session metadata: {e}"))?
            {
                Some(row) => Some(row_to_meta(&row, session_id)?),
                None => None,
            }
        } else {
            None
        };

        let session = Self {
            conn: Arc::new(tokio::sync::Mutex::new(conn)),
            next_seq: std::sync::Mutex::new(0),
            workspace_id: workspace_id.to_string(),
            session_id: session_id.to_string(),
            backend_fp: crate::session_store::backend_instance_fingerprint(
                "sqlite",
                &crate::session_store::normalize_db_path(db_path),
            ),
            cached_meta: std::sync::Mutex::new(cached_meta),
            acp_available,
        };

        // Seed next_seq from the DB's current max seq (see db_max_seq).
        let max_seq = session.db_max_seq().await?;
        *session.next_seq.lock().unwrap() = max_seq
            .checked_add(1)
            .ok_or_else(|| format!("max_seq overflow in connect for session '{session_id}'"))?;
        Ok(session)
    }

    /// Query the current DB max seq for this session
    /// (`COALESCE(MAX(seq), -1)` → `-1` for an empty partition). Scans the
    /// full session partition, acceptable because sessions are append-only
    /// and bounded by typical turn counts. Used to seed `next_seq` at
    /// connect and to detect concurrent writers before every append.
    async fn db_max_seq(&self) -> Result<i64, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT COALESCE(MAX(seq), -1) AS max_seq \
                 FROM session_entries \
                 WHERE workspace_id = ?1 AND session_id = ?2",
                (self.workspace_id.as_str(), self.session_id.as_str()),
            )
            .await
            .map_err(|e| format!("cannot query max seq: {e}"))?;
        let row = rows
            .next()
            .await
            .map_err(|e| format!("cannot query max seq: {e}"))?
            .ok_or_else(|| "cannot query max seq: no row returned".to_string())?;
        row.get_value(0)
            .map_err(|e| format!("cannot query max seq: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| "cannot query max seq: not an integer".to_string())
    }

    /// Advance next_seq from a snapshot length (the number of contiguous
    /// seq 0..N entries that were just loaded).
    ///
    /// - Rejects `len < current next_seq` (rewind / monotonicity violation).
    /// - Rejects lengths that overflow `i64` (impossible for a real session).
    /// - The caller must have verified that the loaded snapshot is a
    ///   complete 0..N range so that `len` is the correct next seq
    ///   (importer TOCTOU re-read pattern).
    pub fn advance_next_seq_from_snapshot_len(&self, len: usize) -> Result<(), String> {
        let next: i64 = i64::try_from(len)
            .map_err(|_| "snapshot length overflowed i64 (impossible for a real session)")?;
        let mut guard = self.next_seq.lock().unwrap();
        if next < *guard {
            return Err(format!(
                "next_seq rewind: current={}, requested={}; \
                 monotonic advance only (use snapshot length, not DB row count)",
                *guard, next,
            ));
        }
        *guard = next;
        Ok(())
    }

    /// The session's live entry count (`next_seq` = `MAX(seq)+1`,
    /// maintained in memory on every append). Cheap metadata for the
    /// sessions list — no DB query, unlike the sessions-table
    /// `entry_count` snapshot which only refreshes on touch.
    pub fn entry_count(&self) -> i64 {
        *self.next_seq.lock().unwrap()
    }

    /// Load all entries for this session, deduplicated by seq (latest
    /// event_time wins) and sorted by winning event_time ASC, then seq ASC.
    /// Delegates to [`Self::load_with_seq`].
    pub async fn load(&self) -> Result<Vec<SessionEntry>, String> {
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
    ///    compared. If all are identical (idempotent retry at the same
    ///    microsecond), they are folded into one logical entry. If **any**
    ///    differ, this returns an error with the seq, event_time, session
    ///    id, and manual-inspection guidance.
    ///
    /// 3. Output is ordered by the winning event_time ASC, then seq ASC.
    pub async fn load_with_seq(&self) -> Result<Vec<(i64, SessionEntry)>, String> {
        self.load_history_with_seq(&self.workspace_id, &self.session_id)
            .await
    }

    /// Read one explicitly scoped transcript through this existing database
    /// connection. This is SELECT-only and does not create a session binding.
    pub async fn load_history_with_seq(
        &self,
        workspace_id: &str,
        session_id: &str,
    ) -> Result<Vec<(i64, SessionEntry)>, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn.query(
            "SELECT seq, event_time_us, payload FROM session_entries WHERE workspace_id = ?1 AND session_id = ?2 ORDER BY event_time_us ASC, seq ASC",
            (workspace_id, session_id),
        ).await.map_err(|e| format!("cannot load session entries: {e}"))?;
        let mut raw = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot load session entries: {e}"))?
        {
            let seq = row
                .get_value(0)
                .map_err(|e| format!("cannot load session entries: {e}"))?
                .as_integer()
                .copied()
                .ok_or_else(|| "cannot load session entries: seq is not an integer".to_owned())?;
            let event_time = row
                .get_value(1)
                .map_err(|e| format!("cannot load session entries: {e}"))?
                .as_integer()
                .copied()
                .ok_or_else(|| {
                    "cannot load session entries: event_time is not an integer".to_owned()
                })?;
            let payload = row
                .get_value(2)
                .map_err(|e| format!("cannot load session entries: {e}"))?
                .as_text()
                .map(|v| v.to_string())
                .ok_or_else(|| "cannot load session entries: payload is not text".to_owned())?;
            raw.push((seq, us_to_datetime(event_time), payload));
        }
        dedup_raw_entries(&raw, session_id, workspace_id, "event_time_us")
    }

    /// Resolve and select only logical history winners in SQL. The schema's
    /// `(workspace_id, session_id, seq, event_time_us)` primary key makes each
    /// selected winner physical row unique; decoding remains selected-only.
    pub async fn query_history(&self, query: &HistoryQuery) -> Result<Vec<HistoryEntry>, String> {
        if query.exact_seq.is_some() && query.kind.is_some() {
            return Err("exact_seq and kind cannot be combined".into());
        }
        // `concat` keeps every non-empty segment instead of short-circuiting
        // on the first one: an assistant message that carries both text and
        // tool calls must match on either. `json_each` expands the tool_calls
        // array and `json_extract` decodes each element's `name` and
        // `arguments` JSON strings (unescaping them), matching the raw strings
        // the JSONL backend searches instead of the array's escaped JSON text.
        // The `char(10)` prefixed to the tool-call segment mirrors the
        // authoritative `history::searchable_content` newline layout
        // (content + newline + name + newline + arguments), so content `foo`
        // plus name `bar` cannot match `foobar` while `foo\nbar` does, and a
        // contentless tool call keeps its leading newline. A background
        // completion contributes `output` plus `char(10)||label`, exactly the
        // same projection (its `output` is the only copy of a subagent's final
        // receipt), so `search` reaches it on every backend.
        //
        // Three turso quirks shape this projection (all verified against
        // turso 0.7.2; stock SQLite needs neither):
        //  1. `wr.payload` must be qualified — a bare outer column inside a
        //     table-valued function resolves only when the source is a named
        //     table, not a CTE (`Parse error: no such column: payload`).
        //  2. The `json_each` argument is evaluated eagerly for every scanned
        //     row, before the guarding CASE is entered, so it must be safe
        //     for any payload: malformed JSON, a missing path, and a
        //     non-array `tool_calls` all yield `'[]'` (zero rows), never an
        //     evaluation error.
        //  3. `json_each` can also yield individual elements that are not
        //     valid JSON at all (`tool_calls:["not-json"]`); `json_extract`
        //     on such an element aborts the whole query under turso 0.7.2
        //     (malformed-JSON error while stepping), not just that row. The
        //     per-element `json_valid` guard makes a bad element contribute
        //     an empty segment, so an all-malformed row stays inert and a
        //     mixed row still matches its good elements.
        let text = r#"CASE WHEN json_valid(wr.payload) THEN CASE json_extract(wr.payload,'$.type')
 WHEN 'message' THEN concat(
  CASE WHEN json_type(wr.payload,'$.message.User.content')='text' THEN json_extract(wr.payload,'$.message.User.content') END,
  CASE WHEN json_type(wr.payload,'$.message.Assistant.content')='text' THEN json_extract(wr.payload,'$.message.Assistant.content') END,
  char(10)||(SELECT group_concat(CASE WHEN json_valid(value) THEN COALESCE(json_extract(value,'$.name'),'')||char(10)||COALESCE(json_extract(value,'$.arguments'),'') ELSE '' END, char(10)) FROM json_each(CASE WHEN json_valid(wr.payload) THEN CASE WHEN json_type(wr.payload,'$.message.Assistant.tool_calls')='array' THEN json_extract(wr.payload,'$.message.Assistant.tool_calls') ELSE '[]' END ELSE '[]' END)))
 WHEN 'notice' THEN CASE WHEN json_type(wr.payload,'$.text')='text' THEN json_extract(wr.payload,'$.text') END
 WHEN 'background_completion' THEN concat(
  CASE WHEN json_type(wr.payload,'$.output')='text' THEN json_extract(wr.payload,'$.output') END,
  CASE WHEN json_type(wr.payload,'$.label')='text' THEN char(10)||json_extract(wr.payload,'$.label') END) END END"#;
        let predicate = query
            .query
            .as_ref()
            .map(|_| format!(" AND instr({text}, ?3) > 0"))
            .unwrap_or_default();
        // The kind filter reads the WINNER row's `entry_kind` column and, for a
        // message ROLE kind, its payload's `Message` variant key — both applied
        // BEFORE `LIMIT`, so a filtered page is a full page of matches instead
        // of one that filtering shortened, and a superseded version's kind can
        // never decide it. `json_valid` guards the role probe: turso aborts a
        // whole query on malformed JSON inside `json_type`, and an undecodable
        // payload is inert everywhere else too.
        let kind = " AND (?9 IS NULL OR (wr.entry_kind = ?9 AND (?10 IS NULL OR (CASE WHEN json_valid(wr.payload) THEN json_type(wr.payload, ?10) ELSE NULL END) = 'object')))";
        let exact = " AND (?7 IS NULL OR seq = ?7)";
        let cursor = " AND (?4 IS NULL OR workspace_id > ?4 OR (workspace_id = ?4 AND (session_id > ?5 OR (session_id = ?5 AND seq < ?6))))";
        let sql = format!(
            r#"WITH latest AS (
 SELECT workspace_id,session_id,seq,MAX(event_time_us) winner_time FROM session_entries
 WHERE (?1 IS NULL OR workspace_id=?1) AND (?2 IS NULL OR session_id=?2){exact}{cursor}
 GROUP BY workspace_id,session_id,seq
), winner_rows AS (
 SELECT e.workspace_id,e.session_id,e.seq,e.event_time_us,e.payload,e.entry_kind FROM session_entries e JOIN latest l
 ON e.workspace_id=l.workspace_id AND e.session_id=l.session_id AND e.seq=l.seq AND e.event_time_us=l.winner_time
)
SELECT workspace_id,session_id,seq,event_time_us,payload FROM winner_rows wr WHERE 1=1{predicate}{kind}
 ORDER BY workspace_id ASC, session_id ASC, seq DESC LIMIT ?8"#
        );
        let mut params = vec![
            query
                .workspace_id
                .clone()
                .map(turso::Value::Text)
                .unwrap_or(turso::Value::Null),
            query
                .session_id
                .clone()
                .map(turso::Value::Text)
                .unwrap_or(turso::Value::Null),
            query
                .query
                .clone()
                .map(turso::Value::Text)
                .unwrap_or(turso::Value::Null),
            query
                .after
                .as_ref()
                .map(|v| turso::Value::Text(v.0.clone()))
                .unwrap_or(turso::Value::Null),
            query
                .after
                .as_ref()
                .map(|v| turso::Value::Text(v.1.clone()))
                .unwrap_or(turso::Value::Null),
            query
                .after
                .as_ref()
                .map(|v| turso::Value::Integer(v.2))
                .unwrap_or(turso::Value::Null),
            query
                .exact_seq
                .map(turso::Value::Integer)
                .unwrap_or(turso::Value::Null),
            turso::Value::Integer(query.limit as i64),
            query
                .kind
                .map(|kind| turso::Value::Text(kind.entry_kind.to_owned()))
                .unwrap_or(turso::Value::Null),
            query
                .kind
                .and_then(|kind| kind.message_role)
                .map(|role| turso::Value::Text(format!("$.message.{role}")))
                .unwrap_or(turso::Value::Null),
        ];
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(&sql, turso::params_from_iter(params.drain(..)))
            .await
            .map_err(|e| format!("cannot query session history: {e}"))?;
        let mut raw = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot query session history: {e}"))?
        {
            let text_at = |n| {
                row.get_value(n)
                    .map_err(|e| format!("cannot query session history: {e}"))?
                    .as_text()
                    .cloned()
                    .ok_or_else(|| {
                        "cannot query session history: text column is not text".to_owned()
                    })
            };
            let integer_at = |n| {
                row.get_value(n)
                    .map_err(|e| format!("cannot query session history: {e}"))?
                    .as_integer()
                    .copied()
                    .ok_or_else(|| {
                        "cannot query session history: integer column is not integer".to_owned()
                    })
            };
            raw.push((
                text_at(0)?,
                text_at(1)?,
                integer_at(2)?,
                us_to_datetime(integer_at(3)?),
                text_at(4)?,
            ));
        }
        decode_history_rows(raw, "event_time_us")
    }

    /// Page transcript identities without relying on metadata sidecars.
    pub async fn history_session_keys(
        &self,
        workspace_id: Option<&str>,
        session_id: Option<&str>,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<(String, String)>, String> {
        let mut sql =
            "SELECT DISTINCT workspace_id, session_id FROM session_entries WHERE TRUE".to_owned();
        let mut params = Vec::<turso::Value>::new();
        for (column, value) in [("workspace_id", workspace_id), ("session_id", session_id)] {
            if let Some(value) = value {
                params.push(turso::Value::Text(value.to_owned()));
                sql.push_str(&format!(" AND {column} = ?{}", params.len()));
            }
        }
        if let Some((workspace, session)) = after {
            let w = params.len() + 1;
            let s = w + 1;
            params.extend([
                turso::Value::Text(workspace.to_owned()),
                turso::Value::Text(session.to_owned()),
            ]);
            sql.push_str(&format!(
                " AND (workspace_id > ?{w} OR (workspace_id = ?{w} AND session_id > ?{s}))"
            ));
        }
        sql.push_str(&format!(
            " ORDER BY workspace_id, session_id LIMIT {}",
            limit.min(100)
        ));
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(&sql, turso::params_from_iter(params))
            .await
            .map_err(|e| format!("cannot enumerate session history: {e}"))?;
        let mut keys = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot enumerate session history: {e}"))?
        {
            let workspace = row
                .get_value(0)
                .map_err(|e| e.to_string())?
                .as_text()
                .ok_or("history workspace_id is not text")?
                .to_owned();
            let session = row
                .get_value(1)
                .map_err(|e| e.to_string())?
                .as_text()
                .ok_or("history session_id is not text")?
                .to_owned();
            keys.push((workspace, session));
        }
        Ok(keys)
    }

    /// Load every entry paired with its EXACT physical located key
    /// (`seq` + winning `event_time_us` + payload hash), deduplicated and
    /// ordered exactly like [`Self::load_with_seq`]. The located key pins
    /// the winning physical row: a same-seq later write (a newer
    /// `event_time_us`) never retargets a receipt issued against the older
    /// row — `read_field` re-checks the payload hash and the pinned
    /// `event_time_us`.
    pub async fn load_located(&self) -> Result<Vec<(EntryLocation, SessionEntry)>, String> {
        let raw = self
            .query_raw_entries(
                "SELECT seq, event_time_us, payload FROM session_entries \
                 WHERE workspace_id = ?1 AND session_id = ?2 \
                 ORDER BY event_time_us ASC, seq ASC",
            )
            .await?;
        let fingerprint = workspace_id_fingerprint(&self.workspace_id);
        let located =
            dedup_raw_located(&raw, &self.session_id, &self.workspace_id, "event_time_us")?
                .into_iter()
                .map(|(seq, event_time, entry, raw_payload)| {
                    let event_time_us = datetime_to_us(event_time);
                    let location = EntryLocation {
                        backend: "sqlite",
                        fingerprint: fingerprint.clone(),
                        backend_fp: self.backend_fp.clone(),
                        session: self.session_id.clone(),
                        key: LocatedKey::Sqlite { seq, event_time_us },
                        // Hash the EXACT winning raw payload bytes (the
                        // persisted `payload` string) — the same bytes
                        // `read_field` re-hashes, so a whitespace/key-order
                        // variant can never desync a receipt.
                        entry_hash: entry_payload_hash(&raw_payload),
                    };
                    Ok((location, entry))
                })
                .collect::<Result<Vec<_>, String>>()?;
        Ok(located)
    }

    /// Direct current-session read by logical seq, selecting the newest row.
    pub async fn read_field_direct(
        &self,
        seq: i64,
        field: crate::output_receipt::FieldId,
    ) -> Result<Vec<u8>, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn.query(
            "SELECT payload FROM session_entries WHERE workspace_id = ?1 AND session_id = ?2 AND seq = ?3 ORDER BY event_time_us DESC LIMIT 1",
            (self.workspace_id.as_str(), self.session_id.as_str(), seq),
        ).await.map_err(|e| format!("cannot read entry: {e}"))?;
        let payload = rows
            .next()
            .await
            .map_err(|e| format!("cannot read entry: {e}"))?
            .ok_or_else(|| "entry not found".to_string())?
            .get_value(0)
            .map_err(|e| format!("cannot read entry: {e}"))?
            .as_text()
            .cloned()
            .ok_or_else(|| "entry payload is not text".to_string())?;
        let entry: SessionEntry =
            serde_json::from_str(&payload).map_err(|e| format!("cannot decode entry: {e}"))?;
        field_bytes(&entry, field).ok_or_else(|| "entry does not carry that field".to_string())
    }

    /// Exact-version field read: verify the receipt binding against this
    /// store (backend kind, workspace fingerprint, session), SELECT the
    /// payload pinned by `seq` + `event_time_us` (never latest-wins),
    /// re-check the entry hash, extract the field, and reject total-size
    /// drift. Returns the exact persisted field bytes.
    pub async fn read_field(&self, verified: &VerifiedRef) -> Result<Vec<u8>, String> {
        let location = &verified.location;
        validate_location_for_store(
            location,
            "sqlite",
            &self.workspace_id,
            &self.session_id,
            &self.backend_fp,
        )
        .map_err(|error| error.display())?;
        let LocatedKey::Sqlite { seq, event_time_us } = location.key else {
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                "receipt key shape does not match the sqlite backend",
            )
            .display());
        };
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT payload FROM session_entries \
                 WHERE workspace_id = ?1 AND session_id = ?2 AND seq = ?3 AND event_time_us = ?4",
                (
                    self.workspace_id.as_str(),
                    self.session_id.as_str(),
                    seq,
                    event_time_us,
                ),
            )
            .await
            .map_err(|e| format!("cannot read pinned entry: {e}"))?;
        let mut payload: Option<String> = None;
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot read pinned entry: {e}"))?
        {
            let candidate = row
                .get_value(0)
                .map_err(|e| format!("cannot read pinned entry: {e}"))?
                .as_text()
                .cloned()
                .ok_or_else(|| "cannot read pinned entry: payload is not text".to_string())?;
            // Identical idempotent-retry rows share the hash; the pinned
            // payload must be among them.
            if entry_payload_hash(&candidate) == location.entry_hash {
                payload = Some(candidate);
                break;
            }
        }
        drop(conn);
        let Some(payload) = payload else {
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                format!(
                    "entry not found at pinned location (seq {seq}, event_time_us {event_time_us}) \
                     or its payload changed since the receipt was issued"
                ),
            )
            .display());
        };
        let entry: SessionEntry = serde_json::from_str(&payload).map_err(|error| {
            ReceiptError::new(
                ReceiptErrorKind::Integrity,
                format!("cannot decode pinned entry: {error}"),
            )
            .display()
        })?;
        let bytes = field_bytes(&entry, verified.field).ok_or_else(|| {
            ReceiptError::new(
                ReceiptErrorKind::Integrity,
                "pinned entry no longer carries the receipt's field",
            )
            .display()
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
            .display());
        }
        Ok(bytes)
    }

    /// Run an entry-payload SELECT (first three columns seq, event_time_us,
    /// payload) with the bound session's workspace_id/session_id as the
    /// first two parameters and map every row to the dedup input tuple
    /// `(seq, NaiveDateTime, payload)`.
    async fn query_raw_entries(
        &self,
        sql: &str,
    ) -> Result<Vec<(i64, chrono::NaiveDateTime, String)>, String> {
        self.query_raw_entries_with(sql, &[]).await
    }

    /// Like [`Self::query_raw_entries`] but with extra bound parameters
    /// appended after the workspace_id/session_id pair (`extra` items are
    /// bound as `?3`, `?4`, … in order).
    async fn query_raw_entries_with(
        &self,
        sql: &str,
        extra: &[&i64],
    ) -> Result<Vec<(i64, chrono::NaiveDateTime, String)>, String> {
        let conn = self.conn.lock().await;
        let mut params: Vec<turso::Value> = Vec::with_capacity(2 + extra.len());
        params.push(turso::Value::Text(self.workspace_id.clone()));
        params.push(turso::Value::Text(self.session_id.clone()));
        for v in extra {
            params.push(turso::Value::Integer(**v));
        }
        let mut rows = conn
            .query(sql, turso::params_from_iter(params))
            .await
            .map_err(|e| format!("cannot load session entries: {e}"))?;
        let mut raw = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot load session entries: {e}"))?
        {
            let seq = row
                .get_value(0)
                .map_err(|e| format!("cannot load session entries: {e}"))?
                .as_integer()
                .copied()
                .ok_or_else(|| "cannot load session entries: seq is not an integer".to_string())?;
            let et_us = row
                .get_value(1)
                .map_err(|e| format!("cannot load session entries: {e}"))?
                .as_integer()
                .copied()
                .ok_or_else(|| {
                    "cannot load session entries: event_time is not an integer".to_string()
                })?;
            let payload = row
                .get_value(2)
                .map_err(|e| format!("cannot load session entries: {e}"))?
                .as_text()
                .cloned()
                .ok_or_else(|| "cannot load session entries: payload is not text".to_string())?;
            raw.push((seq, us_to_datetime(et_us), payload));
        }
        Ok(raw)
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
    pub async fn load_head(&self) -> Result<Vec<SessionEntry>, String> {
        let last_comp = self.last_compaction_seq(None).await?;
        let Some(last_comp) = last_comp else {
            return self.load().await;
        };

        let raw = self
            .query_raw_entries_with(
                "SELECT seq, event_time_us, payload FROM session_entries \
                 WHERE workspace_id = ?1 AND session_id = ?2 AND seq >= ?3 \
                 ORDER BY event_time_us ASC, seq ASC",
                &[&last_comp],
            )
            .await?;

        let entries =
            dedup_raw_entries(&raw, &self.session_id, &self.workspace_id, "event_time_us")?
                .into_iter()
                .map(|(_, e)| e)
                .collect();
        Ok(entries)
    }

    /// The backend seq of the newest compaction entry — the first seq of
    /// the head segment returned by [`Self::load_head`]. `None` when the
    /// session has no compaction at all, i.e. the whole session is one
    /// head segment and there is nothing older to load. The TUI uses this
    /// to seed the first [`Self::load_older`] call:
    /// `load_older(head_seq)` fetches the segment immediately before the
    /// head.
    pub async fn head_seq(&self) -> Result<Option<i64>, String> {
        self.last_compaction_seq(None).await
    }

    /// `MAX(seq)` of the newest compaction entry with `seq < before`
    /// (`None` = no upper bound), i.e. the last compaction overall.
    /// The newest row of `kind` at or below `seq`, as `(seq, entry)`: ONE
    /// bounded row selected by the indexed `entry_kind` column, never the
    /// transcript. It answers fork-cut goals (`goal_updated`) and the
    /// continuation fact / fork-boundary probes (`goal_continuation`,
    /// `forked_from`) without loading history.
    pub async fn latest_kind_before(
        &self,
        kind: &str,
        seq: i64,
    ) -> Result<Option<(i64, crate::agent::SessionEntry)>, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT seq, payload FROM session_entries \
                 WHERE workspace_id = ?1 AND session_id = ?2 \
                 AND entry_kind = ?3 AND seq <= ?4 \
                 ORDER BY seq DESC, event_time_us DESC LIMIT 1",
                (
                    self.workspace_id.as_str(),
                    self.session_id.as_str(),
                    kind,
                    seq,
                ),
            )
            .await
            .map_err(|e| format!("cannot query latest {kind} row: {e}"))?;
        let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot query latest {kind} row: {e}"))?
        else {
            return Ok(None);
        };
        let row_seq = row
            .get_value(0)
            .map_err(|e| format!("cannot query latest {kind} row: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| format!("cannot query latest {kind} row: seq is not an integer"))?;
        let payload: String = row
            .get_value(1)
            .map_err(|e| format!("cannot query latest {kind} row: {e}"))?
            .as_text()
            .ok_or_else(|| format!("cannot query latest {kind} row: payload is not text"))?
            .to_owned();
        let entry = serde_json::from_str::<crate::agent::SessionEntry>(&payload)
            .map_err(|e| format!("cannot decode latest {kind} row: {e}"))?;
        Ok(Some((row_seq, entry)))
    }

    /// The newest `goal_updated` row at or below `seq` (the fork cut), as a
    /// decoded [`crate::agent::SessionEntry`]. One bounded row, never the
    /// transcript: a fork must resolve the goal that applies AT ITS CUT, and a
    /// `GoalUpdated` is never embedded in a compaction summary.
    pub async fn latest_goal_before(
        &self,
        seq: i64,
    ) -> Result<Option<crate::agent::SessionEntry>, String> {
        Ok(self
            .latest_kind_before("goal_updated", seq)
            .await?
            .map(|(_, entry)| entry))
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
    /// ([`crate::session_store::dedup_raw_entries`]): this table allows several
    /// physical rows per `seq` (retries), so a row that merely LOOKS like a
    /// marker must not answer for its seq once a newer version superseded it.
    ///
    /// Never a transcript load, and independent of where (or whether) the
    /// session compacted.
    pub async fn has_fork_marker(&self) -> Result<bool, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT DISTINCT seq FROM session_entries \
                 WHERE workspace_id = ?1 AND session_id = ?2 AND entry_kind = 'forked_from' \
                 ORDER BY seq ASC",
                (self.workspace_id.as_str(), self.session_id.as_str()),
            )
            .await
            .map_err(|e| format!("cannot query the fork marker: {e}"))?;
        let mut candidates = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot query the fork marker: {e}"))?
        {
            candidates.push(
                row.get_value(0)
                    .map_err(|e| format!("cannot query the fork marker: {e}"))?
                    .as_integer()
                    .copied()
                    .ok_or_else(|| {
                        "cannot query the fork marker: seq is not an integer".to_string()
                    })?,
            );
        }
        for seq in candidates {
            let rows = conn
                .query(
                    "SELECT seq, event_time_us, payload FROM session_entries \
                     WHERE workspace_id = ?1 AND session_id = ?2 AND seq = ?3",
                    (self.workspace_id.as_str(), self.session_id.as_str(), seq),
                )
                .await
                .map_err(|e| format!("cannot query the fork marker: {e}"))?;
            let raw = rows_to_raw(rows).await?;
            let winners =
                dedup_raw_entries(&raw, &self.session_id, &self.workspace_id, "event_time_us")?;
            if winners
                .iter()
                .any(|(_, entry)| matches!(entry, SessionEntry::ForkedFrom { .. }))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn last_compaction_seq(&self, before: Option<i64>) -> Result<Option<i64>, String> {
        let conn = self.conn.lock().await;
        let mut rows = match before {
            Some(before) => conn
                .query(
                    "SELECT MAX(seq) AS max_seq FROM session_entries \
                     WHERE workspace_id = ?1 AND session_id = ?2 \
                     AND entry_kind = 'compaction' AND seq < ?3",
                    (self.workspace_id.as_str(), self.session_id.as_str(), before),
                )
                .await
                .map_err(|e| format!("cannot query last compaction seq: {e}"))?,
            None => conn
                .query(
                    "SELECT MAX(seq) AS max_seq FROM session_entries \
                     WHERE workspace_id = ?1 AND session_id = ?2 AND entry_kind = 'compaction'",
                    (self.workspace_id.as_str(), self.session_id.as_str()),
                )
                .await
                .map_err(|e| format!("cannot query last compaction seq: {e}"))?,
        };
        let row = rows
            .next()
            .await
            .map_err(|e| format!("cannot query last compaction seq: {e}"))?
            .ok_or_else(|| "cannot query last compaction seq: no row".to_string())?;
        let v = row
            .get_value(0)
            .map_err(|e| format!("cannot query last compaction seq: {e}"))?;
        // MAX(seq) over no rows is NULL.
        if v.is_null() {
            return Ok(None);
        }
        v.as_integer()
            .copied()
            .map(Some)
            .ok_or_else(|| "cannot query last compaction seq: not an integer".to_string())
    }

    /// Load the compaction segment immediately older than `before_seq`:
    /// seq ∈ `[prev_comp, before)` where `prev_comp` is the newest
    /// compaction with `seq < before_seq`. The compaction row that opens
    /// the segment rides with it.
    ///
    /// `limit` enables fixed-size intra-segment paging: when `Some(n)`, the
    /// `n` entries closest to `before_seq` (the segment's tail, i.e. the
    /// newest of the segment) are returned instead of the whole segment,
    /// and the cursor is the seq of the oldest entry of the page — feed it
    /// back as the next `before_seq` to fetch the next older page *within
    /// the same segment*. This keeps the wire size bounded (~`limit` rows)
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
    /// seq is not necessarily contiguous (compaction rows, retried writes),
    /// so paging selects `seq >= start AND seq < before_seq` winner keys
    /// (`MAX(event_time_us)` GROUP BY seq ORDER BY seq DESC LIMIT n — the
    /// tail of the segment), fetches each winning key's payload by primary
    /// key, and reverses the page to ascending order. On the paged path the
    /// limit applies AFTER that SQL-side dedup so same-seq duplicate
    /// physical rows from retried writes never consume limit slots: every
    /// page is exactly `min(n, remaining distinct seqs)` entries and the
    /// cursor chain covers each seq exactly once.
    pub async fn load_older_located(
        &self,
        before_seq: i64,
        limit: Option<usize>,
    ) -> Result<(Vec<(EntryLocation, SessionEntry)>, Option<i64>), String> {
        let prev_comp = self.last_compaction_seq(Some(before_seq)).await?;
        let page = limit.filter(|&n| n > 0);

        let mut raw: Vec<(i64, chrono::NaiveDateTime, String)> = match prev_comp {
            // Middle segment: [prev_comp, before).
            Some(prev) => {
                let conn = self.conn.lock().await;
                if let Some(n) = page {
                    // Winner KEYS only first (`MAX(event_time_us)` per seq,
                    // newest `n` distinct seqs in the segment): the LIMIT
                    // counts distinct seqs, so same-seq duplicate physical
                    // rows (retried writes) cannot consume limit slots and
                    // the cursor chain covers each seq exactly once. Then
                    // fetch each winning key's payload by primary key — no
                    // self-join over the whole session.
                    let key_rows = conn
                        .query(
                            "SELECT seq, MAX(event_time_us) AS me FROM session_entries \
                             WHERE workspace_id = ?1 AND session_id = ?2 \
                             AND seq >= ?3 AND seq < ?4 \
                             GROUP BY seq ORDER BY seq DESC LIMIT ?5",
                            (
                                self.workspace_id.as_str(),
                                self.session_id.as_str(),
                                prev,
                                before_seq,
                                n as i64,
                            ),
                        )
                        .await
                        .map_err(|e| format!("cannot load middle segment page keys: {e}"))?;
                    let keys = rows_to_winner_keys(key_rows).await?;
                    rows_for_winner_keys(&conn, &self.workspace_id, &self.session_id, &keys).await?
                } else {
                    let rows = conn
                        .query(
                            "SELECT seq, event_time_us, payload FROM session_entries \
                             WHERE workspace_id = ?1 AND session_id = ?2 \
                             AND seq >= ?3 AND seq < ?4 \
                             ORDER BY event_time_us ASC, seq ASC",
                            (
                                self.workspace_id.as_str(),
                                self.session_id.as_str(),
                                prev,
                                before_seq,
                            ),
                        )
                        .await
                        .map_err(|e| format!("cannot load middle segment: {e}"))?;
                    rows_to_raw(rows).await?
                }
            }
            // Oldest segment: [0, before). Nothing older follows.
            None => {
                let conn = self.conn.lock().await;
                if let Some(n) = page {
                    // Same winner-key-then-PK lookup as the middle segment:
                    // the LIMIT counts DISTINCT seqs only.
                    let key_rows = conn
                        .query(
                            "SELECT seq, MAX(event_time_us) AS me FROM session_entries \
                             WHERE workspace_id = ?1 AND session_id = ?2 AND seq < ?3 \
                             GROUP BY seq ORDER BY seq DESC LIMIT ?4",
                            (
                                self.workspace_id.as_str(),
                                self.session_id.as_str(),
                                before_seq,
                                n as i64,
                            ),
                        )
                        .await
                        .map_err(|e| format!("cannot load oldest segment page keys: {e}"))?;
                    let keys = rows_to_winner_keys(key_rows).await?;
                    rows_for_winner_keys(&conn, &self.workspace_id, &self.session_id, &keys).await?
                } else {
                    let rows = conn
                        .query(
                            "SELECT seq, event_time_us, payload FROM session_entries \
                             WHERE workspace_id = ?1 AND session_id = ?2 AND seq < ?3 \
                             ORDER BY event_time_us ASC, seq ASC",
                            (
                                self.workspace_id.as_str(),
                                self.session_id.as_str(),
                                before_seq,
                            ),
                        )
                        .await
                        .map_err(|e| format!("cannot load oldest segment: {e}"))?;
                    rows_to_raw(rows).await?
                }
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
        let rows = dedup_raw_located(&raw, &self.session_id, &self.workspace_id, "event_time_us")?
            .into_iter()
            .map(|(seq, event_time, entry, raw_payload)| {
                let location = EntryLocation {
                    backend: "sqlite",
                    fingerprint: fingerprint.clone(),
                    backend_fp: self.backend_fp.clone(),
                    session: self.session_id.clone(),
                    key: LocatedKey::Sqlite {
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

    /// The first `n` LOGICAL stored entries (oldest first) — a BOUNDED probe
    /// for the zero-copy fork marker.
    ///
    /// It selects the first `n` LOGICAL rows in canonical order — the winning
    /// `event_time_us` per seq, `ORDER BY event_time_us ASC, seq ASC` — and
    /// folds the winners with the same conflict handling as every other load.
    /// A numeric `seq < n` cutoff would be wrong: sequences may be sparse (a
    /// child can store its `GoalUpdated` at seq 0 and its `ForkedFrom` marker
    /// at seq 10), and a segment page's LIMIT counts physical retry versions
    /// rather than logical rows. Never reads the whole transcript: an
    /// aggregate query selects `(seq, MAX(event_time_us))` keys only and the
    /// LIMIT bounds the per-key payload lookups.
    pub async fn load_first(&self, n: usize) -> Result<Vec<SessionEntry>, String> {
        if n == 0 {
            return Ok(Vec::new());
        }
        let raw = {
            let conn = self.conn.lock().await;
            // Winner KEYS only first: the first `n` logical `(seq, max
            // event_time_us)` keys ordered by winning event time, then seq.
            // The LIMIT counts distinct seqs, so the probe stays bounded on
            // a sparse or retried transcript. Payloads are fetched per
            // winning key by primary key, keeping every physical row at that
            // key for the tie/conflict check below.
            let key_rows = conn
                .query(
                    "SELECT seq, MAX(event_time_us) AS me FROM session_entries \
                     WHERE workspace_id = ?1 AND session_id = ?2 \
                     GROUP BY seq ORDER BY me ASC, seq ASC LIMIT ?3",
                    (
                        self.workspace_id.as_str(),
                        self.session_id.as_str(),
                        n as i64,
                    ),
                )
                .await
                .map_err(|e| format!("cannot load oldest entries: {e}"))?;
            let keys = rows_to_winner_keys(key_rows).await?;
            rows_for_winner_keys(&conn, &self.workspace_id, &self.session_id, &keys).await?
        };
        let mut entries =
            dedup_raw_entries(&raw, &self.session_id, &self.workspace_id, "event_time_us")?;
        entries.truncate(n);
        Ok(entries.into_iter().map(|(_, entry)| entry).collect())
    }

    /// Load the selected bounded segment without physical locations.
    pub async fn load_older(
        &self,
        before_seq: i64,
        limit: Option<usize>,
    ) -> Result<(Vec<SessionEntry>, Option<i64>), String> {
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
    pub async fn load_oldest(&self) -> Result<(Vec<SessionEntry>, Option<i64>), String> {
        let first_comp: Option<i64> = {
            let conn = self.conn.lock().await;
            let mut rows = conn
                .query(
                    "SELECT MIN(seq) AS min_seq FROM session_entries \
                     WHERE workspace_id = ?1 AND session_id = ?2 AND entry_kind = 'compaction'",
                    (self.workspace_id.as_str(), self.session_id.as_str()),
                )
                .await
                .map_err(|e| format!("cannot query first compaction seq: {e}"))?;
            let row = rows
                .next()
                .await
                .map_err(|e| format!("cannot query first compaction seq: {e}"))?
                .ok_or_else(|| "cannot query first compaction seq: no row".to_string())?;
            let v = row
                .get_value(0)
                .map_err(|e| format!("cannot query first compaction seq: {e}"))?;
            // MIN(seq) over no rows is NULL.
            if v.is_null() {
                None
            } else {
                v.as_integer().copied().map(Some).ok_or_else(|| {
                    "cannot query first compaction seq: not an integer".to_string()
                })?
            }
        };
        let Some(first_comp) = first_comp else {
            // No compaction at all: the head segment covers the whole
            // session, so there is nothing older to load.
            return Ok((Vec::new(), None));
        };

        let raw = self
            .query_raw_entries_with(
                "SELECT seq, event_time_us, payload FROM session_entries \
                 WHERE workspace_id = ?1 AND session_id = ?2 AND seq < ?3 \
                 ORDER BY event_time_us ASC, seq ASC",
                &[&first_comp],
            )
            .await?;

        let entries =
            dedup_raw_entries(&raw, &self.session_id, &self.workspace_id, "event_time_us")?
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
    pub async fn load_newer(
        &self,
        after_seq: i64,
    ) -> Result<(Vec<SessionEntry>, Option<i64>), String> {
        let next_comp: Option<i64> = {
            let conn = self.conn.lock().await;
            let mut rows = conn
                .query(
                    "SELECT MIN(seq) AS min_seq FROM session_entries \
                     WHERE workspace_id = ?1 AND session_id = ?2 \
                     AND entry_kind = 'compaction' AND seq > ?3",
                    (
                        self.workspace_id.as_str(),
                        self.session_id.as_str(),
                        after_seq,
                    ),
                )
                .await
                .map_err(|e| format!("cannot query next compaction seq: {e}"))?;
            let row = rows
                .next()
                .await
                .map_err(|e| format!("cannot query next compaction seq: {e}"))?
                .ok_or_else(|| "cannot query next compaction seq: no row".to_string())?;
            let v = row
                .get_value(0)
                .map_err(|e| format!("cannot query next compaction seq: {e}"))?;
            // MIN(seq) over no rows is NULL.
            if v.is_null() {
                None
            } else {
                v.as_integer()
                    .copied()
                    .map(Some)
                    .ok_or_else(|| "cannot query next compaction seq: not an integer".to_string())?
            }
        };

        let raw: Vec<(i64, chrono::NaiveDateTime, String)> = match next_comp {
            // Middle segment: [after, next_comp).
            Some(next) => {
                self.query_raw_entries_with(
                    "SELECT seq, event_time_us, payload FROM session_entries \
                     WHERE workspace_id = ?1 AND session_id = ?2 \
                     AND seq >= ?3 AND seq < ?4 \
                     ORDER BY event_time_us ASC, seq ASC",
                    &[&after_seq, &next],
                )
                .await?
            }
            // Nothing newer: the caller already holds the head segment.
            None => Vec::new(),
        };

        let entries =
            dedup_raw_entries(&raw, &self.session_id, &self.workspace_id, "event_time_us")?
                .into_iter()
                .map(|(_, e)| e)
                .collect();
        Ok((entries, next_comp))
    }

    /// Append new entries, returning the exact physical located key of
    /// every appended entry (`seq` + `event_time_us`, pinned at INSERT
    /// time).
    ///
    /// Atomicity: max-seq validation, overlap validation, the INSERT, and
    /// the in-memory `next_seq` cursor advance all run inside ONE
    /// `BEGIN IMMEDIATE` transaction (the SQLite file lock is reserved
    /// immediately, so a second writer on the same database file waits
    /// out the whole window instead of interleaving between the max-seq
    /// check and the INSERT). On any failure the transaction rolls back
    /// and `next_seq` is unchanged, so retries of the same slice reuse the
    /// same seq range. Identical-payload duplicates from a
    /// fully-committed-then-retried batch are folded by the read path, and
    /// the returned located keys stay exact on that idempotent-retry path
    /// (they are re-read from the committed rows, never guessed).
    ///
    /// **Concurrent-write detection**: inside the transaction the current
    /// DB max seq is re-read (see [`Self::db_max_seq_in`]) and compared
    /// against our cursor. A second writer that committed rows at or above
    /// our `base_seq` is otherwise invisible — both writers would resume
    /// from their own `next_seq` and silently interleave. The overlap
    /// comparison distinguishes "our own earlier commit" (idempotent
    /// retry: payloads identical → skip re-insertion) from "a foreign
    /// writer" (any payload mismatch → conflict error).
    pub async fn append_located(
        &self,
        entries: &[SessionEntry],
    ) -> Result<Vec<EntryLocation>, String> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let n = entries.len();

        // Validate the complete write range before any DB write.
        // All seqs from base_seq..base_seq+n must be representable as i64
        // and the final cursor must also be in range.
        let base_seq = *self.next_seq.lock().unwrap();
        let n_i64 = i64::try_from(n).map_err(|_| "append count overflowed i64")?;
        let final_cursor = base_seq.checked_add(n_i64).ok_or_else(|| {
            format!(
                "seq range overflow: base_seq={base_seq} count={n}; \
                 max seq would exceed i64::MAX"
            )
        })?;

        // Serialize all entries upfront so serialization errors happen
        // before any database write. The event_time pins are generated
        // here too; they become the actual physical values of the INSERTED
        // rows (locations are only built AFTER the commit, from the real
        // physical rows, so a full/partial overlap can never advertise a
        // freshly generated key that was never committed).
        let fingerprint = workspace_id_fingerprint(&self.workspace_id);
        let mut prepped: Vec<(i64, i64, String, String, bool)> = Vec::with_capacity(n);
        for (i, entry) in entries.iter().enumerate() {
            let seq = base_seq + i as i64;
            let payload = serde_json::to_string(entry)
                .map_err(|e| format!("cannot serialize entry seq {seq}: {e}"))?;
            let kind = entry_kind(entry).to_string();
            let err = is_error(entry);
            let ts = next_event_time_us();
            prepped.push((seq, ts, kind, payload, err));
        }

        let mut conn = self.conn.lock().await;
        // BEGIN IMMEDIATE reserves the write lock up front, so a second
        // writer on the same database file waits out the whole window
        // instead of reading a stale snapshot mid-transaction (turso's
        // default `transaction()` is DEFERRED — the read would establish a
        // snapshot that a concurrent commit invalidates with
        // "database snapshot is stale").
        let tx = conn
            .transaction_with_behavior(turso::transaction::TransactionBehavior::Immediate)
            .await
            .map_err(|e| format!("cannot begin append transaction: {e}"))?;

        // The whole validation + insert window runs inside the transaction.
        // The inner block NEVER commits or rolls back: it returns the
        // outcome and the caller commits (success) or rolls back (any
        // error). turso's `Transaction` drop does NOT execute ROLLBACK —
        // it defers it to the connection's next operation, which would
        // leave the write lock held across an error return.
        let outcome: Result<(Vec<EntryLocation>, i64), String> = async {
            // Concurrent-write detection INSIDE the transaction: re-read
            // the DB max seq after the write lock is held, so no second
            // writer can commit between this check and the INSERT.
            let db_max = db_max_seq_in(&tx, &self.workspace_id, &self.session_id).await?;
            if db_max >= base_seq {
                let overlap_hi = db_max.min(final_cursor - 1);
                let overlap_len = (overlap_hi - base_seq + 1) as usize;
                // Fold the overlapping window to its winning rows and
                // compare with this batch (see `overlap_conflict_seq_in`).
                let conflict_seq = overlap_conflict_seq_in(
                    &tx,
                    &self.workspace_id,
                    &self.session_id,
                    &prepped,
                    base_seq,
                    overlap_hi,
                )
                .await?;
                if let Some(seq) = conflict_seq {
                    // Best-effort writer hint for the error message: read
                    // the latest metadata snapshot's writer from the
                    // sessions audit table. The hint is labeled "latest
                    // metadata writer" because snapshot timing is not
                    // guaranteed to match the conflicting append exactly.
                    // A failed or empty lookup falls back to the plain
                    // message (the `concurrent write conflict` substring is
                    // preserved — `friendly_failure` depends on it).
                    let writer_hint =
                        latest_meta_writer_in(&tx, &self.workspace_id, &self.session_id).await;
                    return Err(format_conflict_error(
                        &self.session_id,
                        db_max,
                        base_seq,
                        seq,
                        writer_hint.as_deref(),
                    ));
                }
                // The whole overlap matches this batch: it is our own
                // earlier commit (committed-then-errored append whose
                // next_seq never advanced). Treat it as already written —
                // the returned locations are the ACTUAL committed physical
                // rows, re-read from the database (never freshly
                // generated).
                if overlap_len == n {
                    let committed = read_winning_rows_in(
                        &tx,
                        &self.workspace_id,
                        &self.session_id,
                        &self.backend_fp,
                        base_seq,
                        overlap_hi,
                    )
                    .await?;
                    // The DB may have advanced beyond our batch (foreign
                    // rows); resume past the true max so we never reuse
                    // foreign seqs.
                    let next = db_max.checked_add(1).ok_or_else(|| {
                        format!(
                            "max_seq overflow advancing next_seq after idempotent \
                             retry in session '{}'",
                            self.session_id
                        )
                    })?;
                    return Ok((committed, next));
                }
                // Partial overlap: the matching prefix stays committed;
                // insert only the remainder. prepped seqs are base_seq+i,
                // so prepped[overlap_len..] continues contiguously from
                // db_max+1 and needs no re-serialization.
                insert_prepped_in(
                    &tx,
                    &self.workspace_id,
                    &self.session_id,
                    &prepped[overlap_len..],
                )
                .await?;
                // Locations: the accepted prefix comes from the ACTUAL
                // committed rows; the inserted suffix from the exact
                // prepped values (which are the committed physical values).
                let mut committed = read_winning_rows_in(
                    &tx,
                    &self.workspace_id,
                    &self.session_id,
                    &self.backend_fp,
                    base_seq,
                    overlap_hi,
                )
                .await?;
                committed.extend(prepped_locations(
                    &prepped[overlap_len..],
                    &fingerprint,
                    &self.backend_fp,
                    &self.session_id,
                ));
                return Ok((committed, final_cursor));
            }
            // No overlap: insert the whole batch. The prepped rows ARE the
            // committed physical rows.
            insert_prepped_in(&tx, &self.workspace_id, &self.session_id, &prepped).await?;
            let locations =
                prepped_locations(&prepped, &fingerprint, &self.backend_fp, &self.session_id);
            Ok((locations, final_cursor))
        }
        .await;

        match outcome {
            Ok((locations, next)) => {
                tx.commit()
                    .await
                    .map_err(|e| format!("cannot commit append transaction: {e}"))?;
                // Advance next_seq only after the commit succeeds, so a
                // partial failure does not shift sequence numbers on
                // retry.
                *self.next_seq.lock().unwrap() = next;
                Ok(locations)
            }
            Err(error) => {
                // Explicit rollback: turso's Transaction drop defers the
                // ROLLBACK to the connection's next operation, which would
                // leave the write lock held across the error return.
                let _ = tx.rollback().await;
                Err(error)
            }
        }
    }

    /// Append new entries, discarding the located keys (plain-append call
    /// sites that do not issue receipts). See [`Self::append_located`].
    pub async fn append(&self, entries: &[SessionEntry]) -> Result<(), String> {
        self.append_located(entries).await.map(|_| ())
    }

    /// Insert one token-usage row into the `usage_entries` table. `kind`
    /// is one of "regular" | "compact" | "summarizer".
    ///
    /// TRUE relationship to `session_entries`: `seq` is the `session_entries.seq`
    /// of the just-committed assistant / compaction entry this usage belongs
    /// to (the runner threads it from the commit result), so
    /// `usage_entries.seq == session_entries.seq` is an exact equality join
    /// for "regular" and "compact" rows — NOT a best-effort heuristic. The
    /// row's `event_time_us` stays the strictly monotonic per-process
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
    ) -> Result<(), String> {
        let seq = seq.unwrap_or_else(next_event_time_us);
        let event_time_us = next_event_time_us();
        self.conn
            .lock()
            .await
            .execute(
                "INSERT INTO usage_entries \
                 (workspace_id, session_id, seq, event_time_us, model, kind, input_tokens, \
                  output_tokens, cache_hit_tokens, cache_miss_tokens, reasoning_tokens, \
                  finish_reason) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                (
                    workspace_id,
                    session_id,
                    seq,
                    event_time_us,
                    model,
                    kind,
                    usage.input_tokens as i64,
                    usage.output_tokens as i64,
                    usage.cache_hit_tokens.map(|v| v as i64),
                    usage.cache_miss_tokens.map(|v| v as i64),
                    usage.reasoning_tokens.map(|v| v as i64),
                    usage.finish_reason.as_deref(),
                ),
            )
            .await
            .map_err(|e| format!("cannot insert token usage: {e}"))?;
        Ok(())
    }

    /// List the most recent finished background tasks for the workspace,
    /// newest first, from `session_entries` rows of
    /// `entry_kind = 'background_completion'` (the authoritative record —
    /// no separate finished-task store). `finished_at` is the row's
    /// `event_time_us`; `limit` caps the result (e.g. 100). The payload
    /// JSON deserializes through the same serde shape as `load`, so legacy
    /// rows without the trace fields read back with them `None`.
    pub async fn finished_tasks(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<crate::session_store::FinishedTask>, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT session_id, seq, event_time_us, payload FROM session_entries \
                 WHERE workspace_id = ?1 AND entry_kind = 'background_completion' \
                 ORDER BY event_time_us DESC, seq DESC \
                 LIMIT ?2",
                (workspace_id, limit as i64),
            )
            .await
            .map_err(|e| format!("cannot query finished background tasks: {e}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot query finished background tasks: {e}"))?
        {
            let text_at = |index: usize, label: &str| {
                row.get_value(index)
                    .map_err(|e| format!("cannot query finished background tasks: {e}"))?
                    .as_text()
                    .cloned()
                    .ok_or_else(|| {
                        format!("cannot query finished background tasks: {label} is not text")
                    })
            };
            let payload = text_at(3, "payload")?;
            let entry: crate::agent::SessionEntry = serde_json::from_str(&payload)
                .map_err(|e| format!("cannot decode finished background task payload: {e}"))?;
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
                subagent_session_id,
                cancellation_source,
                ..
            } = entry
            else {
                continue;
            };
            let subagent_session_id = crate::session_store::finished_subagent_session_id(
                kind.as_deref(),
                subagent_session_id.as_deref(),
            );
            let int_at = |index: usize, label: &str| {
                row.get_value(index)
                    .map_err(|e| format!("cannot query finished background tasks: {e}"))?
                    .as_integer()
                    .copied()
                    .ok_or_else(|| {
                        format!("cannot query finished background tasks: {label} is not an integer")
                    })
            };
            out.push(crate::session_store::FinishedTask {
                session_id: text_at(0, "session_id")?,
                seq: int_at(1, "seq")?,
                finished_at_us: int_at(2, "event_time_us")?,
                id,
                output: crate::session_store::task_output_preview(&output),
                label,
                started_at_ms,
                duration_ms,
                exit_code,
                signal,
                status,
                kind,
                subagent_session_id,
                cancellation_source,
            });
        }
        Ok(out)
    }

    /// Aggregate token usage per (session_id, model, kind) for this
    /// workspace: totals plus the first/last event timestamps (µs since
    /// epoch) of each group, newest activity first.
    pub async fn usage_summary(&self) -> Result<Vec<UsageRow>, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT session_id, model, kind, \
                        SUM(input_tokens) AS input_tokens, SUM(output_tokens) AS output_tokens, \
                        MIN(event_time_us) AS first_ts, MAX(event_time_us) AS last_ts \
                 FROM usage_entries \
                 WHERE workspace_id = ?1 \
                 GROUP BY session_id, model, kind \
                 ORDER BY last_ts DESC",
                (self.workspace_id.as_str(),),
            )
            .await
            .map_err(|e| format!("cannot query token usage: {e}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot query token usage: {e}"))?
        {
            let text_at = |index: usize, label: &str| {
                row.get_value(index)
                    .map_err(|e| format!("cannot query token usage: {e}"))?
                    .as_text()
                    .cloned()
                    .ok_or_else(|| format!("cannot query token usage: {label} is not text"))
            };
            let int_at = |index: usize, label: &str| {
                row.get_value(index)
                    .map_err(|e| format!("cannot query token usage: {e}"))?
                    .as_integer()
                    .copied()
                    .ok_or_else(|| format!("cannot query token usage: {label} is not an integer"))
            };
            out.push(UsageRow {
                session_id: text_at(0, "session_id")?,
                model: text_at(1, "model")?,
                kind: text_at(2, "kind")?,
                input_tokens: u64::try_from(int_at(3, "input_tokens")?).map_err(|_| {
                    "cannot query token usage: input_tokens is negative".to_string()
                })?,
                output_tokens: u64::try_from(int_at(4, "output_tokens")?).map_err(|_| {
                    "cannot query token usage: output_tokens is negative".to_string()
                })?,
                first_ts: int_at(5, "first_ts")?,
                last_ts: int_at(6, "last_ts")?,
            });
        }
        Ok(out)
    }

    /// Aggregate token usage per (session_id, model, kind) restricted to
    /// the given session ids (the session itself plus its subagent
    /// children, for the web UI's persisted usage line). Same row shape as
    /// [`usage_summary`]; an empty `session_ids` slice short-circuits to
    /// an empty vector (no query).
    pub async fn usage_for_sessions(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<UsageRow>, String> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        // 占位符数量随会话数展开（绑定参数，无注入面）；同会话+子会话
        // 只有个位数 id，语句很短。
        let placeholders = vec!["?"; session_ids.len()].join(", ");
        let sql = format!(
            "SELECT session_id, model, kind, \
                    SUM(input_tokens) AS input_tokens, SUM(output_tokens) AS output_tokens, \
                    MIN(event_time_us) AS first_ts, MAX(event_time_us) AS last_ts \
             FROM usage_entries \
             WHERE workspace_id = ?1 AND session_id IN ({placeholders}) \
             GROUP BY session_id, model, kind \
             ORDER BY last_ts DESC"
        );
        let mut params: Vec<turso::Value> = vec![turso::Value::Text(self.workspace_id.clone())];
        for id in session_ids {
            params.push(turso::Value::Text(id.clone()));
        }
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(&sql, turso::params_from_iter(params))
            .await
            .map_err(|e| format!("cannot query token usage: {e}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot query token usage: {e}"))?
        {
            let text_at = |index: usize, label: &str| {
                row.get_value(index)
                    .map_err(|e| format!("cannot query token usage: {e}"))?
                    .as_text()
                    .cloned()
                    .ok_or_else(|| format!("cannot query token usage: {label} is not text"))
            };
            let int_at = |index: usize, label: &str| {
                row.get_value(index)
                    .map_err(|e| format!("cannot query token usage: {e}"))?
                    .as_integer()
                    .copied()
                    .ok_or_else(|| format!("cannot query token usage: {label} is not an integer"))
            };
            out.push(UsageRow {
                session_id: text_at(0, "session_id")?,
                model: text_at(1, "model")?,
                kind: text_at(2, "kind")?,
                input_tokens: u64::try_from(int_at(3, "input_tokens")?).map_err(|_| {
                    "cannot query token usage: input_tokens is negative".to_string()
                })?,
                output_tokens: u64::try_from(int_at(4, "output_tokens")?).map_err(|_| {
                    "cannot query token usage: output_tokens is negative".to_string()
                })?,
                first_ts: int_at(5, "first_ts")?,
                last_ts: int_at(6, "last_ts")?,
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
    ) -> Result<Vec<crate::session_store::UsageDashboardRow>, String> {
        let mut params: Vec<turso::Value> = vec![
            turso::Value::Integer(bucket_us),
            turso::Value::Text(self.workspace_id.clone()),
            turso::Value::Integer(from_us),
            turso::Value::Integer(to_us),
        ];
        let scope = if session_ids.is_empty() {
            String::new()
        } else {
            let placeholders = vec!["?"; session_ids.len()].join(", ");
            params.extend(session_ids.iter().cloned().map(turso::Value::Text));
            format!(" AND session_id IN ({placeholders})")
        };
        let sql = format!(
            "SELECT session_id, model, kind, ((event_time_us / ?1) - CASE WHEN event_time_us < 0 AND (event_time_us / ?1) * ?1 != event_time_us THEN 1 ELSE 0 END) * ?1 AS bucket_start, \
                    COUNT(*) AS call_count, SUM(input_tokens) AS input_tokens, SUM(output_tokens) AS output_tokens, \
                    SUM(cache_hit_tokens) AS cache_hit_tokens, SUM(cache_miss_tokens) AS cache_miss_tokens, SUM(reasoning_tokens) AS reasoning_tokens, \
                    COUNT(cache_hit_tokens) AS cache_hit_reported_calls, COUNT(cache_miss_tokens) AS cache_miss_reported_calls, COUNT(reasoning_tokens) AS reasoning_reported_calls \
             FROM usage_entries WHERE workspace_id = ?2 AND event_time_us >= ?3 \
                    AND event_time_us < ?4{scope} \
             GROUP BY session_id, model, kind, bucket_start"
        );
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(&sql, turso::params_from_iter(params))
            .await
            .map_err(|e| format!("cannot query usage dashboard: {e}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot query usage dashboard: {e}"))?
        {
            let int = |i: usize| {
                row.get_value(i)
                    .map_err(|e| format!("cannot query usage dashboard: {e}"))?
                    .as_integer()
                    .copied()
                    .ok_or_else(|| "cannot query usage dashboard: non-integer".to_string())
            };
            let text = |i: usize| {
                row.get_value(i)
                    .map_err(|e| format!("cannot query usage dashboard: {e}"))?
                    .as_text()
                    .cloned()
                    .ok_or_else(|| "cannot query usage dashboard: non-text".to_string())
            };
            let optional = |i: usize| {
                row.get_value(i)
                    .map_err(|e| format!("cannot query usage dashboard: {e}"))?
                    .as_integer()
                    .copied()
                    .map(|v| {
                        u64::try_from(v).map_err(|_| {
                            "cannot query usage dashboard: negative metric".to_string()
                        })
                    })
                    .transpose()
            };
            let nonnegative = |i: usize| {
                u64::try_from(int(i)?)
                    .map_err(|_| "cannot query usage dashboard: negative metric".to_string())
            };
            out.push(crate::session_store::UsageDashboardRow {
                session_id: text(0)?,
                model: text(1)?,
                kind: text(2)?,
                bucket_start: int(3)?,
                call_count: nonnegative(4)?,
                input_tokens: nonnegative(5)?,
                output_tokens: nonnegative(6)?,
                cache_hit_tokens: optional(7)?,
                cache_miss_tokens: optional(8)?,
                reasoning_tokens: optional(9)?,
                cache_hit_reported_calls: nonnegative(10)?,
                cache_miss_reported_calls: nonnegative(11)?,
                reasoning_reported_calls: nonnegative(12)?,
            });
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // sessions — metadata audit table
    // ------------------------------------------------------------------
    //
    // SQLite supports UPDATE, but the sessions table deliberately mirrors
    // Greptime's append-only lifecycle audit log: every create/touch
    // appends a COMPLETE snapshot row (created_at/model/role/parent/
    // entry_count/title/pinned/archived/writer all carried on every row),
    // and the list view deduplicates per session taking the latest
    // last_active_at. There is no partial-row rewrite, so a touch can
    // never wipe immutable columns.

    /// Return direct children using one targeted metadata query.
    pub async fn child_session_ids(&self, parent_session_id: &str) -> Result<Vec<String>, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn.query(
            "SELECT s.session_id FROM sessions s INNER JOIN (SELECT session_id, MAX(last_active_at) AS max_ts FROM sessions WHERE workspace_id = ?1 GROUP BY session_id) latest ON latest.session_id = s.session_id AND latest.max_ts = s.last_active_at WHERE s.workspace_id = ?1 AND s.parent_session_id = ?2",
            (self.workspace_id.as_str(), parent_session_id),
        ).await.map_err(|e| format!("cannot query child session metadata: {e}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot query child session metadata: {e}"))?
        {
            out.push(
                row.get_value(0)
                    .map_err(|e| format!("cannot query child session metadata: {e}"))?
                    .as_text()
                    .cloned()
                    .ok_or_else(|| {
                        "cannot query child session metadata: session_id is not text".to_string()
                    })?,
            );
        }
        Ok(out)
    }

    /// Fetch the dashboard's narrow metadata projection for selected sessions.
    pub async fn usage_dashboard_metadata(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<crate::session_store::UsageDashboardMetadata>, String> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; session_ids.len()].join(", ");
        let mut params = vec![turso::Value::Text(self.workspace_id.clone())];
        params.extend(session_ids.iter().cloned().map(turso::Value::Text));
        let mut rows = self.conn.lock().await.query(&format!("SELECT session_id, \"role\", title FROM (SELECT session_id, \"role\", title, ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY last_active_at DESC) AS rn FROM sessions WHERE workspace_id = ? AND session_id IN ({placeholders})) WHERE rn = 1",), turso::params_from_iter(params)).await.map_err(|e| format!("cannot query usage dashboard metadata: {e}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot query usage dashboard metadata: {e}"))?
        {
            let text = |i| row.get_value(i).ok().and_then(|v| v.as_text().cloned());
            out.push(crate::session_store::UsageDashboardMetadata {
                session_id: text(0).ok_or_else(|| {
                    "cannot query usage dashboard metadata: session_id is not text".to_string()
                })?,
                role: text(1),
                title: text(2),
            });
        }
        Ok(out)
    }

    /// Latest metadata snapshot for one session, or `None` when the
    /// session has no row yet (brand-new session, or a subagent whose
    /// parent has not written its row yet). Also the existence check the
    /// session-link write path uses.
    pub(crate) async fn load_meta_row(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionMeta>, String> {
        let columns = if self.acp_available {
            META_COLUMNS
        } else {
            META_COLUMNS_WITHOUT_ACP
        };
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                &format!(
                    "SELECT {columns} \
                     FROM sessions \
                     WHERE workspace_id = ?1 AND session_id = ?2 \
                     ORDER BY last_active_at DESC LIMIT 1"
                ),
                (self.workspace_id.as_str(), session_id),
            )
            .await
            .map_err(|e| format!("cannot query session metadata: {e}"))?;
        match rows
            .next()
            .await
            .map_err(|e| format!("cannot query session metadata: {e}"))?
        {
            Some(row) => Ok(Some(row_to_meta(&row, session_id)?)),
            None => Ok(None),
        }
    }

    async fn insert_meta(&self, meta: &mut SessionMeta) -> Result<(), String> {
        // Stamp the writer identity at insert time, not at construction
        // (P3): every snapshot row records the process that actually wrote
        // it, and a cross-process resume never replays a stale identity
        // from a row cached by another process. Callers construct with
        // `writer: None`; the stamped value is what lands in the column.
        meta.writer = Some(process_identity().to_owned());
        let conn = self.conn.lock().await;
        // The ACP id column is only named when its migration succeeded: on a
        // database without it the row is written without that column, so a
        // failed `sessions.acp_session_id` migration costs the ACP reuse
        // feature and nothing else (session creation keeps working).
        let written = if self.acp_available {
            conn.execute(
                "INSERT INTO sessions \
                 (workspace_id, session_id, created_at, last_active_at, model, \"role\", \
                  entry_count, parent_session_id, parent_task_id, title, pinned, archived, writer, \
                  acp_session_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                (
                    self.workspace_id.as_str(),
                    meta.session_id.as_str(),
                    datetime_to_us(meta.created_at),
                    datetime_to_us(meta.last_active_at),
                    meta.model.as_deref(),
                    meta.role.as_deref(),
                    meta.entry_count,
                    meta.parent_session_id.as_deref(),
                    meta.parent_task_id,
                    meta.title.as_deref(),
                    meta.pinned.map(|p| if p { 1 } else { 0 }),
                    meta.archived.map(|a| if a { 1 } else { 0 }),
                    meta.writer.as_deref(),
                    meta.acp_session_id.as_deref(),
                ),
            )
            .await
        } else {
            conn.execute(
                "INSERT INTO sessions \
                 (workspace_id, session_id, created_at, last_active_at, model, \"role\", \
                  entry_count, parent_session_id, parent_task_id, title, pinned, archived, writer) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                (
                    self.workspace_id.as_str(),
                    meta.session_id.as_str(),
                    datetime_to_us(meta.created_at),
                    datetime_to_us(meta.last_active_at),
                    meta.model.as_deref(),
                    meta.role.as_deref(),
                    meta.entry_count,
                    meta.parent_session_id.as_deref(),
                    meta.parent_task_id,
                    meta.title.as_deref(),
                    meta.pinned.map(|p| if p { 1 } else { 0 }),
                    meta.archived.map(|a| if a { 1 } else { 0 }),
                    meta.writer.as_deref(),
                ),
            )
            .await
        };
        written.map_err(|e| format!("cannot insert session metadata: {e}"))?;
        Ok(())
    }

    /// The full snapshot the next touch must carry: the cached row when
    /// present, otherwise a read-on-miss of the table (a subagent's first
    /// touch reads back the row its parent wrote at spawn time — R3).
    /// Absence is never cached: a parent may create the row between
    /// touches, and the next touch must see it.
    async fn effective_meta(&self) -> Result<Option<SessionMeta>, String> {
        if let Some(cached) = self.cached_meta.lock().unwrap().clone() {
            return Ok(Some(cached));
        }
        match self.load_meta_row(&self.session_id).await? {
            Some(meta) => {
                *self.cached_meta.lock().unwrap() = Some(meta.clone());
                Ok(Some(meta))
            }
            None => Ok(None),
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
            pinned: existing.pinned,
            archived: existing.archived,
            acp_session_id: existing.acp_session_id.clone(),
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
    ) -> Result<(), String> {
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
            entry_count: *self.next_seq.lock().unwrap(),
            parent_session_id: parent_session_id.map(str::to_owned),
            parent_task_id,
            title: title.map(str::to_owned), // a fresh session may be named at creation (subagent label)
            pinned: None,                    // a fresh session is unpinned until the user pins it
            archived: None, // a fresh session is unarchived until the user archives it
            acp_session_id: None, // no ACP conversation until `acp_prompt` runs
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
    pub async fn touch_meta(&self) -> Result<(), String> {
        let Some(meta) = self.effective_meta().await? else {
            return Ok(());
        };
        let mut meta = meta;
        meta.last_active_at = us_to_datetime(next_event_time_us());
        meta.entry_count = *self.next_seq.lock().unwrap();
        self.insert_meta(&mut meta).await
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
    pub async fn set_title(&self, session_id: &str, title: Option<&str>) -> Result<(), String> {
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
    pub async fn set_pinned(&self, session_id: &str, pinned: bool) -> Result<(), String> {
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
    pub async fn set_archived(&self, session_id: &str, archived: bool) -> Result<(), String> {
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

    /// Latest metadata snapshot per session, newest activity first.
    ///
    /// The table is append-only, so one session has many rows; the list
    /// keeps the row with the maximum `last_active_at` per session via an
    /// indexed correlated `MAX` (the primary key prefixes workspace and
    /// session, so each probe is an index lookup).
    pub async fn list_meta(&self) -> Result<Vec<SessionMeta>, String> {
        Ok(self.list_meta_diagnostic(None).await?.0)
    }

    /// Latest metadata snapshot per session, newest activity first, with the
    /// optional sidebar filter (`?exclude=archived_children`).
    ///
    /// `sidebar_filter` is the server's live-session id set: `Some` keeps
    /// only the sidebar's default set — pinned sessions, unarchived roots,
    /// and live sessions (main or child) — so the database returns only the
    /// rows the sidebar needs. The predicate is applied to the CURRENT
    /// latest snapshot row, never to raw audit rows: the table is an
    /// append-only log, so filtering before dedup would resurrect the
    /// older unarchived/parent state of a session archived or adopted
    /// after it was first written.
    pub async fn list_meta_diagnostic(
        &self,
        sidebar_filter: Option<&HashSet<String>>,
    ) -> Result<(Vec<SessionMeta>, crate::session_store::ListMetaDiagnostics), String> {
        let lock_started = std::time::Instant::now();
        let conn = self.conn.lock().await;
        let connection_lock_wait_ms = lock_started.elapsed().as_millis();
        let query_started = std::time::Instant::now();
        let (filter_clause, live_ids) = sqlite_sidebar_filter_clause(sidebar_filter);
        let sql = format!(
            "SELECT s.session_id, s.created_at, s.last_active_at, s.model, s.\"role\", \
                    s.entry_count, s.parent_session_id, s.parent_task_id, s.title, s.pinned, \
                    s.archived, s.writer \
             FROM sessions s \
             WHERE s.workspace_id = ?1 \
               AND s.last_active_at = ( \
                   SELECT MAX(m.last_active_at) FROM sessions m \
                   WHERE m.workspace_id = s.workspace_id \
                     AND m.session_id = s.session_id \
               ){filter_clause} \
             ORDER BY s.last_active_at DESC"
        );
        let mut params: Vec<turso::Value> = vec![turso::Value::Text(self.workspace_id.clone())];
        for id in &live_ids {
            params.push(turso::Value::Text(id.clone()));
        }
        let mut rows = conn
            .query(&sql, turso::params_from_iter(params))
            .await
            .map_err(|e| format!("cannot list session metadata: {e}"))?;
        let query_ms = query_started.elapsed().as_millis();
        let iteration_started = std::time::Instant::now();
        let mut decode_ms = 0;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot list session metadata: {e}"))?
        {
            let decode_started = std::time::Instant::now();
            let session_id = row
                .get_value(0)
                .map_err(|e| format!("cannot list session metadata: {e}"))?
                .as_text()
                .cloned()
                .ok_or_else(|| {
                    "cannot list session metadata: session_id is not text".to_string()
                })?;
            out.push(meta_from_row_values(&row, &session_id)?);
            decode_ms += decode_started.elapsed().as_millis();
        }
        let query_iteration_ms = iteration_started.elapsed().as_millis();
        let diagnostic = crate::session_store::ListMetaDiagnostics {
            backend: "sqlite",
            connection_lock_wait_ms,
            query_ms,
            query_iteration_ms,
            row_decode_ms: decode_ms,
            logical_rows: out.len(),
            ..Default::default()
        };
        Ok((out, diagnostic))
    }

    /// The full lifecycle trace of one session: every snapshot row, oldest
    /// activity first. This is the audit view — [`Self::list_meta`] shows
    /// only the latest snapshot per session.
    pub async fn audit_meta(&self, session_id: &str) -> Result<Vec<SessionMeta>, String> {
        let columns = if self.acp_available {
            META_COLUMNS
        } else {
            META_COLUMNS_WITHOUT_ACP
        };
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                &format!(
                    "SELECT {columns} \
                     FROM sessions \
                     WHERE workspace_id = ?1 AND session_id = ?2 \
                     ORDER BY last_active_at ASC"
                ),
                (self.workspace_id.as_str(), session_id),
            )
            .await
            .map_err(|e| format!("cannot load session metadata audit trail: {e}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot load session metadata audit trail: {e}"))?
        {
            out.push(row_to_meta(&row, session_id)?);
        }
        Ok(out)
    }

    /// The ACP session id this session last used, or `None` when it never
    /// ran `acp_prompt` (also `None` for a session with no metadata row).
    /// Reads the newest snapshot row, so a value written by another process
    /// on the same database file is visible.
    pub async fn acp_session_id(&self, session_id: &str) -> Result<Option<String>, String> {
        Ok(self
            .load_meta_row(session_id)
            .await?
            .and_then(|meta| meta.acp_session_id))
    }

    /// Record (or clear) the ACP session id: appends one full snapshot row
    /// with the new value and a fresh `last_active_at`, exactly like
    /// [`Self::set_title`]. Never self-creates (R3): a session with no
    /// metadata row is a no-op `Ok`.
    ///
    /// A database whose `sessions.acp_session_id` migration failed has no
    /// column to write. The ordinary metadata writes keep working in that
    /// state (they simply omit the column), but THIS write must not report a
    /// success it cannot deliver: the ACP layer treats `Ok` as "the id is
    /// durable" and would resume a conversation that was never recorded, so it
    /// fails loudly instead.
    pub async fn set_acp_session_id(
        &self,
        session_id: &str,
        acp_session_id: Option<&str>,
    ) -> Result<(), String> {
        if !self.acp_available {
            return Err(format!(
                "cannot persist the ACP session id: this database has no `sessions.acp_session_id` \
                 column (its migration failed), so the id for `{session_id}` was NOT written"
            ));
        }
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

    /// One-time bootstrap migration: aggregate `session_entries` per
    /// session — `MAX(seq)+1` as entry_count (never COUNT, same-seq
    /// retries would overcount) and MIN/MAX(event_time) as the lifecycle
    /// bounds — and insert a snapshot row only for sessions that have NO
    /// metadata row yet. Idempotent: a second run finds every session
    /// already has a row and inserts nothing, so results are identical.
    /// Called once by the server bootstrap; never from `connect` (L3) and
    /// never gated on table emptiness (M1).
    pub async fn backfill_sessions(&self) -> Result<(), String> {
        let (existing, aggregates): (Vec<String>, Vec<BackfillRow>) = {
            let conn = self.conn.lock().await;
            let mut existing_rows = conn
                .query(
                    "SELECT DISTINCT session_id FROM sessions WHERE workspace_id = ?1",
                    (self.workspace_id.as_str(),),
                )
                .await
                .map_err(|e| format!("cannot query existing session metadata: {e}"))?;
            let mut existing: Vec<String> = Vec::new();
            while let Some(row) = existing_rows
                .next()
                .await
                .map_err(|e| format!("cannot query existing session metadata: {e}"))?
            {
                existing.push(
                    row.get_value(0)
                        .map_err(|e| format!("cannot query existing session metadata: {e}"))?
                        .as_text()
                        .cloned()
                        .ok_or_else(|| {
                            "cannot query existing session metadata: session_id is not text"
                                .to_string()
                        })?,
                );
            }
            drop(existing_rows);

            let mut agg_rows = conn
                .query(
                    "SELECT session_id, MAX(seq) + 1 AS entry_count, \
                            MIN(event_time_us) AS created_at, MAX(event_time_us) AS last_active_at \
                     FROM session_entries \
                     WHERE workspace_id = ?1 \
                     GROUP BY session_id",
                    (self.workspace_id.as_str(),),
                )
                .await
                .map_err(|e| {
                    format!("cannot aggregate session_entries for metadata backfill: {e}")
                })?;
            let mut aggregates: Vec<BackfillRow> = Vec::new();
            while let Some(row) = agg_rows.next().await.map_err(|e| {
                format!("cannot aggregate session_entries for metadata backfill: {e}")
            })? {
                let session_id = row
                    .get_value(0)
                    .map_err(|e| {
                        format!("cannot aggregate session_entries for metadata backfill: {e}")
                    })?
                    .as_text()
                    .cloned()
                    .ok_or_else(|| {
                        "cannot aggregate session_entries: session_id is not text".to_string()
                    })?;
                let entry_count = row
                    .get_value(1)
                    .map_err(|e| {
                        format!("cannot aggregate session_entries for metadata backfill: {e}")
                    })?
                    .as_integer()
                    .copied()
                    .ok_or_else(|| {
                        "cannot aggregate session_entries: entry_count is not an integer"
                            .to_string()
                    })?;
                let created_us = row
                    .get_value(2)
                    .map_err(|e| {
                        format!("cannot aggregate session_entries for metadata backfill: {e}")
                    })?
                    .as_integer()
                    .copied()
                    .ok_or_else(|| {
                        "cannot aggregate session_entries: created_at is not an integer".to_string()
                    })?;
                let last_us = row
                    .get_value(3)
                    .map_err(|e| {
                        format!("cannot aggregate session_entries for metadata backfill: {e}")
                    })?
                    .as_integer()
                    .copied()
                    .ok_or_else(|| {
                        "cannot aggregate session_entries: last_active_at is not an integer"
                            .to_string()
                    })?;
                aggregates.push((session_id, entry_count, created_us, last_us));
            }
            (existing, aggregates)
        };

        for (session_id, entry_count, created_us, last_us) in aggregates {
            if existing.iter().any(|id| id == &session_id) {
                continue;
            }
            self.insert_meta(&mut SessionMeta {
                session_id,
                created_at: us_to_datetime(created_us),
                last_active_at: us_to_datetime(last_us),
                model: None,
                role: None,
                entry_count,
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
    // These are the SQLite counterpart of the JSONL
    // `*.background.jsonl` record files (`session::Session`). Unlike the
    // transcript, they are keyed by the *recording* session (the one whose
    // task list owns the row) and may be written by a store bound to a
    // different transcript session (a delegate row lives under the parent
    // session, with the subagent session id in `subagent_session_id`).
    // That is why every method takes the session id explicitly instead of
    // reusing the bound `self.session_id`.

    /// Record a freshly started background task for later unfinished-task
    /// recovery;  Last-write-wins per
    /// (workspace, session, task_id): re-recording an existing key (the
    /// per-process task counter restarts across processes) overwrites the
    /// row instead of erroring on the primary-key conflict, matching
    /// Greptime's restart-time semantics.
    pub async fn record_task_start(
        &self,
        session_id: &str,
        task_id: u64,
        label: &str,
        full_command: Option<&str>,
        subagent_session_id: Option<&str>,
    ) -> Result<(), String> {
        let started_at = next_event_time_us();
        let task_id =
            i64::try_from(task_id).map_err(|_| "background task id does not fit in BIGINT")?;
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO running_tasks \
             (workspace_id, session_id, task_id, label, full_command, subagent_session_id, started_at_us) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT (workspace_id, session_id, task_id) DO UPDATE SET \
                 label = excluded.label, \
                 full_command = excluded.full_command, \
                 subagent_session_id = excluded.subagent_session_id, \
                 started_at_us = excluded.started_at_us",
            (
                self.workspace_id.as_str(),
                session_id,
                task_id,
                label,
                full_command,
                subagent_session_id,
                started_at,
            ),
        )
        .await
        .map_err(|e| format!("cannot record background task start: {e}"))?;
        Ok(())
    }

    /// Forget one task: its completion arrived while the process was alive.
    pub async fn clear_task(&self, session_id: &str, task_id: u64) -> Result<(), String> {
        let task_id =
            i64::try_from(task_id).map_err(|_| "background task id does not fit in BIGINT")?;
        let conn = self.conn.lock().await;
        conn.execute(
            "DELETE FROM running_tasks \
             WHERE workspace_id = ?1 AND session_id = ?2 AND task_id = ?3",
            (self.workspace_id.as_str(), session_id, task_id),
        )
        .await
        .map_err(|e| format!("cannot clear background task: {e}"))?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Session links (`session_refs` row table)
    // ------------------------------------------------------------------
    //
    // Links are keyed by the session id passed explicitly (a workspace-
    // scoped `meta_store` can serve historical sessions the same way).

    /// Every (kind, url) link for one session, oldest first.
    pub async fn session_refs(&self, session_id: &str) -> Result<Vec<(String, String)>, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT kind, url FROM session_refs \
                 WHERE workspace_id = ?1 AND session_id = ?2 \
                 ORDER BY created_at_us, url",
                (self.workspace_id.as_str(), session_id),
            )
            .await
            .map_err(|e| format!("cannot load session links: {e}"))?;
        let mut links = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot load session links: {e}"))?
        {
            let kind = row
                .get_value(0)
                .map_err(|e| format!("cannot load session links: {e}"))?
                .as_text()
                .cloned()
                .unwrap_or_default();
            let url = row
                .get_value(1)
                .map_err(|e| format!("cannot load session links: {e}"))?
                .as_text()
                .cloned()
                .unwrap_or_default();
            links.push((kind, url));
        }
        Ok(links)
    }

    /// Candidate `(session, url)` links for one GitHub object number: the cheap
    /// `LIKE` half of the search only
    /// ([`crate::session_store::ref_url_number_suffix`]). It never decides —
    /// [`crate::session_store::ref_url_matches_number`] does, for both backends.
    pub async fn session_ref_candidates(
        &self,
        number: u64,
    ) -> Result<Vec<(String, String)>, String> {
        let suffix = crate::session_store::ref_url_number_suffix(number);
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT session_id, url FROM session_refs \
                 WHERE workspace_id = ?1 AND url LIKE ?2",
                (self.workspace_id.as_str(), suffix.as_str()),
            )
            .await
            .map_err(|e| format!("cannot search session links: {e}"))?;
        let mut candidates = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot search session links: {e}"))?
        {
            let session = row
                .get_value(0)
                .map_err(|e| format!("cannot search session links: {e}"))?
                .as_text()
                .cloned()
                .unwrap_or_default();
            let url = row
                .get_value(1)
                .map_err(|e| format!("cannot search session links: {e}"))?
                .as_text()
                .cloned()
                .unwrap_or_default();
            candidates.push((session, url));
        }
        Ok(candidates)
    }

    /// Every link of the WORKSPACE as `(session_id, url, kind)`, each
    /// session's links in their stable stored order — ONE statement for the
    /// whole session list ([`crate::session_store::SessionStore::all_refs`]),
    /// never one query per session.
    pub async fn all_session_refs(&self) -> Result<Vec<(String, String, String)>, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT session_id, url, kind FROM session_refs \
                 WHERE workspace_id = ?1 \
                 ORDER BY session_id, created_at_us, url",
                (self.workspace_id.as_str(),),
            )
            .await
            .map_err(|e| format!("cannot load session links: {e}"))?;
        let mut links = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot load session links: {e}"))?
        {
            let text = |index: usize| -> Result<String, String> {
                row.get_value(index)
                    .map_err(|e| format!("cannot load session links: {e}"))
                    .map(|value| value.as_text().cloned().unwrap_or_default())
            };
            links.push((text(0)?, text(1)?, text(2)?));
        }
        Ok(links)
    }

    /// Insert one link. The URL is the identity: re-adding it keeps the same
    /// row and its original `created_at_us` (hence its position) and only
    /// re-states its `kind` attribute.
    pub async fn add_session_ref(
        &self,
        session_id: &str,
        kind: &str,
        url: &str,
    ) -> Result<(), String> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO session_refs \
             (workspace_id, session_id, url, kind, created_at_us) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (workspace_id, session_id, url) DO UPDATE SET kind = excluded.kind",
            (
                self.workspace_id.as_str(),
                session_id,
                url,
                kind,
                next_event_time_us(),
            ),
        )
        .await
        .map_err(|e| format!("cannot record session link: {e}"))?;
        Ok(())
    }

    /// Delete one link by URL. `kind` is an attribute, so it is not part of
    /// the identity an unlink has to know. Absent rows are a no-op.
    pub async fn remove_session_ref(&self, session_id: &str, url: &str) -> Result<(), String> {
        let conn = self.conn.lock().await;
        conn.execute(
            "DELETE FROM session_refs \
             WHERE workspace_id = ?1 AND session_id = ?2 AND url = ?3",
            (self.workspace_id.as_str(), session_id, url),
        )
        .await
        .map_err(|e| format!("cannot remove session link: {e}"))?;
        Ok(())
    }

    /// Look up one surviving row's full command by task id (the `/api/tasks`
    /// fallback when the live registry lacks it). `None` when the row is
    /// gone (consumed/completed) or its `full_command` is NULL (delegate
    /// rows, pre-migration rows — "缺失 → None" 兼容旧数据).
    pub async fn task_full_command(
        &self,
        session_id: &str,
        task_id: u64,
    ) -> Result<Option<String>, String> {
        let task_id =
            i64::try_from(task_id).map_err(|_| "background task id does not fit in BIGINT")?;
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT full_command FROM running_tasks \
                 WHERE workspace_id = ?1 AND session_id = ?2 AND task_id = ?3",
                (self.workspace_id.as_str(), session_id, task_id),
            )
            .await
            .map_err(|e| format!("cannot load background task full command: {e}"))?;
        let mut command = None;
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot load background task full command: {e}"))?
        {
            command = row
                .get_value(0)
                .map_err(|e| format!("cannot load background task full command: {e}"))?
                .as_text()
                .cloned();
        }
        Ok(command)
    }

    /// Surviving unfinished/stale task candidates. Consumes (deletes) all
    /// rows for the session and returns labels for the recovery notice.
    /// notice. Rows scoped to another session are untouched.
    pub(crate) async fn peek_unfinished_tasks(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::session::UnfinishedTask>, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn.query("SELECT task_id, label, subagent_session_id, started_at_us FROM running_tasks WHERE workspace_id = ?1 AND session_id = ?2", (self.workspace_id.as_str(), session_id)).await.map_err(|e| format!("cannot load unfinished background tasks: {e}"))?;
        let mut tasks = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot load unfinished background tasks: {e}"))?
        {
            let task_id = row
                .get_value(0)
                .map_err(|e| e.to_string())?
                .as_integer()
                .copied()
                .unwrap_or_default();
            let label = row
                .get_value(1)
                .map_err(|e| e.to_string())?
                .as_text()
                .cloned()
                .unwrap_or_default();
            let sub = row
                .get_value(2)
                .map_err(|e| e.to_string())?
                .as_text()
                .cloned();
            let started = row
                .get_value(3)
                .map_err(|e| e.to_string())?
                .as_integer()
                .copied()
                .unwrap_or_default();
            tasks.push(crate::session::UnfinishedTask {
                task_id: task_id.max(0) as u64,
                label,
                subagent_session_id: sub,
                started_at: Some(started),
                raw: None,
            });
        }
        Ok(tasks)
    }

    pub(crate) async fn consume_unfinished_tasks(
        &self,
        session_id: &str,
        tasks: &[crate::session::UnfinishedTask],
    ) -> Result<(), String> {
        let conn = self.conn.lock().await;
        for task in tasks {
            let changed = conn.execute(
                "DELETE FROM running_tasks WHERE workspace_id = ?1 AND session_id = ?2 AND task_id = ?3 \
                 AND label = ?4 \
                 AND ((subagent_session_id = ?5) OR (subagent_session_id IS NULL AND ?5 IS NULL)) \
                 AND started_at_us = ?6",
                (
                    self.workspace_id.as_str(), session_id, task.task_id as i64,
                    task.label.as_str(), task.subagent_session_id.as_deref(),
                    task.started_at.ok_or("unfinished task missing started_at")?,
                ),
            ).await.map_err(|e| format!("cannot clear unfinished background tasks: {e}"))?;
            if changed == 0 {
                return Err("unfinished background task consume matched no row".into());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub async fn take_unfinished_tasks(&self, id: &str) -> Result<Vec<String>, String> {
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
                .map_err(|e| e.to_string())?;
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
    pub async fn label_for_subagent(
        &self,
        subagent_session_id: &str,
    ) -> Result<Option<String>, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT label FROM running_tasks \
                 WHERE workspace_id = ?1 AND subagent_session_id = ?2 \
                 ORDER BY started_at_us DESC LIMIT 1",
                (self.workspace_id.as_str(), subagent_session_id),
            )
            .await
            .map_err(|e| format!("cannot look up subagent task label: {e}"))?;
        match rows
            .next()
            .await
            .map_err(|e| format!("cannot look up subagent task label: {e}"))?
        {
            Some(row) => row
                .get_value(0)
                .map_err(|e| format!("cannot look up subagent task label: {e}"))?
                .as_text()
                .cloned()
                .map(Some)
                .ok_or_else(|| "cannot look up subagent task label: not text".to_string()),
            None => Ok(None),
        }
    }

    /// The batched form of [`Self::label_for_subagent`], used by the
    /// sessions list to resolve every subagent label in ONE query instead
    /// of a per-subagent N+1. Returns the full
    /// `subagent_session_id → label` map in a single scan. A subagent can
    /// have several rows (one per delegate task, possibly from different
    /// parents); rows are inserted oldest→newest so each later insert
    /// overwrites the previous one and `ORDER BY started_at_us ASC` makes
    /// the newest label the final (winning) value — the same "newest
    /// wins" rule as the per-session lookup. Non-destructive (unlike the
    /// `take_unfinished_*` lookups) — called from `/api/sessions`
    /// listing. A subagent with no live delegate task is simply absent
    /// from the map (the caller reads it as `None`).
    pub async fn all_subagent_labels(&self) -> Result<HashMap<String, Option<String>>, String> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT subagent_session_id, label FROM running_tasks \
                 WHERE workspace_id = ?1 AND subagent_session_id IS NOT NULL \
                 ORDER BY started_at_us ASC",
                (self.workspace_id.as_str(),),
            )
            .await
            .map_err(|e| format!("cannot load all subagent task labels: {e}"))?;
        let mut labels = HashMap::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| format!("cannot load all subagent task labels: {e}"))?
        {
            let Some(subagent_session_id) = row
                .get_value(0)
                .map_err(|e| format!("cannot load all subagent task labels: {e}"))?
                .as_text()
                .cloned()
            else {
                // NULL subagent_session_id is excluded by the WHERE clause;
                // skip defensively instead of failing the whole batch.
                continue;
            };
            let label = row
                .get_value(1)
                .map_err(|e| format!("cannot load all subagent task labels: {e}"))?
                .as_text()
                .cloned();
            labels.insert(subagent_session_id, label);
        }
        Ok(labels)
    }

    /// Rewrite the entire session log (used for legacy migration). A no-op
    /// for this backend, exactly like Greptime: the session log is
    /// append-only (the enum arm decides append-vs-rewrite; SQLite uses
    /// append).
    pub async fn rewrite(&self, _entries: &[SessionEntry]) -> Result<(), String> {
        Ok(())
    }
}

/// The sidebar-filter `AND (...)` fragment for
/// [`SqliteSession::list_meta_diagnostic`], appended after
/// `WHERE s.workspace_id = ?1`. `Some` keeps pinned sessions, unarchived
/// roots, and live sessions (main or child) — evaluated on the CURRENT
/// latest snapshot row, because the table is an append-only audit log and
/// a raw-row filter would resurrect older archived/parent state.
/// Returns the fragment plus the ids to bind in placeholder order (empty
/// when the filter is off); an empty live set emits the non-live disjuncts
/// only. `pinned`/`archived` are 0/1 INTEGERs and may be NULL (`= 1` and
/// `IS NOT 1` both treat NULL as "not set").
fn sqlite_sidebar_filter_clause(sidebar_filter: Option<&HashSet<String>>) -> (String, Vec<String>) {
    let Some(ids) = sidebar_filter else {
        return (String::new(), Vec::new());
    };
    let mut clause =
        " AND (s.pinned = 1 OR (s.archived IS NOT 1 AND s.parent_session_id IS NULL)".to_owned();
    let live_ids: Vec<String> = ids.iter().cloned().collect();
    if !live_ids.is_empty() {
        let placeholders = vec!["?"; live_ids.len()].join(", ");
        clause.push_str(&format!(" OR s.session_id IN ({placeholders})"));
    }
    clause.push(')');
    (clause, live_ids)
}

// ----------------------------------------------------------------------
// Transaction-scoped append helpers
// ----------------------------------------------------------------------
//
// Every helper below runs against a caller-provided connection (normally
// a live `turso::Transaction` — `Transaction` derefs to `Connection`, so
// `&tx` coerces), so `append_located` can hold max-seq validation, overlap
// validation, insertion, and the physical-row re-reads inside ONE
// `BEGIN IMMEDIATE` window. Nothing here takes `&self`.

/// `COALESCE(MAX(seq), -1)` inside the caller's transaction/connection.
async fn db_max_seq_in(
    conn: &turso::Connection,
    workspace_id: &str,
    session_id: &str,
) -> Result<i64, String> {
    let mut rows = conn
        .query(
            "SELECT COALESCE(MAX(seq), -1) AS max_seq \
             FROM session_entries \
             WHERE workspace_id = ?1 AND session_id = ?2",
            (workspace_id, session_id),
        )
        .await
        .map_err(|e| format!("cannot query max seq: {e}"))?;
    let row = rows
        .next()
        .await
        .map_err(|e| format!("cannot query max seq: {e}"))?
        .ok_or_else(|| "cannot query max seq: no row".to_string())?;
    row.get_value(0)
        .map_err(|e| format!("cannot query max seq: {e}"))?
        .as_integer()
        .copied()
        .ok_or_else(|| "cannot query max seq: not an integer".to_string())
}

/// Insert prepped rows in one multi-row INSERT inside the caller's
/// transaction. SQLite has no 65535-bound-parameter limit (and real turns
/// are far below any variable-count limit), so — unlike the Greptime
/// backend — a single statement covers the whole batch and is atomic as a
/// whole.
async fn insert_prepped_in(
    conn: &turso::Connection,
    workspace_id: &str,
    session_id: &str,
    prepped: &[(i64, i64, String, String, bool)],
) -> Result<(), String> {
    let sql = build_multi_row_insert(prepped.len());
    let mut values: Vec<turso::Value> = Vec::with_capacity(prepped.len() * 7);
    for (seq, ts, kind, payload, err) in prepped {
        values.push(turso::Value::Text(workspace_id.to_owned()));
        values.push(turso::Value::Text(session_id.to_owned()));
        values.push(turso::Value::Integer(*seq));
        values.push(turso::Value::Integer(*ts));
        values.push(turso::Value::Text(kind.clone()));
        values.push(turso::Value::Text(payload.clone()));
        values.push(turso::Value::Integer(if *err { 1 } else { 0 }));
    }
    conn.execute(&sql, turso::params_from_iter(values))
        .await
        .map_err(|e| format!("cannot append to session_entries: {e}"))?;
    Ok(())
}

/// The `writer` of the latest metadata snapshot for the bound session
/// (best-effort hint for conflict errors), read through the caller's
/// transaction/connection.
async fn latest_meta_writer_in(
    conn: &turso::Connection,
    workspace_id: &str,
    session_id: &str,
) -> Option<String> {
    let mut rows = conn
        .query(
            "SELECT writer FROM sessions \
             WHERE workspace_id = ?1 AND session_id = ?2 \
             ORDER BY last_active_at DESC LIMIT 1",
            (workspace_id, session_id),
        )
        .await
        .ok()?;
    let row = rows.next().await.ok()??;
    row.get_value(0).ok()?.as_text().cloned()
}

/// Read the WINNING physical row of every seq in `[base_seq, overlap_hi]`
/// (latest `event_time_us` per seq, identical duplicates folded) and
/// return its exact location (`seq`, winning `event_time_us`, hash of the
/// winning raw payload), ordered by seq. Used by the overlap paths of
/// [`SqliteSession::append_located`] so the returned locations are the
/// ACTUAL committed physical rows — never freshly generated keys.
async fn read_winning_rows_in(
    conn: &turso::Connection,
    workspace_id: &str,
    session_id: &str,
    backend_fp: &str,
    base_seq: i64,
    overlap_hi: i64,
) -> Result<Vec<EntryLocation>, String> {
    let fingerprint = workspace_id_fingerprint(workspace_id);
    let mut rows = conn
        .query(
            "SELECT seq, event_time_us, payload FROM session_entries \
             WHERE workspace_id = ?1 AND session_id = ?2 \
             AND seq >= ?3 AND seq <= ?4 \
             ORDER BY seq ASC, event_time_us ASC",
            (workspace_id, session_id, base_seq, overlap_hi),
        )
        .await
        .map_err(|e| format!("cannot read back committed seq range: {e}"))?;

    // Group by seq, keeping only the row(s) with the latest event_time.
    let mut per_seq: std::collections::HashMap<i64, (i64, Vec<String>)> =
        std::collections::HashMap::new();
    while let Some(row) = rows
        .next()
        .await
        .map_err(|e| format!("cannot read back committed seq range: {e}"))?
    {
        let seq = row
            .get_value(0)
            .map_err(|e| format!("cannot read back committed seq range: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| {
                "cannot read back committed seq range: seq is not an integer".to_string()
            })?;
        let et_us = row
            .get_value(1)
            .map_err(|e| format!("cannot read back committed seq range: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| {
                "cannot read back committed seq range: event_time is not an integer".to_string()
            })?;
        let payload = row
            .get_value(2)
            .map_err(|e| format!("cannot read back committed seq range: {e}"))?
            .as_text()
            .cloned()
            .ok_or_else(|| {
                "cannot read back committed seq range: payload is not text".to_string()
            })?;
        let entry = per_seq.entry(seq).or_insert((et_us, Vec::new()));
        match et_us.cmp(&entry.0) {
            std::cmp::Ordering::Greater => {
                entry.0 = et_us;
                entry.1 = vec![payload];
            }
            std::cmp::Ordering::Equal => entry.1.push(payload),
            std::cmp::Ordering::Less => {}
        }
    }

    let mut located: Vec<EntryLocation> = per_seq
        .into_iter()
        .map(|(seq, (event_time_us, payloads))| EntryLocation {
            backend: "sqlite",
            fingerprint: fingerprint.clone(),
            backend_fp: backend_fp.to_owned(),
            session: session_id.to_owned(),
            key: LocatedKey::Sqlite { seq, event_time_us },
            entry_hash: entry_payload_hash(&payloads[0]),
        })
        .collect();
    located.sort_unstable_by_key(|location| match location.key {
        LocatedKey::Sqlite { seq, .. } => seq,
        _ => unreachable!("sqlite location"),
    });
    Ok(located)
}

/// Build the exact locations of prepped rows that were INSERTED with those
/// exact values (the prepped `seq`/`event_time_us`/`payload` ARE the
/// committed physical row values). `backend_fp` is filled in by the caller
/// (the store's instance fingerprint, which the free helpers cannot know).
fn prepped_locations(
    prepped: &[(i64, i64, String, String, bool)],
    fingerprint: &str,
    backend_fp: &str,
    session_id: &str,
) -> Vec<EntryLocation> {
    prepped
        .iter()
        .map(|(seq, ts, _, payload, _)| EntryLocation {
            backend: "sqlite",
            fingerprint: fingerprint.to_owned(),
            backend_fp: backend_fp.to_owned(),
            session: session_id.to_owned(),
            key: LocatedKey::Sqlite {
                seq: *seq,
                event_time_us: *ts,
            },
            entry_hash: entry_payload_hash(payload),
        })
        .collect()
}

/// Compare the DB rows already present in the overlapping seq window
/// `[base_seq, overlap_hi]` against this batch's prepped rows for the
/// same seqs, inside the caller's transaction.
///
/// Folds per seq to the latest `event_time` (matching the read path's
/// dedup semantics) and compares the winning payload against the prepped
/// payload:
///
/// - All match → our own earlier commit (idempotent retry) → `Ok(None)`.
/// - Any payload differs → a foreign writer → `Ok(Some(seq))` with the
///   first divergent seq.
///
/// A window with missing seqs (fewer rows than the window width) is also
/// reported as a conflict: our own commits are contiguous multi-row
/// INSERTs, so a hole can only have been left by a foreign writer that
/// advanced seqs without writing them.
async fn overlap_conflict_seq_in(
    conn: &turso::Connection,
    workspace_id: &str,
    session_id: &str,
    prepped: &[(i64, i64, String, String, bool)],
    base_seq: i64,
    overlap_hi: i64,
) -> Result<Option<i64>, String> {
    let mut rows = conn
        .query(
            "SELECT seq, event_time_us, payload FROM session_entries \
             WHERE workspace_id = ?1 AND session_id = ?2 \
             AND seq >= ?3 AND seq <= ?4 \
             ORDER BY seq ASC, event_time_us ASC",
            (workspace_id, session_id, base_seq, overlap_hi),
        )
        .await
        .map_err(|e| format!("cannot read back seq range for concurrent-write check: {e}"))?;

    // Group by seq, keeping only the row(s) with the latest event_time.
    let mut per_seq: std::collections::HashMap<i64, (i64, Vec<String>)> =
        std::collections::HashMap::new();
    while let Some(row) = rows
        .next()
        .await
        .map_err(|e| format!("cannot read back seq range for concurrent-write check: {e}"))?
    {
        let seq = row
            .get_value(0)
            .map_err(|e| format!("cannot read back seq range for concurrent-write check: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| "cannot read back seq range: seq is not an integer".to_string())?;
        let et_us = row
            .get_value(1)
            .map_err(|e| format!("cannot read back seq range for concurrent-write check: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| {
                "cannot read back seq range: event_time is not an integer".to_string()
            })?;
        let payload = row
            .get_value(2)
            .map_err(|e| format!("cannot read back seq range for concurrent-write check: {e}"))?
            .as_text()
            .cloned()
            .ok_or_else(|| "cannot read back seq range: payload is not text".to_string())?;
        let entry = per_seq.entry(seq).or_insert((et_us, Vec::new()));
        match et_us.cmp(&entry.0) {
            std::cmp::Ordering::Greater => {
                entry.0 = et_us;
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

/// Map a `sessions` table row (all columns except `session_id`, which is
/// passed in) to a [`SessionMeta`]. Column layout of the shared SELECT:
/// `created_at, last_active_at, model, "role", entry_count,
/// parent_session_id, parent_task_id, title, pinned, archived, writer`.
fn row_to_meta(row: &turso::Row, session_id: &str) -> Result<SessionMeta, String> {
    let created_at = us_to_datetime(
        row.get_value(0)
            .map_err(|e| format!("cannot query session metadata: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| {
                "cannot query session metadata: created_at is not an integer".to_string()
            })?,
    );
    let last_active_at = us_to_datetime(
        row.get_value(1)
            .map_err(|e| format!("cannot query session metadata: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| {
                "cannot query session metadata: last_active_at is not an integer".to_string()
            })?,
    );
    let entry_count = row
        .get_value(4)
        .map_err(|e| format!("cannot query session metadata: {e}"))?
        .as_integer()
        .copied()
        .ok_or_else(|| {
            "cannot query session metadata: entry_count is not an integer".to_string()
        })?;
    let parent_task_id = row
        .get_value(6)
        .map_err(|e| format!("cannot query session metadata: {e}"))?
        .as_integer()
        .copied();
    let title = row
        .get_value(7)
        .map_err(|e| format!("cannot query session metadata: {e}"))?
        .as_text()
        .cloned();
    let pinned = match row
        .get_value(8)
        .map_err(|e| format!("cannot query session metadata: {e}"))?
        .as_integer()
        .copied()
    {
        Some(1) => Some(true),
        Some(0) => Some(false),
        Some(_) => {
            return Err("cannot query session metadata: pinned is not 0 or 1".to_string());
        }
        None => None,
    };
    let archived = match row
        .get_value(9)
        .map_err(|e| format!("cannot query session metadata: {e}"))?
        .as_integer()
        .copied()
    {
        Some(1) => Some(true),
        Some(0) => Some(false),
        Some(_) => {
            return Err("cannot query session metadata: archived is not 0 or 1".to_string());
        }
        None => None,
    };
    Ok(SessionMeta {
        session_id: session_id.to_owned(),
        created_at,
        last_active_at,
        model: row
            .get_value(2)
            .map_err(|e| format!("cannot query session metadata: {e}"))?
            .as_text()
            .cloned(),
        role: row
            .get_value(3)
            .map_err(|e| format!("cannot query session metadata: {e}"))?
            .as_text()
            .cloned(),
        entry_count,
        parent_session_id: row
            .get_value(5)
            .map_err(|e| format!("cannot query session metadata: {e}"))?
            .as_text()
            .cloned(),
        parent_task_id,
        title,
        pinned,
        archived,
        writer: row
            .get_value(10)
            .map_err(|e| format!("cannot query session metadata: {e}"))?
            .as_text()
            .cloned(),
        acp_session_id: row
            .get_value(11)
            .map_err(|e| format!("cannot query session metadata: {e}"))?
            .as_text()
            .cloned(),
        label: None, // label lives in running_tasks, resolved at list time
    })
}

/// Map a `list_meta` row (session_id already extracted as column 0) to a
/// [`SessionMeta`]. Column layout of the list SELECT: `session_id,
/// created_at, last_active_at, model, "role", entry_count,
/// parent_session_id, parent_task_id, title, pinned, archived, writer`.
fn meta_from_row_values(row: &turso::Row, session_id: &str) -> Result<SessionMeta, String> {
    let created_at = us_to_datetime(
        row.get_value(1)
            .map_err(|e| format!("cannot list session metadata: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| {
                "cannot list session metadata: created_at is not an integer".to_string()
            })?,
    );
    let last_active_at = us_to_datetime(
        row.get_value(2)
            .map_err(|e| format!("cannot list session metadata: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| {
                "cannot list session metadata: last_active_at is not an integer".to_string()
            })?,
    );
    let entry_count = row
        .get_value(5)
        .map_err(|e| format!("cannot list session metadata: {e}"))?
        .as_integer()
        .copied()
        .ok_or_else(|| "cannot list session metadata: entry_count is not an integer".to_string())?;
    let parent_task_id = row
        .get_value(7)
        .map_err(|e| format!("cannot list session metadata: {e}"))?
        .as_integer()
        .copied();
    let title = row
        .get_value(8)
        .map_err(|e| format!("cannot list session metadata: {e}"))?
        .as_text()
        .cloned();
    let pinned = match row
        .get_value(9)
        .map_err(|e| format!("cannot list session metadata: {e}"))?
        .as_integer()
        .copied()
    {
        Some(1) => Some(true),
        Some(0) => Some(false),
        Some(_) => {
            return Err("cannot list session metadata: pinned is not 0 or 1".to_string());
        }
        None => None,
    };
    let archived = match row
        .get_value(10)
        .map_err(|e| format!("cannot list session metadata: {e}"))?
        .as_integer()
        .copied()
    {
        Some(1) => Some(true),
        Some(0) => Some(false),
        Some(_) => {
            return Err("cannot list session metadata: archived is not 0 or 1".to_string());
        }
        None => None,
    };
    Ok(SessionMeta {
        session_id: session_id.to_owned(),
        created_at,
        last_active_at,
        model: row
            .get_value(3)
            .map_err(|e| format!("cannot list session metadata: {e}"))?
            .as_text()
            .cloned(),
        role: row
            .get_value(4)
            .map_err(|e| format!("cannot list session metadata: {e}"))?
            .as_text()
            .cloned(),
        entry_count,
        parent_session_id: row
            .get_value(6)
            .map_err(|e| format!("cannot list session metadata: {e}"))?
            .as_text()
            .cloned(),
        parent_task_id,
        title,
        pinned,
        archived,
        // The list projection selects a fixed column set and does not carry
        // the ACP session id.
        acp_session_id: None,
        writer: row
            .get_value(11)
            .map_err(|e| format!("cannot list session metadata: {e}"))?
            .as_text()
            .cloned(),
        label: None, // label lives in running_tasks, resolved at list time
    })
}

/// Map raw turso rows (seq, event_time_us) to winning `(seq, max
/// event_time_us)` keys. Consumes the `Rows` iterator. Callers aggregate
/// keys only (`GROUP BY seq`) with their range filter and `LIMIT`, so the
/// returned key list is bounded before any payload is read.
async fn rows_to_winner_keys(mut rows: turso::Rows) -> Result<Vec<(i64, i64)>, String> {
    let mut keys = Vec::new();
    while let Some(row) = rows
        .next()
        .await
        .map_err(|e| format!("cannot load session entry keys: {e}"))?
    {
        let seq = row
            .get_value(0)
            .map_err(|e| format!("cannot load session entry keys: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| "cannot load session entry keys: seq is not an integer".to_string())?;
        let et_us = row
            .get_value(1)
            .map_err(|e| format!("cannot load session entry keys: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| {
                "cannot load session entry keys: event_time is not an integer".to_string()
            })?;
        keys.push((seq, et_us));
    }
    Ok(keys)
}

/// Fetch the physical payload rows for winning `(seq, max event_time_us)`
/// keys, in the order the keys were given, one primary-key lookup per key
/// (`(workspace_id, session_id, seq, event_time_us)` is the PK). The key
/// list is already bounded by the caller's SQL `LIMIT`, so the lookup count
/// and total rows stay bounded too and no unbounded `IN` list is built.
/// Matching on the exact winning event time keeps every physical row at
/// that key for the Rust-side tie/conflict check while old superseded
/// versions are never fetched.
async fn rows_for_winner_keys(
    conn: &turso::Connection,
    workspace_id: &str,
    session_id: &str,
    keys: &[(i64, i64)],
) -> Result<Vec<(i64, chrono::NaiveDateTime, String)>, String> {
    let mut raw = Vec::with_capacity(keys.len());
    for &(seq, event_time_us) in keys {
        let rows = conn
            .query(
                "SELECT seq, event_time_us, payload FROM session_entries \
                 WHERE workspace_id = ?1 AND session_id = ?2 \
                 AND seq = ?3 AND event_time_us = ?4",
                (workspace_id, session_id, seq, event_time_us),
            )
            .await
            .map_err(|e| format!("cannot load session entry payload: {e}"))?;
        raw.extend(rows_to_raw(rows).await?);
    }
    Ok(raw)
}

/// Map raw turso rows (seq, event_time_us, payload) to the dedup input
/// tuples. Consumes the `Rows` iterator.
async fn rows_to_raw(
    mut rows: turso::Rows,
) -> Result<Vec<(i64, chrono::NaiveDateTime, String)>, String> {
    let mut raw = Vec::new();
    while let Some(row) = rows
        .next()
        .await
        .map_err(|e| format!("cannot load session entries: {e}"))?
    {
        let seq = row
            .get_value(0)
            .map_err(|e| format!("cannot load session entries: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| "cannot load session entries: seq is not an integer".to_string())?;
        let et_us = row
            .get_value(1)
            .map_err(|e| format!("cannot load session entries: {e}"))?
            .as_integer()
            .copied()
            .ok_or_else(|| {
                "cannot load session entries: event_time is not an integer".to_string()
            })?;
        let payload = row
            .get_value(2)
            .map_err(|e| format!("cannot load session entries: {e}"))?
            .as_text()
            .cloned()
            .ok_or_else(|| "cannot load session entries: payload is not text".to_string())?;
        raw.push((seq, us_to_datetime(et_us), payload));
    }
    Ok(raw)
}

/// Build a multi-row INSERT with 7 bound parameters per row (workspace_id,
/// session_id, seq, event_time_us, entry_kind, payload, is_error);
/// schema_version is hardcoded as 1.
/// Example (1 row):
/// `INSERT INTO session_entries (workspace_id, session_id, seq, event_time_us,
///  entry_kind, payload, schema_version, is_error) VALUES (?1,?2,?3,?4,?5,?6,1,?7)`
fn build_multi_row_insert(row_count: usize) -> String {
    let mut sql = String::with_capacity(200 + row_count * 50);
    sql.push_str(
        "INSERT INTO session_entries \
         (workspace_id, session_id, seq, event_time_us, entry_kind, payload, \
          schema_version, is_error) VALUES ",
    );
    for i in 0..row_count {
        if i > 0 {
            sql.push(',');
        }
        let b = i * 7;
        sql.push_str(&format!(
            "(?{b1},?{b2},?{b3},?{b4},?{b5},?{b6},1,?{b7})",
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

#[cfg(test)]
#[path = "session_sqlite_tests.rs"]
mod tests;
