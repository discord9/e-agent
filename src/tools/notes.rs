use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::{
    Mutex,
    atomic::{AtomicU64, Ordering},
};

use async_trait::async_trait;
use cap_std::fs::Dir;
use serde::Serialize;
use serde_json::{Value, json};

use crate::agent::{Tool, ToolOutput, ToolSpec};
use crate::workspace::{FILE_ALREADY_EXISTS, Workspace};

const DEFAULT_LIMIT: usize = 100;
const READ_LIMIT: usize = 64 * 1024;
/// Notes root, relative to the workspace.
const NOTES_ROOT: &str = ".e-agent/notes";
/// Topic notes are derived deterministically under this directory.
const TOPICS_DIR: &str = "topics";
/// Previous versions of a topic note; never traversed, listed, or searched.
const HISTORY_DIR: &str = ".history";
/// Per-topic write locks (an exclusive-create file each); internal.
const LOCKS_DIR: &str = ".locks";
/// Directories under the notes root that hold tool bookkeeping, never notes.
const INTERNAL_DIRS: [&str; 2] = [HISTORY_DIR, LOCKS_DIR];
/// Root directories a plain `path` write may not address: `topics` is derived
/// from `topic:` and the other two are the tool's own bookkeeping.
const RESERVED_WRITE_DIRS: [&str; 3] = [TOPICS_DIR, HISTORY_DIR, LOCKS_DIR];
/// Lock acquisition polls this often ...
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(25);
/// ... and gives up after this long, as an explicit tool error. A lock is
/// NEVER stolen: a crashed writer's leftover file is removed by a human. The
/// test build shortens it so the explicit-timeout path is exercisable without
/// a two-second wait per case (production keeps the real bound).
#[cfg(not(test))]
const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(test)]
const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(150);
/// Archived version names are `<ms>.md`, `<ms>-1.md`, ... — this many tries.
const ARCHIVE_ATTEMPTS: u32 = 100;
/// A single search hit's content preview is capped at this many bytes.
const SEARCH_HIT_LIMIT: usize = 4 * 1024;
/// A single search stops accumulating matches after this many bytes.
const SEARCH_MATCH_LIMIT: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorKind {
    List,
    Search,
}

#[derive(Debug)]
struct Cursor {
    token: String,
    kind: CursorKind,
    items: Vec<String>,
    errors: Vec<NoteError>,
    position: usize,
}

#[derive(Debug, Clone, Serialize)]
struct NoteError {
    path: String,
    reason: String,
}

struct Files {
    paths: Vec<String>,
    errors: Vec<NoteError>,
}

pub struct Notes {
    workspace: Workspace,
    read_only: bool,
    cursor: Mutex<Option<Cursor>>,
    next_token: AtomicU64,
}

pub fn notes_tool(workspace: &Workspace, read_only: bool) -> Box<dyn Tool> {
    Box::new(Notes::new(workspace.clone(), read_only))
}

impl Notes {
    pub fn new(workspace: Workspace, read_only: bool) -> Self {
        Self {
            workspace,
            read_only,
            cursor: Mutex::new(None),
            next_token: AtomicU64::new(1),
        }
    }

    fn path(value: Option<&Value>, required: bool) -> Result<PathBuf, String> {
        let text = value.and_then(Value::as_str);
        if required && text.is_none() {
            return Err("notes `path` must be a non-empty string".into());
        }
        let text = text.unwrap_or("");
        if text.is_empty() {
            return if required {
                Err("notes `path` must be a non-empty string".into())
            } else {
                Ok(PathBuf::new())
            };
        }
        let path = Path::new(text);
        if path.is_absolute()
            || path
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err("notes path must be relative and contain only normal components".into());
        }
        Ok(path.to_owned())
    }

    fn fields(object: &serde_json::Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
        if let Some(name) = object.keys().find(|name| !allowed.contains(&name.as_str())) {
            return Err(format!(
                "notes field `{name}` is not allowed for this action"
            ));
        }
        Ok(())
    }

    fn limit(value: Option<&Value>, default: usize) -> Result<usize, String> {
        let limit = value.map_or(Ok(default), |value| {
            value
                .as_u64()
                .and_then(|number| usize::try_from(number).ok())
                .ok_or_else(|| "notes `limit` must be a positive integer".to_owned())
        })?;
        if limit == 0 {
            return Err("notes `limit` must be a positive integer".into());
        }
        Ok(limit)
    }

    fn cursor_arg(object: &serde_json::Map<String, Value>) -> Result<Option<&str>, String> {
        match object.get("cursor") {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_str()
                .map(Some)
                .ok_or("notes `cursor` must be a string or null".into()),
        }
    }

    fn next_token(&self) -> String {
        format!("notes-{}", self.next_token.fetch_add(1, Ordering::Relaxed))
    }

    fn path_label(path: &Path) -> String {
        if path.as_os_str().is_empty() {
            ".".into()
        } else {
            path.to_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{path:?}"))
        }
    }

    fn error(errors: &mut Vec<NoteError>, path: &Path, reason: impl Into<String>) {
        errors.push(NoteError {
            path: Self::path_label(path),
            reason: reason.into(),
        });
    }

    /// One page of `list`/`search` paths. An empty `prefix` IS the notes root,
    /// where the tool's internal directories are skipped; a nested
    /// `.history`/`.locks` directory is an ordinary note scope.
    fn list_files(
        directory: &Dir,
        prefix: &Path,
        output: &mut Vec<String>,
        errors: &mut Vec<NoteError>,
    ) {
        let entries = match directory.entries() {
            Ok(entries) => entries,
            Err(error) => {
                Self::error(errors, prefix, format!("list failed: {error}"));
                return;
            }
        };
        let mut entries = entries
            .filter_map(|entry| match entry {
                Ok(entry) => Some(entry),
                Err(error) => {
                    Self::error(errors, prefix, format!("directory entry failed: {error}"));
                    None
                }
            })
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name();
            let path = prefix.join(&name);
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) => {
                    Self::error(errors, &path, format!("metadata failed: {error}"));
                    continue;
                }
            };
            if kind.is_symlink() {
                continue;
            }
            let Some(name) = name.to_str() else {
                Self::error(errors, &path, "path is not valid UTF-8");
                continue;
            };
            let path = prefix.join(name);
            if kind.is_dir() {
                // Tool bookkeeping lives at the notes ROOT only; it is
                // skipped BEFORE descending, so it is never a note and an
                // enumeration error inside it cannot leak into a result. The
                // name is matched by the SAME case-insensitive predicate as
                // the write and scope checks: a `.HISTORY` directory is the
                // archive on a case-insensitive volume.
                if prefix.as_os_str().is_empty()
                    && Self::reserved_root(&path).is_some_and(|dir| INTERNAL_DIRS.contains(&dir))
                {
                    continue;
                }
                match entry.open_dir() {
                    Ok(child) => Self::list_files(&child, &path, output, errors),
                    Err(error) => {
                        Self::error(errors, &path, format!("open directory failed: {error}"));
                    }
                }
            } else if kind.is_file() {
                output.push(path.to_str().expect("listed paths are UTF-8").to_owned());
            }
        }
    }

    fn files(&self, scope: &Path) -> Result<Option<Files>, String> {
        // The root-level internal directories are not a note scope: listing
        // inside one is an explicit error in ONE place (the same
        // [`Self::reserved_root`] predicate the write side uses), never a
        // silently empty page. `topics` stays listable — reading derived
        // notes is exactly what `list` is for.
        if let Some(internal) = Self::reserved_root(scope).filter(|dir| INTERNAL_DIRS.contains(dir))
        {
            return Err(format!(
                "notes scope `{}` is inside the internal `{internal}` directory; list and search cover notes only",
                Self::path_label(scope)
            ));
        }
        // Same Windows 8.3 short-name hazard as the write side: `LOCKS~1`
        // may be the internal `.locks` directory.
        if Self::short_name_alias(
            Self::first_component(scope).unwrap_or_default(),
            cfg!(windows),
        ) {
            return Err(format!(
                "notes scope `{}`: a first component containing `~` may be an 8.3 short-name alias of a reserved directory on Windows ({TOPICS_DIR}/{HISTORY_DIR}/{LOCKS_DIR}); scope the long directory name instead (if a legitimate root name itself contains `~`, pick one without it)",
                Self::path_label(scope)
            ));
        }
        let Some(root) = self
            .workspace
            .try_open_dir(NOTES_ROOT)
            .map_err(|error| format!("notes root failed: {error}"))?
        else {
            return Ok(None);
        };
        let directory = if scope.as_os_str().is_empty() {
            root
        } else {
            root.open_dir(scope).map_err(|error| {
                format!(
                    "notes directory `{}` failed: {error}",
                    Self::path_label(scope)
                )
            })?
        };
        let mut paths = Vec::new();
        let mut errors = Vec::new();
        Self::list_files(&directory, scope, &mut paths, &mut errors);
        paths.sort();
        Ok(Some(Files { paths, errors }))
    }

    fn page_locked(
        slot: &mut Option<Cursor>,
        kind: CursorKind,
        limit: usize,
    ) -> Result<ToolOutput, String> {
        let cursor = slot.as_mut().ok_or("notes cursor is missing or expired")?;
        if cursor.kind != kind {
            return Err(if kind == CursorKind::List {
                "notes cursor belongs to a search; start a new list"
            } else {
                "notes cursor belongs to a list; start a new search"
            }
            .into());
        }
        let end = cursor
            .position
            .saturating_add(limit)
            .min(cursor.items.len());
        let page = cursor.items[cursor.position..end].to_vec();
        let errors = cursor.errors.clone();
        let incomplete = !errors.is_empty();
        let has_more = end < cursor.items.len();
        cursor.position = end;
        let token = cursor.token.clone();
        if !has_more {
            *slot = None;
        }
        let key = if kind == CursorKind::List {
            "notes"
        } else {
            "results"
        };
        Ok(ToolOutput::text(
            json!({
                key: page,
                "has_more": has_more,
                "cursor": has_more.then_some(token),
                "incomplete": incomplete,
                "errors": errors,
            })
            .to_string(),
        ))
    }

    fn start_page(
        &self,
        kind: CursorKind,
        items: Vec<String>,
        errors: Vec<NoteError>,
        limit: usize,
    ) -> Result<ToolOutput, String> {
        let mut slot = self
            .cursor
            .lock()
            .map_err(|_| "notes cursor lock is poisoned".to_owned())?;
        *slot = Some(Cursor {
            token: self.next_token(),
            kind,
            items,
            errors,
            position: 0,
        });
        Self::page_locked(&mut slot, kind, limit)
    }

    fn continue_page(
        &self,
        kind: CursorKind,
        token: &str,
        limit: usize,
    ) -> Result<ToolOutput, String> {
        let mut slot = self
            .cursor
            .lock()
            .map_err(|_| "notes cursor lock is poisoned".to_owned())?;
        let current = slot.as_ref().ok_or("notes cursor is missing or expired")?;
        if current.token != token {
            return Err("notes cursor is missing or expired".into());
        }
        Self::page_locked(&mut slot, kind, limit)
    }

    fn list(&self, object: &serde_json::Map<String, Value>) -> Result<ToolOutput, String> {
        let cursor = Self::cursor_arg(object)?;
        let limit = Self::limit(object.get("limit"), DEFAULT_LIMIT)?;
        if let Some(token) = cursor {
            Self::fields(object, &["action", "cursor", "limit"])?;
            return self.continue_page(CursorKind::List, token, limit);
        }
        Self::fields(object, &["action", "path", "cursor", "limit"])?;
        let scope = Self::path(object.get("path"), false)?;
        let Some(items) = self.files(&scope)? else {
            *self
                .cursor
                .lock()
                .map_err(|_| "notes cursor lock is poisoned".to_owned())? = None;
            return Ok(ToolOutput::text(
                json!({"notes": [], "has_more": false, "cursor": null, "incomplete": false, "errors": []}).to_string(),
            ));
        };
        self.start_page(CursorKind::List, items.paths, items.errors, limit)
    }

    fn note_text(&self, path: &Path) -> Result<String, String> {
        let label = Self::path_label(path);
        let logical = Self::logical(path);
        let bytes = self
            .workspace
            .read(&logical)
            .map_err(|error| format!("note `{label}` read failed: {error}"))?;
        String::from_utf8(bytes).map_err(|_| format!("note `{label}` is not valid UTF-8"))
    }

    fn search(&self, object: &serde_json::Map<String, Value>) -> Result<ToolOutput, String> {
        let cursor = Self::cursor_arg(object)?;
        let limit = Self::limit(object.get("limit"), DEFAULT_LIMIT)?;
        if let Some(token) = cursor {
            Self::fields(object, &["action", "cursor", "limit"])?;
            return self.continue_page(CursorKind::Search, token, limit);
        }
        Self::fields(object, &["action", "path", "cursor", "limit", "query"])?;
        let scope = Self::path(object.get("path"), false)?;
        let query = object
            .get("query")
            .and_then(Value::as_str)
            .ok_or("notes `query` must be a string")?
            .to_lowercase();
        let Some(files) = self.files(&scope)? else {
            *self
                .cursor
                .lock()
                .map_err(|_| "notes cursor lock is poisoned".to_owned())? = None;
            return Ok(ToolOutput::text(
                json!({"results": [], "has_more": false, "cursor": null, "incomplete": false, "errors": []}).to_string(),
            ));
        };
        let mut results = Vec::new();
        let mut errors = files.errors;
        let mut matched_bytes = 0usize;
        'files: for path in files.paths {
            match self.note_text(Path::new(&path)) {
                Ok(text) => {
                    for (line, content) in text.lines().enumerate() {
                        if content.to_lowercase().contains(&query) {
                            let hit = format!(
                                "{path}:{}: {}",
                                line + 1,
                                truncate_hit(content, SEARCH_HIT_LIMIT)
                            );
                            matched_bytes = matched_bytes.saturating_add(hit.len());
                            results.push(hit);
                            if matched_bytes > SEARCH_MATCH_LIMIT {
                                Self::error(
                                    &mut errors,
                                    Path::new(&path),
                                    format!(
                                        "notes search stopped after {SEARCH_MATCH_LIMIT} bytes of matches; narrow the query or scope it to a smaller `path` (stopped at `{path}`)"
                                    ),
                                );
                                break 'files;
                            }
                        }
                    }
                }
                Err(reason) => Self::error(&mut errors, Path::new(&path), reason),
            }
        }
        self.start_page(CursorKind::Search, results, errors, limit)
    }

    fn read(&self, object: &serde_json::Map<String, Value>) -> Result<ToolOutput, String> {
        let path = Self::path(object.get("path"), true)?;
        let offset = super::optional_usize(&Value::Object(object.clone()), "offset")?.unwrap_or(0);
        let limit = Self::limit(object.get("limit"), READ_LIMIT)?;
        if limit > READ_LIMIT {
            return Err(format!(
                "notes `limit` must not exceed {READ_LIMIT} for note `{}`",
                Self::path_label(&path)
            ));
        }
        let text = self.note_text(&path)?;
        if offset > text.len() {
            return Err(format!(
                "notes `offset` is past the end of note `{}`",
                Self::path_label(&path)
            ));
        }
        if !text.is_char_boundary(offset) {
            return Err(format!(
                "notes `offset` must be a UTF-8 byte boundary in note `{}`",
                Self::path_label(&path)
            ));
        }
        let mut end = offset.saturating_add(limit).min(text.len());
        while end > offset && !text.is_char_boundary(end) {
            end -= 1;
        }
        let has_more = end < text.len();
        Ok(ToolOutput::text(
            json!({
                "path": path.to_string_lossy(), "content": &text[offset..end], "offset": offset,
                "next_offset": has_more.then_some(end), "has_more": has_more
            })
            .to_string(),
        ))
    }

    /// A topic note, as `(derived path under the notes root, history dir,
    /// topic name)`. The topic is a single NORMAL file name — never a
    /// directory, never a platform-special name — so the derived path is
    /// deterministic.
    fn topic(arguments: &Value) -> Result<(PathBuf, PathBuf, String), String> {
        // A non-string (or absent) `topic` is caught here; the empty and
        // whitespace-only cases fall through to the trim check below.
        let topic = super::required_string(arguments, "topic")?;
        if topic.trim().is_empty() {
            return Err("notes `topic` must be a non-empty string".into());
        }
        // `.` names a directory; `:` makes a drive/stream name on Windows;
        // separators, `..`, and control characters escape or corrupt the
        // derived path; a trailing `.`/space and the reserved device names
        // are silently rewritten or rejected by Windows. The `file_name`
        // check is the last platform-neutral gate. A name is used VERBATIM:
        // surrounding whitespace is an argument error, never a split
        // identity, so `"a"` and `"a "` can never map onto one note.
        if topic != topic.trim()
            || topic.ends_with('.')
            || topic == "."
            || topic.contains('/')
            || topic.contains('\\')
            || topic.contains(':')
            || topic.contains("..")
            || topic.chars().any(char::is_control)
            || Path::new(topic).file_name() != Some(OsStr::new(topic))
            || reserved_topic_name(topic)
        {
            return Err(format!(
                "notes `topic` `{topic}` must be a single normal file name: no `/`, `\\`, `:`, `..`, leading/trailing whitespace, trailing `.`, reserved device names (CON/PRN/AUX/NUL/COM1-9/LPT1-9), or control characters"
            ));
        }
        Ok((
            Path::new(TOPICS_DIR).join(format!("{topic}.md")),
            Path::new(HISTORY_DIR).join(topic),
            topic.to_owned(),
        ))
    }

    /// The tool's own root directory a path/scope starts with, if any:
    /// `topics` (derived by `topic:` writes) or the internal `.history` /
    /// `.locks`, returned as the CANONICAL spelling. ONE predicate serves the
    /// write-side rejection, the list/search scope check, and the root
    /// traversal skip, so the three can never disagree.
    ///
    /// The comparison is ASCII-case-insensitive: on a default Windows volume
    /// `TOPICS/t.md` IS `topics/t.md` (and `.HISTORY` IS `.history`), so a
    /// case-sensitive check would let such a path slip past the derived
    /// namespace, the per-topic lock, and the archive.
    fn reserved_root(path: &Path) -> Option<&'static str> {
        let first = Self::first_component(path)?;
        RESERVED_WRITE_DIRS
            .iter()
            .copied()
            .find(|dir| first.eq_ignore_ascii_case(dir))
    }

    /// `path`'s first component as text, when it is a normal one.
    fn first_component(path: &Path) -> Option<&str> {
        match path.components().next() {
            Some(Component::Normal(first)) => first.to_str(),
            _ => None,
        }
    }

    /// Whether a first component may be an NTFS 8.3 SHORT NAME: `.locks` and
    /// `.history` lead with a dot, which is not a legal 8.3 name, so a volume
    /// that generates short names gives them one (`LOCKS~1`, `HISTOR~1`). Such
    /// a component would alias a reserved directory while matching no reserved
    /// spelling, so on Windows a `path` (or a list/search scope) whose first
    /// component contains `~` is rejected with a "use the long name" error.
    ///
    /// Pure and platform-parameterized on purpose — the caller passes
    /// `cfg!(windows)`, so both branches are testable on any host. Unix is
    /// deliberately untouched: `foo~` is an ordinary file name there.
    fn short_name_alias(first: &str, windows: bool) -> bool {
        windows && first.contains('~')
    }

    /// A note's workspace-relative path: the notes root plus its derived path.
    fn logical(path: &Path) -> String {
        Path::new(NOTES_ROOT)
            .join(path)
            .to_string_lossy()
            .into_owned()
    }

    async fn write(&self, arguments: &Value) -> Result<ToolOutput, String> {
        let object = arguments
            .as_object()
            .ok_or("notes arguments must be a JSON object")?;
        // Presence, not the parsed value, picks the shape: `topic: null` and
        // `path: ""` are arguments, not absences.
        let (path, topic) = match (object.contains_key("path"), object.contains_key("topic")) {
            (true, true) => {
                return Err(
                    "notes `path` and `topic` are mutually exclusive: pass exactly one".into(),
                );
            }
            (false, false) => {
                return Err("notes write needs exactly one of `path` or `topic`".into());
            }
            (true, false) => {
                let path = Self::path(object.get("path"), true)?;
                // The derived namespaces are not writable by explicit path:
                // `topics/<name>.md` is what `topic:` owns, and `.history` /
                // `.locks` are the tool's own bookkeeping.
                if let Some(dir) = Self::reserved_root(&path) {
                    return Err(format!(
                        "notes path `{}` is inside `{dir}`, which the tool derives itself: topic notes use `topic:`; those directories are derived/internal",
                        Self::path_label(&path)
                    ));
                }
                // Windows 8.3 SHORT NAMES can alias one of those reserved
                // roots (`.locks` is not a legal 8.3 name, so the volume may
                // call it `LOCKS~1`), which no reserved spelling matches.
                if Self::short_name_alias(
                    Self::first_component(&path).unwrap_or_default(),
                    cfg!(windows),
                ) {
                    return Err(format!(
                        "notes path `{}`: a first component containing `~` may be an 8.3 short-name alias of a reserved directory on Windows ({TOPICS_DIR}/{HISTORY_DIR}/{LOCKS_DIR}); write the long directory name instead (if a legitimate root name itself contains `~`, pick one without it)",
                        Self::path_label(&path)
                    ));
                }
                (path, None)
            }
            (false, true) => {
                let (path, history, name) = Self::topic(arguments)?;
                (path, Some((history, name)))
            }
        };
        let content = object
            .get("content")
            .and_then(Value::as_str)
            .ok_or("notes `content` must be a string")?
            .to_owned();
        let written = json!({"written": path.to_string_lossy()}).to_string();
        let logical = Self::logical(&path);
        let Some((history, name)) = topic else {
            // A plain path write keeps its historical last-writer-wins shape.
            self.workspace.write(&logical, content.as_bytes())?;
            return Ok(ToolOutput::text(written));
        };
        // The lock WAIT runs here on the async side: a cancelled call simply
        // drops this future instead of continuing into the write once the
        // holder releases the lock. Only the short read→archive→write
        // transaction below is moved onto a blocking thread, and the guard
        // travels with it (released on that thread).
        let lock = TopicLock::acquire(&self.workspace, &name).await?;
        let workspace = self.workspace.clone();
        tokio::task::spawn_blocking(move || {
            write_locked(&workspace, &logical, &history, lock, &content)
        })
        .await
        .map_err(|error| format!("notes topic write task failed: {error}"))??;
        Ok(ToolOutput::text(written))
    }
}

/// The short locked transaction, run on a blocking thread: read the previous
/// version, archive it exclusively, then replace the note. The caller already
/// holds the per-topic lock; the guard is OWNED here so it is released on this
/// thread when the transaction ends — success or failure — and any failure
/// leaves the note untouched.
fn write_locked(
    workspace: &Workspace,
    logical: &str,
    history: &Path,
    lock: TopicLock,
    content: &str,
) -> Result<(), String> {
    let _lock = lock;
    if workspace.exists(logical)? {
        let previous = workspace.read(logical)?;
        archive(workspace, history, &previous)?;
    }
    workspace.write(logical, content.as_bytes())
}

/// Archive one version under the current wall-clock stamp.
fn archive(workspace: &Workspace, history: &Path, previous: &[u8]) -> Result<(), String> {
    archive_with_stamp(workspace, history, previous, unix_millis())
}

/// Exclusively create one archived version under `.history/<topic>/`, trying
/// `<stamp>.md`, `<stamp>-1.md`, ... so no version is ever clobbered —
/// including two writes inside the same millisecond. A name collision is
/// [`FILE_ALREADY_EXISTS`] from [`Workspace::write_new`].
fn archive_with_stamp(
    workspace: &Workspace,
    history: &Path,
    previous: &[u8],
    stamp: u128,
) -> Result<(), String> {
    for attempt in 0..ARCHIVE_ATTEMPTS {
        let name = if attempt == 0 {
            format!("{stamp}.md")
        } else {
            format!("{stamp}-{attempt}.md")
        };
        let archived = Path::new(NOTES_ROOT)
            .join(history)
            .join(name)
            .to_string_lossy()
            .into_owned();
        match workspace.write_new(&archived, previous) {
            Ok(()) => return Ok(()),
            Err(error) if error == FILE_ALREADY_EXISTS => continue,
            Err(error) => return Err(format!("notes archive `{archived}` failed: {error}")),
        }
    }
    Err(format!(
        "notes archive for `{}` failed: no free version name after {ARCHIVE_ATTEMPTS} attempts",
        Notes::path_label(history)
    ))
}

/// Windows reserves these device names (case-insensitive and
/// extension-insensitive: `CON`, `con.txt`): such a note could not exist on a
/// Windows workspace, so the topic is rejected on EVERY platform. Windows also
/// counts the superscript digits `¹²³` as digits in device names (`COM¹`,
/// `LPT³.ext`), so they are normalized before matching.
fn reserved_topic_name(topic: &str) -> bool {
    let stem = topic
        .split('.')
        .next()
        .unwrap_or(topic)
        .chars()
        .map(|letter| match letter {
            '¹' => '1',
            '²' => '2',
            '³' => '3',
            other => other,
        })
        .collect::<String>()
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix)
            .is_some_and(|digit| digit.len() == 1 && ("1"..="9").contains(&digit))
    })
}

/// Exclusive per-topic write lock; removing the lock file on drop covers both
/// the success and every error path. The lock is never stolen: a file left by
/// a crashed writer fails the write explicitly until a human removes it.
struct TopicLock {
    workspace: Workspace,
    path: String,
}

impl TopicLock {
    /// Acquire `.locks/<topic>.lock` with an exclusive create (whose content
    /// is the current unix ms). Another writer holds it when the file already
    /// exists: await [`LOCK_RETRY`] and fail explicitly after [`LOCK_TIMEOUT`]
    /// with the path to remove.
    ///
    /// The wait is ASYNC on purpose: a cancelled tool call must stop waiting,
    /// never wake up later and start modifying the note once the holder lets
    /// go. No blocking-thread retry loop exists anywhere.
    async fn acquire(workspace: &Workspace, topic: &str) -> Result<Self, String> {
        let path = Path::new(NOTES_ROOT)
            .join(LOCKS_DIR)
            .join(format!("{topic}.lock"))
            .to_string_lossy()
            .into_owned();
        let started = std::time::Instant::now();
        loop {
            match workspace.write_new(&path, unix_millis().to_string()) {
                Ok(()) => {
                    return Ok(Self {
                        workspace: workspace.clone(),
                        path,
                    });
                }
                Err(error) if error == FILE_ALREADY_EXISTS => {
                    if started.elapsed() >= LOCK_TIMEOUT {
                        return Err(format!(
                            "notes topic `{topic}` is locked by another writer (`{path}`); giving up after {}s ({error}). Locks are never stolen: if you are certain no writer is alive (e.g. it crashed), delete `{path}` and retry.",
                            LOCK_TIMEOUT.as_secs()
                        ));
                    }
                    tokio::time::sleep(LOCK_RETRY).await;
                }
                Err(error) => return Err(format!("notes topic lock `{path}` failed: {error}")),
            }
        }
    }
}

impl Drop for TopicLock {
    fn drop(&mut self) {
        let _ = self.workspace.remove_file(&self.path);
    }
}

#[async_trait]
impl Tool for Notes {
    fn spec(&self) -> ToolSpec {
        let mut properties = json!({
            "action": {"type":"string", "enum": if self.read_only {json!(["list","read","search"])} else {json!(["list","read","search","write"]) }},
            "path": {"type":"string", "description":"path relative to .e-agent/notes"},
            "cursor": {"type":["string","null"], "description":"process-local continuation cursor"},
            "limit": {"type":"integer", "minimum":1},
            "query": {"type":"string"},
            "offset": {"type":"integer", "minimum":0}
        });
        if !self.read_only {
            properties["content"] = json!({"type":"string"});
            properties["topic"] = json!({"type":"string", "description":"write only, mutually exclusive with `path` (pass exactly one): a single file name, used verbatim — leading or trailing whitespace is rejected (also no `/`, `\\`, `:`, `..`, trailing `.`, reserved device names, or control characters). The note path is derived as .e-agent/notes/topics/<topic>.md, and under a per-topic lock the previous version is archived to a unique file under .e-agent/notes/.history/<topic>/ before the overwrite"});
        }
        ToolSpec {
            name: "notes".into(),
            description: "Project-shared UTF-8 notes rooted at .e-agent/notes. List and search return deterministic pages with one process-local cursor per tool instance; a new list or search replaces it, and cursors are not persisted. Continuations accept only action, cursor, and limit. Search matches the query as a case-insensitive substring of each line; a hit's content is previewed up to 4 KiB and marked `…[truncated]`, and one search stops after 1 MiB of matches with `incomplete` plus an error, so narrow the query and search again. Read uses stateless UTF-8 byte paging. Write replaces a complete note and is unavailable to read-only roles. Write takes exactly one of `path` (an explicit path under the notes root) or `topic` (a durable subject note derived at .e-agent/notes/topics/<topic>.md, with the previous version archived under .e-agent/notes/.history/<topic>/); asking for both or neither is an error, and `path` may not address `topics/`, `.history/` or `.locks/` — those are derived or internal, so use `topic:` (reading an archived version by its `.history/...` path stays allowed). Archived versions never appear in list or search.".into(),
            parameters: json!({"type":"object", "properties":properties, "required":["action"]}),
        }
    }

    async fn execute(&self, arguments: Value) -> Result<ToolOutput, String> {
        let object = arguments
            .as_object()
            .ok_or("notes arguments must be a JSON object")?;
        let action = object
            .get("action")
            .and_then(Value::as_str)
            .ok_or("notes `action` must be a string")?;
        match action {
            "list" => self.list(object),
            "search" => self.search(object),
            "read" => {
                Self::fields(object, &["action", "path", "offset", "limit"])?;
                self.read(object)
            }
            "write" if !self.read_only => {
                Self::fields(object, &["action", "path", "topic", "content"])?;
                self.write(&arguments).await
            }
            "write" => Err("notes write is unavailable to read-only roles".into()),
            _ => Err("notes action must be one of: list, read, search, write".into()),
        }
    }
}

/// Wall-clock milliseconds since the Unix epoch, used to name an archived
/// topic-note version. A clock before the epoch degrades to `0`.
fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0)
}

/// Cap a search hit at `limit` bytes on a UTF-8 boundary, appending a marker.
fn truncate_hit(text: &str, limit: usize) -> String {
    const MARKER: &str = "…[truncated]";
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit.saturating_sub(MARKER.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut output = String::with_capacity(end + MARKER.len());
    output.push_str(&text[..end]);
    output.push_str(MARKER);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tool(temp: &tempfile::TempDir, read_only: bool) -> Notes {
        Notes::new(Workspace::new(temp.path()).unwrap(), read_only)
    }

    /// The one-line setup every writable-tool test needs: a temp workspace,
    /// its writable `Notes`, and the notes root on the host filesystem.
    fn fixture() -> (tempfile::TempDir, Notes, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(NOTES_ROOT);
        (temp, notes, root)
    }
    fn output(value: ToolOutput) -> Value {
        serde_json::from_str(&value.content).unwrap()
    }

    #[tokio::test]
    async fn notes_list_cursor_continuation_and_deterministic_completion() {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        for path in ["a", "b", "c"] {
            notes
                .execute(json!({"action":"write","path":path,"content":path}))
                .await
                .unwrap();
        }
        let first = output(
            notes
                .execute(json!({"action":"list","limit":1}))
                .await
                .unwrap(),
        );
        let second = output(
            notes
                .execute(json!({"action":"list","cursor":first["cursor"],"limit":1}))
                .await
                .unwrap(),
        );
        let third = output(
            notes
                .execute(json!({"action":"list","cursor":second["cursor"],"limit":1}))
                .await
                .unwrap(),
        );
        assert_eq!(first["notes"], json!(["a"]));
        assert_eq!(second["notes"], json!(["b"]));
        assert_eq!(third["notes"], json!(["c"]));
        assert!(!third["has_more"].as_bool().unwrap());
    }

    #[tokio::test]
    async fn notes_search_cursor_replacement_and_wrong_kind_token() {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        for (path, content) in [("a", "hit"), ("b", "hit"), ("c", "hit")] {
            notes
                .execute(json!({"action":"write","path":path,"content":content}))
                .await
                .unwrap();
        }
        let search = output(
            notes
                .execute(json!({"action":"search","query":"hit","limit":1}))
                .await
                .unwrap(),
        );
        let list = output(
            notes
                .execute(json!({"action":"list","limit":1}))
                .await
                .unwrap(),
        );
        assert!(
            notes
                .execute(json!({"action":"search","cursor":search["cursor"],"limit":1}))
                .await
                .is_err()
        );
        let next = output(
            notes
                .execute(json!({"action":"list","cursor":list["cursor"],"limit":1}))
                .await
                .unwrap(),
        );
        assert_eq!(next["notes"], json!(["b"]));
    }

    #[tokio::test]
    async fn notes_stale_same_kind_cursor_cannot_consume_or_overwrite_newer_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        for path in ["a", "b", "c"] {
            notes
                .execute(json!({"action":"write","path":path,"content":path}))
                .await
                .unwrap();
        }
        let a = output(
            notes
                .execute(json!({"action":"list","limit":1}))
                .await
                .unwrap(),
        );
        let b = output(
            notes
                .execute(json!({"action":"list","limit":1}))
                .await
                .unwrap(),
        );
        assert!(
            notes
                .execute(json!({"action":"list","cursor":a["cursor"],"limit":1}))
                .await
                .is_err()
        );
        let next = output(
            notes
                .execute(json!({"action":"list","cursor":b["cursor"],"limit":1}))
                .await
                .unwrap(),
        );
        assert_eq!(next["notes"], json!(["b"]));
    }

    #[tokio::test]
    async fn notes_no_cursor_or_error_and_malformed_args() {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        assert!(
            notes
                .execute(json!({"action":"list","cursor":"missing"}))
                .await
                .is_err()
        );
        assert!(
            notes
                .execute(json!({"action":"search","cursor":"missing"}))
                .await
                .is_err()
        );
        assert!(notes.execute(json!({"action":"wat"})).await.is_err());
        assert!(
            notes
                .execute(json!({"action":"list","cursor":"x","path":"scope"}))
                .await
                .is_err()
        );
        assert!(
            notes
                .execute(json!({"action":"read","path":"x","extra":1}))
                .await
                .is_err()
        );
        assert!(
            notes
                .execute(json!({"action":"write","path":"x","content":1}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn notes_read_utf8_byte_boundaries_and_write_read_behavior() {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        notes
            .execute(json!({"action":"write","path":"nested/utf8","content":"a你b好c"}))
            .await
            .unwrap();
        let first = output(
            notes
                .execute(json!({"action":"read","path":"nested/utf8","offset":0,"limit":4}))
                .await
                .unwrap(),
        );
        assert_eq!(first["content"], "a你");
        assert_eq!(first["next_offset"], 4);
        let second = output(
            notes
                .execute(json!({"action":"read","path":"nested/utf8","offset":4,"limit":4}))
                .await
                .unwrap(),
        );
        assert_eq!(second["content"], "b好");
        assert!(
            notes
                .execute(json!({"action":"read","path":"nested/utf8","offset":2,"limit":2}))
                .await
                .is_err()
        );
        notes
            .execute(json!({"action":"write","path":"nested/utf8","content":"replaced"}))
            .await
            .unwrap();
        assert_eq!(
            output(
                notes
                    .execute(json!({"action":"read","path":"nested/utf8"}))
                    .await
                    .unwrap()
            )["content"],
            "replaced"
        );
    }

    /// A topic note's path as the tool reports it (platform separators).
    fn topic_note_path(name: &str) -> String {
        Path::new(TOPICS_DIR)
            .join(name)
            .to_string_lossy()
            .into_owned()
    }

    /// Archived topic versions under `<topic>/`, newest-name order irrelevant.
    fn archived(root: &Path, topic: &str) -> Vec<String> {
        let directory = root.join(".history").join(topic);
        if !directory.exists() {
            return Vec::new();
        }
        let mut versions = fs::read_dir(directory)
            .unwrap()
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect::<Vec<_>>();
        versions.sort();
        versions
    }

    #[tokio::test]
    async fn notes_topic_write_archives_the_previous_version() {
        let (_temp, notes, root) = fixture();
        // The first write creates the note; the second archives the first.
        notes
            .execute(json!({"action":"write","topic":"rust","content":"first"}))
            .await
            .unwrap();
        assert!(archived(&root, "rust").is_empty());
        let written = output(
            notes
                .execute(json!({"action":"write","topic":"rust","content":"second"}))
                .await
                .unwrap(),
        );
        assert_eq!(written["written"], json!(topic_note_path("rust.md")));
        assert_eq!(
            fs::read_to_string(root.join("topics/rust.md")).unwrap(),
            "second"
        );
        assert_eq!(archived(&root, "rust"), vec!["first".to_owned()]);
        // The archived file is named `<unix millis>.md`.
        let name = fs::read_dir(root.join(".history/rust"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name();
        let name = name.to_string_lossy();
        assert!(
            name.strip_suffix(".md")
                .is_some_and(|stem| !stem.is_empty() && stem.chars().all(|c| c.is_ascii_digit())),
            "{name}"
        );
    }

    #[tokio::test]
    async fn notes_topics_are_independent_and_listed_without_history() {
        let (_temp, notes, root) = fixture();
        for (topic, content) in [("a", "a1"), ("b", "b1"), ("a", "a2")] {
            notes
                .execute(json!({"action":"write","topic":topic,"content":content}))
                .await
                .unwrap();
        }
        assert_eq!(fs::read_to_string(root.join("topics/a.md")).unwrap(), "a2");
        assert_eq!(fs::read_to_string(root.join("topics/b.md")).unwrap(), "b1");
        assert_eq!(archived(&root, "a"), vec!["a1".to_owned()]);
        assert!(archived(&root, "b").is_empty());

        // Topic notes are ordinary listed paths: no `.history` entry leaks in.
        let listed = output(notes.execute(json!({"action":"list"})).await.unwrap());
        assert_eq!(
            listed["notes"],
            json!([topic_note_path("a.md"), topic_note_path("b.md")])
        );
        // Search sees the current versions only.
        notes
            .execute(json!({"action":"write","topic":"b","content":"mentions a1 text"}))
            .await
            .unwrap();
        let searched = output(
            notes
                .execute(json!({"action":"search","query":"a1"}))
                .await
                .unwrap(),
        );
        assert_eq!(
            searched["results"],
            json!([format!("{}:1: mentions a1 text", topic_note_path("b.md"))])
        );
        // A topic note reads back by its listed path.
        let read = output(
            notes
                .execute(json!({"action":"read","path":"topics/a.md"}))
                .await
                .unwrap(),
        );
        assert_eq!(read["content"], "a2");
    }

    #[tokio::test]
    async fn notes_topic_rejects_path_shaped_names_and_writes_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        for topic in [
            "a/b",
            "..",
            "a..b",
            "..\\escape",
            "a\\b",
            "",
            "   ",
            "a\u{7}b",
            ".",
            "C:foo",
            "a:b",
            "foo.",
            "foo ",
            " foo",
            "CON",
            "con.txt",
            "PRN",
            "AUX",
            "NUL",
            "com1",
            "LPT9",
            "COM\u{b9}",
            "LPT\u{b3}.ext",
        ] {
            assert!(
                notes
                    .execute(json!({"action":"write","topic":topic,"content":"x"}))
                    .await
                    .is_err(),
                "topic `{topic}` must be rejected"
            );
        }
        assert!(!temp.path().join(".e-agent").exists());
        // Boundary: only COM1-9/LPT1-9 are reserved, so `com10` is a normal
        // topic name and must be accepted.
        notes
            .execute(json!({"action":"write","topic":"com10","content":"ok"}))
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(temp.path().join(NOTES_ROOT).join("topics/com10.md")).unwrap(),
            "ok"
        );
    }

    #[tokio::test]
    async fn notes_topic_consecutive_writes_keep_every_version() {
        // Three tight writes — possibly inside ONE millisecond: the current
        // file is the last one and BOTH earlier versions survive under
        // `.history/<topic>/` (unique archive names, never a clobber).
        let (_temp, notes, root) = fixture();
        for content in ["A", "B", "C"] {
            notes
                .execute(json!({"action":"write","topic":"tight","content":content}))
                .await
                .unwrap();
        }
        assert_eq!(
            fs::read_to_string(root.join("topics/tight.md")).unwrap(),
            "C"
        );
        assert_eq!(
            archived(&root, "tight"),
            vec!["A".to_owned(), "B".to_owned()]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn notes_concurrent_topic_writes_lose_nothing() {
        // Four writers (i.e. four sessions) hitting the same topic at once:
        // the per-topic lock serializes them, so the current version plus the
        // archive hold EVERY write.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(NOTES_ROOT);
        let (a, b, c, d) = tokio::join!(
            writer(&temp, "shared", "writer-0"),
            writer(&temp, "shared", "writer-1"),
            writer(&temp, "shared", "writer-2"),
            writer(&temp, "shared", "writer-3"),
        );
        a.unwrap();
        b.unwrap();
        c.unwrap();
        d.unwrap();
        let mut written = archived(&root, "shared");
        written.push(fs::read_to_string(root.join("topics/shared.md")).unwrap());
        written.sort();
        assert_eq!(
            written,
            vec!["writer-0", "writer-1", "writer-2", "writer-3"]
        );
    }

    /// One topic write through the async tool entry point (its own instance,
    /// i.e. its own session).
    async fn writer(temp: &tempfile::TempDir, topic: &str, content: &str) -> Result<(), String> {
        tool(temp, false)
            .execute(json!({"action":"write","topic":topic,"content":content}))
            .await
            .map(|_| ())
    }

    #[tokio::test]
    async fn notes_cancelled_lock_wait_never_writes() {
        // A cancelled call must STOP waiting: releasing the lock afterwards
        // must not let the dropped call wake up and modify the note.
        let (_temp, notes, root) = fixture();
        // 1. The current version exists (a topic write, before contention).
        notes
            .execute(json!({"action":"write","topic":"t","content":"first"}))
            .await
            .unwrap();
        // 2. Another writer holds the lock.
        notes
            .workspace
            .write_new(&format!("{NOTES_ROOT}/.locks/t.lock"), "0")
            .unwrap();
        // 3. Cancel a topic write while it waits for the lock.
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            notes.execute(json!({"action":"write","topic":"t","content":"second"})),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "the write must still be waiting for the lock"
        );
        // 4. The holder releases the lock.
        fs::remove_file(root.join(".locks/t.lock")).unwrap();
        // 5. Give any lingering task a chance to run before asserting.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        // 6. The cancelled call wrote and archived nothing.
        assert_eq!(
            fs::read_to_string(root.join("topics/t.md")).unwrap(),
            "first",
            "a cancelled call must never write the note"
        );
        assert!(
            archived(&root, "t").is_empty(),
            "a cancelled call must never archive a version"
        );
        assert!(!root.join(".locks/t.lock").exists(), "no lock left behind");
    }

    #[test]
    fn notes_archive_probes_a_free_name_under_one_stamp() {
        // Two archives inside the SAME millisecond: the second -N probe proves
        // the free-name search is executory, not just documented.
        let (_temp, notes, root) = fixture();
        let history = Path::new(HISTORY_DIR).join("t");
        archive_with_stamp(&notes.workspace, &history, b"first", 1_700_000_000_000).unwrap();
        archive_with_stamp(&notes.workspace, &history, b"second", 1_700_000_000_000).unwrap();
        let directory = root.join(&history);
        assert_eq!(
            fs::read_to_string(directory.join("1700000000000.md")).unwrap(),
            "first"
        );
        assert_eq!(
            fs::read_to_string(directory.join("1700000000000-1.md")).unwrap(),
            "second"
        );
        // A third probe keeps climbing, never clobbering.
        archive_with_stamp(&notes.workspace, &history, b"third", 1_700_000_000_000).unwrap();
        assert_eq!(
            fs::read_to_string(directory.join("1700000000000-2.md")).unwrap(),
            "third"
        );
    }

    #[tokio::test]
    async fn notes_path_write_cannot_address_derived_namespaces() {
        // `topics/` is what `topic:` derives; `.history`/`.locks` are the
        // tool's own bookkeeping. A plain `path` write must not reach any of
        // them — but READING an archived version by path stays allowed.
        let (_temp, notes, root) = fixture();
        for path in [
            "topics/t.md",
            "topics",
            ".history/t/1.md",
            ".history",
            ".locks/t.lock",
            ".locks",
            // Case variants: on a default Windows volume these ARE the same
            // directories, so they must be rejected identically.
            "TOPICS/t.md",
            "Topics",
            ".HISTORY/t/1.md",
            ".History",
            ".LoCkS/x",
        ] {
            let error = notes
                .execute(json!({"action":"write","path":path,"content":"x"}))
                .await
                .unwrap_err();
            assert!(
                error.contains("which the tool derives itself"),
                "path `{path}` must be rejected: {error}"
            );
        }
        assert!(!root.join("topics").exists());
        // Seed an archived version through the supported route, then read it
        // back BY PATH: that is deliberately still allowed.
        notes
            .execute(json!({"action":"write","topic":"t","content":"one"}))
            .await
            .unwrap();
        notes
            .execute(json!({"action":"write","topic":"t","content":"two"}))
            .await
            .unwrap();
        let versions = fs::read_dir(root.join(".history/t")).unwrap().count();
        assert_eq!(versions, 1);
        let version = fs::read_dir(root.join(".history/t"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name();
        let archived_path = Path::new(HISTORY_DIR)
            .join("t")
            .join(version)
            .to_string_lossy()
            .into_owned();
        let read = output(
            notes
                .execute(json!({"action":"read","path":archived_path}))
                .await
                .unwrap(),
        );
        assert_eq!(read["content"], "one");
    }

    #[test]
    fn notes_short_name_alias_policy_branches() {
        // The policy is pure and platform-parameterized, so BOTH branches are
        // pinned on any host: only Windows treats a `~` first component as a
        // possible 8.3 alias (Unix `foo~` is an ordinary name).
        assert!(Notes::short_name_alias("LOCKS~1", true));
        assert!(!Notes::short_name_alias("topics", true));
        assert!(!Notes::short_name_alias("LOCKS~1", false));
    }

    // A successful secure write is only supported on these platforms; on
    // macOS/BSD the workspace fails closed by design, so the integration
    // branch (which writes a note) must not run there. The pure policy test
    // above stays platform-independent.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "windows"))]
    #[tokio::test]
    async fn notes_short_name_path_and_scope_follow_the_platform_rule() {
        let (_temp, notes, root) = fixture();
        let write = notes
            .execute(json!({"action":"write","path":"LOCKS~1/x.lock","content":"x"}))
            .await;
        let scope = notes
            .execute(json!({"action":"list","path":"LOCKS~1"}))
            .await;
        if cfg!(windows) {
            // Windows: an 8.3 alias may point at `.locks`, so both sides are
            // refused with a "use the long name" error and nothing is written.
            for error in [write.unwrap_err(), scope.unwrap_err()] {
                assert!(error.contains("8.3"), "{error}");
                assert!(error.contains("long"), "{error}");
            }
            assert!(!root.join("LOCKS~1").exists());
        } else {
            // Unix: `LOCKS~1` is a plain directory name, so the write is an
            // ordinary note and the scope lists it — the rule never leaks into
            // Unix behaviour.
            write.unwrap();
            let listed = output(scope.unwrap());
            assert_eq!(listed["notes"], json!(["LOCKS~1/x.lock"]));
        }
    }

    #[tokio::test]
    async fn notes_archive_failure_keeps_the_current_version() {
        let (_temp, notes, root) = fixture();
        notes
            .execute(json!({"action":"write","topic":"t","content":"first"}))
            .await
            .unwrap();
        // `.history` is a FILE here, so the archive step cannot create the
        // version directory: the write fails and the note stays untouched.
        fs::write(root.join(".history"), "not a directory").unwrap();
        let error = notes
            .execute(json!({"action":"write","topic":"t","content":"second"}))
            .await
            .unwrap_err();
        assert!(error.contains("archive"), "{error}");
        assert_eq!(
            fs::read_to_string(root.join("topics/t.md")).unwrap(),
            "first"
        );
        // The failed transaction released its lock ...
        assert!(
            !root.join(".locks/t.lock").exists(),
            "lock must be released"
        );
        // ... so the SAME topic writes again once the obstacle is gone.
        fs::remove_file(root.join(".history")).unwrap();
        notes
            .execute(json!({"action":"write","topic":"t","content":"third"}))
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("topics/t.md")).unwrap(),
            "third"
        );
        assert_eq!(archived(&root, "t"), vec!["first".to_owned()]);
    }

    #[tokio::test]
    async fn notes_topic_lock_is_never_stolen_and_times_out_explicitly() {
        // A held lock is NEVER stolen: neither a fresh one (a live writer) nor
        // an old one (a crashed writer) is removed automatically — both fail
        // explicitly with the path a human can delete.
        let (_temp, notes, root) = fixture();
        notes
            .execute(json!({"action":"write","topic":"t","content":"first"}))
            .await
            .unwrap();
        let lock = root.join(".locks/t.lock");
        for recorded in ["0", &unix_millis().to_string()] {
            let recorded = recorded.to_owned();
            fs::create_dir_all(root.join(".locks")).unwrap();
            fs::write(&lock, &recorded).unwrap();
            let error = notes
                .execute(json!({"action":"write","topic":"t","content":"second"}))
                .await
                .unwrap_err();
            assert!(
                error.contains(&format!("{NOTES_ROOT}/.locks/t.lock")),
                "the error must name the lock file: {error}"
            );
            assert!(
                error.contains("never stolen"),
                "the error must say how to recover: {error}"
            );
            assert_eq!(
                fs::read_to_string(root.join("topics/t.md")).unwrap(),
                "first",
                "a locked write must not touch the note"
            );
            assert!(lock.exists(), "a foreign lock is left in place");
            fs::remove_file(&lock).unwrap();
        }
    }

    #[tokio::test]
    async fn notes_nested_internal_dir_names_are_ordinary_notes() {
        // Only the notes ROOT skips `.history`/`.locks`: a nested directory
        // with the same name is a normal note scope.
        let (_temp, notes, _root) = fixture();
        // One derived topic note, so `topics/` exists and is listable below.
        notes
            .execute(json!({"action":"write","topic":"listed","content":"body"}))
            .await
            .unwrap();
        let nested = Path::new("project").join(".history").join("x.md");
        notes
            .execute(json!({"action":"write","path":"project/.history/x.md","content":"deep"}))
            .await
            .unwrap();
        let listed = output(notes.execute(json!({"action":"list"})).await.unwrap());
        assert!(
            listed["notes"]
                .as_array()
                .unwrap()
                .contains(&json!(nested.to_string_lossy())),
            "a nested internal name is a plain note: {listed}"
        );
        // The root-level internal directories are not a scope — both of them,
        // reported the same way, in any CASE (Windows resolves `.HISTORY` to
        // the same directory).
        for scope in [
            ".history",
            ".locks",
            ".history/live",
            ".History",
            ".LOCKS/x",
            ".hIsToRy",
        ] {
            let error = notes
                .execute(json!({"action":"list","path":scope}))
                .await
                .unwrap_err();
            assert!(error.contains("inside the internal"), "{scope}: {error}");
        }
        // `topics` is a DERIVED namespace, not internal: a mixed-case scope is
        // never rejected as internal. Whether it resolves to the same
        // directory is the filesystem's business (case-insensitive volumes
        // list it; a case-sensitive one reports a plain open error).
        let mixed_case = notes
            .execute(json!({"action":"list","path":"TOPICS"}))
            .await;
        if let Err(error) = mixed_case {
            assert!(
                !error.contains("inside the internal"),
                "`TOPICS` is not internal: {error}"
            );
        }
        // The canonical derived namespace lists the topic notes.
        let topics = output(
            notes
                .execute(json!({"action":"list","path":"topics"}))
                .await
                .unwrap(),
        );
        assert_eq!(topics["notes"], json!([topic_note_path("listed.md")]));
    }

    #[tokio::test]
    async fn notes_write_fields_are_judged_by_presence() {
        // Presence, not the parsed value, selects the shape: a null or empty
        // `topic` is an argument, never an absence.
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        for (arguments, needle) in [
            (
                json!({"action":"write","path":"p","topic":"t","content":"x"}),
                "mutually exclusive",
            ),
            (
                json!({"action":"write","path":"p","topic":null,"content":"x"}),
                "mutually exclusive",
            ),
            (
                json!({"action":"write","topic":null,"content":"x"}),
                "`topic` must be a string",
            ),
            (
                json!({"action":"write","topic":"","content":"x"}),
                "`topic` must be a non-empty string",
            ),
            (
                json!({"action":"write","topic":"   ","content":"x"}),
                "`topic` must be a non-empty string",
            ),
            (
                json!({"action":"write","topic":123,"content":"x"}),
                "`topic` must be a string",
            ),
            (
                json!({"action":"write","path":"","topic":"t","content":"x"}),
                "mutually exclusive",
            ),
            (
                json!({"action":"write","path":"","content":"x"}),
                "`path` must be a non-empty string",
            ),
            (json!({"action":"write","content":"x"}), "exactly one"),
        ] {
            let error = notes.execute(arguments.clone()).await.unwrap_err();
            assert!(error.contains(needle), "{arguments}: {error}");
        }
        assert!(!temp.path().join(".e-agent").exists());
    }

    #[tokio::test]
    async fn notes_archive_and_locks_never_reach_list_or_search() {
        let (_temp, notes, root) = fixture();
        notes
            .execute(json!({"action":"write","topic":"live","content":"live body"}))
            .await
            .unwrap();
        // A DEEP file under the archive: skipped BEFORE descending, so it is
        // never listed, never searched, and never reported as an error.
        fs::create_dir_all(root.join(".history/live/deep")).unwrap();
        fs::write(root.join(".history/live/deep/old.md"), "archived body").unwrap();
        // A case-variant archive directory is the SAME directory on a
        // case-insensitive volume: it is skipped as well.
        fs::create_dir_all(root.join(".HISTORY/live")).unwrap();
        fs::write(root.join(".HISTORY/live/old.md"), "archived body").unwrap();
        let listed = output(notes.execute(json!({"action":"list"})).await.unwrap());
        assert_eq!(listed["notes"], json!([topic_note_path("live.md")]));
        assert_eq!(listed["errors"], json!([]));
        let searched = output(
            notes
                .execute(json!({"action":"search","query":"archived"}))
                .await
                .unwrap(),
        );
        assert_eq!(searched["results"], json!([]));
        assert_eq!(searched["errors"], json!([]));
    }

    #[tokio::test]
    async fn notes_path_traversal_and_symlink_authorization() {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        for path in ["../escape", "a/../../escape", "/tmp/escape", "./escape"] {
            assert!(
                notes
                    .execute(json!({"action":"read","path":path}))
                    .await
                    .is_err()
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let root = temp.path().join(NOTES_ROOT);
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("target"), "inside").unwrap();
            symlink("target", root.join("internal-link")).unwrap();
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("secret"), "secret").unwrap();
            symlink(outside.path(), root.join("escape")).unwrap();
            assert_eq!(
                notes
                    .workspace
                    .read(&format!("{NOTES_ROOT}/internal-link"))
                    .unwrap(),
                b"inside"
            );
            let listed = output(notes.execute(json!({"action":"list"})).await.unwrap());
            assert_eq!(listed["notes"], json!(["target"]));
            assert!(
                notes
                    .execute(json!({"action":"read","path":"escape/secret"}))
                    .await
                    .is_err()
            );
            assert!(
                notes
                    .execute(json!({"action":"write","path":"escape/new","content":"x"}))
                    .await
                    .is_err()
            );
            assert!(!outside.path().join("new").exists());
        }
    }

    #[tokio::test]
    async fn notes_list_does_not_decode_note_content() {
        let (_temp, notes, root) = fixture();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("binary"), [0xff]).unwrap();
        fs::write(root.join("healthy"), "text").unwrap();

        let listed = output(notes.execute(json!({"action":"list"})).await.unwrap());
        assert_eq!(listed["notes"], json!(["binary", "healthy"]));
        assert_eq!(listed["incomplete"], false);
        assert_eq!(listed["errors"], json!([]));
    }

    #[tokio::test]
    async fn notes_list_specified_scope_failure_is_not_empty_success() {
        let (_temp, notes, root) = fixture();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("file"), "not a directory").unwrap();

        let error = notes
            .execute(json!({"action":"list","path":"file"}))
            .await
            .unwrap_err();
        assert!(error.contains("notes directory `file` failed"));
    }

    #[tokio::test]
    async fn notes_search_keeps_healthy_results_and_reports_bad_notes() {
        let (_temp, notes, root) = fixture();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a"), "match first").unwrap();
        fs::write(root.join("b"), [0xff]).unwrap();
        fs::write(root.join("c"), "match last").unwrap();

        let result = output(
            notes
                .execute(json!({"action":"search","query":"match"}))
                .await
                .unwrap(),
        );
        assert_eq!(
            result["results"],
            json!(["a:1: match first", "c:1: match last"])
        );
        assert_eq!(result["incomplete"], true);
        assert_eq!(
            result["errors"],
            json!([{
                "path": "b",
                "reason": "note `b` is not valid UTF-8"
            }])
        );
    }

    #[tokio::test]
    async fn notes_search_distinguishes_invalid_notes_from_no_matches_and_scans_large_notes() {
        let (_temp, notes, root) = fixture();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("invalid"), [0xff]).unwrap();
        let mut large = vec![b'x'; READ_LIMIT + 1];
        large.extend_from_slice(b"\nneedle");
        fs::write(root.join("large"), large).unwrap();

        let incomplete = output(
            notes
                .execute(json!({"action":"search","query":"missing"}))
                .await
                .unwrap(),
        );
        assert_eq!(incomplete["results"], json!([]));
        assert_eq!(incomplete["incomplete"], true);
        assert_eq!(
            incomplete["errors"],
            json!([{"path": "invalid", "reason": "note `invalid` is not valid UTF-8"}])
        );

        fs::remove_file(root.join("invalid")).unwrap();
        let complete = output(
            notes
                .execute(json!({"action":"search","query":"needle"}))
                .await
                .unwrap(),
        );
        assert_eq!(complete["results"], json!(["large:2: needle"]));
        assert_eq!(complete["incomplete"], false);
        assert_eq!(complete["errors"], json!([]));
    }

    #[tokio::test]
    async fn notes_search_preserves_diagnostics_on_cursor_pages() {
        let (_temp, notes, root) = fixture();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a"), "hit").unwrap();
        fs::write(root.join("b"), [0xff]).unwrap();
        let mut large = vec![b'x'; READ_LIMIT + 1];
        large.extend_from_slice(b"\nhit");
        fs::write(root.join("b-large"), large).unwrap();
        fs::write(root.join("c"), "hit").unwrap();

        let first = output(
            notes
                .execute(json!({"action":"search","query":"hit","limit":1}))
                .await
                .unwrap(),
        );
        let second = output(
            notes
                .execute(json!({"action":"search","cursor":first["cursor"],"limit":1}))
                .await
                .unwrap(),
        );
        let third = output(
            notes
                .execute(json!({"action":"search","cursor":second["cursor"],"limit":1}))
                .await
                .unwrap(),
        );
        let errors = json!([{"path": "b", "reason": "note `b` is not valid UTF-8"}]);
        assert_eq!(first["results"], json!(["a:1: hit"]));
        assert_eq!(second["results"], json!(["b-large:2: hit"]));
        assert_eq!(third["results"], json!(["c:1: hit"]));
        assert_eq!(first["errors"], errors);
        assert_eq!(second["errors"], errors);
        assert_eq!(third["errors"], errors);
        assert_eq!(first["incomplete"], true);
        assert_eq!(second["incomplete"], true);
        assert_eq!(third["incomplete"], true);
        assert_eq!(third["has_more"], false);
        assert_eq!(third["cursor"], Value::Null);
    }

    #[tokio::test]
    async fn notes_search_truncates_a_giant_single_line_hit() {
        let (_temp, notes, root) = fixture();
        fs::create_dir_all(&root).unwrap();
        let mut giant = vec![b'x'; 200 * 1024];
        giant.extend_from_slice(b"needle");
        fs::write(root.join("giant"), giant).unwrap();

        let result = output(
            notes
                .execute(json!({"action":"search","query":"needle","limit":1}))
                .await
                .unwrap(),
        );
        assert_eq!(result["incomplete"], false);
        assert_eq!(result["errors"], json!([]));
        let hit = result["results"][0].as_str().unwrap();
        let prefix = "giant:1: ";
        let bound = prefix.len() + SEARCH_HIT_LIMIT + "…[truncated]".len();
        assert!(
            hit.len() <= bound,
            "a {}-byte hit exceeds the {bound}-byte preview bound",
            hit.len()
        );
        assert!(hit.starts_with(prefix));
        assert!(hit.contains("…[truncated]"));
    }

    #[tokio::test]
    async fn notes_search_stops_at_the_match_budget_and_says_so() {
        let (_temp, notes, root) = fixture();
        fs::create_dir_all(&root).unwrap();
        let line = format!("{}needle", "x".repeat(SEARCH_HIT_LIMIT - 8));
        let total = SEARCH_MATCH_LIMIT / line.len() + 2;
        for index in 0..total {
            fs::write(root.join(format!("note{index:04}")), &line).unwrap();
        }

        let result = output(
            notes
                .execute(json!({"action":"search","query":"needle","limit":1}))
                .await
                .unwrap(),
        );
        assert_eq!(result["incomplete"], true);
        let errors = result["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]["reason"]
                .as_str()
                .unwrap()
                .contains("narrow the query")
        );
        let results = result["results"].as_array().unwrap();
        assert!(!results.is_empty());
        let returned: usize = results.iter().map(|hit| hit.as_str().unwrap().len()).sum();
        let one_hit = "note0000:1: ".len() + SEARCH_HIT_LIMIT + "…[truncated]".len();
        assert!(
            returned <= SEARCH_MATCH_LIMIT + one_hit,
            "{returned} returned bytes exceed the budget plus one hit"
        );
    }

    #[tokio::test]
    async fn notes_list_reports_non_utf8_name_without_lossy_access() {
        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;

            let (_temp, notes, root) = fixture();
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("healthy"), "content").unwrap();
            fs::write(root.join("later"), "content").unwrap();
            fs::write(
                root.join(OsString::from_vec(b"bad-\xff".to_vec())),
                "content",
            )
            .unwrap();

            let listed = output(
                notes
                    .execute(json!({"action":"list","limit":1}))
                    .await
                    .unwrap(),
            );
            let continued = output(
                notes
                    .execute(json!({"action":"list","cursor":listed["cursor"],"limit":1}))
                    .await
                    .unwrap(),
            );
            assert_eq!(listed["notes"], json!(["healthy"]));
            assert_eq!(continued["notes"], json!(["later"]));
            assert_eq!(listed["incomplete"], true);
            assert_eq!(listed["errors"], continued["errors"]);
            let path = listed["errors"][0]["path"].as_str().unwrap();
            assert!(path.contains("bad-") && path.contains("\\x"));
            assert_eq!(listed["errors"][0]["reason"], "path is not valid UTF-8");
        }
    }

    #[tokio::test]
    async fn notes_read_bad_note_is_strict_and_names_the_path() {
        let (_temp, notes, root) = fixture();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("bad"), [0xff]).unwrap();

        let error = notes
            .execute(json!({"action":"read","path":"bad"}))
            .await
            .unwrap_err();
        assert!(error.contains("note `bad` is not valid UTF-8"));
    }

    #[tokio::test]
    async fn notes_read_pages_large_notes() {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        notes
            .execute(json!({
                "action": "write",
                "path": "large",
                "content": "x".repeat(READ_LIMIT + 101),
            }))
            .await
            .unwrap();

        let first = output(
            notes
                .execute(json!({"action":"read","path":"large","offset":0,"limit":100}))
                .await
                .unwrap(),
        );
        assert_eq!(first["content"], "x".repeat(100));
        assert_eq!(first["offset"], 0);
        assert_eq!(first["next_offset"], 100);
        assert_eq!(first["has_more"], true);

        let middle = output(
            notes
                .execute(json!({
                    "action":"read", "path":"large", "offset":READ_LIMIT, "limit":100
                }))
                .await
                .unwrap(),
        );
        assert_eq!(middle["content"], "x".repeat(100));
        assert_eq!(middle["offset"], READ_LIMIT);
        assert_eq!(middle["next_offset"], READ_LIMIT + 100);
        assert_eq!(middle["has_more"], true);
    }

    #[tokio::test]
    async fn notes_read_only_and_missing_root_are_safe() {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, true);
        let empty = output(notes.execute(json!({"action":"list"})).await.unwrap());
        assert_eq!(
            empty,
            json!({"notes":[],"has_more":false,"cursor":null,"incomplete":false,"errors":[]})
        );
        assert!(
            notes
                .execute(json!({"action":"write","path":"x","content":"x"}))
                .await
                .is_err()
        );
        assert!(!temp.path().join(".e-agent").exists());
    }
}
