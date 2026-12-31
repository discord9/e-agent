use super::*;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::{
    ffi::OsStrExt,
    io::{AsFd, AsRawFd},
};
// `std::process::Command::pre_exec` (CommandExt) is only used by the
// test-only `plan_spawn`; tokio's `Command` has an inherent `pre_exec`.
#[cfg(all(unix, test))]
use std::os::unix::process::CommandExt;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::agent::{AgentEvent, CancellationSource};

use super::background::{BackgroundTasks, ExitSlot, OutputSlot, TaskExit, TaskSpool};

/// A bash tool bound to a shared background-task registry.
/// `protect_git`: on non-Windows, `<workspace>/.git` is bound read-only for
/// subagents/fixers. It comes from the role's frontmatter (default true; a
/// role declares `protect_git = false` to opt out). The Windows write-sandbox
/// MVP rejects this mode.
/// `timeout`: foreground residence threshold; a command still running after
/// it is adopted into the background. `None` means no threshold (run to
/// completion). Callers resolve it from config (`[bash]`), defaulting to 30s.
/// Sandboxed Windows retains kill-on-timeout instead of adopting.
/// `sandbox` is the shared policy cell (read per dispatch); `read_only`
/// narrows it and fails closed without a policy.
pub fn bash_tool(
    workspace: Workspace,
    background: BackgroundTasks,
    sandbox: crate::config::SandboxPolicy,
    protect_git: bool,
    read_only: bool,
    timeout: Option<Duration>,
    self_session_id: Option<String>,
) -> Result<Box<dyn Tool>, String> {
    let shell = Shell::detect()?;
    Ok(Box::new(Bash {
        workspace,
        timeout,
        background,
        sender: None,
        sandbox,
        read_only,
        protect_git,
        shell,
        // 发起者会话：subagent 传自己的 session id（None = 主会话/未知）。
        // 后台 bash 任务记到共享 registry 时带它，任务面板才能显示真正的
        // 发起者而非 registry 所属会话。
        owner_session: self_session_id,
    }))
}

/// Optional bash task title is trimmed and whitespace-normalized to one line.
/// A blank title falls back to the command-derived task label.
fn optional_background_title(arguments: &Value) -> Result<Option<String>, String> {
    let Some(value) = arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?
        .get("title")
    else {
        return Ok(None);
    };
    let title = value.as_str().ok_or("`title` must be a string")?.trim();
    Ok((!title.is_empty()).then(|| title.split_whitespace().collect::<Vec<_>>().join(" ")))
}

pub(super) struct Bash {
    pub(super) workspace: Workspace,
    /// Foreground residence threshold; `None` = no threshold (runs until done).
    /// Sandboxed Windows ignores adoption and keeps killing at this deadline.
    pub(super) timeout: Option<Duration>,
    pub(super) background: BackgroundTasks,
    /// Completion delivery belongs to this bash facade's Agent, not the
    /// shared registry. Spawned tasks retain this origin sender.
    pub(super) sender: Option<tokio::sync::mpsc::UnboundedSender<AgentEvent>>,
    /// Shared `[sandbox]` cell (read per dispatch); `read_only` narrows it.
    pub(super) sandbox: crate::config::SandboxPolicy,
    pub(super) read_only: bool,
    /// On non-Windows, bind `<workspace>/.git` read-only when sandboxed.
    /// Resolved from the role's frontmatter `protect_git` (default true).
    /// The Windows write-sandbox MVP rejects this mode before side effects.
    pub(super) protect_git: bool,
    /// Resolved platform shell (pwsh on Windows, bash elsewhere).
    pub(super) shell: Shell,
    /// 发起者会话 id（subagent 为它自己的 session id，主会话为 None）：
    /// 后台 bash 任务在共享 registry 里用它标注发起者。
    pub(super) owner_session: Option<String>,
}

impl Bash {
    /// The policy THIS dispatch runs under: one snapshot, narrowed for a
    /// read-only facade. `Err` is read-only fail-closed: there is no policy to
    /// narrow, and an unsandboxed shell would defeat the role.
    fn dispatch_policy(&self) -> Result<Option<crate::config::Sandbox>, String> {
        let live = self.sandbox.snapshot();
        if !self.read_only {
            return Ok(live);
        }
        match live {
            Some(policy) => Ok(Some(super::read_only_sandbox(&policy))),
            None => Err(
                "no shell: this read-only session runs commands only inside an enabled \
                 [sandbox] policy, and the live [sandbox] policy is currently disabled. The \
                 command was not run; re-enable the sandbox (or use a writable session) \
                 instead of expecting an unsandboxed shell."
                    .into(),
            ),
        }
    }
}

/// Test hooks for the live-policy dispatch tests (`src/tools_tests.rs`).
#[cfg(all(test, unix))]
impl Bash {
    /// The bwrap argv this facade would spawn for `command` right now. No
    /// process is created: the descriptor-pinned plan is dropped (closing its
    /// fds) on return, so the assertion sees exactly the mounts/network flags
    /// the next dispatch would use.
    pub(super) fn dispatch_args(&self, command: &str) -> Result<Option<Vec<String>>, String> {
        let Some(policy) = self.dispatch_policy()? else {
            return Ok(None);
        };
        let (cmd, _plan) = wrap_bash_command(
            &self.shell,
            &self.workspace,
            command,
            self.protect_git,
            &policy,
        )?;
        Ok(Some(
            cmd.as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
        ))
    }
}

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        #[cfg(windows)]
        let mut description = "Run a shell command with the workspace as its current directory. Decision rule: for async commands, prefer `background: true` without `detached`; if unsure, use `background: true` without `detached`. Without the Windows write sandbox, the command retains ambient host filesystem access; file-tool capabilities are an independent boundary.".to_owned();
        #[cfg(not(windows))]
        let mut description = "Run a shell command with the workspace as its current directory. Decision rule: for async commands, prefer `background: true` without `detached`; if unsure, use `background: true` without `detached`. Without bubblewrap, the command retains ambient host filesystem access; file-tool capabilities are an independent boundary.".to_owned();
        // Tell the model which shell syntax to use (pwsh on Windows, bash
        // elsewhere).
        description.push_str(self.shell.syntax_hint);
        // Rebuilt whenever the tool list is assembled for a turn, from the
        // policy of that moment (a reload can lag by up to one turn).
        let policy = self.dispatch_policy();
        if let Ok(Some(sandbox)) = &policy {
            #[cfg(windows)]
            {
                let ws_mode = if sandbox.workspace_writable {
                    "an allowed write root"
                } else {
                    "not an allowed write root"
                };
                description.push_str(&format!(
                    " The command runs with a Windows restricted primary token. The workspace is {ws_mode}. This is write restriction, not read isolation, and it provides no network isolation; paths already writable through Everyone or the current logon SID, including some public locations, may remain writable. TEMP/TMP, HOME, and toolchain or engine caches are not allowed by default: add every required location to writable_paths explicitly."
                ));
                if !sandbox.writable_paths.is_empty() {
                    description.push_str(&format!(
                        " Explicit extra writable paths: {}.",
                        sandbox.writable_paths.join(", ")
                    ));
                }
                if self.protect_git {
                    description.push_str(" Windows write-sandbox MVP cannot enforce .git protection: shell commands fail closed with guidance to set `protect_git = false` in the role frontmatter (or disable the sandbox).");
                }
            }
            #[cfg(not(windows))]
            {
                let ws_mode = if sandbox.workspace_writable {
                    "writable"
                } else {
                    "read-only"
                };
                description.push_str(&format!(
                    " The command runs inside a bubblewrap sandbox: the workspace is {ws_mode}, \
                 system dirs (/usr, /bin, /lib, /etc) are read-only, and most of $HOME is \
                 hidden behind a fresh tmpfs. Files that are not mounted — e.g. ~/.ssh or \
                 ~/.gitconfig — fail with \"No such file or directory\"; that means they are \
                 OUTSIDE the sandbox, not that they don't exist on the host. Do not try to \
                 create such files; if a needed path errors this way, tell the user it is \
                 outside the sandbox.",
                ));
                if !sandbox.network {
                    description.push_str(" The network is disabled (no DNS, no connections).");
                }
                if !sandbox.writable_paths.is_empty() {
                    description.push_str(&format!(
                        " Extra writable paths: {}.",
                        sandbox.writable_paths.join(", ")
                    ));
                }
                if !sandbox.readable_paths.is_empty() {
                    description.push_str(&format!(
                        " Extra read-only paths: {}.",
                        sandbox.readable_paths.join(", ")
                    ));
                }
                if sandbox.gpu {
                    description.push_str(
                        " The host GPU is exposed (`[sandbox] gpu = true`): the AMD device \
                     nodes plus the ROCm sysfs topology, so rocminfo and HIP/PyTorch can use \
                     the GPU.",
                    );
                }
                description.push_str(
                " These bash mounts follow the live `[sandbox]` policy; read_file/write_file/edit_file keep the readable roots the session was built with.",
            );
                description.push_str(
                " For a linked-worktree subagent delegated from the same repository's main checkout, that main checkout is mounted read-only (absolute path and relative traversal), but its `.e-agent` state directory is an empty read-only tmpfs: only the skeleton path to this workspace is visible. Starting directly in a worktree mounts no main checkout, and the file tools do not see the main checkout.",
            );
                if self.protect_git {
                    description.push_str(
                        " The workspace `.git` metadata (directory or linked-worktree pointer) \
                     is bound read-only to prevent accidental corruption by fixer subagents.",
                    );
                }
            }
        }
        if policy.is_err() {
            description.push_str(
                " The `[sandbox]` policy is currently disabled, so this read-only session's \
                 commands fail closed (no unsandboxed shell); no command runs until the sandbox \
                 is enabled again.",
            );
        }
        ToolSpec {
            name: self.shell.tool_name.into(),
            description,
            parameters: json!({
                "type": "object",
                "properties": {
                    "background": {"type": "boolean", "description": "default for async builds, tests, downloads, translations, scripts, and long computations expected to finish; runs without blocking. Do NOT poll, sleep, or wait for it: the completion is delivered automatically as a BackgroundCompletionNotice injected into this conversation when the task finishes, so continue other work or end your turn and react when it arrives"},
                    "detached": {"type": "boolean", "description": "RARE: ONLY for intentionally persistent daemon, service, or watcher processes. Requires background:true; completion is never delivered and this does not keep the session alive. NEVER use for builds/tests/downloads/translations/scripts or any command whose result/output the agent needs"},
                    "title": {"type": "string", "description": "optional background task title; whitespace is normalized to one line, and blank titles fall back to the command label"},
                    "command": {"type": "string", "description": "shell command"}
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, arguments: Value) -> Result<ToolOutput, String> {
        let command = required_string(&arguments, "command")?;
        let background = optional_bool(&arguments, "background")?;
        let detached = optional_bool(&arguments, "detached")?;
        let title = optional_background_title(&arguments)?;
        if detached && !background {
            return Err(
                "`detached` requires `background: true`: a detached command runs without \
                 blocking and never delivers a completion"
                    .into(),
            );
        }
        let policy = self.dispatch_policy()?;
        if background {
            if detached {
                // Daemon / long-lived service / watcher: runs in the shared
                // registry (task panel stays visible) but never delivers a
                // completion and never blocks this session from finishing.
                // Runs under THIS facade's sandbox, like any background
                // command.
                return self
                    .background
                    .start_detached(
                        self.workspace.clone(),
                        command.to_owned(),
                        title,
                        self.protect_git,
                        policy.clone(),
                        self.owner_session.clone(),
                    )
                    .map(ToolOutput::text);
            }
            // Background commands run under THIS facade's sandbox (possibly a
            // read-only role's narrowed policy), never the shared registry's
            // wider one.
            return self
                .background
                .start_with_sender(
                    self.workspace.clone(),
                    command.to_owned(),
                    self.protect_git,
                    self.sender.clone(),
                    policy.clone(),
                    self.owner_session.clone(),
                    title,
                )
                .map(|receipt| {
                    // The receipt is all the model needs here: the do-not-wait
                    // guidance is delivered by the runner as a separate
                    // user-shaped Notice on the next provider request, so a
                    // background task is not followed by sleep/poll busywork.
                    // An inbox receipt also says how to find the report.
                    ToolOutput {
                        content: receipt,
                        images: Vec::new(),
                        background_started: true,
                    }
                });
        }
        let threshold = self.timeout;
        #[cfg(windows)]
        if policy.is_some() {
            return run_bash(
                &self.shell,
                &self.workspace,
                command,
                self.timeout,
                self.protect_git,
                None,
                None,
                None,
                policy.as_ref(),
                None,
            )
            .await
            .map(ToolOutput::text);
        }
        match self
            .background
            .run_foreground_or_adopt(
                self.workspace.clone(),
                command.to_owned(),
                self.protect_git,
                self.sender.clone(),
                policy,
                self.owner_session.clone(),
                title,
                threshold,
                self.shell.clone(),
            )
            .await?
        {
            super::background::ForegroundOutcome::Done(result) => result.map(ToolOutput::text),
            super::background::ForegroundOutcome::Adopted(receipt) => {
                let seconds = threshold.map(|value| value.as_secs()).unwrap_or_default();
                Ok(ToolOutput {
                    content: format!(
                        "{receipt}\nThe command exceeded the {seconds}s foreground threshold and is now running in the background."
                    ),
                    images: Vec::new(),
                    background_started: true,
                })
            }
        }
    }

    fn set_event_sender(&mut self, sender: tokio::sync::mpsc::UnboundedSender<AgentEvent>) {
        self.sender = Some(sender);
    }

    fn has_event_sender(&self) -> bool {
        self.sender.is_some()
    }
}

#[cfg(unix)]
struct ProcessGroupGuard {
    process_group: Option<rustix::process::Pid>,
}

#[cfg(unix)]
impl ProcessGroupGuard {
    fn armed(process_group: rustix::process::Pid) -> Self {
        Self {
            process_group: Some(process_group),
        }
    }

    fn disarm(&mut self) {
        self.process_group = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(process_group) = self.process_group {
            let _ =
                rustix::process::kill_process_group(process_group, rustix::process::Signal::KILL);
        }
    }
}

/// Windows degradation for process-tree kill: Windows has no POSIX process
/// groups, so this guard terminates the top-level shell process only. Child
/// processes spawned by the shell are NOT killed — a full Job Object based
/// tree-kill is a later milestone. When the top-level bash dies, its
/// children typically observe EOF on the shared stdout/stderr pipes, which
/// is usually enough for interactive shells to exit.
#[cfg(windows)]
struct ProcessGroupGuard {
    handle: Option<windows_sys::Win32::Foundation::HANDLE>,
}

// Windows HANDLEs are plain values: CloseHandle/TerminateProcess are
// documented as callable from any thread, so the guard is Send even though
// HANDLE is `*mut c_void` under the hood. Required because the guard lives
// across awaits inside a `Send + 'static` background future.
#[cfg(windows)]
unsafe impl Send for ProcessGroupGuard {}

#[cfg(windows)]
impl ProcessGroupGuard {
    fn armed(pid: u32) -> Self {
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE};
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        Self {
            handle: (!handle.is_null()).then_some(handle),
        }
    }

    fn disarm(&mut self) {
        if let Some(handle) = self.handle.take() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(handle);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Threading::TerminateProcess;
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = TerminateProcess(handle, 1);
                windows_sys::Win32::Foundation::CloseHandle(handle);
            }
        }
    }
}

/// The shell backend: everything platform-specific about the shell tool is
/// concentrated here — the wire name the model sees, the executable to
/// spawn, the invocation arguments, and the syntax hint in the tool
/// description. Platform differences live in exactly one place.
#[derive(Debug, Clone)]
pub(super) struct Shell {
    /// Tool name exposed to the model: `pwsh` on Windows so the model picks
    /// PowerShell syntax, `bash` everywhere else.
    pub(super) tool_name: &'static str,
    pub(super) executable: String,
    invoke_args: Vec<String>,
    /// Sentence appended to the tool description telling the model which
    /// shell syntax to use.
    syntax_hint: &'static str,
}

impl Shell {
    #[cfg(windows)]
    pub(super) fn detect() -> Result<Self, String> {
        // Prefer PowerShell (native, no Git install needed), fall back to
        // Windows PowerShell, then Git Bash.
        let executable = ["pwsh.exe", "powershell.exe"]
            .into_iter()
            .find_map(which_on_path)
            .or_else(|| which_on_path("bash.exe"))
            .or_else(|| {
                [r"C:\Program Files\Git\bin\bash.exe", r"C:\Program Files\Git\usr\bin\bash.exe"]
                    .into_iter()
                    .find(|p| std::path::Path::new(p).is_file())
                    .map(str::to_owned)
            })
            .ok_or_else(|| {
                "no shell found: install PowerShell 7 (pwsh) or Git Bash — put pwsh.exe/powershell.exe/bash.exe on PATH".to_owned()
            })?;
        let (tool_name, invoke_args, syntax_hint) = if executable.ends_with("bash.exe") {
            (
                "pwsh", // keep the wire name stable; bash is the fallback shell
                vec!["-lc".to_owned()],
                " The current shell is bash (Git Bash fallback): use POSIX/bash syntax.",
            )
        } else {
            (
                "pwsh",
                vec!["-NoProfile".to_owned(), "-Command".to_owned()],
                " The current shell is PowerShell (pwsh): use PowerShell syntax (Get-ChildItem, Get-Content, $env:VAR, etc.), not bash syntax.",
            )
        };
        Ok(Self {
            tool_name,
            executable,
            invoke_args,
            syntax_hint,
        })
    }

    #[cfg(not(windows))]
    pub(super) fn detect() -> Result<Self, String> {
        Ok(Self {
            tool_name: "bash",
            executable: "/bin/bash".into(),
            invoke_args: vec!["-lc".into()],
            syntax_hint: " The current shell is bash: use POSIX/bash syntax.",
        })
    }

    /// Full command-line arguments for a user command: invocation args +
    /// the command itself.
    pub(super) fn command_args(&self, command: &str) -> Vec<String> {
        let mut args = self.invoke_args.clone();
        args.push(command.to_owned());
        args
    }
}

/// Search `PATH` for an executable by name; returns its full path.
#[cfg(windows)]
fn which_on_path(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

/// True when `path` is a regular file with at least one execute bit.
#[cfg(unix)]
pub(super) fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_file()
        && std::fs::metadata(path)
            .map(|meta| meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

/// Non-Unix fallback: `is_file` only (Windows `where`-style semantics).
#[cfg(not(unix))]
pub(super) fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// A descriptor-pinned bwrap invocation plan.
///
/// The policy-parent protection is installed as a projection rebuilt from
/// fds pinned with `openat2(RESOLVE_NO_SYMLINKS)` + `fstat` (regular files
/// and directories only) at plan time. The `fds` must be held by the caller
/// until every spawn that needs them has happened — bash foreground and
/// background, and both run_rust stages — so the fd numbers in `args` stay
/// valid and the pinned inodes survive pathname swaps (no TOCTOU re-bind).
#[cfg(unix)]
pub(super) struct BwrapPlan {
    /// Full bwrap argument vector. `--bind-fd N dest` / `--ro-bind-fd N
    /// dest` entries carry the actual fd numbers of `fds`.
    pub(super) args: Vec<std::ffi::OsString>,
    /// OwnedFds backing the `--bind-fd` numbers. Never read — holding them
    /// is the point: they keep the fd numbers valid and the pinned inodes
    /// alive until the last spawn.
    #[allow(dead_code)]
    pub(super) fds: Vec<rustix::fd::OwnedFd>,
    /// Raw fd numbers the bwrap child must inherit. CLOEXEC is cleared on
    /// exactly these numbers, in the forked child only, via `pre_exec`.
    pub(super) numbers: Vec<i32>,
}

/// Build the bwrap argument vector from the resolved `[sandbox]` policy,
/// shared by bash and the experimental `run_rust` tool. Caller appends the
/// program.
///
/// Security invariants:
/// - The policy parent subtree is excluded from the generic pathname mount
///   loop and instead rebuilt by the projection: `--tmpfs P`, restored
///   top-level ordinary entries (regular files/dirs only, single-component
///   names from the pinned parent fd, byte-exact even for non-UTF-8) and
///   explicit descendants via `--bind-fd`/`--ro-bind-fd`, then
///   `--remount-ro P`. Symlinks, FIFOs, sockets and devices are never
///   projected. The policy file itself is always read-only; a missing one
///   keeps its mount point absent (ENOENT) and the host gains nothing.
/// - No pathname re-bind and no symlink fallback touch the policy parent:
///   every bind at/under it is descriptor-pinned.
/// - A caller-authorized linked-worktree main checkout is bound read-only
///   from the caller-held directory fd, then its `.e-agent` is replaced by
///   an EMPTY tmpfs (created/pinned through that same fd) that is sealed
///   read-only only after the workspace bind. This empty mask replaces the
///   policy projection when P is the startup policy parent. A configured
///   grant whose effective source/destination would expose, shadow, or be
///   hidden by the checkout fails closed instead of silently dropping it.
///   A writable grant at the workspace's own `.git` is rejected, because the
///   final Git overlay would silently narrow it; any other destination at or
///   under the empty mask is filtered and fails the plan closed.
/// - A same-path grant of an ordinary subdirectory INSIDE the workspace
///   (W/vendor -> W/vendor), which the mask case must not leave as a
///   child-controlled pathname bind, is restored descriptor-pinned: the
///   workspace root is opened once (no symlink component) and the remainder is
///   descended with openat2(RESOLVE_NO_SYMLINKS), so the bound inode is proven
///   to lie inside the workspace. An alias shape stays fail-closed, and a
///   replaced component is an explicit plan error, never a silent drop.
/// - Every configured mount — descriptor-pinned or pathname — lives in a single
///   stable target-depth sequence (source-list order at equal depth, the exact
///   workspace bind last). A pinned parent and a deeper child mount therefore
///   keep their own source and mode in both directions; splitting the two
///   kinds would let a pinned parent silently hide (and re-mode) a child.
/// - A positively identified main checkout that is not releasable, and a
///   workspace at or above the `.e-agent` mask, fail the plan closed: the
///   first would otherwise stay exposed through the base mount that made it
///   unreleasable, the second would land on top of the mask.
/// - Construction failures fail closed: an Err is returned and nothing
///   spawns.
#[cfg(unix)]
pub(super) fn build_bwrap_plan(
    workspace: &Workspace,
    sandbox: &crate::config::Sandbox,
    protect_git: bool,
    network: bool,
    chdir: &str,
    scratch_bind: Option<&str>,
) -> Result<BwrapPlan, String> {
    let root = workspace.root();
    let workspace_bind = if sandbox.workspace_writable {
        "--bind"
    } else {
        "--ro-bind"
    };
    let root_str = root.to_string_lossy().into_owned();
    // Extra /home paths must be mounted AFTER the /home tmpfs.
    let mut args: Vec<std::ffi::OsString> = vec![
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--ro-bind".into(),
        "/usr".into(),
        "/usr".into(),
        "--ro-bind".into(),
        "/bin".into(),
        "/bin".into(),
        "--ro-bind".into(),
        "/lib".into(),
        "/lib".into(),
        "--ro-bind".into(),
        "/lib64".into(),
        "/lib64".into(),
        "--ro-bind-try".into(),
        "/etc".into(),
        "/etc".into(),
    ];
    // systemd-resolved stub so symlinked /etc/resolv.conf works.
    if std::path::Path::new("/run/systemd/resolve").exists() {
        args.push("--dir".into());
        args.push("/run/systemd".into());
        args.push("--ro-bind".into());
        args.push("/run/systemd/resolve".into());
        args.push("/run/systemd/resolve".into());
    }
    if let Some(scratch) = scratch_bind {
        // run_rust: the private scratch is the sandbox /tmp, deleted afterwards.
        args.extend(["--bind".into(), scratch.into(), "/tmp".into()]);
    } else {
        // The sandbox /tmp is the HOST's real /tmp, bound writable by design
        // for main and delegated subagents alike (no private tmpfs, no
        // read-only remount): tools that need a shared writable scratch space
        // (cargo, TMPDIR users) run directly against it.
        args.extend(["--bind".into(), "/tmp".into(), "/tmp".into()]);
    }
    args.extend(["--tmpfs".into(), "/home".into()]);
    // Ancestors before descendants (workspace last among equals stays
    // authoritative). Any destination at or under the policy parent is
    // excluded here: that subtree is owned by the fd-pinned projection
    // below, so no pathname bind can project over the policy file.
    let policy_parent = workspace.policy_anchor().parent().map(Path::to_path_buf);
    let metadata_dest = workspace
        .linked_metadata()
        .map(|metadata| metadata.path.clone());
    let allow_mount = |dest: &str| {
        metadata_dest
            .as_ref()
            .is_none_or(|metadata| !Path::new(dest).starts_with(metadata))
    };
    // Every configured WRITABLE view is checked against the policy FILE before
    // any destination filtering: filtering works on destinations, so it cannot
    // see a writable alias of the file (or of a tree containing it) at another
    // destination, including the destinations the projection restores deeper
    // from these same sources.
    let anchor = workspace.policy_anchor();
    for path in &sandbox.writable_paths {
        writable_policy_view_guard(anchor, path, path)?;
    }
    for (source, dest) in &sandbox.writable_mounts {
        writable_policy_view_guard(anchor, source, dest)?;
    }
    // A main checkout that was positively identified but is not releasable
    // stays visible through the base mount that made it unreleasable, so
    // releasing nothing would silently keep the caller's own tree — its
    // `.e-agent` state included — mounted writable. Fail the plan closed.
    if let Some((path, reason)) = workspace
        .linked_metadata()
        .and_then(|metadata| metadata.main_checkout_blocked.as_ref())
    {
        return Err(format!(
            "fail closed: linked-worktree main checkout {} is not releasable ({reason}); move the repository or run without the sandbox",
            path.display()
        ));
    }
    let main_checkout = workspace
        .linked_metadata()
        .and_then(|metadata| metadata.main_checkout.as_ref());
    let mask_path = main_checkout.map(|main| main.path.join(".e-agent"));
    // A workspace at or above the mask would land its own bind on top of the
    // empty `.e-agent` tmpfs: the masked state becomes visible read-only and
    // the workspace loses the mode it was granted. Only a workspace strictly
    // below the mask (the normal `R/.e-agent/worktrees/<name>` layout) can be
    // honored. Checked per dispatch, so a live reload cannot slip past it.
    if let Some(mask) = mask_path.as_deref()
        && (root == mask || mask.starts_with(root))
    {
        return Err(format!(
            "fail closed: linked-worktree workspace {} covers the main checkout .e-agent mask {}; the workspace mount would re-expose the masked state",
            root.display(),
            mask.display()
        ));
    }
    // The retained `.git` metadata may not be exposed at another destination
    // by a writable alias. This check stays ahead of the new main-checkout
    // conflict rules so its specific diagnosis keeps precedence.
    if let Some(metadata) = workspace.linked_metadata() {
        let overlaps = |path: &str| {
            let path = Path::new(path);
            path.starts_with(&metadata.path)
                || metadata.path.starts_with(path)
                || path.starts_with(root.join(".git"))
                || root.join(".git").starts_with(path)
        };
        if sandbox
            .writable_mounts
            .iter()
            .any(|(source, dest)| source != dest && overlaps(source))
        {
            return Err("linked worktree metadata overlaps a writable sandbox alias".into());
        }
    }
    // A configured grant that the read-only main-checkout view and its empty
    // `.e-agent` mask would shadow is an explicit conflict, never a silent
    // downgrade into plan B. Checked per dispatch, so a live [sandbox] reload
    // that adds one fails the next plan closed.
    if let Some(main) = main_checkout {
        let check = |source: &str, dest: &str, writable: bool| -> Result<(), String> {
            if let Some(reason) = linked_main_checkout_conflict(
                &main.path,
                root,
                Path::new(source),
                Path::new(dest),
                writable,
            ) {
                return Err(format!(
                    "fail closed: sandbox mount {source} -> {dest} conflicts with the read-only linked-worktree main checkout {}: {reason}; remove or narrow it",
                    main.path.display()
                ));
            }
            Ok(())
        };
        for path in &sandbox.readable_paths {
            check(path, path, false)?;
        }
        for path in &sandbox.writable_paths {
            check(path, path, true)?;
        }
        for (source, dest) in &sandbox.readable_mounts {
            check(source, dest, false)?;
        }
        for (source, dest) in &sandbox.writable_mounts {
            check(source, dest, true)?;
        }
    }
    // One stable target-depth sequence for EVERY configured mount (see the
    // sort below); each entry is either a pathname bind or a descriptor-pinned
    // one.
    let mut mounts: Vec<Mount<'_>> = Vec::new();
    // Same-path grants of ordinary subdirectories INSIDE the workspace, while
    // the empty `.e-agent` mask is active. The generic pathname bind
    // (`--ro-bind-try W/sub W/sub` / `--bind-try W/sub W/sub`) would re-resolve
    // a pathname the sandboxed child controls on the HOST between two
    // dispatches, so such a grant is restored descriptor-pinned (from the
    // workspace root fd, no symlink component) at its own depth position; the
    // source check below keeps rejecting the alias shape (source inside the
    // workspace, destination elsewhere).
    let mask_active = mask_path.is_some();
    let mut workspace_root_fd: Option<rustix::fd::OwnedFd> = None;
    // Any configured destination at or under the policy parent is excluded
    // from the generic pathname mount loop: that subtree is owned by the
    // fd-pinned projection below, so no pathname bind can project over the
    // policy file. Every filtered destination MUST be restored by the
    // projection; if the projection cannot run, the plan fails closed
    // instead of silently hiding the filtered destinations. A destination
    // inside the workspace is filtered like any other — the workspace keeps
    // its own mode and granting a nested subtree is not part of the released
    // view. The one exception is the exact workspace self-grant: the
    // workspace bind below installs the same source, destination and mode.
    // Scoped to the mask: only there does the workspace bind replace the
    // projection for this destination, so without the mask the pre-existing
    // uncovered-parent behavior is unchanged.
    let workspace_self_grant = |source: &str, dest: &str, writable: bool| {
        mask_path.is_some()
            && Path::new(source) == root
            && Path::new(dest) == root
            && writable == sandbox.workspace_writable
    };
    let mut filtered_policy_dests: Vec<&str> = Vec::new();
    for (source, dest) in &sandbox.readable_mounts {
        if dest_is_policy_subtree(dest, policy_parent.as_deref()) {
            if !workspace_self_grant(source, dest, false) {
                filtered_policy_dests.push(dest);
            }
        } else if allow_mount(dest) {
            push_grant(
                &mut mounts,
                root,
                mask_active,
                &mut workspace_root_fd,
                source,
                dest,
                "--ro-bind-try",
                false,
            )?;
        }
    }
    for (source, dest) in &sandbox.writable_mounts {
        if dest_is_policy_subtree(dest, policy_parent.as_deref()) {
            if !workspace_self_grant(source, dest, true) {
                filtered_policy_dests.push(dest);
            }
        } else if allow_mount(dest) {
            push_grant(
                &mut mounts,
                root,
                mask_active,
                &mut workspace_root_fd,
                source,
                dest,
                "--bind-try",
                true,
            )?;
        }
    }
    for path in &sandbox.readable_paths {
        if dest_is_policy_subtree(path, policy_parent.as_deref()) {
            if !workspace_self_grant(path, path, false) {
                filtered_policy_dests.push(path);
            }
        } else if allow_mount(path) {
            push_grant(
                &mut mounts,
                root,
                mask_active,
                &mut workspace_root_fd,
                path,
                path,
                "--ro-bind-try",
                false,
            )?;
        }
    }
    for path in &sandbox.writable_paths {
        if dest_is_policy_subtree(path, policy_parent.as_deref()) {
            if !workspace_self_grant(path, path, true) {
                filtered_policy_dests.push(path);
            }
        } else if allow_mount(path) {
            push_grant(
                &mut mounts,
                root,
                mask_active,
                &mut workspace_root_fd,
                path,
                path,
                "--bind-try",
                true,
            )?;
        }
    }
    mounts.push(Mount::Path {
        flag: workspace_bind,
        source: root_str.as_str(),
        dest: root_str.as_str(),
        workspace: true,
    });
    // ONE stable target-depth order for BOTH kinds of grant, exactly like the
    // former pathname-only loop: a descriptor-pinned same-path grant and a
    // pathname (alias) grant at a deeper destination must interleave by depth,
    // in source-list order at equal depth, with the exact workspace bind last.
    // Installing every pinned grant after the pathname ones would let a pinned
    // PARENT silently hide a deeper child mount (`W/vendor` over
    // `W/vendor/cache`), so the kind is chosen per entry when it is installed,
    // never by splitting the sequence.
    mounts.sort_by_key(|mount| {
        (
            Path::new(mount.dest()).components().count(),
            mount.is_workspace(),
        )
    });
    // Close the ancestor-directory escape: `/home` (and any other empty
    // mount above the workspace) is a WRITABLE tmpfs, so without an
    // explicit ancestor bind the sandbox could create siblings of the
    // workspace bind (e.g. `parent/EVIL`) that never resolve to the
    // workspace bind — a silent host-looking hole when the same paths
    // exist on the host, and real pollution where a writable bind
    // legitimately covers them.
    //
    // Guard strategy — HIDE, then rebuild exactly what is authorized:
    // the nearest EXISTING host ancestor of the workspace is shadowed by
    // an EMPTY writable tmpfs (`--tmpfs G`), NOT bound from the host.
    // Mounting any host filesystem — read-only or not — would import its
    // PRE-EXISTING nested host submounts wholesale, and `--remount-ro`
    // locks only the named mount point, never those nested mounts: a
    // writable host submount beneath the guard would stay writable and be
    // an escape. A tmpfs carries no host mounts at all, so there is
    // nothing uncontrolled to lock. Only the mounts the plan installs
    // below the tmpfs ever exist under it — every one of them an explicit
    // authorization or the exact workspace.
    //
    // Visibility trade-off (intentional): unconfigured sibling entries of
    // the workspace are HIDDEN, not merely read-only — the previous
    // design exposed them by binding the host ancestor, but doing so is
    // exactly what imported the nested-submount escape, and no bind-free
    // bwrap mechanism can show a host directory without its submounts.
    // Mount order below a guard:
    //   1. `--tmpfs G` (writable, so bwrap can still create every
    //      configured mount point below it in depth order);
    //   2. every configured mount under the guard in ascending depth,
    //      INCLUDING the exact workspace bind — the empty tmpfs carries
    //      no pre-existing workspace directory, so bwrap must be able to
    //      mkdir the mount point while the guard is still writable;
    //   3. `--remount-ro G` — seals the guard tmpfs itself (per-mount,
    //      never recursive): no NEW unauthorized mount point can be
    //      created under it, while every submount installed in step 2
    //      keeps its own configured mode — the workspace per
    //      `workspace_writable`, explicit writable grants writable
    //      (intentional capability grants, never silently narrowed),
    //      `--ro-bind` mounts read-only (bwrap remounts those itself).
    //      Mounts under an explicitly configured WRITABLE ancestor keep
    //      their authority because the guard then sits above that
    //      ancestor.
    // A workspace at `/` or a guard that could only be `/` fails closed.
    // Guard destinations are canonicalized so the tmpfs lands on the real
    // directory a symlinked ancestor component would resolve to.
    let mut configured: Vec<(PathBuf, bool)> = Vec::new();
    for (writable, paths) in [
        (true, &sandbox.writable_paths),
        (false, &sandbox.readable_paths),
    ] {
        for path in paths {
            configured.push((PathBuf::from(path), writable));
        }
    }
    for (writable, mounts) in [
        (true, &sandbox.writable_mounts),
        (false, &sandbox.readable_mounts),
    ] {
        for (_, dest) in mounts {
            configured.push((PathBuf::from(dest), writable));
        }
    }
    let ancestor_guards = ancestor_guards(root, &configured)?;
    let under_workspace = |dest: &str| {
        let dest = Path::new(dest);
        dest != root && dest.starts_with(root)
    };
    let mut fds: Vec<rustix::fd::OwnedFd> = Vec::new();
    // 1+2: guard tmpfs first (bwrap needs it mounted before it can create
    // mount points below it), then every configured mount except the
    // workspace subtree in ascending depth. The tmpfs imports NO host
    // content and NO pre-existing nested host submounts — only the
    // explicit mounts installed here exist under it.
    for (source, dest) in &ancestor_guards {
        // A guard at/under the released main checkout is shadowed by the
        // read-only checkout bind below (which is itself the guard: nothing
        // there is writable) and cannot be `--remount-ro`ed as a mount point
        // afterwards. Its masking job is done by the read-only checkout and
        // the empty `.e-agent` tmpfs instead.
        if main_checkout.is_some_and(|main| dest.starts_with(&main.path)) {
            continue;
        }
        debug_assert_eq!(source, dest, "guard tmpfs sources carry no host path");
        args.push("--tmpfs".into());
        args.push(dest.as_os_str().into());
    }
    // Whether any installed destination in the shared sequence covers the
    // policy parent (read before the sequence is consumed below).
    let mounts_cover_policy_parent = policy_parent.as_deref().is_some_and(|parent| {
        mounts
            .iter()
            .any(|mount| parent.starts_with(Path::new(mount.dest())))
    });
    // Split the single depth-ordered sequence at the exact workspace bind:
    // every configured mount outside the workspace is installed in the outer
    // phase, the workspace bind itself explicitly below, and everything at or
    // under the workspace in the inner phase. Each half keeps the shared
    // order, and the kind (pathname vs descriptor-pinned) is per entry.
    let mut outside_mounts: Vec<Mount<'_>> = Vec::new();
    let mut inner_mounts: Vec<Mount<'_>> = Vec::new();
    for mount in mounts {
        if mount.is_workspace() {
            continue; // installed explicitly between the halves
        }
        if under_workspace(mount.dest()) {
            inner_mounts.push(mount);
        } else {
            outside_mounts.push(mount);
        }
    }
    for mount in outside_mounts {
        mount.install(&mut args, &mut fds);
    }
    // 2: the caller-authorized main checkout, descriptor-pinned read-only.
    // Installed after the outer guards and generic mounts, so later (and
    // only explicitly checked) mounts may not silently shadow it.
    if let Some(main) = main_checkout {
        let fd = rustix::io::fcntl_dupfd_cloexec(main.dir.as_fd(), 0)
            .map_err(|error| format!("cannot retain linked-worktree main checkout: {error}"))?;
        push_bind(&mut args, &mut fds, fd, main.path.clone(), false);
    }
    // 3: the empty `.e-agent` mask over the read-only checkout. Everything
    // below is recreated as skeleton only. Sealed read-only after the
    // workspace and metadata mounts, so a missing mask mount point can
    // never be created (or replaced) from inside the sandbox.
    if let Some(mask) = mask_path.as_deref() {
        args.push("--tmpfs".into());
        args.push(mask.as_os_str().into());
        let mut skeleton: Vec<&Path> = root
            .ancestors()
            .take_while(|path| *path != mask)
            .filter(|path| path.starts_with(mask) && *path != root)
            .collect();
        skeleton.reverse();
        for dir in skeleton {
            args.push("--dir".into());
            args.push(dir.as_os_str().into());
        }
    }
    // 4: the exact workspace bind, then mounts strictly under it. These
    // must also precede the guard lock: bwrap creates the mount points by
    // mkdir inside the guard tmpfs, which the lock would make read-only
    // (the guard tmpfs starts EMPTY — unlike a host bind it carries no
    // pre-existing workspace directory to mount over).
    args.push(workspace_bind.into());
    args.push(root_str.as_str().into());
    args.push(root_str.as_str().into());
    // The at/under-workspace half, still in the shared depth order: a parent
    // grant is installed before any deeper child mount, so a pinned parent can
    // never hide (and re-mode) a pathname child, or vice versa.
    for mount in inner_mounts {
        mount.install(&mut args, &mut fds);
    }
    // Protect the startup policy anchor: a descriptor-pinned projection
    // applied after every other mount so no bind (workspace, alias or
    // explicit descendant) can shadow it. Visibility is decided from THIS
    // plan's mount list (the destinations actually installed), not from
    // startup capabilities: a live policy that newly covers the policy parent
    // must be projected too. Every destination filtered from the generic loop
    // above must be restored here; a projection that cannot run fails the
    // plan closed instead of hiding them silently.
    // The host `/tmp` bind is pushed straight into `args` (see above), so it is
    // not in `mounts`: a workspace under `/tmp` — including a rerooted
    // delegate whose startup policy anchor is outside the session root — keeps
    // the policy file visible through it and must still be projected.
    let host_tmp_bind = scratch_bind.is_none();
    // An exact authorization of the policy PARENT itself is filtered from the
    // generic loop (its subtree is owned by the projection), so it is not in
    // `mounts` either; it is projectable, not "uncovered".
    let exact_parent_grant = policy_parent.as_deref().is_some_and(|parent| {
        sandbox
            .writable_paths
            .iter()
            .chain(sandbox.readable_paths.iter())
            .any(|path| Path::new(path) == parent)
            || sandbox
                .writable_mounts
                .iter()
                .chain(sandbox.readable_mounts.iter())
                .any(|(_, dest)| Path::new(dest) == parent)
    });
    // The implicit `/tmp` bind covers the anchor only when no ancestor-guard
    // tmpfs (installed AFTER it) shadows that subtree: projecting under a guard
    // would re-introduce `.e-agent` children the guard deliberately hid.
    let tmp_covers = policy_parent.as_deref().is_some_and(|parent| {
        host_tmp_bind
            && parent.starts_with("/tmp")
            && !ancestor_guards
                .iter()
                .any(|(_, guard)| parent.starts_with(guard))
    });
    let policy_is_mask = mask_path
        .as_deref()
        .is_some_and(|mask| policy_parent.as_deref() == Some(mask));
    if policy_is_mask && !filtered_policy_dests.is_empty() {
        return Err(format!(
            "fail closed: sandbox destinations {} under the hidden linked-worktree .e-agent {} cannot be restored by the empty read-only mask; remove or narrow them",
            filtered_policy_dests.join(", "),
            mask_path
                .as_deref()
                .expect("policy_is_mask implies a mask path")
                .display()
        ));
    }
    // With the empty mask active, a configured grant whose SOURCE lies
    // strictly below the workspace is a workspace-controlled pathname: the
    // sandboxed child can replace a component of it with a symlink between
    // two dispatches, and `--bind-try`/`--ro-bind-try` would re-resolve that
    // path on the HOST, importing an arbitrary host directory (a writable
    // grant imports it writable). This survives the resolver compacting the
    // child source out of `writable_paths` while keeping a mount entry to a
    // destination outside the mask, which is why neither the exact-self-grant
    // exception nor the destination filters can catch it: reject it by SOURCE,
    // regardless of destination and mode. The exact workspace self-grant is
    // the workspace bind itself (`source == dest == root`), never a source
    // below it. Checked per dispatch, so a live reload cannot slip past it.
    //
    // The ONE restored shape is the ordinary same-path grant of a
    // subdirectory inside the workspace (`W/vendor -> W/vendor`, the plain
    // `readable_paths`/`writable_paths` form, which the resolver also emits as
    // a (canonical source, configured dest) mount pair): it was installed
    // descriptor-pinned above, so the bound inode is proven to lie inside the
    // workspace and a swapped component fails this plan closed instead of
    // being re-resolved on the host. Aliases keep failing closed here.
    if mask_path.is_some() {
        let grants = sandbox
            .readable_paths
            .iter()
            .map(|path| (path, path))
            .chain(sandbox.writable_paths.iter().map(|path| (path, path)))
            .chain(sandbox.readable_mounts.iter().map(|(s, d)| (s, d)))
            .chain(sandbox.writable_mounts.iter().map(|(s, d)| (s, d)));
        for (source, dest) in grants {
            let source_path = Path::new(source);
            if source_path != root
                && source_path.starts_with(root)
                && !pinned_inside_grant(root, mask_active, source, dest)
            {
                return Err(format!(
                    "fail closed: sandbox grant source {} -> {} lies inside the workspace {}, which could swap it for a symlink and import an arbitrary host directory; only a same-path grant of an ordinary subdirectory inside the workspace is restored (descriptor-pinned) — remove it, make its destination equal its source, or narrow it",
                    source_path.display(),
                    dest,
                    root.display()
                ));
            }
        }
    }
    // Another startup anchor may not straddle the main checkout: a
    // projection inside it would either re-create the `.e-agent` contents
    // the mask hides or bind writable entries under a read-only tree. The
    // one supported anchor is exactly P, handled by the empty mask above.
    if let (Some(main), Some(mask), Some(parent)) = (
        main_checkout,
        mask_path.as_deref(),
        policy_parent.as_deref(),
    ) && parent != mask
        && (parent.starts_with(&main.path) || main.path.starts_with(parent))
    {
        return Err(format!(
            "fail closed: unsupported nesting: the startup policy anchor {} overlaps the read-only linked-worktree main checkout {}; it cannot be protected without enlarging or hiding the main checkout",
            workspace.policy_anchor().display(),
            main.path.display()
        ));
    }
    // The mask mount point must be a real directory reachable from the
    // caller-held checkout fd; a symlink or non-directory is a replaced
    // mount point and fails closed. Creating a missing `.e-agent` is the
    // agent's own state directory, never sandbox-visible content.
    let _mask_dir = match main_checkout {
        Some(main) => Some(pin_mask_dir(main)?),
        None => None,
    };
    let policy_visible = policy_parent.as_deref().is_some_and(|parent| {
        parent.starts_with(root) || tmp_covers || exact_parent_grant || mounts_cover_policy_parent
    });
    if policy_is_mask {
        // The empty tmpfs installed after the read-only checkout is the
        // policy anchor's protection: the projection would restore the very
        // `.e-agent` entries the mask must hide.
    } else if policy_visible {
        project_policy_parent(
            workspace,
            sandbox,
            &mut args,
            &mut fds,
            !filtered_policy_dests.is_empty(),
            tmp_covers,
        )?;
    } else if !filtered_policy_dests.is_empty() {
        return Err(format!(
            "fail closed: sandbox policy destinations under {} are excluded from the generic mount loop, but no bind in this plan covers the policy parent (policy anchor {}), so the projection cannot restore them",
            policy_parent
                .as_deref()
                .map_or_else(|| "<policy parent>".into(), |p| p.display().to_string()),
            workspace.policy_anchor().display()
        ));
    }

    // .git read-only over itself (subagents; run_rust always). Installed
    // AFTER the policy projection: a workspace whose `.git` lives under the
    // policy parent (e.g. rerooted into `.e-agent/worktrees/<name>`) would
    // otherwise have its ro-bind shadowed by the projection's `--tmpfs
    // parent` plus the top-level writable bind.
    if let Some(metadata) = workspace.linked_metadata() {
        // Linked-worktree state is descriptor-pinned from authority held
        // before rerooting. Install after every policy mount, including when
        // a role opted out of ordinary `.git` protection.
        // The child workspace bind does not include its parent repository,
        // so create precisely the metadata mount point beneath the already
        // projected ancestor before installing the pinned binds.
        let common = root
            .ancestors()
            .find(|ancestor| metadata.path.starts_with(ancestor))
            .ok_or("linked worktree metadata has no workspace ancestor")?;
        let mut parents = Vec::new();
        let mut parent = metadata.path.parent();
        while let Some(path) = parent {
            if path == common {
                break;
            }
            parents.push(path);
            parent = path.parent();
        }
        for path in parents.into_iter().rev() {
            args.push("--dir".into());
            args.push(path.as_os_str().into());
        }
        args.push("--dir".into());
        args.push(metadata.path.as_os_str().into());
        let pointer = metadata
            .pointer
            .lock()
            .map_err(|_| "cannot retain linked worktree pointer")?;
        let pointer_fd = rustix::io::fcntl_dupfd_cloexec(pointer.as_fd(), 0)
            .map_err(|error| format!("cannot retain linked worktree pointer: {error}"))?;
        push_bind(&mut args, &mut fds, pointer_fd, root.join(".git"), false);
        let fd = rustix::io::fcntl_dupfd_cloexec(metadata.dir.as_fd(), 0)
            .map_err(|error| format!("cannot retain linked worktree metadata: {error}"))?;
        push_bind(&mut args, &mut fds, fd, metadata.path.clone(), false);
        let fd = rustix::io::fcntl_dupfd_cloexec(metadata.admin.as_fd(), 0)
            .map_err(|error| format!("cannot retain linked worktree admin: {error}"))?;
        push_bind(&mut args, &mut fds, fd, metadata.admin_path.clone(), false);
    }
    // Seal guards after all metadata mountpoint directories are present.
    // Guards shadowed by the read-only main checkout were never installed.
    for (_, dest) in &ancestor_guards {
        if main_checkout.is_some_and(|main| dest.starts_with(&main.path)) {
            continue;
        }
        args.push("--remount-ro".into());
        args.push(dest.as_os_str().into());
    }
    // The empty `.e-agent` mask is sealed only after the workspace bind and
    // its skeleton are in place: the workspace mount keeps its own mode,
    // while creating anything new directly under the mask fails.
    if let Some(mask) = mask_path.as_deref() {
        args.push("--remount-ro".into());
        args.push(mask.as_os_str().into());
    }

    if protect_git && workspace.linked_metadata().is_none() {
        let git_path = format!("{root_str}/.git");
        if std::path::Path::new(&git_path).exists() {
            args.push("--ro-bind".into());
            args.push(git_path.clone().into());
            args.push(git_path.into());
        }
    }

    // GPU access, opt-in via `[sandbox] gpu = true`. `--dev /dev` starts a
    // minimal devtmpfs, so real devices need `--dev-bind-try` (a `--ro-bind`
    // is MS_NODEV and cannot open devices); `-try` skips nodes the host lacks.
    // AMD/ROCm enumeration additionally reads sysfs: `/sys/devices` (KFD
    // topology + DRM devices), `/sys/dev/char` (the device-number links HIP
    // uses to match KFD nodes to render nodes), `/sys/class/drm` (the DRM
    // class entries used for render-node enumeration), and `/sys/module/amdgpu`
    // (rocminfo's module gate) — all read-only. The profiler opens
    // `/sys/class/kfd/...`, so that class pathname itself must exist inside
    // the sandbox; its KFD device link resolves into the `/sys/devices`
    // subtree bound above.
    // Installed after every configured mount so the `--dev-bind-try` devices
    // win over any overlapping configured bind (last mount wins in bwrap).
    if sandbox.gpu {
        for node in ["/dev/kfd", "/dev/dri"] {
            args.extend(["--dev-bind-try".into(), node.into(), node.into()]);
        }
        // NVIDIA nodes are per-driver enumerated; bind each that exists.
        if let Ok(entries) = std::fs::read_dir("/dev") {
            let mut nvidia: Vec<_> = entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name())
                .filter(|name| name.to_string_lossy().starts_with("nvidia"))
                .collect();
            nvidia.sort();
            for name in nvidia {
                let path = format!("/dev/{}", name.to_string_lossy());
                args.extend(["--dev-bind-try".into(), path.clone().into(), path.into()]);
            }
        }
        for path in [
            "/sys/devices",
            "/sys/dev/char",
            "/sys/class/kfd",
            "/sys/class/drm",
            "/sys/module/amdgpu",
        ] {
            args.extend(["--ro-bind-try".into(), path.into(), path.into()]);
        }
    }

    args.extend([
        "--unshare-pid".into(),
        "--unshare-ipc".into(),
        "--unshare-uts".into(),
        "--new-session".into(),
        "--die-with-parent".into(),
        "--chdir".into(),
        chdir.into(),
    ]);
    if !network {
        args.push("--unshare-net".into());
    }
    let numbers = fds.iter().map(|fd| fd.as_raw_fd()).collect();
    Ok(BwrapPlan { args, fds, numbers })
}

/// Per-dispatch conflict test between one effective configured mount and the
/// read-only main checkout released for a linked worktree. `Some(reason)` is a
/// fail-closed conflict: the explicit grant cannot be honored without either
/// exposing the hidden `.e-agent` mask or silently downgrading the grant.
#[cfg(unix)]
fn linked_main_checkout_conflict(
    main: &Path,
    workspace: &Path,
    source: &Path,
    dest: &Path,
    writable: bool,
) -> Option<String> {
    let mask = main.join(".e-agent");
    let under = |path: &Path, base: &Path| path == base || path.starts_with(base);
    let in_workspace = |path: &Path| path == workspace || path.starts_with(workspace);
    // A canonical read-only self entry at/above the checkout is compatible
    // with the view: it binds the same host tree read-only and the mask is
    // installed later. Anything else that names the checkout (or its
    // `.e-agent`) as a source can expose the masked state elsewhere.
    let self_read_only = source == dest && !writable;
    if !in_workspace(source) && !self_read_only && (under(source, main) || main.starts_with(source))
    {
        return Some(format!(
            "source {} exposes the main checkout (or its .e-agent) outside the mask",
            source.display()
        ));
    }
    // Grants inside the child workspace are installed after the workspace
    // bind and stay under its effective mode — except at the final read-only
    // Git overlays (the worktree's own `.git` pointer and, when it lies inside
    // the workspace, the retained main `.git` metadata), which are installed
    // last and would silently make such a grant read-only.
    if in_workspace(dest) {
        for git in [workspace.join(".git"), main.join(".git")] {
            if writable && under(dest, &git) {
                return Some(format!(
                    "writable destination {} lies under the read-only Git overlay {}",
                    dest.display(),
                    git.display()
                ));
            }
        }
        return None;
    }
    if under(dest, &mask) {
        return Some(format!(
            "destination {} lies inside the empty .e-agent mask",
            dest.display()
        ));
    }
    // A read-only self entry at/under the checkout duplicates the read-only
    // view (and is shadowed harmlessly); a writable one would be silently
    // downgraded.
    if under(dest, main) && !self_read_only {
        return Some(format!(
            "destination {} lies under the read-only main checkout",
            dest.display()
        ));
    }
    if writable && main.starts_with(dest) {
        return Some(format!(
            "writable destination {} covers the read-only main checkout",
            dest.display()
        ));
    }
    None
}

/// Create (if missing) and pin `R/.e-agent` through the caller-held checkout
/// fd, rejecting a symlink or non-directory mount point.
#[cfg(unix)]
fn pin_mask_dir(main: &crate::workspace::MainCheckout) -> Result<rustix::fd::OwnedFd, String> {
    use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
    let mask = main.path.join(".e-agent");
    match rustix::fs::mkdirat(main.dir.as_fd(), ".e-agent", Mode::from(0o755)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => {
            return Err(format!(
                "fail closed: cannot create the linked-worktree .e-agent mask {}: {error}",
                mask.display()
            ));
        }
    }
    openat2(
        main.dir.as_fd(),
        ".e-agent",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|error| {
        format!(
            "fail closed: cannot pin the linked-worktree .e-agent mask {}: {error}",
            mask.display()
        )
    })
}

/// Compute the ancestor guards closing the ancestor escape (see
/// `build_bwrap_plan`): for the workspace parent, walk up while an
/// explicitly configured WRITABLE destination covers the current directory
/// (that coverage is an intentional capability grant, so the guard moves
/// to ITS parent instead of silently narrowing it), then pin the nearest
/// existing host ancestor to be shadowed by an EMPTY writable tmpfs
/// (`--tmpfs`) — hiding it instead of importing it. Importing the host
/// directory (even read-only) would also import its pre-existing nested
/// host submounts, and `--remount-ro` locks only the named mount point,
/// never nested mounts: a writable nested submount would be an escape.
/// An explicit READ-ONLY configured mount already covers the directory —
/// no guard needed there.
///
/// Fail-closed rules:
/// - workspace root `/` (no parent): Err — the escape cannot be bounded.
/// - no existing ancestor below `/`: Err — protection cannot be established.
/// - the guard would have to be `/` itself: Err — shadowing `/` is the
///   exact overreach this fix must never perform.
///
/// Returns `(canonical, dest)` pairs ordered ancestor-first; the canonical
/// path is audit-only (the tmpfs mounts no source) and proves the guard
/// destination resolves to the intended real directory when an ancestor
/// component is a symlink. The exact workspace bind stays last and keeps
/// its configured mode.
#[cfg(unix)]
pub(super) fn ancestor_guards(
    root: &Path,
    configured: &[(PathBuf, bool)],
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let mut dir = root.parent().ok_or_else(|| {
        format!(
            "fail closed: workspace root {} has no parent; the sandbox ancestor protection cannot be established",
            root.display()
        )
    })?;
    let mut guards = Vec::new();
    // True once the walk moved up through explicitly-writable coverage: the
    // remaining path to / is then covered by that writable bind over the
    // private root tmpfs, which maps to nothing on the host.
    let mut covered_by_grant = false;
    loop {
        // Explicitly configured WRITABLE coverage is an intentional grant:
        // keep its authority and protect ITS parent instead.
        if configured
            .iter()
            .any(|(dest, writable)| *writable && dir.starts_with(dest))
        {
            covered_by_grant = true;
            dir = dir.parent().ok_or_else(|| {
                format!(
                    "fail closed: an explicitly writable path covers {} up to /; the ancestor protection cannot be established without binding /",
                    dir.display()
                )
            })?;
            continue;
        }
        // Explicitly configured READ-ONLY coverage is already safe as-is.
        if configured
            .iter()
            .any(|(dest, writable)| !*writable && dir.starts_with(dest))
        {
            break;
        }
        if dir == Path::new("/") {
            // Reached the private sandbox root tmpfs through an explicit
            // writable grant: writes there cannot resolve to host paths.
            if covered_by_grant {
                break;
            }
            return Err(format!(
                "fail closed: protecting the workspace ancestor of {} would require binding / read-only, which the sandbox must never do",
                root.display()
            ));
        }
        // /tmp is deliberately granted wholesale: the sandbox /tmp is the
        // host's real /tmp (a run_rust scratch run binds its private host
        // scratch there instead). A guard would have to shadow that very
        // directory — the intentional authorization itself — so there is no
        // smaller host object to protect, and a scratch workspace under
        // /tmp needs no guard.
        if dir == Path::new("/tmp") {
            break;
        }
        // /home is always the sandbox's own writable tmpfs (mounted before
        // every bind): a workspace under it REQUIRES a guard — this is the
        // exact incident shape (`/home` tmpfs + exact child bind left the
        // writable parent tmpfs covering real host siblings).
        if !dir.is_dir() {
            // A missing ancestor cannot host a write that escapes: no
            // pathname resolution can pass it, and no later mount binds
            // over it (guards are the only mounts ever installed at or
            // above the workspace). Walk up to the nearest existing one.
            dir = dir.parent().ok_or_else(|| {
                format!(
                    "fail closed: no existing ancestor found while protecting the workspace ancestor of {}",
                    root.display()
                )
            })?;
            continue;
        }
        let canonical = std::fs::canonicalize(dir).map_err(|error| {
            format!(
                "fail closed: cannot canonicalize the workspace ancestor {}: {error}",
                dir.display()
            )
        })?;
        guards.push((canonical, dir.to_path_buf()));
        break;
    }
    Ok(guards)
}

/// True when a configured destination is the policy parent itself or lies
/// under it (component-wise), i.e. the generic pathname mount loop must not
/// bind it — the fd-pinned projection owns that subtree.
#[cfg(unix)]
fn dest_is_policy_subtree(dest: &str, policy_parent: Option<&Path>) -> bool {
    let Some(parent) = policy_parent else {
        return false;
    };
    let dest = Path::new(dest);
    dest == parent || dest.starts_with(parent)
}

/// One resolved policy entry whose destination is the policy parent or a
/// descendant of it: `dest` is the sandbox path, `writable` the final
/// policy mode, `source` the real host path pinned for restoration
/// (canonical for configured paths; the configured canonical source for
/// mount aliases).
#[cfg(unix)]
struct PolicyEntry {
    dest: PathBuf,
    writable: bool,
    source: PathBuf,
}

/// Configured entries (paths and mount aliases) whose destination lies at
/// or under the policy parent.
#[cfg(unix)]
fn policy_entries_under(
    sandbox: &crate::config::Sandbox,
    policy_parent: &Path,
) -> Vec<PolicyEntry> {
    let mut out = Vec::new();
    for (writable, paths) in [
        (true, &sandbox.writable_paths),
        (false, &sandbox.readable_paths),
    ] {
        for path in paths {
            let dest = PathBuf::from(path);
            if dest == policy_parent || dest.starts_with(policy_parent) {
                out.push(PolicyEntry {
                    dest: dest.clone(),
                    writable,
                    source: dest,
                });
            }
        }
    }
    for (writable, mounts) in [
        (true, &sandbox.writable_mounts),
        (false, &sandbox.readable_mounts),
    ] {
        for (source, dest) in mounts {
            let dest = PathBuf::from(dest);
            if dest == policy_parent || dest.starts_with(policy_parent) {
                out.push(PolicyEntry {
                    dest,
                    writable,
                    source: PathBuf::from(source),
                });
            }
        }
    }
    out
}

/// Winner-by-depth writability for a top-level child of the policy parent:
/// the most specific policy entry covering the child decides, falling back
/// to the workspace writability (the generic mount loop's semantics).
#[cfg(unix)]
fn child_writable(entries: &[PolicyEntry], dest: &Path, workspace_writable: bool) -> bool {
    let mut best: Option<(usize, bool)> = None;
    for entry in entries {
        if dest.starts_with(&entry.dest) {
            let depth = entry.dest.components().count();
            if best.is_none_or(|(best_depth, _)| depth > best_depth) {
                best = Some((depth, entry.writable));
            }
        }
    }
    best.map_or(workspace_writable, |(_, writable)| writable)
}

/// Append one descriptor-pinned bind (`--bind-fd`/`--ro-bind-fd`). The fd
/// number is embedded in `args` and the OwnedFd is recorded so the number
/// stays valid until the last spawn.
#[cfg(unix)]
fn push_bind(
    args: &mut Vec<std::ffi::OsString>,
    fds: &mut Vec<rustix::fd::OwnedFd>,
    fd: rustix::fd::OwnedFd,
    dest: PathBuf,
    writable: bool,
) {
    args.push(
        (if writable {
            "--bind-fd"
        } else {
            "--ro-bind-fd"
        })
        .into(),
    );
    args.push(fd.as_raw_fd().to_string().into());
    args.push(dest.into_os_string());
    fds.push(fd);
}

/// One mount installed by a plan, kept in a SINGLE stable target-depth
/// sequence so grants of both kinds interleave exactly like the original
/// pathname-only loop. `Path` is a host pathname bwrap re-resolves when it
/// spawns; `Pinned` is an inode pinned at plan time and bound by descriptor,
/// so no pathname is re-resolved between two dispatches.
#[cfg(unix)]
enum Mount<'a> {
    Path {
        /// `--bind-try`, `--ro-bind-try`, or the workspace bind mode.
        flag: &'a str,
        source: &'a str,
        dest: &'a str,
        /// The exact workspace bind: installed explicitly between the two
        /// halves, and sorted last among equal depths.
        workspace: bool,
    },
    Pinned {
        fd: rustix::fd::OwnedFd,
        dest: &'a str,
        writable: bool,
    },
}

#[cfg(unix)]
impl<'a> Mount<'a> {
    fn dest(&self) -> &'a str {
        match self {
            Mount::Path { dest, .. } => dest,
            Mount::Pinned { dest, .. } => dest,
        }
    }

    fn is_workspace(&self) -> bool {
        matches!(
            self,
            Mount::Path {
                workspace: true,
                ..
            }
        )
    }

    /// Install this entry at its place in the shared sequence: a pathname
    /// bind (`flag source dest`) or a descriptor-pinned bind.
    fn install(self, args: &mut Vec<std::ffi::OsString>, fds: &mut Vec<rustix::fd::OwnedFd>) {
        match self {
            Mount::Path {
                flag, source, dest, ..
            } => {
                args.push(flag.into());
                args.push(source.into());
                args.push(dest.into());
            }
            Mount::Pinned { fd, dest, writable } => {
                push_bind(args, fds, fd, PathBuf::from(dest), writable)
            }
        }
    }
}

/// Record one configured grant in the shared stable target-depth mount
/// sequence: descriptor-pinned when the empty mask makes its same-path
/// pathname child-controlled, otherwise the pre-existing generic `-try`
/// pathname bind (aliases included).
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn push_grant<'a>(
    mounts: &mut Vec<Mount<'a>>,
    root: &Path,
    mask_active: bool,
    root_fd: &mut Option<rustix::fd::OwnedFd>,
    source: &'a str,
    dest: &'a str,
    pathname_flag: &'a str,
    writable: bool,
) -> Result<(), String> {
    if pinned_inside_grant(root, mask_active, source, dest) {
        // A plain `readable_paths`/`writable_paths` entry reaches the plan
        // BOTH as a canonical root and as its identical (source, dest) mount
        // pair, so the same inode would be pinned and bound twice at the same
        // destination. Collapse exactly the identical same-path grant (the
        // pinned form always has `source == dest`); a different mode, an alias
        // and the stable order are all left alone.
        if mounts.iter().any(|mount| {
            matches!(
                mount,
                Mount::Pinned {
                    dest: existing,
                    writable: existing_writable,
                    ..
                } if *existing == dest && *existing_writable == writable
            )
        }) {
            return Ok(());
        }
        mounts.push(Mount::Pinned {
            fd: pin_workspace_grant(root, root_fd, Path::new(source))?,
            dest,
            writable,
        });
    } else {
        mounts.push(Mount::Path {
            flag: pathname_flag,
            source,
            dest,
            workspace: false,
        });
    }
    Ok(())
}

/// True for a grant the empty-mask plan restores DESCRIPTOR-PINNED instead of
/// with a generic pathname bind: one path authorized at its own location
/// (`source == dest`) for an ordinary subdirectory strictly inside the
/// workspace. Without the mask the generic `-try` pathname bind is unchanged;
/// anything else whose source lies inside the workspace (an alias with a
/// destination elsewhere) keeps failing the plan closed.
#[cfg(unix)]
fn pinned_inside_grant(root: &Path, mask_active: bool, source: &str, dest: &str) -> bool {
    let source = Path::new(source);
    mask_active && source == Path::new(dest) && source != root && source.starts_with(root)
}

/// Pin one same-path grant of a subdirectory inside the workspace.
///
/// Descent starts at an fd opened for the workspace root itself
/// (`openat2(RESOLVE_NO_SYMLINKS)`) and `pin_relative` rejects every symlink
/// component of the remainder, so the pinned inode is guaranteed to lie inside
/// the workspace even though the workspace pathname is writable from inside the
/// sandbox. A component replaced between two dispatches therefore fails THIS
/// plan closed (explicitly — never silently dropped, never downgraded to a
/// pathname re-bind that bwrap would re-resolve on the host).
#[cfg(unix)]
fn pin_workspace_grant(
    root: &Path,
    root_fd: &mut Option<rustix::fd::OwnedFd>,
    source: &Path,
) -> Result<rustix::fd::OwnedFd, String> {
    use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
    if root_fd.is_none() {
        *root_fd = Some(
            openat2(
                rustix::fs::CWD,
                root,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .map_err(|error| {
                format!(
                    "fail closed: cannot pin the workspace {} to restore its nested sandbox grants: {error}",
                    root.display()
                )
            })?,
        );
    }
    let relative = source.strip_prefix(root).map_err(|_| {
        format!(
            "fail closed: sandbox grant {} is not inside the workspace {}",
            source.display(),
            root.display()
        )
    })?;
    pin_relative(
        root_fd.as_ref().expect("workspace root fd was just opened"),
        relative,
    )
    .map_err(|error| {
        format!(
            "fail closed: sandbox grant {} is not an ordinary path inside the workspace {} ({error}); remove or narrow it",
            source.display(),
            root.display()
        )
    })
}

/// Pin a single-component (or relative chain) path beneath a pinned parent,
/// rejecting every symlink component via `openat2(RESOLVE_NO_SYMLINKS)`.
#[cfg(unix)]
fn pin_relative(
    parent: &rustix::fd::OwnedFd,
    relative: &Path,
) -> rustix::io::Result<rustix::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
    let mut fd = rustix::io::fcntl_dupfd_cloexec(parent, 0)?;
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(rustix::io::Errno::INVAL);
        };
        fd = openat2(
            &fd,
            name,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?;
    }
    Ok(fd)
}

/// Pin the source of an explicit descendant: relative descent from the
/// pinned policy parent when the source lies under it, else an absolute
/// no-symlink open of the canonical source.
#[cfg(unix)]
fn pin_source(
    policy_parent_fd: &rustix::fd::OwnedFd,
    policy_parent: &Path,
    source: &Path,
) -> rustix::io::Result<rustix::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
    if let Ok(relative) = source.strip_prefix(policy_parent) {
        pin_relative(policy_parent_fd, relative)
    } else {
        openat2(
            rustix::fs::CWD,
            source,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )
    }
}

/// A writable view of the policy FILE (itself, or a tree containing it) lets a
/// sandboxed command author the very policy that governs it. Only two shapes
/// are safe, and both are locked in place by the descriptor-pinned projection:
/// a SELF entry (`source == dest`, by path) at or above the policy parent, and
/// a source that merely sits under the policy directory (a sibling such as
/// `worktrees/`). Everything else — an alias of the file or of a containing
/// tree, and a writable path equal to the file itself — fails closed.
#[cfg(unix)]
fn writable_policy_view_guard(anchor: &Path, source: &str, dest: &str) -> Result<(), String> {
    let source = Path::new(source);
    let self_entry = source == Path::new(dest);
    if source == anchor || (anchor.starts_with(source) && !self_entry) {
        return Err(format!(
            "fail closed: writable mount {dest} exposes the sandbox policy file {} through its source {}; a sandboxed command could author its own [sandbox] policy there — remove that mount, narrow its source, or make it read-only",
            anchor.display(),
            source.display()
        ));
    }
    Ok(())
}

/// Whether a sandboxed command could CREATE the missing policy parent: some
/// covering mount destination (the workspace bind or a configured root) is
/// writable, and the deepest such destination decides, exactly like the mount
/// loop (later entries win at equal depth, so the workspace bind wins ties).
/// When nothing writable covers it, the parent cannot be created from inside
/// the sandbox and no projection is needed.
#[cfg(unix)]
fn policy_parent_creatable(
    workspace: &Workspace,
    sandbox: &crate::config::Sandbox,
    parent: &Path,
    tmp_covers: bool,
) -> bool {
    let mut best: Option<(usize, bool)> = None;
    let mut consider = |dest: &Path, writable: bool| {
        if parent.starts_with(dest) {
            let depth = dest.components().count();
            if best.is_none_or(|(best_depth, _)| depth >= best_depth) {
                best = Some((depth, writable));
            }
        }
    };
    // The implicit `--bind /tmp /tmp` is mounted FIRST, so every later entry
    // wins over it (an explicit read-only `/tmp` included): consider it before
    // any configured destination.
    if tmp_covers {
        consider(Path::new("/tmp"), true);
    }
    for (_, dest) in &sandbox.readable_mounts {
        consider(Path::new(dest), false);
    }
    for (_, dest) in &sandbox.writable_mounts {
        consider(Path::new(dest), true);
    }
    for path in &sandbox.readable_paths {
        consider(Path::new(path), false);
    }
    for path in &sandbox.writable_paths {
        consider(Path::new(path), true);
    }
    consider(workspace.root(), sandbox.workspace_writable);
    best.is_some_and(|(_, writable)| writable)
}

/// Install the policy-parent protection: `--tmpfs P`, restore the allowed
/// existing top-level ordinary entries (regular files/dirs only) and the
/// explicit descendants via descriptor-pinned binds, then `--remount-ro P`
/// so the policy parent is read-only and a missing config file stays ENOENT
/// (never created; the host gains nothing). Failures fail closed.
#[cfg(unix)]
fn project_policy_parent(
    workspace: &Workspace,
    sandbox: &crate::config::Sandbox,
    args: &mut Vec<std::ffi::OsString>,
    fds: &mut Vec<rustix::fd::OwnedFd>,
    filtered_policy_dests: bool,
    tmp_covers: bool,
) -> Result<(), String> {
    use rustix::fs::{FileType, Mode, OFlags, RawDir, ResolveFlags, fstat, openat2};
    let policy = workspace.policy_anchor();
    let parent = policy.parent().expect("policy anchor has a parent");
    let parent_depth = parent.components().count();
    // The parent must be opened O_RDONLY|O_DIRECTORY (a real fd): children
    // are enumerated from it with getdents, which EBADFs on O_PATH fds.
    // RESOLVE_NO_SYMLINKS rejects a symlinked `.e-agent` outright (fail
    // closed — no symlink fallback is ever used).
    let open_parent = || {
        openat2(
            rustix::fs::CWD,
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )
    };
    let parent_fd = match open_parent() {
        Ok(fd) => fd,
        // A missing policy parent (or a non-directory at that path) is a
        // SELF-RELAXATION vector when the sandbox can create it through a
        // writable bind: a command could author `.e-agent/config.toml` and the
        // reload would install that policy for the next dispatch. Create the
        // agent's own state directory here (host side, before the spawn) and
        // project it like an existing one, so the config stays absent and
        // uncreatable inside the sandbox. When nothing writable covers the
        // parent, nothing can be created there and no projection is needed.
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => {
            // Projection is needed when a configured destination was filtered
            // from the generic loop (an exact authorization of the parent is
            // restored by the projection's own tmpfs) or when the sandbox could
            // create the parent through a writable bind. Neither: nothing is
            // visible or creatable there, so there is nothing to project.
            if !filtered_policy_dests
                && !policy_parent_creatable(workspace, sandbox, parent, tmp_covers)
            {
                return Ok(());
            }
            std::fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "fail closed: cannot create the policy parent {} to keep {} read-only: {error}",
                    parent.display(),
                    policy.display()
                )
            })?;
            match open_parent() {
                Ok(fd) => fd,
                Err(error) => {
                    return Err(format!(
                        "fail closed: cannot pin policy parent {} after creating it: {error}",
                        parent.display()
                    ));
                }
            }
        }
        // An unreadable (execute-only) parent must NOT be skipped: the
        // sandbox — same user — could still open `config.toml` by known
        // filename through the writable workspace bind, bypassing the
        // protection. Plan construction fails closed instead.
        Err(rustix::io::Errno::ACCESS) => {
            return Err(format!(
                "fail closed: cannot open policy parent {} read-only (execute-only?): the projection cannot enumerate and protect the policy file",
                parent.display()
            ));
        }
        Err(error) => {
            return Err(format!(
                "cannot pin policy parent {}: {error}",
                parent.display()
            ));
        }
    };
    let entries = policy_entries_under(sandbox, parent);
    // A configured ALIAS whose destination is a direct child of the policy
    // parent cannot be restored by the projection: top-level children are
    // rebuilt from the host directory by name, so the configured source would
    // be silently replaced by the host entry (or dropped when absent). Fail
    // closed instead of binding the wrong inode.
    for entry in &entries {
        // The policy FILE itself is exempt: the projection deliberately
        // overrides any configured view of it with the host file bound
        // read-only.
        if entry.dest.components().count() == parent_depth + 1
            && entry.source != entry.dest
            && entry.dest != policy
        {
            return Err(format!(
                "fail closed: configured alias {} -> {} is a direct child of the sandbox policy parent {}; the projection cannot restore it there (use a deeper destination or a self entry)",
                entry.source.display(),
                entry.dest.display(),
                parent.display()
            ));
        }
    }
    args.push("--tmpfs".into());
    args.push(parent.as_os_str().into());
    // Top-level ordinary children of the policy parent, enumerated from the
    // pinned fd with single-component names (never followed, never lossy).
    let mut children: Vec<(std::ffi::CString, rustix::fd::OwnedFd)> = Vec::new();
    {
        let mut buffer = Vec::with_capacity(8192);
        let mut raw = RawDir::new(
            rustix::io::fcntl_dupfd_cloexec(&parent_fd, 0)
                .map_err(|e| format!("cannot duplicate policy parent fd: {e}"))?,
            buffer.spare_capacity_mut(),
        );
        while let Some(entry) = raw.next() {
            let entry = entry
                .map_err(|e| format!("cannot enumerate policy parent {}: {e}", parent.display()))?;
            let name = entry.file_name();
            let bytes = name.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            let child = match openat2(
                &parent_fd,
                name,
                OFlags::PATH | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            ) {
                Ok(fd) => fd,
                // A symlink (or an entry that vanished mid-enumeration):
                // hidden, never exposed, never followed.
                Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOENT) => continue,
                Err(error) => {
                    return Err(format!("cannot pin policy parent child {bytes:?}: {error}"));
                }
            };
            let stat =
                fstat(&child).map_err(|e| format!("cannot stat policy parent child: {e}"))?;
            let file_type = FileType::from_raw_mode(stat.st_mode);
            if !file_type.is_file() && !file_type.is_dir() {
                // FIFOs, sockets, devices: not projected.
                continue;
            }
            children.push((name.to_owned(), child));
        }
    }
    for (name, child) in children {
        let bytes = name.to_bytes();
        let dest = parent.join(std::ffi::OsStr::from_bytes(bytes));
        // The policy file itself is always read-only (an existing config
        // stays readable; a missing one is never created).
        let writable = if bytes == b"config.toml" {
            false
        } else {
            child_writable(&entries, &dest, sandbox.workspace_writable)
        };
        push_bind(args, fds, child, dest, writable);
    }
    // Explicit descendants strictly below the top level, applied after the
    // top-level binds so deeper mounts keep the winner/depth semantics.
    // Ancestor-first, descendant-last: a deeper bind must be installed after
    // its shallower ancestors, otherwise a shallow RO parent bound later
    // stacks over (shadows) a deep RW child. Same destination: the config
    // resolver picks the first logical entry in policy order (paths before
    // mounts, writable before readable), so later duplicates are dropped —
    // stacking them would let the later mode win.
    let mut descendants: Vec<&PolicyEntry> = entries
        .iter()
        .filter(|entry| entry.dest.components().count() > parent_depth + 1)
        .collect();
    descendants.sort_by_key(|entry| entry.dest.components().count());
    descendants.dedup_by(|a, b| a.dest == b.dest);
    for entry in descendants {
        let source_fd = match pin_source(&parent_fd, parent, &entry.source) {
            Ok(fd) => fd,
            // Missing configured sources keep the old --bind-try semantics.
            Err(rustix::io::Errno::NOENT) => continue,
            Err(error) => {
                return Err(format!(
                    "cannot pin policy descendant {}: {error}",
                    entry.dest.display()
                ));
            }
        };
        // Every pinned source must be a regular file or directory: O_PATH
        // also opens FIFOs/sockets/devices, and projecting one would leak a
        // descriptor-bound special file into the sandbox. Anything else
        // fails closed.
        let stat = fstat(&source_fd).map_err(|e| {
            format!(
                "cannot stat policy descendant {}: {e}",
                entry.dest.display()
            )
        })?;
        let file_type = FileType::from_raw_mode(stat.st_mode);
        if !file_type.is_file() && !file_type.is_dir() {
            return Err(format!(
                "fail closed: policy descendant {} source {} is not a regular file or directory",
                entry.dest.display(),
                entry.source.display()
            ));
        }
        push_bind(args, fds, source_fd, entry.dest.clone(), entry.writable);
    }
    args.push("--remount-ro".into());
    args.push(parent.as_os_str().into());
    Ok(())
}

/// `pre_exec` closure that clears CLOEXEC on exactly the given fd numbers in
/// the forked child, so bwrap can bind the descriptor-pinned sources. Every
/// other fd keeps CLOEXEC and is never inherited. Only async-signal-safe
/// fcntl syscalls are used.
#[cfg(unix)]
pub(super) fn clear_cloexec_pre_exec(
    numbers: Vec<i32>,
) -> impl FnMut() -> std::io::Result<()> + Send + Sync + 'static {
    move || {
        for raw in &numbers {
            // SAFETY: the raw numbers were recorded from live OwnedFds held
            // by the plan for the whole spawn, so they are valid fds of the
            // forked child; only fcntl runs here.
            let fd = unsafe { rustix::fd::BorrowedFd::borrow_raw(*raw) };
            rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty())
                .map_err(|e| std::io::Error::from_raw_os_error(e.raw_os_error()))?;
        }
        Ok(())
    }
}

/// Spawn bwrap with a built plan (test hook and TOCTOU verification):
/// the plan fds stay pinned while the pathnames underneath may be swapped;
/// the sandbox binds the pinned inodes regardless.
#[cfg(all(unix, test))]
pub(super) fn plan_spawn(
    plan: &BwrapPlan,
    program: &[std::ffi::OsString],
) -> std::io::Result<std::process::Child> {
    let mut cmd = std::process::Command::new("bwrap");
    cmd.args(&plan.args);
    cmd.args(program);
    // Same stdio shape as a production bash spawn: no inherited stdin.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let numbers = plan.numbers.clone();
    if !numbers.is_empty() {
        // SAFETY: pre_exec runs in the forked child before exec and only
        // clears CLOEXEC on the plan fds (async-signal-safe fcntl).
        unsafe { cmd.pre_exec(clear_cloexec_pre_exec(numbers)) };
    }
    cmd.spawn()
}

/// Wrap a shell invocation in bwrap per the resolved policy, returning the
/// command and the descriptor-pinned plan. The caller must keep the plan
/// alive until the spawn.
#[cfg(unix)]
pub(super) fn wrap_bash_command(
    shell: &Shell,
    workspace: &Workspace,
    command: &str,
    protect_git: bool,
    sandbox: &crate::config::Sandbox,
) -> Result<(Command, Option<BwrapPlan>), String> {
    let root = workspace.root();
    let root_str = root.to_string_lossy().into_owned();
    let plan = build_bwrap_plan(
        workspace,
        sandbox,
        protect_git,
        sandbox.network,
        &root_str,
        None,
    )?;
    let mut cmd = Command::new("bwrap");
    cmd.args(&plan.args);
    cmd.arg(shell.executable.clone());
    cmd.args(shell.command_args(command));
    // Strip credential env vars so they are not inherited by the
    // sandboxed command. The agent reads these from the parent
    // process env directly, not via bash, so removing them here
    // does not break anything.
    for name in SANDBOX_SECRET_ENV {
        cmd.env_remove(name);
    }
    // The plan fds are CLOEXEC in the parent; clear CLOEXEC on exactly
    // these numbers in the forked child so bwrap can bind them. Nothing
    // else ever inherits them.
    let numbers = plan.numbers.clone();
    if !numbers.is_empty() {
        // SAFETY: pre_exec runs in the forked child before exec; the
        // closure only touches the plan fds with async-signal-safe fcntl.
        unsafe { cmd.pre_exec(clear_cloexec_pre_exec(numbers)) };
    }
    Ok((cmd, Some(plan)))
}

#[allow(clippy::too_many_arguments)]
#[cfg(any(test, windows))]
pub(super) async fn run_bash(
    shell: &Shell,
    workspace: &Workspace,
    command: &str,
    timeout: Option<Duration>,
    protect_git: bool,
    process_group_slot: Option<Arc<AtomicI32>>,
    output_slot: Option<OutputSlot>,
    spool: Option<Arc<TaskSpool>>,
    sandbox: Option<&crate::config::Sandbox>,
    exit_slot: Option<ExitSlot>,
) -> Result<String, String> {
    run_bash_with_stall_state(
        shell,
        workspace,
        command,
        timeout,
        protect_git,
        process_group_slot,
        output_slot,
        spool,
        sandbox,
        exit_slot,
        // No stall monitor.
        None,
        // Synchronous callers (Windows sandbox, tests): no deferred
        // background deadline, the configured timeout applies from spawn.
        None,
    )
    .await
}

/// Await `run` under a deadline that `adopt` can defer.
///
/// `Err(())` means the deadline expired. `adopt` carries the instant a
/// foreground command was promoted into the background, and the deadline is
/// `promoted_at + timeout` — fixed at the promotion, not started when this
/// future happens to poll the signal, so a command finishing at that instant
/// is not killed by a later timer. `None` (explicit background/detached)
/// counts from `spawned_at`. A dropped signal (the foreground caller was
/// cancelled) arms nothing.
async fn run_with_deadline<F>(
    run: F,
    timeout: Option<Duration>,
    adopt: Option<tokio::sync::oneshot::Receiver<tokio::time::Instant>>,
) -> Result<F::Output, ()>
where
    F: std::future::Future,
{
    let spawned_at = tokio::time::Instant::now();
    let deadline = async move {
        let armed_at = match adopt {
            Some(adopt) => adopt.await.ok(),
            None => Some(spawned_at),
        };
        match (armed_at, timeout) {
            (Some(armed_at), Some(timeout)) => tokio::time::sleep_until(armed_at + timeout).await,
            _ => std::future::pending().await,
        }
    };
    tokio::pin!(run, deadline);
    tokio::select! {
        // A command that finished at (or before) the deadline wins the
        // tie: the deadline can only report a command that is still running.
        biased;
        result = run.as_mut() => Ok(result),
        _ = deadline.as_mut() => Err(()),
    }
}

/// Run a shell command while optionally closing a background stall monitor's
/// eligibility at the exact child-process exit boundary. Output capture is
/// intentionally still joined afterward so inherited pipes continue draining.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_bash_with_stall_state(
    shell: &Shell,
    workspace: &Workspace,
    command: &str,
    timeout: Option<Duration>,
    protect_git: bool,
    process_group_slot: Option<Arc<AtomicI32>>,
    output_slot: Option<OutputSlot>,
    spool: Option<Arc<TaskSpool>>,
    sandbox: Option<&crate::config::Sandbox>,
    exit_slot: Option<ExitSlot>,
    stall_state: Option<Arc<std::sync::Mutex<super::background::MonitoredTaskState>>>,
    // `Some` for a foreground command: the configured `timeout` is not armed
    // until the caller promotes the command into the background. `None`
    // arms it at spawn (an explicit background/detached task).
    adopt: Option<tokio::sync::oneshot::Receiver<tokio::time::Instant>>,
) -> Result<String, String> {
    #[cfg(windows)]
    if let Some(policy) = sandbox {
        // Sandboxed Windows execution retains kill-on-timeout; auto-adoption is
        // intentionally deferred there (a foreground command runs through
        // `run_bash` directly), so no deferred deadline is ever passed here and
        // the shared threshold is not cross-platform.
        debug_assert!(adopt.is_none());
        return super::windows_sandbox::run(
            shell,
            workspace,
            command,
            timeout,
            protect_git,
            process_group_slot,
            output_slot,
            spool,
            policy,
            exit_slot,
            stall_state,
        )
        .await;
    }

    // Build the command: bare bash, or wrapped in bwrap when sandboxed (the
    // policy lives in `build_bwrap_plan`, shared with run_rust; network
    // defaults on). The plan's descriptor pins must stay alive until the
    // spawn below, so the plan is held here (never dropped with the match
    // arm) — for foreground and background calls alike.
    #[cfg(unix)]
    let (mut process, _plan) = match sandbox {
        Some(sandbox) => wrap_bash_command(shell, workspace, command, protect_git, sandbox)?,
        None => {
            let mut cmd = Command::new(&shell.executable);
            cmd.args(shell.command_args(command));
            (cmd, None)
        }
    };
    #[cfg(not(unix))]
    let mut process = {
        let mut cmd = Command::new(&shell.executable);
        cmd.args(shell.command_args(command));
        cmd
    };
    // stdin is /dev/null, never the agent's own descriptor: a command that
    // reads stdin must get EOF instead of blocking until its timeout on a
    // terminal (or a pipe) nobody will ever write to. `run_rust` does the
    // same.
    process
        .current_dir(workspace.root())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Force UTF-8 output from the shell and its children. On Linux this is
    // already the norm; on Windows (Git Bash) the default console codepage
    // is GBK/cp936, so without these the byte stream would be mis-decoded
    // by from_utf8_lossy downstream (mojibake on every command).
    process.env("LC_ALL", "C.UTF-8").env("LANG", "C.UTF-8");
    #[cfg(unix)]
    process.process_group(0);
    #[cfg(target_os = "linux")]
    if sandbox.is_none() && process_group_slot.is_some() {
        // PDEATHSIG is set in the forked child, where the parent-death race
        // can be closed by checking the parent again before exec.
        let expected_parent = rustix::process::getpid();
        // SAFETY: this closure performs only prctl and getppid syscalls before
        // exec; both are async-signal-safe and it captures no shared state.
        unsafe {
            process.pre_exec(move || {
                rustix::process::set_parent_process_death_signal(Some(
                    rustix::process::Signal::KILL,
                ))
                .map_err(std::io::Error::from)?;
                if rustix::process::getppid() != Some(expected_parent) {
                    return Err(rustix::io::Errno::CHILD.into());
                }
                Ok(())
            });
        }
    }
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(error) if sandbox.is_some() && error.kind() == std::io::ErrorKind::NotFound => {
            // Fail closed: if bwrap is configured but missing, return the
            // error so the model (or startup check) sees it.
            return Err(format!(
                "bwrap not found: sandbox requires bubblewrap (bwrap) to be installed: {error}"
            ));
        }
        Err(error) => return Err(format!("failed to start shell: {error}")),
    };
    #[cfg(unix)]
    let process_group = rustix::process::Pid::from_raw(
        child
            .id()
            .ok_or("bash exited before its process group was recorded")? as i32,
    )
    .ok_or("bash returned an invalid process id")?;
    #[cfg(windows)]
    let child_pid = child
        .id()
        .ok_or("bash exited before its pid was recorded")?;
    #[cfg(unix)]
    if let Some(slot) = &process_group_slot {
        slot.store(process_group.as_raw_nonzero().get(), Ordering::Release);
    }
    #[cfg(windows)]
    if let Some(slot) = &process_group_slot {
        // The registry's kill-on-drop reads this as a u32 pid on Windows.
        slot.store(child_pid as i32, Ordering::Release);
    }
    // Kills the process group (Unix) or the top-level process (Windows,
    // degraded) if this future is dropped mid-execution (e.g. the user
    // cancelled the turn).
    #[cfg(unix)]
    let mut cancel_guard = ProcessGroupGuard::armed(process_group);
    #[cfg(windows)]
    let mut cancel_guard = ProcessGroupGuard::armed(child_pid);
    let stdout = child.stdout.take().ok_or("failed to capture stdout")?;
    let stderr = child.stderr.take().ok_or("failed to capture stderr")?;
    // The capture state lives OUTSIDE `run`: a deadline drops the run future,
    // but everything its captures already read stays here. In particular a
    // stream that hits EOF early keeps its output while the other stream (or
    // the process itself) is still running.
    let mut stdout_capture = Captured::default();
    let mut stderr_capture = Captured::default();
    let run = async {
        let wait = async {
            let result = child.wait().await;
            // Process exit ends stall-warning eligibility immediately. The
            // capture futures below still drain inherited pipes afterward.
            if let Some(state) = &stall_state {
                state.lock().unwrap().eligible = false;
            }
            result
        };
        let (stdout_result, stderr_result, status) = tokio::join!(
            capture_into(
                stdout,
                output_slot.clone(),
                spool.clone(),
                BASH_CAPTURE,
                &mut stdout_capture,
            ),
            capture_into(
                stderr,
                output_slot,
                spool,
                BASH_CAPTURE,
                &mut stderr_capture
            ),
            wait
        );
        stdout_result?;
        stderr_result?;
        status
    };
    let status = match run_with_deadline(run, timeout, adopt).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => return Err(format!("shell I/O failed: {error}")),
        Err(()) => {
            // Timeout wins the race with the monitor: close the gate
            // before any kill/wait cleanup can yield another Notice.
            if let Some(state) = &stall_state {
                state.lock().unwrap().eligible = false;
            }
            #[cfg(unix)]
            let (kill_error, group_gone) = match rustix::process::kill_process_group(
                process_group,
                rustix::process::Signal::KILL,
            ) {
                Ok(()) => (None, false),
                // The group is already gone: there is nothing left to kill.
                Err(rustix::io::Errno::SRCH) => (None, true),
                Err(error) => (Some(error), false),
            };
            // A killed child still has to be reaped; on Unix the wait result
            // decides whether the armed guard may be disarmed below.
            #[cfg(unix)]
            let reaped = child.wait().await.is_ok();
            #[cfg(not(unix))]
            let _ = child.kill().await;
            #[cfg(not(unix))]
            let _ = child.wait().await;
            if let Some(slot) = &process_group_slot {
                slot.store(0, Ordering::Release);
            }
            if let Some(slot) = &exit_slot {
                *slot.lock().unwrap() = TaskExit {
                    exit_code: None,
                    signal: Some("SIGKILL".into()),
                    status: Some("killed".into()),
                    cancellation_source: Some(CancellationSource::System),
                };
            }
            #[cfg(unix)]
            if let Some(error) = kill_error {
                return Err(format!("failed to kill bash process group: {error}"));
            }
            // The group is dead (kill succeeded, or it was already gone) and
            // the child reaped: the armed guard must not kill a pid the OS may
            // already have recycled. A failed kill or wait leaves it armed so
            // Drop retries the cleanup (Windows keeps its handle-based drop).
            #[cfg(unix)]
            if group_gone || reaped {
                cancel_guard.disarm();
            }
            // The run future is gone, but the captured output is not: render
            // what was read before the deadline (truncated streams keep the
            // same recoverable-log hint as a normal completion).
            finalize_captured(&mut stdout_capture);
            finalize_captured(&mut stderr_capture);
            let mut text = format_output(None, &stdout_capture, &stderr_capture);
            append_full_output_log(
                workspace,
                command,
                &stdout_capture,
                &stderr_capture,
                &mut text,
            );
            text.push_str(&format!(
                "\n[command timed out after {} seconds]",
                timeout.unwrap_or_default().as_secs_f64()
            ));
            return Err(text);
        }
    };
    #[cfg(any(unix, windows))]
    cancel_guard.disarm();
    if let Some(slot) = &process_group_slot {
        slot.store(0, Ordering::Release);
    }
    // Structured exit metadata via the out-slot (background tasks only):
    // the human-readable text below stays the model-visible wire format,
    // and the structured fields ride along as durable trace metadata.
    if let Some(slot) = &exit_slot {
        *slot.lock().unwrap() = TaskExit {
            exit_code: status.code(),
            signal: exit_signal_name(&status),
            status: Some(exit_status_label(&status).to_owned()),
            cancellation_source: None,
        };
    }
    let mut text = format_output(status.code(), &stdout_capture, &stderr_capture);
    append_full_output_log(
        workspace,
        command,
        &stdout_capture,
        &stderr_capture,
        &mut text,
    );
    if status.success() {
        Ok(text)
    } else {
        Err(text)
    }
}

/// Per-stream output budget shown to the model (unchanged semantics: with
/// stdout and stderr the worst case is still ~2 × OUTPUT_LIMIT bytes).
/// The budget is split head + tail so the *end* of a stream — where build
/// and test errors almost always land — survives truncation.
/// `HEAD_LIMIT` (48 KiB) keeps the beginning (command echo, early progress);
/// `TAIL_LIMIT` (16 KiB) keeps the final lines, which are the useful ones
/// for a failed command.
pub(super) const HEAD_LIMIT: usize = 48 * 1024;
pub(super) const TAIL_LIMIT: usize = 16 * 1024;
/// Upper bound on the full output retained in memory per stream for
/// truncated-output persistence (see [`persist_full_output`]). Always
/// retaining up to 2 × `FULL_LIMIT` bytes is cheap for typical command output
/// and avoids a spool-file round trip; a stream longer than this only gets its
/// first `FULL_LIMIT` bytes written to the log.
pub(super) const FULL_LIMIT: usize = 16 * 1024 * 1024;

/// Per-stream capture budget `(head, tail, output cap, full cap)`.
pub(super) type CaptureLimits = (usize, usize, usize, usize);

pub(super) const BASH_CAPTURE: CaptureLimits = (HEAD_LIMIT, TAIL_LIMIT, OUTPUT_LIMIT, FULL_LIMIT);

/// run_rust per-stage capture: first 24 KiB and last 8 KiB per stream kept.
pub(super) const RUST_CAPTURE: CaptureLimits = (24 * 1024, 8 * 1024, 32 * 1024, FULL_LIMIT);

#[derive(Default)]
pub(super) struct Captured {
    /// Head segment: the first `HEAD_LIMIT` bytes of the stream (the whole
    /// stream when `total ≤ HEAD_LIMIT`). When `truncated`, its end is
    /// trimmed to a UTF-8 char boundary so the seam never renders a half
    /// character; when not truncated the bytes are kept raw so the exact
    /// stream can be glued back together with the tail window.
    pub(super) bytes: Vec<u8>,
    /// Tail segment: the last `TAIL_LIMIT` bytes, rendered after the
    /// truncation marker; only meaningful when `truncated`.
    pub(super) tail: Vec<u8>,
    /// Total bytes read from the stream (before head/tail alignment).
    pub(super) total: usize,
    pub(super) truncated: bool,
    /// Complete stream up to `FULL_LIMIT` bytes, retained so a truncated
    /// command's output can be persisted to a log file.
    pub(super) full: Vec<u8>,
}

/// Capture a reader directly with the bash budget (test-only: a command's
/// capture goes through [`capture_into`] so a timeout can still report it).
#[cfg(test)]
pub(super) async fn capture(
    reader: impl AsyncRead + Unpin,
    slot: Option<OutputSlot>,
    spool: Option<Arc<TaskSpool>>,
) -> std::io::Result<Captured> {
    capture_with(reader, slot, spool, BASH_CAPTURE).await
}

pub(super) async fn capture_with(
    reader: impl AsyncRead + Unpin,
    slot: Option<OutputSlot>,
    spool: Option<Arc<TaskSpool>>,
    limits: CaptureLimits,
) -> std::io::Result<Captured> {
    let mut captured = Captured::default();
    capture_into(reader, slot, spool, limits, &mut captured).await?;
    Ok(captured)
}

/// Read `reader` to EOF into `captured`, feeding each chunk to the panel slot
/// and full spool as it arrives. The CALLER owns `captured`: dropping this
/// future (a deadline) leaves everything already read behind.
async fn capture_into(
    mut reader: impl AsyncRead + Unpin,
    slot: Option<OutputSlot>,
    spool: Option<Arc<TaskSpool>>,
    limits: CaptureLimits,
    captured: &mut Captured,
) -> std::io::Result<()> {
    let mut buffer = [0; 8192];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let data = &buffer[..count];
        super::background::TaskSpool::capture_append(slot.as_ref(), spool.as_ref(), data);
        absorb(captured, data, limits);
    }
    finalize_captured(captured);
    Ok(())
}

/// Feed one read chunk into `captured` under `limits`.
fn absorb(captured: &mut Captured, data: &[u8], limits: CaptureLimits) {
    let (head_limit, tail_limit, output_limit, full_limit) = limits;
    captured.total += data.len();
    // Full output for potential truncated-output persistence, capped at full_limit.
    if captured.full.len() < full_limit {
        let room = full_limit - captured.full.len();
        captured
            .full
            .extend_from_slice(&data[..data.len().min(room)]);
    }
    if captured.bytes.len() < head_limit {
        let room = head_limit - captured.bytes.len();
        captured
            .bytes
            .extend_from_slice(&data[..data.len().min(room)]);
    }
    // Tail: rolling window of the last tail_limit bytes.
    captured.tail.extend_from_slice(data);
    if captured.tail.len() > tail_limit {
        let excess = captured.tail.len() - tail_limit;
        captured.tail.drain(..excess);
    }
    captured.truncated |= captured.total > output_limit;
}

/// Align both head/tail seams to UTF-8 char boundaries so a truncated render
/// never splits a multibyte character (which would show an extra U+FFFD).
fn finalize_captured(captured: &mut Captured) {
    if captured.truncated {
        let keep = utf8_back_boundary(&captured.bytes, captured.bytes.len());
        captured.bytes.truncate(keep);
        let skip = utf8_front_boundary(&captured.tail, 0);
        if skip > 0 {
            captured.tail.drain(..skip);
        }
    }
}

pub(super) fn format_output(code: Option<i32>, stdout: &Captured, stderr: &Captured) -> String {
    format!(
        "exit code: {}\nstdout:\n{}\nstderr:\n{}",
        code.map_or_else(|| "signal".into(), |code| code.to_string()),
        render_stream(stdout),
        render_stream(stderr)
    )
}

/// Structured status label for the exit out-slot: exit 0 → "completed", a
/// non-zero exit code → "failed", a signal death → "killed". Mirrors the
/// "exit code: N" / "exit code: signal" text in [`format_output`] without
/// changing that model-visible wire text.
pub(super) fn exit_status_label(status: &std::process::ExitStatus) -> &'static str {
    if status.success() {
        "completed"
    } else if status.code().is_some() {
        "failed"
    } else {
        "killed"
    }
}

/// Human-readable signal name for a signal-killed exit status; `None` for
/// normal (exit-code) completions. Linux signal numbers (this project's
/// primary target); unknown numbers fall back to "signal N".
#[cfg(unix)]
pub(super) fn exit_signal_name(status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(signal_name)
}

#[cfg(not(unix))]
pub(super) fn exit_signal_name(_status: &std::process::ExitStatus) -> Option<String> {
    None
}

/// Map a raw signal number to its conventional name (Linux table).
#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    const NAMES: &[(i32, &str)] = &[
        (1, "SIGHUP"),
        (2, "SIGINT"),
        (3, "SIGQUIT"),
        (4, "SIGILL"),
        (5, "SIGTRAP"),
        (6, "SIGABRT"),
        (7, "SIGBUS"),
        (8, "SIGFPE"),
        (9, "SIGKILL"),
        (10, "SIGUSR1"),
        (11, "SIGSEGV"),
        (12, "SIGUSR2"),
        (13, "SIGPIPE"),
        (14, "SIGALRM"),
        (15, "SIGTERM"),
        (17, "SIGCHLD"),
        (18, "SIGCONT"),
        (19, "SIGSTOP"),
        (20, "SIGTSTP"),
        (23, "SIGURG"),
        (24, "SIGXCPU"),
        (25, "SIGXFSZ"),
        (26, "SIGVTALRM"),
        (27, "SIGPROF"),
        (28, "SIGWINCH"),
        (31, "SIGSYS"),
    ];
    NAMES
        .iter()
        .find(|(number, _)| *number == signal)
        .map(|(_, name)| (*name).to_owned())
        .unwrap_or_else(|| format!("signal {signal}"))
}

/// Render one captured stream: the full text when it fit within the budget,
/// otherwise `head … [truncated: N bytes omitted] … tail`.
pub(super) fn render_stream(captured: &Captured) -> String {
    if !captured.truncated {
        // The whole stream fits: `bytes` holds the first min(total,
        // HEAD_LIMIT) bytes and anything past HEAD_LIMIT is a suffix of the
        // rolling tail window, so gluing them back reproduces the exact
        // stream (no lossy conversion in between).
        let mut out = captured.bytes.clone();
        if captured.total > out.len() {
            let rest = captured.total - out.len();
            let start = captured.tail.len().saturating_sub(rest);
            out.extend_from_slice(&captured.tail[start..]);
        }
        return String::from_utf8_lossy(&out).into_owned();
    }
    let omitted = captured
        .total
        .saturating_sub(captured.bytes.len() + captured.tail.len());
    format!(
        "{}\n[truncated: {} bytes omitted]\n{}",
        String::from_utf8_lossy(&captured.bytes),
        omitted,
        String::from_utf8_lossy(&captured.tail)
    )
}

/// Largest index ≤ `len` on a UTF-8 char boundary: walks back over the
/// continuation bytes of a multibyte char split by the cut and drops the
/// char's leading byte too when the char is incomplete. Walks at most 3
/// bytes, so it is O(1).
pub(super) fn utf8_back_boundary(bytes: &[u8], len: usize) -> usize {
    let mut pos = len;
    while pos > 0 && (bytes[pos - 1] & 0xC0) == 0x80 {
        pos -= 1;
    }
    if pos == 0 {
        return 0;
    }
    let lead = bytes[pos - 1];
    let conts = len - pos;
    let needed = match lead {
        0xC0..=0xDF => 1,
        0xE0..=0xEF => 2,
        0xF0..=0xF7 => 3,
        _ => 0,
    };
    if conts < needed { pos - 1 } else { len }
}

/// Smallest index ≥ `offset` on a UTF-8 char boundary: skips at most 3
/// leading continuation bytes when the tail window starts mid-character.
pub(super) fn utf8_front_boundary(bytes: &[u8], offset: usize) -> usize {
    let mut pos = offset;
    let max = (offset + 3).min(bytes.len());
    while pos < max && (bytes[pos] & 0xC0) == 0x80 {
        pos += 1;
    }
    pos
}

/// Persist capped full output whose displayed text was truncated, to
/// `<workspace>/.e-agent/logs/bash-{timestamp}-{sequence}-{slug}.log`, and
/// return the path so the result can hint `[full output: …]` and the model can
/// `read_file` the log. Returns `None` when nothing could be written (I/O
/// error — e.g. a read-only workspace). The sequence avoids overwriting logs
/// from commands that complete within the same timestamp.
/// Memory trade-off: `capture` always retains up to `FULL_LIMIT` bytes per
/// stream so the full text is available here without re-running the command;
/// streams longer than the cap are truncated in the log with a note.
pub(super) fn persist_full_output(
    workspace_root: &std::path::Path,
    command: &str,
    stdout: &Captured,
    stderr: &Captured,
) -> Option<std::path::PathBuf> {
    static LOG_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    let logs_dir = workspace_root.join(".e-agent").join("logs");
    std::fs::create_dir_all(&logs_dir).ok()?;
    let path = logs_dir.join(format!(
        "bash-{}-{:016x}-{}.log",
        chrono::Local::now().format("%Y%m%d-%H%M%S%.9f"),
        LOG_SEQUENCE.fetch_add(1, Ordering::Relaxed),
        command_slug(command)
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .ok()?;
    write!(file, "$ {command}\n--- stdout ---\n").ok()?;
    file.write_all(&stdout.full).ok()?;
    if stdout.total > stdout.full.len() {
        writeln!(file, "\n[stdout log capped at {} bytes]", stdout.full.len()).ok()?;
    }
    file.write_all(b"\n--- stderr ---\n").ok()?;
    file.write_all(&stderr.full).ok()?;
    if stderr.total > stderr.full.len() {
        writeln!(file, "\n[stderr log capped at {} bytes]", stderr.full.len()).ok()?;
    }
    file.write_all(b"\n").ok()?;
    Some(path)
}

/// Append the `[full output: …]` hint when a stream's visible projection was
/// truncated, persisting the retained full bytes to a log the model can
/// `read_file`. Archive errors deliberately leave the result unchanged: a
/// successful command must remain successful when its log cannot be written.
fn append_full_output_log(
    workspace: &Workspace,
    command: &str,
    stdout: &Captured,
    stderr: &Captured,
    text: &mut String,
) {
    if (stdout.truncated || stderr.truncated)
        && let Some(path) = persist_full_output(workspace.root(), command, stdout, stderr)
    {
        text.push_str(&format!("\n[full output: {}]", path.display()));
    }
}

/// Filesystem-safe short slug for log filenames derived from the command
/// (e.g. `cargo test -- --nocapture` → `cargo_test_nocapture`; falls back to
/// `bash` for commands without any alphanumerics).
fn command_slug(command: &str) -> String {
    let mut slug = String::new();
    let mut prev_sep = true;
    for c in command.chars().take(64) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
            prev_sep = false;
        } else if !prev_sep {
            slug.push('_');
            prev_sep = true;
        }
    }
    let slug = slug.trim_matches('_').to_string();
    if slug.is_empty() {
        "bash".to_string()
    } else {
        slug
    }
}
