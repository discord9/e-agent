//! SQLite/turso backend tests. All runnable on Linux WITHOUT a live
//! database: `:memory:` for tests that want a fresh per-connection
//! database, tempfile tempdirs for file-backed tests that need to
//! reconnect (each test gets its own file, so no cross-test pollution).

use super::*;
use crate::agent::{AssistantMessage, Message};
use crate::session_store::SessionMeta;
use std::path::{Path, PathBuf};

fn workspace_id() -> String {
    derive_workspace_id(Path::new("/tmp/e-agent-test-sqlite"))
}

fn temp_db() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sessions.db");
    (dir, path)
}

/// Connect a session bound to a fresh unique session id on a fresh
/// tempdir-backed database file.
async fn fresh_session() -> (tempfile::TempDir, SqliteSession, String) {
    let (dir, path) = temp_db();
    let sid = format!("test-sql-{}", crate::session::new_id());
    let session = SqliteSession::connect(path.to_str().unwrap(), &workspace_id(), &sid)
        .await
        .expect("connect");
    (dir, session, sid)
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
            audios: Vec::new(),
            videos: Vec::new(),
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
            audios: Vec::new(),
        }
        .into(),
        Message::Tool {
            call_id: "call_err".into(),
            name: "bash".into(),
            content: "command not found".into(),
            is_error: true,
            synthetic: false,
            images: vec![],
            audios: Vec::new(),
        }
        .into(),
        SessionEntry::Compaction {
            summary: "## summary text".into(),
            retained: vec![
                Message::User {
                    content: "retained user".into(),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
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
            archived_only: false,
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
            archived_only: false,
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
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "'); DROP TABLE session_entries; --".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ]
}

// ----------------------------------------------------------------------
// fork origin probe (the subagent `.git` guard reads it on resume)
// ----------------------------------------------------------------------

/// `has_fork_marker` answers from `entry_kind` at ANY position, so neither the
/// fork layout nor a compaction boundary can hide the marker. This is the
/// production-default backend's half of `SessionStore::is_fork_session`.
#[tokio::test]
async fn has_fork_marker_finds_the_marker_at_any_position() {
    let (_dir, session, _sid) = fresh_session().await;
    session
        .append(&[Message::User {
            content: "hi".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into()])
        .await
        .unwrap();
    assert!(
        !session.has_fork_marker().await.unwrap(),
        "a plain session is not a fork"
    );

    // Copy-based layout: `[prefix..][ForkedFrom]`, then the session's OWN
    // compaction above the marker — a head-only load cannot see it.
    session
        .append(&[
            SessionEntry::ForkedFrom {
                source: "parent".into(),
                at: Some(1),
                event_time: None,
                seq: None,
            },
            SessionEntry::Compaction {
                summary: "summarized".into(),
                retained: Vec::new(),
                current_prompt_at: None,
                no_current_prompt: true,
            },
        ])
        .await
        .unwrap();
    assert!(
        session.has_fork_marker().await.unwrap(),
        "a marker below the newest compaction is still found"
    );

    // Zero-copy layout in its own session: the marker leads, and a compaction
    // sits above it too.
    let (_dir, zero_copy, _sid) = fresh_session().await;
    zero_copy
        .append(&[
            SessionEntry::ForkedFrom {
                source: "parent".into(),
                at: None,
                event_time: None,
                seq: Some(3),
            },
            SessionEntry::Compaction {
                summary: "summarized".into(),
                retained: Vec::new(),
                current_prompt_at: None,
                no_current_prompt: true,
            },
        ])
        .await
        .unwrap();
    assert!(zero_copy.has_fork_marker().await.unwrap());
}

/// The probe answers for the LOGICAL row, not for any physical version: this
/// table keeps every retry of a seq, so an obsolete `forked_from` version must
/// not make a session a fork once a newer version superseded it (that would add
/// the subagent `.git` guard to an ordinary session).
#[tokio::test]
async fn has_fork_marker_ignores_a_superseded_marker_version() {
    let (_dir, session, _sid) = fresh_session().await;
    session
        .append(&[Message::User {
            content: "hi".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into()])
        .await
        .unwrap();
    let marker = serde_json::to_string(&SessionEntry::ForkedFrom {
        source: "parent".into(),
        at: None,
        event_time: None,
        seq: Some(1),
    })
    .unwrap();
    let replacement = serde_json::to_string(&SessionEntry::from(Message::User {
        content: "replacement".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }))
    .unwrap();
    // Two physical versions of ONE seq: the marker first, then the newer
    // ordinary row that wins it.
    {
        let conn = session.conn.lock().await;
        conn.execute(
            "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,7,?3,'forked_from',?4,1,0),(?1,?2,7,?5,'message',?6,1,0)",
            (
                session.workspace_id.as_str(),
                session.session_id.as_str(),
                next_event_time_us(),
                marker,
                next_event_time_us(),
                replacement,
            ),
        )
        .await
        .unwrap();
    }
    assert!(
        !session.has_fork_marker().await.unwrap(),
        "a superseded marker version must not answer for its seq"
    );
    // The load path agrees: the logical row at that seq is the replacement.
    assert!(
        !session
            .load()
            .await
            .unwrap()
            .iter()
            .any(|entry| matches!(entry, SessionEntry::ForkedFrom { .. })),
        "the winner at that seq is an ordinary message"
    );
}

/// Every marker `seq` is judged, not just the first: one marker `seq` being
/// superseded by an ordinary row must not hide a marker that survived on
/// another key, in EITHER key order — otherwise a fork could lose its `.git`
/// guard because of an unrelated overwrite.
#[tokio::test]
async fn has_fork_marker_finds_a_live_marker_behind_a_superseded_one() {
    // (a) The superseded marker is the HIGHER key, the survivor the lower one.
    let (_dir, session, _sid) = fresh_session().await;
    session
        .append(&[Message::User {
            content: "hi".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into()])
        .await
        .unwrap();
    let marker = |seq: i64| {
        serde_json::to_string(&SessionEntry::ForkedFrom {
            source: "parent".into(),
            at: None,
            event_time: None,
            seq: Some(seq),
        })
        .unwrap()
    };
    let replacement = || {
        serde_json::to_string(&SessionEntry::from(Message::User {
            content: "replacement".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }))
        .unwrap()
    };
    // seq 3: a marker that survives on its own. seq 7: a marker that a newer
    // ordinary row supersedes. With the live marker on the LOWER key this half
    // happens to pass even under a first-candidate-only probe; the mirror
    // order below is the one that pins the walk.
    {
        let conn = session.conn.lock().await;
        conn.execute(
            "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,3,?3,'forked_from',?4,1,0),(?1,?2,7,?5,'forked_from',?6,1,0),(?1,?2,7,?7,'message',?8,1,0)",
            (
                session.workspace_id.as_str(),
                session.session_id.as_str(),
                next_event_time_us(),
                marker(1),
                next_event_time_us(),
                marker(2),
                next_event_time_us(),
                replacement(),
            ),
        )
        .await
        .unwrap();
    }
    assert!(
        session.has_fork_marker().await.unwrap(),
        "the marker that survived at seq 3 must still make the session a fork"
    );
    // The load path agrees: exactly one logical `ForkedFrom` row remains.
    assert_eq!(
        session
            .load()
            .await
            .unwrap()
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::ForkedFrom { .. }))
            .count(),
        1,
        "seq 3 keeps its marker, seq 7 keeps only the replacement"
    );
    drop(session);

    // (b) The mirror image: now the superseded marker is the LOWER key (seq 3)
    //     and the survivor is seq 7. A probe that answers from the lowest
    //     candidate alone would report "not a fork" here, so this case is what
    //     pins "judge EVERY marker seq".
    let (_dir, session, _sid) = fresh_session().await;
    {
        let conn = session.conn.lock().await;
        conn.execute(
            "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,3,?3,'forked_from',?4,1,0),(?1,?2,3,?5,'message',?6,1,0),(?1,?2,7,?7,'forked_from',?8,1,0)",
            (
                session.workspace_id.as_str(),
                session.session_id.as_str(),
                next_event_time_us(),
                marker(1),
                next_event_time_us(),
                replacement(),
                next_event_time_us(),
                marker(2),
            ),
        )
        .await
        .unwrap();
    }
    assert!(
        session.has_fork_marker().await.unwrap(),
        "the marker that survived at seq 7 must still make the session a fork"
    );
    assert_eq!(
        session
            .load()
            .await
            .unwrap()
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::ForkedFrom { .. }))
            .count(),
        1,
        "seq 7 keeps its marker, seq 3 keeps only the replacement"
    );
}

// ----------------------------------------------------------------------
// connect / table creation
// ----------------------------------------------------------------------

#[tokio::test]
async fn connect_memory_creates_tables_idempotently() {
    // `:memory:`: every connect is a fresh database, so this exercises the
    // CREATE TABLE IF NOT EXISTS path on an empty database twice.
    let wid = workspace_id();
    let sid = format!("test-sql-mem-{}", crate::session::new_id());
    let s1 = SqliteSession::connect(":memory:", &wid, &sid)
        .await
        .unwrap();
    let s2 = SqliteSession::connect(":memory:", &wid, &sid)
        .await
        .unwrap();
    // Both connect cleanly and can round-trip entries.
    let entry = Message::User {
        content: "mem".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into();
    s1.append(&[entry]).await.unwrap();
    assert_eq!(s2.load().await.unwrap().len(), 0, "separate memory DBs");
}

#[tokio::test]
async fn connect_creates_missing_parent_dir() {
    // db_path points into a directory chain that does not exist yet:
    // connect must create the parent directories instead of failing
    // (the Windows `D:/.e-agent/sessions.db` case).
    let base = tempfile::tempdir().expect("tempdir");
    let path = base
        .path()
        .join("nested")
        .join("deeper")
        .join("sessions.db");
    assert!(
        !path.parent().unwrap().exists(),
        "precondition: no parent dir"
    );
    let wid = workspace_id();
    let sid = format!("test-sql-mkdir-{}", crate::session::new_id());

    let session = SqliteSession::connect(path.to_str().unwrap(), &wid, &sid)
        .await
        .expect("connect creates missing parent dirs");
    assert!(
        path.parent().unwrap().is_dir(),
        "parent directory was created: {}",
        path.parent().unwrap().display()
    );

    // The created database is fully usable, and a second workspace sharing
    // the same file (create_dir_all must be idempotent) connects too.
    let entry = Message::User {
        content: "mkdir".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into();
    session.append(&[entry]).await.unwrap();
    let shared = SqliteSession::connect(path.to_str().unwrap(), &workspace_id(), &sid)
        .await
        .expect("reconnect with existing parent dir");
    assert_eq!(shared.load().await.unwrap().len(), 1);
    drop((base, session, shared));
}

#[tokio::test]
async fn connect_memory_ignores_missing_parent_dir() {
    // `:memory:` has no filesystem parent — the parent-dir creation must
    // be skipped, not attempted against an empty path.
    let wid = workspace_id();
    let sid = format!("test-sql-mem-mkdir-{}", crate::session::new_id());
    let session = SqliteSession::connect(":memory:", &wid, &sid)
        .await
        .expect(":memory: connect unaffected by parent-dir creation");
    let entry = Message::User {
        content: "mem-mkdir".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into();
    session.append(&[entry]).await.unwrap();
    assert_eq!(session.load().await.unwrap().len(), 1);
}

#[tokio::test]
async fn connect_twice_on_file_is_idempotent_and_persists() {
    let (dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-twice-{}", crate::session::new_id());
    let p = path.to_str().unwrap();

    let entries = test_entries();
    let s1 = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    s1.append(&entries[..3]).await.unwrap();
    s1.create_meta(&sid, Some("m"), Some("main"), None, None, None)
        .await
        .unwrap();
    drop(s1);

    // Second connect over the same file: tables already exist (idempotent
    // DDL) and both transcript + metadata survive.
    let s2 = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    let loaded = s2.load().await.unwrap();
    assert_eq!(loaded.len(), 3);
    for (got, want) in loaded.iter().zip(entries[..3].iter()) {
        assert_eq!(got, want);
    }
    let list = s2.list_meta().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].session_id, sid);
    drop((dir, s2));
}

/// 老库迁移：一个在 archive/title/pinned/writer 特性之前创建的 sessions
/// 表（没有这四个列）在 connect 时自动 ALTER 补列，随后共享的
/// archived/pinned/title/writer 列查询与写入全部正常 —— 覆盖
/// "老库无 archived 列 → connect 后 SELECT 正常"（pinned 当初同样缺列，
/// 只是 archive 是新加列，老库文件必然触发）。
#[tokio::test]
async fn connect_migrates_legacy_sessions_table_missing_feature_columns() {
    let (dir, path) = temp_db();
    let wid = workspace_id();
    let p = path.to_str().unwrap();

    // 手工建一个「旧版」sessions 表：只有基础列，没有 title/pinned/
    // archived/writer，并写入一条旧元数据行（时间戳为微秒）。
    let legacy_ddl = r#"
        CREATE TABLE sessions (
            workspace_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            last_active_at INTEGER NOT NULL,
            model TEXT NULL,
            "role" TEXT NULL,
            entry_count INTEGER NOT NULL DEFAULT 0,
            parent_session_id TEXT NULL,
            parent_task_id INTEGER NULL
        )
    "#;
    {
        let db = turso::Builder::new_local(p)
            .build()
            .await
            .expect("open legacy db");
        let conn = db.connect().expect("connect legacy db");
        conn.execute(legacy_ddl, ())
            .await
            .expect("create legacy sessions table");
        conn.execute(
            "INSERT INTO sessions \
             (workspace_id, session_id, created_at, last_active_at, entry_count) \
             VALUES (?1, ?2, ?3, ?4, 2)",
            (
                wid.as_str(),
                "legacy-1",
                1_700_000_000_000_000i64,
                1_700_000_000_100_000i64,
            ),
        )
        .await
        .expect("insert legacy meta row");
    }

    // connect 应自动探测 + ALTER：老行读回 archived/pinned/title = NULL，
    // 写入路径（archive 一个老会话）落新列，list_meta 的共享 SELECT 正常。
    let session = SqliteSession::connect(p, &wid, "legacy-1")
        .await
        .expect("connect migrates the legacy table");
    let meta = session
        .load_meta_row("legacy-1")
        .await
        .expect("query migrated meta")
        .expect("legacy row readable after migration");
    assert_eq!(meta.session_id, "legacy-1");
    assert_eq!(meta.entry_count, 2);
    assert_eq!(meta.archived, None, "old rows read archived back as NULL");
    assert_eq!(meta.pinned, None, "old rows read pinned back as NULL");
    assert_eq!(meta.title, None, "old rows read title back as NULL");
    assert_eq!(meta.writer, None, "old rows read writer back as NULL");
    assert_eq!(
        meta.acp_session_id, None,
        "old rows read acp_session_id back as NULL (no ACP conversation yet)"
    );
    assert_eq!(
        session
            .acp_session_id("legacy-1")
            .await
            .expect("read the migrated acp_session_id"),
        None,
        "the per-session ACP read works on a migrated table"
    );
    // The ACP id is a nullable per-session column, written like the other
    // feature columns (one full snapshot row) and read back through the same
    // path `acp_prompt` uses.
    session
        .set_acp_session_id("legacy-1", Some("70bd9ad0-acp"))
        .await
        .expect("store the ACP session id on the migrated table");
    assert_eq!(
        session.acp_session_id("legacy-1").await.unwrap().as_deref(),
        Some("70bd9ad0-acp")
    );

    session
        .set_archived("legacy-1", true)
        .await
        .expect("archive legacy session");
    let meta = session
        .load_meta_row("legacy-1")
        .await
        .expect("query after archive")
        .expect("row after archive");
    assert_eq!(
        meta.archived,
        Some(true),
        "new snapshot row carries archived"
    );
    let list = session
        .list_meta()
        .await
        .expect("list_meta after migration");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].archived, Some(true));

    // 迁移幂等：再 connect 一次，探测发现列已存在、不重复 ALTER，一切正常。
    drop(session);
    let session2 = SqliteSession::connect(p, &wid, "legacy-1")
        .await
        .expect("reconnect on migrated db");
    let list = session2
        .list_meta()
        .await
        .expect("list_meta after reconnect");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].archived, Some(true));
    drop((dir, session2));
}

/// The session_refs URL-identity rebuild is ONE transaction, so an
/// interruption is invisible: after a process death right behind the rename,
/// reopening the file must still find every link (and retry the rebuild from
/// the top).
///
/// This is the regression guard for the split-statement version, where the
/// rename and the copy were separate autocommits: a crash between them left
/// the links in `session_refs_legacy_kind`, and the next `connect` created
/// the new-key `session_refs` table, probed it, found the schema it expected
/// and skipped the migration — silently stranding every link in that
/// database.
#[tokio::test]
async fn interrupted_refs_migration_leaves_links_readable_after_reopen() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let p = path.to_str().unwrap();
    // A database from before the URL became the identity: `kind` is part of
    // the primary key. This is exactly what `connect` has to migrate.
    {
        let db = turso::Builder::new_local(p)
            .build()
            .await
            .expect("open legacy db");
        let conn = db.connect().expect("connect legacy db");
        conn.execute(
            "CREATE TABLE session_refs ( \
             workspace_id TEXT NOT NULL, session_id TEXT NOT NULL, \
             url TEXT NOT NULL, kind TEXT NOT NULL, \
             created_at_us INTEGER NOT NULL, \
             PRIMARY KEY (workspace_id, session_id, kind, url))",
            (),
        )
        .await
        .expect("create the kind-keyed refs table");
        conn.execute(
            "INSERT INTO session_refs \
             (workspace_id, session_id, url, kind, created_at_us) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (
                wid.as_str(),
                "legacy-links",
                "https://github.com/acme/widget/pull/27",
                "pr",
                1_700_000_000_000_000i64,
            ),
        )
        .await
        .expect("insert one legacy link");
    }

    // Die right after the rename — the statement that used to be the point of
    // no return.
    interrupt_refs_migration_after(Some(0));
    let interrupted = tokio::spawn({
        let wid = wid.clone();
        let p = p.to_owned();
        async move { SqliteSession::connect(&p, &wid, "legacy-links").await }
    })
    .await;
    interrupt_refs_migration_after(None);
    assert!(
        interrupted.is_err_and(|error| error.is_panic()),
        "the migration really was interrupted after the rename"
    );

    // The links are still readable: the file is exactly as it was before the
    // rebuild started, so the next connect migrates them for real.
    let session = SqliteSession::connect(p, &wid, "legacy-links")
        .await
        .expect("connect retries the interrupted migration");
    assert_eq!(
        session
            .session_refs("legacy-links")
            .await
            .expect("links readable after the interruption"),
        vec![(
            "pr".to_owned(),
            "https://github.com/acme/widget/pull/27".to_owned()
        )],
        "an interrupted rebuild must strand nothing"
    );
}

/// The `sessions.acp_session_id` migration is the ONE feature column whose
/// loss the caller must see. When it failed, every write omits the column:
/// ordinary metadata writes must keep working (degrade that feature only),
/// while the ACP-specific setter must NOT report success — the ACP layer reads
/// `Ok` as "the id is durable" and would otherwise resume a conversation that
/// was never recorded.
#[tokio::test]
async fn acp_session_id_write_fails_loudly_when_its_column_is_unavailable() {
    let (_dir, mut session, sid) = fresh_session().await;
    session
        .create_meta(&sid, Some("m"), Some("main"), None, None, None)
        .await
        .unwrap();
    // The degraded state the failed migration leaves behind.
    session.acp_available = false;

    let error = session
        .set_acp_session_id(&sid, Some("acp-1"))
        .await
        .expect_err("a write that cannot persist the id must not report success");
    assert!(
        error.contains("acp_session_id") && error.contains("NOT written"),
        "the error names the missing column and the lost write: {error}"
    );

    // The same degraded state still writes ordinary metadata.
    session
        .set_title(&sid, Some("still writable"))
        .await
        .unwrap();
    session.set_archived(&sid, true).await.unwrap();
    let meta = session
        .load_meta_row(&sid)
        .await
        .unwrap()
        .expect("the metadata row still exists");
    assert_eq!(meta.title.as_deref(), Some("still writable"));
    assert_eq!(meta.archived, Some(true));
    // ... and the read path still projects NULL instead of failing.
    assert_eq!(session.acp_session_id(&sid).await.unwrap(), None);
    assert!(
        meta.acp_session_id.is_none(),
        "the refused write left no ACP id behind"
    );
}

// ----------------------------------------------------------------------
// append / load round-trips
// ----------------------------------------------------------------------

#[tokio::test]
async fn append_load_roundtrip_preserves_entries_and_order() {
    let (_dir, session, _sid) = fresh_session().await;
    let entries = test_entries();
    session.append(&entries).await.unwrap();

    let loaded = session.load().await.unwrap();
    assert_eq!(loaded.len(), entries.len());
    for (got, want) in loaded.iter().zip(entries.iter()) {
        assert_eq!(got, want);
    }

    // load_with_seq exposes the contiguous seq assignment 0..N.
    let with_seq = session.load_with_seq().await.unwrap();
    assert_eq!(with_seq.len(), entries.len());
    for (i, (seq, entry)) in with_seq.iter().enumerate() {
        assert_eq!(*seq, i as i64);
        assert_eq!(entry, &entries[i]);
    }
}

#[tokio::test]
async fn append_after_reconnect() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-reconn-{}", crate::session::new_id());
    let p = path.to_str().unwrap();
    let entries = test_entries();

    let s1 = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    s1.append(&entries[..3]).await.unwrap();
    drop(s1);

    let s2 = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    s2.append(&entries[3..]).await.unwrap();

    let loaded = s2.load().await.unwrap();
    assert_eq!(loaded.len(), entries.len());
    for (got, want) in loaded.iter().zip(entries.iter()) {
        assert_eq!(got, want);
    }
}

#[tokio::test]
async fn append_appends_with_contiguous_seq() {
    let (_dir, session, _sid) = fresh_session().await;
    let entries = test_entries();

    session.append(&entries[..5]).await.unwrap();
    let loaded = session.load().await.unwrap();
    assert_eq!(loaded.len(), 5);
    for (got, want) in loaded.iter().zip(entries[..5].iter()) {
        assert_eq!(got, want);
    }

    session.append(&entries[5..7]).await.unwrap();
    let loaded = session.load().await.unwrap();
    assert_eq!(loaded.len(), 7);
    for (got, want) in loaded.iter().zip(entries[..7].iter()) {
        assert_eq!(got, want);
    }
}

#[tokio::test]
async fn same_session_name_different_workspaces_are_isolated() {
    let (_dir, path) = temp_db();
    let wid_a = derive_workspace_id(Path::new("/tmp/e-agent-workspace-a"));
    let wid_b = derive_workspace_id(Path::new("/tmp/e-agent-workspace-b"));
    let sid = format!("shared-session-name-{}", crate::session::new_id());
    let p = path.to_str().unwrap();

    let sa = SqliteSession::connect(p, &wid_a, &sid).await.unwrap();
    let sb = SqliteSession::connect(p, &wid_b, &sid).await.unwrap();

    let user_msg = Message::User {
        content: "only in workspace A".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    };
    sa.append(&[user_msg.clone().into()]).await.unwrap();

    // Workspace B must not see workspace A's entries despite using the
    // same session name in the same database file.
    let loaded_b = sb.load().await.unwrap();
    assert!(loaded_b.is_empty(), "workspace B must not see A's entries");

    let loaded_a = sa.load().await.unwrap();
    assert_eq!(loaded_a.len(), 1);
}

// ----------------------------------------------------------------------
// per-seq dedup: latest event_time wins; divergent same-time hard-errors
// ----------------------------------------------------------------------

#[tokio::test]
async fn retry_latest_event_time_wins_per_seq() {
    let (_dir, session, _sid) = fresh_session().await;
    let entries = test_entries();

    // First write: seq 0..3.
    session.append(&entries[..3]).await.unwrap();

    // Simulate reconnect-retry: same seq range, but strictly newer
    // event_times. The SQLite `append` path treats an identical-payload
    // retry as its own earlier commit and folds it without writing a new
    // row (`append_reuses_own_retry`), so the retried rows are landed
    // directly — exactly what a reconnecting writer produces in Greptime's
    // append mode (and what a migrated/repaired database would contain).
    let newer: Vec<SessionEntry> = (0..3)
        .map(|i| {
            Message::User {
                content: format!("retried content {i}"),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }
            .into()
        })
        .collect();
    let conn = session.conn.lock().await;
    for (i, entry) in newer.iter().enumerate() {
        conn.execute(
            "INSERT INTO session_entries \
             (workspace_id, session_id, seq, event_time_us, entry_kind, payload, \
              schema_version, is_error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 0)",
            (
                session.workspace_id.as_str(),
                session.session_id.as_str(),
                i as i64,
                next_event_time_us(),
                entry_kind(entry),
                serde_json::to_string(entry).unwrap(),
            ),
        )
        .await
        .unwrap();
    }
    drop(conn);

    // With per-seq dedup (group by seq, latest event_time wins), each
    // retried seq keeps only the newer write → 3 entries carrying the
    // newer payload; the older rows are folded away, not merged.
    let loaded = session.load().await.unwrap();
    assert_eq!(loaded.len(), 3, "retry: latest per seq wins");
    for (got, want) in loaded.iter().zip(newer.iter()) {
        assert_eq!(got, want, "retry content mismatch: newer payload must win");
    }

    // Both versions are physically stored (a new row with a larger
    // event_time_us really was created per seq); the loader folded the
    // older one away instead of deleting it.
    let conn = session.conn.lock().await;
    let mut rows = conn
        .query(
            "SELECT COUNT(*) FROM session_entries \
             WHERE workspace_id = ?1 AND session_id = ?2",
            (session.workspace_id.as_str(), session.session_id.as_str()),
        )
        .await
        .unwrap();
    let row = rows.next().await.unwrap().unwrap();
    assert_eq!(
        row.get_value(0).unwrap().as_integer().copied(),
        Some(6),
        "retry must create a newer physical row per seq, not fold it"
    );
    drop(conn);
}

#[tokio::test]
async fn history_query_search_is_literal_and_ignores_unselected_bad_json() {
    let (_dir, session, _sid) = fresh_session().await;
    let needle = "Needle % _ \\ line\n☃";
    session
        .append(&[Message::User {
            content: needle.into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into()])
        .await
        .unwrap();
    let conn = session.conn.lock().await;
    conn.execute(
        "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,?3,?4,?5,?6,1,0)",
        (session.workspace_id.as_str(), session.session_id.as_str(), 9_i64, next_event_time_us(), "message", "not json"),
    ).await.unwrap();
    conn.execute(
        "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,?3,?4,?5,?6,1,0),(?1,?2,?7,?8,?5,?9,1,0),(?1,?2,?10,?11,?5,?12,1,0)",
        (session.workspace_id.as_str(), session.session_id.as_str(), 8_i64, next_event_time_us(), "notice", r#"{"type":"notice","text":42}"#, 7_i64, next_event_time_us(), r#"{"type":"notice","text":{"content":"Needle % _ \\ line\n☃"}}"#, 6_i64, next_event_time_us(), r#"{"type":"notice","text":"Needle % _ \\ line\n☃"}"#),
    ).await.unwrap();
    conn.execute(
        "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,5,?3,'notice',?4,1,0),(?1,?2,4,?5,'notice',?6,1,0),(?1,?2,3,?7,'notice',?8,1,0),(?1,?2,2,?9,'notice',?10,1,0)",
        (session.workspace_id.as_str(), session.session_id.as_str(), next_event_time_us(), r#"{"type":"notice","text":42}"#, next_event_time_us(), r#"{"type":"notice","text":{"content":"42"}}"#, next_event_time_us(), r#"{"type":"notice","text":["42"]}"#, next_event_time_us(), r#"{"type":"notice","text":"42"}"#),
    ).await.unwrap();
    // The matching old version must not survive this newer winner.
    conn.execute(
        "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,10,?3,'notice',?4,1,0),(?1,?2,10,?5,'notice',?6,1,0)",
        (session.workspace_id.as_str(), session.session_id.as_str(), next_event_time_us(), r#"{"type":"notice","text":"Needle % _ \\ line\n☃"}"#, next_event_time_us(), r#"{"type":"notice","text":"replacement"}"#),
    ).await.unwrap();
    drop(conn);
    let found = session
        .query_history(&HistoryQuery {
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: Some(needle.into()),
            after: None,
            after_event_time: None,
            exact_seq: None,
            limit: 2,
        })
        .await
        .unwrap();
    assert_eq!(
        found.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
        vec![6, 0]
    );
    let cursor_page = session
        .query_history(&HistoryQuery {
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: Some(needle.into()),
            after: Some((session.workspace_id.clone(), session.session_id.clone(), 6)),
            after_event_time: None,
            exact_seq: None,
            limit: 4,
        })
        .await
        .unwrap();
    assert_eq!(
        cursor_page
            .iter()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>(),
        vec![0]
    );
    let notices = session
        .query_history(&HistoryQuery {
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: Some("42".into()),
            after: None,
            after_event_time: None,
            exact_seq: None,
            limit: 4,
        })
        .await
        .unwrap();
    assert_eq!(
        notices.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
        vec![2]
    );
    let selected_bad = session
        .query_history(&HistoryQuery {
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: None,
            after: None,
            after_event_time: None,
            exact_seq: Some(9),
            limit: 1,
        })
        .await
        .unwrap_err();
    assert!(selected_bad.contains("cannot decode"));

    // Assistant tool calls are searchable: `json_each` expands the tool_calls
    // array and `json_extract` decodes each element's `name`/`arguments`
    // JSON strings, so raw argument fragments match literally, including
    // fragments containing real quotes. The turn also carries text, so an
    // argument-only match proves the projection does not stop at the first
    // non-empty segment. A Tool result carrying the same word and an
    // assistant `reasoning` field stay out of the projection.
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
            audios: Vec::new(),
        },
    })
    .unwrap();
    let conn = session.conn.lock().await;
    conn.execute(
        "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,12,?3,'message',?4,1,0),(?1,?2,13,?5,'message',?6,1,0),(?1,?2,14,?7,'message',?8,1,0)",
        (
            session.workspace_id.as_str(),
            session.session_id.as_str(),
            next_event_time_us(),
            tool_call.as_str(),
            next_event_time_us(),
            tool_result.as_str(),
            next_event_time_us(),
            // A well-formed payload whose `tool_calls` is not an array: turso
            // evaluates the `json_each` argument eagerly for every scanned
            // row, so the json_valid + json_type guard chain must keep this
            // row inert instead of erroring the whole search.
            r#"{"type":"message","message":{"Assistant":{"content":null,"tool_calls":"notanarray"}}}"#,
        ),
    )
    .await
    .unwrap();
    drop(conn);
    let tool_calls = session
        .query_history(&HistoryQuery {
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: Some("toolneedle".into()),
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
    // The regression this locks: a needle with real quotes must match the
    // decoded argument string, not the escaped JSON text of the raw array.
    let quoted_argument = session
        .query_history(&HistoryQuery {
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: Some(r#""path":"/tmp/x""#.into()),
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
        "quoted argument fragment matches the per-element decoded arguments string"
    );
    let content_only = session
        .query_history(&HistoryQuery {
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: Some("contentonlymarker".into()),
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
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: Some("reasononly".into()),
            after: None,
            after_event_time: None,
            exact_seq: None,
            limit: 4,
        })
        .await
        .unwrap();
    assert!(
        reasoning.is_empty(),
        "assistant reasoning stays out of the search projection"
    );
    // A quoted reasoning fragment must also stay out; only the tool-call
    // arguments are decoded, never `reasoning`.
    let quoted_reasoning = session
        .query_history(&HistoryQuery {
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: Some(r#""quoted reasoning""#.into()),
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

    // Bug C lock (turso 0.7.2): `json_each` can yield array elements that are
    // not valid JSON at all (`tool_calls:["not-json"]`, where `json_each`
    // yields the unquoted element text `not-json`); `json_extract` on such an
    // element aborts the WHOLE query while stepping, not just that row. The
    // per-element `json_valid` guard makes a bad element contribute an empty
    // segment, so bad elements stay inert instead of failing the search.
    //
    // A row carrying such a hand-made element is itself not a decodable
    // `SessionEntry` (a string element cannot deserialize into `ToolCall`),
    // so it is observable through the scan of the other rows in the same
    // session, never as a returned row: both inserts below sit in the scan
    // set of every query in this transcript.
    let conn = session.conn.lock().await;
    conn.execute(
        "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,15,?3,'message',?4,1,0),(?1,?2,16,?5,'message',?6,1,0)",
        (
            session.workspace_id.as_str(),
            session.session_id.as_str(),
            next_event_time_us(),
            r#"{"type":"message","message":{"Assistant":{"content":null,"tool_calls":["not-json"]}}}"#,
            next_event_time_us(),
            r#"{"type":"message","message":{"Assistant":{"content":null,"tool_calls":["not-json",{"id":"call_mixed","name":"bash","arguments":"{\"command\":\"mixedneedle\"}"}]}}}"#,
        ),
    )
    .await
    .unwrap();
    drop(conn);
    // The good decodable row (seq 12) is still returned while rows 15/16 are
    // scanned: before the guard this query failed outright with a
    // malformed-JSON stepping error.
    let good_row_survives = session
        .query_history(&HistoryQuery {
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: Some("toolneedle".into()),
            after: None,
            after_event_time: None,
            exact_seq: None,
            limit: 4,
        })
        .await
        .unwrap();
    assert_eq!(
        good_row_survives
            .iter()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>(),
        vec![12],
        "malformed array elements must not sink the good row or the query"
    );
    // A needle that only exists in a malformed element contributes nothing:
    // the bad element is an empty segment, so nothing matches and nothing
    // errors (the mixed row's good element does not carry this text).
    let bad_element_only = session
        .query_history(&HistoryQuery {
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: Some("not-json".into()),
            after: None,
            after_event_time: None,
            exact_seq: None,
            limit: 4,
        })
        .await
        .unwrap();
    assert!(
        bad_element_only.is_empty(),
        "a malformed element contributes no searchable text"
    );
    // Positive proof that the mixed row's good element still decodes into the
    // projection: the needle matches that row (a hand-made payload, so the
    // match surfaces as the ordinary decode error — not as the query failing
    // while stepping, which is what it did before the guard).
    let mixed_match = session
        .query_history(&HistoryQuery {
            workspace_id: Some(session.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            query: Some("mixedneedle".into()),
            after: None,
            after_event_time: None,
            exact_seq: None,
            limit: 4,
        })
        .await
        .unwrap_err();
    assert!(
        mixed_match.contains("cannot decode"),
        "the mixed row must match through its decoded good element, got: {mixed_match}"
    );
}

/// Append semantics keep every superseded physical version of a
/// `(workspace, session, seq)`. Selection must return ONE logical entry — the
/// newest version — so paging can neither repeat nor skip an entry at a page
/// boundary, whatever the version count.
#[tokio::test]
async fn history_query_pages_logical_entries_across_superseded_versions() {
    async fn page_seqs(session: &SqliteSession, limit: usize) -> Vec<i64> {
        let mut arguments_after: Option<(String, String, i64)> = None;
        let mut seen = Vec::new();
        let mut pages = 0;
        loop {
            pages += 1;
            assert!(pages <= 12, "paging must terminate");
            let page = session
                .query_history(&HistoryQuery {
                    workspace_id: Some(session.workspace_id.clone()),
                    session_id: Some(session.session_id.clone()),
                    query: None,
                    after: arguments_after.clone(),
                    after_event_time: None,
                    exact_seq: None,
                    limit,
                })
                .await
                .unwrap();
            let Some(last) = page.last() else {
                break;
            };
            for entry in &page {
                seen.push(entry.seq);
            }
            if page.len() < limit {
                break;
            }
            arguments_after = Some((last.workspace_id.clone(), last.session_id.clone(), last.seq));
        }
        seen
    }

    let (_dir, session, _sid) = fresh_session().await;
    // Six logical entries, each written twice: the second write is the winner.
    {
        let conn = session.conn.lock().await;
        for seq in 0..6i64 {
            for version in 0..2u8 {
                let payload = serde_json::to_string(&SessionEntry::Notice {
                    text: format!("entry {seq} v{version}"),
                })
                .unwrap();
                conn.execute(
                    "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,?3,?4,'notice',?5,1,0)",
                    (
                        session.workspace_id.as_str(),
                        session.session_id.as_str(),
                        seq,
                        next_event_time_us(),
                        payload,
                    ),
                )
                .await
                .unwrap();
            }
        }
    }
    let expected = vec![5i64, 4, 3, 2, 1, 0];
    assert_eq!(
        page_seqs(&session, 4).await,
        expected,
        "one page boundary splits the entries, and each appears exactly once"
    );
    assert_eq!(
        page_seqs(&session, 1).await,
        expected,
        "a one-entry page still never repeats or skips a logical entry"
    );
}

/// A background completion's `output` AND its `label` are searchable through
/// the SQL projection, exactly like `history::searchable_content` — the child's
/// final receipt is the only copy of that text in the parent transcript, so a
/// search that missed it made the conclusion uncitable. A compaction summary
/// stays out (the entries it summarizes remain individually searchable).
#[tokio::test]
async fn history_query_finds_background_completion_output_and_label() {
    async fn seqs(session: &SqliteSession, query: &str) -> Vec<i64> {
        session
            .query_history(&HistoryQuery {
                workspace_id: Some(session.workspace_id.clone()),
                session_id: Some(session.session_id.clone()),
                query: Some(query.to_owned()),
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap()
            .iter()
            .map(|entry| entry.seq)
            .collect()
    }
    let (_dir, session, _sid) = fresh_session().await;
    session
        .append(&[
            SessionEntry::BackgroundCompletion {
                archived_only: false,
                id: 1,
                output: "child receipt: fixed in history.rs".into(),
                label: Some("review the diff".into()),
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: None,
                cancellation_source: None,
            },
            SessionEntry::Compaction {
                summary: "summarized-conclusion".into(),
                retained: vec![],
                current_prompt_at: None,
                no_current_prompt: true,
            },
        ])
        .await
        .unwrap();
    assert_eq!(seqs(&session, "child receipt").await, vec![0]);
    assert_eq!(
        seqs(&session, "review the diff").await,
        vec![0],
        "the label is part of the searchable projection"
    );
    assert!(
        seqs(&session, "summarized-conclusion").await.is_empty(),
        "a compaction summary stays out of the search projection"
    );
}

/// The search projection must join the assistant text and the first tool
/// call with a newline, exactly like `history::searchable_content`
/// (content + newline + name + newline + arguments). Content `foo` plus tool
/// name `bar` therefore matches `foo\nbar` and must never match the glued
/// `foobar`. A contentless tool call keeps its leading newline followed by
/// name and raw arguments searchable.
#[tokio::test]
async fn history_query_separates_assistant_content_from_tool_call_name() {
    async fn seqs(session: &SqliteSession, query: &str) -> Vec<i64> {
        session
            .query_history(&HistoryQuery {
                workspace_id: Some(session.workspace_id.clone()),
                session_id: Some(session.session_id.clone()),
                query: Some(query.to_owned()),
                after: None,
                after_event_time: None,
                exact_seq: None,
                limit: 4,
            })
            .await
            .unwrap()
            .iter()
            .map(|entry| entry.seq)
            .collect()
    }
    let (_dir, session, _sid) = fresh_session().await;
    session
        .append(&[
            Message::Assistant(AssistantMessage {
                content: Some("foo".into()),
                tool_calls: vec![crate::agent::ToolCall {
                    id: "call_bar".into(),
                    name: "bar".into(),
                    arguments: r#"{"path":"barargs"}"#.into(),
                }],
                reasoning: None,
            })
            .into(),
            Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![crate::agent::ToolCall {
                    id: "call_baz".into(),
                    name: "baz".into(),
                    arguments: r#"{"path":"bazargs"}"#.into(),
                }],
                reasoning: None,
            })
            .into(),
        ])
        .await
        .unwrap();
    assert!(
        seqs(&session, "foobar").await.is_empty(),
        "content and the first tool name must not be glued together without a separator"
    );
    assert_eq!(
        seqs(&session, "foo\nbar").await,
        vec![0],
        "content and the first tool name must be newline-separated"
    );
    assert_eq!(
        seqs(&session, "bar\n{\"path\"").await,
        vec![0],
        "the tool name and its raw arguments must be newline-separated"
    );
    assert_eq!(
        seqs(&session, "foo\nbar\n{\"path\":\"barargs\"}").await,
        vec![0],
        "the projection is content + newline + name + newline + arguments"
    );
    assert_eq!(
        seqs(&session, "foo").await,
        vec![0],
        "the turn's content stays searchable on its own"
    );
    assert_eq!(
        seqs(&session, "bar").await,
        vec![0],
        "the turn's tool name stays searchable on its own"
    );
    assert_eq!(
        seqs(&session, "baz").await,
        vec![1],
        "a contentless tool call stays searchable by name"
    );
    assert_eq!(
        seqs(&session, "bazargs").await,
        vec![1],
        "a contentless tool call stays searchable by raw arguments"
    );
    assert_eq!(
        seqs(&session, "\nbaz").await,
        vec![1],
        "a contentless tool call keeps the leading newline of its projection"
    );
    assert_eq!(
        seqs(&session, "\nbaz\n{\"path\":\"bazargs\"}").await,
        vec![1],
        "the contentless projection is newline + name + newline + arguments"
    );
}

#[tokio::test]
async fn retry_different_payload_rejected_as_conflict() {
    let (_dir, session, _sid) = fresh_session().await;
    let old_entry: SessionEntry = Message::User {
        content: "old_content".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into();
    let new_entry: SessionEntry = Message::User {
        content: "new_content".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into();

    session
        .append(std::slice::from_ref(&old_entry))
        .await
        .unwrap();
    // Retry same seq 0 with a different payload → conflict error.
    *session.next_seq.lock().unwrap() = 0;
    let err = session
        .append(std::slice::from_ref(&new_entry))
        .await
        .unwrap_err();
    assert!(err.contains("concurrent write conflict"), "got: {err}");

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
async fn append_failed_mid_statement_commits_nothing() {
    let (_dir, session, _sid) = fresh_session().await;

    // Force a mid-statement constraint failure on a LATER row of the
    // batch: a UNIQUE index on payload makes the fourth row collide with
    // the third, aborting the single multi-row INSERT after the first
    // three rows would otherwise have been written. Statement atomicity
    // must leave the earlier rows of the same append absent.
    let conn = session.conn.lock().await;
    conn.execute(
        "CREATE UNIQUE INDEX idx_payload_uniq ON session_entries(payload)",
        (),
    )
    .await
    .unwrap();
    drop(conn);

    let batch = [
        Message::User {
            content: "first ok".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "second ok".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "third ok".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        // Same payload as the third row → UNIQUE violation on the last row.
        Message::User {
            content: "third ok".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    let err = session.append(&batch).await.unwrap_err();
    assert!(
        err.contains("cannot append"),
        "mid-statement failure surfaces as an append error: {err}"
    );

    // Atomicity: the earlier rows of the same append are absent too.
    let loaded = session.load().await.unwrap();
    assert!(
        loaded.is_empty(),
        "failed append must not commit earlier rows of the same batch"
    );
    assert_eq!(
        *session.next_seq.lock().unwrap(),
        0,
        "cursor must not advance when the append fails"
    );
}

#[tokio::test]
async fn append_stored_event_times_are_strictly_monotonic() {
    let (_dir, session, _sid) = fresh_session().await;
    let entries = test_entries();

    // Two appends with distinct event times. `next_event_time_us` is
    // strictly monotonic per process, so every row of the second append
    // must be STORED with a strictly larger event_time_us than every row
    // of the first — asserted with a raw query, since the loader's dedup
    // could mask timestamp ordering.
    session.append(&entries[..2]).await.unwrap();
    session.append(&entries[2..4]).await.unwrap();

    let conn = session.conn.lock().await;
    let mut rows = conn
        .query(
            "SELECT seq, event_time_us FROM session_entries \
             WHERE workspace_id = ?1 AND session_id = ?2 \
             ORDER BY seq ASC",
            (session.workspace_id.as_str(), session.session_id.as_str()),
        )
        .await
        .unwrap();
    let mut times = Vec::new();
    while let Some(row) = rows.next().await.unwrap() {
        times.push(
            row.get_value(1)
                .unwrap()
                .as_integer()
                .copied()
                .expect("event_time_us is an integer"),
        );
    }
    drop(conn);

    assert_eq!(times.len(), 4, "two appends × two rows");
    assert!(times[0] < times[1], "within-append times advance");
    assert!(times[2] < times[3], "within-append times advance");
    assert!(
        times[2] > times[1],
        "second append's stored event_time_us must be strictly larger than the first's"
    );
}

#[tokio::test]
async fn append_detects_concurrent_writer() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-conflict-{}", crate::session::new_id());
    let p = path.to_str().unwrap();
    let entries = test_entries();

    // Writer A: writes seqs 0..2.
    let writer_a = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    writer_a.append(&entries[..2]).await.unwrap();
    assert_eq!(*writer_a.next_seq.lock().unwrap(), 2);
    // A metadata snapshot row (any writer path — create_meta/touch/
    // set_title/set_pinned/backfill — stamps the writer identity), so the
    // conflict error below can name the latest snapshot writer.
    writer_a
        .create_meta(&sid, Some("m"), None, None, None, None)
        .await
        .unwrap();
    drop(writer_a);

    // Writer A2: a second concurrent writer (fresh connect, as a TUI + Web
    // pair or a second process would do) appends seqs 2..4.
    let writer_a2 = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    writer_a2.append(&entries[2..4]).await.unwrap();
    assert_eq!(*writer_a2.next_seq.lock().unwrap(), 4);
    drop(writer_a2);

    // Writer B holds a stale next_seq (=2, from before A2's write) and
    // appends DIFFERENT content for seqs 2..4 → must be a conflict.
    let writer_b = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    *writer_b.next_seq.lock().unwrap() = 2;
    let foreign: Vec<SessionEntry> = vec![
        Message::User {
            content: "b-writer divergent 2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "b-writer divergent 3".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    let err = writer_b.append(&foreign).await.unwrap_err();
    assert!(err.contains("concurrent write conflict"), "got: {err}");
    assert!(err.contains(&sid), "error must name the session: {err}");
    assert!(
        err.contains("max seq") && err.contains("expected to start"),
        "error must report both the DB max seq and this writer's start seq: {err}"
    );
    assert!(
        err.contains("latest metadata writer") && err.contains(process_identity()),
        "conflict message must name the latest snapshot writer: {err}"
    );

    // The rejected attempt wrote nothing (detection happens before any
    // INSERT), so the DB is untouched.
    let loaded = writer_b.load().await.unwrap();
    assert_eq!(loaded.len(), 4, "rejected attempt must not write rows");

    // Idempotent retry: writer B re-appends A2's EXACT seqs 2..4 → Ok
    // (folded as its own earlier commit), no duplicate rows.
    *writer_b.next_seq.lock().unwrap() = 2;
    writer_b.append(&entries[2..4]).await.unwrap();
    assert_eq!(
        *writer_b.next_seq.lock().unwrap(),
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
    let (_dir, session, _sid) = fresh_session().await;
    let entries = test_entries();

    session.append(&entries[..2]).await.unwrap();
    assert_eq!(*session.next_seq.lock().unwrap(), 2);
    // Retry with the cursor the caller still holds after the (errored)
    // first attempt: same seqs, same payloads.
    *session.next_seq.lock().unwrap() = 0;
    session.append(&entries[..2]).await.unwrap();
    assert_eq!(
        *session.next_seq.lock().unwrap(),
        2,
        "idempotent retry keeps the cursor"
    );

    let loaded = session.load().await.unwrap();
    assert_eq!(loaded.len(), 2, "idempotent retry must fold, not duplicate");
    for (got, want) in loaded.iter().zip(entries[..2].iter()) {
        assert_eq!(got, want, "content mismatch after idempotent retry");
    }
}

#[tokio::test]
async fn append_partial_overlap_resumes_remainder() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-partial-{}", crate::session::new_id());
    let p = path.to_str().unwrap();
    let entries = test_entries();

    // Writer A: seqs 0..2.
    let writer_a = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    writer_a.append(&entries[..2]).await.unwrap();
    drop(writer_a);

    // The "first chunk" of writer B's slice: seqs 2..4 committed by
    // another connection (same content B will retry).
    let writer_b = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    *writer_b.next_seq.lock().unwrap() = 2;
    writer_b.append(&entries[2..4]).await.unwrap();
    assert_eq!(*writer_b.next_seq.lock().unwrap(), 4);
    // Simulate the error: B still holds the pre-append cursor.
    *writer_b.next_seq.lock().unwrap() = 2;

    // Retry the full 4-entry slice: overlap [2,4) matches, remainder
    // [4,6) is inserted at seqs 4,5.
    writer_b.append(&entries[2..6]).await.unwrap();
    assert_eq!(
        *writer_b.next_seq.lock().unwrap(),
        6,
        "cursor advances past the remainder"
    );

    let loaded = writer_b.load().await.unwrap();
    assert_eq!(loaded.len(), 6, "prefix folded + remainder inserted");
    for (got, want) in loaded.iter().zip(entries[..6].iter()) {
        assert_eq!(got, want, "content mismatch after partial-overlap retry");
    }
}

#[tokio::test]
async fn append_full_overlap_returns_actual_committed_locations() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-fullov-{}", crate::session::new_id());
    let p = path.to_str().unwrap();
    let entries: Vec<SessionEntry> = vec![
        Message::User {
            content: "first".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "second".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];

    // Writer A commits seqs 0..2 and keeps its exact locations.
    let writer_a = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    let locs_a = writer_a.append_located(&entries).await.unwrap();
    assert_eq!(locs_a.len(), 2);
    drop(writer_a);

    // Writer B connects AFTER the commit (cursor 2), then rewinds to 0 to
    // simulate a committed-then-errored append whose retry re-uses the
    // same seq range.
    let writer_b = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    *writer_b.next_seq.lock().unwrap() = 0;
    let locs_b = writer_b.append_located(&entries).await.unwrap();

    // The idempotent-retry locations must be the ACTUAL committed physical
    // rows — identical to A's (same seq, same event_time_us, same payload
    // hash) — never freshly generated keys.
    assert_eq!(locs_a, locs_b, "retry must return the committed rows");

    // Every returned location resolves through read_field with a receipt.
    for (i, loc) in locs_b.iter().enumerate() {
        let content = &["first", "second"][i];
        let receipt = crate::output_receipt::issue_legacy_for_test(
            loc,
            crate::output_receipt::FieldId::UserContent,
            content.len(),
        );
        let verified = crate::output_receipt::verify_legacy_for_test(&receipt).unwrap();
        let bytes = writer_b.read_field(&verified).await.unwrap();
        assert_eq!(bytes, content.as_bytes(), "location must resolve");
    }
}

#[tokio::test]
async fn append_partial_overlap_returns_actual_locations() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-partov-{}", crate::session::new_id());
    let p = path.to_str().unwrap();
    let entries: Vec<SessionEntry> = vec![
        Message::User {
            content: "a".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "b".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "c".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "d".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];

    // A commits seqs 0..2.
    let writer_a = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    writer_a.append_located(&entries[..2]).await.unwrap();
    drop(writer_a);

    // B (cursor 2) commits seqs 2..4, then rewinds to 2 and retries the
    // full 2..6 slice: prefix [2,4) matches, suffix [4,6) is inserted.
    let writer_b = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    let locs_first = writer_b.append_located(&entries[2..4]).await.unwrap();
    *writer_b.next_seq.lock().unwrap() = 2;
    let mut more: Vec<SessionEntry> = entries[2..].to_vec();
    more.push(
        Message::User {
            content: "e".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    );
    let locs_retry = writer_b.append_located(&more).await.unwrap();
    assert_eq!(locs_retry.len(), 3);

    // Prefix (seqs 2,3): the ACTUAL committed rows — identical to B's own
    // first commit's locations (same event_time_us and hash).
    assert_eq!(
        &locs_retry[..2],
        &locs_first[..],
        "accepted prefix must re-read the actual committed rows"
    );
    // Suffix (seqs 4,5): the exact inserted rows — contiguous seqs with
    // resolvable locations.
    for (i, loc) in locs_retry.iter().enumerate().skip(2) {
        let crate::session_store::LocatedKey::Sqlite { seq, event_time_us } = loc.key else {
            panic!("sqlite location");
        };
        assert_eq!(seq, 4 + i as i64 - 2, "suffix seqs continue from db_max+1");
        assert!(event_time_us > 0);
    }
    // A's earlier rows are untouched.
    let loaded = writer_b.load().await.unwrap();
    assert_eq!(loaded.len(), 5);
    // Every returned location resolves through read_field.
    let contents = ["c", "d", "e"];
    for (i, loc) in locs_retry.iter().enumerate() {
        let receipt = crate::output_receipt::issue_legacy_for_test(
            loc,
            crate::output_receipt::FieldId::UserContent,
            contents[i].len(),
        );
        let verified = crate::output_receipt::verify_legacy_for_test(&receipt).unwrap();
        let bytes = writer_b.read_field(&verified).await.unwrap();
        assert_eq!(bytes, contents[i].as_bytes(), "location must resolve");
    }
}

/// The schema enforces the session-id length bound (schema maxLength), so
/// an over-long session id cannot be persisted even if it slipped past the
/// name validators.
#[tokio::test]
async fn schema_rejects_overlong_session_id() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let too_long = "x".repeat(crate::session_store::MAX_SESSION_ID_LEN + 1);
    let sid = format!("test-sql-{too_long}");
    let session = SqliteSession::connect(path.to_str().unwrap(), &wid, &sid)
        .await
        .expect("connect (the CHECK fires on insert, not connect)");
    let entry = Message::User {
        content: "hi".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into();
    let err = session
        .append(std::slice::from_ref(&entry))
        .await
        .unwrap_err();
    assert!(
        err.contains("CHECK") || err.contains("constraint"),
        "schema must reject the over-long session id: {err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn racing_writers_one_wins_one_conflicts() {
    // Two stores bound to the SAME session on the SAME database file, both
    // with cursor 0, append DIFFERENT entries concurrently. The
    // BEGIN IMMEDIATE transaction serializes the whole
    // max-seq-check + overlap-validation + insert window, so exactly one
    // writer commits and the other observes the committed rows and fails
    // with a `concurrent write conflict` — the two writes can never
    // interleave into a mixed log.
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-race-{}", crate::session::new_id());
    let p = path.to_str().unwrap();
    let writer_a = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    let writer_b = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    let entry_a = Message::User {
        content: "writer A".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into();
    let entry_b = Message::User {
        content: "writer B".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into();

    let ra = tokio::spawn(async move {
        writer_a
            .append_located(std::slice::from_ref(&entry_a))
            .await
    });
    let rb = tokio::spawn(async move {
        writer_b
            .append_located(std::slice::from_ref(&entry_b))
            .await
    });
    let (ra, rb) = tokio::join!(ra, rb);
    let (ra, rb) = (ra.expect("writer A task"), rb.expect("writer B task"));

    let (winner, loser) = match (ra, rb) {
        (Ok(_), Err(loser)) => (0, loser),
        (Err(loser), Ok(_)) => (1, loser),
        other => panic!("exactly one writer must win, got {other:?}"),
    };
    assert!(
        loser.contains("concurrent write conflict"),
        "the loser must fail closed with a conflict, got: {loser}"
    );

    // The final log holds exactly the winner's entry — never a mix.
    let winner_side = if winner == 0 { "writer A" } else { "writer B" };
    let check = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    let loaded = check.load().await.unwrap();
    assert_eq!(loaded.len(), 1, "exactly one writer's rows");
    assert!(
        matches!(
            &loaded[0],
            SessionEntry::Message {
                message: Message::User { content, .. }
            } if content == winner_side
        ),
        "the log must hold the winner's entry, got {:?}",
        loaded[0]
    );
}

/// The located loader must hash the EXACT raw stored payload bytes (the
/// same bytes `read_field` re-hashes), not a re-serialization of the
/// deserialized entry: a whitespace/key-order variant stored in the DB
/// must still produce a receipt that resolves.
#[tokio::test]
async fn load_located_hashes_exact_raw_payload_bytes() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-rawhash-{}", crate::session::new_id());
    let p = path.to_str().unwrap();

    // Create the schema first (SqliteSession::connect), then insert a row
    // whose raw payload is a KEY-ORDER + WHITESPACE variant of the
    // canonical serialization (serde with preserve_order emits
    // {"content":..,"images":..}).
    let first = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    drop(first);
    // `Message` is an externally-tagged enum (`{"User":{...}}`, PascalCase
    // variant names) inside an internally-tagged `SessionEntry`
    // (`{"type":"message","message":{...}}`). This variant reorders every
    // key and adds whitespace — same entry, different raw bytes.
    let raw =
        r#"{ "message": { "User": { "images": [ ], "content": "variant" } }, "type": "message" }"#;
    let db = turso::Builder::new_local(p).build().await.unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO session_entries \
         (workspace_id, session_id, seq, event_time_us, entry_kind, payload, schema_version, is_error) \
         VALUES (?1, ?2, 0, 1700000000000000, 'message', ?3, 1, 0)",
        (wid.as_str(), sid.as_str(), raw),
    )
    .await
    .unwrap();
    drop(conn);
    drop(db);

    let session = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    let located = session.load_located().await.unwrap();
    assert_eq!(located.len(), 1);
    let (loc, entry) = &located[0];
    assert!(matches!(
        entry,
        SessionEntry::Message {
            message: Message::User { content, .. }
        } if content == "variant"
    ));
    // The hash must be the hash of the RAW stored payload.
    assert_eq!(
        loc.entry_hash,
        crate::session_store::entry_payload_hash(raw),
        "loader must hash the exact raw stored payload"
    );
    // A receipt issued against that location resolves through read_field
    // (under the old re-serialization hashing it would fail integrity).
    let receipt = crate::output_receipt::issue_legacy_for_test(
        loc,
        crate::output_receipt::FieldId::UserContent,
        "variant".len(),
    );
    let verified = crate::output_receipt::verify_legacy_for_test(&receipt).unwrap();
    let bytes = session.read_field(&verified).await.unwrap();
    assert_eq!(bytes, b"variant");
}

#[tokio::test]
async fn toctou_sync_next_seq_from_load() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-toctou-{}", crate::session::new_id());
    let p = path.to_str().unwrap();
    let entries = test_entries();

    // Writer A: write seq 0..2.
    let writer_a = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    writer_a.append(&entries[..3]).await.unwrap();
    drop(writer_a);

    // Writer B: connect (reads max_seq=2, sets next_seq=3).
    let writer_b = SqliteSession::connect(p, &wid, &sid).await.unwrap();

    // Simulate concurrent writer A' appending seq 3..4 between connect and load.
    let writer_a2 = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    writer_a2.append(&entries[3..5]).await.unwrap();
    drop(writer_a2);

    // Now writer B loads — gets 5 entries (0..4) even though its next_seq
    // is still 3 (stale from connect). This is the TOCTOU re-read.
    let loaded = writer_b.load_with_seq().await.unwrap();
    assert_eq!(loaded.len(), 5, "writer B sees all 5 entries");

    // Sync next_seq from the loaded snapshot (what the importer does
    // after TOCTOU check). Next seq should be 5.
    writer_b
        .advance_next_seq_from_snapshot_len(loaded.len())
        .unwrap();
    assert_eq!(*writer_b.next_seq.lock().unwrap(), 5);

    // Now append 2 more entries; they should get seq 5..6, not overlap.
    writer_b.append(&entries[5..7]).await.unwrap();
    let all = writer_b.load().await.unwrap();
    assert_eq!(all.len(), 7, "all 7 entries present, no overlap");
    for (got, want) in all.iter().zip(entries[..7].iter()) {
        assert_eq!(got, want, "content mismatch after TOCTOU-safe append");
    }
}

// ----------------------------------------------------------------------
// compaction-segment paging
// ----------------------------------------------------------------------

#[tokio::test]
async fn load_head_and_load_older_segmented() {
    let (_dir, session, _sid) = fresh_session().await;

    let early: Vec<SessionEntry> = vec![
        Message::User {
            content: "early 1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "early 2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    let comp1 = SessionEntry::Compaction {
        summary: "compaction 1".into(),
        retained: vec![Message::User {
            content: "retained 1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }],
        current_prompt_at: None,
        no_current_prompt: false,
    };
    let middle: Vec<SessionEntry> = vec![
        Message::User {
            content: "middle 1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "middle 2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    let comp2 = SessionEntry::Compaction {
        summary: "compaction 2".into(),
        retained: vec![Message::User {
            content: "retained 2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }],
        current_prompt_at: None,
        no_current_prompt: false,
    };
    let latest: Vec<SessionEntry> = vec![
        Message::User {
            content: "latest 1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "latest 2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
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
        "head must contain comp2 + latest"
    );
    assert_eq!(head[0], comp2, "head opens with the last compaction");
    for (got, want) in head.iter().skip(1).zip(latest.iter()) {
        assert_eq!(got, want, "head tail mismatch");
    }

    // Middle segment: load_older(comp2_seq, None) = [comp1, comp2) =
    // comp1 + middle, cursor = comp1_seq.
    let (seg, cursor) = session.load_older(comp2_seq, None).await.unwrap();
    assert_eq!(cursor, Some(comp1_seq), "middle segment cursor");
    assert_eq!(seg.len(), 1 + middle.len(), "middle segment contents");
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

    // Exactly-once coverage across the chain.
    let total: usize = head.len() + seg.len() + oldest.len();
    assert_eq!(total, all.len(), "segments must cover the whole session");
}

/// Backend side of the `GET /history` initial-render fix: the head
/// segment is `[last_comp, ∞)`, and `SessionStore::load_head_page`
/// loads it as `load_older(HEAD_OPEN_SENTINEL /* i64::MAX */, limit)`
/// (see `session_store.rs`). The bounded head page must never strand the
/// truncated part of the head segment — the returned cursor feeds
/// straight back into `load_older` and the whole chain covers every
/// entry exactly once.
#[tokio::test]
async fn load_older_head_open_sentinel_pages_without_losing_segments() {
    let user = |i: u32| SessionEntry::Message {
        message: Message::User {
            content: format!("m{i}"),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    };
    let comp = |summary: &str| SessionEntry::Compaction {
        summary: summary.into(),
        retained: vec![],
        current_prompt_at: None,
        no_current_prompt: false,
    };

    // ---- No compaction: the whole session is one head segment. With no
    // limit the whole session comes back with a None cursor (nothing
    // older to page)...
    let (_dir, session, _sid) = fresh_session().await;
    let plain = vec![user(1), user(2), user(3)];
    session.append(&plain).await.unwrap();
    let (page, cursor) = session.load_older(i64::MAX, None).await.unwrap();
    assert_eq!(page, plain, "no-compaction session returned whole");
    assert_eq!(cursor, None, "no compaction → no older cursor");
    // ...and a bounded page still pages through the rest of the session
    // (nothing is stranded).
    let (page, cursor) = session.load_older(i64::MAX, Some(2)).await.unwrap();
    assert_eq!(page, vec![user(2), user(3)], "newest limit entries");
    assert_eq!(cursor, Some(1), "cursor = oldest seq of the page");
    let (rest, cursor) = session.load_older(cursor.unwrap(), Some(2)).await.unwrap();
    assert_eq!(rest, vec![user(1)], "remaining entry reachable");
    assert_eq!(cursor, None, "seq 0 page → nothing older");

    // ---- Compaction with head ≤ limit: whole head segment + cursor =
    // the opening compaction's seq.
    // seqs: 0,1 early; 2 comp1; 3,4 middle; 5 comp2; 6,7 latest.
    let (_dir, session_b, _sid) = fresh_session().await;
    let mut all = vec![user(1), user(2)];
    all.push(comp("c1"));
    all.extend([user(3), user(4)]);
    all.push(comp("c2"));
    all.extend([user(5), user(6)]);
    session_b.append(&all).await.unwrap();
    let (page, cursor) = session_b.load_older(i64::MAX, Some(3)).await.unwrap();
    assert_eq!(
        page,
        vec![comp("c2"), user(5), user(6)],
        "head ≤ limit → whole head segment"
    );
    assert_eq!(cursor, Some(5), "cursor = opening compaction seq");

    // ---- Compaction with head > limit: newest `limit` entries, cursor =
    // oldest seq of the page; paging back with that cursor reaches the
    // cut-off part, then crosses compaction boundaries — every entry is
    // covered exactly once.
    // seqs: 0,1 early; 2 comp1; 3,4 middle; 5 comp2; 6..9 latest.
    let (_dir, session_c, _sid) = fresh_session().await;
    let mut all = vec![user(1), user(2)];
    all.push(comp("c1"));
    all.extend([user(3), user(4)]);
    all.push(comp("c2"));
    all.extend([user(5), user(6), user(7), user(8)]);
    session_c.append(&all).await.unwrap();

    let mut paged: Vec<SessionEntry> = Vec::new();
    let mut cursor: Option<i64> = Some(i64::MAX); // head open sentinel
    loop {
        let (entries, next) = match cursor {
            Some(i64::MAX) => session_c.load_older(i64::MAX, Some(2)).await.unwrap(),
            Some(before) => session_c.load_older(before, Some(2)).await.unwrap(),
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
    let (page, cursor) = session_c.load_older(i64::MAX, Some(2)).await.unwrap();
    assert_eq!(page, vec![user(7), user(8)], "newest 2 of head");
    let (next, _) = session_c
        .load_older(cursor.unwrap(), Some(2))
        .await
        .unwrap();
    assert_eq!(
        next,
        vec![user(5), user(6)],
        "cut-off head part reachable via cursor"
    );
}

/// Major B: limited `load_older` pages must be sized on DISTINCT seqs,
/// not physical rows. Same-seq duplicate rows (retried writes with newer
/// event_times) previously consumed `LIMIT` slots before the Rust-side
/// dedup, so pages could come back smaller than `limit` and the cursor
/// chain could skip or repeat entries. With the SQL-side dedup
/// (`MAX(event_time_us)` per seq) before `LIMIT`, each page holds exactly
/// `limit` distinct entries and the chain pages through every seq exactly
/// once.
#[tokio::test]
async fn load_older_limited_pages_dedup_before_limit() {
    let (_dir, session, _sid) = fresh_session().await;

    let user = |i: u32| SessionEntry::Message {
        message: Message::User {
            content: format!("m{i}"),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    };
    let comp = |summary: &str| SessionEntry::Compaction {
        summary: summary.into(),
        retained: vec![],
        current_prompt_at: None,
        no_current_prompt: false,
    };

    // seqs: 0,1 early; 2 comp1; 3..7 latest (comp1_seq = 2).
    let mut all = vec![user(1), user(2)];
    all.push(comp("c1"));
    all.extend([user(3), user(4), user(5), user(6), user(7)]);
    session.append(&all).await.unwrap();

    // Retried writes: extra physical rows for seqs 6 and 7 with strictly
    // newer event_times (identical payloads — exactly what a
    // committed-then-retried append produces). 8 distinct seqs, 10
    // physical rows.
    let conn = session.conn.lock().await;
    for seq in [6i64, 7i64] {
        let entry = user(seq as u32);
        conn.execute(
            "INSERT INTO session_entries \
             (workspace_id, session_id, seq, event_time_us, entry_kind, payload, \
              schema_version, is_error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 0)",
            (
                session.workspace_id.as_str(),
                session.session_id.as_str(),
                seq,
                next_event_time_us(),
                entry_kind(&entry),
                serde_json::to_string(&entry).unwrap(),
            ),
        )
        .await
        .unwrap();
    }
    drop(conn);

    // Page 1 (head open sentinel, limit 2): newest 2 DISTINCT seqs = 7,6
    // — one entry each, the duplicate physical rows must NOT consume
    // limit slots.
    let (page1, cursor1) = session.load_older(i64::MAX, Some(2)).await.unwrap();
    assert_eq!(page1, vec![user(6), user(7)], "page 1 = newest 2 distinct");
    assert_eq!(cursor1, Some(6), "cursor = oldest seq of page 1");

    // Page 2: [2,6) — seqs 5,4.
    let (page2, cursor2) = session.load_older(cursor1.unwrap(), Some(2)).await.unwrap();
    assert_eq!(page2, vec![user(4), user(5)], "page 2 = next 2 distinct");
    assert_eq!(cursor2, Some(4));

    // Page 3: [2,4) — seqs 3,2; the page reaches the segment's opening
    // compaction row (seq 2 = prev_comp), cursor stays Some(2).
    let (page3, cursor3) = session.load_older(cursor2.unwrap(), Some(2)).await.unwrap();
    assert_eq!(page3, vec![comp("c1"), user(3)], "page 3 crosses to comp");
    assert_eq!(cursor3, Some(2));

    // Page 4 (oldest segment [0,2)): seqs 1,0, cursor None.
    let (page4, cursor4) = session.load_older(cursor3.unwrap(), Some(2)).await.unwrap();
    assert_eq!(page4, vec![user(1), user(2)], "page 4 = oldest segment");
    assert_eq!(cursor4, None, "cursor None at the true start");

    // Exactly-once coverage across the paged chain (multiset style).
    let mut paged: Vec<SessionEntry> = Vec::new();
    paged.extend(page1);
    paged.extend(page2);
    paged.extend(page3);
    paged.extend(page4);
    assert_eq!(
        paged.len(),
        all.len(),
        "paged chain must not lose or duplicate entries"
    );
    for want in &all {
        assert!(paged.contains(want), "paged chain missing entry: {want:?}");
    }

    // Same guarantee without a compaction (whole session is one head
    // segment): dup rows on seqs 4,5; limit 2 pages of the oldest branch.
    let (_dir, session_b, _sid) = fresh_session().await;
    let plain: Vec<SessionEntry> = (0..6).map(user).collect();
    session_b.append(&plain).await.unwrap();
    let conn = session_b.conn.lock().await;
    for seq in [4i64, 5i64] {
        let entry = user(seq as u32);
        conn.execute(
            "INSERT INTO session_entries \
             (workspace_id, session_id, seq, event_time_us, entry_kind, payload, \
              schema_version, is_error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 0)",
            (
                session_b.workspace_id.as_str(),
                session_b.session_id.as_str(),
                seq,
                next_event_time_us(),
                entry_kind(&entry),
                serde_json::to_string(&entry).unwrap(),
            ),
        )
        .await
        .unwrap();
    }
    drop(conn);

    let (page, cursor) = session_b.load_older(i64::MAX, Some(2)).await.unwrap();
    assert_eq!(
        page,
        vec![user(4), user(5)],
        "oldest branch: newest 2 distinct"
    );
    assert_eq!(cursor, Some(4));
    let (page, cursor) = session_b
        .load_older(cursor.unwrap(), Some(2))
        .await
        .unwrap();
    assert_eq!(page, vec![user(2), user(3)]);
    assert_eq!(cursor, Some(2));
    let (page, cursor) = session_b
        .load_older(cursor.unwrap(), Some(2))
        .await
        .unwrap();
    assert_eq!(page, vec![user(0), user(1)]);
    assert_eq!(cursor, None);
}

#[tokio::test]
async fn load_older_pages_within_segment() {
    let (_dir, session, _sid) = fresh_session().await;

    let early: Vec<SessionEntry> = vec![
        Message::User {
            content: "early 1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "early 2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    let comp1 = SessionEntry::Compaction {
        summary: "compaction 1".into(),
        retained: vec![],
        current_prompt_at: None,
        no_current_prompt: false,
    };
    // 7 middle entries: enough that one segment needs several 2-entry pages.
    let middle: Vec<SessionEntry> = (0..7)
        .map(|i| {
            Message::User {
                content: format!("middle {i}"),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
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
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "latest 2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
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

    // Page 1 of the middle segment [2,10): the 2 entries closest to comp2
    // (tail) = seqs 9,8 → ascending [middle 5, middle 6]; cursor = 8.
    let (page1, cursor1) = session.load_older(comp2_seq, Some(2)).await.unwrap();
    assert_eq!(page1, vec![middle[5].clone(), middle[6].clone()]);
    assert_eq!(cursor1, Some(8));

    // Page 2: [2,8) tail = seqs 7,6 → [middle 3, middle 4]; cursor 6.
    let (page2, cursor2) = session.load_older(cursor1.unwrap(), Some(2)).await.unwrap();
    assert_eq!(page2, vec![middle[3].clone(), middle[4].clone()]);
    assert_eq!(cursor2, Some(6));

    // Page 3: [2,6) tail = seqs 5,4 → [middle 1, middle 2]; cursor 4.
    let (page3, cursor3) = session.load_older(cursor2.unwrap(), Some(2)).await.unwrap();
    assert_eq!(page3, vec![middle[1].clone(), middle[2].clone()]);
    assert_eq!(cursor3, Some(4));

    // Page 4: [2,4) = seqs 3,2 → [comp1, middle 0]; the page reaches the
    // segment's opening compaction row (seq 2 = prev_comp), so the cursor
    // stays Some(2) and the next call crosses into the older segment.
    let (page4, cursor4) = session.load_older(cursor3.unwrap(), Some(2)).await.unwrap();
    assert_eq!(page4, vec![comp1.clone(), middle[0].clone()]);
    assert_eq!(cursor4, Some(comp1_seq));

    // Page 5 (oldest segment [0,2) = early): 2 entries ≤ limit → whole
    // segment, cursor None — nothing older exists.
    let (page5, cursor5) = session.load_older(cursor4.unwrap(), Some(2)).await.unwrap();
    assert_eq!(page5, early);
    assert_eq!(cursor5, None, "cursor must be None at the true start");

    // Exactly-once coverage across the paged chain.
    let head = session.load_head().await.unwrap();
    let total: usize =
        head.len() + page1.len() + page2.len() + page3.len() + page4.len() + page5.len();
    assert_eq!(total, all.len(), "paged chain must cover the whole session");
}

#[tokio::test]
async fn load_oldest_and_load_newer_segmented() {
    let (_dir, session, _sid) = fresh_session().await;

    let early: Vec<SessionEntry> = vec![
        Message::User {
            content: "early 1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "early 2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    let comp1 = SessionEntry::Compaction {
        summary: "compaction 1".into(),
        retained: vec![Message::User {
            content: "retained 1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }],
        current_prompt_at: None,
        no_current_prompt: false,
    };
    let middle: Vec<SessionEntry> = vec![
        Message::User {
            content: "middle 1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "middle 2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
    ];
    let comp2 = SessionEntry::Compaction {
        summary: "compaction 2".into(),
        retained: vec![Message::User {
            content: "retained 2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }],
        current_prompt_at: None,
        no_current_prompt: false,
    };
    let latest: Vec<SessionEntry> = vec![
        Message::User {
            content: "latest 1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::User {
            content: "latest 2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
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

    // Oldest segment: load_oldest() = [0, comp1) = early, cursor = comp1.
    let (oldest, cursor) = session.load_oldest().await.unwrap();
    assert_eq!(
        cursor,
        Some(comp1_seq),
        "oldest cursor = first compaction seq"
    );
    assert_eq!(oldest, early, "oldest segment contains only early entries");

    // Middle segment: load_newer(comp1) = [comp1, comp2) = comp1 + middle,
    // cursor = comp2.
    let (middle_seg, cursor) = session.load_newer(comp1_seq).await.unwrap();
    assert_eq!(cursor, Some(comp2_seq), "middle segment cursor");
    assert_eq!(middle_seg.len(), 1 + middle.len());
    assert_eq!(middle_seg[0], comp1, "middle segment opens with comp1");
    for (got, want) in middle_seg.iter().skip(1).zip(middle.iter()) {
        assert_eq!(got, want, "middle segment tail mismatch");
    }

    // Head boundary: load_newer(comp2) must return nothing — the head
    // segment [comp2, ∞) is already loaded by load_head.
    let (after, cursor) = session.load_newer(comp2_seq).await.unwrap();
    assert_eq!(cursor, None, "no compaction after comp2 → cursor None");
    assert!(
        after.is_empty(),
        "load_newer must never return the head segment"
    );

    // Exactly-once coverage: oldest + middle + head.
    let head = session.load_head().await.unwrap();
    let total: usize = oldest.len() + middle_seg.len() + head.len();
    assert_eq!(total, all.len(), "segments must cover the whole session");

    // A session with no compaction at all: load_oldest reports nothing
    // older (the head segment already covers everything).
    let (_dir2, no_comp, _sid2) = fresh_session().await;
    no_comp.append(&early).await.unwrap();
    let (entries, cursor) = no_comp.load_oldest().await.unwrap();
    assert!(entries.is_empty(), "no compaction → nothing older to load");
    assert_eq!(cursor, None, "no compaction → cursor None");
    let (entries, cursor) = no_comp.load_newer(0).await.unwrap();
    assert!(entries.is_empty());
    assert_eq!(cursor, None);
}

#[tokio::test]
async fn load_head_and_older_on_empty_and_tiny_sessions() {
    // Empty session: head is empty, older paging reports nothing.
    let (_dir, session, _sid) = fresh_session().await;
    assert!(session.load_head().await.unwrap().is_empty());
    assert_eq!(session.head_seq().await.unwrap(), None);
    let (entries, cursor) = session.load_older(0, None).await.unwrap();
    assert!(entries.is_empty());
    assert_eq!(cursor, None);
    let (entries, cursor) = session.load_older(0, Some(5)).await.unwrap();
    assert!(entries.is_empty());
    assert_eq!(cursor, None);

    // Tiny session with no compaction: head covers everything; load_older
    // with before=1 returns the whole oldest segment [0, 1) — the single
    // entry — and a None cursor (the page reached seq 0).
    let entry: SessionEntry = Message::User {
        content: "tiny".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into();
    session.append(std::slice::from_ref(&entry)).await.unwrap();
    let head = session.load_head().await.unwrap();
    assert_eq!(head, vec![entry.clone()]);
    let (entries, cursor) = session.load_older(1, None).await.unwrap();
    assert_eq!(entries, vec![entry.clone()]);
    assert_eq!(cursor, None);

    // A page limit larger than the remaining segment still returns the
    // whole segment and a None cursor.
    let (entries, cursor) = session.load_older(1, Some(10)).await.unwrap();
    assert_eq!(entries, vec![entry]);
    assert_eq!(cursor, None);
}

// ----------------------------------------------------------------------
// dedup_raw_entries — pure unit tests (no live DB)
// ----------------------------------------------------------------------

fn et(sec: i64) -> chrono::NaiveDateTime {
    chrono::DateTime::from_timestamp(sec, 0)
        .unwrap()
        .naive_utc()
}

fn msg_entry(content: &str) -> String {
    serde_json::to_string(&SessionEntry::from(Message::User {
        content: content.to_owned(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }))
    .unwrap()
}

#[test]
fn dedup_older_overwritten_different_payload() {
    let raw = vec![
        (5i64, et(2000), msg_entry("new")),
        (5i64, et(1000), msg_entry("old")),
    ];
    let result =
        dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time_us").unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].0, 5);
    assert_eq!(
        serde_json::to_string(&result[0].1).unwrap(),
        msg_entry("new")
    );
}

#[test]
fn dedup_older_overwritten_three_versions() {
    let raw = vec![
        (1i64, et(3000), msg_entry("v3")),
        (1i64, et(1000), msg_entry("v1")),
        (1i64, et(2000), msg_entry("v2")),
    ];
    let result =
        dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time_us").unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(
        serde_json::to_string(&result[0].1).unwrap(),
        msg_entry("v3")
    );
}

#[test]
fn dedup_older_overwritten_identical_payload() {
    let raw = vec![
        (5i64, et(2000), msg_entry("hello")),
        (5i64, et(1000), msg_entry("hello")),
    ];
    let result =
        dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time_us").unwrap();
    assert_eq!(result.len(), 1);
}

#[test]
fn dedup_latest_tie_identical_folded() {
    let raw = vec![
        (3i64, et(500), msg_entry("hello")),
        (3i64, et(500), msg_entry("hello")),
    ];
    let result =
        dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time_us").unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].0, 3);
}

#[test]
fn dedup_latest_tie_three_identical_folded() {
    let raw = vec![
        (7i64, et(999), msg_entry("triple")),
        (7i64, et(999), msg_entry("triple")),
        (7i64, et(999), msg_entry("triple")),
    ];
    let result =
        dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time_us").unwrap();
    assert_eq!(result.len(), 1);
}

#[test]
fn dedup_latest_tie_divergent_rejected() {
    let raw = vec![
        (3i64, et(500), msg_entry("hello")),
        (3i64, et(500), msg_entry("world")),
    ];
    let err =
        dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time_us").unwrap_err();
    assert!(err.contains("divergent physical duplicates"), "got: {err}");
    assert!(err.contains("seq 3"), "got: {err}");
}

#[test]
fn dedup_latest_tie_divergent_with_older_rows() {
    let raw = vec![
        (5i64, et(2000), msg_entry("new_a")),
        (5i64, et(2000), msg_entry("new_b")), // divergent!
        (5i64, et(1000), msg_entry("old")),
    ];
    let err =
        dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time_us").unwrap_err();
    assert!(err.contains("divergent physical duplicates"), "got: {err}");
    assert!(err.contains("seq 5"), "got: {err}");
}

#[test]
fn dedup_output_winning_event_time_precedes_seq() {
    let raw = vec![
        (10i64, et(3000), msg_entry("ten")),
        (5i64, et(1000), msg_entry("five")),
        (1i64, et(2000), msg_entry("one")),
    ];
    let result =
        dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time_us").unwrap();
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].0, 5, "earliest winning event_time first");
    assert_eq!(result[1].0, 1, "middle winning event_time second");
    assert_eq!(result[2].0, 10, "latest winning event_time last");
}

#[test]
fn dedup_output_seq_tiebreaks_same_event_time() {
    let raw = vec![
        (20i64, et(1000), msg_entry("seq20")),
        (5i64, et(1000), msg_entry("seq5")),
    ];
    let result =
        dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time_us").unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].0, 5, "lower seq first");
    assert_eq!(result[1].0, 20, "higher seq second");
}

#[test]
fn dedup_versions_use_winning_time_for_canonical_order() {
    let raw = vec![
        (0i64, et(100), msg_entry("seq0-old")),
        (0i64, et(400), msg_entry("seq0-new")),
        (0i64, et(400), msg_entry("seq0-new")), // winning tie folds
        (1i64, et(300), msg_entry("seq1")),
    ];
    let result =
        dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time_us").unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].0, 1);
    assert_eq!(result[1].0, 0);
    assert_eq!(
        serde_json::to_string(&result[1].1).unwrap(),
        msg_entry("seq0-new")
    );
}

#[test]
fn dedup_empty_input() {
    let result = dedup_raw_entries(&[], "test-session", "test-workspace", "event_time_us").unwrap();
    assert!(result.is_empty());
}

#[test]
fn dedup_multi_seq_mixed_older_latest() {
    let raw = vec![
        (1i64, et(100), msg_entry("seq1-old")),
        (1i64, et(300), msg_entry("seq1-latest")),
        (2i64, et(200), msg_entry("seq2-only")),
        (3i64, et(150), msg_entry("seq3-only")),
        (3i64, et(150), msg_entry("seq3-only")), // folded: same et, same payload
    ];
    let result =
        dedup_raw_entries(&raw, "test-session", "test-workspace", "event_time_us").unwrap();
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].0, 3);
    assert_eq!(result[1].0, 2);
    assert_eq!(result[2].0, 1);
    assert_eq!(
        serde_json::to_string(&result[2].1).unwrap(),
        msg_entry("seq1-latest")
    );
}

// ----------------------------------------------------------------------
// pure helpers
// ----------------------------------------------------------------------

#[test]
fn workspace_id_is_stable() {
    let a = derive_workspace_id(Path::new("/tmp/ws"));
    let b = derive_workspace_id(Path::new("/tmp/ws"));
    assert_eq!(a, b);
}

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
        "pid must be ours: {first}"
    );
    let (hostname, nonce) = rest.split_once('#').expect("has # separator");
    assert!(
        !hostname.is_empty(),
        "hostname fallback must never be empty: {first}"
    );
    assert!(!nonce.is_empty(), "nonce must never be empty: {first}");
}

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
    let backfilled = SqliteSession::backfill_meta_snapshot(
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
        "preserve original creation time"
    );
    assert_eq!(backfilled.last_active_at, now, "fresh last_active_at");
    assert_eq!(
        backfilled.model.as_deref(),
        Some("model-y"),
        "caller model wins"
    );
    assert_eq!(
        backfilled.role.as_deref(),
        Some("main"),
        "existing role kept"
    );
    assert_eq!(backfilled.entry_count, 3);
    assert_eq!(backfilled.parent_session_id.as_deref(), Some("parent-1"));
    assert_eq!(backfilled.parent_task_id, Some(7));
    assert_eq!(backfilled.title.as_deref(), Some("a title"));
    assert_eq!(backfilled.pinned, Some(true));
    assert_eq!(backfilled.archived, Some(true));
    assert_eq!(backfilled.writer, None, "writer is stamped by insert_meta");

    // Model-only backfill leaves the (absent) links untouched.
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
    let model_only = SqliteSession::backfill_meta_snapshot(
        &no_parent,
        us_to_datetime(next_event_time_us()),
        Some("model-z"),
        None,
        None,
        None,
    );
    assert_eq!(model_only.model.as_deref(), Some("model-z"));
    assert_eq!(model_only.parent_session_id, None, "no parent injected");
    assert_eq!(model_only.parent_task_id, None);
}

#[tokio::test]
async fn advance_next_seq_rewind_rejected_and_toctou_refresh() {
    let (_dir, session, _sid) = fresh_session().await;
    // After connect, next_seq is 0 (empty session → max_seq=-1 → +1 = 0).

    session.advance_next_seq_from_snapshot_len(5).unwrap();
    let err = session.advance_next_seq_from_snapshot_len(3).unwrap_err();
    assert!(err.contains("rewind"), "got: {err}");

    // Same value is allowed (no-op advance); normal advance works.
    session.advance_next_seq_from_snapshot_len(5).unwrap();
    session.advance_next_seq_from_snapshot_len(10).unwrap();
    assert_eq!(*session.next_seq.lock().unwrap(), 10);
}

// ----------------------------------------------------------------------
// usage_entries — token-usage statistics table
// ----------------------------------------------------------------------

#[tokio::test]
async fn usage_dashboard_sqlite_aggregate_preserves_null_and_zero() {
    let (_dir, session, sid) = fresh_session().await;
    let wid = workspace_id();
    session
        .create_meta(&sid, Some("m"), Some("role"), None, None, None)
        .await
        .unwrap();
    session
        .append_usage(
            &wid,
            &sid,
            "m",
            "regular",
            None,
            &crate::agent::Usage {
                input_tokens: 3,
                output_tokens: 4,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    session
        .append_usage(
            &wid,
            &sid,
            "m",
            "regular",
            None,
            &crate::agent::Usage {
                input_tokens: 1,
                output_tokens: 2,
                cache_hit_tokens: Some(0),
                cache_miss_tokens: Some(0),
                reasoning_tokens: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let from = 0;
    let rows = session
        .usage_dashboard(&[sid], from, i64::MAX, 86_400_000_000)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (row.call_count, row.input_tokens, row.output_tokens),
        (2, 4, 6)
    );
    assert_eq!(
        (row.cache_hit_tokens, row.cache_hit_reported_calls),
        (Some(0), 1)
    );
    assert_eq!(
        (row.cache_miss_tokens, row.cache_miss_reported_calls),
        (Some(0), 1)
    );
    assert_eq!(
        (row.reasoning_tokens, row.reasoning_reported_calls),
        (Some(0), 1)
    );
}

#[tokio::test]
async fn usage_dashboard_sqlite_half_open_window_and_negative_epoch_buckets() {
    let (_dir, session, sid) = fresh_session().await;
    let wid = workspace_id();
    let bucket = 100i64;
    let conn = session.conn.lock().await;
    for (seq, event_time_us) in [(1i64, -1i64), (2, 0), (3, bucket)] {
        conn.execute(
            "INSERT INTO usage_entries \
             (workspace_id, session_id, seq, event_time_us, model, kind, input_tokens, output_tokens) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            (wid.as_str(), sid.as_str(), seq, event_time_us, "m", "regular", 1i64, 0i64),
        )
        .await
        .unwrap();
    }
    drop(conn);

    let rows = session
        .usage_dashboard(std::slice::from_ref(&sid), -bucket, bucket, bucket)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2, "[from, to) excludes the row at exact to");
    let mut by_bucket = rows
        .into_iter()
        .map(|row| (row.bucket_start, row.call_count))
        .collect::<HashMap<_, _>>();
    assert_eq!(
        by_bucket.remove(&-bucket),
        Some(1),
        "-1us floors to -bucket"
    );
    assert_eq!(by_bucket.remove(&0), Some(1));
    assert!(by_bucket.is_empty());
}
#[tokio::test]
async fn usage_dashboard_sqlite_empty_scope_is_workspace_wide() {
    let (_dir, session, sid) = fresh_session().await;
    let wid = workspace_id();
    session
        .append_usage(&wid, &sid, "m", "regular", None, &Default::default())
        .await
        .unwrap();
    assert_eq!(
        session
            .usage_dashboard(&[], 0, i64::MAX, 86_400_000_000)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn usage_dashboard_sqlite_direct_child_metadata_is_available() {
    let (_dir, session, sid) = fresh_session().await;
    let child = format!("child-{}", crate::session::new_id());
    session
        .create_meta(&sid, Some("m"), Some("r"), None, None, None)
        .await
        .unwrap();
    session
        .create_meta(&child, Some("m"), Some("r"), Some(&sid), Some(1), None)
        .await
        .unwrap();
    let metas = session.list_meta().await.unwrap();
    assert_eq!(
        metas
            .iter()
            .find(|m| m.session_id == child)
            .unwrap()
            .parent_session_id
            .as_deref(),
        Some(sid.as_str())
    );
}

#[tokio::test]
async fn usage_entries_append_and_summarize() {
    let (_dir, session, sid) = fresh_session().await;
    let wid = workspace_id();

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
    assert_eq!(compact_a.output_tokens, 200);
    let regular_b = rows
        .iter()
        .find(|r| r.model == "model-b" && r.kind == "regular")
        .expect("regular/model-b group");
    assert_eq!(regular_b.input_tokens, 10);
    assert_eq!(regular_b.output_tokens, 5);
}

#[tokio::test]
async fn usage_seq_is_the_committed_session_entry_seq() {
    let wid = workspace_id();
    let sid = format!("test-sql-usage-seq-{}", crate::session::new_id());
    let session = SqliteSession::connect(":memory:", &wid, &sid)
        .await
        .unwrap();

    // Commit an assistant entry and recover its ACTUAL session_entries.seq.
    let entry = SessionEntry::Message {
        message: crate::agent::Message::Assistant(crate::agent::AssistantMessage {
            content: Some("hi".into()),
            tool_calls: vec![],
            reasoning: None,
        }),
    };
    let locations = session.append_located(&[entry]).await.unwrap();
    let LocatedKey::Sqlite { seq, .. } = locations[0].key else {
        panic!("sqlite location must carry a seq");
    };

    // Threaded seq: usage_entries.seq EQUALS the assistant entry's
    // session_entries.seq (exact join); event_time_us is an independent
    // event-time clock.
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
    let conn = session.conn.lock().await;
    let mut rows = conn
        .query(
            "SELECT seq, event_time_us FROM usage_entries WHERE workspace_id = ?1 AND session_id = ?2",
            (wid.clone(), sid.as_str()),
        )
        .await
        .unwrap();
    let row = rows.next().await.unwrap().unwrap();
    let usage_seq = row.get_value(0).unwrap().as_integer().copied().unwrap();
    let event_time_us = row.get_value(1).unwrap().as_integer().copied().unwrap();
    drop(conn);
    assert_eq!(usage_seq, seq, "usage_entries.seq == session_entries.seq");
    assert!(
        event_time_us != usage_seq,
        "event_time_us stays an independent clock"
    );

    // None fallback: seq = event-time clock (ordered, not joinable).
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
    let conn = session.conn.lock().await;
    let mut rows = conn
        .query(
            "SELECT seq FROM usage_entries WHERE workspace_id = ?1 AND session_id = ?2 AND kind = 'summarizer'",
            (wid.clone(), sid.as_str()),
        )
        .await
        .unwrap();
    let row = rows.next().await.unwrap().unwrap();
    let fallback_seq = row.get_value(0).unwrap().as_integer().copied().unwrap();
    drop(conn);
    assert!(
        fallback_seq >= 1_700_000_000_000_000,
        "None fallback uses the event-time clock, got {fallback_seq}"
    );
}

#[tokio::test]
async fn usage_entries_are_scoped_by_workspace() {
    let (_dir, session, sid) = fresh_session().await;
    // 写入别的 workspace_id：本 workspace 的汇总查不到。
    session
        .append_usage(
            "other-workspace",
            &sid,
            "m",
            "regular",
            None,
            &crate::agent::Usage {
                input_tokens: 1,
                output_tokens: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(session.usage_summary().await.unwrap().is_empty());
    // 同 workspace 的其他 session：汇总可见（usage_summary 按 workspace
    // 聚合，每行携带各自的 session_id）。
    session
        .append_usage(
            &workspace_id(),
            "other-session",
            "m",
            "regular",
            None,
            &crate::agent::Usage {
                input_tokens: 2,
                output_tokens: 2,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let rows = session.usage_summary().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id, "other-session");
    assert_eq!(rows[0].input_tokens, 2);
}

#[tokio::test]
async fn usage_for_sessions_filters_and_aggregates() {
    let (_dir, session, sid) = fresh_session().await;
    let wid = workspace_id();
    let child = format!("sub-{sid}");
    let other = format!("test-sql-other-{}", crate::session::new_id());

    // 空 id 列表：短路为空（不发查询）。
    assert!(session.usage_for_sessions(&[]).await.unwrap().is_empty());

    // 本会话两行（同 model/kind 聚合）+ 子会话一行 + 无关会话一行。
    session
        .append_usage(
            &wid,
            &sid,
            "m",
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
            "m",
            "regular",
            None,
            &crate::agent::Usage {
                input_tokens: 20,
                output_tokens: 5,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    session
        .append_usage(
            &wid,
            &child,
            "m",
            "regular",
            None,
            &crate::agent::Usage {
                input_tokens: 7,
                output_tokens: 3,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    session
        .append_usage(
            &wid,
            &other,
            "m",
            "regular",
            None,
            &crate::agent::Usage {
                input_tokens: 999,
                output_tokens: 999,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // 只查本会话：聚合本行，排除子会话与无关会话。
    let rows = session
        .usage_for_sessions(std::slice::from_ref(&sid))
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id, sid);
    assert_eq!(rows[0].input_tokens, 120);
    assert_eq!(rows[0].output_tokens, 55);

    // 本会话 + 子会话：两行都在（服务端再把它们合计进 usage 响应）。
    let rows = session
        .usage_for_sessions(&[sid.clone(), child.clone()])
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    let input: u64 = rows.iter().map(|r| r.input_tokens).sum();
    let output: u64 = rows.iter().map(|r| r.output_tokens).sum();
    assert_eq!(input, 127);
    assert_eq!(output, 58);

    // 无关会话 id 过滤生效；未知会话 → 空。
    assert!(
        session
            .usage_for_sessions(&[other])
            .await
            .unwrap()
            .iter()
            .all(|r| r.session_id != sid)
    );
    assert!(
        session
            .usage_for_sessions(&["no-such-session".to_owned()])
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn usage_entries_persist_across_reconnect() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-{}", crate::session::new_id());
    {
        let session = SqliteSession::connect(path.to_str().unwrap(), &wid, &sid)
            .await
            .expect("connect");
        session
            .append_usage(
                &wid,
                &sid,
                "m",
                "regular",
                None,
                &crate::agent::Usage {
                    input_tokens: 7,
                    output_tokens: 3,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    let session = SqliteSession::connect(path.to_str().unwrap(), &wid, &sid)
        .await
        .expect("reconnect");
    let rows = session.usage_summary().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].model, "m");
    assert_eq!(rows[0].kind, "regular");
    assert_eq!(rows[0].input_tokens, 7);
    assert_eq!(rows[0].output_tokens, 3);
}

#[tokio::test]
async fn store_facade_usage_append_summary_and_jsonl_noop() {
    use crate::session_store::SessionStore;

    // SQLite facade：append_usage → usage_summary 走通。
    let (_dir, path) = temp_db();
    let root = std::path::Path::new("/tmp/e-agent-test-sqlite");
    let sid = format!("test-sql-store-usage-{}", crate::session::new_id());
    let store = SessionStore::connect(
        &crate::config::SessionBackend::Sqlite {
            path: Some(path.to_string_lossy().into_owned()),
        },
        root,
        &sid,
    )
    .await
    .expect("connect sqlite store");
    store
        .append_usage(
            root,
            &sid,
            "m",
            "regular",
            None,
            &crate::agent::Usage {
                input_tokens: 5,
                output_tokens: 6,
                ..Default::default()
            },
        )
        .await
        .expect("append usage via facade");
    let rows = store
        .usage_summary(root)
        .await
        .expect("usage summary via facade");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id, sid);
    assert_eq!(rows[0].input_tokens, 5);
    assert_eq!(rows[0].output_tokens, 6);

    // JSONL facade：静默跳过（不报错、无记录）。
    let jsonl = SessionStore::Jsonl;
    jsonl
        .append_usage(
            root,
            &sid,
            "m",
            "regular",
            None,
            &crate::agent::Usage {
                input_tokens: 1,
                output_tokens: 1,
                ..Default::default()
            },
        )
        .await
        .expect("jsonl append_usage is a silent no-op");
    assert!(
        jsonl
            .usage_summary(root)
            .await
            .expect("jsonl summary")
            .is_empty()
    );
}

/// 老库迁移：一个在 cache/reasoning/finish_reason 特性之前创建的
/// usage_entries 表（没有这四个列）在 connect 时自动 ALTER 补列；老行读回
/// NULL，新行（带富化字段）写入正常，迁移幂等（再 connect 不重复 ALTER）。
/// 镜像 sessions.title/pinned/archived/writer 的既有迁移测试。
#[tokio::test]
async fn connect_migrates_legacy_usage_entries_table_missing_enrichment_columns() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let p = path.to_str().unwrap();

    // 手工建一个「旧版」usage_entries 表：只有基础列，没有
    // cache_hit_tokens/cache_miss_tokens/reasoning_tokens/finish_reason，
    // 并写入一条旧行（seq/event_time_us 用微秒时间戳）。
    let legacy_ddl = r#"
        CREATE TABLE usage_entries (
            workspace_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            event_time_us INTEGER NOT NULL,
            model TEXT NOT NULL,
            kind TEXT NOT NULL,
            input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            PRIMARY KEY (workspace_id, session_id, seq)
        )
    "#;
    {
        let db = turso::Builder::new_local(p)
            .build()
            .await
            .expect("open legacy db");
        let conn = db.connect().expect("connect legacy db");
        conn.execute(legacy_ddl, ())
            .await
            .expect("create legacy usage_entries table");
        conn.execute(
            "INSERT INTO usage_entries \
             (workspace_id, session_id, seq, event_time_us, model, kind, input_tokens, output_tokens) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            (
                wid.as_str(),
                "legacy-usage",
                1_700_000_000_000_000i64,
                1_700_000_000_000_000i64,
                "m",
                "regular",
                10i64,
                20i64,
            ),
        )
        .await
        .expect("insert legacy usage row");
    }

    // connect 应自动探测 + ALTER：老行的新列读回 NULL，写入路径落新列，
    // 聚合读（usage_summary）不受影响。
    let session = SqliteSession::connect(p, &wid, "legacy-usage")
        .await
        .expect("connect migrates the legacy table");
    let conn = session.conn.lock().await;
    let mut rows = conn
        .query(
            "SELECT cache_hit_tokens, cache_miss_tokens, reasoning_tokens, finish_reason \
             FROM usage_entries WHERE session_id = ?1",
            ("legacy-usage",),
        )
        .await
        .expect("query migrated usage row");
    let row = rows.next().await.expect("legacy row").expect("row");
    for index in 0..4 {
        assert!(
            row.get_value(index).unwrap().is_null(),
            "legacy usage row column {index} must read back NULL after migration"
        );
    }
    drop(conn);

    // 新行带富化字段：写入并直读。
    let enriched = crate::agent::Usage {
        input_tokens: 100,
        output_tokens: 50,
        cache_hit_tokens: Some(30),
        cache_miss_tokens: Some(70),
        reasoning_tokens: Some(20),
        finish_reason: Some("stop".into()),
    };
    session
        .append_usage(&wid, "legacy-usage", "m", "regular", None, &enriched)
        .await
        .expect("append enriched usage");
    let rows = session.usage_summary().await.expect("usage summary");
    assert_eq!(
        rows.len(),
        1,
        "legacy row + enriched row share (session, model, kind) → one aggregate"
    );
    assert_eq!(rows[0].input_tokens, 110, "10 (legacy) + 100 (enriched)");
    assert_eq!(rows[0].output_tokens, 70, "20 (legacy) + 50 (enriched)");
    let conn = session.conn.lock().await;
    let mut rows = conn
        .query(
            "SELECT cache_hit_tokens, cache_miss_tokens, reasoning_tokens, finish_reason \
             FROM usage_entries WHERE session_id = ?1 ORDER BY seq DESC",
            ("legacy-usage",),
        )
        .await
        .expect("query enriched usage row");
    let row = rows.next().await.expect("enriched row").expect("row");
    assert_eq!(row.get_value(0).unwrap().as_integer(), Some(&30i64));
    assert_eq!(row.get_value(1).unwrap().as_integer(), Some(&70i64));
    assert_eq!(row.get_value(2).unwrap().as_integer(), Some(&20i64));
    assert_eq!(
        row.get_value(3).unwrap().as_text().map(|t| t.as_bytes()),
        Some(&b"stop"[..])
    );
    drop(conn);

    // 迁移幂等：再 connect 一次，探测发现列已存在、不重复 ALTER。
    drop(session);
    let session2 = SqliteSession::connect(p, &wid, "legacy-usage")
        .await
        .expect("reconnect on migrated db");
    let rows = session2.usage_summary().await.expect("usage summary");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].input_tokens, 110);
}

/// finished_tasks：从 session_entries 读 background_completion 行，
/// newest-first、携带 trace 元数据与 seq（回合重建），LIMIT 生效。
#[tokio::test]
async fn finished_tasks_reads_background_completion_entries_newest_first() {
    let (_dir, session, sid) = fresh_session().await;
    use crate::agent::SessionEntry;

    // 三条完成记录：id 1（无 trace，模拟旧行）、id 2（bash failed）、
    // id 3（delegate completed）。
    let entries = vec![
        SessionEntry::BackgroundCompletion {
            archived_only: false,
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
            archived_only: false,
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
        SessionEntry::BackgroundCompletion {
            archived_only: false,
            id: 3,
            output: "subagent session: sub-1\nanswer".into(),
            label: Some("fix lints".into()),
            started_at_ms: Some(1_700_000_000_100),
            duration_ms: Some(900),
            exit_code: None,
            signal: None,
            status: Some("completed".into()),
            kind: Some("delegate".into()),
            cancellation_source: None,
        },
    ];
    session
        .append_located(&entries)
        .await
        .expect("append completion entries");

    let finished = session
        .finished_tasks(&workspace_id(), 100)
        .await
        .expect("finished tasks query");
    assert_eq!(finished.len(), 3);
    // newest-first: the append order is the event_time order, so the
    // last-appended row (id 3) comes first.
    assert_eq!(finished[0].id, 3, "newest first");
    assert_eq!(finished[2].id, 1, "oldest last");
    let task2 = &finished[1];
    assert_eq!(task2.session_id, sid);
    assert_eq!(task2.label.as_deref(), Some("build"));
    assert_eq!(task2.exit_code, Some(3));
    assert_eq!(task2.status.as_deref(), Some("failed"));
    assert_eq!(task2.kind.as_deref(), Some("bash"));
    assert_eq!(task2.started_at_ms, Some(1_700_000_000_000));
    assert_eq!(task2.duration_ms, Some(500));
    assert_eq!(task2.signal, None);
    assert!(
        task2.finished_at_us >= 1_700_000_000_000_000,
        "finished_at is the row's event_time_us (µs clock), got {}",
        task2.finished_at_us
    );
    // 老行：trace 字段全 None。
    assert_eq!(finished[2].exit_code, None);
    assert_eq!(finished[2].status, None);
    // LIMIT 生效。
    let limited = session
        .finished_tasks(&workspace_id(), 2)
        .await
        .expect("limit query");
    assert_eq!(limited.len(), 2);
    assert_eq!(limited[0].id, 3);
    assert_eq!(limited[1].id, 2);
}

// ----------------------------------------------------------------------
// running_tasks — background-task state table
// ----------------------------------------------------------------------

#[tokio::test]
async fn running_tasks_lifecycle() {
    let (_dir, session, sid) = fresh_session().await;

    assert!(
        session
            .take_unfinished_tasks(&sid)
            .await
            .unwrap()
            .is_empty()
    );

    session
        .record_task_start(&sid, 1, "sleep 100", None, None)
        .await
        .unwrap();
    session
        .record_task_start(&sid, 2, "cargo build", None, Some("sub-probe"))
        .await
        .unwrap();

    // Records are scoped per session: another session sees none.
    let other = format!("test-sql-rt-other-{}", crate::session::new_id());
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
async fn running_tasks_rerecord_same_key_overwrites() {
    let (_dir, session, sid) = fresh_session().await;

    session
        .record_task_start(&sid, 42, "first label", None, None)
        .await
        .unwrap();
    // Re-record the SAME (workspace, session, task_id) without deleting:
    // Greptime's restart-time last-write-wins contract — the new write
    // overwrites the existing row instead of erroring on the primary-key
    // conflict.
    session
        .record_task_start(&sid, 42, "second label", None, Some("sub-overwrite"))
        .await
        .unwrap();

    // Raw count proves there is exactly one physical row per task key
    // (the overwrite updated in place instead of inserting a second row).
    let conn = session.conn.lock().await;
    let mut rows = conn
        .query(
            "SELECT COUNT(*) FROM running_tasks \
             WHERE workspace_id = ?1 AND session_id = ?2 AND task_id = ?3",
            (session.workspace_id.as_str(), sid.as_str(), 42i64),
        )
        .await
        .unwrap();
    let row = rows.next().await.unwrap().unwrap();
    assert_eq!(
        row.get_value(0).unwrap().as_integer().copied(),
        Some(1),
        "exactly one physical row per task key after overwrite"
    );
    drop(conn);

    // The subsequent read returns the NEWEST label and subagent link.
    let labels = session.take_unfinished_tasks(&sid).await.unwrap();
    assert_eq!(labels.len(), 1, "overwrite must not duplicate the row");
    assert_eq!(
        labels[0], "task 42: second label (session: sub-overwrite)",
        "newest write must win"
    );
}

#[tokio::test]
async fn running_tasks_consume_old_observation_preserves_replacement() {
    let (_dir, session, sid) = fresh_session().await;
    session
        .record_task_start(&sid, 77, "same label", None, Some("same-link"))
        .await
        .unwrap();
    let old = session.peek_unfinished_tasks(&sid).await.unwrap();
    assert_eq!(old.len(), 1);

    // Re-record the same key and link. The newer started_at is the row
    // generation, so the old observation cannot consume the replacement.
    session
        .record_task_start(&sid, 77, "same label", None, Some("same-link"))
        .await
        .unwrap();
    assert!(session.consume_unfinished_tasks(&sid, &old).await.is_err());
    let replacement = session.peek_unfinished_tasks(&sid).await.unwrap();
    assert_eq!(replacement.len(), 1);
    assert_eq!(replacement[0].label, "same label");
    session
        .consume_unfinished_tasks(&sid, &replacement)
        .await
        .unwrap();
    assert!(
        session
            .peek_unfinished_tasks(&sid)
            .await
            .unwrap()
            .is_empty()
    );
}

/// `record_task_start` 持久化完整命令（`full_command` 列，bash 任务传
/// `Some`、delegate 传 `None`）；`task_full_command` 按 id 读回。消费路径
/// （`take_unfinished_tasks`）仍只回 label（「被杀」Notice 文本不变），
/// 完整命令作为独立读取路径供 UI/`/api/tasks` 回退取用。
#[tokio::test]
async fn running_tasks_persists_full_command() {
    let (_dir, session, sid) = fresh_session().await;
    let long = "cargo build --release --features very-long-feature-name \
                --target x86_64-unknown-linux-gnu --jobs 8";

    // Bash-style record: full command persisted.
    session
        .record_task_start(&sid, 1, "cargo build …", Some(long), None)
        .await
        .unwrap();
    // Delegate-style record: no command → NULL column.
    session
        .record_task_start(&sid, 2, "delegate work", None, Some("sub-probe"))
        .await
        .unwrap();

    assert_eq!(
        session.task_full_command(&sid, 1).await.unwrap().as_deref(),
        Some(long),
        "full command survives the write"
    );
    assert_eq!(
        session.task_full_command(&sid, 2).await.unwrap(),
        None,
        "delegate row has no full command"
    );
    assert_eq!(
        session.task_full_command(&sid, 99).await.unwrap(),
        None,
        "unknown task id → None"
    );

    // The consumption path is unchanged: labels only.
    assert_eq!(
        session.take_unfinished_tasks(&sid).await.unwrap(),
        vec![
            "task 1: cargo build …".to_string(),
            "task 2: delegate work (session: sub-probe)".to_string(),
        ]
    );
    // Consumed rows are gone → lookup returns None.
    assert_eq!(
        session.task_full_command(&sid, 1).await.unwrap(),
        None,
        "row consumed → no full command on record"
    );

    // Re-record overwrites the full command too (last-write-wins).
    session
        .record_task_start(&sid, 1, "new label", Some("echo new"), None)
        .await
        .unwrap();
    session
        .record_task_start(&sid, 1, "new label", None, None)
        .await
        .unwrap();
    assert_eq!(
        session.task_full_command(&sid, 1).await.unwrap(),
        None,
        "re-record without a command clears the previous full command"
    );
}

/// 老库（running_tasks 表没有 full_command 列）在 connect 时自动
/// ALTER 补列；老行读回 full_command = NULL（`task_full_command` 返回
/// None，兼容旧数据），新写入（record_task_start 带 full_command）落新列。
#[tokio::test]
async fn connect_migrates_legacy_running_tasks_table_missing_full_command() {
    let (dir, path) = temp_db();
    let wid = workspace_id();
    let p = path.to_str().unwrap();

    // 手工建一个没有 full_command 列的旧版 running_tasks 表，并写入一条旧行。
    let legacy_ddl = r#"
        CREATE TABLE running_tasks (
            workspace_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            task_id INTEGER NOT NULL,
            label TEXT NOT NULL,
            subagent_session_id TEXT NULL,
            started_at_us INTEGER NOT NULL,
            PRIMARY KEY (workspace_id, session_id, task_id)
        )
    "#;
    {
        let db = turso::Builder::new_local(p)
            .build()
            .await
            .expect("open legacy db");
        let conn = db.connect().expect("connect legacy db");
        conn.execute(legacy_ddl, ())
            .await
            .expect("create legacy running_tasks table");
        conn.execute(
            "INSERT INTO running_tasks \
             (workspace_id, session_id, task_id, label, started_at_us) \
             VALUES (?1, ?2, ?3, ?4, 1)",
            (wid.as_str(), "legacy-task-session", 1i64, "old build"),
        )
        .await
        .expect("insert legacy running_tasks row");
    }

    // connect 自动探测 + ALTER 补 full_command列。
    let session = SqliteSession::connect(p, &wid, "legacy-task-session")
        .await
        .expect("connect migrates the legacy table");

    // 老行：full_command 缺失 → NULL → task_full_command 返回 None。
    assert_eq!(
        session
            .task_full_command("legacy-task-session", 1)
            .await
            .expect("read legacy row full command"),
        None,
        "pre-migration rows have no full command"
    );
    // 老行的 label 仍可正常消费（消费路径不受新列影响）。
    assert_eq!(
        session
            .take_unfinished_tasks("legacy-task-session")
            .await
            .expect("consume legacy row"),
        vec!["task 1: old build".to_string()]
    );

    // 新写入落 full_command 列：record_task_start 带命令 + 读回成功。
    session
        .record_task_start(
            "legacy-task-session",
            7,
            "new build",
            Some("cargo build"),
            None,
        )
        .await
        .expect("write full command after migration");
    assert_eq!(
        session
            .task_full_command("legacy-task-session", 7)
            .await
            .expect("read migrated full command")
            .as_deref(),
        Some("cargo build"),
        "post-migration writes persist the full command"
    );
    // 迁移幂等：再 connect 一次，探测发现列已存在、不重复 ALTER，一切正常。
    drop(session);
    let session2 = SqliteSession::connect(p, &wid, "legacy-task-session")
        .await
        .expect("reconnect on migrated db");
    assert_eq!(
        session2
            .task_full_command("legacy-task-session", 7)
            .await
            .expect("read after reconnect")
            .as_deref(),
        Some("cargo build")
    );
    drop((dir, session2));
}

#[tokio::test]
async fn running_tasks_label_for_subagent_returns_latest() {
    let (_dir, session, subagent) = fresh_session().await;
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
    let (_dir, session, _sid) = fresh_session().await;
    assert!(
        session.all_subagent_labels().await.unwrap().is_empty(),
        "no rows yet → empty map"
    );

    // Two delegate tasks for the same subagent; the newest started_at wins
    // (record_task_start timestamps are strictly increasing).
    let subagent = format!("sub-batch-{}", crate::session::new_id());
    let parent = format!("parent-batch-{}", crate::session::new_id());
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
    let other = format!("other-batch-{}", crate::session::new_id());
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

// ----------------------------------------------------------------------
// sessions — metadata audit table
// ----------------------------------------------------------------------

#[tokio::test]
async fn sessions_meta_create_list_touch_audit() {
    let (_dir, session, sid) = fresh_session().await;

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

    // create is idempotent: a second create appends nothing.
    session
        .create_meta(&sid, Some("model-x"), Some("main"), None, None, None)
        .await
        .unwrap();
    assert_eq!(
        session.audit_meta(&sid).await.unwrap().len(),
        1,
        "re-create must not append a second creation snapshot"
    );

    // touch twice → audit trail has 3 rows (create + 2 touches), the list
    // still returns one latest snapshot, created_at survives.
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
        "touch preserves created_at"
    );
    assert!(
        latest.last_active_at > created.last_active_at,
        "touch advances last_active_at"
    );

    // The audit log is append-only: the two touches above are the only
    // rows, and the session stays listed.
    assert_eq!(session.audit_meta(&sid).await.unwrap().len(), 3);
    assert!(
        session
            .list_meta()
            .await
            .unwrap()
            .iter()
            .any(|m| m.session_id == sid),
        "touched session stays listed"
    );
}

#[tokio::test]
async fn sessions_meta_create_title_preserved_on_resume_backfill() {
    let (_dir, session, sid) = fresh_session().await;

    // Fresh creation with a title.
    session
        .create_meta(
            &sid,
            Some("model-x"),
            Some("main"),
            None,
            None,
            Some("original title"),
        )
        .await
        .unwrap();
    assert_eq!(session.audit_meta(&sid).await.unwrap().len(), 1);

    // Resume (row exists, nothing missing): even a different title is a
    // no-op — the creation title survives and nothing is appended.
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
        "resume must not append a snapshot or rewrite the title"
    );
    let list = session.list_meta().await.unwrap();
    assert_eq!(
        list[0].title.as_deref(),
        Some("original title"),
        "resume keeps the creation title"
    );

    // Backfill (missing model on a pre-table row) also preserves the title.
    let (_, session2, sid2) = fresh_session().await;
    session2
        .create_meta(&sid2, None, None, None, None, Some("pre-table title"))
        .await
        .unwrap();
    session2
        .create_meta(
            &sid2,
            Some("model-y"),
            None,
            Some("parent-1"),
            Some(7),
            None,
        )
        .await
        .unwrap();
    let latest = session2
        .list_meta()
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.session_id == sid2)
        .expect("session listed");
    assert_eq!(
        latest.title.as_deref(),
        Some("pre-table title"),
        "backfill carries the existing title, never overwrites it"
    );
    assert_eq!(latest.model.as_deref(), Some("model-y"));
}

#[tokio::test]
async fn sessions_meta_writer_is_process_identity() {
    // File-backed so a fresh connect can re-read the stamped writer from
    // the snapshot rows.
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-meta-writer-{}", crate::session::new_id());
    let p = path.to_str().unwrap();
    let session = SqliteSession::connect(p, &wid, &sid).await.unwrap();

    session
        .create_meta(&sid, Some("model-x"), None, None, None, None)
        .await
        .unwrap();
    session.touch_meta().await.unwrap();
    session.touch_meta().await.unwrap();

    let list = session.list_meta().await.unwrap();
    let latest = list
        .iter()
        .find(|m| m.session_id == sid)
        .expect("created session must be listed");
    assert_eq!(latest.writer.as_deref(), Some(process_identity()));

    // The audit trail stamps every row, not just the newest.
    for row in session.audit_meta(&sid).await.unwrap() {
        assert_eq!(row.writer.as_deref(), Some(process_identity()));
    }
    drop(session);

    // A fresh connect re-reads the stamped writer from the DB (the cached
    // row is built from the table, not reconstructed).
    let resumed = SqliteSession::connect(p, &wid, &sid).await.unwrap();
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
    let (_dir, session, sid) = fresh_session().await;
    let entries = test_entries();

    // entry_count = next_seq (MAX(seq)+1 at connect, advanced by append) —
    // not a physical row count.
    session.append(&entries[..3]).await.unwrap();
    assert_eq!(*session.next_seq.lock().unwrap(), 3);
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

    session.append(&entries[3..5]).await.unwrap();
    assert_eq!(*session.next_seq.lock().unwrap(), 5);
    session.touch_meta().await.unwrap();
    let list = session.list_meta().await.unwrap();
    let latest = list
        .iter()
        .find(|m| m.session_id == sid)
        .expect("session still listed after touch");
    assert_eq!(latest.entry_count, 5, "touch carries next_seq");
}

#[tokio::test]
async fn sessions_meta_touch_never_self_creates() {
    let (_dir, session, sid) = fresh_session().await;

    // No row exists (fresh subagent whose parent has not written yet): a
    // touch must skip, never fabricate its own row (R3).
    session.touch_meta().await.unwrap();
    assert!(session.audit_meta(&sid).await.unwrap().is_empty());

    // set_title / set_pinned on a row-less session are no-ops too (R3).
    session.set_title(&sid, Some("ghost")).await.unwrap();
    session.set_pinned(&sid, true).await.unwrap();
    assert!(session.audit_meta(&sid).await.unwrap().is_empty());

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

#[tokio::test]
async fn sessions_meta_backfills_parent_link_once() {
    let (_dir, session, sid) = fresh_session().await;

    // 1. build writes the first row with parent = None.
    session
        .create_meta(&sid, Some("model-x"), Some("main"), None, None, None)
        .await
        .unwrap();
    let trail = session.audit_meta(&sid).await.unwrap();
    assert_eq!(trail.len(), 1);
    assert_eq!(trail[0].parent_session_id, None);
    let original_created_at = trail[0].created_at;

    // 2. the parent records the real link → one fresh row is appended, the
    //    old row is kept, and the latest snapshot carries the link.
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
        "preserve created_at"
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
    let (_dir2, session2, sid2) = fresh_session().await;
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

#[tokio::test]
async fn sessions_meta_backfills_missing_model_once() {
    let (_dir, session, sid) = fresh_session().await;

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
        "preserve created_at"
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
    assert_eq!(latest.model.as_deref(), Some("model-y"), "first model wins");
}

#[tokio::test]
async fn sessions_meta_set_title_persists_and_survives_touch() {
    let (_dir, session, sid) = fresh_session().await;

    // set_title on a session with no row yet is a no-op Ok (R3).
    session.set_title(&sid, Some("ghost title")).await.unwrap();
    assert!(session.audit_meta(&sid).await.unwrap().is_empty());

    session
        .create_meta(&sid, Some("model-x"), Some("main"), None, None, None)
        .await
        .unwrap();

    // Rename → the list shows the new title, the audit trail appends one
    // snapshot, created_at survives.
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
        "rename preserves columns"
    );
    assert_eq!(
        session.audit_meta(&sid).await.unwrap().len(),
        2,
        "create + rename"
    );

    // touch carries the title: the append-only snapshot semantics mean the
    // newest row still has it.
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
        "touch preserves created_at"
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
    let (_dir, session, sid) = fresh_session().await;

    session.set_pinned(&sid, true).await.unwrap();
    assert!(session.audit_meta(&sid).await.unwrap().is_empty());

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
        "a fresh session reads as never-touched"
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
        "pin preserves columns"
    );
    assert_eq!(
        session.audit_meta(&sid).await.unwrap().len(),
        2,
        "create + pin"
    );

    // touch carries the pin.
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
        "touch preserves created_at"
    );

    // Unpin stores Some(false) — distinct from the None of a never-touched
    // session, both read as unpinned.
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
    let (_dir, session, sid) = fresh_session().await;

    session.set_archived(&sid, true).await.unwrap();
    assert!(session.audit_meta(&sid).await.unwrap().is_empty());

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
        "a fresh session reads as never-touched"
    );

    // Archive → the list shows archived=true, the audit trail appends one
    // snapshot, created_at survives.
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
        "archive preserves columns"
    );
    assert_eq!(
        session.audit_meta(&sid).await.unwrap().len(),
        2,
        "create + archive"
    );

    // touch carries the archived flag.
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
        "touch preserves created_at"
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

/// The sidebar-filter SQL fragment: `None` is empty (backward compatible),
/// and a live set emits bound `?` placeholders — one per id, never
/// interpolated.
#[test]
fn sidebar_filter_clause_binds_live_ids_after_the_snapshot_filter() {
    assert_eq!(
        sqlite_sidebar_filter_clause(None),
        (String::new(), Vec::new())
    );

    let empty = HashSet::new();
    let (clause, live) = sqlite_sidebar_filter_clause(Some(&empty));
    assert!(clause.starts_with(" AND (s.pinned = 1"));
    assert!(clause.contains("s.archived IS NOT 1"));
    assert!(clause.contains("s.parent_session_id IS NULL"));
    assert!(!clause.contains(" IN ("), "empty live set emits no IN list");
    assert!(clause.ends_with(')'));
    assert!(live.is_empty());

    let live_set: HashSet<String> = ["a", "b", "c"].into_iter().map(str::to_owned).collect();
    let (clause, live) = sqlite_sidebar_filter_clause(Some(&live_set));
    assert!(
        clause.contains("s.session_id IN (?, ?, ?)"),
        "live ids are bound placeholders: {clause}"
    );
    assert_eq!(live.len(), 3);
    assert!(live.iter().all(|id| live_set.contains(id)));
}

/// `list_meta_diagnostic(Some(live))` returns only the sidebar's default
/// set — pinned sessions, unarchived roots, and live sessions — evaluated
/// on each session's LATEST snapshot. The metadata table is an append-only
/// audit log, so an archive or a late parent-link backfill must not be
/// undone by an older row filtering back in.
#[tokio::test]
async fn list_meta_sidebar_filter_keeps_current_snapshot_state() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let bound = format!("test-sql-sidebar-{}", crate::session::new_id());
    let session = SqliteSession::connect(path.to_str().unwrap(), &wid, &bound)
        .await
        .unwrap();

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
    // Archive appends a newer snapshot; a later rename appends yet another
    // carrying the flag. The older unarchived rows must never resurrect the
    // session into the sidebar set.
    session.set_archived("arch-main", true).await.unwrap();
    session
        .set_title("arch-main", Some("archived rename"))
        .await
        .unwrap();
    session.set_archived("pin-arch", true).await.unwrap();
    session.set_pinned("pin-arch", true).await.unwrap();
    // Late parent-link backfill: the newest snapshot says child, an older
    // row has no parent — the filter must read the newest.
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

    // Unfiltered list is unchanged (backward compatible `None`).
    let all = session.list_meta().await.unwrap();
    assert_eq!(all.len(), 6);
    let archived = all
        .iter()
        .find(|m| m.session_id == "arch-main")
        .expect("arch-main listed");
    assert_eq!(archived.archived, Some(true));
    assert_eq!(archived.title.as_deref(), Some("archived rename"));
    let late = all
        .iter()
        .find(|m| m.session_id == "late-child")
        .expect("late-child listed");
    assert_eq!(late.parent_session_id.as_deref(), Some("keep-main"));

    // Live child (its `active` flag is only merged in server-side, after
    // this SQL filter) survives; the inactive child, the archived unpinned
    // session, and the late-adopted child are filtered out.
    let live: HashSet<String> = ["live-child".to_owned()].into_iter().collect();
    let (rows, diagnostic) = session.list_meta_diagnostic(Some(&live)).await.unwrap();
    let mut ids: Vec<&str> = rows.iter().map(|m| m.session_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["keep-main", "live-child", "pin-arch"]);
    assert_eq!(diagnostic.logical_rows, 3);

    // No live sessions at all: only pinned / unarchived roots survive.
    let empty = HashSet::new();
    let (rows, _) = session.list_meta_diagnostic(Some(&empty)).await.unwrap();
    let mut ids: Vec<&str> = rows.iter().map(|m| m.session_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["keep-main", "pin-arch"]);
}

#[tokio::test]
async fn sessions_meta_list_is_latest_wins() {
    // Multiple snapshots per session → exactly one list row with the
    // newest fields; distinct sessions each get their own row. Both
    // sessions share one database file and workspace (each store is bound
    // to its own session id, mirroring the Greptime per-session binding).
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-meta-a-{}", crate::session::new_id());
    let sid2 = format!("test-sql-meta-b-{}", crate::session::new_id());
    let p = path.to_str().unwrap();
    let session = SqliteSession::connect(p, &wid, &sid).await.unwrap();
    let session2 = SqliteSession::connect(p, &wid, &sid2).await.unwrap();

    session
        .create_meta(&sid, Some("model-a"), Some("main"), None, None, None)
        .await
        .unwrap();
    session2
        .create_meta(&sid2, Some("model-b"), Some("main"), None, None, None)
        .await
        .unwrap();

    // Overwrite sid's title/pin via set_title/set_pinned (each appends).
    session.set_title(&sid, Some("newest title")).await.unwrap();
    session.set_pinned(&sid, true).await.unwrap();

    let list = session.list_meta().await.unwrap();
    assert_eq!(list.len(), 2, "one row per session");
    // 排序契约（同 Greptime）：list_meta 按 last_active_at 降序（最新在前）。
    // turso 不保证无 ORDER BY 的默认排序，必须显式断言。
    assert!(
        list.windows(2)
            .all(|w| w[0].last_active_at >= w[1].last_active_at),
        "list_meta must be newest-first by last_active_at, got: {:?}",
        list.iter()
            .map(|m| (m.session_id.as_str(), m.last_active_at))
            .collect::<Vec<_>>()
    );
    let mine = list
        .iter()
        .find(|m| m.session_id == sid)
        .expect("session listed");
    assert_eq!(
        mine.title.as_deref(),
        Some("newest title"),
        "latest snapshot wins"
    );
    assert_eq!(mine.pinned, Some(true));
    assert_eq!(
        mine.model.as_deref(),
        Some("model-a"),
        "immutable columns carried"
    );
    let other = list
        .iter()
        .find(|m| m.session_id == sid2)
        .expect("second session listed");
    assert_eq!(other.title, None);
    assert_eq!(other.model.as_deref(), Some("model-b"));

    // Greptime's contract: newest-first by last_active_at (sid was touched
    // after sid2, so its latest snapshot leads the list).
    assert_eq!(
        list[0].session_id, sid,
        "newest-active session listed first"
    );
    assert!(
        list[0].last_active_at >= list[1].last_active_at,
        "list must be ordered newest-first by last_active_at"
    );
}

#[tokio::test]
async fn sessions_meta_list_same_last_active_tie_keeps_both_rows() {
    // Two DIFFERENT sessions whose latest snapshots tie on last_active_at
    // (possible across processes — each process has its own monotonic
    // clock): list_meta must still return exactly one deduped row per
    // session, never dropping either on the tie.
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let sid_a = format!("test-sql-tie-a-{}", crate::session::new_id());
    let sid_b = format!("test-sql-tie-b-{}", crate::session::new_id());
    let p = path.to_str().unwrap();
    let session = SqliteSession::connect(p, &wid, &sid_a).await.unwrap();

    session
        .create_meta(&sid_a, Some("model-a"), None, None, None, None)
        .await
        .unwrap();
    session
        .create_meta(&sid_b, Some("model-b"), None, None, None, None)
        .await
        .unwrap();

    // Force the tie: stamp both latest snapshots with the SAME
    // last_active_at (the cross-process scenario where two monotonic
    // clocks happen to collide).
    let tie_ts = 1_700_000_000_000_000i64;
    let conn = session.conn.lock().await;
    conn.execute("UPDATE sessions SET last_active_at = ?1", (tie_ts,))
        .await
        .unwrap();
    drop(conn);

    let list = session.list_meta().await.unwrap();
    assert_eq!(list.len(), 2, "tied sessions must both be listed");
    assert_eq!(
        list.iter().filter(|m| m.session_id == sid_a).count(),
        1,
        "exactly one deduped row per session"
    );
    assert_eq!(
        list.iter().filter(|m| m.session_id == sid_b).count(),
        1,
        "exactly one deduped row per session"
    );
    assert!(
        list.iter()
            .all(|m| datetime_to_us(m.last_active_at) == tie_ts),
        "both rows carry the tied timestamp"
    );
    // The newest-first ordering contract still holds (equal timestamps
    // satisfy >= in either order).
    assert!(
        list.windows(2)
            .all(|w| w[0].last_active_at >= w[1].last_active_at),
        "tie must not break newest-first ordering"
    );
    let a = list.iter().find(|m| m.session_id == sid_a).unwrap();
    let b = list.iter().find(|m| m.session_id == sid_b).unwrap();
    assert_eq!(
        a.model.as_deref(),
        Some("model-a"),
        "dedup keeps A's fields"
    );
    assert_eq!(
        b.model.as_deref(),
        Some("model-b"),
        "dedup keeps B's fields"
    );
}

/// One synthetic full metadata snapshot for the deterministic latest-row
/// regression below.
#[derive(Clone)]
struct SnapshotRow<'a> {
    workspace_id: &'a str,
    session_id: &'a str,
    created_at: i64,
    last_active_at: i64,
    model: Option<&'a str>,
    role: Option<&'a str>,
    entry_count: i64,
    parent_session_id: Option<&'a str>,
    parent_task_id: Option<i64>,
    title: Option<&'a str>,
    pinned: Option<i64>,
    archived: Option<i64>,
    writer: Option<&'a str>,
}

impl<'a> SnapshotRow<'a> {
    fn new(workspace_id: &'a str, session_id: &'a str, last_active_at: i64) -> Self {
        Self {
            workspace_id,
            session_id,
            created_at: 0,
            last_active_at,
            model: None,
            role: None,
            entry_count: 0,
            parent_session_id: None,
            parent_task_id: None,
            title: None,
            pinned: None,
            archived: None,
            writer: None,
        }
    }

    /// The expected `SessionMeta` if this row is the latest for its session.
    fn meta(&self) -> SessionMeta {
        SessionMeta {
            session_id: self.session_id.to_owned(),
            created_at: us_to_datetime(self.created_at),
            last_active_at: us_to_datetime(self.last_active_at),
            model: self.model.map(str::to_owned),
            role: self.role.map(str::to_owned),
            entry_count: self.entry_count,
            parent_session_id: self.parent_session_id.map(str::to_owned),
            parent_task_id: self.parent_task_id,
            title: self.title.map(str::to_owned),
            pinned: self.pinned.map(|flag| flag == 1),
            archived: self.archived.map(|flag| flag == 1),
            acp_session_id: None,
            writer: self.writer.map(str::to_owned),
            label: None,
        }
    }

    async fn insert(&self, conn: &turso::Connection) {
        conn.execute(
            "INSERT INTO sessions \
             (workspace_id, session_id, created_at, last_active_at, model, \"role\", \
              entry_count, parent_session_id, parent_task_id, title, pinned, archived, writer) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            (
                self.workspace_id,
                self.session_id,
                self.created_at,
                self.last_active_at,
                self.model,
                self.role,
                self.entry_count,
                self.parent_session_id,
                self.parent_task_id,
                self.title,
                self.pinned,
                self.archived,
                self.writer,
            ),
        )
        .await
        .expect("insert synthetic metadata snapshot");
    }
}

/// Pins the latest-snapshot query shape: one full row per session chosen by
/// the indexed correlated `MAX(last_active_at)`, with the sidebar predicate
/// applied to that latest row. Raw rows make it deterministic — multiple
/// history versions (one inserted newest-first), two workspaces sharing a
/// session id with different maxima, every metadata column, a four-session
/// timestamp tie, and stale archived/parent states that must not resurface.
#[tokio::test]
async fn list_meta_correlated_max_keeps_latest_full_snapshot_per_tied_session() {
    let (_dir, path) = temp_db();
    let wid = workspace_id();
    let other_wid = format!("{wid}-other");
    let p = path.to_str().unwrap();
    let bound = format!("test-sql-correlated-{}", crate::session::new_id());
    let session = SqliteSession::connect(p, &wid, &bound).await.unwrap();

    let root_latest = SnapshotRow {
        created_at: 10,
        model: Some("a-model"),
        role: Some("main"),
        entry_count: 7,
        parent_task_id: Some(7),
        title: Some("a-title"),
        pinned: Some(1),
        archived: Some(0),
        writer: Some("writer-a"),
        ..SnapshotRow::new(&wid, "root-a", 300)
    };
    let arch_latest = SnapshotRow {
        created_at: 20,
        parent_session_id: Some("root-a"),
        archived: Some(1),
        writer: Some("writer-arch"),
        ..SnapshotRow::new(&wid, "arch-child", 250)
    };
    let live_latest = SnapshotRow {
        created_at: 30,
        parent_session_id: Some("root-a"),
        archived: Some(1),
        writer: Some("writer-live"),
        ..SnapshotRow::new(&wid, "live-child", 250)
    };
    let idle_latest = SnapshotRow {
        created_at: 40,
        parent_session_id: Some("root-a"),
        writer: Some("writer-idle"),
        ..SnapshotRow::new(&wid, "idle-child", 250)
    };
    let pin_latest = SnapshotRow {
        created_at: 50,
        pinned: Some(1),
        archived: Some(1),
        writer: Some("writer-pin"),
        ..SnapshotRow::new(&wid, "pin-arch", 250)
    };
    let other_latest = SnapshotRow {
        created_at: 60,
        model: Some("other-model"),
        writer: Some("writer-other"),
        ..SnapshotRow::new(&other_wid, "other-root", 400)
    };
    // Same session id in both workspaces, different maxima: the correlated
    // MAX must be scoped to the outer row's workspace. Without
    // `m.workspace_id = s.workspace_id` the wid probe would see 400 and drop
    // "shared" from the wid list entirely.
    let shared_latest = SnapshotRow {
        created_at: 70,
        title: Some("shared-title"),
        writer: Some("writer-shared"),
        ..SnapshotRow::new(&wid, "shared", 300)
    };
    let other_shared = SnapshotRow {
        created_at: 80,
        model: Some("other-shared-model"),
        writer: Some("writer-other-shared"),
        ..SnapshotRow::new(&other_wid, "shared", 400)
    };

    let rows = [
        // root-a: newest snapshot written FIRST, then two older versions —
        // picking the largest rowid instead of MAX(last_active_at) would
        // select t=200 and fail the field/timestamp assertions.
        root_latest.clone(),
        SnapshotRow::new(&wid, "root-a", 100),
        SnapshotRow::new(&wid, "root-a", 200),
        // arch-child: the old row is an unarchived root, the latest is an
        // archived child; the filter must read only the latest state.
        SnapshotRow::new(&wid, "arch-child", 100),
        arch_latest.clone(),
        // arch-child, live-child, idle-child and pin-arch tie at t=250.
        live_latest.clone(),
        SnapshotRow::new(&wid, "idle-child", 150),
        idle_latest.clone(),
        SnapshotRow::new(&wid, "pin-arch", 140),
        pin_latest.clone(),
        // Wid's "shared" ties root-a at t=300; the other workspace's
        // "shared" snapshot is newer (400) but must not leak into wid.
        shared_latest.clone(),
        // Other workspace: t=400 must never leak into the ws1 list.
        SnapshotRow::new(&other_wid, "other-root", 150),
        other_latest.clone(),
        other_shared.clone(),
    ];
    let conn = session.conn.lock().await.clone();
    for row in &rows {
        row.insert(&conn).await;
    }
    drop(conn);

    let mut expected = vec![
        arch_latest.meta(),
        idle_latest.meta(),
        live_latest.meta(),
        pin_latest.meta(),
        root_latest.meta(),
        shared_latest.meta(),
    ];
    expected.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    let pick = |ids: &[&str]| {
        expected
            .iter()
            .filter(|meta| ids.contains(&meta.session_id.as_str()))
            .cloned()
            .collect::<Vec<_>>()
    };

    let mut actual = session.list_meta().await.unwrap();
    assert!(
        actual
            .windows(2)
            .all(|w| w[0].last_active_at >= w[1].last_active_at),
        "ORDER BY last_active_at DESC holds across the four-session tie"
    );
    actual.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    assert_eq!(
        actual, expected,
        "every latest snapshot keeps all 12 metadata fields, one row per session"
    );

    // Sidebar filter on the LIVE set: root-a/pin-arch are pinned,
    // live-child is live, shared is an unarchived root, while the archived
    // and idle children drop out.
    let live: HashSet<String> = ["live-child".to_owned()].into_iter().collect();
    let (mut filtered, diagnostic) = session.list_meta_diagnostic(Some(&live)).await.unwrap();
    filtered.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    assert_eq!(
        filtered,
        pick(&["live-child", "pin-arch", "root-a", "shared"])
    );
    assert_eq!(diagnostic.logical_rows, 4);

    // A live archived child is still live: liveness overrides the latest
    // archived/parent state, never the older unarchived root row.
    let live: HashSet<String> = ["arch-child".to_owned()].into_iter().collect();
    let (mut filtered, _) = session.list_meta_diagnostic(Some(&live)).await.unwrap();
    filtered.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    assert_eq!(
        filtered,
        pick(&["arch-child", "pin-arch", "root-a", "shared"])
    );

    // Workspace scoping: the other workspace sees only its own latest rows.
    let other_bound = format!("test-sql-correlated-other-{}", crate::session::new_id());
    let other = SqliteSession::connect(p, &other_wid, &other_bound)
        .await
        .unwrap();
    let mut other_actual = other.list_meta().await.unwrap();
    other_actual.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    let mut other_expected = vec![other_latest.meta(), other_shared.meta()];
    other_expected.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    assert_eq!(
        other_actual, other_expected,
        "the other workspace's own 400 max wins; wid's 300 shared row is invisible there"
    );
}

#[tokio::test]
async fn sessions_meta_same_microsecond_insert_collides_loudly() {
    // The SQLite PK carries last_active_at: two snapshots of the SAME
    // session at the same microsecond (only possible across processes —
    // `next_event_time_us` is strictly monotonic within one) must fail
    // loudly instead of silently overwriting, per the table's documented
    // contract.
    let (_dir, session, sid) = fresh_session().await;
    session
        .create_meta(&sid, Some("model-x"), None, None, None, None)
        .await
        .unwrap();

    // Re-insert a row with the SAME (workspace, session, last_active_at).
    let tied_ts = datetime_to_us(session.audit_meta(&sid).await.unwrap()[0].last_active_at);
    let conn = session.conn.lock().await;
    let dup = conn
        .execute(
            "INSERT INTO sessions \
             (workspace_id, session_id, created_at, last_active_at) \
             VALUES (?1, ?2, ?3, ?3)",
            (
                session.workspace_id.as_str(),
                session.session_id.as_str(),
                tied_ts,
            ),
        )
        .await;
    drop(conn);
    assert!(
        dup.is_err(),
        "same-session same-microsecond snapshot must collide on the PK"
    );

    // The failed insert changed nothing: the audit trail still holds the
    // single creation row.
    assert_eq!(
        session.audit_meta(&sid).await.unwrap().len(),
        1,
        "collision must not mutate the audit trail"
    );
}

#[tokio::test]
async fn sessions_meta_backfill_is_idempotent() {
    let (_dir, session, sid) = fresh_session().await;
    let entries = test_entries();

    // Pre-table session: transcript rows, no metadata rows.
    session.append(&entries[..3]).await.unwrap();
    assert!(session.audit_meta(&sid).await.unwrap().is_empty());

    session.backfill_sessions().await.unwrap();
    let list = session.list_meta().await.unwrap();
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

#[tokio::test]
async fn sessions_meta_backfill_skips_sessions_with_rows() {
    // A session that already has a meta row is skipped by backfill even
    // though it also has entries.
    let (_dir, session, sid) = fresh_session().await;
    let entries = test_entries();
    session.append(&entries[..2]).await.unwrap();
    session
        .create_meta(&sid, Some("m"), Some("main"), None, None, None)
        .await
        .unwrap();
    session.backfill_sessions().await.unwrap();
    let mine: Vec<_> = session
        .list_meta()
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.session_id == sid)
        .collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(
        mine[0].model.as_deref(),
        Some("m"),
        "existing row untouched"
    );
    assert_eq!(mine[0].entry_count, 2);
}

// ----------------------------------------------------------------------
// rewrite is a no-op
// ----------------------------------------------------------------------

#[tokio::test]
async fn rewrite_is_a_noop() {
    let (_dir, session, _sid) = fresh_session().await;
    let entries = test_entries();
    session.append(&entries[..2]).await.unwrap();
    session
        .rewrite(&[Message::User {
            content: "replacement".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into()])
        .await
        .unwrap();
    // The transcript is untouched.
    let loaded = session.load().await.unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0], entries[0]);
}

#[tokio::test]
async fn located_pages_match_segment_pages_and_keep_winning_physical_keys() {
    let (_dir, session, _sid) = fresh_session().await;
    let compaction = |summary: &str| SessionEntry::Compaction {
        summary: summary.into(),
        retained: vec![],
        current_prompt_at: None,
        no_current_prompt: false,
    };
    let user = |text: &str| {
        Message::User {
            content: text.into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into()
    };
    let original = vec![
        user("zero"),
        compaction("one"),
        user("two"),
        user("three"),
        compaction("four"),
        user("five"),
        user("six"),
    ];
    session.append(&original).await.unwrap();

    // The replacement's later event time makes it the logical seq-2 winner,
    // while its event time is deliberately unrelated to seq ordering.
    let replacement = user("two replacement");
    let replacement_time = next_event_time_us();
    let conn = session.conn.lock().await;
    conn.execute(
        "INSERT INTO session_entries \
         (workspace_id, session_id, seq, event_time_us, entry_kind, payload, schema_version, is_error) \
         VALUES (?1, ?2, 2, ?3, ?4, ?5, 1, 0)",
        (
            session.workspace_id.as_str(),
            session.session_id.as_str(),
            replacement_time,
            entry_kind(&replacement),
            serde_json::to_string(&replacement).unwrap(),
        ),
    )
    .await
    .unwrap();
    drop(conn);

    // Head [4, ∞), bounded to its newest two rows.
    let (located_head, located_head_cursor) =
        session.load_older_located(i64::MAX, Some(2)).await.unwrap();
    assert_eq!(
        located_head
            .iter()
            .map(|(_, entry)| entry)
            .collect::<Vec<_>>(),
        vec![&user("five"), &user("six")]
    );
    assert_eq!(located_head_cursor, Some(5));

    // The next page first returns the opening compaction, then the middle
    // segment. The winner's location must pin the newer physical record.
    let (opening, opening_cursor) = session
        .load_older_located(located_head_cursor.unwrap(), Some(2))
        .await
        .unwrap();
    assert_eq!(opening.len(), 1);
    assert_eq!(opening[0].1, compaction("four"));
    assert_eq!(opening_cursor, Some(4));
    let (middle, middle_cursor) = session
        .load_older_located(opening_cursor.unwrap(), Some(2))
        .await
        .unwrap();
    assert_eq!(
        middle.iter().map(|(_, entry)| entry).collect::<Vec<_>>(),
        vec![&user("three"), &replacement],
        "winning event-time order is preserved within the bounded middle page"
    );
    assert_eq!(middle_cursor, Some(2));
    assert!(matches!(
        middle[1].0.key,
        LocatedKey::Sqlite { seq: 2, event_time_us } if event_time_us == replacement_time
    ));
}

#[tokio::test]
async fn located_pages_keep_sparse_seq_contents_and_cursors() {
    let (_dir, session, _sid) = fresh_session().await;
    let user = |text: &str| {
        Message::User {
            content: text.into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into()
    };
    let entries = vec![user("zero"), user("one"), user("two"), user("three")];
    session.append(&entries).await.unwrap();

    // Make the physical sequence sparse without changing the logical entry
    // order: 0, 10, 40, 90. Paging must use the actual oldest seq cursor,
    // not an assumed contiguous offset.
    let conn = session.conn.lock().await;
    for (old, new) in [(1_i64, 10_i64), (2, 40), (3, 90)] {
        conn.execute(
            "UPDATE session_entries SET seq = ?1 WHERE workspace_id = ?2 AND session_id = ?3 AND seq = ?4",
            (new, session.workspace_id.as_str(), session.session_id.as_str(), old),
        )
        .await
        .unwrap();
    }
    drop(conn);

    let (page1, cursor1) = session.load_older_located(i64::MAX, Some(2)).await.unwrap();
    assert_eq!(
        page1.iter().map(|(_, entry)| entry).collect::<Vec<_>>(),
        vec![&entries[2], &entries[3]]
    );
    assert_eq!(cursor1, Some(40));

    let (page2, cursor2) = session
        .load_older_located(cursor1.unwrap(), Some(2))
        .await
        .unwrap();
    assert_eq!(
        page2.iter().map(|(_, entry)| entry).collect::<Vec<_>>(),
        vec![&entries[0], &entries[1]]
    );
    assert_eq!(cursor2, None);
}

#[test]
fn located_sqlite_paged_query_is_deduplicated_and_limited_in_sql() {
    let source = include_str!("session_sqlite.rs");
    // Paged winners are selected as keys only with the LIMIT applied to
    // DISTINCT seqs; payload rows are fetched per winning key by primary
    // key. The old full-session self-join must be gone.
    assert!(source.contains("SELECT seq, MAX(event_time_us) AS me FROM session_entries"));
    assert!(source.contains("GROUP BY seq ORDER BY seq DESC LIMIT ?5"));
    assert!(source.contains("GROUP BY seq ORDER BY seq DESC LIMIT ?4"));
    assert!(source.contains("AND seq = ?3 AND event_time_us = ?4"));
    assert!(!source.contains("ON t.seq = g.seq"));
}

/// Winner-key selection + per-key PK payload reads must preserve the
/// logical contract: multiple distinct (sparse) seqs, same-seq retry
/// versions with newer event times (the newest payload wins and the old
/// version is never returned), and a continuous paged chain that visits
/// every distinct seq exactly once.
#[tokio::test]
async fn winner_key_loaders_fold_retries_across_sparse_seqs_and_page_continuously() {
    let (_dir, session, _sid) = fresh_session().await;
    let user = |text: &str| -> SessionEntry {
        Message::User {
            content: text.into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into()
    };
    let original: Vec<SessionEntry> = ["m0", "m1", "m2", "m3", "m4", "m5"]
        .into_iter()
        .map(user)
        .collect();
    session.append(&original).await.unwrap();

    // Retry versions for seqs 2 and 5 with strictly newer event times and a
    // DIFFERENT payload: the newer row wins, the old one must never appear.
    let two_v2 = user("two-v2");
    let five_v2 = user("five-v2");
    let two_v2_time = next_event_time_us();
    let five_v2_time = next_event_time_us();
    {
        let conn = session.conn.lock().await;
        for (seq, et, entry) in [
            (2_i64, two_v2_time, &two_v2),
            (5_i64, five_v2_time, &five_v2),
        ] {
            conn.execute(
                "INSERT INTO session_entries \
                 (workspace_id, session_id, seq, event_time_us, entry_kind, payload, \
                  schema_version, is_error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 0)",
                (
                    session.workspace_id.as_str(),
                    session.session_id.as_str(),
                    seq,
                    et,
                    entry_kind(entry),
                    serde_json::to_string(entry).unwrap(),
                ),
            )
            .await
            .unwrap();
        }
        // Make the physical seqs sparse: 0, 10, 2, 3, 30, 5.
        for (old, new) in [(1_i64, 10_i64), (4_i64, 30_i64)] {
            conn.execute(
                "UPDATE session_entries SET seq = ?1 \
                 WHERE workspace_id = ?2 AND session_id = ?3 AND seq = ?4",
                (
                    new,
                    session.workspace_id.as_str(),
                    session.session_id.as_str(),
                    old,
                ),
            )
            .await
            .unwrap();
        }
    }

    // Canonical order is winning event_time ASC, seq ASC: seq 2's newer
    // version moved to the end of the order.
    let expected_first = vec![
        original[0].clone(),
        original[1].clone(),
        original[3].clone(),
        original[4].clone(),
    ];
    assert_eq!(
        session.load_first(4).await.unwrap(),
        expected_first,
        "load_first keeps the canonical winning order"
    );
    let first_all = session.load_first(6).await.unwrap();
    assert_eq!(
        first_all,
        vec![
            original[0].clone(),
            original[1].clone(),
            original[3].clone(),
            original[4].clone(),
            two_v2.clone(),
            five_v2.clone(),
        ],
        "load_first returns one logical row per seq, latest version only"
    );
    assert!(
        !first_all.contains(&original[2]) && !first_all.contains(&original[5]),
        "superseded versions must never be returned by load_first"
    );
    assert!(session.load_first(0).await.unwrap().is_empty());

    // Page the whole session two distinct seqs per page (sparse seqs, so
    // the cursors are real seqs: 10, then 3, then None at seq 0).
    let (page1, cursor1) = session.load_older_located(i64::MAX, Some(2)).await.unwrap();
    assert_eq!(
        page1.iter().map(|(_, e)| e.clone()).collect::<Vec<_>>(),
        vec![original[1].clone(), original[4].clone()],
        "page 1 returns the newest two distinct seqs in event-time order"
    );
    assert_eq!(cursor1, Some(10));

    let (page2, cursor2) = session
        .load_older_located(cursor1.unwrap(), Some(2))
        .await
        .unwrap();
    assert_eq!(
        page2.iter().map(|(_, e)| e.clone()).collect::<Vec<_>>(),
        vec![original[3].clone(), five_v2.clone()],
        "page 2 folds the retried seq 5 to its newer version"
    );
    assert_eq!(cursor2, Some(3));

    let (page3, cursor3) = session
        .load_older_located(cursor2.unwrap(), Some(2))
        .await
        .unwrap();
    assert_eq!(
        page3.iter().map(|(_, e)| e.clone()).collect::<Vec<_>>(),
        vec![original[0].clone(), two_v2.clone()],
        "page 3 folds the retried seq 2 to its newer version"
    );
    assert_eq!(cursor3, None, "seq 0 ends the paged chain");
    assert!(
        matches!(
            page3[1].0.key,
            LocatedKey::Sqlite {
                seq: 2,
                event_time_us,
            } if event_time_us == two_v2_time
        ),
        "the located key pins the winning event_time"
    );

    // Exactly-once coverage of the six logical entries, no old versions.
    let mut seen: Vec<SessionEntry> = Vec::new();
    seen.extend(page1.into_iter().map(|(_, e)| e));
    seen.extend(page2.into_iter().map(|(_, e)| e));
    seen.extend(page3.into_iter().map(|(_, e)| e));
    assert_eq!(seen.len(), 6, "paged chain loses or repeats no seq");
    for want in [
        &original[0],
        &original[1],
        &original[3],
        &original[4],
        &two_v2,
        &five_v2,
    ] {
        assert!(seen.contains(want), "missing logical entry: {want:?}");
    }
    assert!(
        !seen.contains(&original[2]) && !seen.contains(&original[5]),
        "superseded versions must never be returned by the paged loader"
    );
}

/// Existing databases created before the kind index existed get it back on
/// the next connect, and reconnect stays idempotent.
#[tokio::test]
async fn connect_creates_kind_index_and_backfills_existing_database() {
    async fn has_kind_index(session: &SqliteSession) -> bool {
        let conn = session.conn.lock().await;
        let mut rows = conn
            .query("PRAGMA index_list(session_entries)", ())
            .await
            .unwrap();
        let mut found = false;
        while let Some(row) = rows.next().await.unwrap() {
            if row.get_value(1).unwrap().as_text().map(String::as_str)
                == Some("idx_session_entries_kind")
            {
                found = true;
            }
        }
        found
    }

    let source = include_str!("session_sqlite.rs");
    assert!(
        source.contains(
            "ON session_entries (workspace_id, session_id, entry_kind, seq, event_time_us)"
        ),
        "index covers the kind-filtered probe prefix"
    );

    let (dir, path) = temp_db();
    let sid = format!("test-sql-kind-index-{}", crate::session::new_id());
    let p = path.to_str().unwrap();
    let session = SqliteSession::connect(p, &workspace_id(), &sid)
        .await
        .unwrap();
    assert!(
        has_kind_index(&session).await,
        "fresh database gets the index"
    );

    // Simulate a database created before the index existed.
    {
        let conn = session.conn.lock().await;
        conn.execute("DROP INDEX idx_session_entries_kind", ())
            .await
            .unwrap();
    }
    assert!(
        !has_kind_index(&session).await,
        "precondition: the simulated legacy database has no kind index"
    );
    drop(session);

    let session = SqliteSession::connect(p, &workspace_id(), &sid)
        .await
        .unwrap();
    assert!(
        has_kind_index(&session).await,
        "connect backfills the index on an existing database"
    );
    let again = SqliteSession::connect(p, &workspace_id(), &sid)
        .await
        .unwrap();
    assert!(
        has_kind_index(&again).await,
        "reconnect is idempotent with the index present"
    );
    drop((dir, session, again));
}

/// Zero-copy fork on SQLite: the child's store holds ONE marker row (the
/// parent's entries are never copied), and the marker-aware load reads the
/// source prefix read-only and prepends it in memory.
#[tokio::test]
async fn zero_copy_fork_child_stores_one_marker_row_and_loads_the_prefix() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let source = SessionStore::connect(&backend, root, "sql-parent")
        .await
        .unwrap();
    let entries: Vec<SessionEntry> = vec![
        Message::User {
            content: "q0".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a0".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        Message::User {
            content: "q1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a1".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    let parent_locations = source
        .append_located(root, "sql-parent", &entries)
        .await
        .unwrap();
    let pinned = &parent_locations[3];
    let marker = SessionEntry::ForkedFrom {
        source: "sql-parent".into(),
        at: Some(4),
        event_time: pinned.key.event_time_us(),
        seq: Some(pinned.key.seq()),
    };

    let child = SessionStore::connect(&backend, root, "sql-fork")
        .await
        .unwrap();
    child
        .append(root, "sql-fork", std::slice::from_ref(&marker))
        .await
        .unwrap();
    assert_eq!(
        child.count_entries(root, "sql-fork").await.unwrap(),
        1,
        "the child row set is the marker alone"
    );

    let resolved = child.load_fork_located(root, "sql-fork").await.unwrap();
    assert_eq!(resolved.inherited, 4);
    assert_eq!(resolved.entries[..4], entries[..]);
    assert_eq!(resolved.entries[4], marker);
    assert!(
        resolved.locations[..4].iter().all(Option::is_none),
        "inherited entries carry no child location"
    );
    assert!(resolved.locations[4].is_some());

    // A later parent append stays invisible to the fork.
    source
        .append(
            root,
            "sql-parent",
            &[Message::User {
                content: "late q".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }
            .into()],
        )
        .await
        .unwrap();
    let again = child.load_fork_located(root, "sql-fork").await.unwrap();
    assert_eq!(again.entries[..5], resolved.entries[..5]);
    assert_eq!(again.entries.len(), 5);

    // A moved fork point (a `seq` the source no longer has at `at`) fails
    // closed instead of inheriting a different prefix.
    let bad = SessionStore::connect(&backend, root, "sql-bad-fork")
        .await
        .unwrap();
    bad.append(
        root,
        "sql-bad-fork",
        &[SessionEntry::ForkedFrom {
            source: "sql-parent".into(),
            at: Some(4),
            event_time: None,
            seq: Some(999),
        }],
    )
    .await
    .unwrap();
    let error = bad
        .load_fork_located(root, "sql-bad-fork")
        .await
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("sql-parent"), "{message}");
    assert!(
        message.contains("no longer matches the marker"),
        "{message}"
    );
}

/// Default fork CREATION reads only the source's physical HEAD: a row before
/// the last compaction that cannot even be decoded must not be touched by the
/// cut selection (a full transcript load would fail closed on it).
#[tokio::test]
async fn default_fork_cut_and_head_creation_read_only_the_physical_head() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let source = SessionStore::connect(&backend, root, "poison-parent")
        .await
        .unwrap();
    // seq 0 is an UNDECODABLE payload: reading it is a hard error on every
    // backend that decodes rows.
    {
        let SessionStore::Sqlite { session, .. } = &source else {
            panic!("expected the sqlite backend");
        };
        let session = session.lock().await;
        let conn = session.conn.lock().await;
        conn.execute(
            "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,0,?3,'message','not-json',1,0)",
            (
                derive_workspace_id(root),
                "poison-parent",
                crate::session_store::next_event_time_us(),
            ),
        )
        .await
        .unwrap();
    }
    let rows: Vec<SessionEntry> = vec![
        SessionEntry::Compaction {
            summary: "sum".into(),
            retained: vec![],
            current_prompt_at: None,
            no_current_prompt: false,
        },
        Message::User {
            content: "q1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a1".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    {
        // The normal append cursor starts at 0; place these rows ABOVE the
        // poisoned one so the head is [compaction, a1].
        let SessionStore::Sqlite { session, .. } = &source else {
            panic!("expected the sqlite backend");
        };
        let session = session.lock().await;
        let conn = session.conn.lock().await;
        for (offset, entry) in rows.iter().enumerate() {
            let seq = offset as i64 + 1;
            conn.execute(
                "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,?3,?4,?5,?6,1,0)",
                (
                    derive_workspace_id(root),
                    "poison-parent",
                    seq,
                    crate::session_store::next_event_time_us(),
                    crate::session_store::entry_kind(entry),
                    serde_json::to_string(entry).unwrap(),
                ),
            )
            .await
            .unwrap();
        }
    }

    // The default cut comes from the head: no decode of seq 0.
    let cut = source
        .default_fork_cut(root, "poison-parent")
        .await
        .expect("the default cut must not read the pre-compaction rows");
    assert_eq!(cut.owner, "poison-parent");
    assert_eq!(cut.key.seq(), 3, "the pinned row is the head's boundary");
    assert_eq!(cut.context, rows[..], "context = compaction + the cut turn");

    // Head-oriented initialization of the resulting child (its marker is
    // written by the producer) also stays inside the head.
    let marker = SessionEntry::ForkedFrom {
        source: cut.owner.clone(),
        at: None,
        event_time: cut.key.event_time_us(),
        seq: Some(cut.key.seq()),
    };
    let child = SessionStore::connect(&backend, root, "poison-fork")
        .await
        .unwrap();
    child
        .append(root, "poison-fork", std::slice::from_ref(&marker))
        .await
        .unwrap();
    let loaded = child
        .load_fork_head_located(root, "poison-fork")
        .await
        .expect("the head-oriented load must not read the ancestor's whole log");
    assert_eq!(loaded.inherited, 3, "compaction + q1 + a1");
    assert_eq!(loaded.entries[..3], rows[..]);
    // Older audit rows start BELOW the compaction that opens the context.
    assert_eq!(loaded.next_older, Some(("poison-parent".into(), 1)));
}

/// A pinned (owner + key) marker on SQL: the cut may sit BEHIND the owner's
/// newest compaction, so the loader pages older segments until the segment
/// holding the pinned row, then inherits from that segment's own compaction.
#[tokio::test]
async fn sqlite_pinned_fork_marker_pages_to_the_segment_holding_the_cut() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let source = SessionStore::connect(&backend, root, "pin-parent")
        .await
        .unwrap();
    let rows: Vec<SessionEntry> = vec![
        Message::User {
            content: "q0".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a0".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        SessionEntry::Compaction {
            summary: "sum 0..2".into(),
            retained: vec![],
            current_prompt_at: None,
            no_current_prompt: false,
        },
        Message::User {
            content: "q1".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a1".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
        SessionEntry::Compaction {
            summary: "sum 2..5".into(),
            retained: vec![],
            current_prompt_at: None,
            no_current_prompt: false,
        },
        Message::User {
            content: "q2".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a2".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    let locations = source
        .append_located(root, "pin-parent", &rows)
        .await
        .unwrap();
    // seqs 0..8; the newest compaction is seq 5, so a cut at seq 3 (q1) is in
    // the middle segment [2, 5).
    let pinned = &locations[3];
    assert_eq!(pinned.key.seq(), 3);

    let marker = SessionEntry::ForkedFrom {
        source: "pin-parent".into(),
        at: None,
        event_time: pinned.key.event_time_us(),
        seq: Some(pinned.key.seq()),
    };
    let child = SessionStore::connect(&backend, root, "pin-fork")
        .await
        .unwrap();
    child
        .append(root, "pin-fork", std::slice::from_ref(&marker))
        .await
        .unwrap();
    let resolved = child.load_fork_located(root, "pin-fork").await.unwrap();
    // The context starts at the compaction AT OR BEFORE the cut (seq 2), not
    // at the owner's newest one (seq 5) and not at the session start.
    assert_eq!(resolved.inherited, 2);
    assert_eq!(resolved.entries[..2], rows[2..4]);
    assert_eq!(resolved.entries[2], marker);
    assert!(resolved.locations[..2].iter().all(Option::is_none));
    assert!(resolved.locations[2].is_some());
}

/// The SQL backends pin `seq` AND `event_time`: a marker whose pinned row was
/// overwritten at the same seq fails closed instead of inheriting a different
/// entry. Sparse `seq`s (gaps) are not a reason to reject anything.
#[tokio::test]
async fn sqlite_pinned_fork_marker_rejects_a_timestamp_mismatch_and_tolerates_gaps() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let source = SessionStore::connect(&backend, root, "gap-parent")
        .await
        .unwrap();
    let location = source
        .append_located(
            root,
            "gap-parent",
            &[
                Message::User {
                    content: "q0".into(),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                }
                .into(),
                Message::Assistant(AssistantMessage {
                    content: Some("a0".into()),
                    tool_calls: vec![],
                    reasoning: None,
                })
                .into(),
            ],
        )
        .await
        .unwrap();
    let cut = &location[1];
    let marker = SessionEntry::ForkedFrom {
        source: "gap-parent".into(),
        at: None,
        event_time: cut.key.event_time_us(),
        seq: Some(cut.key.seq()),
    };
    let child = SessionStore::connect(&backend, root, "gap-fork")
        .await
        .unwrap();
    child
        .append(root, "gap-fork", std::slice::from_ref(&marker))
        .await
        .unwrap();
    let resolved = child.load_fork_located(root, "gap-fork").await.unwrap();
    assert_eq!(resolved.inherited, 2);

    // Same seq, a different physical version: the timestamp no longer matches.
    let stale = SessionEntry::ForkedFrom {
        source: "gap-parent".into(),
        at: None,
        event_time: Some(cut.key.event_time_us().unwrap() - 1),
        seq: Some(cut.key.seq()),
    };
    let bad = SessionStore::connect(&backend, root, "gap-bad")
        .await
        .unwrap();
    bad.append(root, "gap-bad", std::slice::from_ref(&stale))
        .await
        .unwrap();
    let error = bad.load_fork_located(root, "gap-bad").await.unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("gap-parent"), "{message}");
    assert!(message.contains("moved to event_time"), "{message}");

    // A pinned row that only exists behind a `seq` GAP still resolves: the
    // child's own rows are sparse (goal at seq 0, marker at seq 10) and its
    // cut points at the parent's row 1.
    let sparse_marker = SessionEntry::ForkedFrom {
        source: "gap-parent".into(),
        at: None,
        event_time: cut.key.event_time_us(),
        seq: Some(cut.key.seq()),
    };
    let sparse = SessionStore::connect(&backend, root, "gap-sparse")
        .await
        .unwrap();
    {
        let SessionStore::Sqlite { session, .. } = &sparse else {
            panic!("expected the sqlite backend");
        };
        let goal = serde_json::to_string(&SessionEntry::GoalUpdated { goal: None }).unwrap();
        let marker_payload = serde_json::to_string(&sparse_marker).unwrap();
        let session = session.lock().await;
        let conn = session.conn.lock().await;
        for (seq, kind, payload) in [
            (0i64, "goal_updated", goal),
            (10i64, "forked_from", marker_payload),
        ] {
            conn.execute(
                "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,?3,?4,?5,?6,1,0)",
                (
                    derive_workspace_id(root),
                    "gap-sparse",
                    seq,
                    crate::session_store::next_event_time_us(),
                    kind,
                    payload,
                ),
            )
            .await
            .unwrap();
        }
    }
    let resolved = sparse.load_fork_located(root, "gap-sparse").await.unwrap();
    assert_eq!(resolved.inherited, 2);
    assert_eq!(resolved.entries.len(), 4, "prefix + goal + marker");
}

/// `load_head_page_located` must stay BOUNDED for an ordinary SQL session
/// (the leading-marker probe reads only the oldest rows) while a zero-copy
/// fork child still resolves its inherited prefix as one cursorless page.
#[tokio::test]
async fn head_page_probe_keeps_ordinary_sql_pages_bounded_and_resolves_forks() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let source = SessionStore::connect(&backend, root, "sql-head-parent")
        .await
        .unwrap();
    let entries: Vec<SessionEntry> = (0..40)
        .map(|i| {
            Message::User {
                content: format!("m{i}"),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }
            .into()
        })
        .collect();
    source
        .append(root, "sql-head-parent", &entries)
        .await
        .unwrap();

    // An ordinary session: the bounded physical page (2 newest rows + a
    // cursor), NOT the whole 40-entry transcript with no cursor.
    let page = source
        .load_head_page_located(root, "sql-head-parent", Some(2))
        .await
        .unwrap();
    assert_eq!(page.entries.len(), 2, "the page stays bounded");
    assert_eq!(page.entries, entries[38..].to_vec());
    assert!(page.next_before_seq.is_some(), "a physical cursor is kept");

    // A fork child of it: the inherited prefix is resolved and served as one
    // complete page with no cursor.
    let marker = SessionEntry::ForkedFrom {
        source: "sql-head-parent".into(),
        at: Some(40),
        event_time: None,
        seq: Some(39),
    };
    let child = SessionStore::connect(&backend, root, "sql-head-fork")
        .await
        .unwrap();
    child
        .append(root, "sql-head-fork", std::slice::from_ref(&marker))
        .await
        .unwrap();
    let page = child
        .load_head_page_located(root, "sql-head-fork", Some(2))
        .await
        .unwrap();
    assert_eq!(page.entries.len(), 41, "inherited prefix + marker");
    assert_eq!(page.entries[..40], entries[..]);
    assert_eq!(page.next_before_seq, None, "no child seq to page by");
    assert!(page.locations[..40].iter().all(Option::is_none));
    assert!(page.locations[40].is_some());
}

/// The head-page marker probe reads the oldest LOGICAL rows. Duplicate
/// physical versions at `seq = 2` consume a physical LIMIT in a segment page,
/// which would hide a leading marker at `seq = 0`; the bounded logical probe
/// folds same-seq winners first, so detection still succeeds.
#[tokio::test]
async fn head_page_probe_folds_duplicate_versions_before_the_physical_limit() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let source = SessionStore::connect(&backend, root, "dup-parent")
        .await
        .unwrap();
    let parent: Vec<SessionEntry> = vec![
        Message::User {
            content: "q0".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a0".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    source.append(root, "dup-parent", &parent).await.unwrap();
    let marker = SessionEntry::ForkedFrom {
        source: "dup-parent".into(),
        at: Some(2),
        event_time: None,
        seq: Some(1),
    };
    let own: SessionEntry = Message::User {
        content: "own".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into();
    let child = SessionStore::connect(&backend, root, "dup-fork")
        .await
        .unwrap();
    child
        .append(root, "dup-fork", std::slice::from_ref(&marker))
        .await
        .unwrap();
    child
        .append(root, "dup-fork", std::slice::from_ref(&own))
        .await
        .unwrap();
    // Two retry versions of seq 2 (same payload, newer event time): a
    // physical-LIMIT page would spend its slots on these.
    let SessionStore::Sqlite { session, .. } = &child else {
        panic!("expected the sqlite backend");
    };
    {
        let raw = serde_json::to_string(&own).unwrap();
        let session = session.lock().await;
        let conn = session.conn.lock().await;
        for _ in 0..2 {
            conn.execute(
                "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,2,?3,'message',?4,1,0)",
                (
                    crate::session_store::derive_workspace_id(root),
                    "dup-fork",
                    crate::session_store::next_event_time_us(),
                    raw.clone(),
                ),
            )
            .await
            .unwrap();
        }
    }
    let first = session.lock().await.load_first(3).await.unwrap();
    assert_eq!(first.len(), 3, "three LOGICAL rows: {first:?}");
    assert_eq!(first[0], marker);
    assert_eq!(first[1], own);
    assert_eq!(first[2], own, "the seq-2 winner survives the fold");
    // Hence the probe still detects the leading marker, and the head page
    // resolves the fork (inherited prefix + marker) instead of a physical page.
    let page = child
        .load_head_page_located(root, "dup-fork", Some(1))
        .await
        .unwrap();
    assert_eq!(page.entries.len(), 5, "2 inherited + 3 child rows");
    assert_eq!(page.entries[..2], parent[..]);
    assert_eq!(page.entries[2], marker);
    assert_eq!(page.next_before_seq, None);
}

/// Sequences can be SPARSE: a child may store its `GoalUpdated` at seq 0 and
/// its `ForkedFrom` marker at seq 10. A numeric `seq < n` probe cutoff would
/// see only the goal and bypass resolution, losing the inherited prefix; the
/// bounded logical probe orders by winning `event_time`, so it still finds the
/// marker and the head page resolves the fork with no cursor.
#[tokio::test]
async fn head_page_probe_finds_a_marker_beyond_a_sparse_seq() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let source = SessionStore::connect(&backend, root, "sparse-parent")
        .await
        .unwrap();
    let parent: Vec<SessionEntry> = vec![
        Message::User {
            content: "q0".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }
        .into(),
        Message::Assistant(AssistantMessage {
            content: Some("a0".into()),
            tool_calls: vec![],
            reasoning: None,
        })
        .into(),
    ];
    source.append(root, "sparse-parent", &parent).await.unwrap();

    let goal = SessionEntry::GoalUpdated { goal: None };
    let marker = SessionEntry::ForkedFrom {
        source: "sparse-parent".into(),
        at: Some(2),
        event_time: None,
        seq: Some(1),
    };
    let child = SessionStore::connect(&backend, root, "sparse-fork")
        .await
        .unwrap();
    {
        // Sparse physical layout: goal at seq 0, marker at seq 10, with
        // increasing event times so the canonical order is goal → marker.
        let goal_payload = serde_json::to_string(&goal).unwrap();
        let marker_payload = serde_json::to_string(&marker).unwrap();
        let SessionStore::Sqlite { session, .. } = &child else {
            panic!("expected the sqlite backend");
        };
        let session = session.lock().await;
        let conn = session.conn.lock().await;
        conn.execute(
            "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,0,?3,'goal_updated',?4,1,0)",
            (
                crate::session_store::derive_workspace_id(root),
                "sparse-fork",
                crate::session_store::next_event_time_us(),
                goal_payload,
            ),
        )
        .await
        .unwrap();
        conn.execute(
            "INSERT INTO session_entries (workspace_id,session_id,seq,event_time_us,entry_kind,payload,schema_version,is_error) VALUES (?1,?2,10,?3,'forked_from',?4,1,0)",
            (
                crate::session_store::derive_workspace_id(root),
                "sparse-fork",
                crate::session_store::next_event_time_us(),
                marker_payload,
            ),
        )
        .await
        .unwrap();
    }

    let first = {
        let SessionStore::Sqlite { session, .. } = &child else {
            panic!("expected the sqlite backend");
        };
        session.lock().await.load_first(3).await.unwrap()
    };
    assert_eq!(first, vec![goal.clone(), marker.clone()]);

    let page = child
        .load_head_page_located(root, "sparse-fork", Some(1))
        .await
        .unwrap();
    assert_eq!(
        page.entries,
        vec![parent[0].clone(), parent[1].clone(), goal, marker],
        "the inherited prefix is resolved despite the sparse marker seq"
    );
    assert_eq!(page.next_before_seq, None, "no child seq to page by");
    assert!(page.locations[..2].iter().all(Option::is_none));
    assert!(page.locations[2..].iter().all(Option::is_some));
}

// --- `GET /api/sessions/{id}/history` head page: seq-interval widening ----
//
// A compaction's `retained` field is a PROVIDER projection (bounded request
// copies, synthetic `INTERRUPTED` results, no `Error`/`GoalUpdated` rows), so
// no row count derived from it names the original pre-compaction rows. The
// head page is therefore widened into the CONTIGUOUS seq interval that starts
// right after the PREVIOUS compaction row (never crossing it) and ends at the
// newest row, trimmed by `limit` — the compaction + post rows are the newest
// rows, so they keep their budget. The cursor is the MINIMUM included seq,
// never the first displayed row: rows are displayed in event-time order.

fn tail_user(content: &str) -> SessionEntry {
    Message::User {
        content: content.into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
    .into()
}

fn tail_assistant(content: &str) -> SessionEntry {
    Message::Assistant(AssistantMessage {
        content: Some(content.into()),
        tool_calls: vec![],
        reasoning: None,
    })
    .into()
}

/// An assistant turn that REQUESTS `ids` (a tool batch).
fn tail_tool_call(ids: &[&str]) -> SessionEntry {
    Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: ids
            .iter()
            .map(|id| crate::agent::ToolCall {
                id: (*id).into(),
                name: "bash".into(),
                arguments: "{}".into(),
            })
            .collect(),
        reasoning: None,
    })
    .into()
}

fn tail_tool_result(id: &str, content: &str) -> SessionEntry {
    Message::Tool {
        call_id: id.into(),
        name: "bash".into(),
        content: content.into(),
        images: vec![],
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    }
    .into()
}

fn tail_compaction(summary: &str, retained: Vec<Message>) -> SessionEntry {
    SessionEntry::Compaction {
        summary: summary.into(),
        retained,
        current_prompt_at: None,
        no_current_prompt: true,
    }
}

/// A `retained` tail of `count` messages: its LENGTH must never size the head
/// page (it is a provider projection, not a row count).
fn synthetic_retained(count: usize) -> Vec<Message> {
    (0..count)
        .map(|i| Message::User {
            content: format!("synthetic retained {i}"),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        })
        .collect()
}

/// The seqs of one located page, in DISPLAY order.
fn page_seqs(page: &crate::session_store::LocatedHistoryPage) -> Vec<i64> {
    page.locations
        .iter()
        .map(|location| {
            location
                .as_ref()
                .expect("every SQL row is located")
                .key
                .seq()
        })
        .collect()
}

/// Two compactions: the head page is the contiguous interval from just after
/// the PREVIOUS compaction through the newest row, so the rows the latest
/// compaction summarized are displayed next to their summary. The previous
/// compaction row itself stays out (it opens the next older page), and the
/// whole chain still covers every row exactly once.
#[tokio::test]
async fn head_page_widens_to_the_previous_compaction_boundary() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let sid = "history-widen-two-compactions";
    let store = SessionStore::connect(&backend, root, sid).await.unwrap();

    // seqs: 0 q0, 1 a0, 2 comp1, 3 q1, 4 a1, 5 comp2, 6 q2, 7 a2.
    let entries = vec![
        tail_user("q0"),
        tail_assistant("a0"),
        tail_compaction("c1", synthetic_retained(2)),
        tail_user("q1"),
        tail_assistant("a1"),
        tail_compaction("c2", synthetic_retained(2)),
        tail_user("q2"),
        tail_assistant("a2"),
    ];
    store.append(root, sid, &entries).await.unwrap();

    let head = store.load_head_page_located(root, sid, None).await.unwrap();
    assert_eq!(
        head.entries,
        entries[3..].to_vec(),
        "interval = (previous compaction, newest]: q1, a1, comp2, q2, a2"
    );
    assert_eq!(page_seqs(&head), vec![3, 4, 5, 6, 7]);
    assert_eq!(
        head.next_before_seq,
        Some(3),
        "cursor = minimum included seq"
    );

    // The previous compaction row opens the next older page (it is the
    // interval's boundary, never part of the head), then the rows below it.
    let opening = store.load_older_located(root, sid, 3, None).await.unwrap();
    assert_eq!(opening.entries, vec![entries[2].clone()]);
    assert_eq!(opening.next_before_seq, Some(2));
    let oldest = store.load_older_located(root, sid, 2, None).await.unwrap();
    assert_eq!(oldest.entries, entries[..2].to_vec());
    assert_eq!(oldest.next_before_seq, None);

    let mut seen = page_seqs(&head);
    seen.extend(page_seqs(&opening));
    seen.extend(page_seqs(&oldest));
    seen.sort_unstable();
    assert_eq!(seen, vec![0, 1, 2, 3, 4, 5, 6, 7], "no gap, no duplicate");
}

/// A marker-first zero-copy fork child that compacted on its OWN: the interval
/// stops above its `ForkedFrom` marker (the rows below belong to the ancestor),
/// the oversized synthetic `retained` tail never sizes the page, and the
/// existing fork-aware older-page handoff still names the ancestor.
#[tokio::test]
async fn head_page_widening_stops_at_a_marker_first_fork_cut() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let parent = SessionStore::connect(&backend, root, "widen-parent")
        .await
        .unwrap();
    parent
        .append(
            root,
            "widen-parent",
            &[tail_user("p0"), tail_assistant("p1")],
        )
        .await
        .unwrap();

    // The child's FIRST stored row is its zero-copy marker: nothing of its own
    // exists below it, and its `seq` field is the ANCESTOR's cut.
    let child = SessionStore::connect(&backend, root, "widen-child")
        .await
        .unwrap();
    child
        .append(
            root,
            "widen-child",
            &[SessionEntry::ForkedFrom {
                source: "widen-parent".into(),
                at: None,
                event_time: None,
                seq: Some(1),
            }],
        )
        .await
        .unwrap();
    let own = vec![
        tail_user("c0"),
        tail_assistant("c1"),
        tail_tool_call(&["call_1"]),
        tail_tool_result("call_1", "ok"),
        // An oversized synthetic retained tail: 300 messages, five own rows.
        tail_compaction("child summary", synthetic_retained(300)),
        tail_user("c2"),
        tail_assistant("c3"),
    ];
    child.append(root, "widen-child", &own).await.unwrap();

    let head = child
        .load_head_page_located(root, "widen-child", Some(200))
        .await
        .unwrap();
    assert_eq!(
        head.entries, own,
        "own rows only: the marker and the ancestor rows stay out"
    );
    assert_eq!(page_seqs(&head), vec![1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(
        head.next_before_seq,
        Some(1),
        "cursor = the child's own first seq, above the marker"
    );

    // The fork-aware handoff is unchanged: the marker row comes next and names
    // the ancestor (the marker's `seq` is the ancestor's cut, +1 = inclusive).
    let marker_page = child
        .load_fork_older_located(root, "widen-child", 1, None)
        .await
        .unwrap();
    assert_eq!(marker_page.entries.len(), 1);
    assert!(matches!(
        marker_page.entries[0],
        SessionEntry::ForkedFrom { at: None, .. }
    ));
    assert_eq!(marker_page.next_before_seq, Some(2));
    assert_eq!(
        marker_page.next_older_session.as_deref(),
        Some("widen-parent")
    );

    // The ancestor serves the rows below its cut — never the child's own rows
    // again.
    let ancestor = child
        .load_fork_older_located(root, "widen-parent", 2, None)
        .await
        .unwrap();
    assert_eq!(
        ancestor.entries,
        vec![tail_user("p0"), tail_assistant("p1")]
    );
    assert_eq!(ancestor.next_before_seq, None);
}

/// An orphan tool result (a result whose call no assistant requested) sits in
/// the widened interval like any other row: it neither hides the assistant turn
/// before it nor shifts the cursor, because the window is a seq interval, not a
/// count of message-shaped rows.
#[tokio::test]
async fn head_page_widening_keeps_orphan_tool_results_visible() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let sid = "history-widen-orphan";
    let store = SessionStore::connect(&backend, root, sid).await.unwrap();

    // seqs: 0 q0, 1 A (tool call), 2 ORPHAN tool result, 3 B, 4 compaction,
    // 5 q1, 6 a1.
    let entries = vec![
        tail_user("q0"),
        tail_tool_call(&["call_A"]),
        tail_tool_result("call_never_requested", "orphan"),
        tail_assistant("B"),
        tail_compaction(
            "summary",
            vec![Message::User {
                content: "q0".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
        ),
        tail_user("q1"),
        tail_assistant("a1"),
    ];
    store.append(root, sid, &entries).await.unwrap();

    let head = store
        .load_head_page_located(root, sid, Some(6))
        .await
        .unwrap();
    assert_eq!(head.entries.len(), 6, "the limit is not exceeded");
    assert_eq!(
        head.entries,
        entries[1..].to_vec(),
        "A stays visible in front of the orphan result, in display order"
    );
    assert_eq!(page_seqs(&head), vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(head.next_before_seq, Some(1));

    let older = store.load_older_located(root, sid, 1, None).await.unwrap();
    assert_eq!(older.entries, vec![tail_user("q0")]);
    assert_eq!(older.next_before_seq, None);
}

/// The trimmed interval's cursor must not re-return an already displayed seq:
/// with an out-of-order winning rewrite the page is displayed in event-time
/// order (so the first displayed row is NOT the oldest seq), while the cursor
/// stays the MINIMUM included seq.
#[tokio::test]
async fn head_page_widening_cursor_is_the_minimum_seq_not_the_first_displayed_row() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let sid = "history-widen-out-of-order";
    let store = SessionStore::connect(&backend, root, sid).await.unwrap();

    // seqs: 0 zero, 1 comp1, 2 two, 3 three, 4 comp2, 5 five, 6 six.
    let entries = vec![
        tail_user("zero"),
        tail_compaction("one", vec![]),
        tail_user("two"),
        tail_user("three"),
        tail_compaction("four", vec![]),
        tail_user("five"),
        tail_user("six"),
    ];
    store.append(root, sid, &entries).await.unwrap();

    // A second physical version of seq 2 with a LATER event time wins the
    // logical row, so its display position is unrelated to its seq.
    let replacement = tail_user("two replacement");
    rewrite_row(&store, 2, &replacement).await;

    let head = store.load_head_page_located(root, sid, None).await.unwrap();
    assert_eq!(
        page_seqs(&head),
        vec![3, 4, 5, 6, 2],
        "event-time display order: the rewritten seq 2 sorts last"
    );
    assert_eq!(head.entries.last().unwrap(), &replacement);
    assert_eq!(
        head.next_before_seq,
        Some(2),
        "cursor = minimum included seq, not the first displayed row (seq 3)"
    );

    // The next page starts BELOW the cursor, so the displayed seq 2 is never
    // returned twice (a cursor of 3 would return it again).
    let older = store.load_older_located(root, sid, 2, None).await.unwrap();
    assert_eq!(older.entries, vec![entries[1].clone()]);
    assert_eq!(older.next_before_seq, Some(1));
}

/// Rewrite one physical row: same `seq`, a NEWER `event_time_us`, so the new
/// version wins the logical row while its DISPLAY position moves to the end
/// (event-time order is display order).
async fn rewrite_row(store: &crate::session_store::SessionStore, seq: i64, entry: &SessionEntry) {
    let crate::session_store::SessionStore::Sqlite { session, .. } = store else {
        panic!("expected the sqlite backend");
    };
    let session = session.lock().await;
    let conn = session.conn.lock().await;
    conn.execute(
        "INSERT INTO session_entries \
         (workspace_id, session_id, seq, event_time_us, entry_kind, payload, \
          schema_version, is_error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 0)",
        (
            session.workspace_id.as_str(),
            session.session_id.as_str(),
            seq,
            crate::session_store::next_event_time_us(),
            entry_kind(entry),
            serde_json::to_string(entry).unwrap(),
        ),
    )
    .await
    .unwrap();
}

/// The widening decision is made on the page's OLDEST PHYSICAL row, never its
/// first displayed one: a rewritten compaction (same seq, later winning event
/// time) displays LAST while it still opens the head segment.
#[tokio::test]
async fn head_page_widening_follows_a_rewritten_compaction_row() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let sid = "history-widen-rewritten-compaction";
    let store = SessionStore::connect(&backend, root, sid).await.unwrap();

    // seqs: 0 q0, 1 a0, 2 comp1, 3 q1, 4 a1, 5 comp2, 6 q2.
    let entries = vec![
        tail_user("q0"),
        tail_assistant("a0"),
        tail_compaction("c1", synthetic_retained(2)),
        tail_user("q1"),
        tail_assistant("a1"),
        tail_compaction("c2", synthetic_retained(50)),
        tail_user("q2"),
    ];
    store.append(root, sid, &entries).await.unwrap();

    // The head segment's OWN compaction (seq 5) is rewritten with the session's
    // newest event time: the head page now displays `[6, 5]`, so its first
    // DISPLAYED row is no longer the compaction.
    let rewritten = tail_compaction("c2 rewritten", vec![]);
    rewrite_row(&store, 5, &rewritten).await;

    // limit 4: the two-row head segment (5, 6) keeps its budget, the remaining
    // two slots widen down to seq 3 — never across the previous compaction (2).
    let head = store
        .load_head_page_located(root, sid, Some(4))
        .await
        .unwrap();
    assert_eq!(head.entries.len(), 4, "the requested limit is preserved");
    assert_eq!(page_seqs(&head), vec![3, 4, 6, 5]);
    assert_eq!(
        head.entries.last(),
        Some(&rewritten),
        "the rewritten compaction displays last"
    );
    assert_eq!(
        head.next_before_seq,
        Some(3),
        "cursor = minimum included seq"
    );

    // The previous compaction row opens the next page, so the pre-compaction
    // rows stay reachable in one step.
    let older = store.load_older_located(root, sid, 3, None).await.unwrap();
    assert_eq!(older.entries, vec![entries[2].clone()]);
    assert_eq!(older.next_before_seq, Some(2));
}

/// `limit`: the compaction + post-compaction rows are the newest rows of the
/// interval, so they keep their budget and only the remainder widens the page.
/// A page truncated below the compaction is returned untouched; the rest stays
/// reachable through the cursor.
#[tokio::test]
async fn head_page_widening_respects_the_limit() {
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let sid = "history-widen-limit";
    let store = SessionStore::connect(&backend, root, sid).await.unwrap();

    // seqs: 0 q0, 1 a0, 2 q1, 3 a1, 4 comp, 5 q2, 6 a2.
    let entries = vec![
        tail_user("q0"),
        tail_assistant("a0"),
        tail_user("q1"),
        tail_assistant("a1"),
        tail_compaction("summary", synthetic_retained(50)),
        tail_user("q2"),
        tail_assistant("a2"),
    ];
    store.append(root, sid, &entries).await.unwrap();

    // No limit: the whole interval (no previous compaction) — the synthetic
    // retained length does not grow it.
    let head = store.load_head_page_located(root, sid, None).await.unwrap();
    assert_eq!(head.entries, entries);
    assert_eq!(
        head.next_before_seq, None,
        "seq 0 is the session's first row"
    );

    // limit 4 = compaction + 2 post rows + 1 widened row.
    let head = store
        .load_head_page_located(root, sid, Some(4))
        .await
        .unwrap();
    assert_eq!(head.entries.len(), 4, "the requested limit is preserved");
    assert_eq!(head.entries, entries[3..].to_vec());
    assert_eq!(page_seqs(&head), vec![3, 4, 5, 6]);
    assert_eq!(head.next_before_seq, Some(3));

    // limit 2 does not reach the compaction: the newest rows stay, and the
    // cursor walks down through the truncated interval without stranding a row.
    let mut seen: Vec<i64> = Vec::new();
    let mut page = store
        .load_head_page_located(root, sid, Some(2))
        .await
        .unwrap();
    assert_eq!(page.entries, entries[5..].to_vec(), "newest rows first");
    loop {
        assert!(page.entries.len() <= 2, "every page stays bounded");
        seen.extend(page_seqs(&page));
        let Some(before) = page.next_before_seq else {
            break;
        };
        page = store
            .load_older_located(root, sid, before, Some(2))
            .await
            .unwrap();
    }
    seen.sort_unstable();
    assert_eq!(seen, vec![0, 1, 2, 3, 4, 5, 6], "the chain loses no row");
}

// ----------------------------------------------------------------------
// session_refs — PR/issue link row table
// ----------------------------------------------------------------------

#[tokio::test]
async fn session_refs_lifecycle_orders_and_deduplicates() {
    let (_dir, session, sid) = fresh_session().await;
    let other = format!("test-sql-refs-other-{}", crate::session::new_id());

    assert!(session.session_refs(&sid).await.unwrap().is_empty());
    session
        .add_session_ref(&sid, "pr", "https://github.com/acme/widget/pull/25")
        .await
        .unwrap();
    session
        .add_session_ref(&sid, "issue", "https://github.com/acme/widget/issues/22")
        .await
        .unwrap();
    session
        .add_session_ref(&sid, "link", "https://example.com/docs/x")
        .await
        .unwrap();
    // Adding the same key twice keeps one row and its original position.
    session
        .add_session_ref(&sid, "pr", "https://github.com/acme/widget/pull/25")
        .await
        .unwrap();

    assert_eq!(
        session.session_refs(&sid).await.unwrap(),
        vec![
            (
                "pr".to_string(),
                "https://github.com/acme/widget/pull/25".to_string()
            ),
            (
                "issue".to_string(),
                "https://github.com/acme/widget/issues/22".to_string()
            ),
            ("link".to_string(), "https://example.com/docs/x".to_string()),
        ]
    );
    // Scoped per session.
    assert!(session.session_refs(&other).await.unwrap().is_empty());

    session
        .remove_session_ref(&sid, "https://github.com/acme/widget/pull/25")
        .await
        .unwrap();
    assert_eq!(
        session.session_refs(&sid).await.unwrap(),
        vec![
            (
                "issue".to_string(),
                "https://github.com/acme/widget/issues/22".to_string()
            ),
            ("link".to_string(), "https://example.com/docs/x".to_string()),
        ]
    );
    // Removing an absent row is a no-op.
    session
        .remove_session_ref(&sid, "https://github.com/acme/widget/pull/25")
        .await
        .unwrap();
}

/// Blocker 6: the URL alone is the stored and unlink identity. Linking one
/// URL once as a plain `link` and once as a `pr` is ONE link (`kind` is an
/// attribute), and unlinking by that URL removes it without knowing which
/// list it is in.
#[tokio::test]
async fn session_refs_key_on_the_url_so_one_url_is_one_link() {
    let (_dir, session, sid) = fresh_session().await;
    let url = "https://github.com/acme/widget/pull/25";

    session.add_session_ref(&sid, "link", url).await.unwrap();
    session.add_session_ref(&sid, "pr", url).await.unwrap();
    assert_eq!(
        session.session_refs(&sid).await.unwrap(),
        vec![("pr".to_string(), url.to_string())],
        "one URL is one row; the last stated kind is its attribute"
    );
    // Re-stating the first kind again is still one row.
    session.add_session_ref(&sid, "link", url).await.unwrap();
    assert_eq!(
        session.session_refs(&sid).await.unwrap(),
        vec![("link".to_string(), url.to_string())]
    );

    // Unlink by URL: no kind is inferred and none is needed.
    session.remove_session_ref(&sid, url).await.unwrap();
    assert!(session.session_refs(&sid).await.unwrap().is_empty());
    // Removing the same URL again is a no-op.
    session.remove_session_ref(&sid, url).await.unwrap();
    assert!(session.session_refs(&sid).await.unwrap().is_empty());
}

/// A stack URL linked BEFORE stacks existed is stored as a plain `link`, and
/// an add of that same URL returns the existing row unchanged — so without a
/// repair such a row would never become a stack (no `⧉N`, no dot, no state).
/// The connect-time normalization is that repair, and it is the ONLY re-kind:
/// a `pr` row keeps its kind.
#[tokio::test]
async fn a_legacy_link_row_for_a_stack_is_repaired_to_a_stack_on_connect() {
    let (dir, path) = temp_db();
    let wid = workspace_id();
    let sid = format!("test-sql-stack-upgrade-{}", crate::session::new_id());
    let stack = "https://github.com/acme/widget/stack/10811";
    let pr = "https://github.com/acme/widget/pull/27";
    {
        let session = SqliteSession::connect(path.to_str().unwrap(), &wid, &sid)
            .await
            .expect("connect");
        // A pre-stack row: the kind the old build stored, the canonical URL it
        // already stored (the repair also covers a row that is canonical).
        session.add_session_ref(&sid, "link", stack).await.unwrap();
        session.add_session_ref(&sid, "pr", pr).await.unwrap();
        // A plain link that is NOT a stack keeps its kind.
        session
            .add_session_ref(&sid, "link", "https://example.org/docs/x")
            .await
            .unwrap();
    }

    let session = SqliteSession::connect(path.to_str().unwrap(), &wid, &sid)
        .await
        .expect("reconnect runs the repair");
    let mut refs = session.session_refs(&sid).await.unwrap();
    refs.sort();
    assert_eq!(
        refs,
        vec![
            ("link".to_owned(), "https://example.org/docs/x".to_owned()),
            ("pr".to_owned(), pr.to_owned()),
            ("stack".to_owned(), stack.to_owned()),
        ],
        "the stack row is the only one re-kinded"
    );
    drop(dir);
}

/// The sidebar filter's number query asks "which sessions of this workspace
/// LINK this object". Three sessions: one links `#29`, one links `#129`, one
/// links nothing — `29` must answer the first id and only it. The match is the
/// canonical url's trailing object segment (`…/pull/29`, `…/issues/29`), so a
/// substring match on the number (which would also hit `129` and `290`) is a
/// bug, not a near miss.
#[tokio::test]
async fn sessions_linking_matches_the_object_number_not_a_substring() {
    use crate::session_store::SessionStore;

    let (dir, session, sid) = fresh_session().await;
    let root = dir.path().to_path_buf();
    let store = SessionStore::Sqlite {
        session: std::sync::Arc::new(tokio::sync::Mutex::new(session)),
        path: root.join("sessions.db").to_string_lossy().into_owned(),
    };
    let empty = sid; // 第三个会话：什么都没链接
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

    assert_eq!(
        store.sessions_linking(&root, 29).await.unwrap(),
        vec!["links-29".to_string()],
        "only the session linking PR 29 — not #129, not the session with no link"
    );
    assert!(
        !store
            .sessions_linking(&root, 29)
            .await
            .unwrap()
            .contains(&empty)
    );

    // The issue form of the same number counts too, and a session that links
    // BOTH the PR and the issue of that number is listed once.
    store
        .add_ref(
            &root,
            "links-29",
            "issue",
            "https://github.com/acme/widget/issues/29",
        )
        .await
        .expect("link issue #29");
    assert_eq!(
        store.sessions_linking(&root, 29).await.unwrap(),
        vec!["links-29".to_string()],
        "one session is one id however many of its links name that number"
    );

    // The neighbours stay separate in both directions.
    assert_eq!(
        store.sessions_linking(&root, 129).await.unwrap(),
        vec!["links-129".to_string()]
    );
    store
        .add_ref(
            &root,
            "links-290",
            "pr",
            "https://github.com/acme/widget/pull/290",
        )
        .await
        .expect("link #290");
    assert_eq!(
        store.sessions_linking(&root, 29).await.unwrap(),
        vec!["links-29".to_string()],
        "…/pull/290 is not …/pull/29"
    );
    assert_eq!(
        store.sessions_linking(&root, 290).await.unwrap(),
        vec!["links-290".to_string()]
    );
    assert!(store.sessions_linking(&root, 291).await.unwrap().is_empty());

    // The url must BE the object, not merely mention it: a query string, an
    // extra path segment, and an un-canonicalized action are all other links.
    for (owner, url) in [
        ("lookalike", "https://example.com/?next=/pull/29"),
        ("extra", "https://github.com/acme/widget/pull/29/files"),
        ("upper", "https://github.com/acme/widget/PULL/29"),
        ("other-host", "https://gitlab.com/acme/widget/pull/29"),
    ] {
        store
            .add_ref(&root, owner, "link", url)
            .await
            .expect("link the look-alike");
        assert_eq!(
            store.sessions_linking(&root, 29).await.unwrap(),
            vec!["links-29".to_string()],
            "{url} is not PR 29"
        );
    }
    drop(root);
}

/// The list endpoint's read is ONE batched statement for the whole
/// workspace: links of two sessions come back together, each session's in its
/// stored order, so a sidebar poll never fans out into a query per session.
#[tokio::test]
async fn all_session_refs_reads_the_whole_workspace_at_once() {
    let (_dir, session, sid) = fresh_session().await;
    let other = format!("test-sql-refs-batch-{}", crate::session::new_id());
    session
        .add_session_ref(&sid, "pr", "https://github.com/acme/widget/pull/31")
        .await
        .unwrap();
    session
        .add_session_ref(&sid, "issue", "https://github.com/acme/widget/issues/30")
        .await
        .unwrap();
    session
        .add_session_ref(&other, "link", "https://example.com/docs/y")
        .await
        .unwrap();

    let rows = session.all_session_refs().await.unwrap();
    let mine: Vec<(String, String)> = rows
        .iter()
        .filter(|(owner, _, _)| *owner == sid)
        .map(|(_, url, kind)| (kind.clone(), url.clone()))
        .collect();
    let theirs: Vec<(String, String)> = rows
        .iter()
        .filter(|(owner, _, _)| *owner == other)
        .map(|(_, url, kind)| (kind.clone(), url.clone()))
        .collect();
    assert_eq!(
        mine,
        vec![
            (
                "pr".to_string(),
                "https://github.com/acme/widget/pull/31".to_string()
            ),
            (
                "issue".to_string(),
                "https://github.com/acme/widget/issues/30".to_string()
            ),
        ],
        "one read, this session's links in stored order"
    );
    assert_eq!(
        theirs,
        vec![("link".to_string(), "https://example.com/docs/y".to_string())],
        "…and the other session's links in the same read"
    );
    assert_eq!(rows.len(), 3);
}

#[tokio::test]
async fn jsonl_session_refs_report_unsupported() {
    let store = crate::session_store::SessionStore::Jsonl;
    let root = Path::new("/tmp/e-agent-test-jsonl");
    assert!(!store.supports_session_refs());
    for error in [
        store.list_refs(root, "s").await.unwrap_err().to_string(),
        store
            .sessions_linking(root, 29)
            .await
            .unwrap_err()
            .to_string(),
        store
            .add_ref(root, "s", "pr", "https://github.com/a/b/pull/1")
            .await
            .unwrap_err()
            .to_string(),
        store
            .remove_ref(root, "s", "https://github.com/a/b/pull/1")
            .await
            .unwrap_err()
            .to_string(),
    ] {
        assert_eq!(error, crate::session_store::SESSION_REFS_UNSUPPORTED);
    }
    // The ONE exception is the list endpoint's batched read: with no table
    // there are no links, and that is an empty list, not a failure — the
    // sidebar still lists every session.
    assert!(store.all_refs(root).await.unwrap().is_empty());
}

/// A database created before URLs became the link identity keys
/// `session_refs` by (workspace, session, kind, url). Reconnecting must
/// rebuild that table once: the URL is one link, adding a different kind
/// updates the one row instead of creating a second, and removing by URL
/// drops it.
#[tokio::test]
async fn old_kind_keyed_session_refs_migrate_to_url_identity() {
    let (dir, path) = temp_db();
    let p = path.to_str().unwrap();
    {
        let db = turso::Builder::new_local(p).build().await.unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "CREATE TABLE session_refs (\
             workspace_id TEXT NOT NULL, session_id TEXT NOT NULL, kind TEXT NOT NULL, \
             url TEXT NOT NULL, created_at_us INTEGER NOT NULL, \
             PRIMARY KEY (workspace_id, session_id, kind, url))",
            (),
        )
        .await
        .unwrap();
        for (kind, created) in [("pr", 1_i64), ("issue", 2_i64)] {
            conn.execute(
                "INSERT INTO session_refs (workspace_id, session_id, kind, url, created_at_us) \
                 VALUES ('w', 's', ?1, 'https://github.com/a/b/pull/1', ?2)",
                (kind, created),
            )
            .await
            .unwrap();
        }
    }
    let session = SqliteSession::connect(p, "w", "s").await.expect("connect");
    let rows = session.session_refs("s").await.unwrap();
    assert_eq!(rows.len(), 1, "URL is the identity: {rows:?}");
    assert_eq!(rows[0].0, "issue", "the newest historical row wins");
    // Re-adding the same URL under another kind updates the one row.
    session
        .add_session_ref("s", "pr", "https://github.com/a/b/pull/1")
        .await
        .unwrap();
    let rows = session.session_refs("s").await.unwrap();
    assert_eq!(
        rows,
        vec![("pr".into(), "https://github.com/a/b/pull/1".into())]
    );
    session
        .remove_session_ref("s", "https://github.com/a/b/pull/1")
        .await
        .unwrap();
    assert!(session.session_refs("s").await.unwrap().is_empty());
    drop(session);
    drop(dir);
}

/// Item A: the store keeps a GitHub link as the OBJECT it denotes, so a
/// database written before that still holds `#discussion` fragments and other
/// casing for one pull request. Reconnecting folds them into the one row they
/// always denoted, and the EARLIEST `created_at_us` survives (that is the
/// position the human first saw the chip in).
#[tokio::test]
async fn existing_link_rows_collapse_to_one_canonical_row() {
    let (dir, path) = temp_db();
    let p = path.to_str().unwrap();
    {
        let db = turso::Builder::new_local(p).build().await.unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "CREATE TABLE session_refs (\
             workspace_id TEXT NOT NULL, session_id TEXT NOT NULL, url TEXT NOT NULL, \
             kind TEXT NOT NULL, created_at_us INTEGER NOT NULL, \
             PRIMARY KEY (workspace_id, session_id, url))",
            (),
        )
        .await
        .unwrap();
        for (url, kind, created) in [
            (
                "https://github.com/acme/widget/pull/27#discussion_r1729",
                "pr",
                300_i64,
            ),
            ("https://github.com/Acme/Widget/pull/27", "pr", 100_i64),
            ("https://github.com/ACME/WIDGET/pulls/27/", "pr", 200_i64),
            // A non-GitHub URL is not an object GitHub serves: it is kept
            // exactly as it was stored.
            ("https://example.com/Notes/One#frag", "link", 400_i64),
        ] {
            conn.execute(
                "INSERT INTO session_refs (workspace_id, session_id, url, kind, created_at_us) \
                 VALUES ('w', 's', ?1, ?2, ?3)",
                (url, kind, created),
            )
            .await
            .unwrap();
        }
    }

    let session = SqliteSession::connect(p, "w", "s").await.expect("connect");
    assert_eq!(
        session.session_refs("s").await.unwrap(),
        vec![
            (
                "pr".to_owned(),
                "https://github.com/acme/widget/pull/27".to_owned()
            ),
            (
                "link".to_owned(),
                "https://example.com/Notes/One#frag".to_owned()
            ),
        ],
        "three spellings of one pull request are one row"
    );
    drop(session);

    let db = turso::Builder::new_local(p).build().await.unwrap();
    let conn = db.connect().unwrap();
    let mut rows = conn
        .query(
            "SELECT url, created_at_us FROM session_refs WHERE kind = 'pr'",
            (),
        )
        .await
        .unwrap();
    let row = rows.next().await.unwrap().expect("one surviving row");
    assert_eq!(
        row.get_value(1).unwrap().as_integer().copied(),
        Some(100),
        "the earliest add instant survives the collapse"
    );

    // The repair is idempotent: a second connect leaves it alone.
    let session = SqliteSession::connect(p, "w", "s")
        .await
        .expect("reconnect");
    assert_eq!(session.session_refs("s").await.unwrap().len(), 2);
    drop(session);
    drop(dir);
}

/// Item A: `SessionStore::add_ref` stores the canonical URL, so adding any
/// ALIAS of an already-linked object is an idempotent no-op that returns the
/// existing row — its canonical url and its label — instead of a second row.
#[tokio::test]
async fn adding_an_alias_of_a_linked_object_is_one_idempotent_row() {
    use crate::session_store::{SessionRef, SessionStore};

    let (dir, session, sid) = fresh_session().await;
    let root = dir.path().to_path_buf();
    let store = SessionStore::Sqlite {
        session: std::sync::Arc::new(tokio::sync::Mutex::new(session)),
        path: root.join("sessions.db").to_string_lossy().into_owned(),
    };
    let first = store
        .add_ref(
            &root,
            &sid,
            "pr",
            "https://github.com/Acme/Widget/pull/27#discussion_r1729",
        )
        .await
        .expect("add");
    assert_eq!(
        first,
        vec![SessionRef {
            kind: "pr".into(),
            url: "https://github.com/acme/widget/pull/27".into(),
            label: "acme/widget#27".into(),
        }],
        "the fragment and the owner's casing are not part of the identity"
    );
    for alias in [
        "https://github.com/acme/widget/pulls/27",
        "https://github.com/ACME/WIDGET/pull/27/",
        "https://github.com/acme/widget/pull/27",
    ] {
        assert_eq!(
            store.add_ref(&root, &sid, "pr", alias).await.unwrap(),
            first,
            "{alias} denotes the linked object, so the add is a no-op"
        );
    }
    assert_eq!(store.list_refs(&root, &sid).await.unwrap().len(), 1);

    // An alias also removes the one row: the URL is canonicalized the same
    // way on both sides.
    let (removed, left) = store
        .remove_ref(
            &root,
            &sid,
            "https://github.com/Acme/Widget/pull/27#discussion_r1729",
        )
        .await
        .unwrap();
    assert_eq!(
        removed.map(|row| row.url),
        Some("https://github.com/acme/widget/pull/27".to_owned()),
        "the removed row comes back, canonicalized"
    );
    assert!(left.is_empty());
    drop(root);
}

/// An alias add of an ALREADY-LINKED object writes NOTHING: it used to skip
/// only the add-time reservation and still go through the backend write, and
/// both backends re-state the row's `kind` on a re-add. So pasting a linked PR
/// again as a plain `link` turned the watched row into a plain link, and the
/// next poll dropped it — the watcher's target set excludes plain links.
/// The reverse (a stored `link` re-added as `pr`) must not gain a watch either.
#[tokio::test]
async fn re_adding_a_linked_object_under_another_kind_keeps_its_kind() {
    use crate::session_store::{SessionRef, SessionStore};

    let (dir, session, sid) = fresh_session().await;
    let root = dir.path().to_path_buf();
    let store = SessionStore::Sqlite {
        session: std::sync::Arc::new(tokio::sync::Mutex::new(session)),
        path: root.join("sessions.db").to_string_lossy().into_owned(),
    };
    let pr = "https://github.com/acme/widget/pull/27";
    store.add_ref(&root, &sid, "pr", pr).await.expect("add");
    let refs = store
        .add_ref(
            &root,
            &sid,
            "link",
            "https://github.com/Acme/Widget/pulls/27#discussion_r1",
        )
        .await
        .expect("alias add");
    assert_eq!(
        refs,
        vec![SessionRef {
            kind: "pr".into(),
            url: pr.into(),
            label: "acme/widget#27".into(),
        }],
        "an alias add returns the existing link — kind included"
    );
    assert_eq!(
        store.list_refs(&root, &sid).await.unwrap().len(),
        1,
        "one object, one row"
    );

    // The reverse: a plain `link` re-stated as a `pr` stays a `link`.
    store.remove_ref(&root, &sid, pr).await.expect("remove");
    store
        .add_ref(&root, &sid, "link", pr)
        .await
        .expect("add as link");
    let refs = store
        .add_ref(&root, &sid, "pr", "https://github.com/Acme/Widget/pull/27")
        .await
        .expect("alias add");
    assert_eq!(refs.len(), 1);
    assert_eq!(
        refs[0].kind, "link",
        "the first stated kind survives a re-add"
    );
    assert_eq!(refs[0].url, pr);
    drop(root);
}

/// Linking a PR never starts or reserves an observation.
#[tokio::test]
async fn adding_a_link_does_not_schedule_an_observation() {
    use crate::session_store::SessionStore;

    let (dir, session, sid) = fresh_session().await;
    let root = dir.path().to_path_buf();
    let store = SessionStore::Sqlite {
        session: std::sync::Arc::new(tokio::sync::Mutex::new(session)),
        path: root.join("sessions.db").to_string_lossy().into_owned(),
    };
    let canonical = "https://github.com/acme/widget/pull/28";
    let target = crate::link_status::target("pr", canonical).expect("a GitHub target");
    let adding = tokio::spawn({
        let store = store.clone();
        let root = root.clone();
        let sid = sid.clone();
        async move {
            store
                .add_ref(
                    &root,
                    &sid,
                    "pr",
                    "https://github.com/Acme/Widget/pull/28#discussion_r9",
                )
                .await
        }
    });

    // Check both during insertion and after the add returns.
    let mut mid_flight = None;
    for _ in 0..10_000 {
        if !store.list_refs(&root, &sid).await.unwrap().is_empty() {
            mid_flight = Some(crate::link_status::claim_add(&sid, &target).is_some());
            break;
        }
        tokio::task::yield_now().await;
    }
    let refs = adding.await.unwrap().expect("add");
    assert_eq!(refs.len(), 1);
    let reserved =
        mid_flight.unwrap_or_else(|| crate::link_status::claim_add(&sid, &target).is_some());
    assert!(
        !reserved && crate::link_status::claim_add(&sid, &target).is_none(),
        "a local add must not schedule a GitHub read"
    );
    drop(root);
}

/// The continuation-fact lookup is a bounded per-kind query over THIS
/// session's own physical rows: a fact at or below the newest `ForkedFrom`
/// marker belongs to a copy fork's copied prefix and is ignored, while the
/// child's own fact is found even when a later compaction hides it from the
/// model-context head.
#[tokio::test]
async fn latest_goal_continuation_reads_only_own_rows_after_fork_marker() {
    use crate::agent::{GoalContinuation, GoalContinuationState, GoalContinuationUnit};
    use crate::session_store::SessionStore;

    let (dir, path) = temp_db();
    let root = dir.path();
    let backend = crate::config::SessionBackend::Sqlite {
        path: Some(path.to_string_lossy().into_owned()),
    };
    let parent_fact = GoalContinuation {
        state: GoalContinuationState::Stopped,
        unit: Some(GoalContinuationUnit::Tokens),
        total: Some(9),
        remaining: Some(4),
        reason: Some("parent fact".into()),
    };
    let own_fact = GoalContinuation {
        state: GoalContinuationState::Stopped,
        unit: Some(GoalContinuationUnit::Turns),
        total: Some(2),
        remaining: Some(1),
        reason: Some("own fact".into()),
    };
    let marker = SessionEntry::ForkedFrom {
        source: "parent".into(),
        at: None,
        event_time: None,
        seq: Some(0),
    };
    let summary = SessionEntry::Compaction {
        summary: "summary".into(),
        retained: vec![],
        current_prompt_at: None,
        no_current_prompt: false,
    };

    let own_session = "sql-latest-own-continuation";
    let store = SessionStore::connect(&backend, root, own_session)
        .await
        .unwrap();
    store
        .append(
            root,
            own_session,
            &[
                SessionEntry::GoalContinuation {
                    continuation: parent_fact.clone(),
                },
                marker.clone(),
                SessionEntry::GoalContinuation {
                    continuation: own_fact.clone(),
                },
                summary.clone(),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .latest_goal_continuation(root, own_session)
            .await
            .unwrap(),
        Some(own_fact.clone()),
        "only the child's own post-marker fact counts"
    );

    let inherited_session = "sql-latest-inherited-continuation";
    let inherited = SessionStore::connect(&backend, root, inherited_session)
        .await
        .unwrap();
    inherited
        .append(
            root,
            inherited_session,
            &[
                SessionEntry::GoalContinuation {
                    continuation: parent_fact,
                },
                marker,
                summary.clone(),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        inherited
            .latest_goal_continuation(root, inherited_session)
            .await
            .unwrap(),
        None,
        "a copied prefix fact below the marker is never this session's own"
    );

    let pre_compaction_session = "sql-latest-pre-compaction-own";
    let pre = SessionStore::connect(&backend, root, pre_compaction_session)
        .await
        .unwrap();
    pre.append(
        root,
        pre_compaction_session,
        &[
            SessionEntry::GoalContinuation {
                continuation: own_fact.clone(),
            },
            summary,
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        pre.latest_goal_continuation(root, pre_compaction_session)
            .await
            .unwrap(),
        Some(own_fact),
        "the own fact below the newest compaction is still answered"
    );
}
