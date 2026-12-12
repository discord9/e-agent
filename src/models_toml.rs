//! `models.toml`: the model-definition files (`[defaults]` plus
//! `[models."<profile>"]`), global and project.
//!
//! The four model sources, low to high priority, are
//! global `config.toml [models]` < global `models.toml` < project
//! `config.toml [models]` < project `models.toml`. Every source overrides by
//! profile NAME as a whole entry: a higher layer replaces the same-named
//! entry, it never borrows a field from the lower one. Each file's
//! `[defaults]` fills only the profiles THAT file defines, and only the
//! per-model capability fields (`vision`, `thinking`, `reasoning_effort`,
//! `context_window`); `model`, `base_url`, `api_key_file`, `api_key_env` and
//! `deepseek_compat` are per-profile decisions and a `[defaults]` that
//! carries one is a validation error.
//!
//! The server owns both files for the web panel: it rewrites the whole file
//! with `toml::to_string` (so comments are NOT preserved — the file header
//! says so) and guards the rewrite with a read-compare-write snapshot, since
//! the same global file may be edited by several workspace servers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::ModelProfile;

/// File name inside a config directory (global) or `<workspace>/.e-agent`
/// (project).
pub const MODELS_FILE_NAME: &str = "models.toml";

/// First line of every file the server writes: the rewrite drops comments,
/// so the file says so instead of pretending they survive.
pub const MANAGED_HEADER: &str = "# Managed by e-agent; comments are not preserved";

/// The `[defaults]` table of one `models.toml`. Only these four fields may
/// be defaulted; [`ModelDefaults::parse`] rejects anything else by name.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

/// The fields a `[defaults]` table must not carry, with the reason the error
/// reports. `base_url` / `api_key_file` / `api_key_env` are provider fields
/// and are not even part of a model profile: they are listed so the user sees
/// the whole forbidden set at once instead of a bare "unknown field".
const PER_PROFILE_ONLY_FIELDS: [(&str, &str); 5] = [
    ("model", "the wire model is a per-profile decision"),
    (
        "base_url",
        "the endpoint belongs to the provider, not a default",
    ),
    (
        "api_key_file",
        "credentials are per-provider, never a default",
    ),
    (
        "api_key_env",
        "credentials are per-provider, never a default",
    ),
    (
        "deepseek_compat",
        "wire compatibility is an explicit per-profile opt-in",
    ),
];

impl ModelDefaults {
    /// Parse a `[defaults]` table. `deny_unknown_fields` alone would report
    /// the forbidden fields generically; this names each one and why.
    pub fn parse(value: toml::Value) -> anyhow::Result<Self> {
        if let Some(table) = value.as_table() {
            for (field, reason) in PER_PROFILE_ONLY_FIELDS {
                if table.contains_key(field) {
                    bail!("[defaults] must not set `{field}`: {reason}");
                }
            }
        }
        value
            .try_into()
            .context("cannot parse [defaults] (allowed fields: vision, thinking, reasoning_effort, context_window)")
    }

    /// Whether every default is unset (an empty `[defaults]` table).
    pub fn is_empty(&self) -> bool {
        self == &ModelDefaults::default()
    }

    /// Fill the fields the profile leaves unset. Fields the profile sets stay
    /// exactly as written.
    fn fill(&self, profile: &mut ModelProfile) {
        if profile.vision.is_none() {
            profile.vision = self.vision;
        }
        if profile.thinking.is_none() {
            profile.thinking = self.thinking;
        }
        if profile.reasoning_effort.is_none() {
            profile.reasoning_effort.clone_from(&self.reasoning_effort);
        }
        if profile.context_window.is_none() {
            profile.context_window = self.context_window;
        }
    }
}

/// One parsed `models.toml` file. The profiles are kept EXACTLY as written
/// (defaults are not folded in): the server's read-modify-write must not turn
/// an inherited `[defaults]` field into an explicit per-profile field. The
/// runtime layer is [`ModelsFile::filled_layer`].
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelsFile {
    #[serde(default, skip_serializing_if = "ModelDefaults::is_empty")]
    pub(crate) defaults: ModelDefaults,
    /// Whether the parsed file carried a `[defaults]` table at all.
    #[serde(skip)]
    pub(crate) defaults_present: bool,
    #[serde(default)]
    pub(crate) models: BTreeMap<String, ModelProfile>,
}

impl ModelsFile {
    /// Parse a file's text. `[defaults]` is validated BEFORE the profiles so
    /// a forbidden default is reported by field name even when a profile
    /// error would otherwise win.
    pub fn parse(source: &str, path: &Path) -> anyhow::Result<Self> {
        let value: toml::Value = toml::from_str(source)
            .with_context(|| format!("cannot parse models file {}", path.display()))?;
        let table = value
            .as_table()
            .ok_or_else(|| anyhow!("models file {} must be a table", path.display()))?;
        for key in table.keys() {
            if key != "defaults" && key != "models" {
                bail!(
                    "models file {} has unsupported section `[{key}]` (expected [defaults] and [models.\"<profile>\"])",
                    path.display()
                );
            }
        }
        let defaults = match table.get("defaults") {
            Some(value) => ModelDefaults::parse(value.clone())
                .with_context(|| format!("in models file {}", path.display()))?,
            None => ModelDefaults::default(),
        };
        for profile in table
            .get("models")
            .and_then(|value| value.as_table())
            .into_iter()
            .flat_map(|models| models.keys())
        {
            if profile.trim().is_empty() {
                bail!("models file {} has an empty profile name", path.display());
            }
        }
        let models: BTreeMap<String, ModelProfile> = match table.get("models") {
            Some(value) => value
                .clone()
                .try_into()
                .with_context(|| format!("cannot parse [models] in {}", path.display()))?,
            None => BTreeMap::new(),
        };
        Ok(ModelsFile {
            defaults,
            defaults_present: table.contains_key("defaults"),
            models,
        })
    }

    /// This file's contribution to the effective model map: every profile it
    /// defines, with its OWN `[defaults]` filling the fields it leaves unset.
    /// A `[defaults]` never touches a profile another file defines.
    pub(crate) fn filled_layer(&self) -> BTreeMap<String, ModelProfile> {
        self.models
            .iter()
            .map(|(name, profile)| {
                let mut profile = profile.clone();
                self.defaults.fill(&mut profile);
                (name.clone(), profile)
            })
            .collect()
    }

    /// The `[defaults]` table as TOML, for the read view (`None` when the file
    /// has no `[defaults]` table).
    pub(crate) fn defaults_value(&self) -> Option<toml::Value> {
        if !self.defaults_present {
            return None;
        }
        toml::Value::try_from(&self.defaults).ok()
    }

    /// The file as TOML with the managed header. Comments are not preserved:
    /// the whole file is regenerated from the parsed model.
    pub fn to_managed_string(&self) -> anyhow::Result<String> {
        let mut body = toml::to_string(self).context("cannot serialize models.toml")?;
        if !body.starts_with(MANAGED_HEADER) {
            body.insert_str(0, &format!("{MANAGED_HEADER}\n"));
        }
        Ok(body)
    }
}

/// A cheap identity for one file revision: an edit made between two reads is
/// detected by EITHER a changed mtime/size or a changed content hash, so a
/// same-second edit never passes as "unchanged".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileSignature {
    pub len: u64,
    pub mtime: Option<SystemTime>,
    pub sha256: [u8; 32],
}

/// One read of a models file: its signature (absent files have none) and the
/// bytes read.
#[derive(Clone, Debug)]
pub struct FileSnapshot {
    pub signature: Option<FileSignature>,
    pub bytes: Option<Vec<u8>>,
}

impl FileSnapshot {
    /// Read `path` and its signature from the SAME bytes, so the signature
    /// describes exactly what was parsed.
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", path.display()));
            }
        };
        let signature = bytes.as_ref().map(|bytes| FileSignature {
            len: bytes.len() as u64,
            mtime: std::fs::metadata(path)
                .ok()
                .and_then(|metadata| metadata.modified().ok()),
            sha256: Sha256::digest(bytes).into(),
        });
        Ok(FileSnapshot { signature, bytes })
    }

    /// The parsed text of this snapshot; `None` when the file is absent.
    pub fn text(&self) -> Option<&str> {
        self.bytes
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
    }
}

/// Why a models-file write did not happen.
#[derive(Debug)]
pub enum EditError {
    /// The file changed under us (another workspace server, or an editor):
    /// nothing was written.
    Conflict,
    /// The request is not applicable: no such profile in that scope.
    NotFound(String),
    /// The candidate content is not valid TOML/model data.
    Invalid(String),
    /// Filesystem failure.
    Io(anyhow::Error),
}

impl EditError {
    pub fn message(&self) -> String {
        match self {
            EditError::Conflict => {
                "models.toml changed since it was loaded (another server or editor wrote it); reload and retry"
                    .to_owned()
            }
            EditError::NotFound(message) | EditError::Invalid(message) => message.clone(),
            EditError::Io(error) => format!("{error:#}"),
        }
    }
}

/// A staged whole-file rewrite: `begin` reads, applies the caller's edit and
/// renders the new content; `commit` takes the inter-process lock, re-checks
/// the snapshot and writes; the returned [`CommittedEdit`] can roll the write
/// back (and refuses to when the file changed again).
pub struct PendingEdit {
    path: PathBuf,
    /// The signature this server last LOADED. `None` is a real base ("I
    /// observed the file is absent"), not "no opinion": a models.toml that
    /// appeared since then is somebody else's and must not be overwritten.
    base: Option<FileSignature>,
    before: Option<Vec<u8>>,
    after: String,
    /// The mutated document, so the caller can validate a candidate config
    /// from it before committing.
    pub file: ModelsFile,
}

impl PendingEdit {
    /// Read `path`, compare it with the signature this server last loaded
    /// (`loaded`), and apply `mutate`.
    pub fn begin(
        path: &Path,
        loaded: Option<FileSignature>,
        mutate: impl FnOnce(&mut ModelsFile) -> Result<(), EditError>,
    ) -> Result<Self, EditError> {
        let snapshot = FileSnapshot::read(path).map_err(EditError::Io)?;
        // The signature this server last loaded is the base the edit expects:
        // a file that changed (or appeared/disappeared) since then means
        // another writer got there first. `None == None` passes (both
        // observed "absent"); anything else is a conflict.
        if snapshot.signature != loaded {
            return Err(EditError::Conflict);
        }
        let text = snapshot.text().unwrap_or("");
        let mut file = ModelsFile::parse(text, path)
            .map_err(|error| EditError::Invalid(format!("{error:#}")))?;
        mutate(&mut file)?;
        let after = file.to_managed_string().map_err(EditError::Io)?;
        Ok(PendingEdit {
            path: path.to_path_buf(),
            base: snapshot.signature,
            before: snapshot.bytes,
            after,
            file,
        })
    }

    /// Stage one more mutation on the already-read document (the snapshot
    /// base stays the one [`PendingEdit::begin`] recorded).
    pub fn apply(
        &mut self,
        mutate: impl FnOnce(&mut ModelsFile) -> Result<(), EditError>,
    ) -> Result<(), EditError> {
        mutate(&mut self.file)?;
        self.after = self.file.to_managed_string().map_err(EditError::Io)?;
        Ok(())
    }

    /// Take the inter-process lock, re-check that nobody wrote the file since
    /// [`PendingEdit::begin`], then write the staged content through an
    /// excl-creates temporary file plus `rename`.
    pub fn commit(self) -> Result<CommittedEdit, EditError> {
        // The lock covers "final compare → rename": two workspace servers
        // editing the same global file are serialized here, so the second one
        // always sees the first one's bytes and reports a 409 instead of
        // silently clobbering them.
        let _lock = FileLock::acquire(&self.path).map_err(EditError::Io)?;
        let current = FileSnapshot::read(&self.path).map_err(EditError::Io)?;
        if current.signature != self.base {
            return Err(EditError::Conflict);
        }
        let signature =
            write_atomically(&self.path, self.after.as_bytes()).map_err(EditError::Io)?;
        Ok(CommittedEdit {
            path: self.path,
            before: self.before,
            after: signature,
        })
    }
}

/// A write that reached the disk, plus what it replaced. Only
/// [`CommittedEdit::rollback`] may undo it, and only while the file still
/// holds exactly what this edit wrote.
pub struct CommittedEdit {
    path: PathBuf,
    before: Option<Vec<u8>>,
    after: FileSignature,
}

impl CommittedEdit {
    /// Restore the pre-edit bytes (or delete a file this edit created). Used
    /// when the post-write reload rejects the new state. Refuses to touch a
    /// file that changed again in the meantime — that is someone else's edit,
    /// not this one's to revert.
    pub fn rollback(&self) -> anyhow::Result<()> {
        let _lock = FileLock::acquire(&self.path)?;
        let current = FileSnapshot::read(&self.path)?;
        if current.signature != Some(self.after) {
            return Err(anyhow!(
                "refusing to roll back {}: it changed again after this edit was written",
                self.path.display()
            ));
        }
        match &self.before {
            Some(bytes) => write_atomically(&self.path, bytes).map(|_| ()),
            None => match std::fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => {
                    Err(error).with_context(|| format!("cannot remove {}", self.path.display()))
                }
            },
        }
    }
}

/// The advisory inter-process lock guard for one models file. On a platform
/// without `flock` the type still exists (so the call sites keep one shape) but
/// [`FileLock::acquire`] refuses before touching the disk.
///
/// The lock lives in `<models.toml>.lock` beside the file and is never deleted
/// (an unlink would race with a second server that already opened it); the file
/// itself is empty and harmless.
#[cfg_attr(not(unix), allow(dead_code))]
struct FileLock {
    /// Dropping the handle releases the `flock`.
    _file: std::fs::File,
}

impl FileLock {
    fn acquire(path: &Path) -> anyhow::Result<Self> {
        // The serialization is only as good as the advisory lock: without it
        // two workspace servers could both pass the compare, so writing is
        // REFUSED instead of pretending to be safe — before anything (not even
        // the lock file's directory) touches the disk.
        #[cfg(not(unix))]
        {
            let _ = path;
            bail!("editing models.toml requires an advisory lock; not available on this platform");
        }
        #[cfg(unix)]
        {
            let mut lock_path = path.to_path_buf();
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| MODELS_FILE_NAME.to_owned());
            lock_path.set_file_name(format!("{name}.lock"));
            if let Some(parent) = lock_path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
                .with_context(|| format!("cannot open lock file {}", lock_path.display()))?;
            rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
                .with_context(|| format!("cannot lock {}", lock_path.display()))?;
            Ok(FileLock { _file: file })
        }
    }
}

/// Write `bytes` to `path` atomically: an exclusively created temporary file
/// (random nonce, `O_EXCL`) in the same directory, flushed, then renamed over
/// the target. Returns the signature of what is now on disk.
fn write_atomically(path: &Path, bytes: &[u8]) -> anyhow::Result<FileSignature> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create {}", parent.display()))?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| MODELS_FILE_NAME.to_owned());
    // A random nonce, so two writers never pick the same temporary name; the
    // exclusive create below makes a collision an error instead of a silent
    // overwrite of the other writer's staging file.
    let mut temporary = None;
    let mut handle = None;
    for _ in 0..16 {
        let nonce: u64 = rand::random();
        let candidate = parent.join(format!(".{file_name}.{nonce:016x}.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(opened) => {
                temporary = Some(candidate);
                handle = Some(opened);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot create {}", candidate.display()));
            }
        }
    }
    let (temporary, mut handle) = match (temporary, handle) {
        (Some(temporary), Some(handle)) => (temporary, handle),
        _ => bail!(
            "cannot create a temporary file beside {} (16 exclusive names collided)",
            path.display()
        ),
    };
    let result = (|| -> anyhow::Result<()> {
        handle
            .write_all(bytes)
            .with_context(|| format!("cannot write {}", temporary.display()))?;
        handle
            .sync_all()
            .with_context(|| format!("cannot flush {}", temporary.display()))?;
        drop(handle);
        std::fs::rename(&temporary, path)
            .with_context(|| format!("cannot replace {}", path.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
        result?;
    }
    Ok(FileSignature {
        len: bytes.len() as u64,
        mtime: std::fs::metadata(path)
            .ok()
            .and_then(|metadata| metadata.modified().ok()),
        sha256: Sha256::digest(bytes).into(),
    })
}

#[cfg(test)]
mod tests;
