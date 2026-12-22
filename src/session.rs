use std::io::{BufRead, Write};
use std::path::Path;

use anyhow::{Context, anyhow};

use crate::agent::{Message, SessionEntry};

const LEGACY_VERSION: u32 = 1;

/// The old implicit session every TUI launch resumed. Migrated on startup
/// to a timestamped id so concurrent instances never share a file.
const LEGACY_DEFAULT_SESSION: &str = "default";

/// Generate a fresh session id: `YYYYMMDD-HHMMSS-xxxx` (local time plus a
/// random suffix). Sortable, human-readable, and unique across restarts —
/// unlike the old background-task counter, which restarted at 1.
pub fn new_id() -> String {
    format!("{}-{}", timestamp(), random_suffix())
}

/// Like [`new_id`], with a short prefix marking the session kind (e.g.
/// `sub-` for subagent sessions).
pub fn new_id_prefixed(prefix: &str) -> String {
    format!("{prefix}{}", new_id())
}

fn timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Civil date from unix days (Howard Hinnant's algorithm), no chrono.
    let days = (secs / 86_400) as i64;
    let seconds_of_day = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        seconds_of_day / 3600,
        (seconds_of_day / 60) % 60,
        seconds_of_day % 60
    )
}

fn random_suffix() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
    // /dev/urandom for the suffix; fall back to time-mixing if unavailable.
    let mut bytes = [0u8; 4];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut bytes))
        .is_ok();
    if !filled {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos();
        bytes = (nanos ^ std::process::id()).to_le_bytes();
    }
    bytes
        .iter()
        .map(|byte| ALPHABET[(byte % 32) as usize] as char)
        .collect()
}

/// Migrate pre-session-id files to unique ids:
///
/// - `default.jsonl` (the old implicit resume target) becomes
///   `default-<new id>.jsonl`; its content is preserved under the new id
///   and the old file is removed. Note the id is printed by the caller so
///   it can be resumed with `--session`.
/// - `subagent-<task-id>.jsonl` (task ids restart at 1 every process, so
///   these names are ambiguous across restarts) becomes
///   `sub-migrated-<new id>-<task-id>.jsonl`.
///
/// Explicitly named sessions (created via `--session foo`) are untouched:
/// their resume semantics are unchanged.
pub fn migrate_legacy(root: &Path) -> Vec<(String, String)> {
    let mut migrated = Vec::new();
    let directory = root.join(".e-agent/sessions");
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return migrated;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".jsonl") else {
            continue;
        };
        let new_name = if stem == LEGACY_DEFAULT_SESSION {
            Some(format!("{LEGACY_DEFAULT_SESSION}-{}", new_id()))
        } else {
            stem.strip_prefix("subagent-")
                .map(|task_id| format!("sub-migrated-{}-{}", new_id(), task_id))
        };
        if let Some(new_name) = new_name {
            let target = directory.join(format!("{new_name}.jsonl"));
            if std::fs::rename(entry.path(), &target).is_ok() {
                migrated.push((stem.to_owned(), new_name));
            }
        }
    }
    migrated
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnfinishedTask {
    pub task_id: u64,
    pub label: String,
    pub subagent_session_id: Option<String>,
    pub started_at: Option<i64>,
    /// JSONL has no task timestamp column; the raw record identifies the exact line.
    pub raw: Option<String>,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct LegacySession {
    version: u32,
    messages: Vec<Message>,
}

#[derive(Debug)]
pub struct LoadedSession {
    pub entries: Vec<SessionEntry>,
    /// True when loaded from the old whole-document v1 format; the caller
    /// should rewrite the file as JSONL before appending.
    pub legacy: bool,
}

/// Validate that a session name contains only [a-zA-Z0-9_-] and is at
/// most [`crate::session_store::MAX_SESSION_ID_LEN`] chars. Shared by all
/// backends — JSONL files need this for file-system safety, Greptime
/// sessions are persisted as JSONL background records, and receipts bind
/// the session id (the length bound keeps receipts bounded).
pub fn validate_session_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty()
        || name.len() > crate::session_store::MAX_SESSION_ID_LEN
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        anyhow::bail!(
            "session name must be 1..={} chars of [a-zA-Z0-9_-]",
            crate::session_store::MAX_SESSION_ID_LEN
        );
    }
    Ok(())
}

pub struct Session;

/// The `forked_from` tag [`SessionEntry`] serializes for
/// [`crate::agent::SessionEntry::ForkedFrom`] (its enum tag is `type`, renamed
/// `snake_case`). A unit test pins it against the serde output so the two can
/// never drift.
const FORKED_FROM_KIND: &str = "forked_from";

/// The `goal_continuation` top-level tag of a persisted continuation fact.
const GOAL_CONTINUATION_KIND: &str = "goal_continuation";

/// Just enough of a stored entry to read its TOP-LEVEL `type` tag: the format
/// that decides what the row IS, as opposed to anything a payload may contain.
/// `serde` ignores the remaining fields, so classifying a line costs one tag
/// decode (no transcript allocation) while still accepting exactly what the
/// real loader ([`Session::load`]) accepts — e.g. `"type": "forked_from"` with
/// surrounding whitespace.
#[derive(serde::Deserialize)]
struct EntryKindOnly {
    #[serde(rename = "type")]
    kind: String,
}

impl Session {
    pub fn load(root: &Path, name: &str) -> anyhow::Result<LoadedSession> {
        let jsonl = session_path(root, name, "jsonl")?;
        if jsonl.exists() {
            let file = std::fs::File::open(&jsonl)
                .with_context(|| format!("cannot open session {}", jsonl.display()))?;
            let mut entries = Vec::new();
            for (index, line) in std::io::BufReader::new(file).lines().enumerate() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                entries.push(
                    serde_json::from_str::<SessionEntry>(&line).with_context(|| {
                        format!(
                            "cannot decode session {} line {}",
                            jsonl.display(),
                            index + 1
                        )
                    })?,
                );
            }
            return Ok(LoadedSession {
                entries,
                legacy: false,
            });
        }
        let legacy = session_path(root, name, "json")?;
        if !legacy.exists() {
            return Ok(LoadedSession {
                entries: Vec::new(),
                legacy: false,
            });
        }
        let saved: LegacySession = serde_json::from_slice(
            &std::fs::read(&legacy)
                .with_context(|| format!("cannot read session {}", legacy.display()))?,
        )
        .with_context(|| format!("cannot decode session {}", legacy.display()))?;
        if saved.version != LEGACY_VERSION {
            anyhow::bail!("unsupported session version {}", saved.version);
        }
        Ok(LoadedSession {
            entries: saved.messages.into_iter().map(SessionEntry::from).collect(),
            legacy: true,
        })
    }

    /// Whether this session's log carries a `ForkedFrom` marker at ANY
    /// position, i.e. whether the session was born as a fork — in either fork
    /// layout: the zero-copy one writes the marker as its first row, the
    /// copy-based one older builds wrote puts it after the copied prefix.
    ///
    /// Scans the raw lines with ONE line buffer and decodes only the entry's
    /// TOP-LEVEL `type` tag ([`EntryKindOnly`]), never the payload: the cost is
    /// a single linear pass over the file and no per-entry transcript
    /// allocation. Decoding the tag instead of matching its bytes is what makes
    /// the answer agree with the real loader ([`Self::load`], which goes through
    /// `serde_json::from_str::<SessionEntry>`): `"type": "forked_from"` (any
    /// whitespace serde accepts) still counts, and a `"type":"forked_from"`
    /// buried INSIDE a payload — a tool result quoting it, or a nested object
    /// key of that name — cannot, because only the top-level tag is read.
    ///
    /// The legacy whole-document `.json` format predates fork provenance
    /// (`ForkedFrom` did not exist when it was written), so a session stored
    /// only in that format is never a fork.
    pub fn stores_fork_marker(root: &Path, name: &str) -> anyhow::Result<bool> {
        let jsonl = session_path(root, name, "jsonl")?;
        if !jsonl.exists() {
            return Ok(false);
        }
        let file = std::fs::File::open(&jsonl)
            .with_context(|| format!("cannot open session {}", jsonl.display()))?;
        let mut reader = std::io::BufReader::new(file);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Ok(false);
            }
            if line.trim().is_empty() {
                continue;
            }
            let entry: EntryKindOnly = match serde_json::from_str(&line) {
                Ok(entry) => entry,
                // A row the loader would reject cannot carry a marker either:
                // stay silent here and let the real load report it.
                Err(_) => continue,
            };
            if entry.kind == FORKED_FROM_KIND {
                return Ok(true);
            }
        }
    }

    /// The newest persisted Goal continuation fact in THIS physical
    /// session's OWN rows: after its latest `ForkedFrom` marker, so a
    /// copy-based fork's copied parent prefix can never leak a fact, while a
    /// zero-copy child physically stores no parent rows at all (its inherited
    /// prefix is never followed here). One streaming pass that decodes only
    /// the top-level kind tag and the matching fact rows: no transcript is
    /// materialized and no history is fabricated.
    pub fn latest_goal_continuation(
        root: &Path,
        name: &str,
    ) -> anyhow::Result<Option<crate::agent::GoalContinuation>> {
        let jsonl = session_path(root, name, "jsonl")?;
        if jsonl.exists() {
            let file = std::fs::File::open(&jsonl)
                .with_context(|| format!("cannot open session {}", jsonl.display()))?;
            let mut reader = std::io::BufReader::new(file);
            let mut line = String::new();
            let mut position: i64 = 0;
            let mut marker: Option<i64> = None;
            let mut fact: Option<(i64, crate::agent::GoalContinuation)> = None;
            loop {
                line.clear();
                if reader.read_line(&mut line)? == 0 {
                    break;
                }
                if line.trim().is_empty() {
                    continue;
                }
                let current = position;
                position += 1;
                let kind: EntryKindOnly = match serde_json::from_str(&line) {
                    Ok(kind) => kind,
                    // A row the real loader would reject cannot carry the
                    // fact either; the full load reports it if it matters.
                    Err(_) => continue,
                };
                match kind.kind.as_str() {
                    FORKED_FROM_KIND => marker = Some(current),
                    GOAL_CONTINUATION_KIND => {
                        if let Ok(SessionEntry::GoalContinuation { continuation }) =
                            serde_json::from_str::<SessionEntry>(&line)
                        {
                            fact = Some((current, continuation));
                        }
                    }
                    _ => {}
                }
            }
            return Ok(fact
                .filter(|(current, _)| marker.is_none_or(|marker| *current > marker))
                .map(|(_, continuation)| continuation));
        }
        // Legacy whole-document `.json` sessions predate fork provenance;
        // they have no physical JSONL prefix to bound, but still answer.
        let loaded = Self::load(root, name)?;
        Ok(loaded
            .entries
            .into_iter()
            .rev()
            .find_map(|entry| match entry {
                SessionEntry::GoalContinuation { continuation } => Some(continuation),
                _ => None,
            }))
    }

    /// Append new entries to the JSONL log, creating the file (0600) if needed.
    pub fn append(root: &Path, name: &str, entries: &[SessionEntry]) -> anyhow::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        append_batch_locked(root, name, entries).map(|_| ())
    }

    /// Append new entries to the JSONL log, returning the exact physical
    /// located key of each appended line: the 0-based ordinal of the line
    /// (the append-only file's line count before this write) plus the
    /// SHA-256 of the exact serialized payload bytes. The whole
    /// count+serialize+append+sync+location window runs under ONE
    /// exclusive lock on the session file (cross-process advisory flock on
    /// Unix), so the ordinals are the file's true physical positions even
    /// with concurrent writers.
    pub fn append_located(
        root: &Path,
        name: &str,
        entries: &[SessionEntry],
    ) -> anyhow::Result<Vec<crate::session_store::EntryLocation>> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let (base, payloads) = append_batch_locked(root, name, entries)?;
        let fingerprint = crate::session_store::workspace_root_fingerprint(root);
        let backend_fp = crate::session_store::backend_instance_fingerprint(
            "jsonl",
            &crate::session_store::derive_workspace_id(root),
        );
        Ok(payloads
            .into_iter()
            .enumerate()
            .map(|(i, payload)| {
                let payload = String::from_utf8(payload).expect("serialized JSON is valid UTF-8");
                crate::session_store::EntryLocation {
                    backend: "jsonl",
                    fingerprint: fingerprint.clone(),
                    backend_fp: backend_fp.clone(),
                    session: name.to_owned(),
                    key: crate::session_store::LocatedKey::Jsonl {
                        ordinal: base as i64 + i as i64,
                    },
                    entry_hash: crate::session_store::entry_payload_hash(&payload),
                }
            })
            .collect())
    }

    /// Load the full JSONL history paired with each line's exact physical
    /// location (ordinal + payload hash). Legacy whole-document `.json`
    /// sessions load with `None` locations (they are rewritten to JSONL by
    /// the caller; until then no receipt refs are issued for them).
    pub fn load_located(
        root: &Path,
        name: &str,
    ) -> anyhow::Result<crate::session_store::LoadedLocated> {
        let jsonl = session_path(root, name, "jsonl")?;
        if jsonl.exists() {
            let file = std::fs::File::open(&jsonl)
                .with_context(|| format!("cannot open session {}", jsonl.display()))?;
            let fingerprint = crate::session_store::workspace_root_fingerprint(root);
            let mut entries = Vec::new();
            let mut locations = Vec::new();
            for (index, line) in std::io::BufReader::new(file).lines().enumerate() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                let entry = serde_json::from_str::<SessionEntry>(&line).with_context(|| {
                    format!(
                        "cannot decode session {} line {}",
                        jsonl.display(),
                        index + 1
                    )
                })?;
                locations.push(Some(crate::session_store::EntryLocation {
                    backend: "jsonl",
                    fingerprint: fingerprint.clone(),
                    backend_fp: crate::session_store::backend_instance_fingerprint(
                        "jsonl",
                        &crate::session_store::derive_workspace_id(root),
                    ),
                    session: name.to_owned(),
                    key: crate::session_store::LocatedKey::Jsonl {
                        ordinal: entries.len() as i64,
                    },
                    entry_hash: crate::session_store::entry_payload_hash(&line),
                }));
                entries.push(entry);
            }
            return Ok(crate::session_store::LoadedLocated {
                entries,
                locations,
                legacy: false,
                inherited: 0,
                next_older: None,
            });
        }
        let legacy = session_path(root, name, "json")?;
        if !legacy.exists() {
            return Ok(crate::session_store::LoadedLocated {
                entries: Vec::new(),
                locations: Vec::new(),
                legacy: false,
                inherited: 0,
                next_older: None,
            });
        }
        let saved: LegacySession = serde_json::from_slice(
            &std::fs::read(&legacy)
                .with_context(|| format!("cannot read session {}", legacy.display()))?,
        )
        .with_context(|| format!("cannot decode session {}", legacy.display()))?;
        if saved.version != LEGACY_VERSION {
            anyhow::bail!("unsupported session version {}", saved.version);
        }
        let entries: Vec<SessionEntry> =
            saved.messages.into_iter().map(SessionEntry::from).collect();
        Ok(crate::session_store::LoadedLocated {
            locations: vec![None; entries.len()],
            entries,
            legacy: true,
            inherited: 0,
            next_older: None,
        })
    }

    /// Exact-version field read on the JSONL backend: read the exact line
    /// at the receipt's ordinal, verify its payload hash (a rewritten file
    /// or a retargeted ordinal fails with `integrity`), extract the field,
    /// and reject total-size drift.
    pub fn read_field(
        root: &Path,
        verified: &crate::output_receipt::VerifiedRef,
    ) -> anyhow::Result<Vec<u8>> {
        use crate::output_receipt::{ReceiptError, ReceiptErrorKind};
        let location = &verified.location;
        if location.backend != "jsonl" {
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                "receipt backend does not match this store",
            )
            .into());
        }
        if location.fingerprint != crate::session_store::workspace_root_fingerprint(root) {
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                "receipt is for a different workspace",
            )
            .into());
        }
        if location.backend_fp
            != crate::session_store::backend_instance_fingerprint(
                "jsonl",
                &crate::session_store::derive_workspace_id(root),
            )
        {
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                "receipt is for a different backend instance",
            )
            .into());
        }
        let path = session_path(root, &location.session, "jsonl")?;
        if !path.exists() {
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                "session file no longer exists",
            )
            .into());
        }
        let crate::session_store::LocatedKey::Jsonl { ordinal } = location.key else {
            unreachable!("backend checked above");
        };
        let file = std::fs::File::open(&path)
            .with_context(|| format!("cannot open session {}", path.display()))?;
        let mut found: Option<String> = None;
        let mut line_index = 0i64;
        for line in std::io::BufReader::new(file).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if line_index == ordinal {
                found = Some(line);
                break;
            }
            line_index += 1;
        }
        let Some(line) = found else {
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                format!("entry not found at pinned ordinal {ordinal}"),
            )
            .into());
        };
        if crate::session_store::entry_payload_hash(&line) != location.entry_hash {
            return Err(ReceiptError::new(
                ReceiptErrorKind::Integrity,
                "entry changed since the receipt was issued",
            )
            .into());
        }
        let entry: SessionEntry = serde_json::from_str(&line).map_err(|error| {
            ReceiptError::new(
                ReceiptErrorKind::Integrity,
                format!("cannot decode pinned entry: {error}"),
            )
        })?;
        let bytes =
            crate::output_receipt::field_bytes(&entry, verified.field).ok_or_else(|| {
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

    /// Direct current-session field read by durable JSONL nonblank ordinal.
    pub fn read_field_direct(
        root: &Path,
        name: &str,
        ordinal: i64,
        field: crate::output_receipt::FieldId,
    ) -> anyhow::Result<Vec<u8>> {
        use crate::output_receipt::{ReceiptError, ReceiptErrorKind};
        if ordinal < 0 {
            return Err(ReceiptError::new(ReceiptErrorKind::Invalid, "invalid entry id").into());
        }
        let path = session_path(root, name, "jsonl")?;
        let file = std::fs::File::open(&path)
            .with_context(|| format!("cannot open session {}", path.display()))?;
        let entry = std::io::BufReader::new(file)
            .lines()
            .map_while(|line| line.ok())
            .filter(|line| !line.trim().is_empty())
            .nth(ordinal as usize)
            .ok_or_else(|| ReceiptError::new(ReceiptErrorKind::Unavailable, "entry not found"))?;
        let entry: SessionEntry = serde_json::from_str(&entry).map_err(|error| {
            ReceiptError::new(
                ReceiptErrorKind::Unavailable,
                format!("cannot decode entry: {error}"),
            )
        })?;
        crate::output_receipt::field_bytes(&entry, field).ok_or_else(|| {
            ReceiptError::new(
                ReceiptErrorKind::Unavailable,
                "entry does not carry that field",
            )
            .into()
        })
    }

    /// Rewrite the whole log (used once to migrate legacy sessions).
    pub fn rewrite(root: &Path, name: &str, entries: &[SessionEntry]) -> anyhow::Result<()> {
        let path = session_path(root, name, "jsonl")?;
        let directory = path.parent().unwrap();
        std::fs::create_dir_all(directory)
            .with_context(|| format!("cannot create session directory {}", directory.display()))?;
        let lock_path = path.with_extension("jsonl.lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        lock_jsonl_exclusive(&lock_file, "transcript rewrite")?;
        let temporary = directory.join(format!(".{name}.{}.tmp", std::process::id()));
        {
            let mut file = std::fs::File::create(&temporary)
                .with_context(|| format!("cannot write session {}", temporary.display()))?;
            for entry in entries {
                file.write_all(&serde_json::to_vec(entry)?)?;
                file.write_all(b"\n")?;
            }
            file.sync_all()?;
        }
        #[cfg(unix)]
        std::fs::set_permissions(
            &temporary,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )?;
        std::fs::rename(&temporary, &path)
            .with_context(|| format!("cannot replace session {}", path.display()))?;
        Ok(())
    }
    /// Test-only seeding: append one background-task record line directly.
    /// Production writes go through [`Self::rewrite_background_tasks`], which
    /// rewrites the whole file to the live set. One JSON line per task, so a
    /// surviving line is an unfinished/stale candidate.
    /// Records are scoped per session: a task started in session A is only
    /// reported back when session A is resumed, never to another session.
    ///
    /// `label` 是源头截断的 100 字符预览（给「被杀」Notice 用）；`full_command`
    /// 是完整命令原文（bash 任务传 `Some`，delegate 任务无命令传 `None`），
    /// 持久化在 JSONL 的 `"full_command"` 字段里，旧记录没有该字段 → 读回
    /// `None`（兼容）。peek+consume 消费时仍只回 label
    /// （Notice 文本不变），完整命令通过 [`Self::task_full_command`] 单独取。
    fn background_mutation_lock(root: &Path, session: &str) -> anyhow::Result<std::fs::File> {
        let path = background_record_path(root, session)?.with_extension("jsonl.lock");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        lock_jsonl_exclusive(&file, "background mutation")?;
        Ok(file)
    }

    /// Test-only seeding helper: production writes go through the runner's
    /// projection ([`Self::rewrite_background_tasks`]).
    #[cfg(test)]
    pub fn record_background_start(
        root: &Path,
        session: &str,
        id: u64,
        label: &str,
        full_command: Option<&str>,
        session_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let path = background_record_path(root, session)?;
        let _lock = Self::background_mutation_lock(root, session)?;
        let directory = path.parent().unwrap();
        std::fs::create_dir_all(directory)?;
        #[cfg(unix)]
        let created = !path.exists();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let mut record = serde_json::json!({
            "id": id,
            "label": label,
        });
        if let Some(command) = full_command {
            record["full_command"] = serde_json::json!(command);
        }
        if let Some(sid) = session_id {
            record["session_id"] = serde_json::json!(sid);
        }
        file.write_all(&serde_json::to_vec(&record)?)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        #[cfg(unix)]
        if created {
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        }
        Ok(())
    }

    fn rewrite_background_file(path: &Path, lines: &[String]) -> anyhow::Result<()> {
        if lines.is_empty() {
            // The empty projection means "no live task". A failed unlink must
            // not be reported as success: the runner would cache the empty
            // set and never retry, leaving a stale row that a later restart
            // reports as killed. NotFound is the only benign case.
            return match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            };
        }
        let temporary = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        // Create the temporary file owner-only BEFORE writing task content
        // and rename it into place. Creating with the ambient umask and
        // chmod-ing the destination afterwards would expose the full command
        // (0644 under the common 022 umask), and a crash in that window would
        // leave it readable permanently.
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temporary)?
        };
        #[cfg(not(unix))]
        let mut file = std::fs::File::create(&temporary)?;
        // `mode` only applies when this call creates the file; a temp left by
        // an earlier crashed writer could still carry wider permissions.
        #[cfg(unix)]
        std::fs::set_permissions(
            &temporary,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )?;
        for line in lines {
            writeln!(file, "{line}")?;
        }
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// Test-only seeding helper (see [`Self::record_background_start`]).
    #[cfg(test)]
    pub fn clear_background_task(root: &Path, session: &str, id: u64) {
        if let Err(error) = Self::clear_background_task_checked(root, session, id) {
            tracing::warn!("e-agent: cannot clear JSONL background task: {error:#}");
        }
    }

    #[cfg(test)]
    pub(crate) fn clear_background_task_checked(
        root: &Path,
        session: &str,
        id: u64,
    ) -> anyhow::Result<()> {
        let path = background_record_path(root, session)?;
        let _lock = Self::background_mutation_lock(root, session)?;
        let Ok(file) = std::fs::File::open(&path) else {
            return Ok(());
        };
        let mut kept = Vec::new();
        for line in std::io::BufReader::new(file).lines() {
            let line = line?;
            let matches = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|record| record["id"].as_u64())
                == Some(id);
            if !matches && !line.trim().is_empty() {
                kept.push(line);
            }
        }
        Self::rewrite_background_file(&path, &kept)
    }

    pub(crate) fn rewrite_background_tasks(
        root: &Path,
        session: &str,
        tasks: &[crate::session_store::ProjectedBackgroundTask],
    ) -> anyhow::Result<()> {
        let path = background_record_path(root, session)?;
        let _lock = Self::background_mutation_lock(root, session)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut tasks = tasks.to_vec();
        tasks.sort_by_key(|task| task.id);
        let lines = tasks
            .iter()
            .map(|task| {
                let mut row = serde_json::json!({"id": task.id, "label": task.label});
                if let Some(value) = &task.full_command {
                    row["full_command"] = serde_json::json!(value);
                }
                if let Some(value) = &task.subagent_session_id {
                    row["session_id"] = serde_json::json!(value);
                }
                serde_json::to_string(&row)
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        // The rename above installs a file that was already created 0600, so
        // no post-rename permission window exists.
        Self::rewrite_background_file(&path, &lines)
    }

    /// Read unfinished records without changing them. Each returned record is
    /// an exact consume token, not merely display text.
    pub(crate) fn peek_unfinished_background(
        root: &Path,
        session: &str,
    ) -> anyhow::Result<Vec<UnfinishedTask>> {
        let path = background_record_path(root, session)?;
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut tasks = Vec::new();
        for (occurrence, line) in std::io::BufReader::new(file).lines().enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let record: serde_json::Value = serde_json::from_str(&line)?;
            let task_id = record["id"]
                .as_u64()
                .filter(|id| *id != 0)
                .ok_or_else(|| anyhow!("invalid background task id"))?;
            let label = record["label"]
                .as_str()
                .filter(|label| !label.is_empty())
                .ok_or_else(|| anyhow!("invalid background task label"))?
                .to_owned();
            tasks.push(UnfinishedTask {
                task_id,
                label,
                subagent_session_id: record["session_id"].as_str().map(str::to_owned),
                started_at: None,
                raw: Some(background_token(session, occurrence, &line)),
            });
        }
        Ok(tasks)
    }

    /// Consume only the exact records returned by a preceding peek.
    pub(crate) fn consume_unfinished_background(
        root: &Path,
        session: &str,
        tasks: &[UnfinishedTask],
    ) -> anyhow::Result<()> {
        let path = background_record_path(root, session)?;
        let mut wanted = std::collections::HashMap::<(String, usize), String>::new();
        for task in tasks {
            let token = task
                .raw
                .as_deref()
                .ok_or_else(|| anyhow!("missing JSONL unfinished-task token"))?;
            let (file_session, occurrence, line) = parse_background_token(token)?;
            if wanted.insert((file_session, occurrence), line).is_some() {
                return Err(anyhow!("duplicate JSONL unfinished-task token"));
            }
        }
        let mut files = Vec::new();
        if path.exists() {
            files.push((session.to_owned(), path));
        }
        for entry in std::fs::read_dir(root.join(".e-agent/sessions"))? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(file_session) = name.strip_suffix(".background.jsonl")
                && file_session != session
                && wanted.keys().any(|(s, _)| s == file_session)
            {
                files.push((file_session.to_owned(), entry.path()));
            }
        }
        let mut lock_sessions: Vec<String> = wanted.keys().map(|(s, _)| s.clone()).collect();
        lock_sessions.sort();
        lock_sessions.dedup();
        let _locks: Vec<_> = lock_sessions
            .iter()
            .map(|session| Self::background_mutation_lock(root, session))
            .collect::<anyhow::Result<_>>()?;
        let mut found = std::collections::HashSet::new();
        let mut rewrites = Vec::new();
        for (file_session, file_path) in files {
            let file = std::fs::File::open(&file_path)?;
            let mut kept = Vec::new();
            for (occurrence, line) in std::io::BufReader::new(file).lines().enumerate() {
                let line = line?;
                let key = (file_session.clone(), occurrence);
                if line.trim().is_empty() {
                    if wanted.contains_key(&key) {
                        return Err(anyhow!("JSONL unfinished-task token changed"));
                    }
                    kept.push(line);
                    continue;
                }
                if let Some(expected) = wanted.get(&key) {
                    if expected != &line {
                        return Err(anyhow!("JSONL unfinished-task token changed"));
                    }
                    found.insert(key);
                    continue;
                }
                kept.push(line);
            }
            if wanted.keys().any(|(s, _)| s == &file_session) {
                rewrites.push((file_path, kept));
            }
        }
        if found.len() != wanted.len() {
            return Err(anyhow!("JSONL unfinished-task token missing or ambiguous"));
        }
        for (file_path, kept) in rewrites {
            Self::rewrite_background_file(&file_path, &kept)?;
        }
        Ok(())
    }

    /// Look up one surviving background-task record's full command by id
    /// (the "另取" path promised by [`Self::rewrite_background_tasks`]: the
    /// consuming peek+consume returns labels unchanged,
    /// this reads the persisted `"full_command"` separately). Old records
    /// written before the field shipped have no `full_command` → `None`
    /// (nothing to fill). Used by the server's `/api/tasks` fallback when
    /// the live registry lacks a full command.
    pub fn task_full_command(root: &Path, session: &str, task_id: u64) -> Option<String> {
        let Ok(path) = background_record_path(root, session) else {
            return None;
        };
        let Ok(file) = std::fs::File::open(&path) else {
            return None;
        };
        for line in std::io::BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(record) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if record["id"].as_u64() == Some(task_id) {
                return record["full_command"].as_str().map(str::to_owned);
            }
        }
        None
    }
}

/// Render one unfinished-task record for the "killed on exit" notice,
/// shared by the JSONL file backend and the GreptimeDB `running_tasks`
/// table so both report tasks identically.
pub(crate) fn format_unfinished(
    task_id: u64,
    label: &str,
    subagent_session_id: Option<&str>,
) -> String {
    match subagent_session_id {
        Some(sid) if !sid.is_empty() => {
            format!("task {task_id}: {label} (session: {sid})")
        }
        _ => format!("task {task_id}: {label}"),
    }
}

fn background_token(session: &str, occurrence: usize, line: &str) -> String {
    format!("{session}\0{occurrence}\0{line}")
}

fn parse_background_token(token: &str) -> anyhow::Result<(String, usize, String)> {
    let mut parts = token.splitn(3, '\0');
    let session = parts
        .next()
        .ok_or_else(|| anyhow!("invalid JSONL token"))?
        .to_owned();
    let occurrence = parts
        .next()
        .ok_or_else(|| anyhow!("invalid JSONL token"))?
        .parse()?;
    let line = parts
        .next()
        .ok_or_else(|| anyhow!("invalid JSONL token"))?
        .to_owned();
    Ok((session, occurrence, line))
}

fn background_record_path(root: &Path, session: &str) -> anyhow::Result<std::path::PathBuf> {
    if session.is_empty()
        || !session
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        anyhow::bail!("invalid session name for background record: {session:?}");
    }
    Ok(root
        .join(".e-agent/sessions")
        .join(format!("{session}.background.jsonl")))
}

fn session_path(root: &Path, name: &str, extension: &str) -> anyhow::Result<std::path::PathBuf> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(anyhow!("session name must contain only [a-zA-Z0-9_-]"));
    }
    Ok(root
        .join(".e-agent/sessions")
        .join(format!("{name}.{extension}")))
}

/// Take the exclusive cross-process append lock on a JSONL session file
/// (advisory `flock` on Unix). The lock is released on drop or process
/// death, so a crashed writer can never leave a stale lock behind. Held
/// for the whole count+serialize+append+sync+location window so the
/// counted ordinal base is the true physical position even with
/// concurrent writers.
fn lock_jsonl_exclusive(file: &std::fs::File, what: &str) -> anyhow::Result<()> {
    lock_platform_exclusive(file).with_context(|| format!("cannot lock JSONL {what} file"))
}

#[cfg(unix)]
fn lock_platform_exclusive(file: &std::fs::File) -> anyhow::Result<()> {
    rustix::fs::flock(file, rustix::fs::FlockOperation::LockExclusive)?;
    Ok(())
}

#[cfg(windows)]
fn lock_platform_exclusive(file: &std::fs::File) -> anyhow::Result<()> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut std::ffi::c_void,
    }
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x2;
    // SAFETY: The declaration matches the Windows API ABI; the handle and
    // OVERLAPPED pointer remain valid for the synchronous call.
    unsafe extern "system" {
        fn LockFileEx(
            handle: *mut std::ffi::c_void,
            flags: u32,
            reserved: u32,
            low: u32,
            high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
    }
    let mut overlapped = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: std::ptr::null_mut(),
    };
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as *mut _,
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn lock_platform_exclusive(_file: &std::fs::File) -> anyhow::Result<()> {
    anyhow::bail!("JSONL transcript locking is unsupported on this platform")
}

/// Serialize + append one batch to a JSONL session file under ONE
/// exclusive lock (see [`lock_session_append`]), returning the base
/// ordinal (the file's line count before this batch) and the exact
/// serialized payload bytes. Shared by [`Session::append`] and
/// [`Session::append_located`], so every JSONL append path holds the same
/// lock window and a concurrent `append` can never shift the ordinals
/// another writer counts.
fn append_batch_locked(
    root: &Path,
    name: &str,
    entries: &[SessionEntry],
) -> anyhow::Result<(usize, Vec<Vec<u8>>)> {
    let path = session_path(root, name, "jsonl")?;
    let directory = path.parent().unwrap();
    std::fs::create_dir_all(directory)
        .with_context(|| format!("cannot create session directory {}", directory.display()))?;
    #[cfg(unix)]
    let created = !path.exists();
    let lock_path = path.with_extension("jsonl.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("cannot lock session {}", path.display()))?;
    lock_jsonl_exclusive(&lock_file, "transcript mutation")?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(&path)
        .with_context(|| format!("cannot append session {}", path.display()))?;
    // Count through the locked fd: the count is the ordinal base of the
    // lines this batch appends. After the count the fd is at EOF and
    // writes go to the physical end (O_APPEND).
    let base = {
        let mut reader = std::io::BufReader::new(&file);
        let mut count = 0usize;
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            let read = reader.read_until(b'\n', &mut buffer)?;
            if read == 0 {
                break;
            }
            if !buffer.iter().all(u8::is_ascii_whitespace) {
                count += 1;
            }
        }
        count
    };
    let mut payloads = Vec::with_capacity(entries.len());
    for entry in entries {
        let payload = serde_json::to_vec(entry)?;
        file.write_all(&payload)?;
        file.write_all(b"\n")?;
        payloads.push(payload);
    }
    file.sync_all()?;
    #[cfg(unix)]
    if created {
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    }
    Ok((base, payloads))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Message;

    fn entries() -> Vec<SessionEntry> {
        vec![
            Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }
            .into(),
            Message::Assistant(crate::agent::AssistantMessage {
                content: Some("answer".into()),
                tool_calls: vec![],
                reasoning: Some("thinking".into()),
            })
            .into(),
        ]
    }

    /// The origin probe must agree with the REAL loader about what a row is:
    /// the serde-decoded top-level `type` decides, not a byte spelling.
    #[test]
    fn stores_fork_marker_reads_the_top_level_type_tag() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join(".e-agent/sessions");
        std::fs::create_dir_all(&dir).unwrap();

        // The tag the probe compares against is the tag serde writes.
        let serialized = serde_json::to_value(SessionEntry::ForkedFrom {
            source: "parent".into(),
            at: None,
            event_time: None,
            seq: Some(1),
        })
        .unwrap();
        assert_eq!(serialized["type"], FORKED_FROM_KIND);

        // Whitespace around the tag: `serde_json` accepts it, so the probe must
        // find the marker too (a byte-exact match would miss it).
        std::fs::write(
            dir.join("spaced.jsonl"),
            "{\"type\": \"forked_from\", \"source\": \"parent\", \"seq\": 1}\n",
        )
        .unwrap();
        let loaded = Session::load(root, "spaced").unwrap();
        assert!(
            matches!(loaded.entries[0], SessionEntry::ForkedFrom { .. }),
            "the real loader accepts a spaced tag: {:?}",
            loaded.entries
        );
        assert!(
            Session::stores_fork_marker(root, "spaced").unwrap(),
            "the probe must accept exactly what the loader accepts"
        );

        // The same tag as a NESTED value (an unknown field the loader ignores):
        // it is not this row's type, so it is not a marker. A whole-line byte
        // search would have answered `true` here.
        std::fs::write(
            dir.join("nested.jsonl"),
            "{\"type\":\"notice\",\"text\":\"x\",\"meta\":{\"type\":\"forked_from\"}}\n",
        )
        .unwrap();
        let loaded = Session::load(root, "nested").unwrap();
        assert!(
            matches!(loaded.entries[0], SessionEntry::Notice { .. }),
            "the nested object is not this row's type: {:?}",
            loaded.entries
        );
        assert!(
            !Session::stores_fork_marker(root, "nested").unwrap(),
            "a nested type value must not be read as a fork marker"
        );

        // The same tag quoted INSIDE a payload string is not a marker either.
        std::fs::write(
            dir.join("quoted.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "message",
                    "message": {"Tool": {
                        "call_id": "call-1",
                        "name": "bash",
                        "content": "{\"type\":\"forked_from\"}",
                        "images": [],
                        "is_error": false,
                        "synthetic": false,
                    }},
                })
            ),
        )
        .unwrap();
        assert!(
            !Session::stores_fork_marker(root, "quoted").unwrap(),
            "a payload quoting the tag is not a fork marker"
        );

        // A real (compact) marker row, written by the appender itself.
        Session::append(
            root,
            "appended",
            &[SessionEntry::ForkedFrom {
                source: "parent".into(),
                at: None,
                event_time: None,
                seq: Some(2),
            }],
        )
        .unwrap();
        assert!(Session::stores_fork_marker(root, "appended").unwrap());
        assert!(!Session::stores_fork_marker(root, "absent").unwrap());
    }

    #[test]
    fn appends_and_loads_jsonl() {
        let temp = tempfile::tempdir().unwrap();
        let all = entries();
        Session::append(temp.path(), "work", &all[..1]).unwrap();
        Session::append(temp.path(), "work", &all[1..]).unwrap();
        let raw =
            std::fs::read_to_string(temp.path().join(".e-agent/sessions/work.jsonl")).unwrap();
        assert_eq!(raw.lines().count(), 2);
        let loaded = Session::load(temp.path(), "work").unwrap();
        assert!(!loaded.legacy);
        assert_eq!(loaded.entries, all);
    }

    #[cfg(unix)]
    #[test]
    fn saves_private_session_files() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        Session::append(temp.path(), "private", &entries()).unwrap();
        let mode = std::fs::metadata(temp.path().join(".e-agent/sessions/private.jsonl"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    /// The zero-copy fork contract at the storage layer: the child file is
    /// the marker ALONE, the source is untouched, and the marker-aware load
    /// reconstructs `[prefix..][marker]` without copying anything.
    #[tokio::test]
    async fn fork_writes_only_the_marker_and_resolves_the_prefix_read_through() {
        use crate::agent::fork_prefix;

        let temp = tempfile::tempdir().unwrap();
        let source = "source-session";
        // Two completed turns plus a trailing notice (not a turn boundary).
        let mut history = entries();
        history.extend(entries());
        history.push(SessionEntry::Notice {
            text: "tail notice".into(),
        });
        Session::append(temp.path(), source, &history).unwrap();

        let loaded = Session::load(temp.path(), source).unwrap();
        let prefix = fork_prefix(&loaded.entries, None).unwrap();
        assert_eq!(prefix.len(), 4, "trailing notice must be dropped");
        let marker = SessionEntry::ForkedFrom {
            source: source.into(),
            at: Some(prefix.len()),
            event_time: None,
            seq: Some(prefix.len() as i64 - 1),
        };
        let forked = "forked-session";
        Session::rewrite(temp.path(), forked, std::slice::from_ref(&marker)).unwrap();

        // Source session is byte-for-byte unchanged.
        assert_eq!(Session::load(temp.path(), source).unwrap().entries, history);
        // The new session file is exactly the marker — no parent entry.
        let raw =
            std::fs::read_to_string(temp.path().join(".e-agent/sessions/forked-session.jsonl"))
                .unwrap();
        assert_eq!(raw.lines().count(), 1);
        assert!(
            raw.lines()
                .next()
                .unwrap()
                .contains(r#""type":"forked_from""#),
            "the only line must be the marker: {}",
            raw.lines().next().unwrap()
        );
        let reloaded = Session::load(temp.path(), forked).unwrap();
        assert!(!reloaded.legacy);
        assert_eq!(reloaded.entries, vec![marker.clone()]);
        // The transcript is reconstructed read-through from the source.
        let resolved = crate::session_store::SessionStore::Jsonl
            .load_fork_located(temp.path(), forked)
            .await
            .unwrap();
        assert_eq!(resolved.inherited, prefix.len());
        let mut expected = prefix;
        expected.push(marker);
        assert_eq!(resolved.entries, expected);
    }

    #[test]
    fn loads_legacy_v1_and_rewrites_as_jsonl() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join(".e-agent/sessions");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("old.json"),
            r#"{"version":1,"messages":[{"User":{"content":"hi"}}]}"#,
        )
        .unwrap();
        std::fs::write(directory.join("bad.json"), r#"{"version":2,"messages":[]}"#).unwrap();

        let loaded = Session::load(temp.path(), "old").unwrap();
        assert!(loaded.legacy);
        assert_eq!(loaded.entries.len(), 1);
        assert!(
            Session::load(temp.path(), "bad")
                .unwrap_err()
                .to_string()
                .contains("unsupported session version")
        );

        Session::rewrite(temp.path(), "old", &loaded.entries).unwrap();
        let migrated = Session::load(temp.path(), "old").unwrap();
        assert!(!migrated.legacy);
        assert_eq!(migrated.entries, loaded.entries);
    }

    #[test]
    fn rejects_invalid_names() {
        let temp = tempfile::tempdir().unwrap();
        assert!(Session::append(temp.path(), "../bad", &entries()).is_err());
    }

    #[test]
    fn new_ids_are_unique_sortable_and_valid_session_names() {
        let a = new_id();
        let b = new_id_prefixed("sub-");
        assert_ne!(a, b);
        // YYYYMMDD-HHMMSS-xxxx
        assert_eq!(a.len(), 8 + 1 + 6 + 1 + 4, "{a}");
        assert!(b.starts_with("sub-"));
        // Valid session names (file-system safe).
        Session::append(tempfile::tempdir().unwrap().path(), &a, &entries()[..1]).unwrap();
        // Timestamp prefix makes ids sortable by creation time (within the
        // same second the random suffix decides, so only the date part is
        // asserted here).
        let later = new_id();
        assert!(later[..15] >= a[..15]);
    }

    #[test]
    fn migrates_default_and_task_id_subagent_files_only() {
        let temp = tempfile::tempdir().unwrap();
        Session::append(temp.path(), "default", &entries()[..1]).unwrap();
        Session::append(temp.path(), "subagent-3", &entries()[..1]).unwrap();
        Session::append(temp.path(), "work", &entries()[..1]).unwrap();
        let migrated = migrate_legacy(temp.path());
        assert_eq!(migrated.len(), 2);
        let default_new = migrated
            .iter()
            .find(|(old, _)| old == "default")
            .map(|(_, new)| new.clone())
            .unwrap();
        assert!(default_new.starts_with("default-"));
        let sub_new = migrated
            .iter()
            .find(|(old, _)| old == "subagent-3")
            .map(|(_, new)| new.clone())
            .unwrap();
        assert!(sub_new.starts_with("sub-migrated-"));
        assert!(sub_new.ends_with("-3"));
        // Content preserved under the new ids; old files gone.
        assert_eq!(
            Session::load(temp.path(), &default_new).unwrap().entries,
            entries()[..1]
        );
        assert_eq!(
            Session::load(temp.path(), &sub_new).unwrap().entries,
            entries()[..1]
        );
        assert!(
            Session::load(temp.path(), "default")
                .unwrap()
                .entries
                .is_empty()
        );
        // Named sessions untouched; migration is idempotent.
        assert_eq!(Session::load(temp.path(), "work").unwrap().entries.len(), 1);
        assert!(migrate_legacy(temp.path()).is_empty());
    }

    fn take_unfinished_for_test(root: &Path, session: &str) -> Vec<String> {
        let tasks = Session::peek_unfinished_background(root, session).unwrap();
        let labels = tasks
            .iter()
            .map(|t| format_unfinished(t.task_id, &t.label, t.subagent_session_id.as_deref()))
            .collect();
        if !tasks.is_empty() {
            Session::consume_unfinished_background(root, session, &tasks).unwrap();
        }
        labels
    }

    #[test]
    fn background_record_lifecycle() {
        let temp = tempfile::tempdir().unwrap();
        // Nothing recorded: nothing to report.
        assert!(take_unfinished_for_test(temp.path(), "a").is_empty());

        Session::record_background_start(temp.path(), "a", 1, "sleep 100", None, None).unwrap();
        Session::record_background_start(temp.path(), "a", 2, "cargo build", None, None).unwrap();
        // Records are scoped per session: session b sees none of a's tasks.
        assert!(take_unfinished_for_test(temp.path(), "b").is_empty());
        // Task 1 completes while we are alive: only task 2 stays on record.
        Session::clear_background_task(temp.path(), "a", 1);
        assert_eq!(
            take_unfinished_for_test(temp.path(), "a"),
            vec!["task 2: cargo build".to_string()]
        );
        // take consumes the file: a second launch has nothing to report.
        assert!(take_unfinished_for_test(temp.path(), "a").is_empty());
        // Clearing the last recorded task removes the file entirely.
        Session::record_background_start(temp.path(), "a", 3, "x", None, None).unwrap();
        Session::clear_background_task(temp.path(), "a", 3);
        assert!(
            !temp
                .path()
                .join(".e-agent/sessions/a.background.jsonl")
                .exists()
        );
    }

    /// `rewrite_background_tasks` is the production writer: it rewrites the
    /// whole record file to exactly the live set, so removing an id drops its
    /// line and an empty set removes the file entirely (no append/clear pair
    /// any more, and no leftover row that a restart would report as killed).
    #[test]
    fn project_background_tasks_rewrites_exactly_the_live_set() {
        use crate::session_store::ProjectedBackgroundTask;
        let temp = tempfile::tempdir().unwrap();
        let session = "projected";
        let file = temp
            .path()
            .join(".e-agent/sessions/projected.background.jsonl");
        let tasks = [
            ProjectedBackgroundTask {
                id: 1,
                label: "cargo build".into(),
                full_command: Some("cargo build --release".into()),
                subagent_session_id: None,
            },
            ProjectedBackgroundTask {
                id: 2,
                label: "btw: side".into(),
                full_command: None,
                subagent_session_id: Some("btw-7".into()),
            },
        ];

        Session::rewrite_background_tasks(temp.path(), session, &tasks).unwrap();
        // Full commands must never be exposed by the ambient umask: the
        // temporary file is owner-only before the rename installs it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "task rows must stay owner-only");
        }
        let rows = Session::peek_unfinished_background(temp.path(), session).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].task_id, 1);
        assert_eq!(rows[0].label, "cargo build");
        assert_eq!(rows[0].subagent_session_id, None);
        assert_eq!(rows[1].task_id, 2);
        assert_eq!(rows[1].label, "btw: side");
        assert_eq!(rows[1].subagent_session_id.as_deref(), Some("btw-7"));
        // The full command survives the round-trip for the detail reader.
        assert_eq!(
            Session::task_full_command(temp.path(), session, 1).as_deref(),
            Some("cargo build --release")
        );
        assert_eq!(Session::task_full_command(temp.path(), session, 2), None);

        // One task completes: only the remaining id stays on record.
        Session::rewrite_background_tasks(temp.path(), session, &tasks[1..]).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"id\":2"), "remaining row written: {text}");
        assert!(!text.contains("\"id\":1"), "dropped row removed: {text}");
        let rows = Session::peek_unfinished_background(temp.path(), session).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].task_id, 2);

        // No live tasks: the file is gone, so a restart reports nothing.
        Session::rewrite_background_tasks(temp.path(), session, &[]).unwrap();
        assert!(!file.exists());
        assert!(
            Session::peek_unfinished_background(temp.path(), session)
                .unwrap()
                .is_empty()
        );
    }

    /// `record_background_start` persists the FULL command (not just the
    /// truncated label) under `"full_command"`; `task_full_command` reads
    /// it back by id. Consuming (peek+consume) still
    /// returns only labels, so the "killed on exit" notice text is
    /// unchanged; the full command stays retrievable separately until the
    /// record is consumed.
    #[test]
    fn background_consume_old_observation_preserves_same_key_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let session = "jsonl-recovery-race";
        Session::record_background_start(temp.path(), session, 7, "same label", None, None)
            .unwrap();
        let old = Session::peek_unfinished_background(temp.path(), session).unwrap();
        assert_eq!(old.len(), 1);

        // A restart can re-record the same task key before the old peek is
        // consumed. The raw line token must keep the replacement intact.
        Session::record_background_start(temp.path(), session, 7, "same label", None, None)
            .unwrap();
        Session::consume_unfinished_background(temp.path(), session, &old).unwrap();
        let replacement = Session::peek_unfinished_background(temp.path(), session).unwrap();
        assert_eq!(replacement.len(), 1);
        Session::consume_unfinished_background(temp.path(), session, &replacement).unwrap();
        assert!(
            Session::peek_unfinished_background(temp.path(), session)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn background_record_persists_full_command() {
        let temp = tempfile::tempdir().unwrap();
        let long = "cargo build --release --features very-long-feature-name --target x86_64-unknown-linux-gnu";
        Session::record_background_start(
            temp.path(),
            "cmd-store",
            1,
            "cargo build …",
            Some(long),
            None,
        )
        .unwrap();
        // Delegate-style record: no command.
        Session::record_background_start(temp.path(), "cmd-store", 2, "delegate work", None, None)
            .unwrap();

        // The raw JSON line carries the full command verbatim.
        let raw = std::fs::read_to_string(
            temp.path()
                .join(".e-agent/sessions/cmd-store.background.jsonl"),
        )
        .unwrap();
        let lines: Vec<serde_json::Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["full_command"].as_str(), Some(long));
        assert!(
            lines[1].get("full_command").is_none(),
            "delegate record has no command"
        );

        // Lookup by id returns the persisted full command; a missing id or
        // a record without the field returns None.
        assert_eq!(
            Session::task_full_command(temp.path(), "cmd-store", 1).as_deref(),
            Some(long)
        );
        assert_eq!(
            Session::task_full_command(temp.path(), "cmd-store", 2),
            None
        );
        assert_eq!(
            Session::task_full_command(temp.path(), "cmd-store", 99),
            None
        );

        // Old-format records (no `full_command` field) read back as None —
        // backwards compatible with records written before the field shipped.
        let dir = temp.path().join(".e-agent/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("legacy.background.jsonl"),
            "{\"id\":5,\"label\":\"old task\",\"owner\":\"x@y#z\"}\n",
        )
        .unwrap();
        assert_eq!(Session::task_full_command(temp.path(), "legacy", 5), None);

        // The consumption path is unchanged: labels only.
        assert_eq!(
            take_unfinished_for_test(temp.path(), "cmd-store"),
            vec![
                "task 1: cargo build …".to_string(),
                "task 2: delegate work".to_string()
            ]
        );
        // Records consumed → lookup gone with the file.
        assert_eq!(
            Session::task_full_command(temp.path(), "cmd-store", 1),
            None
        );
    }

    #[test]
    fn jsonl_exact_consume_preserves_identical_appended_record() {
        let temp = tempfile::tempdir().unwrap();
        Session::record_background_start(temp.path(), "same", 1, "x", None, None).unwrap();
        let tasks = Session::peek_unfinished_background(temp.path(), "same").unwrap();
        Session::record_background_start(temp.path(), "same", 1, "x", None, None).unwrap();
        Session::consume_unfinished_background(temp.path(), "same", &tasks).unwrap();
        let remaining =
            std::fs::read_to_string(temp.path().join(".e-agent/sessions/same.background.jsonl"))
                .unwrap();
        assert_eq!(remaining.lines().count(), 1);
    }

    #[test]
    fn jsonl_exact_consume_rejects_changed_or_missing_token() {
        let temp = tempfile::tempdir().unwrap();
        Session::record_background_start(temp.path(), "bad", 1, "x", None, None).unwrap();
        let mut tasks = Session::peek_unfinished_background(temp.path(), "bad").unwrap();
        std::fs::write(
            temp.path().join(".e-agent/sessions/bad.background.jsonl"),
            "changed\n",
        )
        .unwrap();
        assert!(Session::consume_unfinished_background(temp.path(), "bad", &tasks).is_err());
        tasks[0].raw = Some("bad\099\0missing".into());
        assert!(Session::consume_unfinished_background(temp.path(), "bad", &tasks).is_err());
    }

    #[test]
    fn format_unfinished_includes_subagent_session_only_when_present() {
        assert_eq!(format_unfinished(1, "sleep 100", None), "task 1: sleep 100");
        assert_eq!(
            format_unfinished(2, "cargo build", Some("sub-abc")),
            "task 2: cargo build (session: sub-abc)"
        );
        // Empty subagent session id is treated as absent (JSONL never
        // writes an empty string, but be defensive).
        assert_eq!(format_unfinished(3, "x", Some("")), "task 3: x");
    }

    // ── Located keys: append_located / load_located / read_field ──────

    use crate::output_receipt::{
        FieldId, VerifiedRef, issue_legacy_for_test, page_field, verify_legacy_for_test,
    };
    use crate::session_store::{LoadedLocated, LocatedKey};

    fn located_entries() -> Vec<SessionEntry> {
        vec![
            Message::User {
                content: "first".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }
            .into(),
            SessionEntry::BackgroundCompletion {
                archived_only: false,
                id: 1,
                output: "big-output".into(),
                label: None,
                started_at_ms: None,
                duration_ms: None,
                exit_code: None,
                signal: None,
                status: None,
                kind: None,
                cancellation_source: None,
            },
        ]
    }

    #[test]
    fn append_located_returns_exact_ordinals_and_hashes() {
        let temp = tempfile::tempdir().unwrap();
        let entries = located_entries();
        let locations = Session::append_located(temp.path(), "loc", &entries).unwrap();
        assert_eq!(locations.len(), 2);
        assert_eq!(locations[0].backend, "jsonl");
        assert_eq!(locations[0].session, "loc");
        assert_eq!(locations[0].fingerprint.len(), 32);
        assert_eq!(locations[0].entry_hash.len(), 64);
        assert!(matches!(locations[0].key, LocatedKey::Jsonl { ordinal: 0 }));
        assert!(matches!(locations[1].key, LocatedKey::Jsonl { ordinal: 1 }));
        // The entry hash is the hash of the exact persisted line.
        let raw = std::fs::read_to_string(temp.path().join(".e-agent/sessions/loc.jsonl")).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            locations[0].entry_hash,
            crate::session_store::entry_payload_hash(lines[0])
        );
        // Appending more continues the ordinals (append-only file).
        let more = Session::append_located(temp.path(), "loc", &entries[..1]).unwrap();
        assert!(matches!(more[0].key, LocatedKey::Jsonl { ordinal: 2 }));
    }

    #[test]
    fn load_located_roundtrips_and_aligns_with_entries() {
        let temp = tempfile::tempdir().unwrap();
        let entries = located_entries();
        let locations = Session::append_located(temp.path(), "loc", &entries).unwrap();
        let loaded: LoadedLocated = Session::load_located(temp.path(), "loc").unwrap();
        assert!(!loaded.legacy);
        assert_eq!(loaded.entries, entries);
        assert_eq!(
            loaded.locations,
            locations.into_iter().map(Some).collect::<Vec<_>>()
        );
        // Unknown session → empty.
        let empty = Session::load_located(temp.path(), "nope").unwrap();
        assert!(empty.entries.is_empty());
        assert!(empty.locations.is_empty());
    }

    #[test]
    fn direct_field_read_survives_reconstructed_jsonl_session_and_stays_current_session() {
        let temp = tempfile::tempdir().unwrap();
        let one = vec![SessionEntry::Message {
            message: crate::agent::Message::Tool {
                call_id: "a".into(),
                name: "x".into(),
                content: "first".into(),
                images: vec![],
                is_error: false,
                synthetic: false,
                audios: Vec::new(),
            },
        }];
        let two = vec![SessionEntry::Message {
            message: crate::agent::Message::Tool {
                call_id: "b".into(),
                name: "x".into(),
                content: "second".into(),
                images: vec![],
                is_error: false,
                synthetic: false,
                audios: Vec::new(),
            },
        }];
        Session::append(temp.path(), "one", &one).unwrap();
        Session::append(temp.path(), "two", &two).unwrap();
        // A reconstructed context needs only root + current session + durable ordinal.
        assert_eq!(
            Session::read_field_direct(temp.path(), "one", 0, FieldId::ToolContent).unwrap(),
            b"first"
        );
        assert_eq!(
            Session::read_field_direct(temp.path(), "two", 0, FieldId::ToolContent).unwrap(),
            b"second"
        );
    }

    #[test]
    fn load_located_legacy_json_has_no_locations() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join(".e-agent/sessions");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("old.json"),
            r#"{"version":1,"messages":[{"User":{"content":"hi"}}]}"#,
        )
        .unwrap();
        let loaded = Session::load_located(temp.path(), "old").unwrap();
        assert!(loaded.legacy);
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.locations, vec![None]);
    }

    #[test]
    fn read_field_returns_exact_persisted_field_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let entries = located_entries();
        let locations = Session::append_located(temp.path(), "loc", &entries).unwrap();

        // User content.
        let verified = VerifiedRef {
            location: locations[0].clone(),
            field: FieldId::UserContent,
            total: "first".len(),
        };
        assert_eq!(
            Session::read_field(temp.path(), &verified).unwrap(),
            b"first"
        );

        // Background completion output.
        let verified = VerifiedRef {
            location: locations[1].clone(),
            field: FieldId::BgOutput,
            total: "big-output".len(),
        };
        assert_eq!(
            Session::read_field(temp.path(), &verified).unwrap(),
            b"big-output"
        );
        // Wrong field for the entry → integrity ("no longer carries").
        let wrong = VerifiedRef {
            location: locations[1].clone(),
            field: FieldId::ToolContent,
            total: 0,
        };
        let err = Session::read_field(temp.path(), &wrong).unwrap_err();
        assert!(
            format!("{err:#}").contains("integrity"),
            "wrong field must be an integrity error: {err:#}"
        );
    }

    #[test]
    fn read_field_rejects_hash_drift_and_missing_ordinal() {
        let temp = tempfile::tempdir().unwrap();
        let entries = located_entries();
        let locations = Session::append_located(temp.path(), "loc", &entries).unwrap();
        // Tampered entry hash → integrity (a rewritten file or a retargeted
        // ordinal can never satisfy an old ref).
        let mut tampered = locations[0].clone();
        tampered.entry_hash = "0".repeat(64);
        let verified = VerifiedRef {
            location: tampered,
            field: FieldId::UserContent,
            total: 5,
        };
        let err = Session::read_field(temp.path(), &verified).unwrap_err();
        assert!(format!("{err:#}").contains("integrity"), "{err:#}");

        // Ordinal past the end of the file → integrity.
        let mut missing = locations[0].clone();
        missing.key = LocatedKey::Jsonl { ordinal: 99 };
        let verified = VerifiedRef {
            location: missing,
            field: FieldId::UserContent,
            total: 5,
        };
        let err = Session::read_field(temp.path(), &verified).unwrap_err();
        assert!(format!("{err:#}").contains("integrity"), "{err:#}");

        // Wrong workspace fingerprint → integrity.
        let mut foreign = locations[0].clone();
        foreign.fingerprint = "1".repeat(32);
        let verified = VerifiedRef {
            location: foreign,
            field: FieldId::UserContent,
            total: 5,
        };
        let err = Session::read_field(temp.path(), &verified).unwrap_err();
        assert!(format!("{err:#}").contains("integrity"), "{err:#}");
    }

    #[test]
    fn read_field_total_drift_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let entries = located_entries();
        let locations = Session::append_located(temp.path(), "loc", &entries).unwrap();
        let verified = VerifiedRef {
            location: locations[0].clone(),
            field: FieldId::UserContent,
            total: 999, // wrong total
        };
        let err = Session::read_field(temp.path(), &verified).unwrap_err();
        assert!(
            format!("{err:#}").contains("size changed"),
            "total drift must be an integrity error: {err:#}"
        );
    }

    /// End-to-end page reconstruction: bound a field into a receipt,
    /// verify, read the exact full field, and page it with UTF-8-safe
    /// boundaries — the exact `read_output` contract.
    #[test]
    fn jsonl_page_reconstruction_with_receipt() {
        let temp = tempfile::tempdir().unwrap();
        let entries = located_entries();
        let locations = Session::append_located(temp.path(), "loc", &entries).unwrap();
        // Page the persisted "big-output" field.
        let receipt = issue_legacy_for_test(&locations[1], FieldId::BgOutput, "big-output".len());
        let verified = verify_legacy_for_test(&receipt).unwrap();
        let bytes = Session::read_field(temp.path(), &verified).unwrap();
        assert_eq!(bytes, b"big-output");
        let page = page_field(&bytes, 0, 2048).unwrap();
        assert_eq!(page.total_bytes, 10);
        assert_eq!(page.sha256.len(), 64);
        assert_eq!(page.text, "big-output");
        assert_eq!(page.next_offset, None);

        // A larger multibyte field: append it, page it in a chain, and
        // rebuild byte-exactly (UTF-8 seams never split chars).
        let output = format!("{}{}{}", "α".repeat(1000), "MIDDLE", "€".repeat(500));
        let entry = SessionEntry::BackgroundCompletion {
            archived_only: false,
            id: 2,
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
        let more = Session::append_located(temp.path(), "loc", &[entry]).unwrap();
        let receipt = issue_legacy_for_test(&more[0], FieldId::BgOutput, output.len());
        let verified = verify_legacy_for_test(&receipt).unwrap();
        let bytes = Session::read_field(temp.path(), &verified).unwrap();
        assert_eq!(bytes, output.as_bytes());
        let mut rebuilt = Vec::new();
        let mut offset = Some(0usize);
        while let Some(next) = offset {
            let page = page_field(&bytes, next, 1500).unwrap();
            rebuilt.extend_from_slice(page.text.as_bytes());
            offset = page.next_offset;
        }
        assert_eq!(rebuilt, output.as_bytes(), "paging chain must be lossless");
    }

    /// Session-name validation enforces the shared length bound too.
    #[test]
    fn validate_session_name_enforces_length_bound() {
        assert!(validate_session_name("ok-session_1").is_ok());
        let long = "x".repeat(crate::session_store::MAX_SESSION_ID_LEN);
        assert!(validate_session_name(&long).is_ok());
        let too_long = "x".repeat(crate::session_store::MAX_SESSION_ID_LEN + 1);
        assert!(validate_session_name(&too_long).is_err());
    }

    /// Concurrent writers (each with its own fd) must never interleave
    /// count and append: the returned ordinals are the file's true
    /// physical positions — contiguous, unique, and matching the loaded
    /// lines. The exclusive flock window covers
    /// count+serialize+append+sync+location construction.
    #[cfg(unix)]
    #[test]
    fn concurrent_appends_produce_contiguous_ordinals() {
        use std::sync::Arc;
        let root = tempfile::tempdir().unwrap();
        let session = "race-jsonl";
        let n = 8;
        let entries: Arc<Vec<SessionEntry>> = Arc::new(
            (0..n)
                .map(|i| {
                    Message::User {
                        content: format!("writer {i}"),
                        images: vec![],
                        audios: Vec::new(),
                        videos: Vec::new(),
                    }
                    .into()
                })
                .collect(),
        );
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let root = root.path().to_path_buf();
                let entries = entries.clone();
                std::thread::spawn(move || {
                    Session::append_located(&root, session, std::slice::from_ref(&entries[i]))
                        .unwrap()
                })
            })
            .collect();
        let mut ordinals: Vec<i64> = handles
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .unwrap()
                    .into_iter()
                    .map(|location| match location.key {
                        crate::session_store::LocatedKey::Jsonl { ordinal } => ordinal,
                        _ => panic!("jsonl location"),
                    })
            })
            .collect();
        ordinals.sort_unstable();
        assert_eq!(
            ordinals,
            (0..n as i64).collect::<Vec<i64>>(),
            "returned ordinals must be the true contiguous physical positions"
        );
        // The physical file agrees: n non-blank lines, aligned 1:1.
        let loaded = Session::load_located(root.path(), session).unwrap();
        assert_eq!(loaded.entries.len(), n);
        for (i, location) in loaded.locations.iter().enumerate() {
            match location {
                Some(crate::session_store::EntryLocation {
                    key: crate::session_store::LocatedKey::Jsonl { ordinal },
                    ..
                }) => assert_eq!(*ordinal, i as i64),
                other => panic!("every line must be located, got {other:?}"),
            }
        }
    }

    /// A receipt issued against one workspace root is rejected by
    /// `read_field` bound to a DIFFERENT root — the receipt's workspace
    /// (and, for uniformity, backend-instance) binding never resolves
    /// against another root.
    #[test]
    fn read_field_rejects_foreign_workspace_root() {
        use crate::output_receipt::{FieldId, issue_legacy_for_test, verify_legacy_for_test};
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let session = "sess";
        let entry = SessionEntry::BackgroundCompletion {
            archived_only: false,
            id: 1,
            output: "out".into(),
            label: None,
            started_at_ms: None,
            duration_ms: None,
            exit_code: None,
            signal: None,
            status: None,
            kind: None,
            cancellation_source: None,
        };
        let locations =
            Session::append_located(dir_a.path(), session, std::slice::from_ref(&entry)).unwrap();
        let receipt = issue_legacy_for_test(&locations[0], FieldId::BgOutput, 3);
        let verified = verify_legacy_for_test(&receipt).unwrap();
        // The owning root resolves; a different root is rejected with an
        // integrity binding error (different workspace / instance).
        assert_eq!(
            Session::read_field(dir_a.path(), &verified).unwrap(),
            b"out".to_vec()
        );
        let err = Session::read_field(dir_b.path(), &verified).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("different workspace") || text.contains("backend instance"),
            "{text}"
        );
    }
}
