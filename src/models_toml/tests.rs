//! Unit tests for the `models.toml` reader/writer and its precedence rules.

use super::*;

fn parsed(source: &str) -> ModelsFile {
    ModelsFile::parse(source, Path::new("/tmp/models.toml")).expect("fixture parses")
}

/// `[defaults]` fills only the profiles the SAME file defines, and only the
/// fields the profile leaves unset. A profile in another file is untouched.
#[test]
fn defaults_fill_only_their_own_file_and_only_unset_fields() {
    let file = parsed(
        r#"[defaults]
vision = false
thinking = true
reasoning_effort = "high"
context_window = 131072

[models."p1/plain"]
model = "m"

[models."p1/explicit"]
model = "m"
vision = true
context_window = 4096
"#,
    );
    let layer = file.filled_layer();
    let plain = &layer["p1/plain"];
    assert_eq!(plain.vision, Some(false));
    assert_eq!(plain.thinking, Some(true));
    assert_eq!(plain.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(plain.context_window, Some(131072));

    let explicit = &layer["p1/explicit"];
    assert_eq!(explicit.vision, Some(true), "an explicit field wins");
    assert_eq!(explicit.context_window, Some(4096));
    assert_eq!(explicit.thinking, Some(true), "unset fields still fill");

    // The parsed file itself keeps the profiles exactly as written, so the
    // server's read-modify-write cannot materialize inherited defaults.
    assert_eq!(file.models["p1/plain"].vision, None);
}

/// The four forbidden `[defaults]` fields are refused BY NAME, with the
/// reason; every allowed field still parses.
#[test]
fn defaults_reject_per_profile_fields_by_name() {
    for (field, value) in [
        ("model", "\"m\""),
        ("base_url", "\"http://one\""),
        ("api_key_file", "\"key\""),
        ("api_key_env", "\"KEY\""),
        ("deepseek_compat", "true"),
    ] {
        let source = format!("[defaults]\n{field} = {value}\n");
        let error = format!(
            "{:#}",
            ModelsFile::parse(&source, Path::new("/tmp/models.toml")).expect_err("must be refused")
        );
        assert!(error.contains(field), "{field}: {error}");
        assert!(
            error.contains("[defaults] must not set"),
            "{field}: {error}"
        );
    }
    parsed(
        "[defaults]\nvision = true\nthinking = false\nreasoning_effort = \"max\"\ncontext_window = 8192\n",
    );
}

/// Unsupported sections are refused instead of silently ignored.
#[test]
fn unknown_sections_are_refused() {
    let error = format!(
        "{:#}",
        ModelsFile::parse("[providers.p1]\nbase_url = \"x\"\n", Path::new("/m.toml"))
            .expect_err("must be refused")
    );
    assert!(error.contains("providers"), "{error}");
}

/// Writing the file regenerates it from the parsed model, prepends the managed
/// header, and drops the `[defaults]` table when it is empty.
#[test]
fn managed_serialization_round_trips_and_marks_the_file() {
    let file = parsed(
        r#"[defaults]
vision = false

[models."p1/m1"]
model = "m1"
thinking = true
"#,
    );
    let written = file.to_managed_string().unwrap();
    assert!(written.starts_with(MANAGED_HEADER), "{written}");
    let reparsed = ModelsFile::parse(&written, Path::new("/tmp/models.toml")).unwrap();
    assert_eq!(reparsed.defaults.vision, Some(false));
    assert_eq!(reparsed.models["p1/m1"].model.as_deref(), Some("m1"));
    assert_eq!(reparsed.models["p1/m1"].thinking, Some(true));
    assert_eq!(
        reparsed.models["p1/m1"].vision, None,
        "no materialized default"
    );

    let empty_defaults = parsed("[models.\"p1/m1\"]\nmodel = \"m1\"\n");
    let written = empty_defaults.to_managed_string().unwrap();
    assert!(!written.contains("[defaults]"), "{written}");
}

/// A whole-file rewrite is guarded by the snapshot it was read from: a file
/// that changed (or appeared) in between is a conflict, and the staged bytes
/// are never written.
#[test]
fn commit_refuses_a_file_that_changed_since_begin() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("models.toml");
    std::fs::write(&path, "[models.\"p1/m1\"]\nmodel = \"one\"\n").unwrap();
    let loaded = FileSnapshot::read(&path).unwrap().signature;

    let edit = PendingEdit::begin(&path, loaded, |file| {
        file.models.get_mut("p1/m1").unwrap().model = Some("two".to_owned());
        Ok(())
    })
    .expect("begin");
    // Another server writes first.
    std::fs::write(&path, "[models.\"p1/m1\"]\nmodel = \"other\"\n").unwrap();
    assert!(matches!(edit.commit(), Err(EditError::Conflict)));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[models.\"p1/m1\"]\nmodel = \"other\"\n",
        "the conflicting write changed nothing"
    );
}

/// A committed edit rolls back to the exact previous bytes, and REFUSES to
/// once the file changed again (that is somebody else's edit).
#[test]
fn rollback_restores_the_previous_bytes_and_refuses_a_changed_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("models.toml");
    std::fs::write(&path, "[models.\"p1/m1\"]\nmodel = \"one\"\n").unwrap();
    let loaded = FileSnapshot::read(&path).unwrap().signature;
    let edit = PendingEdit::begin(&path, loaded, |file| {
        file.models.get_mut("p1/m1").unwrap().model = Some("two".to_owned());
        Ok(())
    })
    .expect("begin");
    let committed = edit.commit().expect("commit");
    assert!(std::fs::read_to_string(&path).unwrap().contains("two"));

    // Somebody else writes after our commit: rollback must not clobber it.
    std::fs::write(&path, "[models.\"p1/m1\"]\nmodel = \"theirs\"\n").unwrap();
    let error = committed.rollback().unwrap_err().to_string();
    assert!(error.contains("refusing to roll back"), "{error}");
    assert!(std::fs::read_to_string(&path).unwrap().contains("theirs"));

    // Re-committing and rolling back while the file still holds our bytes
    // restores the exact previous content.
    let loaded = FileSnapshot::read(&path).unwrap().signature;
    let edit = PendingEdit::begin(&path, loaded, |file| {
        file.models.get_mut("p1/m1").unwrap().model = Some("three".to_owned());
        Ok(())
    })
    .expect("begin");
    let committed = edit.commit().expect("commit");
    committed.rollback().unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[models.\"p1/m1\"]\nmodel = \"theirs\"\n"
    );
}

/// An edit that creates the file is rolled back by deleting it again.
#[test]
fn rollback_deletes_a_file_the_edit_created() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("models.toml");
    let edit = PendingEdit::begin(&path, None, |file| {
        file.models.insert(
            "p1/m1".to_owned(),
            crate::config::ModelProfile {
                model: Some("m1".to_owned()),
                ..Default::default()
            },
        );
        Ok(())
    })
    .expect("begin");
    let committed = edit.commit().expect("commit");
    assert!(path.exists());
    committed.rollback().unwrap();
    assert!(!path.exists(), "the created file is removed");
}

/// `None` is a real base: a file that appeared after "I observed absent" is a
/// conflict, never silently overwritten.
#[test]
fn an_absent_base_conflicts_when_the_file_appeared_meanwhile() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("models.toml");
    let loaded = FileSnapshot::read(&path).unwrap().signature;
    assert!(loaded.is_none());
    // Another server created it first.
    std::fs::write(&path, "[models.\"p1/m1\"]\nmodel = \"theirs\"\n").unwrap();
    assert!(matches!(
        PendingEdit::begin(&path, None, |_| Ok(())),
        Err(EditError::Conflict)
    ));
    assert!(std::fs::read_to_string(&path).unwrap().contains("theirs"));
}

/// A stale base (the signature this server loaded) is a conflict even before
/// the write, and an absent file with no stale base is created cleanly.
#[test]
fn begin_compares_the_loaded_signature_and_creates_missing_files() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("nested/models.toml");
    let loaded = FileSnapshot::read(&path).unwrap().signature;
    assert!(loaded.is_none());
    let edit = PendingEdit::begin(&path, loaded, |file| {
        file.models.insert(
            "p1/m1".to_owned(),
            crate::config::ModelProfile {
                model: Some("m1".to_owned()),
                ..Default::default()
            },
        );
        Ok(())
    })
    .expect("begin");
    edit.commit().expect("commit");
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.contains("p1/m1"), "{written}");

    // The same file, loaded earlier, then changed on disk: begin refuses.
    let stale = FileSignature {
        len: 0,
        mtime: None,
        sha256: [7; 32],
    };
    assert!(matches!(
        PendingEdit::begin(&path, Some(stale), |_| Ok(())),
        Err(EditError::Conflict)
    ));
}

/// Two servers stage an edit from the SAME observed state, then commit on two
/// real threads: the file lock plus the final comparison means exactly one
/// write wins and the other gets a conflict — never a silent overwrite.
#[test]
fn two_concurrent_servers_cannot_both_commit_the_same_base() {
    use std::sync::{Arc, Barrier};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("models.toml");
    std::fs::write(&path, "[models.\"p1/m1\"]\nmodel = \"base\"\n").unwrap();
    let loaded = FileSnapshot::read(&path).unwrap().signature;
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for write in ["server-a", "server-b"] {
        let path = path.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let edit = PendingEdit::begin(&path, loaded, |file| {
                file.models.get_mut("p1/m1").unwrap().model = Some(write.to_owned());
                Ok(())
            })
            .expect("both servers read the same base");
            // Both staged edits exist before either commits.
            barrier.wait();
            match edit.commit() {
                Ok(_) => Some(write),
                Err(EditError::Conflict) => None,
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }));
    }
    let winners: Vec<_> = handles
        .into_iter()
        .filter_map(|handle| handle.join().unwrap())
        .collect();
    assert_eq!(winners.len(), 1, "exactly one commit may win: {winners:?}");
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.contains(winners[0]), "{written}");
    assert!(
        !written.contains(if winners[0] == "server-a" {
            "server-b"
        } else {
            "server-a"
        }),
        "the loser's bytes never reach the file: {written}"
    );
    // The lock file exists beside the models file and is empty/harmless.
    assert!(temp.path().join("models.toml.lock").exists());
}
