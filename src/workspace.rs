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
    /// The main checkout `R` this worktree belongs to, read-only for the
    /// bash sandbox only. `Some` only when `R` is exactly the caller's own
    /// workspace root and the admin `gitdir` back-pointer names this
    /// worktree's `.git`; the directory fd is the caller's retained
    /// capability, never re-opened from `.git` or a pathname.
    pub(crate) main_checkout: Option<MainCheckout>,
    /// A positively identified main checkout (the admin back-pointer names
    /// this worktree's `.git` and `R/.git` is the caller's own root) that is
    /// NOT releasable: `(checkout path, cause)`. The `.git` metadata
    /// protection is still retained, but no view is released — and the bash
    /// sandbox fails closed on this instead of silently leaving the caller's
    /// own tree (its `.e-agent` included) exposed through a base mount.
    pub(crate) main_checkout_blocked: Option<(PathBuf, String)>,
}

/// The read-only main-checkout view released to a linked worktree's bash
/// sandbox. `dir` is the caller's already-held workspace capability.
#[derive(Clone, Debug)]
pub(crate) struct MainCheckout {
    pub(crate) path: PathBuf,
    pub(crate) dir: Arc<Dir>,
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
            let main_checkout = authorized_main_checkout(caller, &self, main_git, &admin)?;
            let (main_checkout, main_checkout_blocked) = match main_checkout {
                MainCheckoutRelease::Nothing => (None, None),
                MainCheckoutRelease::View(main) => (Some(main), None),
                MainCheckoutRelease::Blocked(path, reason) => (None, Some((path, reason))),
            };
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
                main_checkout,
                main_checkout_blocked,
            });
            Ok(self)
        }
    }
}

/// Outcome of the main-checkout authorization: a view to release, nothing to
/// release, or a positively identified checkout the sandbox must refuse.
#[cfg(any(target_os = "linux", target_os = "android"))]
enum MainCheckoutRelease {
    /// Not a real linked worktree, or not the caller's own checkout.
    Nothing,
    /// The caller's own checkout, descriptor-retained.
    View(MainCheckout),
    /// The caller's own checkout, identified but not releasable: why.
    Blocked(PathBuf, String),
}

/// Retain the main checkout a linked worktree belongs to, or fail closed.
///
/// The `.git` / `worktrees` / `<name>` pointer shape already says this is a
/// worktree of the caller's own repository; the admin `gitdir` back-pointer
/// must still name THIS worktree's `.git`, and without it nothing is
/// released. The released directory must be exactly the caller's own
/// workspace root; anything else leaves `main_checkout` empty (the `.git`
/// metadata protection still applies), and a checkout that would stay
/// visible through a base mount is recorded as blocked so the sandbox fails
/// closed. The directory fd is the caller's retained capability, not a new
/// pathname open.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn authorized_main_checkout(
    caller: &Workspace,
    child: &Workspace,
    main_git: &Path,
    admin: &Dir,
) -> Result<MainCheckoutRelease, String> {
    let backpointer = read_admin_gitdir(admin)?;
    // An unsafe checkout (/, /home, HOME, at/under a base mount or /tmp) is
    // not releasable: keep the metadata protection, grant no view, and
    // record why so the sandbox refuses instead of leaving the caller's own
    // tree exposed through that base mount. This is decided from the pointer
    // SHAPE, not from the back-pointer: a real-looking admin directory that
    // merely lacks `gitdir` must not degrade into "nothing to release" — for
    // the release candidate (`main_git == caller.root()/.git`) only.
    let unreleasable = main_checkout_allowed(caller.root()).err();
    // The release candidate is exactly the caller's own checkout. An admin
    // directory authorized through some OTHER root must never speak for an
    // unrelated caller root, so every decision below is gated on this.
    let release_candidate = main_git == caller.root.join(".git");
    let Some(backpointer) = backpointer else {
        // Not a real linked worktree. Keep the retained metadata for `.git`
        // protection but release nothing. Only the release candidate itself
        // can be recorded as blocked: an unsafe caller root reached through a
        // foreign admin directory has nothing to release, so it must not
        // disable sandbox commands for a root this pointer never named.
        return Ok(match unreleasable {
            Some(reason) if release_candidate => {
                MainCheckoutRelease::Blocked(caller.root().to_path_buf(), reason)
            }
            _ => MainCheckoutRelease::Nothing,
        });
    };
    if backpointer != child.root.join(".git") {
        return Err("linked worktree admin gitdir does not point back at this workspace".into());
    }
    if !release_candidate {
        return Ok(MainCheckoutRelease::Nothing);
    }
    if let Some(reason) = unreleasable {
        return Ok(MainCheckoutRelease::Blocked(
            caller.root().to_path_buf(),
            reason,
        ));
    }
    let canonical = std::fs::canonicalize(caller.root()).map_err(|error| {
        format!(
            "fail closed: cannot canonicalize the linked-worktree main checkout {}: {error}",
            caller.root().display()
        )
    })?;
    if canonical != caller.root() {
        return Err(format!(
            "fail closed: linked-worktree main checkout {} is not a canonical directory",
            caller.root().display()
        ));
    }
    let dir = caller.dir.try_clone().map_err(|error| {
        format!(
            "fail closed: cannot retain the linked-worktree main checkout {}: {error}",
            caller.root().display()
        )
    })?;
    Ok(MainCheckoutRelease::View(MainCheckout {
        path: caller.root().to_path_buf(),
        dir: Arc::new(dir),
    }))
}

/// True for an absolute path with only normal components: the shared path
/// rule for Git metadata pointers and user-authorized `[memory]` paths.
/// It neither reads nor opens `path`.
pub(crate) fn is_absolute_normal_path(path: &Path) -> bool {
    path.is_absolute()
        && !path.as_os_str().is_empty()
        && path.components().all(|part| {
            matches!(
                part,
                Component::RootDir | Component::Prefix(_) | Component::Normal(_)
            )
        })
}

/// Validate an absolute path with only normal components.
fn parse_absolute_path(text: &str) -> Option<PathBuf> {
    let target = text.trim();
    is_absolute_normal_path(Path::new(target)).then(|| PathBuf::from(target))
}

/// Validate a worktree admin `gitdir` back-pointer: an absolute path whose
/// final component is `.git` (the worktree's own `.git` file).
fn parse_admin_gitdir_path(text: &str) -> Option<PathBuf> {
    let target = parse_absolute_path(text)?;
    (target.file_name() == Some(std::ffi::OsStr::new(".git"))).then_some(target)
}

/// The admin `gitdir` file (written by Git inside
/// `<main>/.git/worktrees/<name>/`) names the worktree's `.git` path.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn read_admin_gitdir(admin: &Dir) -> Result<Option<PathBuf>, String> {
    let Some(fd) = open_regular_file_nofollow(admin, Path::new("gitdir"))
        .map_err(|error| format!("linked worktree admin gitdir is unauthorized: {error}"))?
    else {
        return Ok(None);
    };
    let mut file = File::from(fd);
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| format!("cannot read linked worktree admin gitdir: {error}"))?;
    let Some(target) = parse_admin_gitdir_path(&text) else {
        return Err("linked worktree admin gitdir is malformed".into());
    };
    Ok(Some(target))
}

/// Reject a main checkout whose read-only mount would shadow the sandbox's
/// fixed base mounts or the user's home directory. `/`, `/home`, and HOME
/// itself or an ancestor of HOME are never releasable. `Err` carries the
/// short cause; the caller words the fail-closed diagnosis.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn main_checkout_allowed(path: &Path) -> Result<(), String> {
    let home = std::env::var_os("HOME").map(|home| {
        let home = PathBuf::from(home);
        std::fs::canonicalize(&home).unwrap_or(home)
    });
    if path == Path::new("/")
        || path == Path::new("/home")
        || home
            .as_deref()
            .is_some_and(|home| home == path || home.starts_with(path))
    {
        return Err("it is or contains the user's home directory".into());
    }
    // The base system mounts are installed before every policy mount. A
    // checkout at/under a read-only base tree stays visible through that
    // base mount (so its `.e-agent` could not be masked), and one at/under
    // `/tmp` stays visible through the deliberate host-tmp bind. `/home`
    // itself would re-import the host home tree over the sandbox tmpfs;
    // checkouts *under* /home are safe because that tmpfs replaces it.
    for base in [
        "/dev", "/proc", "/usr", "/bin", "/lib", "/lib64", "/etc", "/tmp", "/run",
    ] {
        if path.starts_with(base) || Path::new(base).starts_with(path) {
            return Err(format!("it overlaps the base mount {base}"));
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Project identity and read-only memory summary reading
// ----------------------------------------------------------------------

/// Upper bound for a `.git`, worktree `gitdir` or `commondir` metadata file.
const GIT_METADATA_LIMIT: u64 = 4096;

/// A project logical identity: the partition read-only project memory uses.
///
/// Every standard linked worktree of one Git repository resolves to the same
/// [`ProjectIdentity::Git`] (its canonical Git common directory), while a
/// workspace without a verified checkout resolves to its canonical root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProjectIdentity {
    /// A Git checkout: the canonical common directory shared by the main
    /// checkout and every linked worktree.
    Git { common_dir: PathBuf },
    /// A workspace with no verified Git checkout at its root.
    Workspace { root: PathBuf },
}

/// Resolve the project identity of `root`, or `None` when `root` cannot be
/// canonicalized. Only a `.git` entry at `root` is considered (no ancestor
/// search): a real `.git` directory with the standard layout is the common
/// directory, and a `.git` file counts only for a verified linked worktree
/// whose admin `gitdir` back-pointer names this root's `.git` and whose
/// required `commondir` resolves back to its admin directory. Anything else
/// (copied/stale/malformed pointers, symlinks, other layouts) stays isolated.
pub(crate) fn project_identity(root: &Path) -> Option<ProjectIdentity> {
    let root = crate::strip_verbatim_prefix(&std::fs::canonicalize(root).ok()?);
    Some(match git_common_dir(&root) {
        Some(common_dir) => ProjectIdentity::Git { common_dir },
        None => ProjectIdentity::Workspace { root },
    })
}

fn git_common_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    let metadata = std::fs::symlink_metadata(&dot_git).ok()?;
    if metadata.file_type().is_dir() {
        let canonical = crate::strip_verbatim_prefix(&std::fs::canonicalize(&dot_git).ok()?);
        return is_git_dir(&canonical).then_some(canonical);
    }
    // Symlinks, FIFOs (a forged `.git` must never block resolution) and
    // devices are not a verified checkout.
    if !metadata.file_type().is_file() {
        return None;
    }
    let pointer = read_bounded_text(&dot_git, GIT_METADATA_LIMIT)?;
    let target = parse_gitdir_pointer(&pointer)?;
    let target = crate::strip_verbatim_prefix(&std::fs::canonicalize(target).ok()?);
    let name = target.file_name()?;
    // A linked worktree's per-worktree admin directory lives at
    // `<common>/worktrees/<name>`.
    if target.parent()?.file_name() != Some(std::ffi::OsStr::new("worktrees")) {
        return None;
    }
    // The admin `gitdir` must name THIS workspace's `.git`: a pointer copied
    // from a real worktree cannot attach an unrelated directory.
    let backpointer = read_bounded_text(&target.join("gitdir"), GIT_METADATA_LIMIT)?;
    let backpointer = parse_admin_gitdir_path(&backpointer)?;
    let backpointer = crate::strip_verbatim_prefix(&std::fs::canonicalize(backpointer).ok()?);
    let dot_git = crate::strip_verbatim_prefix(&std::fs::canonicalize(&dot_git).ok()?);
    if backpointer != dot_git {
        return None;
    }
    // `commondir` is required: guessing from the admin directory's
    // grandparent when it is missing/unreadable/non-regular would let
    // unverifiable metadata share a repository.
    let text = read_bounded_text(&target.join("commondir"), GIT_METADATA_LIMIT)?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let path = Path::new(text);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        target.join(path)
    };
    let common = crate::strip_verbatim_prefix(&std::fs::canonicalize(path).ok()?);
    // The admin must actually live under the common directory it claims.
    if !is_git_dir(&common) || common.join("worktrees").join(name) != target {
        return None;
    }
    Some(common)
}

/// The standard Git directory layout: a valid `HEAD`, an `objects` directory
/// and a `refs` directory.
fn is_git_dir(path: &Path) -> bool {
    path.join("HEAD").is_file() && path.join("objects").is_dir() && path.join("refs").is_dir()
}

/// Parse a `.git` file's `gitdir: <absolute path>` pointer.
fn parse_gitdir_pointer(text: &str) -> Option<PathBuf> {
    parse_absolute_path(
        text.strip_prefix("gitdir: ")
            .or_else(|| text.strip_prefix("gitdir:"))?,
    )
}

/// Read a regular file of at most `limit` bytes without blocking or following
/// symlinks. Missing, unreadable, non-regular, oversized and non-UTF-8 files
/// return `None`, and the contents are never logged. Shared by Git metadata
/// verification and the user-authorized read-only memory summaries.
pub(crate) fn read_bounded_text(path: &Path, limit: u64) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > limit {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    let file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > limit {
        return None;
    }
    let mut limited = file.take(limit.saturating_add(1));
    let mut bytes = Vec::new();
    limited.read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Run `git <args>` in `dir`, failing the test loudly: the fixtures below
/// prove the accept path against a REAL repository shape, not hand-made
/// directories.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
pub(crate) fn git_ok(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must be installed for this linked-worktree test");
    assert!(
        output.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Test-only fixture shared by the workspace-identity and config memory
/// tests: a REAL repository plus one REAL linked worktree inside `temp`.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
pub(crate) fn git_repo_with_linked_worktree(temp: &Path) -> (PathBuf, PathBuf) {
    let main = temp.join("repo");
    let linked = temp.join("linked");
    std::fs::create_dir_all(&main).unwrap();
    git_ok(&main, &["init", "-q"]);
    git_ok(&main, &["config", "user.email", "test@example.invalid"]);
    git_ok(&main, &["config", "user.name", "test"]);
    std::fs::write(main.join("tracked"), "base\n").unwrap();
    git_ok(&main, &["add", "tracked"]);
    git_ok(&main, &["commit", "-qm", "base"]);
    git_ok(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            linked.to_str().unwrap(),
            "-b",
            "feature",
        ],
    );
    (main, linked)
}

impl Workspace {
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
    pub fn remove_file(&self, input: &str) -> Result<(), String> {
        match self.resolve_path(input, true)? {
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
        match self.resolve_path(input, true)? {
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
