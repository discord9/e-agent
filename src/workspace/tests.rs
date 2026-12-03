use super::*;
use std::fs;

#[cfg(target_os = "linux")]
#[test]
fn android_openat_write_helpers_preserve_capability_and_nofollow_rules() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let outside = temp.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("sentinel"), "unchanged").unwrap();
    let dir = Dir::open_ambient_dir(&root, ambient_authority()).unwrap();

    secure_dir_write_android_impl(&dir, Path::new("item"), b"initial", WriteMode::Replace).unwrap();
    secure_dir_write_android_impl(
        &dir,
        Path::new("nested/item"),
        b"nested",
        WriteMode::Replace,
    )
    .unwrap();
    secure_dir_write_android_impl(
        &dir,
        Path::new("nested/item"),
        &vec![b'x'; 1024 * 1024],
        WriteMode::Replace,
    )
    .unwrap();
    assert_eq!(
        fs::read(root.join("nested/item")).unwrap(),
        vec![b'x'; 1024 * 1024]
    );
    secure_dir_write_android_impl(&dir, Path::new("item"), b"", WriteMode::Replace).unwrap();
    assert_eq!(fs::read(root.join("item")).unwrap(), b"");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&outside, root.join("escape")).unwrap();
        symlink(root.join("nested"), root.join("internal-parent-link")).unwrap();
        symlink(root.join("item"), root.join("internal-final-link")).unwrap();
        symlink("missing", root.join("dangling")).unwrap();
        symlink(outside.join("sentinel"), root.join("final-link")).unwrap();
        assert!(
            secure_dir_write_android_impl(
                &dir,
                Path::new("escape/sentinel"),
                b"bad",
                WriteMode::Replace
            )
            .is_err()
        );
        assert!(
            secure_dir_write_android_impl(
                &dir,
                Path::new("internal-parent-link/child"),
                b"bad",
                WriteMode::Replace
            )
            .is_err()
        );
        assert!(
            secure_dir_write_android_impl(
                &dir,
                Path::new("internal-final-link"),
                b"bad",
                WriteMode::Replace
            )
            .is_err()
        );
        assert!(
            secure_dir_write_android_impl(
                &dir,
                Path::new("dangling/file"),
                b"bad",
                WriteMode::Replace
            )
            .is_err()
        );
        assert!(
            secure_dir_write_android_impl(
                &dir,
                Path::new("final-link"),
                b"bad",
                WriteMode::Replace
            )
            .is_err()
        );
        assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"unchanged");
    }
    assert!(
        secure_dir_write_android_impl(&dir, Path::new("../outside"), b"bad", WriteMode::Replace)
            .is_err()
    );
    assert!(
        secure_dir_write_android_impl(&dir, Path::new("/tmp/outside"), b"bad", WriteMode::Replace)
            .is_err()
    );
    assert!(
        secure_dir_write_android_impl(&dir, Path::new("nested"), b"bad", WriteMode::Replace)
            .is_err()
    );
}

/// The deprecated-API-safe Android write path also honors the exclusive
/// `WriteMode::CreateNew` contract `write_new` relies on: an existing entry
/// (file or symlink) is never replaced, and a fresh path is created.
#[cfg(target_os = "linux")]
#[test]
fn android_impl_create_new_is_exclusive() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Dir::open_ambient_dir(temp.path(), ambient_authority()).unwrap();
    secure_dir_write_android_impl(&dir, Path::new("new.png"), b"one", WriteMode::CreateNew)
        .unwrap();
    assert_eq!(fs::read(temp.path().join("new.png")).unwrap(), b"one");
    let error =
        secure_dir_write_android_impl(&dir, Path::new("new.png"), b"two", WriteMode::CreateNew)
            .unwrap_err();
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(fs::read(temp.path().join("new.png")).unwrap(), b"one");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("new.png", temp.path().join("link.png")).unwrap();
        let error = secure_dir_write_android_impl(
            &dir,
            Path::new("link.png"),
            b"two",
            WriteMode::CreateNew,
        )
        .unwrap_err();
        assert!(error.contains("already exists"), "{error}");
        // The symlink target is untouched: O_EXCL never follows it.
        assert_eq!(fs::read(temp.path().join("new.png")).unwrap(), b"one");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn android_nofollow_helpers_open_pinned_git_paths() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join(".git/worktrees/child")).unwrap();
    fs::create_dir_all(root.join("outside/worktrees/child")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("outside"), root.join("alias")).unwrap();
    fs::write(root.join(".git/worktrees/child/index"), "index").unwrap();
    fs::write(root.join(".git-pointer"), "gitdir: path\n").unwrap();
    let dir = Dir::open_ambient_dir(&root, ambient_authority()).unwrap();
    let opened = android_open_dir_nofollow_impl(&dir, Path::new(".git/worktrees/child")).unwrap();
    assert!(
        android_open_regular_file_nofollow_impl(&dir, Path::new(".git-pointer"))
            .unwrap()
            .is_some()
    );
    assert!(
        android_open_regular_file_nofollow_impl(&dir, Path::new("missing"))
            .unwrap()
            .is_none()
    );
    assert!(android_open_dir_nofollow_impl(&dir, Path::new(".git-pointer")).is_err());
    assert!(android_open_dir_nofollow_impl(&dir, Path::new("../outside")).is_err());
    assert!(android_open_dir_nofollow_impl(&dir, Path::new("alias/worktrees/child")).is_err());
    drop(opened);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn android_helpers_survive_openat2_seccomp_trap() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const CHILD: &str = "E_AGENT_OPENAT2_TRAP_CHILD";
    if let Some(mode) = std::env::var_os(CHILD) {
        if mode == "raw" {
            unsafe {
                install_openat2_trap();
                raw_openat2_probe();
            }
            panic!("raw openat2 did not receive SIGSYS");
        }
        unsafe {
            install_openat2_trap();
            let temp = tempfile::tempdir().unwrap();
            let dir = Dir::open_ambient_dir(temp.path(), ambient_authority()).unwrap();
            secure_dir_write_android_impl(
                &dir,
                Path::new("root/nested/file"),
                &vec![b'z'; 1024 * 1024],
                WriteMode::Replace,
            )
            .unwrap();
            assert_eq!(
                fs::read(temp.path().join("root/nested/file")).unwrap(),
                vec![b'z'; 1024 * 1024]
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::symlink;
                fs::create_dir(temp.path().join("internal")).unwrap();
                symlink(temp.path().join("internal"), temp.path().join("alias")).unwrap();
                assert!(
                    secure_dir_write_android_impl(
                        &dir,
                        Path::new("alias/fail"),
                        b"x",
                        WriteMode::Replace
                    )
                    .is_err()
                );
                symlink(
                    temp.path().join("internal/missing"),
                    temp.path().join("dangling"),
                )
                .unwrap();
                assert!(
                    secure_dir_write_android_impl(
                        &dir,
                        Path::new("dangling"),
                        b"x",
                        WriteMode::Replace
                    )
                    .is_err()
                );
            }
            fs::create_dir_all(temp.path().join(".git/worktrees/child")).unwrap();
            fs::write(temp.path().join(".git/worktrees/child/index"), b"index").unwrap();
            assert!(
                android_open_dir_nofollow_impl(&dir, Path::new(".git/worktrees/child")).is_ok()
            );
            let fifo = temp.path().join(".git-fifo");
            assert!(
                Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                android_open_regular_file_nofollow_impl(&dir, Path::new(".git-fifo"))
                    .unwrap()
                    .is_none()
            );
            return;
        }
    }
    let raw = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "workspace::tests::android_helpers_survive_openat2_seccomp_trap",
            "--nocapture",
        ])
        .env(CHILD, "raw")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(
        raw.signal(),
        Some(31),
        "raw openat2 syscall should be trapped by SIGSYS"
    );

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "workspace::tests::android_helpers_survive_openat2_seccomp_trap",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "seccomp child failed: {status}");
            break;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("seccomp child exceeded timeout");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe fn install_openat2_trap() {
    use std::ffi::c_void;
    #[repr(C)]
    struct Filter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }
    #[repr(C)]
    struct Program {
        len: u16,
        filter: *const Filter,
    }
    unsafe extern "C" {
        fn prctl(option: i32, ...) -> i32;
    }
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JMP_JEQ_K: u16 = 0x15;
    const BPF_RET_K: u16 = 0x06;
    const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const FILTER: [Filter; 4] = [
        Filter {
            code: BPF_LD_W_ABS,
            jt: 0,
            jf: 0,
            k: 0,
        },
        Filter {
            code: BPF_JMP_JEQ_K,
            jt: 0,
            jf: 1,
            k: 437,
        },
        Filter {
            code: BPF_RET_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_TRAP,
        },
        Filter {
            code: BPF_RET_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ALLOW,
        },
    ];
    let program = Program {
        len: FILTER.len() as u16,
        filter: FILTER.as_ptr(),
    };
    assert_eq!(unsafe { prctl(38, 1, 0, 0, 0) }, 0, "PR_SET_NO_NEW_PRIVS");
    assert_eq!(
        unsafe { prctl(22, 2, &program as *const Program as *const c_void) },
        0,
        "PR_SET_SECCOMP"
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe fn raw_openat2_probe() {
    unsafe extern "C" {
        fn syscall(number: i64, ...) -> i64;
    }
    let path = b".\0";
    let _ = unsafe { syscall(437, -100i32, path.as_ptr(), std::ptr::null::<u8>(), 0u32) };
}

#[test]
fn linked_worktree_metadata_requires_authorized_literal_admin_path() {
    let temp = tempfile::tempdir().unwrap();
    let main = temp.path().join("main");
    let child = main.join("child");
    let admin = main.join(".git/worktrees/child");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir_all(&admin).unwrap();
    fs::write(child.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    let caller = Workspace::new(&main).unwrap();
    let child_workspace = caller
        .reroot(&child)
        .unwrap()
        .derive_child_linked_metadata(&caller)
        .unwrap();
    assert_eq!(
        child_workspace.linked_metadata().unwrap().path,
        main.join(".git")
    );
    assert!(child_workspace.write(".git", "no").is_err());
    assert!(
        child_workspace
            .write(admin.join("index").to_str().unwrap(), "no")
            .is_err()
    );

    fs::write(child.join(".git"), "not a git pointer\n").unwrap();
    assert!(
        caller
            .reroot(&child)
            .unwrap()
            .derive_child_linked_metadata(&caller)
            .unwrap()
            .linked_metadata()
            .is_none()
    );

    fs::write(
        child.join(".git"),
        format!("gitdir: {}/../outside\n", admin.display()),
    )
    .unwrap();
    assert!(
        caller
            .reroot(&child)
            .unwrap()
            .derive_child_linked_metadata(&caller)
            .is_err()
    );

    let outside = temp.path().join("outside/.git/worktrees/child");
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        child.join(".git"),
        format!("gitdir: {}\n", outside.display()),
    )
    .unwrap();
    assert!(
        caller
            .reroot(&child)
            .unwrap()
            .derive_child_linked_metadata(&caller)
            .is_err()
    );

    fs::write(child.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    fs::write(admin.join("index"), "index").unwrap();
    // Canonical self grants remain permitted: protected file-tool paths are
    // denied explicitly and bwrap's final descriptor overlay is read-only.
    for (case, writable) in [
        main.clone(),
        main.join(".git"),
        child.join(".git"),
        admin.join("index"),
    ]
    .into_iter()
    .enumerate()
    {
        let policy = crate::config::Sandbox {
            writable_paths: vec![writable.display().to_string()],
            ..Default::default()
        };
        let granted = Workspace::new(&main)
            .unwrap()
            .with_external_roots(&policy)
            .unwrap();
        let derived = granted
            .reroot(&child)
            .unwrap()
            .derive_child_linked_metadata(&granted)
            .unwrap_or_else(|error| panic!("canonical grant case {case}: {error}"));
        assert!(
            derived
                .write(main.join(".git/config").to_str().unwrap(), "no")
                .is_err()
        );
    }
    fs::write(child.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();

    let alias_policy = crate::config::Sandbox {
        writable_mounts: vec![(
            main.join(".git").display().to_string(),
            temp.path().join("alias").display().to_string(),
        )],
        ..Default::default()
    };
    let aliased = Workspace::new(&main)
        .unwrap()
        .with_external_roots(&alias_policy)
        .unwrap();
    assert!(
        aliased
            .reroot(&child)
            .unwrap()
            .derive_child_linked_metadata(&aliased)
            .is_err()
    );

    #[cfg(unix)]
    {
        // A forged FIFO must not block pointer discovery; use a bounded
        // thread receive so a regression cannot stall the suite.
        let fifo = child.join(".git");
        fs::remove_file(&fifo).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let root = main.clone();
        let nested = child.clone();
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let caller = Workspace::new(root).unwrap();
            let _ = caller
                .reroot(nested)
                .unwrap()
                .derive_child_linked_metadata(&caller);
            sent.send(()).unwrap();
        });
        received
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        fs::remove_file(child.join(".git")).unwrap();
        fs::write(child.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();

        use std::os::unix::fs::symlink;
        let other = main.join(".git/worktrees/other");
        fs::create_dir_all(&other).unwrap();
        fs::remove_dir_all(&admin).unwrap();
        symlink(&other, &admin).unwrap();
        fs::write(child.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        assert!(
            caller
                .reroot(&child)
                .unwrap()
                .derive_child_linked_metadata(&caller)
                .is_err()
        );
    }
}

#[test]
fn rejects_parent_absolute_and_current_directory_paths() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    assert!(workspace.write("../outside", "no").is_err());
    assert!(workspace.write("/tmp/outside", "no").is_err());
    assert!(workspace.write("./file", "no").is_err());
}

#[test]
fn absolute_paths_inside_workspace_are_treated_as_relative() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let file = temp.path().join("nested/file");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "content").unwrap();

    // Read via absolute path: succeeds with the correct content.
    assert_eq!(workspace.read(file.to_str().unwrap()).unwrap(), b"content");
    assert_eq!(
        workspace.read_to_string(file.to_str().unwrap()).unwrap(),
        "content"
    );
    assert_eq!(
        workspace
            .try_read_to_string(file.to_str().unwrap())
            .unwrap(),
        Some("content".to_owned())
    );
    // A missing absolute path inside the workspace maps to `None`, not an
    // external-root error (write_file's undo snapshot relies on this).
    assert_eq!(
        workspace
            .try_read_to_string(temp.path().join("missing").to_str().unwrap())
            .unwrap(),
        None
    );

    // Write via absolute path inside the workspace: succeeds.
    workspace
        .write(temp.path().join("new/file").to_str().unwrap(), "written")
        .unwrap();
    assert_eq!(fs::read(temp.path().join("new/file")).unwrap(), b"written");
    // And remove_file via absolute path inside the workspace works too.
    workspace
        .remove_file(temp.path().join("new/file").to_str().unwrap())
        .unwrap();
    assert!(!temp.path().join("new/file").exists());
}

#[test]
fn absolute_paths_escaping_or_outside_workspace_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    fs::create_dir_all(&workspace_dir).unwrap();
    let workspace = Workspace::new(&workspace_dir).unwrap();

    // `..` escaping out of the root via an absolute path is rejected
    // (component-validation or external-root error, never a panic).
    let escape = workspace_dir.join("sub/../../outside");
    assert!(workspace.read(escape.to_str().unwrap()).is_err());
    assert!(workspace.write(escape.to_str().unwrap(), "no").is_err());
    // Lexical `..` that stays inside the root is rejected as well: the
    // remainder must contain only normal components.
    let inside = workspace_dir.join("sub/../file");
    assert!(workspace.read(inside.to_str().unwrap()).is_err());

    // Absolute paths outside the workspace are still rejected with the
    // external-root error message.
    let outside = temp.path().join("outside");
    let error = workspace.read(outside.to_str().unwrap()).unwrap_err();
    assert!(error.contains("authorized external root"));
}

#[test]
fn external_directories_and_exact_files_enforce_permissions() {
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let readable = temp.path().join("readable");
    let writable = temp.path().join("writable");
    fs::create_dir_all(&workspace_dir).unwrap();
    fs::create_dir_all(&readable).unwrap();
    fs::create_dir_all(&writable).unwrap();
    fs::write(readable.join("input"), "read").unwrap();
    let exact = temp.path().join("exact");
    fs::write(&exact, "old").unwrap();
    let policy = crate::config::Sandbox {
        readable_paths: vec![readable.to_string_lossy().into_owned()],
        writable_paths: vec![
            writable.to_string_lossy().into_owned(),
            exact.to_string_lossy().into_owned(),
        ],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    assert_eq!(
        workspace
            .read(readable.join("input").to_str().unwrap())
            .unwrap(),
        b"read"
    );
    assert!(
        workspace
            .write(readable.join("input").to_str().unwrap(), "no")
            .is_err()
    );
    workspace
        .write(writable.join("new/leaf").to_str().unwrap(), "new")
        .unwrap();
    assert_eq!(fs::read(writable.join("new/leaf")).unwrap(), b"new");
    workspace.write(exact.to_str().unwrap(), "changed").unwrap();
    assert_eq!(fs::read(&exact).unwrap(), b"changed");
    assert!(
        workspace
            .read(temp.path().join("sibling").to_str().unwrap())
            .is_err()
    );
}

#[test]
fn policy_file_is_readable_but_not_writable() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join(".e-agent")).unwrap();
    fs::write(temp.path().join(".e-agent/config.toml"), "[sandbox]\n").unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    assert_eq!(
        workspace.read_to_string(".e-agent/config.toml").unwrap(),
        "[sandbox]\n"
    );
    let error = workspace.write(".e-agent/config.toml", "no").unwrap_err();
    assert!(error.contains("controls sandbox and file capabilities"));
}

#[test]
fn exact_file_handle_is_serialized_across_clones() {
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    fs::create_dir(&workspace_dir).unwrap();
    let exact = temp.path().join("exact");
    let initial = vec![b'x'; 32 * 1024];
    fs::write(&exact, &initial).unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![exact.to_str().unwrap().to_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    let mut readers = Vec::new();
    for _ in 0..8 {
        let workspace = workspace.clone();
        let path = exact.to_str().unwrap().to_owned();
        let expected = initial.clone();
        readers.push(std::thread::spawn(move || {
            for _ in 0..50 {
                assert_eq!(workspace.read(&path).unwrap(), expected);
            }
        }));
    }
    for reader in readers {
        reader.join().unwrap();
    }

    let one = vec![b'a'; 20_001];
    let two = vec![b'b'; 30_003];
    let first = workspace.clone();
    let first_path = exact.to_str().unwrap().to_owned();
    let first_payload = one.clone();
    let t1 = std::thread::spawn(move || first.write(&first_path, first_payload).unwrap());
    let second = workspace.clone();
    let second_path = exact.to_str().unwrap().to_owned();
    let second_payload = two.clone();
    let t2 = std::thread::spawn(move || second.write(&second_path, second_payload).unwrap());
    t1.join().unwrap();
    t2.join().unwrap();
    let final_content = fs::read(&exact).unwrap();
    assert!(final_content == one || final_content == two);
}

#[test]
fn reroot_preserves_external_roots_and_ignores_local_policy() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("parent");
    let custom = parent.join("custom");
    let external = temp.path().join("external");
    fs::create_dir_all(custom.join(".e-agent")).unwrap();
    fs::create_dir(&external).unwrap();
    fs::write(external.join("visible"), "yes").unwrap();
    fs::write(
        custom.join(".e-agent/config.toml"),
        "[sandbox]\nreadable_paths = [\"/unauthorized\"]\n",
    )
    .unwrap();
    let policy = crate::config::Sandbox {
        readable_paths: vec![external.to_str().unwrap().to_owned()],
        ..Default::default()
    };
    let parent = Workspace::new(&parent)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    let custom = parent.reroot(&custom).unwrap();
    assert_eq!(
        custom
            .read(external.join("visible").to_str().unwrap())
            .unwrap(),
        b"yes"
    );
    assert!(custom.read("/unauthorized").is_err());
}

#[test]
fn reroot_is_limited_to_existing_writable_authority() {
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let child = workspace_dir.join("child");
    let writable = temp.path().join("writable");
    let readable = temp.path().join("readable");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir(&writable).unwrap();
    fs::create_dir(&readable).unwrap();
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&crate::config::Sandbox {
            writable_paths: vec![writable.to_string_lossy().into_owned()],
            readable_paths: vec![readable.to_string_lossy().into_owned()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(workspace.reroot(&child).unwrap().root(), child);
    assert_eq!(workspace.reroot(&writable).unwrap().root(), writable);
    assert!(workspace.reroot(&readable).is_err());
    assert!(workspace.reroot(temp.path()).is_err());
    assert!(workspace.reroot("/").is_err());
}

#[test]
fn reroot_keeps_startup_policy_anchor_protected() {
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let child = workspace_dir.join("child");
    let policy = workspace_dir.join(".e-agent/config.toml");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir_all(policy.parent().unwrap()).unwrap();
    fs::write(&policy, "[sandbox]\n").unwrap();
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&crate::config::Sandbox {
            writable_paths: vec![workspace_dir.to_string_lossy().into_owned()],
            ..Default::default()
        })
        .unwrap()
        .reroot(&child)
        .unwrap();
    assert_eq!(workspace.policy_anchor(), policy);
    assert!(workspace.write(policy.to_str().unwrap(), "no").is_err());
    assert_eq!(fs::read_to_string(policy).unwrap(), "[sandbox]\n");
}

#[cfg(unix)]
#[test]
fn policy_write_rejects_dangling_and_parent_symlink_aliases() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let policy_dir = workspace.join(".e-agent");
    fs::create_dir_all(&policy_dir).unwrap();
    let policy = policy_dir.join("config.toml");
    let dangling = workspace.join("dangling");
    symlink(".e-agent/config.toml", &dangling).unwrap();
    let parent_alias = workspace.join("policy-dir-alias");
    symlink(".e-agent", &parent_alias).unwrap();
    let workspace = Workspace::new(&workspace).unwrap();
    assert!(workspace.write("dangling", "no").is_err());
    assert!(
        workspace
            .write("policy-dir-alias/config.toml", "no")
            .is_err()
    );
    assert!(!policy.exists());
}

#[cfg(unix)]
#[test]
fn external_directory_allows_internal_symlink_but_rejects_escape() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let external = temp.path().join("external");
    let outside = temp.path().join("outside");
    fs::create_dir_all(&workspace_dir).unwrap();
    fs::create_dir_all(external.join("inside")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(external.join("inside/file"), "yes").unwrap();
    fs::write(outside.join("secret"), "no").unwrap();
    symlink("inside", external.join("link-in")).unwrap();
    symlink(&outside, external.join("link-out")).unwrap();
    let policy = crate::config::Sandbox {
        readable_paths: vec![external.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    assert_eq!(
        workspace
            .read(external.join("link-in/file").to_str().unwrap())
            .unwrap(),
        b"yes"
    );
    assert!(
        workspace
            .read(external.join("link-out/secret").to_str().unwrap())
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn rejects_symlink_escapes_including_dangling_final_write() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret"), "no").unwrap();
    symlink(outside.path(), temp.path().join("escape")).unwrap();
    let dangling_target = outside.path().join("must-not-exist");
    symlink(&dangling_target, temp.path().join("dangling")).unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    assert!(workspace.read("escape/secret").is_err());
    assert!(workspace.write("escape/new", "no").is_err());
    assert!(workspace.write("dangling", "no").is_err());
    assert!(!dangling_target.exists());
}

#[test]
fn alias_entries_resolve_by_configured_destination() {
    // The capability is opened from the canonical source, but lookup goes
    // by the configured logical destination: a path written at the alias
    // destination is served from the canonical source without the input
    // ever being canonicalized.
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let source = temp.path().join("source");
    let alias = temp.path().join("alias");
    fs::create_dir(&workspace_dir).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), "content").unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![source.to_string_lossy().into_owned()],
        writable_mounts: vec![(
            source.to_string_lossy().into_owned(),
            alias.to_string_lossy().into_owned(),
        )],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // Read through the configured alias destination.
    assert_eq!(
        workspace
            .read(alias.join("file").to_str().unwrap())
            .unwrap(),
        b"content"
    );
    // Write through the alias destination lands in the canonical source.
    workspace
        .write(alias.join("new").to_str().unwrap(), "written")
        .unwrap();
    assert_eq!(fs::read(source.join("new")).unwrap(), b"written");
    // The canonical source stays addressable too (its self entry).
    assert_eq!(
        workspace
            .read(source.join("file").to_str().unwrap())
            .unwrap(),
        b"content"
    );
}

#[test]
fn canonical_rw_and_alias_ro_coexist_independently() {
    // The same canonical source exists as a canonical RW entry and an
    // independent alias RO entry: writes through the canonical path are
    // allowed while the alias destination stays read-only.
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let source = temp.path().join("source");
    let alias = temp.path().join("alias");
    fs::create_dir(&workspace_dir).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), "content").unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![source.to_string_lossy().into_owned()],
        readable_mounts: vec![(
            source.to_string_lossy().into_owned(),
            alias.to_string_lossy().into_owned(),
        )],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // Canonical RW: write and read through the canonical source path.
    workspace
        .write(source.join("rw").to_str().unwrap(), "rw")
        .unwrap();
    assert_eq!(fs::read(source.join("rw")).unwrap(), b"rw");
    // Alias RO: reads allowed, writes rejected.
    assert_eq!(
        workspace
            .read(alias.join("file").to_str().unwrap())
            .unwrap(),
        b"content"
    );
    let error = workspace
        .write(alias.join("file").to_str().unwrap(), "no")
        .unwrap_err();
    assert!(error.contains("read-only external root"), "{error}");
    // The read-only alias never granted write authority to the source.
    assert_eq!(fs::read(source.join("file")).unwrap(), b"content");
}

#[test]
fn exact_file_alias_rejects_siblings() {
    // An exact-file alias is addressable at its configured destination and
    // at its canonical path, but refuses sibling paths beneath it.
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let exact = temp.path().join("exact");
    let alias = temp.path().join("exact-alias");
    fs::create_dir(&workspace_dir).unwrap();
    fs::write(&exact, "old").unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![exact.to_string_lossy().into_owned()],
        writable_mounts: vec![(
            exact.to_string_lossy().into_owned(),
            alias.to_string_lossy().into_owned(),
        )],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // The exact file is addressable at its configured alias destination…
    workspace.write(alias.to_str().unwrap(), "changed").unwrap();
    assert_eq!(fs::read(&exact).unwrap(), b"changed");
    // …and at its canonical path.
    workspace.write(exact.to_str().unwrap(), "again").unwrap();
    assert_eq!(fs::read(&exact).unwrap(), b"again");
    // Sibling paths under the file alias are rejected, never routed to a
    // broader entry.
    let error = workspace
        .write(alias.join("sibling").to_str().unwrap(), "no")
        .unwrap_err();
    assert!(error.contains("sibling paths"), "{error}");
    assert!(
        workspace
            .read(alias.join("sibling").to_str().unwrap())
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn input_is_not_ambiently_canonicalized() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let source = temp.path().join("source");
    let unconfigured = temp.path().join("unconfigured");
    fs::create_dir(&workspace_dir).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), "content").unwrap();
    symlink(&source, &unconfigured).unwrap();
    let policy = crate::config::Sandbox {
        readable_paths: vec![source.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // The canonical path works…
    assert_eq!(
        workspace
            .read(source.join("file").to_str().unwrap())
            .unwrap(),
        b"content"
    );
    // …but a symlink alias that was never configured is NOT canonicalized
    // into a match: lookup is lexical against the configured destinations.
    let error = workspace
        .read(unconfigured.join("file").to_str().unwrap())
        .unwrap_err();
    assert!(error.contains("authorized external root"), "{error}");
}

#[test]
fn reroot_ignores_alias_destinations() {
    // Aliases never extend reroot: only the canonical writable source
    // authorizes a custom workspace.
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let source = temp.path().join("source");
    let alias = temp.path().join("alias");
    fs::create_dir(&workspace_dir).unwrap();
    fs::create_dir(&source).unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![source.to_string_lossy().into_owned()],
        writable_mounts: vec![(
            source.to_string_lossy().into_owned(),
            alias.to_string_lossy().into_owned(),
        )],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // Reroot to the canonical writable source is authorized.
    assert_eq!(workspace.reroot(&source).unwrap().root(), source);
    // The configured alias destination never extends reroot authority.
    assert!(workspace.reroot(&alias).is_err());
}

#[test]
fn sandbox_enabled_read_only_workspace_allows_reads_denies_writes_and_removes() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("existing"), "data").unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: false,
        ..Default::default()
    };
    let workspace = Workspace::new(temp.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // Reads (read / try-read) stay allowed on the read-only workspace.
    assert_eq!(workspace.read("existing").unwrap(), b"data");
    assert_eq!(workspace.read_to_string("existing").unwrap(), "data");
    assert_eq!(
        workspace.try_read_to_string("existing").unwrap(),
        Some("data".to_owned())
    );
    assert_eq!(workspace.try_read_to_string("missing").unwrap(), None);
    // Writes, edits (write) and removes are denied, relative and absolute.
    for path in [
        "new".to_owned(),
        temp.path().join("new").to_str().unwrap().to_owned(),
    ] {
        let error = workspace.write(&path, "no").unwrap_err();
        assert!(error.contains("read-only"), "{error}");
        assert!(error.contains("workspace_writable"), "{error}");
        assert!(workspace.remove_file(&path).is_err());
    }
    assert!(workspace.remove_file("existing").is_err());
    assert_eq!(
        fs::read_to_string(temp.path().join("existing")).unwrap(),
        "data"
    );
}

#[test]
fn ro_workspace_explicit_rw_child_wins_by_specificity() {
    // A read-only workspace plus an explicit writable child: the most
    // specific entry (the child) allows the write, everything else inside
    // the workspace stays read-only.
    let temp = tempfile::tempdir().unwrap();
    let child = temp.path().join("child");
    fs::create_dir(&child).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: false,
        writable_paths: vec![child.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(temp.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // The explicit RW child is the most specific entry: writes land even
    // though the workspace itself is read-only (absolute and relative).
    workspace
        .write(child.join("absolute").to_str().unwrap(), "abs")
        .unwrap();
    workspace.write("child/relative", "rel").unwrap();
    assert_eq!(fs::read(child.join("absolute")).unwrap(), b"abs");
    assert_eq!(fs::read(child.join("relative")).unwrap(), b"rel");
    // Reads inside the child work through either path.
    assert_eq!(
        workspace
            .read(child.join("absolute").to_str().unwrap())
            .unwrap(),
        b"abs"
    );
    // Other workspace paths stay read-only.
    assert!(workspace.write("denied", "no").is_err());
    assert!(
        workspace
            .write(temp.path().join("denied-abs").to_str().unwrap(), "no")
            .is_err()
    );
}

#[test]
fn workspace_entry_wins_over_external_ancestor() {
    // An external writable ancestor must not re-open the read-only
    // workspace: the workspace entry is the more specific logical entry.
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("parent");
    let workspace_dir = parent.join("ws");
    fs::create_dir_all(&workspace_dir).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: false,
        writable_paths: vec![parent.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    assert!(
        workspace
            .write(workspace_dir.join("file").to_str().unwrap(), "no")
            .is_err()
    );
    assert!(workspace.write("file", "no").is_err());
    // Paths outside the workspace under the external ancestor still write.
    workspace
        .write(parent.join("outside").to_str().unwrap(), "yes")
        .unwrap();
    assert_eq!(fs::read(parent.join("outside")).unwrap(), b"yes");
}

#[test]
fn workspace_entry_wins_over_equal_external_destination() {
    // An external writable entry whose destination equals the workspace
    // root loses the tie: the workspace entry governs.
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("ws");
    fs::create_dir_all(&workspace_dir).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: false,
        writable_paths: vec![workspace_dir.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    let error = workspace
        .write(workspace_dir.join("file").to_str().unwrap(), "no")
        .unwrap_err();
    assert!(error.contains("read-only"), "{error}");
}

#[test]
fn sandbox_disabled_keeps_historical_workspace_writable() {
    // With the sandbox disabled the workspace is NOT a logical policy
    // entry: the file tools keep the historical always-writable workspace
    // even when `workspace_writable` happens to be false in the config.
    let temp = tempfile::tempdir().unwrap();
    let policy = crate::config::Sandbox {
        enabled: false,
        workspace_writable: false,
        ..Default::default()
    };
    let workspace = Workspace::new(temp.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    workspace.write("relative", "yes").unwrap();
    workspace
        .write(temp.path().join("absolute").to_str().unwrap(), "yes")
        .unwrap();
    assert_eq!(
        fs::read_to_string(temp.path().join("relative")).unwrap(),
        "yes"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("absolute")).unwrap(),
        "yes"
    );
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Winner-before-mode (final review High 1)
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

#[test]
fn rw_workspace_ro_child_dir_denies_writes_without_fallback() {
    // A read-only child dir under a writable (workspace) parent: the
    // most-specific RO winner is selected first, so writes to the child are
    // rejected outright (relative and absolute) instead of falling back to
    // the broader writable workspace. Reads select the same winner.
    let temp = tempfile::tempdir().unwrap();
    let child = temp.path().join("child");
    fs::create_dir(&child).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: true,
        readable_paths: vec![child.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(temp.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    for path in [
        "child/file".to_owned(),
        child.join("file").to_str().unwrap().to_owned(),
    ] {
        let error = workspace.write(&path, "no").unwrap_err();
        assert!(error.contains("read-only external root"), "{error}");
        assert!(workspace.remove_file(&path).is_err());
    }
    assert!(!child.join("file").exists());
    // Reads and try-reads resolve through the same RO winner.
    fs::write(child.join("readable"), "data").unwrap();
    assert_eq!(workspace.read("child/readable").unwrap(), b"data");
    assert_eq!(
        workspace
            .read(child.join("readable").to_str().unwrap())
            .unwrap(),
        b"data"
    );
    assert_eq!(
        workspace.try_read_to_string("child/readable").unwrap(),
        Some("data".to_owned())
    );
    // The writable workspace parent still accepts writes elsewhere.
    workspace.write("other", "yes").unwrap();
    assert_eq!(
        fs::read_to_string(temp.path().join("other")).unwrap(),
        "yes"
    );
}

#[test]
fn external_rw_parent_ro_child_winner_rejects_without_fallback() {
    // Adversarial: an RW external parent with an RO child (constructed
    // directly — config's normalize_roots rejects this combination, but the
    // resolver must still pick the child as the winner and never fall back
    // to the broader RW parent).
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("ws");
    let parent = temp.path().join("parent");
    let child = parent.join("child");
    fs::create_dir_all(&workspace_dir).unwrap();
    fs::create_dir_all(&child).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: true,
        writable_paths: vec![parent.to_string_lossy().into_owned()],
        readable_paths: vec![child.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    let error = workspace
        .write(child.join("file").to_str().unwrap(), "no")
        .unwrap_err();
    assert!(error.contains("read-only external root"), "{error}");
    assert!(!child.join("file").exists());
    assert!(
        workspace
            .remove_file(child.join("file").to_str().unwrap())
            .is_err()
    );
    // Siblings under the RW parent keep the parent's own policy.
    workspace
        .write(parent.join("other").to_str().unwrap(), "yes")
        .unwrap();
    assert_eq!(fs::read(parent.join("other")).unwrap(), b"yes");
    // Reads of the RO child work through the same winner.
    fs::write(child.join("readable"), "data").unwrap();
    assert_eq!(
        workspace
            .read(child.join("readable").to_str().unwrap())
            .unwrap(),
        b"data"
    );
}

#[test]
fn rw_workspace_ro_exact_file_denies_only_the_file() {
    // An exact RO file under a writable (workspace) parent: the file itself
    // is write/edit/remove-denied, while siblings follow the parent's own
    // policy — the exact file is never expanded into a whole-directory deny.
    let temp = tempfile::tempdir().unwrap();
    let exact = temp.path().join("secret.txt");
    fs::write(&exact, "data").unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: true,
        readable_paths: vec![exact.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(temp.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    for path in ["secret.txt".to_owned(), exact.to_str().unwrap().to_owned()] {
        let error = workspace.write(&path, "no").unwrap_err();
        assert!(error.contains("read-only external root"), "{error}");
        assert!(workspace.remove_file(&path).is_err());
    }
    assert_eq!(fs::read_to_string(&exact).unwrap(), "data");
    // Reads of the exact file work (read and try-read).
    assert_eq!(workspace.read("secret.txt").unwrap(), b"data");
    assert_eq!(
        workspace.try_read_to_string("secret.txt").unwrap(),
        Some("data".to_owned())
    );
    // Siblings are handled by the parent (workspace) policy: allowed.
    workspace.write("other.txt", "yes").unwrap();
    assert_eq!(
        fs::read_to_string(temp.path().join("other.txt")).unwrap(),
        "yes"
    );
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Same-source aliases with different destinations (final review High 2)
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

#[test]
fn same_source_two_rw_aliases_both_resolve_and_write() {
    // Two RW aliases of the same canonical source are independent logical
    // entries: each is addressable at its own configured destination and
    // writes through to the canonical source.
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let source = temp.path().join("source");
    let alias1 = temp.path().join("alias1");
    let alias2 = temp.path().join("alias2");
    fs::create_dir(&workspace_dir).unwrap();
    fs::create_dir(&source).unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![source.to_string_lossy().into_owned()],
        writable_mounts: vec![
            (
                source.to_string_lossy().into_owned(),
                alias1.to_string_lossy().into_owned(),
            ),
            (
                source.to_string_lossy().into_owned(),
                alias2.to_string_lossy().into_owned(),
            ),
        ],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    workspace
        .write(alias1.join("a").to_str().unwrap(), "one")
        .unwrap();
    workspace
        .write(alias2.join("b").to_str().unwrap(), "two")
        .unwrap();
    assert_eq!(fs::read(source.join("a")).unwrap(), b"one");
    assert_eq!(fs::read(source.join("b")).unwrap(), b"two");
    assert_eq!(
        workspace.read(alias1.join("a").to_str().unwrap()).unwrap(),
        b"one"
    );
    assert_eq!(
        workspace.read(alias2.join("b").to_str().unwrap()).unwrap(),
        b"two"
    );
}

#[test]
fn same_source_two_ro_aliases_both_resolve_read_only() {
    // Two RO aliases of the same canonical source: both are readable at
    // their own destinations and both reject writes with the RO winner
    // error (never falling back anywhere).
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let source = temp.path().join("source");
    let alias1 = temp.path().join("alias1");
    let alias2 = temp.path().join("alias2");
    fs::create_dir(&workspace_dir).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), "data").unwrap();
    let policy = crate::config::Sandbox {
        readable_paths: vec![source.to_string_lossy().into_owned()],
        readable_mounts: vec![
            (
                source.to_string_lossy().into_owned(),
                alias1.to_string_lossy().into_owned(),
            ),
            (
                source.to_string_lossy().into_owned(),
                alias2.to_string_lossy().into_owned(),
            ),
        ],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    for alias in [&alias1, &alias2] {
        assert_eq!(
            workspace
                .read(alias.join("file").to_str().unwrap())
                .unwrap(),
            b"data"
        );
        let error = workspace
            .write(alias.join("new").to_str().unwrap(), "no")
            .unwrap_err();
        assert!(error.contains("read-only external root"), "{error}");
        assert!(!source.join("new").exists());
    }
    // The canonical source itself stays readable too.
    assert_eq!(
        workspace
            .read(source.join("file").to_str().unwrap())
            .unwrap(),
        b"data"
    );
}

#[test]
fn same_source_two_exact_aliases_both_resolve() {
    // Two exact-file aliases of the same canonical source: both address the
    // same file at their own destinations and both reject sibling paths.
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let exact = temp.path().join("exact");
    let alias1 = temp.path().join("exact1");
    let alias2 = temp.path().join("exact2");
    fs::create_dir(&workspace_dir).unwrap();
    fs::write(&exact, "old").unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![exact.to_string_lossy().into_owned()],
        writable_mounts: vec![
            (
                exact.to_string_lossy().into_owned(),
                alias1.to_string_lossy().into_owned(),
            ),
            (
                exact.to_string_lossy().into_owned(),
                alias2.to_string_lossy().into_owned(),
            ),
        ],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    workspace.write(alias1.to_str().unwrap(), "v1").unwrap();
    assert_eq!(fs::read(&exact).unwrap(), b"v1");
    workspace.write(alias2.to_str().unwrap(), "v2").unwrap();
    assert_eq!(fs::read(&exact).unwrap(), b"v2");
    assert_eq!(workspace.read(alias1.to_str().unwrap()).unwrap(), b"v2");
    assert_eq!(workspace.read(alias2.to_str().unwrap()).unwrap(), b"v2");
    // Sibling paths under each exact alias stay rejected.
    for alias in [&alias1, &alias2] {
        let error = workspace
            .write(alias.join("sibling").to_str().unwrap(), "no")
            .unwrap_err();
        assert!(error.contains("sibling paths"), "{error}");
    }
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Reroot provenance (final review: reroot adjacency)
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

#[test]
fn reroot_ro_workspace_derives_only_from_rw_canonical_child() {
    // Sandbox enabled with a read-only workspace: the workspace itself is
    // not writable provenance, so reroot to the workspace root or to an
    // unlisted subdir is rejected — but an explicit writable canonical
    // child reroots through its RW external capability and succeeds, with
    // the rerooted workspace writable.
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let child = workspace_dir.join("child");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir(workspace_dir.join("other")).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: false,
        writable_paths: vec![child.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // The RO workspace root and an unlisted subdir are not provenance.
    assert!(workspace.reroot(&workspace_dir).is_err());
    assert!(workspace.reroot(workspace_dir.join("other")).is_err());
    // The explicit RW canonical child derives from its RW capability.
    let rerooted = workspace.reroot(&child).unwrap();
    assert_eq!(rerooted.root(), child);
    rerooted.write("file", "yes").unwrap();
    assert_eq!(fs::read(child.join("file")).unwrap(), b"yes");
}

#[test]
fn reroot_rw_workspace_keeps_workspace_provenance_when_sandbox_enabled() {
    // A writable workspace (sandbox enabled, workspace_writable = true)
    // stays writable provenance: reroot to a subdir succeeds and the
    // rerooted workspace is writable.
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let child = workspace_dir.join("child");
    fs::create_dir_all(&child).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: true,
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    let rerooted = workspace.reroot(&child).unwrap();
    assert_eq!(rerooted.root(), child);
    rerooted.write("file", "yes").unwrap();
    assert_eq!(fs::read(child.join("file")).unwrap(), b"yes");
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Reroot authority winner (final review: authority bypass)
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

#[test]
fn reroot_ro_workspace_external_rw_ancestor_does_not_override() {
    // Sandbox enabled + RO workspace /parent/ws + external RW canonical
    // ancestor /parent: the requested path lies inside the RO workspace, so
    // the ancestor (less specific) must never override it — reroot rejects,
    // and no write access to the workspace can be derived through it.
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("parent");
    let workspace_dir = parent.join("ws");
    let child = workspace_dir.join("child");
    fs::create_dir_all(&child).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: false,
        writable_paths: vec![parent.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // The RO workspace wins over the RW ancestor: reroot inside the
    // workspace is rejected.
    assert!(workspace.reroot(&child).is_err());
    // …and no write access to the workspace can be obtained.
    assert!(workspace.write("file", "no").is_err());
    assert!(!child.join("file").exists());
    // Paths OUTSIDE the workspace under the ancestor still reroot.
    let outside = parent.join("outside");
    fs::create_dir(&outside).unwrap();
    assert_eq!(workspace.reroot(&outside).unwrap().root(), outside);
}

#[test]
fn reroot_ro_workspace_external_rw_equal_does_not_override() {
    // Sandbox enabled + RO workspace whose root is ALSO configured as an
    // external RW root: equal canonical sources resolve to the workspace,
    // so the external equal cannot upgrade the RO workspace.
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("ws");
    let child = workspace_dir.join("child");
    fs::create_dir_all(&child).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: false,
        writable_paths: vec![workspace_dir.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    assert!(workspace.reroot(&child).is_err());
    assert!(workspace.reroot(&workspace_dir).is_err());
    assert!(workspace.write("file", "no").is_err());
}

#[test]
fn reroot_external_rw_parent_ro_child_rejects_without_fallback() {
    // External RW parent + more-specific external RO child: the RO child is
    // the most specific source, so reroot under it is rejected outright —
    // never a fallback to the broader RW parent (constructed directly; the
    // config layer rejects this combination, but the resolver must be safe).
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("ws");
    let parent = temp.path().join("data");
    let child = parent.join("sub");
    fs::create_dir_all(&workspace_dir).unwrap();
    fs::create_dir_all(&child).unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![parent.to_string_lossy().into_owned()],
        readable_paths: vec![child.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    assert!(workspace.reroot(&child).is_err());
    assert!(workspace.reroot(child.join("leaf")).is_err());
    // Siblings outside the RO child still reroot through the RW parent.
    let sibling = parent.join("other");
    fs::create_dir(&sibling).unwrap();
    assert_eq!(workspace.reroot(&sibling).unwrap().root(), sibling);
}

#[test]
fn reroot_external_rw_parent_more_specific_rw_child_wins() {
    // External RW parent + more-specific external RW child: the child
    // source is the authority winner, so reroot under it succeeds (pinned
    // positively; the no-fallback direction is covered by the RO-child
    // test above).
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("ws");
    let parent = temp.path().join("data");
    let child = parent.join("sub");
    fs::create_dir_all(&workspace_dir).unwrap();
    fs::create_dir_all(&child).unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![
            parent.to_string_lossy().into_owned(),
            child.to_string_lossy().into_owned(),
        ],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    let rerooted = workspace.reroot(&child).unwrap();
    assert_eq!(rerooted.root(), child);
    rerooted.write("file", "yes").unwrap();
    assert_eq!(fs::read(child.join("file")).unwrap(), b"yes");
    // A deeper path under the child reroots through the child capability.
    let deep = child.join("deep");
    fs::create_dir(&deep).unwrap();
    let rerooted = workspace.reroot(&deep).unwrap();
    assert_eq!(rerooted.root(), deep);
}

#[test]
fn reroot_exact_file_source_rejects_without_fallback_to_broader_rw() {
    // A most-specific exact-file source is not a directory capability:
    // reroot to it is rejected even when a broader RW dir also matches.
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("ws");
    let parent = temp.path().join("data");
    let exact = parent.join("exact");
    fs::create_dir_all(&workspace_dir).unwrap();
    fs::create_dir(&parent).unwrap();
    fs::write(&exact, "x").unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![
            parent.to_string_lossy().into_owned(),
            exact.to_string_lossy().into_owned(),
        ],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    assert!(workspace.reroot(&exact).is_err());
    // A real dir under the parent still reroots.
    let sub = parent.join("sub");
    fs::create_dir(&sub).unwrap();
    assert_eq!(workspace.reroot(&sub).unwrap().root(), sub);
}

/// Successful-write test: `secure_dir_write` is fail-closed on macOS/BSD
/// (`secure directory writes require Linux`), so it only runs where real
/// secure writes are implemented.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "windows"))]
#[test]
fn write_new_creates_exclusively_while_write_still_replaces() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    assert!(!workspace.exists("art/new.png").unwrap());
    assert!(workspace.targets_workspace("art/new.png").unwrap());
    // A new nested path is created (parents included).
    workspace.write_new("art/new.png", b"first").unwrap();
    assert_eq!(fs::read(temp.path().join("art/new.png")).unwrap(), b"first");
    assert!(workspace.exists("art/new.png").unwrap());
    // Baseline `write` keeps its historical truncate/replace semantics.
    workspace.write("art/new.png", b"second").unwrap();
    assert_eq!(
        fs::read(temp.path().join("art/new.png")).unwrap(),
        b"second"
    );
    // `write_new` refuses to replace and leaves the bytes untouched.
    let error = workspace.write_new("art/new.png", b"third").unwrap_err();
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(
        fs::read(temp.path().join("art/new.png")).unwrap(),
        b"second"
    );
}

#[test]
fn write_new_rejects_policy_file_and_read_only_workspace() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join(".e-agent")).unwrap();
    fs::write(temp.path().join(".e-agent/config.toml"), "[sandbox]\n").unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let error = workspace
        .write_new(".e-agent/config.toml", b"no")
        .unwrap_err();
    assert!(
        error.contains("controls sandbox and file capabilities"),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join(".e-agent/config.toml")).unwrap(),
        "[sandbox]\n"
    );

    // A read-only workspace denies the new-file write exactly like `write`.
    let ro_temp = tempfile::tempdir().unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: false,
        ..Default::default()
    };
    let ro = Workspace::new(ro_temp.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    let error = ro.write_new("new.png", b"no").unwrap_err();
    assert!(error.contains("read-only"), "{error}");
    assert!(!ro_temp.path().join("new.png").exists());
}

#[cfg(unix)]
#[test]
fn write_new_rejects_symlink_escape_without_an_outside_file() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), temp.path().join("escape")).unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    // The path components are normal, but the parent walk must not follow
    // the escaping symlink.
    assert!(workspace.write_new("escape/new.png", b"no").is_err());
    assert!(!outside.path().join("new.png").exists());
}

/// The baseline `write` calls here must actually succeed, which needs an
/// implemented `secure_dir_write` (Linux/Android/Windows); macOS/BSD fail
/// closed, so the test is gated like the exclusive-create one above.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "windows"))]
#[test]
fn write_new_rejects_external_roots_even_when_writable() {
    let temp = tempfile::tempdir().unwrap();
    let external = temp.path().join("external");
    let child = temp.path().join("child");
    fs::create_dir(&external).unwrap();
    fs::create_dir(&child).unwrap();
    let policy = crate::config::Sandbox {
        // A writable sibling root plus a writable entry lexically inside
        // the workspace.
        writable_paths: vec![
            external.to_str().unwrap().to_owned(),
            child.to_str().unwrap().to_owned(),
        ],
        ..Default::default()
    };
    let workspace = Workspace::new(temp.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // Normal writes keep addressing external roots (unchanged semantics).
    workspace
        .write(external.join("keep.png").to_str().unwrap(), b"old")
        .unwrap();
    workspace.write("child/ok", b"old").unwrap();
    assert_eq!(fs::read(external.join("keep.png")).unwrap(), b"old");
    // New-file writes refuse both, before touching anything.
    for path in [
        external.join("out.png").to_str().unwrap().to_owned(),
        "child/out.png".to_owned(),
    ] {
        let error = workspace.write_new(&path, b"no").unwrap_err();
        assert!(error.contains("inside the workspace"), "{path}: {error}");
        assert!(!workspace.targets_workspace(&path).unwrap(), "{path}");
    }
    assert!(!external.join("out.png").exists());
    assert!(!child.join("out.png").exists());
    assert!(workspace.targets_workspace("plain.png").unwrap());
}

#[test]
fn check_writable_refuses_read_only_workspace_and_policy_file_without_writing() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join(".e-agent")).unwrap();
    fs::write(temp.path().join(".e-agent/config.toml"), "[sandbox]\n").unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let error = workspace
        .check_writable(".e-agent/config.toml")
        .unwrap_err();
    assert!(
        error.contains("controls sandbox and file capabilities"),
        "{error}"
    );
    workspace.check_writable("new.png").unwrap();

    // Read-only workspace (sandbox on, workspace_writable = false): denied
    // for both relative and absolute forms, with nothing created.
    let ro_temp = tempfile::tempdir().unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: false,
        ..Default::default()
    };
    let ro = Workspace::new(ro_temp.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    for path in [
        "new.png".to_owned(),
        ro_temp.path().join("new.png").to_str().unwrap().to_owned(),
    ] {
        let error = ro.check_writable(&path).unwrap_err();
        assert!(error.contains("read-only"), "{path}: {error}");
    }
    assert!(!ro_temp.path().join("new.png").exists());
}

/// Test 10 (file tools): both models.toml files are agent-managed. The
/// project one is refused whether it already exists or not (the first write
/// must not create it); the global one is refused by path too.
#[test]
fn models_toml_is_readable_but_not_writable() {
    // Existing project file: readable, never writable.
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join(".e-agent")).unwrap();
    let models = temp.path().join(".e-agent/models.toml");
    fs::write(&models, "[models.\"p1/m1\"]\nmodel = \"m1\"\n").unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    assert_eq!(
        workspace.read_to_string(".e-agent/models.toml").unwrap(),
        "[models.\"p1/m1\"]\nmodel = \"m1\"\n"
    );
    for operation in [
        workspace.write(".e-agent/models.toml", "no"),
        workspace.write_new(".e-agent/models.toml", b"no"),
    ] {
        let error = operation.unwrap_err();
        assert!(
            error.contains("models.toml is the model panel's file"),
            "{error}"
        );
    }
    assert_eq!(
        fs::read_to_string(&models).unwrap(),
        "[models.\"p1/m1\"]\nmodel = \"m1\"\n"
    );

    // Not-yet-created project file: the very first write is refused too, and
    // no file appears.
    let fresh = tempfile::tempdir().unwrap();
    fs::create_dir_all(fresh.path().join(".e-agent")).unwrap();
    let workspace = Workspace::new(fresh.path()).unwrap();
    let error = workspace
        .write(".e-agent/models.toml", "[models]\n")
        .unwrap_err();
    assert!(
        error.contains("models.toml is the model panel's file"),
        "{error}"
    );
    assert!(!fresh.path().join(".e-agent/models.toml").exists());

    // The global models.toml is protected by path as well (a writable
    // external root that happens to contain it cannot be used to edit it).
    let global = crate::config::global_models_path().expect("a global candidate");
    let error = workspace
        .write(global.to_str().unwrap(), "[models]\n")
        .unwrap_err();
    assert!(
        error.contains("models.toml is the model panel's file"),
        "{error}"
    );
}

/// P1-5: the protected set follows the STARTUP policy anchor, not the
/// (possibly rerooted) workspace root, and `remove_file` is refused exactly
/// like a write.
#[test]
fn rerooted_workspace_protects_the_startup_models_toml() {
    let temp = tempfile::tempdir().unwrap();
    let startup = temp.path().join("startup");
    fs::create_dir_all(startup.join(".e-agent")).unwrap();
    fs::write(startup.join(".e-agent/config.toml"), "[sandbox]\n").unwrap();
    let startup_models = startup.join(".e-agent/models.toml");
    fs::write(&startup_models, "[models.\"p1/m1\"]\nmodel = \"m1\"\n").unwrap();
    let child = startup.join("child");
    fs::create_dir_all(&child).unwrap();
    let workspace = Workspace::new(&startup).unwrap();
    let rerooted = workspace.reroot(&child).unwrap();
    assert_eq!(rerooted.root(), crate::canonicalize_path(&child).unwrap());
    // The startup file stays in the protected set; the rerooted root's own
    // `.e-agent/models.toml` is NOT what the server reads.
    let protected = rerooted.protected_models_paths();
    assert!(protected.contains(&startup_models), "{protected:?}");
    assert!(
        !protected
            .iter()
            .any(|path| *path == child.join(".e-agent/models.toml")),
        "the rerooted root is not the config home: {protected:?}"
    );
    // A relative path under the rerooted root still cannot reach it, and an
    // absolute write to the startup file is refused by the models message.
    let error = rerooted
        .write(startup_models.to_str().unwrap(), "no")
        .unwrap_err();
    assert!(
        error.contains("models.toml is the model panel's file"),
        "{error}"
    );
}

/// P1-5: a not-yet-created models.toml reached through an ALIAS external root
/// is refused by the capability-source check (`remove_file` included).
#[test]
fn models_toml_alias_capability_and_delete_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let startup = temp.path().join("startup");
    fs::create_dir_all(startup.join(".e-agent")).unwrap();
    fs::write(startup.join(".e-agent/config.toml"), "[sandbox]\n").unwrap();
    // The file does NOT exist yet, so a lexical compare of the alias path
    // cannot catch it; the selected capability source is what does.
    let real = startup.join(".e-agent");
    fs::write(startup.join(".e-agent/models.toml"), "x = 1\n").unwrap();
    fs::remove_file(startup.join(".e-agent/models.toml")).unwrap();
    let alias = temp.path().join("alias-config");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    #[cfg(not(unix))]
    std::fs::create_dir_all(&alias).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: vec![alias.to_string_lossy().into_owned()],
        readable_paths: Vec::new(),
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    };
    let workspace = Workspace::new(&startup)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    let target = alias.join("models.toml");
    let error = workspace.write(target.to_str().unwrap(), "no").unwrap_err();
    assert!(
        error.contains("models.toml is the model panel's file"),
        "{error}"
    );
    assert!(!real.join("models.toml").exists(), "nothing was created");
    let error = workspace.remove_file(target.to_str().unwrap()).unwrap_err();
    assert!(
        error.contains("models.toml is the model panel's file"),
        "{error}"
    );
}

/// P1-5: deleting a protected models.toml is refused as a write is, for both
/// the project file and the (existing) global candidate.
#[test]
fn remove_file_refuses_protected_models_toml() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join(".e-agent")).unwrap();
    fs::write(temp.path().join(".e-agent/config.toml"), "[sandbox]\n").unwrap();
    let models = temp.path().join(".e-agent/models.toml");
    fs::write(&models, "[models.\"p1/m1\"]\nmodel = \"m1\"\n").unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let error = workspace.remove_file(".e-agent/models.toml").unwrap_err();
    assert!(
        error.contains("models.toml is the model panel's file"),
        "{error}"
    );
    assert!(models.exists(), "the file survives the refused delete");
    // The global candidate is protected by path too (its directory is
    // writable through an explicit grant in this test).
    let global = crate::config::global_models_candidates();
    let candidate = global.first().expect("a global candidate");
    let policy = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: vec![candidate.parent().unwrap().to_string_lossy().into_owned()],
        readable_paths: Vec::new(),
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    };
    let workspace = Workspace::new(temp.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    let error = workspace
        .remove_file(candidate.to_str().unwrap())
        .unwrap_err();
    assert!(
        error.contains("models.toml is the model panel's file"),
        "{error}"
    );
}

/// P1-2(b): a `models.toml` that is itself a DANGLING symlink is identified by
/// its target, so both the link path and the target path are refused — the
/// link name must not become a write-through hole.
#[cfg(unix)]
#[test]
fn dangling_symlink_models_toml_identity_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join(".e-agent")).unwrap();
    fs::write(temp.path().join(".e-agent/config.toml"), "[sandbox]\n").unwrap();
    let target = temp.path().join(".e-agent/real-models.toml");
    let link = temp.path().join(".e-agent/models.toml");
    std::os::unix::fs::symlink("real-models.toml", &link).unwrap();
    assert!(!target.exists(), "the fixture starts with a dangling link");
    let workspace = Workspace::new(temp.path()).unwrap();
    for path in [".e-agent/models.toml", ".e-agent/real-models.toml"] {
        let error = workspace.write(path, "no").unwrap_err();
        assert!(
            error.contains("models.toml is the model panel's file"),
            "{path}: {error}"
        );
        let error = workspace.remove_file(path).unwrap_err();
        assert!(
            error.contains("models.toml is the model panel's file"),
            "{path}: {error}"
        );
    }
    assert!(!target.exists(), "nothing was created through the link");
    assert!(link.is_symlink());
}

/// P1-2: a symlink CYCLE has no identity — the resolver returns `Err`, and a
/// write is refused instead of being authorized against a half-resolved name.
#[cfg(unix)]
#[test]
fn symlink_cycle_has_no_identity_and_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join(".e-agent")).unwrap();
    fs::write(temp.path().join(".e-agent/config.toml"), "[sandbox]\n").unwrap();
    let a = temp.path().join(".e-agent/loop-a");
    let b = temp.path().join(".e-agent/loop-b");
    std::os::unix::fs::symlink("loop-b", &a).unwrap();
    std::os::unix::fs::symlink("loop-a", &b).unwrap();
    let error = crate::workspace::canonical_deepest_checked(&a).unwrap_err();
    assert!(error.contains("cycle"), "{error}");
    let workspace = Workspace::new(temp.path()).unwrap();
    // Writing through the cycle cannot be authorized either.
    let error = workspace.write(".e-agent/loop-a", "no").unwrap_err();
    assert!(error.contains("models.toml"), "{error}");
    // The protected path itself is untouched.
    let error = workspace.write(".e-agent/models.toml", "no").unwrap_err();
    assert!(
        error.contains("models.toml is the model panel's file"),
        "{error}"
    );
}

/// P1-2: a protected `models.toml` whose link target lives under a DANGLING
/// PARENT must be identified by that real location, so writing the target path
/// is refused too (the parent link is expanded, not dropped).
#[cfg(unix)]
#[test]
fn dangling_parent_link_of_the_protected_file_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join(".e-agent")).unwrap();
    fs::write(temp.path().join(".e-agent/config.toml"), "[sandbox]\n").unwrap();
    // models.toml -> missing-dir/real.toml (its parent does not exist)
    std::os::unix::fs::symlink(
        "missing-dir/real.toml",
        temp.path().join(".e-agent/models.toml"),
    )
    .unwrap();
    let target = temp.path().join(".e-agent/missing-dir/real.toml");
    let workspace = Workspace::new(temp.path()).unwrap();
    // Both the link name and the real (not yet existing) target are refused.
    for path in [".e-agent/models.toml", ".e-agent/missing-dir/real.toml"] {
        let error = workspace.write(path, "no").unwrap_err();
        assert!(
            error.contains("models.toml is the model panel's file"),
            "{path}: {error}"
        );
    }
    assert!(!target.exists(), "nothing was created through the link");
}
