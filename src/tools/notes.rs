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
use crate::workspace::Workspace;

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
/// A topic lock is stolen after this long (a crashed writer never released it).
const LOCK_STALE_MILLIS: u128 = 10_000;
/// Lock acquisition polls this often ...
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(25);
/// ... and gives up after this long, as an explicit tool error.
const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// Archived version names are `<ms>.md`, `<ms>-1.md`, ... — this many tries.
const ARCHIVE_ATTEMPTS: u32 = 100;
/// Retries for a write whose parent directory another writer is creating.
const DIRECTORY_RACE_ATTEMPTS: u32 = 3;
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
                // Tool bookkeeping (archived versions, write locks) is skipped
                // BEFORE descending: it is never a note, and an enumeration
                // error inside it must not leak into a normal result.
                if INTERNAL_DIRS.contains(&name) {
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
        // The archive is an audit trail, not a note scope: listing inside it
        // is an explicit error, never a silently empty page.
        if scope.starts_with(HISTORY_DIR) {
            return Err(format!(
                "notes scope `{}` is inside the archive ({HISTORY_DIR}); list and search cover live notes only",
                Self::path_label(scope)
            ));
        }
        let Some(root) = self
            .workspace
            .try_open_dir(".e-agent/notes")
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
        let logical = Path::new(".e-agent/notes").join(path);
        let bytes = self
            .workspace
            .read(&logical.to_string_lossy())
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

    /// A topic note, as `(derived path under the notes root, history dir)`.
    /// The topic is a single NORMAL file name — never a directory, never a
    /// platform-special name — so the derived path is deterministic.
    fn topic(value: Option<&Value>) -> Result<(PathBuf, PathBuf, String), String> {
        let text = Self::text(value, "topic")?;
        let topic = text.trim();
        if topic.is_empty() {
            return Err("notes `topic` must be a non-empty string".into());
        }
        // `.` names a directory; `:` makes a drive/stream name on Windows;
        // separators, `..`, and control characters escape or corrupt the
        // derived path. The `file_name` check is the platform-neutral gate.
        if topic == "."
            || topic.contains('/')
            || topic.contains('\\')
            || topic.contains(':')
            || topic.contains("..")
            || topic.chars().any(char::is_control)
            || Path::new(topic).file_name() != Some(OsStr::new(topic))
        {
            return Err(format!(
                "notes `topic` `{topic}` must be a single normal file name: no `/`, `\\`, `:`, `..`, `.`, or control characters"
            ));
        }
        Ok((
            Path::new(TOPICS_DIR).join(format!("{topic}.md")),
            Path::new(HISTORY_DIR).join(topic),
            topic.to_owned(),
        ))
    }

    /// A required, non-empty string argument.
    fn text<'a>(value: Option<&'a Value>, name: &str) -> Result<&'a str, String> {
        match value {
            Some(Value::String(text)) if !text.is_empty() => Ok(text),
            _ => Err(format!("notes `{name}` must be a non-empty string")),
        }
    }

    /// Write (or exclusively create) a file, retrying briefly across the
    /// benign "two writers created the same parent directory at once" race:
    /// cap-std's `create_dir_all` can surface that `EEXIST` as "File exists".
    /// Any other error — including "already exists" for an exclusive create —
    /// is returned unchanged to the caller.
    fn write_retrying(&self, path: &str, content: &[u8], exclusive: bool) -> Result<(), String> {
        let mut races = 0;
        loop {
            let attempt = if exclusive {
                self.workspace.write_new(path, content)
            } else {
                self.workspace.write(path, content)
            };
            match attempt {
                Ok(()) => return Ok(()),
                Err(error) if error.contains("File exists") && races < DIRECTORY_RACE_ATTEMPTS => {
                    races += 1;
                    std::thread::sleep(LOCK_RETRY);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Take the per-topic write lock. The lock is an exclusively created file
    /// (`write_new`) whose content is the current unix ms, so two writers can
    /// never both hold it; a lock older than [`LOCK_STALE_MILLIS`] is stolen
    /// once (a crashed writer). Failure is always an explicit tool error, and
    /// the returned guard removes the file on every exit path.
    fn lock(&self, topic: &str) -> Result<TopicLock, String> {
        let path = Path::new(NOTES_ROOT)
            .join(LOCKS_DIR)
            .join(format!("{topic}.lock"))
            .to_string_lossy()
            .into_owned();
        let started = std::time::Instant::now();
        let mut stole_stale = false;
        loop {
            match self.workspace.write_new(&path, unix_millis().to_string()) {
                Ok(()) => {
                    return Ok(TopicLock {
                        workspace: self.workspace.clone(),
                        path,
                    });
                }
                Err(error) => {
                    let held = error.contains("already exists");
                    if held && !stole_stale && self.stale_lock(&path)? {
                        stole_stale = true;
                        let _ = self.workspace.remove_file(&path);
                        continue;
                    }
                    // "File exists" is the OTHER first-writer race: two
                    // writers creating the `.locks` directory itself collide
                    // inside the exclusive-create helper. Retry like a held
                    // lock; anything else is a real failure.
                    if !held && !error.contains("File exists") {
                        return Err(format!("notes topic lock `{path}` failed: {error}"));
                    }
                    if started.elapsed() >= LOCK_TIMEOUT {
                        return Err(format!(
                            "notes topic `{topic}` is locked by another writer (`{path}`); gave up after {}s: {error}",
                            LOCK_TIMEOUT.as_secs()
                        ));
                    }
                    std::thread::sleep(LOCK_RETRY);
                }
            }
        }
    }

    /// Whether the lock file records a timestamp older than
    /// [`LOCK_STALE_MILLIS`] (or records nothing usable at all — a writer that
    /// died mid-create).
    fn stale_lock(&self, path: &str) -> Result<bool, String> {
        let recorded = match self.workspace.read_to_string(path) {
            Ok(text) => text.trim().parse::<u128>().ok(),
            Err(_) => None,
        };
        Ok(recorded
            .is_none_or(|recorded| unix_millis().saturating_sub(recorded) > LOCK_STALE_MILLIS))
    }

    /// Archive one version under `.history/<topic>/`, exclusively creating
    /// `<ms>.md`, then `<ms>-1.md`, ... so a version is never clobbered —
    /// including two writes inside the same millisecond. Returns an error
    /// (leaving the note untouched) when no free name is found.
    fn archive(&self, history: &Path, previous: &[u8]) -> Result<(), String> {
        let stamp = unix_millis();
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
            match self.write_retrying(&archived, previous, true) {
                Ok(()) => return Ok(()),
                Err(error) if error.contains("already exists") => continue,
                Err(error) => {
                    return Err(format!("notes archive `{archived}` failed: {error}"));
                }
            }
        }
        Err(format!(
            "notes archive for `{}` failed: no free version name after {ARCHIVE_ATTEMPTS} attempts",
            Self::path_label(history)
        ))
    }

    fn write(&self, object: &serde_json::Map<String, Value>) -> Result<ToolOutput, String> {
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
            (true, false) => (Self::path(object.get("path"), true)?, None),
            (false, true) => {
                let (path, history, name) = Self::topic(object.get("topic"))?;
                (path, Some((history, name)))
            }
        };
        let content = object
            .get("content")
            .and_then(Value::as_str)
            .ok_or("notes `content` must be a string")?;
        let logical = Path::new(NOTES_ROOT)
            .join(&path)
            .to_string_lossy()
            .into_owned();
        let Some((history, name)) = topic else {
            // A plain path write keeps its historical last-writer-wins shape.
            self.write_retrying(&logical, content.as_bytes(), false)?;
            return Ok(ToolOutput::text(
                json!({"written": path.to_string_lossy()}).to_string(),
            ));
        };
        let _lock = self.lock(&name)?;
        // Locked: read the previous version, archive it exclusively, then
        // replace the note. Any failure above leaves the note untouched.
        if self.workspace.exists(&logical)? {
            let previous = self.workspace.read(&logical)?;
            self.archive(&history, &previous)?;
        }
        self.write_retrying(&logical, content.as_bytes(), false)?;
        Ok(ToolOutput::text(
            json!({"written": path.to_string_lossy()}).to_string(),
        ))
    }
}

/// Exclusive per-topic write lock; removing the lock file on drop covers both
/// the success and every error path.
struct TopicLock {
    workspace: Workspace,
    path: String,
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
            properties["topic"] = json!({"type":"string", "description":"write only, mutually exclusive with `path` (pass exactly one): a single normal file name (trimmed; no `/`, `\\`, `:`, `..`, `.`, or control characters). The note path is derived as .e-agent/notes/topics/<topic>.md, and under a per-topic lock the previous version is archived to a unique file under .e-agent/notes/.history/<topic>/ before the overwrite"});
        }
        ToolSpec {
            name: "notes".into(),
            description: "Project-shared UTF-8 notes rooted at .e-agent/notes. List and search return deterministic pages with one process-local cursor per tool instance; a new list or search replaces it, and cursors are not persisted. Continuations accept only action, cursor, and limit. Search matches the query as a case-insensitive substring of each line; a hit's content is previewed up to 4 KiB and marked `…[truncated]`, and one search stops after 1 MiB of matches with `incomplete` plus an error, so narrow the query and search again. Read uses stateless UTF-8 byte paging. Write replaces a complete note and is unavailable to read-only roles. Write takes exactly one of `path` (an explicit path under the notes root) or `topic` (a durable subject note derived at .e-agent/notes/topics/<topic>.md, with the previous version archived under .e-agent/notes/.history/<topic>/); asking for both or neither is an error. Archived versions never appear in list or search.".into(),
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
                self.write(object)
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
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
        // The first write creates the note; the second archives the first.
        notes
            .execute(json!({"action":"write","topic":"rust","content":"first"}))
            .await
            .unwrap();
        assert!(archived(&root, "rust").is_empty());
        // A trimmed topic maps onto the same derived path.
        let written = output(
            notes
                .execute(json!({"action":"write","topic":" rust ","content":"second"}))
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
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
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
    }

    #[tokio::test]
    async fn notes_write_takes_exactly_one_of_path_and_topic() {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        for arguments in [
            json!({"action":"write","path":"p","topic":"t","content":"x"}),
            json!({"action":"write","content":"x"}),
        ] {
            let error = notes.execute(arguments.clone()).await.unwrap_err();
            assert!(error.contains("exactly one"), "{arguments}: {error}");
        }
        assert!(!temp.path().join(".e-agent").exists());
    }

    #[tokio::test]
    async fn notes_topic_consecutive_writes_keep_every_version() {
        // Three tight writes — possibly inside ONE millisecond: the current
        // file is the last one and BOTH earlier versions survive under
        // `.history/<topic>/` (unique archive names, never a clobber).
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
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

    #[tokio::test]
    async fn notes_concurrent_topic_writes_lose_nothing() {
        // Two+ independent `Notes` instances (i.e. two sessions) writing the
        // same topic at once: the per-topic lock serializes them, so the
        // current version plus the archive hold EVERY write.
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        let root = temp.path().join(".e-agent/notes");
        let handles: Vec<_> = (0..4)
            .map(|index| {
                let notes = Notes::new(workspace.clone(), false);
                let content = format!("writer-{index}");
                std::thread::spawn(move || {
                    let arguments = json!({"action":"write","topic":"shared","content":content});
                    let object = arguments.as_object().unwrap().clone();
                    notes.write(&object).unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let mut written = archived(&root, "shared");
        written.push(fs::read_to_string(root.join("topics/shared.md")).unwrap());
        written.sort();
        assert_eq!(
            written,
            vec!["writer-0", "writer-1", "writer-2", "writer-3"]
        );
    }

    #[tokio::test]
    async fn notes_archive_failure_keeps_the_current_version() {
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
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
                "`topic` must be a non-empty string",
            ),
            (
                json!({"action":"write","topic":"","content":"x"}),
                "`topic` must be a non-empty string",
            ),
            (
                json!({"action":"write","topic":123,"content":"x"}),
                "`topic` must be a non-empty string",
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
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
        notes
            .execute(json!({"action":"write","topic":"live","content":"live body"}))
            .await
            .unwrap();
        // A DEEP file under the archive: skipped BEFORE descending, so it is
        // never listed, never searched, and never reported as an error.
        fs::create_dir_all(root.join(".history/live/deep")).unwrap();
        fs::write(root.join(".history/live/deep/old.md"), "archived body").unwrap();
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
        // The archive is not a scope: asking for it is an explicit error.
        for arguments in [
            json!({"action":"list","path":".history"}),
            json!({"action":"search","path":".history/live","query":"archived"}),
        ] {
            let error = notes.execute(arguments.clone()).await.unwrap_err();
            assert!(error.contains("inside the archive"), "{arguments}: {error}");
        }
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
            let root = temp.path().join(".e-agent/notes");
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("target"), "inside").unwrap();
            symlink("target", root.join("internal-link")).unwrap();
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("secret"), "secret").unwrap();
            symlink(outside.path(), root.join("escape")).unwrap();
            assert_eq!(
                notes
                    .workspace
                    .read(".e-agent/notes/internal-link")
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
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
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
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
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
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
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
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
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
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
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
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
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
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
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

            let temp = tempfile::tempdir().unwrap();
            let notes = tool(&temp, false);
            let root = temp.path().join(".e-agent/notes");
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
        let temp = tempfile::tempdir().unwrap();
        let notes = tool(&temp, false);
        let root = temp.path().join(".e-agent/notes");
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
