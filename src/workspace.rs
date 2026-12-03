use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
use std::os::fd::AsFd;

use cap_std::ambient_authority;
use cap_std::fs::{Dir, File, OpenOptions};

/// The capability-relative workspace every file tool resolves against.
///
/// The workspace root is a dir capability; configured external roots are
/// opened from their **canonical source** (the security boundary) but are
/// looked up by their **configured logical destination** — the
/// `~`-expanded / workspace-joined form the user wrote, before
/// canonicalization — so a configured alias (e.g. a `~/.cargo` symlink
/// onto a canonical root) is addressable by file tools at the path the
/// user configured. Lookup picks the single most-specific logical winner
/// among ALL entries (workspace + external), then checks the winner's mode:
/// a writable operation against a most-specific read-only winner is
/// rejected outright and never falls back to a broader writable parent;
/// equal destinations resolve to the workspace entry.
///
/// When the `[sandbox]` is enabled, the workspace itself becomes a logical
/// policy entry whose writable flag is `workspace_writable`: with
/// `workspace_writable = false` reads stay allowed while writes, edits and
/// removes are denied, and an explicit writable child entry still wins by
/// specificity. With the sandbox disabled the workspace keeps the
/// historical always-writable behavior.
#[derive(Clone, Debug)]
pub struct Workspace {
    root: PathBuf,
    dir: Arc<Dir>,
    /// The startup policy file; rerooting never changes this anchor.
    policy_anchor: PathBuf,
    external: Arc<Vec<ExternalRoot>>,
    /// Whether the sandbox is enabled: only then does the workspace become
    /// a logical policy entry enforcing `workspace_writable`.
    sandbox_enabled: bool,
    /// The workspace entry's writable flag. Meaningful when the sandbox is
    /// enabled; with it disabled the workspace stays historically writable.
    workspace_writable: bool,
    /// A linked-worktree admin directory retained from the caller's existing
    /// directory capability. It is deliberately not discovered ambiently.
    linked_metadata: Option<LinkedWorktreeMetadata>,
}

/// Descriptor-backed linked-worktree admin metadata for the bash sandbox.
/// Its directory is also installed as a most-specific read-only file-tool
/// root on the child workspace.
#[derive(Clone, Debug)]
pub(crate) struct LinkedWorktreeMetadata {
    pub(crate) path: PathBuf,
    pub(crate) dir: Arc<Dir>,
    pub(crate) admin: Arc<Dir>,
    pub(crate) admin_path: PathBuf,
    pub(crate) pointer: Arc<Mutex<File>>,
}

/// One logical external entry: the capability is opened from the canonical
/// `source`, while `dest` is the configured logical destination used for
/// lookup. The same canonical source can appear in several entries with
/// different destinations and writability (e.g. canonical RW + alias RO of
/// the same source coexist independently).
#[derive(Clone, Debug)]
struct ExternalRoot {
    /// Canonical path the capability was opened from — the security
    /// boundary used by reroot and policy-anchor visibility. Aliases never
    /// extend reroot: only the canonical source authorizes a custom
    /// workspace.
    source: PathBuf,
    /// Configured logical destination used for lookup — the
    /// `~`-expanded / workspace-joined form the user wrote, before
    /// canonicalization. Lookup matches this path lexically; the input is
    /// never ambiently canonicalized.
    dest: PathBuf,
    writable: bool,
    capability: ExternalCapability,
}

#[derive(Clone, Debug)]
enum ExternalCapability {
    Dir(Arc<Dir>),
    File(Arc<Mutex<File>>),
}

/// The resolved target of a user path: which logical entry covers it and
/// the remainder relative to that entry's root (empty = the entry root
/// itself).
enum Resolved<'a> {
    /// The workspace itself, addressed through its dir capability.
    Workspace { remainder: PathBuf },
    /// An external entry.
    External {
        root: &'a ExternalRoot,
        remainder: PathBuf,
    },
}

impl Workspace {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, String> {
        // Canonicalize first — keeping the verbatim-prefixed form for the
        // open keeps >260-char Windows workspaces openable — then store the
        // prefix-stripped path so comparisons and `strip_prefix` against
        // ordinary user-provided paths work on Windows.
        let canonical = std::fs::canonicalize(root.as_ref())
            .map_err(|error| format!("cannot canonicalize workspace: {error}"))?;
        let dir = Dir::open_ambient_dir(&canonical, ambient_authority())
            .map_err(|error| format!("cannot open workspace: {error}"))?;
        let root = crate::strip_verbatim_prefix(&canonical);
        Ok(Self {
            policy_anchor: root.join(".e-agent/config.toml"),
            root,
            dir: Arc::new(dir),
            external: Arc::new(Vec::new()),
            sandbox_enabled: false,
            workspace_writable: true,
            linked_metadata: None,
        })
    }

    /// Install a resolved policy. Ambient authority is used only once here to
    /// turn canonical configured roots into durable capabilities.
    ///
    /// Every canonical root in `writable_paths` / `readable_paths` becomes a
    /// self entry (dest == canonical source). In addition, every configured
    /// mount whose dest differs from its canonical source becomes an
    /// independent alias entry at the configured logical destination, so the
    /// file tools address a configured alias exactly where the user wrote it
    /// while the capability stays rooted at the canonical source.
    pub fn with_external_roots(mut self, sandbox: &crate::config::Sandbox) -> Result<Self, String> {
        let mut roots = Vec::new();
        for (writable, paths) in [
            (true, &sandbox.writable_paths),
            (false, &sandbox.readable_paths),
        ] {
            for path in paths {
                let source = PathBuf::from(path);
                push_external_root(&mut roots, source.clone(), source, writable)?;
            }
        }
        // Configured aliases: a (canonical source, configured dest) mount
        // whose dest differs from the canonical self-mount is an independent
        // logical entry. The same canonical source can therefore exist as
        // canonical RW and alias RO at the same time.
        for (writable, mounts) in [
            (true, &sandbox.writable_mounts),
            (false, &sandbox.readable_mounts),
        ] {
            for (source, dest) in mounts {
                let source = PathBuf::from(source);
                let dest = PathBuf::from(dest);
                if dest == source {
                    continue; // canonical self-mount, already covered above
                }
                push_external_root(&mut roots, source, dest, writable)?;
            }
        }
        self.external = Arc::new(roots);
        self.sandbox_enabled = sandbox.enabled;
        self.workspace_writable = sandbox.workspace_writable;
        Ok(self)
    }

    /// Derive a workspace only from authority already held by this workspace.
    /// The authority winner is the most specific canonical source covering
    /// the requested path — workspace and external entries all compete, and
    /// equal sources resolve to the workspace — and only a writable winning
    /// source reroots. A read-only workspace therefore rejects reroots into
    /// itself unless an explicit writable canonical directory child more
    /// specific than the workspace covers the path; external ancestors or
    /// equals never override it. A most-specific read-only or exact-file
    /// winning source rejects without falling back to a broader writable
    /// source; configured alias destinations never participate. With the
    /// sandbox disabled (or a writable workspace) the workspace stays
    /// writable provenance, unchanged.
    pub fn reroot(&self, root: impl AsRef<Path>) -> Result<Self, String> {
        let requested = root.as_ref();
        if requested == Path::new("/")
            || !requested.is_absolute()
            || requested.components().any(|part| {
                !matches!(
                    part,
                    Component::RootDir | Component::Prefix(_) | Component::Normal(_)
                )
            })
        {
            return Err(
                "custom workspace must be an absolute canonical authorized directory".into(),
            );
        }
        let Some((base, dir, writable)) = self.reroot_authority(requested) else {
            return Err("custom workspace is not within the workspace or an authorized writable external directory".into());
        };
        if !writable {
            return Err("custom workspace is not within the workspace or an authorized writable external directory".into());
        }
        let remainder = requested
            .strip_prefix(&base)
            .expect("reroot authority covers the requested path");
        self.reroot_from(&base, &dir, remainder, writable)
    }

    /// Pick the reroot authority winner for `requested`: the most specific
    /// canonical source covering it among the workspace and every external
    /// entry, never first-match. Equal sources resolve to the workspace —
    /// an external equal or ancestor can never upgrade a read-only
    /// workspace — so a path inside a read-only workspace is only rerootable
    /// through a more specific writable canonical directory child. External
    /// sources compete by specificity alone (read-only and exact-file
    /// entries included): the winning source's effective write authority
    /// decides, so a most-specific read-only or exact-file source rejects
    /// without falling back to a broader writable source. Alias
    /// destinations never participate; only canonical sources match.
    /// Returns `(source, dir capability, writable)`.
    fn reroot_authority(&self, requested: &Path) -> Option<(PathBuf, Arc<Dir>, bool)> {
        let mut winner: Option<(usize, PathBuf, Option<Arc<Dir>>, bool)> = None;
        if requested.strip_prefix(&self.root).is_ok() {
            winner = Some((
                self.root.components().count(),
                self.root.clone(),
                Some(self.dir.clone()),
                !self.sandbox_enabled || self.workspace_writable,
            ));
        }
        for root in self.external.iter() {
            if requested.strip_prefix(&root.source).is_err() {
                continue;
            }
            let specificity = root.source.components().count();
            let dir = match &root.capability {
                ExternalCapability::Dir(dir) => Some(dir.clone()),
                ExternalCapability::File(_) => None,
            };
            match &mut winner {
                None => {
                    let writable = root.writable && dir.is_some();
                    winner = Some((specificity, root.source.clone(), dir, writable));
                }
                Some((best, best_source, best_dir, best_writable)) => {
                    if specificity < *best {
                        continue;
                    }
                    if specificity == *best {
                        // Equal specificity ⇒ identical sources. The
                        // workspace wins its own source outright; equal
                        // external sources merge their write authority.
                        if *best_source == root.source && *best_source != self.root && root.writable
                        {
                            *best_dir = dir;
                            *best_writable = true;
                        }
                        continue;
                    }
                    let writable = root.writable && dir.is_some();
                    *best = specificity;
                    *best_source = root.source.clone();
                    *best_dir = dir;
                    *best_writable = writable;
                }
            }
        }
        match winner {
            Some((_, source, Some(dir), writable)) => Some((source, dir, writable)),
            // No coverage, or the most-specific source is an exact file:
            // no directory authority to reroot from.
            _ => None,
        }
    }

    fn reroot_from(
        &self,
        base: &Path,
        dir: &Arc<Dir>,
        remainder: &Path,
        workspace_writable: bool,
    ) -> Result<Self, String> {
        if !remainder.as_os_str().is_empty() {
            let canonical = dir
                .canonicalize(remainder)
                .map_err(|error| format!("cannot open authorized custom workspace: {error}"))?;
            if canonical != remainder {
                return Err(
                    "custom workspace must be canonical and contain no symlink aliases".into(),
                );
            }
        }
        let dir = if remainder.as_os_str().is_empty() {
            dir.try_clone()
        } else {
            dir.open_dir(remainder)
        }
        .map_err(|error| format!("cannot open authorized custom workspace: {error}"))?;
        Ok(Self {
            root: base.join(remainder),
            dir: Arc::new(dir),
            policy_anchor: self.policy_anchor.clone(),
            external: self.external.clone(),
            sandbox_enabled: self.sandbox_enabled,
            workspace_writable,
            linked_metadata: None,
        })
    }

    /// Retain linked-worktree Git metadata only when it is already reachable
    /// through the caller's directory capability. This deliberately rejects
    /// overlapping writable configured roots: a later read-only logical root
    /// cannot revoke an existing writable alias to the same host objects.
    pub(crate) fn derive_child_linked_metadata(
        mut self,
        caller: &Workspace,
    ) -> Result<Self, String> {
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = caller;
            return Ok(self);
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let Some(pointer) = open_regular_file_nofollow(&self.dir, Path::new(".git"))? else {
                return Ok(self);
            };
            let mut pointer = File::from(pointer);
            let mut text = Vec::new();
            pointer
                .read_to_end(&mut text)
                .map_err(|error| format!("cannot read linked worktree .git: {error}"))?;
            let text = std::str::from_utf8(&text)
                .map_err(|_| "linked worktree .git pointer is malformed")?;
            let Some(target) = text
                .strip_prefix("gitdir: ")
                .or_else(|| text.strip_prefix("gitdir:"))
            else {
                return Ok(self);
            };
            let target = Path::new(target.trim());
            if !target.is_absolute()
                || target.components().any(|part| {
                    !matches!(
                        part,
                        Component::RootDir | Component::Prefix(_) | Component::Normal(_)
                    )
                })
            {
                return Err("linked worktree .git pointer is malformed".into());
            }
            let worktrees = target
                .parent()
                .ok_or("linked worktree .git pointer is unauthorized")?;
            let main_git = worktrees
                .parent()
                .ok_or("linked worktree .git pointer is unauthorized")?;
            let name = target
                .file_name()
                .ok_or("linked worktree .git pointer is unauthorized")?;
            if worktrees.file_name() != Some(std::ffi::OsStr::new("worktrees"))
                || main_git.file_name() != Some(std::ffi::OsStr::new(".git"))
            {
                return Err("linked worktree .git pointer is unauthorized".into());
            }
            let main = caller.open_authorized_dir_nofollow(main_git)?;
            let admin = Arc::new(
                open_dir_nofollow(&main, &Path::new("worktrees").join(name)).map_err(|error| {
                    format!("linked worktree .git pointer is unauthorized: {error}")
                })?,
            );
            self.reject_writable_metadata_overlap(main_git)?;
            let pointer = Arc::new(Mutex::new(pointer));
            let metadata = Arc::new(main);
            let mut external = (*self.external).clone();
            external.push(ExternalRoot {
                source: self.root.join(".git"),
                dest: self.root.join(".git"),
                writable: false,
                capability: ExternalCapability::File(pointer.clone()),
            });
            external.push(ExternalRoot {
                source: main_git.to_path_buf(),
                dest: main_git.to_path_buf(),
                writable: false,
                capability: ExternalCapability::Dir(metadata.clone()),
            });
            self.external = Arc::new(external);
            self.linked_metadata = Some(LinkedWorktreeMetadata {
                path: main_git.to_path_buf(),
                dir: metadata,
                admin,
                admin_path: main_git.join("worktrees").join(name),
                pointer,
            });
            Ok(self)
        }
    }

    pub(crate) fn linked_metadata(&self) -> Option<&LinkedWorktreeMetadata> {
        self.linked_metadata.as_ref()
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn open_authorized_dir_nofollow(&self, absolute: &Path) -> Result<Dir, String> {
        // Unlike rerooting, retained metadata needs only read authority.
        let mut winner = absolute.strip_prefix(&self.root).ok().map(|remainder| {
            (
                self.root.components().count(),
                self.dir.clone(),
                remainder.to_path_buf(),
            )
        });
        for root in self.external.iter() {
            let (ExternalCapability::Dir(dir), Ok(remainder)) =
                (&root.capability, absolute.strip_prefix(&root.source))
            else {
                continue;
            };
            if winner
                .as_ref()
                .is_none_or(|(depth, _, _)| root.source.components().count() > *depth)
            {
                winner = Some((
                    root.source.components().count(),
                    dir.clone(),
                    remainder.to_path_buf(),
                ));
            }
        }
        let Some((_, dir, remainder)) = winner else {
            return Err("linked worktree .git pointer is unauthorized".into());
        };
        if remainder.as_os_str().is_empty() {
            return dir
                .try_clone()
                .map_err(|_| "linked worktree .git pointer is unauthorized".into());
        }
        open_dir_nofollow(&dir, &remainder)
            .map_err(|error| format!("linked worktree .git pointer is unauthorized: {error}"))
    }

    fn reject_writable_metadata_overlap(&self, metadata: &Path) -> Result<(), String> {
        let pointer = self.root.join(".git");
        let overlaps =
            |left: &Path, right: &Path| left.starts_with(right) || right.starts_with(left);
        // A canonical self-grant remains safe: file tools reject protected
        // writes below and the final descriptor bind wins in bwrap. An alias
        // source is different authority at another destination and could
        // expose the same host metadata outside that final overlay.
        if self.external.iter().any(|root| {
            root.writable
                && root.source != root.dest
                && (overlaps(&root.source, metadata) || overlaps(&root.source, &pointer))
        }) {
            return Err("linked worktree metadata overlaps a writable external alias".into());
        }
        Ok(())
    }

    /// Open an authorized directory. A missing path returns `None`; an
    /// authorized exact-file capability is not a directory.
    pub(crate) fn try_open_dir(&self, input: &str) -> Result<Option<Dir>, String> {
        let resolved = match self.resolve_path(input, false) {
            Ok(resolved) => resolved,
            Err(error) if error.contains("not found") => return Ok(None),
            Err(error) => return Err(error),
        };
        match resolved {
            Resolved::Workspace { remainder } => match self.dir.open_dir(&remainder) {
                Ok(dir) => Ok(Some(dir)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
                    Err("authorized path is not a directory".into())
                }
                Err(error) => Err(format!("open directory failed: {error}")),
            },
            Resolved::External { root, remainder } => match &root.capability {
                ExternalCapability::Dir(dir) => match dir.open_dir(&remainder) {
                    Ok(dir) => Ok(Some(dir)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
                        Err("authorized path is not a directory".into())
                    }
                    Err(error) => Err(format!("open directory failed: {error}")),
                },
                ExternalCapability::File(_) => Err("authorized path is not a directory".into()),
            },
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn policy_anchor(&self) -> &Path {
        &self.policy_anchor
    }

    pub fn read(&self, input: &str) -> Result<Vec<u8>, String> {
        match self.resolve_path(input, false)? {
            Resolved::Workspace { remainder } => self
                .dir
                .read(&remainder)
                .map_err(|error| format!("read failed: {error}")),
            Resolved::External { root, remainder } => match &root.capability {
                ExternalCapability::Dir(dir) => dir
                    .read(&remainder)
                    .map_err(|error| format!("read failed: {error}")),
                ExternalCapability::File(file) if remainder.as_os_str().is_empty() => {
                    let mut file = file.lock().map_err(|_| {
                        "read failed: external file capability lock is poisoned".to_owned()
                    })?;
                    file.seek(SeekFrom::Start(0))
                        .map_err(|error| format!("read failed: {error}"))?;
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes)
                        .map_err(|error| format!("read failed: {error}"))?;
                    Ok(bytes)
                }
                ExternalCapability::File(_) => {
                    Err("external file capability does not authorize sibling paths".into())
                }
            },
        }
    }

    pub fn read_to_string(&self, input: &str) -> Result<String, String> {
        String::from_utf8(self.read(input)?).map_err(|error| format!("read failed: {error}"))
    }

    /// Whether `input` names an existing file or directory, resolved with
    /// the same logical-winner rules as a read. Used by `generate_image` as
    /// an early occupied-path check before any provider request; the final
    /// exclusive create stays the authority against races.
    pub fn exists(&self, input: &str) -> Result<bool, String> {
        match self.resolve_path(input, false)? {
            Resolved::Workspace { remainder } => self
                .dir
                .try_exists(&remainder)
                .map_err(|error| format!("stat failed: {error}")),
            Resolved::External { root, remainder } => match &root.capability {
                ExternalCapability::Dir(dir) => dir
                    .try_exists(&remainder)
                    .map_err(|error| format!("stat failed: {error}")),
                // The capability is an open file handle; it exists by
                // definition (opened at startup).
                ExternalCapability::File(_) if remainder.as_os_str().is_empty() => Ok(true),
                ExternalCapability::File(_) => {
                    Err("external file capability does not authorize sibling paths".into())
                }
            },
        }
    }

    /// Whether `input` names an existing directory ENTRY at the final
    /// component, without following a final symlink (a dangling
    /// `out.png -> missing.png` counts as occupied). Used by `generate_image`
    /// as its pre-request occupied-path gate; `exists` keeps the
    /// follow-symlink semantics read paths rely on.
    pub fn entry_exists(&self, input: &str) -> Result<bool, String> {
        let not_found = |error: std::io::Error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(format!("stat failed: {error}"))
            }
        };
        match self.resolve_path(input, false)? {
            Resolved::Workspace { remainder } => self
                .dir
                .symlink_metadata(&remainder)
                .map(|_| true)
                .or_else(not_found),
            Resolved::External { root, remainder } => match &root.capability {
                ExternalCapability::Dir(dir) => dir
                    .symlink_metadata(&remainder)
                    .map(|_| true)
                    .or_else(not_found),
                // The capability is an open file handle; it exists by
                // definition (opened at startup).
                ExternalCapability::File(_) if remainder.as_os_str().is_empty() => Ok(true),
                ExternalCapability::File(_) => {
                    Err("external file capability does not authorize sibling paths".into())
                }
            },
        }
    }

    /// Whether any PARENT component of `input` is an existing symlink,
    /// checked one component at a time without following it (the final
    /// component stays [`Workspace::entry_exists`]'s job). `generate_image`
    /// uses this as a pre-request gate: the exclusive create refuses a
    /// symlinked parent, so a generation must not be spent on that path.
    /// An external winner returns `false`; `generate_image` rejects those
    /// through [`Workspace::targets_workspace`] before this check.
    pub fn parent_contains_symlink(&self, input: &str) -> Result<bool, String> {
        let Resolved::Workspace { remainder } = self.resolve_path(input, false)? else {
            return Ok(false);
        };
        let Some(parent) = remainder.parent() else {
            return Ok(false);
        };
        let mut prefix = PathBuf::new();
        for component in parent.components() {
            let Component::Normal(name) = component else {
                return Ok(false);
            };
            prefix.push(name);
            match self.dir.symlink_metadata(&prefix) {
                Ok(metadata) if metadata.file_type().is_symlink() => return Ok(true),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(format!("stat failed: {error}")),
            }
        }
        Ok(false)
    }

    /// Whether `input` resolves to the workspace itself rather than a
    /// configured external root, using the same logical winner a write
    /// would pick. `generate_image` requires this: its output stays below
    /// the workspace root even when a writable external root is configured.
    pub fn targets_workspace(&self, input: &str) -> Result<bool, String> {
        Ok(matches!(
            self.resolve_path(input, false)?,
            Resolved::Workspace { .. }
        ))
    }

    /// Read a file as UTF-8, mapping a missing file to `None` — callers can
    /// distinguish "the file did not exist" from other read failures (used
    /// by write_file's undo snapshot, where `None` means undo = delete).
    pub fn try_read_to_string(&self, input: &str) -> Result<Option<String>, String> {
        if !self.exists(input)? {
            return Ok(None);
        }
        self.read_to_string(input).map(Some)
    }

    /// Delete a file (used by undo for a `write_file` that created it).
    /// Policy-protected files are refused exactly like a write: deleting the
    /// policy or the model definitions is just as much a self-relaxation as
    /// rewriting them.
    pub fn remove_file(&self, input: &str) -> Result<(), String> {
        self.reject_policy_write(Path::new(input))?;
        let resolved = self.resolve_path(input, true)?;
        self.reject_protected_capability(&resolved)?;
        match resolved {
            Resolved::Workspace { remainder } => self
                .dir
                .remove_file(&remainder)
                .map_err(|error| format!("delete failed: {error}")),
            Resolved::External { root, remainder } => match &root.capability {
                ExternalCapability::Dir(dir) => dir
                    .remove_file(&remainder)
                    .map_err(|error| format!("delete failed: {error}")),
                ExternalCapability::File(_) => {
                    Err("external file capability does not authorize deletion".into())
                }
            },
        }
    }

    pub fn write(&self, input: &str, content: impl AsRef<[u8]>) -> Result<(), String> {
        self.write_inner(input, content.as_ref(), WriteMode::Replace)
    }

    /// Like [`write`] but creates a NEW file and fails when it already
    /// exists: the final open is exclusive (Linux `O_EXCL`, Windows
    /// `create_new`), so a concurrent creator always wins and this call
    /// reports the conflict instead of truncating their bytes. Only the
    /// workspace itself is addressed — a configured external root is
    /// rejected even when writable — while policy rejection and the
    /// no-escape guarantees stay identical to [`write`].
    pub fn write_new(&self, input: &str, content: impl AsRef<[u8]>) -> Result<(), String> {
        self.write_inner(input, content.as_ref(), WriteMode::CreateNew)
    }

    fn write_inner(&self, input: &str, content: &[u8], mode: WriteMode) -> Result<(), String> {
        let path = Path::new(input);
        self.reject_policy_write(path)?;
        let resolved = self.resolve_path(input, true)?;
        self.reject_protected_capability(&resolved)?;
        match resolved {
            Resolved::Workspace { remainder } => {
                secure_dir_write(&self.dir, &remainder, content, mode)
            }
            Resolved::External { root, remainder } => {
                if mode == WriteMode::CreateNew {
                    return Err("write failed: new files must be inside the workspace".into());
                }
                match &root.capability {
                    ExternalCapability::Dir(dir) => {
                        secure_dir_write(dir, &remainder, content, mode)
                    }
                    ExternalCapability::File(file) if remainder.as_os_str().is_empty() => {
                        let mut file = file.lock().map_err(|_| {
                            "write failed: external file capability lock is poisoned".to_owned()
                        })?;
                        file.set_len(0)
                            .map_err(|error| format!("write failed: {error}"))?;
                        file.seek(SeekFrom::Start(0))
                            .map_err(|error| format!("write failed: {error}"))?;
                        file.write_all(content)
                            .and_then(|()| file.flush())
                            .map_err(|error| format!("write failed: {error}"))
                    }
                    ExternalCapability::File(_) => {
                        Err("external file capability does not authorize sibling paths".into())
                    }
                }
            }
        }
    }

    /// Fail when a write to `input` would be denied by policy, without
    /// touching the filesystem — the pre-request check `generate_image`
    /// uses so a read-only workspace or protected policy file is refused
    /// before anything is spent. The final write stays the authority.
    pub fn check_writable(&self, input: &str) -> Result<(), String> {
        self.reject_policy_write(Path::new(input))?;
        self.resolve_path(input, true).map(|_| ())
    }

    fn reject_policy_write(&self, path: &Path) -> Result<(), String> {
        let policy = &self.policy_anchor;
        let target = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        let is_policy = target == *policy
            || crate::canonicalize_path(&target)
                .ok()
                .zip(crate::canonicalize_path(policy).ok())
                .is_some_and(|(target, policy)| target == policy);
        if is_policy {
            return Err(".e-agent/config.toml controls sandbox and file capabilities; it must be modified by the user outside the agent".into());
        }
        // The models.toml files are owned by the user / the web model panel,
        // exactly like the config policy file. The set is derived from the
        // STARTUP anchor (a rerooted workspace keeps it, but changes `root`)
        // plus every global config-dir candidate, and a path that does not
        // exist yet is compared lexically (the first `write` must be refused
        // too, not only a later overwrite).
        if self
            .protected_models_paths()
            .iter()
            .any(|models| protected_match(&target, models))
        {
            return Err(models_write_message());
        }
        Ok(())
    }

    /// The write-protected `models.toml` set of this workspace:
    /// - `<startup root>/.e-agent/models.toml` (the sibling of the STARTUP
    ///   policy anchor, so a rerooted delegate protects the file the SERVER
    ///   reads rather than the file under its own new root), and
    /// - every global config-dir candidate's `models.toml` (the winning one
    ///   exists today; a config.toml appearing in another candidate dir would
    ///   make that one effective, so all of them are protected).
    fn protected_models_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        paths.push(
            self.policy_anchor
                .with_file_name(crate::models_toml::MODELS_FILE_NAME),
        );
        paths.extend(crate::config::global_models_candidates());
        paths
    }

    /// Reject a write whose SELECTED capability source materializes a
    /// protected models.toml: `reject_policy_write` compares the requested
    /// path, while an external root's canonical source can name the same file
    /// through a different (alias) path.
    fn reject_protected_capability(&self, resolved: &Resolved<'_>) -> Result<(), String> {
        let host = match resolved {
            Resolved::Workspace { remainder } => self.root.join(remainder),
            Resolved::External { root, remainder } => root.source.join(remainder),
        };
        if self
            .protected_models_paths()
            .iter()
            .any(|models| protected_match(&host, models))
        {
            return Err(models_write_message());
        }
        Ok(())
    }

    /// The unified capability resolver behind read / try-read / write /
    /// edit / remove. Relative paths join the workspace root and resolve
    /// like absolute ones, so the most-specific logical entry — including
    /// an explicit external child inside the workspace — wins for them
    /// too. `writable` selects the operation's mode, enforced against the
    /// single most-specific winner (reads and writes pick the same winner).
    fn resolve_path(&self, input: &str, writable: bool) -> Result<Resolved<'_>, String> {
        let path = Path::new(input);
        if path.is_absolute() {
            return self.resolve_absolute(&crate::strip_verbatim_prefix(path), writable);
        }
        let relative = self.relative(input)?;
        let absolute = self.root.join(relative);
        self.resolve_absolute(&absolute, writable)
    }

    /// Resolve an absolute path against the logical entries: the workspace
    /// slot plus every external entry. Lookup matches the configured
    /// logical destination lexically — the input is never ambiently
    /// canonicalized — and picks the single most-specific winner among ALL
    /// entries, with equal destinations resolving to the workspace entry.
    /// Only AFTER the winner is chosen is its mode checked: a writable
    /// operation against a most-specific read-only winner is rejected
    /// outright and never falls back to a broader writable parent. Reads
    /// select the same winner. The workspace is a logical policy entry when
    /// the sandbox is enabled (`writable = workspace_writable`); with the
    /// sandbox disabled it keeps the historical always-writable behavior.
    fn resolve_absolute<'a>(
        &'a self,
        absolute: &Path,
        writable: bool,
    ) -> Result<Resolved<'a>, String> {
        if writable
            && self.linked_metadata.as_ref().is_some_and(|metadata| {
                absolute == self.root.join(".git") || absolute.starts_with(&metadata.path)
            })
        {
            return Err("linked worktree Git metadata is read-only".into());
        }
        if absolute.components().any(|part| {
            !matches!(
                part,
                Component::RootDir | Component::Prefix(_) | Component::Normal(_)
            )
        }) {
            return Err("absolute external path must contain only normal components".into());
        }
        let workspace_writable = !self.sandbox_enabled || self.workspace_writable;
        let mut best: Option<(usize, Resolved<'a>)> = None;
        if let Ok(remainder) = absolute.strip_prefix(&self.root)
            && remainder
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            best = Some((
                self.root.components().count(),
                Resolved::Workspace {
                    remainder: remainder.to_path_buf(),
                },
            ));
        }
        for root in self.external.iter() {
            if let Ok(remainder) = absolute.strip_prefix(&root.dest)
                && best
                    .as_ref()
                    .is_none_or(|(specificity, _)| root.dest.components().count() > *specificity)
            {
                best = Some((
                    root.dest.components().count(),
                    Resolved::External {
                        root,
                        remainder: remainder.to_path_buf(),
                    },
                ));
            }
        }
        match best {
            Some((_, resolved)) => {
                if writable {
                    match &resolved {
                        Resolved::Workspace { .. } if !workspace_writable => {
                            return Err(
                                "workspace is read-only: sandbox `workspace_writable = false` denies file-tool writes"
                                    .into(),
                            );
                        }
                        Resolved::External { root, .. } if !root.writable => {
                            // The most-specific winner is read-only: reject
                            // directly — never fall back to a broader
                            // writable parent.
                            return Err(
                                "absolute path is within a read-only external root; writable operations are denied"
                                    .into(),
                            );
                        }
                        _ => {}
                    }
                }
                Ok(resolved)
            }
            None => Err(if writable {
                "absolute path is not within an authorized writable external root".into()
            } else {
                "absolute path is not within an authorized external root".into()
            }),
        }
    }

    fn relative<'a>(&self, input: &'a str) -> Result<&'a Path, String> {
        let path = Path::new(input);
        if path.as_os_str().is_empty()
            || path.is_absolute()
            || path
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(
                "path must be a non-empty workspace-relative path with only normal components"
                    .into(),
            );
        }
        Ok(path)
    }
}

/// Open one logical external entry from its canonical source and append it
/// unless an identical (source, dest, writable) entry already exists.
fn push_external_root(
    roots: &mut Vec<ExternalRoot>,
    source: PathBuf,
    dest: PathBuf,
    writable: bool,
) -> Result<(), String> {
    if roots
        .iter()
        .any(|root| root.source == source && root.dest == dest && root.writable == writable)
    {
        return Ok(());
    }
    let metadata = std::fs::metadata(&source)
        .map_err(|error| format!("cannot inspect external root {}: {error}", source.display()))?;
    let capability = if metadata.is_dir() {
        ExternalCapability::Dir(Arc::new(
            Dir::open_ambient_dir(&source, ambient_authority()).map_err(|error| {
                format!(
                    "cannot open external directory {}: {error}",
                    source.display()
                )
            })?,
        ))
    } else {
        let mut options = OpenOptions::new();
        options.read(true).write(writable);
        ExternalCapability::File(Arc::new(Mutex::new(
            File::open_ambient_with(&source, &options, ambient_authority()).map_err(|error| {
                format!("cannot open external file {}: {error}", source.display())
            })?,
        )))
    };
    roots.push(ExternalRoot {
        source,
        dest,
        writable,
        capability,
    });
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_dir_nofollow(base: &Dir, path: &Path) -> rustix::io::Result<Dir> {
    use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
    let fd = openat2(
        base.as_fd(),
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?;
    Ok(Dir::from(fd))
}

#[cfg(target_os = "linux")]
fn open_regular_file_nofollow(
    base: &Dir,
    path: &Path,
) -> Result<Option<rustix::fd::OwnedFd>, String> {
    use rustix::fs::{FileType, Mode, OFlags, ResolveFlags, fstat, openat2};
    let fd = match openat2(
        base.as_fd(),
        path,
        // O_NONBLOCK is required before fstat: a forged `.git` FIFO must
        // never block delegate construction waiting for a writer.
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(rustix::io::Errno::LOOP) => {
            return Err("linked worktree .git pointer is unauthorized".into());
        }
        Err(error) => return Err(format!("cannot read linked worktree .git: {error}")),
    };
    if !FileType::from_raw_mode(
        fstat(&fd)
            .map_err(|error| format!("cannot read linked worktree .git: {error}"))?
            .st_mode,
    )
    .is_file()
    {
        return Ok(None);
    }
    Ok(Some(fd))
}

/// Whether a secure directory write may replace an existing file
/// (`write`) or must exclusively create a new one (`write_new`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteMode {
    Replace,
    CreateNew,
}

#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
fn android_open_dir_nofollow_impl(base: &Dir, path: &Path) -> rustix::io::Result<Dir> {
    use rustix::fs::{Mode, OFlags, openat};
    let mut dir = base.try_clone().map_err(|_| rustix::io::Errno::IO)?;
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(rustix::io::Errno::INVAL);
        };
        let fd = openat(
            &dir,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        dir = Dir::from(fd);
    }
    Ok(dir)
}

#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
fn android_open_regular_file_nofollow_impl(
    base: &Dir,
    path: &Path,
) -> Result<Option<rustix::fd::OwnedFd>, String> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
    let mut dir = base
        .try_clone()
        .map_err(|error| format!("cannot read linked worktree .git: {error}"))?;
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err("linked worktree .git pointer is unauthorized".into());
        };
        if components.peek().is_some() {
            let fd = openat(
                &dir,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| format!("cannot read linked worktree .git: {error}"))?;
            dir = Dir::from(fd);
        } else {
            let fd = match openat(
                &dir,
                name,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(rustix::io::Errno::LOOP) => {
                    return Err("linked worktree .git pointer is unauthorized".into());
                }
                Err(error) => return Err(format!("cannot read linked worktree .git: {error}")),
            };
            if !FileType::from_raw_mode(
                fstat(&fd)
                    .map_err(|error| format!("cannot read linked worktree .git: {error}"))?
                    .st_mode,
            )
            .is_file()
            {
                return Ok(None);
            }
            return Ok(Some(fd));
        }
    }
    Ok(None)
}

#[cfg(target_os = "linux")]
fn secure_dir_write(dir: &Dir, path: &Path, content: &[u8], mode: WriteMode) -> Result<(), String> {
    use rustix::fs::{Mode, OFlags, ResolveFlags, mkdirat, openat2};

    let components: Vec<_> = path
        .components()
        .map(|component| match component {
            Component::Normal(name) => Ok(name),
            _ => Err("write failed: path must contain only normal components".to_owned()),
        })
        .collect::<Result<_, _>>()?;
    let (file_name, parents) = components
        .split_last()
        .ok_or("write failed: path must name a file")?;
    let mut parent = dir
        .try_clone()
        .map_err(|error| format!("write failed: {error}"))?;
    for name in parents {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
        let opened = match openat2(&parent, *name, flags, Mode::empty(), resolve) {
            Ok(fd) => fd,
            Err(error) if error == rustix::io::Errno::NOENT => {
                mkdirat(&parent, *name, Mode::RWXU)
                    .map_err(|error| format!("create directory failed: {error}"))?;
                openat2(&parent, *name, flags, Mode::empty(), resolve)
                    .map_err(|error| format!("create directory failed: {error}"))?
            }
            Err(error) => return Err(format!("write failed: {error}")),
        };
        parent = Dir::from(opened);
    }
    let flags = match mode {
        WriteMode::Replace => OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::CLOEXEC,
        WriteMode::CreateNew => OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
    };
    let fd = match openat2(
        &parent,
        *file_name,
        flags,
        Mode::from(0o666),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(fd) => fd,
        Err(error) if mode == WriteMode::CreateNew && error == rustix::io::Errno::EXIST => {
            return Err("write failed: file already exists (not overwritten)".to_owned());
        }
        Err(error) => return Err(format!("write failed: {error}")),
    };
    let mut file = File::from(fd);
    if let Err(error) = file.write_all(content).and_then(|()| file.flush()) {
        // Deliberately NO cleanup unlink: the exclusive create owns the
        // inode, not the directory entry, so a rename/unlink race could make
        // a later removal delete a replacement file somebody else installed.
        // A partial file may remain; the error says so, truthfully.
        return Err(match mode {
            WriteMode::Replace => format!("write failed: {error}"),
            WriteMode::CreateNew => {
                format!("write failed (a partial new file may remain at this path): {error}")
            }
        });
    }
    Ok(())
}

#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
fn secure_dir_write_android_impl(
    dir: &Dir,
    path: &Path,
    content: &[u8],
    mode: WriteMode,
) -> Result<(), String> {
    // Do not use openat2 here: Android app seccomp policies may TRAP it with SIGSYS.
    use rustix::fs::{Mode, OFlags, mkdirat, openat};

    let components: Vec<_> = path
        .components()
        .map(|component| match component {
            Component::Normal(name) => Ok(name),
            _ => Err("write failed: path must contain only normal components".to_owned()),
        })
        .collect::<Result<_, _>>()?;
    let (file_name, parents) = components
        .split_last()
        .ok_or("write failed: path must name a file")?;
    let mut parent = dir
        .try_clone()
        .map_err(|error| format!("write failed: {error}"))?;
    for name in parents {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let opened = match openat(&parent, *name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(error) if error == rustix::io::Errno::NOENT => {
                mkdirat(&parent, *name, Mode::RWXU)
                    .map_err(|error| format!("create directory failed: {error}"))?;
                openat(&parent, *name, flags, Mode::empty())
                    .map_err(|error| format!("create directory failed: {error}"))?
            }
            Err(error) => return Err(format!("write failed: {error}")),
        };
        parent = Dir::from(opened);
    }
    let flags = match mode {
        WriteMode::Replace => OFlags::CREATE | OFlags::TRUNC,
        WriteMode::CreateNew => OFlags::CREATE | OFlags::EXCL,
    };
    let fd = match openat(
        &parent,
        *file_name,
        flags | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from(0o666),
    ) {
        Ok(fd) => fd,
        Err(error) if mode == WriteMode::CreateNew && error == rustix::io::Errno::EXIST => {
            return Err("write failed: file already exists (not overwritten)".to_owned());
        }
        Err(error) => return Err(format!("write failed: {error}")),
    };
    let mut file = File::from(fd);
    file.write_all(content)
        .and_then(|()| file.flush())
        .map_err(|error| format!("write failed: {error}"))
}

#[cfg(target_os = "android")]
fn open_dir_nofollow(base: &Dir, path: &Path) -> rustix::io::Result<Dir> {
    android_open_dir_nofollow_impl(base, path)
}
#[cfg(target_os = "android")]
fn open_regular_file_nofollow(
    base: &Dir,
    path: &Path,
) -> Result<Option<rustix::fd::OwnedFd>, String> {
    android_open_regular_file_nofollow_impl(base, path)
}
#[cfg(target_os = "android")]
fn secure_dir_write(dir: &Dir, path: &Path, content: &[u8], mode: WriteMode) -> Result<(), String> {
    secure_dir_write_android_impl(dir, path, content, mode)
}

#[cfg(windows)]
fn secure_dir_write(dir: &Dir, path: &Path, content: &[u8], mode: WriteMode) -> Result<(), String> {
    // Degraded write for Windows only (openat2 is Linux-only): fall back to
    // cap-std's regular capability-relative open/truncate/write. The
    // BENEATH|NO_SYMLINKS resolution guarantees of the Linux path are lost
    // (tree-internal symlinks are followed but cannot escape the capability
    // root — cap-std resolves components with FollowSymlinks::No and rejects
    // absolute/escaping targets), but `path` is still validated to contain
    // only normal components by the caller's `relative()`/`external()`, and
    // `dir` is the capability root, so the write cannot escape the
    // authorized directory. Other non-Linux platforms (macOS etc.) keep the
    // fail-closed error below — the C plan only covers Windows.
    // Keeps the same signature and error type as the Linux path.
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        dir.create_dir_all(parent)
            .map_err(|error| format!("create directory failed: {error}"))?;
    }
    let mut options = OpenOptions::new();
    options.write(true);
    match mode {
        WriteMode::Replace => {
            options.create(true).truncate(true);
        }
        WriteMode::CreateNew => {
            options.create_new(true);
        }
    }
    let mut file = match dir.open_with(path, &options) {
        Ok(file) => file,
        Err(error)
            if mode == WriteMode::CreateNew
                && error.kind() == std::io::ErrorKind::AlreadyExists =>
        {
            return Err("write failed: file already exists (not overwritten)".to_owned());
        }
        Err(error) => return Err(format!("write failed: {error}")),
    };
    if let Err(error) = file.write_all(content).and_then(|()| file.flush()) {
        // Same no-cleanup rule as the Linux path: an unlink could delete a
        // replacement installed after our exclusive create. A partial file
        // may remain, and the error says so.
        return Err(match mode {
            WriteMode::Replace => format!("write failed: {error}"),
            WriteMode::CreateNew => {
                format!("write failed (a partial new file may remain at this path): {error}")
            }
        });
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
fn secure_dir_write(
    _dir: &Dir,
    _path: &Path,
    _content: &[u8],
    _mode: WriteMode,
) -> Result<(), String> {
    // Other non-Linux platforms (macOS, BSD, …) keep the original
    // fail-closed behavior: secure directory writes require Linux's
    // openat2. The C plan deliberately covers Windows only.
    Err("write failed: secure directory writes require Linux".into())
}

#[cfg(test)]
mod tests;

/// Canonicalize `path`, falling back to "canonicalize the deepest existing
/// ancestor and re-join the rest" for a path that does not exist yet. Both
/// sides of a comparison then agree on symlinked ancestors without creating
/// anything — which is what catches a not-yet-created protected file reached
/// through a symlinked capability source.
///
/// A DANGLING symlink is followed explicitly (`read_link` + re-resolve): its
/// identity is the missing target, not the link's own name, so pointing
/// `models.toml` at a not-yet-created file cannot hide a write behind the link
/// name. An identity that cannot be established at all (a symlink loop, an
/// unreadable link) is an ERROR, and callers refuse the operation.
///
/// A path that is already canonical enough for the caller (e.g. one that does
/// not exist at all) has nothing to resolve and is returned as-is.
pub(crate) fn canonical_deepest(path: &Path) -> PathBuf {
    match canonical_deepest_checked(path) {
        Ok(path) => path,
        // Callers that only format a path (the sandbox plan) keep the
        // un-resolved name; the authorization checks below use the fallible
        // form and refuse.
        Err(_) => path.to_path_buf(),
    }
}

/// [`canonical_deepest`] with the "cannot establish identity" case reported:
/// `Err` for a symlink loop or an unreadable link target.
pub(crate) fn canonical_deepest_checked(path: &Path) -> Result<PathBuf, String> {
    // Resolve dangling links first: `canonicalize` fails on them, and the
    // link's own name is not its identity.
    let mut current = path.to_path_buf();
    for _ in 0..32 {
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target = std::fs::read_link(&current).map_err(|error| {
                    format!("cannot read symlink {}: {error}", current.display())
                })?;
                let target = if target.is_absolute() {
                    target
                } else {
                    current
                        .parent()
                        .map(|parent| parent.join(&target))
                        .unwrap_or(target)
                };
                current = target;
                // Keep following through the deepest EXISTING ancestor below.
                if std::fs::symlink_metadata(&current).is_ok() {
                    continue;
                }
                break;
            }
            Ok(_) => break,
            // Absent, or a FILE on the way (ENOTDIR): nothing to follow. The
            // deepest-existing-ancestor walk below still produces a usable
            // comparison path.
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                break;
            }
            Err(error) => {
                return Err(format!("cannot inspect {}: {error}", current.display()));
            }
        }
    }
    if let Ok(canonical) = crate::canonicalize_path(&current) {
        return Ok(canonical);
    }
    let mut existing = current.as_path();
    let mut suffix: Vec<&std::ffi::OsStr> = Vec::new();
    while let Some(parent) = existing.parent() {
        let Some(name) = existing.file_name() else {
            break;
        };
        suffix.push(name);
        match crate::canonicalize_path(parent) {
            Ok(canonical) => {
                let mut result = canonical;
                for part in suffix.iter().rev() {
                    result.push(part);
                }
                return Ok(result);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            // A loop or an unreadable component: the identity is unknown, and
            // the caller must refuse rather than authorize the write.
            Err(error) => return Err(format!("cannot resolve {}: {error}", parent.display())),
        }
        existing = parent;
    }
    Ok(current)
}

fn models_write_message() -> String {
    "models.toml is the model panel's file; edit it from the user side (the web UI or an editor) instead of the agent's file tools".to_owned()
}

/// Whether two paths name the same file. Lexical equality always counts (a
/// not-yet-created path is protected), and a resolved match counts too.
///
/// `None` means "the identity of one side cannot be established" (a symlink
/// loop, an unreadable link): the caller must then REFUSE the operation —
/// authorizing a write whose target we cannot name is exactly the mistake this
/// guard exists to prevent.
fn same_file(left: &Path, right: &Path) -> Option<bool> {
    if left == right {
        return Some(true);
    }
    let left = canonical_deepest_checked(left).ok()?;
    let right = canonical_deepest_checked(right).ok()?;
    Some(left == right)
}

/// True when the target may be the protected file OR its identity is unknown:
/// the fail-closed form used by the write guards.
fn protected_match(left: &Path, right: &Path) -> bool {
    !matches!(same_file(left, right), Some(false))
}
