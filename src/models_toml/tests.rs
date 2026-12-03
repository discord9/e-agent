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

    // Rolling the staged edit back restores the exact previous bytes.
    edit.rollback().unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[models.\"p1/m1\"]\nmodel = \"one\"\n"
    );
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
    edit.commit().unwrap();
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
