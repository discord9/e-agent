use super::*;
use std::net::{Ipv4Addr, Ipv6Addr};

fn write_config(dir: &Path, contents: &str) -> PathBuf {
    let path = dir.join("config.toml");
    std::fs::write(&path, contents).unwrap();
    path
}

#[test]
fn parses_session_backend_config() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();

    // Default (no [session] section) -> Jsonl
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
"#,
    );
    let config = Config::from_path(&path).unwrap();
    assert!(matches!(
        config.session_backend(),
        SessionBackend::Sqlite { path: None }
    ));

    // Explicit jsonl
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[session]
backend = "jsonl"
"#,
    );
    let config = Config::from_path(&path).unwrap();
    assert!(matches!(config.session_backend(), SessionBackend::Jsonl));

    // Greptime with connection string
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[session]
backend = "greptime"
conn = "host=127.0.0.1 port=4002 dbname=public"
"#,
    );
    let config = Config::from_path(&path).unwrap();
    match config.session_backend() {
        SessionBackend::Greptime { conn } => {
            assert_eq!(conn, "host=127.0.0.1 port=4002 dbname=public");
        }
        _ => panic!("expected Greptime backend"),
    }
}

#[test]
fn resolves_toml_profile() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://api.kimi.com/coding/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
reasoning_effort = "max"
"#,
    );
    let resolved = Config::from_path(&path).unwrap().resolve(None).unwrap();
    assert_eq!(resolved.base_url, "https://api.kimi.com/coding/v1");
    assert_eq!(resolved.model, "k3");
    assert_eq!(resolved.display, "kimi/k3");
    assert_eq!(resolved.api_key, "key");
    assert_eq!(resolved.reasoning_effort.as_deref(), Some("max"));
    assert!(resolved.context_window.is_none());
}

#[test]
fn resolves_context_window_from_model_profile() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://api.kimi.com/coding/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
context_window = 131072
"#,
    );
    let resolved = Config::from_path(&path).unwrap().resolve(None).unwrap();
    assert_eq!(resolved.context_window, Some(131072));
}

#[test]
fn vision_defaults_to_true_and_reads_from_model_profile() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://api.kimi.com/coding/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
"#,
    );
    // Absent `vision` means vision-capable.
    let resolved = Config::from_path(&path).unwrap().resolve(None).unwrap();
    assert!(resolved.vision);

    // An explicit `vision = false` opts a text-only model out.
    let path = write_config(
        temp.path(),
        r#"
default = "deepseek/v3"
[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
api_key_file = "key"
[models."deepseek/v3"]
model = "deepseek-chat"
vision = false
"#,
    );
    let resolved = Config::from_path(&path).unwrap().resolve(None).unwrap();
    assert!(!resolved.vision);

    // The opt-out profile still fails the vision gate, with the existing
    // message (it names the wire model and says images are unsupported).
    let image = crate::agent::ImagePart {
        hash: "x".into(),
        mime: "image/png".into(),
    };
    let error = crate::agent::ensure_vision_supported(
        &resolved.model,
        resolved.vision,
        &[crate::agent::Message::User {
            content: "hi".into(),
            images: vec![image],
        }],
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("deepseek-chat does not support image input"),
        "{error:#}"
    );
}

#[test]
fn thinking_defaults_to_false_and_reads_from_model_profile() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "deepseek/v3"
[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
api_key_file = "key"
[models."deepseek/v3"]
model = "deepseek-chat"
reasoning_effort = "max"
thinking = true
"#,
    );
    let resolved = Config::from_path(&path).unwrap().resolve(None).unwrap();
    assert!(resolved.thinking);

    // Absent `thinking` means false (deepseek-style default).
    let path = write_config(
        temp.path(),
        r#"
default = "deepseek/v3"
[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
api_key_file = "key"
[models."deepseek/v3"]
model = "deepseek-chat"
reasoning_effort = "high"
"#,
    );
    let resolved = Config::from_path(&path).unwrap().resolve(None).unwrap();
    assert!(!resolved.thinking);
}

#[test]
fn deepseek_compat_defaults_to_false_and_reads_from_model_profile() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "deepseek/v3"
[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
api_key_file = "key"
[models."deepseek/v3"]
model = "deepseek-chat"
reasoning_effort = "high"
thinking = true
deepseek_compat = true
"#,
    );
    let resolved = Config::from_path(&path).unwrap().resolve(None).unwrap();
    assert!(resolved.deepseek_compat);
    assert!(resolved.thinking);

    // Absent `deepseek_compat` means false (backward compatible: every
    // existing config keeps the pre-feature wire unchanged).
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://api.kimi.com/coding/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
reasoning_effort = "high"
"#,
    );
    let resolved = Config::from_path(&path).unwrap().resolve(None).unwrap();
    assert!(!resolved.deepseek_compat);
}

#[test]
fn roles_main_falls_back_when_no_default() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
[providers.kimi]
base_url = "https://api.kimi.com/coding/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[roles]
main = "kimi/k3"
subagent = "kimi/k3"
"#,
    );
    let resolved = Config::from_path(&path).unwrap().resolve(None).unwrap();
    assert_eq!(resolved.model, "k3");
    assert_eq!(resolved.display, "kimi/k3");
}

#[test]
fn explicit_default_wins_over_roles_main() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k2"
[providers.kimi]
base_url = "https://api.kimi.com/coding/v1"
api_key_file = "key"
[models."kimi/k2"]
model = "k2"
[models."kimi/k3"]
model = "k3"
[roles]
main = "kimi/k3"
"#,
    );
    let resolved = Config::from_path(&path).unwrap().resolve(None).unwrap();
    assert_eq!(
        resolved.model, "k2",
        "explicit default wins over [roles] main"
    );
}

#[test]
fn web_search_key_from_file_env_or_absent() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("exa-key"), "  exa-secret\n").unwrap();

    // Absent section: no key.
    let bare = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://x"
api_key_file = "exa-key"
[models."kimi/k3"]
model = "k3"
"#,
    );
    assert_eq!(
        Config::from_path(&bare).unwrap().web_search_key().unwrap(),
        None
    );

    // api_key_file (relative to the config file's directory).
    let with_file = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://x"
api_key_file = "exa-key"
[models."kimi/k3"]
model = "k3"
[web_search]
api_key_file = "exa-key"
"#,
    );
    assert_eq!(
        Config::from_path(&with_file)
            .unwrap()
            .web_search_key()
            .unwrap(),
        Some("exa-secret".to_owned())
    );

    // Both set: rejected.
    let both = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://x"
api_key_file = "exa-key"
[models."kimi/k3"]
model = "k3"
[web_search]
api_key_file = "exa-key"
api_key_env = "SOME_VAR"
"#,
    );
    assert!(
        Config::from_path(&both)
            .unwrap()
            .web_search_key()
            .unwrap_err()
            .to_string()
            .contains("exactly one")
    );
}

#[test]
fn web_search_provider_resolves_searxng_and_validates() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("exa-key"), "exa-secret").unwrap();

    // SearXNG: base_url, no credential.
    let searxng = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://x"
api_key_file = "exa-key"
[models."kimi/k3"]
model = "k3"
[web_search]
provider = "searxng"
base_url = "http://127.0.0.1:8088"
"#,
    );
    let config = Config::from_path(&searxng).unwrap();
    assert_eq!(
        config.web_search_provider().unwrap(),
        Some(WebSearchProvider::Searxng {
            base_url: "http://127.0.0.1:8088".into()
        })
    );
    // A SearXNG section carries no Exa key.
    assert_eq!(config.web_search_key().unwrap(), None);

    // Exa stays the default and keeps the exactly-one-key rule.
    let exa = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://x"
api_key_file = "exa-key"
[models."kimi/k3"]
model = "k3"
[web_search]
api_key_file = "exa-key"
"#,
    );
    let config = Config::from_path(&exa).unwrap();
    assert_eq!(
        config.web_search_provider().unwrap(),
        Some(WebSearchProvider::Exa)
    );
    assert_eq!(config.web_search_key().unwrap(), Some("exa-secret".into()));

    // SearXNG forbids a key (file or env).
    for provider_line in [
        "api_key_file = \"exa-key\"\n",
        "api_key_env = \"SOME_VAR\"\n",
    ] {
        let both = write_config(
            temp.path(),
            &format!(
                r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://x"
api_key_file = "exa-key"
[models."kimi/k3"]
model = "k3"
[web_search]
provider = "searxng"
base_url = "http://127.0.0.1:8088"
{provider_line}"#
            ),
        );
        let error = Config::from_path(&both)
            .unwrap()
            .web_search_provider()
            .unwrap_err()
            .to_string();
        assert!(error.contains("must not set"), "{error}");
    }

    // SearXNG requires base_url.
    let missing = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://x"
api_key_file = "exa-key"
[models."kimi/k3"]
model = "k3"
[web_search]
provider = "searxng"
"#,
    );
    let error = Config::from_path(&missing)
        .unwrap()
        .web_search_provider()
        .unwrap_err()
        .to_string();
    assert!(error.contains("requires `base_url`"), "{error}");

    // Unknown provider values are rejected.
    let unknown = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://x"
api_key_file = "exa-key"
[models."kimi/k3"]
model = "k3"
[web_search]
provider = "google"
"#,
    );
    let error = Config::from_path(&unknown)
        .unwrap()
        .web_search_provider()
        .unwrap_err()
        .to_string();
    assert!(error.contains("not supported"), "{error}");
}

#[test]
fn web_search_deepseek_requires_one_key_and_forbids_base_url() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("ds-key"), "  deepseek-secret\n").unwrap();
    let config_for = |section: &str| {
        let path = write_config(
            temp.path(),
            &format!(
                r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://x"
api_key_file = "ds-key"
[models."kimi/k3"]
model = "k3"
[web_search]
provider = "deepseek"
{section}"#
            ),
        );
        Config::from_path(&path).unwrap()
    };
    let key_error = |section: &str| {
        config_for(section)
            .web_search_key()
            .unwrap_err()
            .to_string()
    };

    // api_key_file (relative to the config file's directory).
    let config = config_for("api_key_file = \"ds-key\"\n");
    assert_eq!(
        config.web_search_provider().unwrap(),
        Some(WebSearchProvider::Deepseek)
    );
    assert_eq!(
        config.web_search_key().unwrap(),
        Some("deepseek-secret".into())
    );

    // api_key_env resolves (trimmed).
    unsafe { std::env::set_var("E_AGENT_TEST_WEB_SEARCH_KEY", " env-secret ") };
    let config = config_for("api_key_env = \"E_AGENT_TEST_WEB_SEARCH_KEY\"\n");
    assert_eq!(config.web_search_key().unwrap(), Some("env-secret".into()));

    // An unset api_key_env is an error, like Exa.
    let error = key_error("api_key_env = \"E_AGENT_TEST_UNSET_WEB_SEARCH_KEY\"\n");
    assert!(error.contains("is not set"), "{error}");

    // A blank env value is an error too.
    unsafe { std::env::set_var("E_AGENT_TEST_WEB_SEARCH_KEY", "   ") };
    let error = key_error("api_key_env = \"E_AGENT_TEST_WEB_SEARCH_KEY\"\n");
    assert!(error.contains("is empty"), "{error}");

    // No key source at all.
    let error = key_error("");
    assert!(error.contains("exactly one"), "{error}");

    // Both key sources set.
    let error =
        key_error("api_key_file = \"ds-key\"\napi_key_env = \"E_AGENT_TEST_WEB_SEARCH_KEY\"\n");
    assert!(error.contains("exactly one"), "{error}");

    // An unreadable key file disables the tool instead of failing, like Exa.
    let config = config_for("api_key_file = \"missing-key\"\n");
    assert_eq!(config.web_search_key().unwrap(), None);

    // `base_url` is rejected: the DeepSeek endpoints are fixed.
    for base_url in [
        "base_url = \"https://proxy.example\"\n",
        "base_url = \"https://api.deepseek.com\"\n",
    ] {
        let config = config_for(&format!("api_key_file = \"ds-key\"\n{base_url}"));
        let error = config.web_search_provider().unwrap_err().to_string();
        assert!(error.contains("must not set `base_url`"), "{error}");
    }
    unsafe { std::env::remove_var("E_AGENT_TEST_WEB_SEARCH_KEY") };
}

/// The `[web_search] fetch_provider` field: `local` by default, `deepseek`
/// by explicit opt-in, nothing else.
#[test]
fn web_fetch_provider_defaults_to_local_and_validates() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let config_for = |section: &str| {
        let path = write_config(
            temp.path(),
            &format!(
                r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://x"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
{section}"#
            ),
        );
        Config::from_path(&path).unwrap()
    };

    // Absent `[web_search]`: no fetch backend to report.
    assert_eq!(config_for("").web_fetch_provider().unwrap(), None);

    // Absent, blank and explicit `local` all mean this process.
    for field in [
        "",
        "fetch_provider = \"\"\n",
        "fetch_provider = \"local\"\n",
    ] {
        let config = config_for(&format!(
            "[web_search]\nprovider = \"searxng\"\nbase_url = \"http://127.0.0.1:8088\"\n{field}"
        ));
        assert_eq!(
            config.web_fetch_provider().unwrap(),
            Some(WebFetchProvider::Local),
            "{field}"
        );
    }

    let config = config_for(
        "[web_search]\nprovider = \"deepseek\"\napi_key_file = \"key\"\nfetch_provider = \"deepseek\"\n",
    );
    assert_eq!(
        config.web_fetch_provider().unwrap(),
        Some(WebFetchProvider::Deepseek)
    );

    // Unknown values are a config error, reported by both resolvers.
    let config = config_for("[web_search]\nfetch_provider = \"remote\"\n");
    for error in [
        config.web_fetch_provider().unwrap_err().to_string(),
        config.web_search_provider().unwrap_err().to_string(),
    ] {
        assert!(error.contains("`fetch_provider` `remote`"), "{error}");
        assert!(error.contains("expected `local` or `deepseek`"), "{error}");
    }
}

/// A SearXNG search may carry the credential a DeepSeek fetch needs, and
/// nothing else may.
#[test]
fn searxng_allows_a_key_only_for_a_deepseek_fetch() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("ds-key"), "  deepseek-secret\n").unwrap();
    let config_for = |field: &str| {
        let path = write_config(
            temp.path(),
            &format!(
                r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://x"
api_key_file = "ds-key"
[models."kimi/k3"]
model = "k3"
[web_search]
provider = "searxng"
base_url = "http://127.0.0.1:8088"
{field}"#
            ),
        );
        Config::from_path(&path).unwrap()
    };

    // Allowed with `fetch_provider = "deepseek"`: search to SearXNG, fetch
    // key resolved for DeepSeek.
    let config = config_for("fetch_provider = \"deepseek\"\napi_key_file = \"ds-key\"\n");
    assert_eq!(
        config.web_search_provider().unwrap(),
        Some(WebSearchProvider::Searxng {
            base_url: "http://127.0.0.1:8088".into()
        })
    );
    assert_eq!(
        config.web_fetch_provider().unwrap(),
        Some(WebFetchProvider::Deepseek)
    );
    assert_eq!(
        config.web_search_key().unwrap(),
        Some("deepseek-secret".into())
    );

    // Still forbidden without it, for both key fields.
    for field in [
        "api_key_file = \"ds-key\"\n",
        "api_key_env = \"E_AGENT_TEST_FETCH_KEY\"\n",
        "fetch_provider = \"local\"\napi_key_file = \"ds-key\"\n",
    ] {
        let config = config_for(field);
        let error = config.web_search_provider().unwrap_err().to_string();
        assert!(error.contains("must not set"), "{field}: {error}");
        // The key resolver runs the same validation, so it rejects it too.
        assert!(config.web_search_key().is_err(), "{field}");
    }

    // With no key field a SearXNG search needs no credential at all.
    assert_eq!(config_for("").web_search_key().unwrap(), None);

    // A DeepSeek fetch without any credential is a config error, not a
    // silently local fetch.
    let error = config_for("fetch_provider = \"deepseek\"\n")
        .web_search_key()
        .unwrap_err()
        .to_string();
    assert!(error.contains("exactly one"), "{error}");
}

#[test]
fn resolves_role_routing_and_falls_back_when_unrouted() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://api.kimi.com/coding/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[models."kimi/k2"]
model = "k2"
[roles]
subagent = "kimi/k2"
"#,
    );
    let config = Config::from_path(&path).unwrap();
    let subagent = config.resolve_role("subagent").unwrap().unwrap();
    assert_eq!(subagent.model, "k2");
    assert_eq!(subagent.display, "kimi/k2");
    assert!(config.resolve_role("reviewer").unwrap().is_none());
}

#[test]
fn reports_missing_role_profile() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://api.kimi.com/coding/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[roles]
subagent = "kimi/nope"
"#,
    );
    assert!(
        Config::from_path(&path)
            .unwrap()
            .resolve_role("subagent")
            .unwrap_err()
            .to_string()
            .contains("model profile `kimi/nope` is not defined")
    );
}

#[test]
fn sandbox_project_selects_and_narrows_global_writable() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let external = temp.path().join("external");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(external.join("child")).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            r#"
[sandbox]
enabled = false
writable_paths = ["{}"]
"#,
            external.display()
        ),
    );
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!(
            r#"
[sandbox]
writable_paths = ["{}"]
"#,
            external.join("child").display()
        ),
    )
    .unwrap();
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert!(!sandbox.enabled);
    assert_eq!(
        sandbox.writable_paths,
        vec![external.join("child").to_str().unwrap()],
        "global writable root is narrowed to the project subpath"
    );
    assert!(sandbox.readable_paths.is_empty());
}

#[test]
fn sandbox_project_readable_child_of_global_writable_is_rejected() {
    // Merging keeps the global writable root, so a project read-only
    // child of it would be a read-only child under a writable root —
    // rejected by normalize_roots instead of silently re-adding write
    // authority.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let external = temp.path().join("external");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(external.join("child")).unwrap();
    let path = write_config(
        temp.path(),
        &format!("[sandbox]\nwritable_paths = [\"{}\"]\n", external.display()),
    );
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!(
            "[sandbox]\nreadable_paths = [\"{}\"]\n",
            external.join("child").display()
        ),
    )
    .unwrap();
    let error = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("read-only child") && error.contains("unsupported"),
        "{error}"
    );
}

#[test]
fn sandbox_project_accumulates_unrelated_roots_and_narrows() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let keep = temp.path().join("keep");
    let parent = temp.path().join("parent");
    let child = parent.join("child");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&keep).unwrap();
    std::fs::create_dir_all(&child).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            "[sandbox]\nwritable_paths = [\"{}\", \"{}\"]\n",
            keep.display(),
            parent.display()
        ),
    );
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!("[sandbox]\nwritable_paths = [\"{}\"]\n", child.display()),
    )
    .unwrap();
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert_eq!(
        sandbox.writable_paths,
        vec![keep.to_str().unwrap(), child.to_str().unwrap()],
        "unrelated global root accumulated, ancestor replaced by subpath"
    );
    assert!(sandbox.readable_paths.is_empty());
}

#[test]
fn sandbox_project_narrows_global_writable_root() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let external = temp.path().join("external");
    let child = external.join("child");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&child).unwrap();
    let path = write_config(
        temp.path(),
        &format!("[sandbox]\nwritable_paths = [\"{}\"]\n", external.display()),
    );
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!("[sandbox]\nwritable_paths = [\"{}\"]\n", child.display()),
    )
    .unwrap();
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert_eq!(
        sandbox.writable_paths,
        vec![child.to_str().unwrap()],
        "global root replaced by the narrower project subpath"
    );
    assert!(
        !sandbox
            .writable_paths
            .contains(&external.to_str().unwrap().to_owned())
    );
    assert!(sandbox.readable_paths.is_empty());
}

#[test]
fn sandbox_project_multiple_narrowing_subpaths_all_survive() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let external = temp.path().join("external");
    let x = external.join("x");
    let z = external.join("z");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&x).unwrap();
    std::fs::create_dir_all(&z).unwrap();
    let path = write_config(
        temp.path(),
        &format!("[sandbox]\nwritable_paths = [\"{}\"]\n", external.display()),
    );
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!(
            "[sandbox]\nwritable_paths = [\"{}\", \"{}\"]\n",
            x.display(),
            z.display()
        ),
    )
    .unwrap();
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert_eq!(
        sandbox.writable_paths,
        vec![x.to_str().unwrap(), z.to_str().unwrap()],
        "both narrowing subpaths kept, ancestor dropped"
    );
}

#[test]
fn sandbox_project_equal_to_global_is_noop() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let external = temp.path().join("external");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&external).unwrap();
    let path = write_config(
        temp.path(),
        &format!("[sandbox]\nwritable_paths = [\"{}\"]\n", external.display()),
    );
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!("[sandbox]\nwritable_paths = [\"{}\"]\n", external.display()),
    )
    .unwrap();
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert_eq!(
        sandbox.writable_paths,
        vec![external.to_str().unwrap()],
        "project root equal to the global root changes nothing"
    );
}

#[test]
fn sandbox_without_project_config_is_pure_global() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let writable = temp.path().join("writable");
    let readable = temp.path().join("readable");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&writable).unwrap();
    std::fs::create_dir_all(&readable).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            "[sandbox]\nwritable_paths = [\"{}\"]\nreadable_paths = [\"{}\"]\n",
            writable.display(),
            readable.display()
        ),
    );
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert_eq!(sandbox.writable_paths, vec![writable.to_str().unwrap()]);
    assert_eq!(sandbox.readable_paths, vec![readable.to_str().unwrap()]);
}

#[test]
fn sandbox_project_subset_validation_still_applies() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let external = temp.path().join("external");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&external).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let path = write_config(
        temp.path(),
        &format!("[sandbox]\nwritable_paths = [\"{}\"]\n", external.display()),
    );
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!("[sandbox]\nwritable_paths = [\"{}\"]\n", outside.display()),
    )
    .unwrap();
    let error = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("not within any globally authorized writable root"),
        "{error}"
    );
    assert!(error.contains("project-local"), "{error}");
    assert!(error.contains("user-level config"), "{error}");
}

#[test]
fn sandbox_normalize_does_not_undo_narrowing() {
    // The narrowed child must survive normalize_roots (which folds
    // children into parents): the global ancestor is gone, so nothing
    // re-expands it.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let keep = temp.path().join("keep");
    let external = temp.path().join("external");
    let child = external.join("child");
    let readable = temp.path().join("readable");
    let readable_child = readable.join("rc");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    for dir in [&keep, &child, &readable_child] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let path = write_config(
        temp.path(),
        &format!(
            "[sandbox]\nwritable_paths = [\"{}\", \"{}\"]\nreadable_paths = [\"{}\"]\n",
            keep.display(),
            external.display(),
            readable.display()
        ),
    );
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!(
            "[sandbox]\nwritable_paths = [\"{}\"]\nreadable_paths = [\"{}\"]\n",
            child.display(),
            readable_child.display()
        ),
    )
    .unwrap();
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert_eq!(
        sandbox.writable_paths,
        vec![keep.to_str().unwrap(), child.to_str().unwrap()],
        "writable narrowing survives normalize_roots; unrelated root kept"
    );
    assert_eq!(
        sandbox.readable_paths,
        vec![readable_child.to_str().unwrap()],
        "readable narrowing survives normalize_roots"
    );
}

#[cfg(unix)]
#[test]
fn sandbox_rejects_read_only_child_under_writable_parent_after_canonicalization() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let writable = temp.path().join("writable");
    let child = writable.join("child");
    let alias = temp.path().join("alias");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&child).unwrap();
    symlink(&child, &alias).unwrap();
    let path = write_config(
        temp.path(),
        &format!("[sandbox]\nwritable_paths = [\"{}\"]\n", writable.display()),
    );
    let config = Config::from_path(&path).unwrap();
    for selected in [&child, &alias] {
        std::fs::write(
            workspace.join(".e-agent/config.toml"),
            format!(
                "[sandbox]\nwritable_paths = [\"{}\"]\nreadable_paths = [\"{}\"]\n",
                writable.display(),
                selected.display()
            ),
        )
        .unwrap();
        let error = config.sandbox(&workspace).unwrap_err().to_string();
        assert!(
            error.contains("read-only child") && error.contains("unsupported"),
            "{error}"
        );
    }
}

#[test]
fn sandbox_allows_read_only_parent_with_writable_child() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let parent = temp.path().join("parent");
    let child = parent.join("child");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&child).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            "[sandbox]\nreadable_paths = [\"{}\"]\nwritable_paths = [\"{}\"]\n",
            parent.display(),
            child.display()
        ),
    );
    let policy = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert_eq!(policy.readable_paths, vec![parent.to_str().unwrap()]);
    assert_eq!(policy.writable_paths, vec![child.to_str().unwrap()]);
}

/// A configured readable path that is a symlink must keep the canonical
/// path in `readable_paths` (the file-tool security boundary) AND surface a
/// (canonical source, configured dest) pair in `readable_mounts` so the
/// configured location is visible inside the sandbox.
#[cfg(unix)]
#[test]
fn sandbox_resolves_readable_symlink_into_configured_mount() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let target = temp.path().join("cargo-home");
    let alias = temp.path().join(".cargo");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    symlink(&target, &alias).unwrap();
    let path = write_config(
        temp.path(),
        &format!("[sandbox]\nreadable_paths = [\"{}\"]\n", alias.display()),
    );
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    let canonical = std::fs::canonicalize(&target).unwrap();
    assert_eq!(
        sandbox.readable_paths,
        vec![canonical.to_str().unwrap()],
        "readable_paths stays canonical (file-tool security boundary)"
    );
    assert_eq!(
        sandbox.readable_mounts,
        vec![(
            canonical.to_str().unwrap().to_owned(),
            alias.to_str().unwrap().to_owned()
        )],
        "the configured alias is mounted at its configured location"
    );
    assert!(
        sandbox.writable_mounts.is_empty(),
        "no writable mounts configured"
    );
}

/// The `~/.cargo` scenario: a readable symlink alias whose canonical target
/// is also configured writable. `normalize_roots` drops the readable root
/// from `readable_paths`, but the configured alias must survive in
/// `readable_mounts` — that is the whole point of the mounts.
#[cfg(unix)]
#[test]
fn sandbox_keeps_readable_symlink_mount_shadowed_by_writable_target() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let target = temp.path().join("cargo-home");
    let alias = temp.path().join(".cargo");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    symlink(&target, &alias).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            "[sandbox]\nreadable_paths = [\"{}\"]\nwritable_paths = [\"{}\"]\n",
            alias.display(),
            target.display()
        ),
    );
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    let canonical = std::fs::canonicalize(&target).unwrap();
    assert_eq!(
        sandbox.writable_paths,
        vec![canonical.to_str().unwrap()],
        "writable root stays canonical"
    );
    assert!(
        sandbox.readable_paths.is_empty(),
        "readable root shadowed by the writable root is dropped from readable_paths"
    );
    assert_eq!(
        sandbox.readable_mounts,
        vec![(
            canonical.to_str().unwrap().to_owned(),
            alias.to_str().unwrap().to_owned()
        )],
        "the shadowed readable alias still mounts at its configured location"
    );
    assert_eq!(
        sandbox.writable_mounts,
        vec![(
            canonical.to_str().unwrap().to_owned(),
            canonical.to_str().unwrap().to_owned()
        )],
        "the writable canonical self-mount is recorded"
    );
}

/// After project narrowing, the configured mounts are filtered by the FINAL
/// canonical roots: the narrowed-away global writable parent mount is
/// stale and must not let bash regain the removed authority.
#[test]
fn sandbox_narrowing_drops_stale_global_writable_parent_mount() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let external = temp.path().join("external");
    let child = external.join("child");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&child).unwrap();
    let path = write_config(
        temp.path(),
        &format!("[sandbox]\nwritable_paths = [\"{}\"]\n", external.display()),
    );
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!("[sandbox]\nwritable_paths = [\"{}\"]\n", child.display()),
    )
    .unwrap();
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert_eq!(
        sandbox.writable_mounts,
        vec![(
            child.to_str().unwrap().to_owned(),
            child.to_str().unwrap().to_owned()
        )],
        "only the narrowed child mount survives"
    );
    assert!(
        !sandbox
            .writable_mounts
            .iter()
            .any(|(source, _)| Path::new(source) == external),
        "the stale global writable parent must not resurface as a mount"
    );
}

/// Unrelated global mounts keep their sources inside final roots and
/// survive the post-narrowing filter; only the narrowed-away ancestor is
/// dropped.
#[test]
fn sandbox_narrowing_keeps_unrelated_global_writable_mounts() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let keep = temp.path().join("keep");
    let external = temp.path().join("external");
    let child = external.join("child");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&keep).unwrap();
    std::fs::create_dir_all(&child).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            "[sandbox]\nwritable_paths = [\"{}\", \"{}\"]\n",
            keep.display(),
            external.display()
        ),
    );
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!("[sandbox]\nwritable_paths = [\"{}\"]\n", child.display()),
    )
    .unwrap();
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert_eq!(
        sandbox.writable_mounts,
        vec![
            (
                child.to_str().unwrap().to_owned(),
                child.to_str().unwrap().to_owned()
            ),
            (
                keep.to_str().unwrap().to_owned(),
                keep.to_str().unwrap().to_owned()
            ),
        ],
        "the unrelated global mount survives; the narrowed-away ancestor is gone"
    );
}

/// An independent RO alias mount whose source lies inside a final writable
/// root survives the post-narrowing filter (its dest differs from the
/// writable self-mount), while the stale global writable parent mount is
/// dropped.
#[cfg(unix)]
#[test]
fn sandbox_narrowing_keeps_ro_alias_mount_inside_final_writable_root() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let external = temp.path().join("external");
    let child = external.join("child");
    let alias = temp.path().join("alias");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&child).unwrap();
    symlink(&child, &alias).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            "[sandbox]\nwritable_paths = [\"{}\"]\nreadable_paths = [\"{}\"]\n",
            external.display(),
            alias.display()
        ),
    );
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!("[sandbox]\nwritable_paths = [\"{}\"]\n", child.display()),
    )
    .unwrap();
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    let canonical_child = std::fs::canonicalize(&child).unwrap();
    // The stale global writable parent mount is gone…
    assert!(
        !sandbox
            .writable_mounts
            .iter()
            .any(|(source, _)| Path::new(source) == external),
        "stale global writable parent mount must be dropped"
    );
    assert_eq!(
        sandbox.writable_mounts,
        vec![(
            canonical_child.to_str().unwrap().to_owned(),
            canonical_child.to_str().unwrap().to_owned()
        )],
        "only the narrowed writable child mount survives"
    );
    // …but the independent RO alias destination whose source lies inside
    // the final writable root is preserved.
    assert_eq!(
        sandbox.readable_mounts,
        vec![(
            canonical_child.to_str().unwrap().to_owned(),
            alias.to_str().unwrap().to_owned()
        )],
        "the RO alias mount inside the final writable root survives"
    );
}

/// Two configured aliases of the same canonical source with different
/// destinations must BOTH survive as mount entries (dedup only collapses
/// identical source+dest pairs), while the canonical authority path vector
/// still deduplicates by source.
#[cfg(unix)]
#[test]
fn sandbox_preserves_same_source_writable_aliases_with_different_dests() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let target = temp.path().join("data-home");
    let alias1 = temp.path().join(".data1");
    let alias2 = temp.path().join(".data2");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    symlink(&target, &alias1).unwrap();
    symlink(&target, &alias2).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            "[sandbox]\nwritable_paths = [\"{}\", \"{}\"]\n",
            alias1.display(),
            alias2.display()
        ),
    );
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    let canonical = std::fs::canonicalize(&target).unwrap();
    // Canonical authority stays deduplicated by source…
    assert_eq!(
        sandbox.writable_paths,
        vec![canonical.to_str().unwrap()],
        "canonical authority vector dedups by source"
    );
    // …while both configured destinations are preserved as mount entries.
    assert_eq!(
        sandbox.writable_mounts,
        vec![
            (
                canonical.to_str().unwrap().to_owned(),
                alias1.to_str().unwrap().to_owned()
            ),
            (
                canonical.to_str().unwrap().to_owned(),
                alias2.to_str().unwrap().to_owned()
            ),
        ],
        "same-source writable aliases with different destinations both survive"
    );
    assert!(sandbox.readable_mounts.is_empty());
}

/// Readable same-source aliases behave symmetrically: both configured
/// destinations survive as RO mount entries, canonical authority dedups.
#[cfg(unix)]
#[test]
fn sandbox_preserves_same_source_readable_aliases_with_different_dests() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let target = temp.path().join("rustup-home");
    let alias1 = temp.path().join(".rustup1");
    let alias2 = temp.path().join(".rustup2");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    symlink(&target, &alias1).unwrap();
    symlink(&target, &alias2).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            "[sandbox]\nreadable_paths = [\"{}\", \"{}\"]\n",
            alias1.display(),
            alias2.display()
        ),
    );
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    let canonical = std::fs::canonicalize(&target).unwrap();
    assert_eq!(
        sandbox.readable_paths,
        vec![canonical.to_str().unwrap()],
        "canonical authority vector dedups by source"
    );
    assert_eq!(
        sandbox.readable_mounts,
        vec![
            (
                canonical.to_str().unwrap().to_owned(),
                alias1.to_str().unwrap().to_owned()
            ),
            (
                canonical.to_str().unwrap().to_owned(),
                alias2.to_str().unwrap().to_owned()
            ),
        ],
        "same-source readable aliases with different destinations both survive"
    );
    assert!(sandbox.writable_mounts.is_empty());
}

/// Exact-file same-source aliases are preserved the same way: both
/// configured destinations survive, the canonical exact file dedups.
#[cfg(unix)]
#[test]
fn sandbox_preserves_same_source_exact_file_aliases() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let target = temp.path().join("exact");
    let alias1 = temp.path().join("exact1");
    let alias2 = temp.path().join("exact2");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(&target, "old").unwrap();
    symlink(&target, &alias1).unwrap();
    symlink(&target, &alias2).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            "[sandbox]\nwritable_paths = [\"{}\", \"{}\"]\n",
            alias1.display(),
            alias2.display()
        ),
    );
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    let canonical = std::fs::canonicalize(&target).unwrap();
    assert_eq!(
        sandbox.writable_paths,
        vec![canonical.to_str().unwrap()],
        "canonical exact-file authority dedups by source"
    );
    assert_eq!(
        sandbox.writable_mounts,
        vec![
            (
                canonical.to_str().unwrap().to_owned(),
                alias1.to_str().unwrap().to_owned()
            ),
            (
                canonical.to_str().unwrap().to_owned(),
                alias2.to_str().unwrap().to_owned()
            ),
        ],
        "same-source exact-file aliases with different destinations both survive"
    );
    assert!(sandbox.readable_mounts.is_empty());
}

/// Writable symlink roots behave symmetrically: canonical in
/// `writable_paths`, configured dest in `writable_mounts`.
#[cfg(unix)]
#[test]
fn sandbox_resolves_writable_symlink_into_configured_mount() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let target = temp.path().join("cargo-home");
    let alias = temp.path().join(".cargo");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    symlink(&target, &alias).unwrap();
    let path = write_config(
        temp.path(),
        &format!("[sandbox]\nwritable_paths = [\"{}\"]\n", alias.display()),
    );
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    let canonical = std::fs::canonicalize(&target).unwrap();
    assert_eq!(
        sandbox.writable_paths,
        vec![canonical.to_str().unwrap()],
        "writable_paths stays canonical"
    );
    assert_eq!(
        sandbox.writable_mounts,
        vec![(
            canonical.to_str().unwrap().to_owned(),
            alias.to_str().unwrap().to_owned()
        )],
        "the writable alias mounts at its configured location"
    );
    assert!(sandbox.readable_mounts.is_empty());
}

#[test]
fn project_sandbox_rejects_unknown_fields() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    let path = write_config(temp.path(), "");
    let config = Config::from_path(&path).unwrap();
    for field in [
        "readible_paths = []",
        "writable = []",
        "future_policy = true",
    ] {
        std::fs::write(
            workspace.join(".e-agent/config.toml"),
            format!("[other]\nfuture = true\n[sandbox]\n{field}\n"),
        )
        .unwrap();
        let error = config.sandbox(&workspace).unwrap_err().to_string();
        assert!(error.contains("cannot parse project config"), "{error}");
    }
}

#[test]
fn project_sandbox_policy_switch_fields_are_per_key_overrides() {
    // The policy-switch scalars (enabled/network/workspace_writable) are
    // project overrides, not rejected fields: each key present in the
    // project config replaces the global value, absent keys keep it.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    let path = write_config(
        temp.path(),
        "[sandbox]\nenabled = true\nnetwork = true\nworkspace_writable = true\n",
    );
    let config = Config::from_path(&path).unwrap();
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        "[sandbox]\nenabled = false\nnetwork = false\n",
    )
    .unwrap();
    let sandbox = config.sandbox(&workspace).unwrap();
    assert!(!sandbox.enabled);
    assert!(!sandbox.network);
    assert!(sandbox.workspace_writable);
}

#[test]
fn sandbox_project_empty_rejections_aliases_and_malformed() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let writable = temp.path().join("writable");
    let readable = temp.path().join("readable");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(writable.join("child")).unwrap();
    std::fs::create_dir_all(&readable).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            r#"
[sandbox]
writable_paths = ["{}", "{}"]
readable_paths = ["{}"]
"#,
            writable.display(),
            writable.join(".").display(),
            readable.display()
        ),
    );
    let config = Config::from_path(&path).unwrap();

    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        "[sandbox]\nwritable_paths = []\nreadable_paths = []\n",
    )
    .unwrap();
    // Empty project arrays no longer clear the global policy: with
    // nothing to narrow or accumulate, the merged policy is pure global.
    let empty = config.sandbox(&workspace).unwrap();
    assert_eq!(empty.writable_paths, vec![writable.to_str().unwrap()]);
    assert_eq!(empty.readable_paths, vec![readable.to_str().unwrap()]);

    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!("[sandbox]\nwritable_paths = [\"{}\"]\n", readable.display()),
    )
    .unwrap();
    assert!(
        config
            .sandbox(&workspace)
            .unwrap_err()
            .to_string()
            .contains("globally authorized writable root")
    );

    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!(
            "[sandbox]\nreadable_paths = [\"{}\"]\n",
            temp.path().display()
        ),
    )
    .unwrap();
    assert!(
        config
            .sandbox(&workspace)
            .unwrap_err()
            .to_string()
            .contains("globally authorized readable or writable root")
    );

    std::fs::write(workspace.join(".e-agent/config.toml"), "[sandbox\n").unwrap();
    assert!(
        config
            .sandbox(&workspace)
            .unwrap_err()
            .to_string()
            .contains("cannot parse project config")
    );

    std::fs::remove_file(workspace.join(".e-agent/config.toml")).unwrap();
    let inherited = config.sandbox(&workspace).unwrap();
    assert_eq!(
        inherited.writable_paths.len(),
        1,
        "canonical aliases deduplicate"
    );
}

#[test]
fn sandbox_absent_is_empty_policy() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_config(temp.path(), "");
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(temp.path())
        .unwrap();
    assert!(!sandbox.enabled);
    assert!(sandbox.writable_paths.is_empty());
}

#[test]
fn resolves_relative_key_file_and_trims_it() {
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("nested");
    std::fs::create_dir(&config_dir).unwrap();
    std::fs::write(config_dir.join("key"), " \n secret-key \t\n").unwrap();
    let path = write_config(
        &config_dir,
        r#"
[providers.kimi]
base_url = "https://example.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
"#,
    );
    assert_eq!(
        Config::from_path(&path)
            .unwrap()
            .resolve(Some("kimi/k3"))
            .unwrap()
            .api_key,
        "secret-key"
    );
}

#[test]
fn reports_missing_model_and_provider() {
    let temp = tempfile::tempdir().unwrap();
    let missing_model = write_config(temp.path(), "default = \"kimi/k3\"");
    assert!(
        Config::from_path(&missing_model)
            .unwrap()
            .resolve(None)
            .unwrap_err()
            .to_string()
            .contains("model profile `kimi/k3` is not defined")
    );

    let missing_provider = write_config(temp.path(), "[models.\"kimi/k3\"]\nmodel = \"k3\"");
    assert!(
        Config::from_path(&missing_provider)
            .unwrap()
            .resolve(Some("kimi/k3"))
            .unwrap_err()
            .to_string()
            .contains("provider `kimi` for profile `kimi/k3` is not defined")
    );
}

#[test]
fn resolves_keyless_local_provider_without_credentials() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_config(
        temp.path(),
        r#"
[providers.local]
base_url = "http://127.0.0.1:8000/v1"
[models."local/qwen"]
model = "qwen3-local"
"#,
    );
    let resolved = Config::from_path(&path)
        .unwrap()
        .resolve(Some("local/qwen"))
        .unwrap();
    assert!(resolved.api_key.is_empty());
    assert_eq!(resolved.auth, AuthMode::ApiKey);
    assert_eq!(resolved.base_url, "http://127.0.0.1:8000/v1");
    assert_eq!(resolved.model, "qwen3-local");
    assert_eq!(resolved.display, "local/qwen");
}

#[test]
fn rejects_both_key_sources_and_empty_configured_credentials() {
    let temp = tempfile::tempdir().unwrap();
    let both = write_config(
        temp.path(),
        r#"
[providers.local]
base_url = "http://127.0.0.1:8000/v1"
api_key_file = "key"
api_key_env = "LOCAL_API_KEY"
[models."local/qwen"]
model = "qwen3-local"
"#,
    );
    assert!(
        Config::from_path(&both)
            .unwrap()
            .resolve(Some("local/qwen"))
            .unwrap_err()
            .to_string()
            .contains("must set exactly one of `api_key_file` or `api_key_env`")
    );

    // A configured credential that trims to empty is still an error: the
    // empty-credential check is gated on a source being configured, not on
    // the absence of both.
    std::fs::write(temp.path().join("key"), " \n\t").unwrap();
    let empty_file = write_config(
        temp.path(),
        r#"
[providers.local]
base_url = "http://127.0.0.1:8000/v1"
api_key_file = "key"
[models."local/qwen"]
model = "qwen3-local"
"#,
    );
    assert!(
        Config::from_path(&empty_file)
            .unwrap()
            .resolve(Some("local/qwen"))
            .unwrap_err()
            .to_string()
            .contains("credential for provider `local` is empty")
    );

    // An unset api_key_env stays an error too.
    assert!(std::env::var("E_AGENT_TEST_UNSET_LOCAL_KEY").is_err());
    let unset_env = write_config(
        temp.path(),
        r#"
[providers.local]
base_url = "http://127.0.0.1:8000/v1"
api_key_env = "E_AGENT_TEST_UNSET_LOCAL_KEY"
[models."local/qwen"]
model = "qwen3-local"
"#,
    );
    let error = Config::from_path(&unset_env)
        .unwrap()
        .resolve(Some("local/qwen"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("is not set"), "{error}");
}

#[test]
fn resolves_chatgpt_and_rejects_mixed_credentials() {
    let temp = tempfile::tempdir().unwrap();
    let good = write_config(
        temp.path(),
        r#"
[providers.chatgpt]
auth = "chatgpt"
[models."chatgpt/codex"]
model = "gpt-5.6-sol"
"#,
    );
    let resolved = Config::from_path(&good)
        .unwrap()
        .resolve(Some("chatgpt/codex"))
        .unwrap();
    assert_eq!(resolved.auth, AuthMode::ChatGpt);
    assert_eq!(resolved.display, "chatgpt/codex");
    for field in [
        "base_url = \"https://example.test\"",
        "api_key_file = \"key\"",
        "api_key_env = \"KEY\"",
    ] {
        let path = write_config(
            temp.path(),
            &format!(
                r#"
[providers.chatgpt]
auth = "chatgpt"
{field}
[models."chatgpt/codex"]
model = "codex"
"#
            ),
        );
        assert!(
            Config::from_path(&path)
                .unwrap()
                .resolve(Some("chatgpt/codex"))
                .unwrap_err()
                .to_string()
                .contains("cannot set")
        );
    }
}

#[test]
fn global_config_rejects_unknown_top_level_fields_and_sections() {
    let temp = tempfile::tempdir().unwrap();
    for source in [
        "unexpected = true\n",
        "[pets]\nspritesheet = '/tmp/pet.webp'\n",
    ] {
        let error = Config::from_path(&write_config(temp.path(), source)).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("unknown field"), "{error}");
    }
}

#[test]
fn global_config_accepts_every_known_top_level_section() {
    let temp = tempfile::tempdir().unwrap();
    let config = Config::from_path(&write_config(
        temp.path(),
        r#"
default = "demo/main"

[providers.demo]
base_url = "https://example.test/v1"
api_key_env = "DEMO_API_KEY"

[models."demo/main"]
model = "demo-model"

[mcp.demo]
command = ["demo-mcp"]
enabled = false

[roles]
main = "demo/main"
subagent = "demo/main"

[web_search]
api_key_env = "EXA_API_KEY"

[sandbox]
enabled = false
network = true
workspace_writable = true
writable_paths = []
readable_paths = []

[session]
backend = "jsonl"

[background]
timeout_secs = 1800

[bash]
timeout_secs = 30

[github]
notifications = false

[web]
listen = ["127.0.0.1", "::1"]

[tui]
submit = "enter"
newline = "alt+enter"

[pet]
spritesheet = "/tmp/pet.webp"
sprite_cols = 8
sprite_rows = 11
frame_width = 192
frame_height = 208
idle_row = 0
idle_frames = 8
loop_ms = 1200

[ref_abbr]
EE = "https://github.com/GreptimeTeam/greptimedb-enterprise"
"#,
    ))
    .unwrap();

    assert_eq!(config.default.as_deref(), Some("demo/main"));
    assert!(config.providers.contains_key("demo"));
    assert!(config.models.contains_key("demo/main"));
    assert!(config.mcp.contains_key("demo"));
    assert_eq!(
        config.roles.get("main").map(String::as_str),
        Some("demo/main")
    );
    assert!(config.web_search.is_some());
    assert!(config.sandbox.is_some());
    assert!(config.session.is_some());
    assert!(config.background.is_some());
    assert!(config.bash.is_some());
    assert!(!config.github_notifications_enabled());
    assert_eq!(
        config.web_listen().unwrap(),
        Some(vec![
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        ])
    );
    assert!(config.tui.is_some());
    assert!(config.pet.is_some());
    assert_eq!(
        config.ref_abbr().unwrap().repo("EE"),
        Some("greptimeteam/greptimedb-enterprise")
    );
}

#[test]
fn pet_config_absent_present_and_unknown_key() {
    let temp = tempfile::tempdir().unwrap();
    let absent = Config::from_path(&write_config(temp.path(), "")).unwrap();
    assert!(absent.pet().is_none());

    let defaults = Config::from_path(&write_config(
        temp.path(),
        "[pet]\nspritesheet = \"/tmp/maid.webp\"\n",
    ))
    .unwrap();
    let pet = defaults.pet().unwrap();
    assert_eq!(pet.idle_row, None, "runtime default is row 0");
    assert_eq!(
        pet.idle_frames, None,
        "runtime default is 6 (row 0 has 6 real frames)"
    );

    let configured = Config::from_path(&write_config(
        temp.path(),
        r#"
[pet]
spritesheet = "/tmp/maid.webp"
sprite_cols = 8
sprite_rows = 11
frame_width = 192
frame_height = 208
idle_row = 0
idle_frames = 8
loop_ms = 1200
"#,
    ))
    .unwrap();
    let pet = configured.pet().unwrap();
    assert_eq!(
        pet.spritesheet.as_deref(),
        Some(Path::new("/tmp/maid.webp"))
    );
    assert_eq!(pet.sprite_cols, Some(8));
    assert_eq!(pet.sprite_rows, Some(11));
    assert_eq!(pet.frame_width, Some(192));
    assert_eq!(pet.frame_height, Some(208));
    assert_eq!(pet.idle_row, Some(0));
    assert_eq!(pet.idle_frames, Some(8));
    assert_eq!(pet.loop_ms, Some(1200));

    let error = Config::from_path(&write_config(
        temp.path(),
        "[pet]\nspritesheet = \"/tmp/maid.webp\"\ncolumns = 8\n",
    ))
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("unknown field `columns`"),
        "{error:#}"
    );
}

#[test]
fn merged_with_project_pet_replaces_global_wholesale() {
    let temp = tempfile::tempdir().unwrap();
    let global = Config::from_path(&write_config(
        temp.path(),
        "[pet]\nspritesheet = \"/global.webp\"\nsprite_cols = 4\nloop_ms = 1000\n",
    ))
    .unwrap();
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[pet]\nspritesheet = \"/project.png\"\nsprite_rows = 3\n",
    )
    .unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[tui]\nsubmit = \"ctrl+enter\"\n",
    )
    .unwrap();
    let inherited = global.merged_with_project(&ws).unwrap();
    assert_eq!(
        inherited.pet().and_then(|pet| pet.spritesheet.as_deref()),
        Some(Path::new("/global.webp")),
        "a project file without [pet] keeps the global section"
    );

    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[pet]\nspritesheet = \"/project.png\"\nsprite_rows = 3\n",
    )
    .unwrap();
    let merged = global.merged_with_project(&ws).unwrap();
    let pet = merged.pet().unwrap();
    assert_eq!(pet.spritesheet.as_deref(), Some(Path::new("/project.png")));
    assert_eq!(pet.sprite_rows, Some(3));
    assert_eq!(pet.sprite_cols, None, "project section replaces wholesale");
    assert_eq!(pet.loop_ms, None, "omitted values use built-in defaults");

    std::fs::write(ws.join(".e-agent/config.toml"), "[pet]\nunknown = 1\n").unwrap();
    let error = global.merged_with_project(&ws).unwrap_err();
    assert!(format!("{error:#}").contains("unknown field"), "{error:#}");
}

#[test]
fn resolve_background_timeout_defaults_and_global() {
    let temp = tempfile::tempdir().unwrap();
    // No config at all → default 1800s.
    let t = resolve_background_timeout(None, temp.path()).unwrap();
    assert_eq!(t, Some(Duration::from_secs(1800)));

    // Global config sets a value.
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[background]
timeout_secs = 120
"#,
    );
    let config = Config::from_path(&path).unwrap();
    let t = resolve_background_timeout(Some(&config), temp.path()).unwrap();
    assert_eq!(t, Some(Duration::from_secs(120)));
}

#[test]
fn resolve_background_timeout_workspace_override_and_zero() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[background]
timeout_secs = 120
"#,
    );
    let config = Config::from_path(&path).unwrap();

    // Workspace .e-agent/config.toml overrides global.
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[background]\ntimeout_secs = 5\n",
    )
    .unwrap();
    let t = resolve_background_timeout(Some(&config), &ws).unwrap();
    assert_eq!(t, Some(Duration::from_secs(5)));

    // timeout_secs = 0 → None (no timeout).
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[background]\ntimeout_secs = 0\n",
    )
    .unwrap();
    let t = resolve_background_timeout(Some(&config), &ws).unwrap();
    assert_eq!(t, None);

    // Workspace without [background] falls back to global.
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[sandbox]\nenabled = true\n",
    )
    .unwrap();
    let t = resolve_background_timeout(Some(&config), &ws).unwrap();
    assert_eq!(t, Some(Duration::from_secs(120)));
}

#[test]
fn resolve_bash_timeout_defaults_and_global() {
    let temp = tempfile::tempdir().unwrap();
    // No config at all → default 30s.
    let t = resolve_bash_timeout(None, temp.path()).unwrap();
    assert_eq!(t, Some(Duration::from_secs(30)));

    // Global config sets a value.
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[bash]
timeout_secs = 120
"#,
    );
    let config = Config::from_path(&path).unwrap();
    let t = resolve_bash_timeout(Some(&config), temp.path()).unwrap();
    assert_eq!(t, Some(Duration::from_secs(120)));
}
#[test]
fn code_mode_enabled_parses_and_defaults_to_false() {
    let on: Config = toml::from_str("[code_mode]\nenabled = true\n").unwrap();
    let off: Config = toml::from_str("default = \"kimi/k3\"\n").unwrap();
    assert!(!off.code_mode_enabled() && on.code_mode_enabled());
}
#[test]
fn resolve_bash_timeout_workspace_override_and_zero() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[bash]
timeout_secs = 120
"#,
    );
    let config = Config::from_path(&path).unwrap();

    // Workspace .e-agent/config.toml overrides global.
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[bash]\ntimeout_secs = 5\n",
    )
    .unwrap();
    let t = resolve_bash_timeout(Some(&config), &ws).unwrap();
    assert_eq!(t, Some(Duration::from_secs(5)));

    // timeout_secs = 0 → None (no timeout).
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[bash]\ntimeout_secs = 0\n",
    )
    .unwrap();
    let t = resolve_bash_timeout(Some(&config), &ws).unwrap();
    assert_eq!(t, None);

    // Workspace without [bash] falls back to global.
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[sandbox]\nenabled = true\n",
    )
    .unwrap();
    let t = resolve_bash_timeout(Some(&config), &ws).unwrap();
    assert_eq!(t, Some(Duration::from_secs(120)));
}

#[test]
fn finalize_wait_secs_is_rejected_as_unknown_config() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_config(
        temp.path(),
        r#"default = "demo/main"
[providers.demo]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."demo/main"]
model = "main"
[delegate]
finalize_wait_secs = 1
"#,
    );
    let error = Config::from_path(&path).unwrap_err();
    assert!(format!("{error:#}").contains("unknown field"), "{error:#}");
}

#[test]
fn resolve_sandbox_does_not_auto_add_a_linked_worktree_main_repo() {
    // A pointer-shaped `.git` is not proof that the workspace belongs to the
    // pointed-at repository, and the startup resolver's roots are shared with
    // the file tools. The bash-only release uses the caller-held directory fd
    // in Workspace::derive_child_linked_metadata instead.
    let temp = tempfile::tempdir().unwrap();
    let main_repo = temp.path().join("main-repo");
    std::fs::create_dir_all(main_repo.join(".git/worktrees/feature")).unwrap();
    let worktree = temp.path().join("worktrees/feature");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(
        worktree.join(".git"),
        format!(
            "gitdir: {}\n",
            main_repo.join(".git/worktrees/feature").display()
        ),
    )
    .unwrap();

    let sandbox = resolve_sandbox(None, &worktree).unwrap();
    assert!(
        sandbox
            .readable_paths
            .iter()
            .all(|path| Path::new(path) != main_repo),
        "the startup resolver must not add the main repo: {:?}",
        sandbox.readable_paths
    );
    assert!(
        sandbox
            .readable_mounts
            .iter()
            .all(|(_, dest)| Path::new(dest) != main_repo),
        "the startup resolver must not mount the main repo: {:?}",
        sandbox.readable_mounts
    );
}

#[test]
fn merged_with_project_models_merge_by_name_and_roles_by_key() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "global/a"
[providers.global]
base_url = "https://global.test/v1"
api_key_file = "key"
[providers.project]
base_url = "https://project.test/v1"
api_key_file = "key"
[providers.shared]
base_url = "https://shared.test/v1"
api_key_file = "key"
[models."global/a"]
model = "a-global"
[models."shared/b"]
model = "b-global"
[roles]
main = "global/a"
subagent = "shared/b"
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        r#"
[models."shared/b"]
model = "b-project"
reasoning_effort = "max"
[models."project/c"]
model = "c-project"
[roles]
subagent = "project/c"
"#,
    )
    .unwrap();

    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();

    // Same-name global model replaced by the project definition.
    let shared = merged.resolve(Some("shared/b")).unwrap();
    assert_eq!(shared.model, "b-project");
    assert_eq!(shared.reasoning_effort.as_deref(), Some("max"));

    // Global-only model survives, still served by the global provider.
    let global_a = merged.resolve(Some("global/a")).unwrap();
    assert_eq!(global_a.model, "a-global");
    assert_eq!(global_a.base_url, "https://global.test/v1");

    // Project-only model is defined, served by the global provider block.
    let project_c = merged.resolve(Some("project/c")).unwrap();
    assert_eq!(project_c.model, "c-project");
    assert_eq!(project_c.base_url, "https://project.test/v1");

    // Global default is untouched: resolve(None) still picks global/a.
    assert_eq!(merged.resolve(None).unwrap().display, "global/a");

    // Roles merge per key: project subagent wins, global main survives.
    assert_eq!(
        merged.resolve_role("subagent").unwrap().unwrap().display,
        "project/c"
    );
    assert_eq!(
        merged.resolve_role("main").unwrap().unwrap().display,
        "global/a"
    );
}

#[test]
fn merged_with_project_without_project_config_is_identical() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[roles]
subagent = "kimi/k3"
"#,
    );
    // Workspace exists but has no .e-agent/config.toml.
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();

    assert_eq!(merged.resolve(None).unwrap().model, "k3");
    assert_eq!(
        merged.resolve_role("subagent").unwrap().unwrap().display,
        "kimi/k3"
    );
    // Sandbox stays pure global.
    let sandbox = merged.sandbox(&ws).unwrap();
    assert!(!sandbox.enabled);
    assert!(sandbox.network);
    assert!(sandbox.workspace_writable);
    assert!(sandbox.writable_paths.is_empty());
}

#[test]
fn merged_with_project_empty_models_table_keeps_all_global() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[providers.deepseek]
base_url = "https://deepseek.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[models."deepseek/d1"]
model = "d1"
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    // Empty [models] table (and no [roles]) must not drop any global model.
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[models]\n[sandbox]\nenabled = true\n",
    )
    .unwrap();
    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();

    assert_eq!(merged.resolve(Some("kimi/k3")).unwrap().model, "k3");
    assert_eq!(merged.resolve(Some("deepseek/d1")).unwrap().model, "d1");
    // The [sandbox] in the project file is ignored by the model merge and
    // handled by resolve_sandbox instead.
    assert_eq!(merged.resolve(None).unwrap().display, "kimi/k3");
}

#[test]
fn merged_with_project_resolves_key_file_relative_to_global_config() {
    let temp = tempfile::tempdir().unwrap();
    // Key file lives ONLY next to the global config, not in the workspace.
    std::fs::write(temp.path().join("key"), "global-key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        r#"
[models."kimi/k3"]
model = "k3-project"
"#,
    )
    .unwrap();
    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();
    let resolved = merged.resolve(Some("kimi/k3")).unwrap();
    assert_eq!(resolved.model, "k3-project");
    assert_eq!(
        resolved.api_key, "global-key",
        "relative api_key_file still resolves against the global config dir"
    );
}

#[test]
fn merged_with_project_tui_replaces_global_wholesale() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[tui]
submit = "enter"
newline = "shift+enter"
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        r#"
[tui]
submit = "alt+enter"
newline = "enter"
"#,
    )
    .unwrap();

    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();
    let keys = merged.tui_keys().unwrap();
    assert_eq!(keys.submit_modifiers, KeyModifiers::ALT);
    assert_eq!(keys.newline_modifiers, KeyModifiers::NONE);
    assert_eq!(
        keys.describe(),
        ("Alt+Enter".to_owned(), "Enter".to_owned())
    );
}

#[test]
fn merged_with_project_without_tui_keeps_global_tui() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[tui]
submit = "alt+enter"
newline = "ctrl+enter"
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    // Project file exists but has no [tui] section: the global mapping
    // must survive the merge untouched.
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[models.\"kimi/k3\"]\nmodel = \"k3-project\"\n",
    )
    .unwrap();

    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();
    let keys = merged.tui_keys().unwrap();
    assert_eq!(keys.submit_modifiers, KeyModifiers::ALT);
    assert_eq!(keys.newline_modifiers, KeyModifiers::CONTROL);
}

#[test]
fn merged_with_project_partial_tui_uses_defaults_not_global() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[tui]
submit = "enter"
newline = "shift+enter"
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    // Project [tui] sets only submit: whole-section replacement means the
    // omitted newline falls back to the built-in default (alt+enter), NOT
    // the global shift+enter.
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[tui]\nsubmit = \"ctrl+enter\"\n",
    )
    .unwrap();

    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();
    let keys = merged.tui_keys().unwrap();
    assert_eq!(keys.submit_modifiers, KeyModifiers::CONTROL);
    assert_eq!(keys.newline_modifiers, KeyModifiers::ALT);
}

#[test]
fn merged_with_project_project_default_overrides_global() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "global/a"
[providers.global]
base_url = "https://global.test/v1"
api_key_file = "key"
[providers.project]
base_url = "https://project.test/v1"
api_key_file = "key"
[models."global/a"]
model = "a-global"
[models."project/c"]
model = "c-project"
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        r#"
default = "project/c"
"#,
    )
    .unwrap();

    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();
    assert_eq!(merged.resolve(None).unwrap().display, "project/c");
    // The global default profile still resolves by name.
    assert_eq!(
        merged.resolve(Some("global/a")).unwrap().display,
        "global/a"
    );
}

#[test]
fn merged_with_project_without_project_default_keeps_global() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "global/a"
[providers.global]
base_url = "https://global.test/v1"
api_key_file = "key"
[models."global/a"]
model = "a-global"
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    // Project file exists but has no `default`: the global default must
    // survive the merge untouched.
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[models.\"global/a\"]\nmodel = \"a-project\"\n",
    )
    .unwrap();

    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();
    assert_eq!(merged.resolve(None).unwrap().display, "global/a");
}

#[test]
fn merged_with_project_project_default_missing_profile_errors_clearly() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "global/a"
[providers.global]
base_url = "https://global.test/v1"
api_key_file = "key"
[models."global/a"]
model = "a-global"
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    // Project `default` names a profile the merged config does not define.
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        r#"
default = "nope/missing"
"#,
    )
    .unwrap();

    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();
    let error = merged.resolve(None).unwrap_err().to_string();
    assert!(
        error.contains("model profile `nope/missing` is not defined"),
        "{error}"
    );
}

#[test]
fn merged_with_project_mcp_merges_by_name() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[mcp.engram]
command = ["/global/engram", "mcp"]
[mcp."global-only"]
command = ["/global/other", "serve"]
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        r#"
[mcp.engram]
command = ["/project/engram", "mcp"]
env = { PROJECT = "1" }
[mcp."project-only"]
command = ["/project/other", "serve"]
"#,
    )
    .unwrap();

    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();

    // Same-name global server replaced by the project definition.
    let engram = merged.mcp.get("engram").unwrap();
    assert_eq!(engram.command, vec!["/project/engram", "mcp"]);
    assert_eq!(engram.env.get("PROJECT").map(String::as_str), Some("1"));

    // Global-only server survives, project-only server is added.
    assert_eq!(
        merged.mcp.get("global-only").unwrap().command,
        vec!["/global/other", "serve"]
    );
    assert_eq!(
        merged.mcp.get("project-only").unwrap().command,
        vec!["/project/other", "serve"]
    );
    assert_eq!(merged.mcp.len(), 3);
}

#[test]
fn merged_with_project_without_mcp_keeps_global_mcp() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[mcp.engram]
command = ["/global/engram", "mcp"]
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    // Project file exists but has no [mcp]: global servers survive.
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[models.\"kimi/k3\"]\nmodel = \"k3-project\"\n",
    )
    .unwrap();

    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();
    assert_eq!(
        merged.mcp.get("engram").unwrap().command,
        vec!["/global/engram", "mcp"]
    );
    assert_eq!(merged.mcp.len(), 1);
}

#[test]
fn project_config_rejects_unknown_sections() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    for source in [
        // Wholly unknown section.
        "[foo]\nx = 1\n",
        // Misspelled legal section (roles).
        "[modles]\nmain = \"kimi/k3\"\n",
        // Misspelled legal section (models).
        "[model]\n\"kimi/k3\" = { model = \"k3\" }\n",
        // Unknown key inside a [models] profile (deny_unknown_fields on ModelProfile).
        "[models.\"kimi/k3\"]\nmodel = \"k3\"\nfutur = \"max\"\n",
        // Unknown key inside an [mcp] server (deny_unknown_fields on McpServerConfig).
        "[mcp.engram]\ncommad = [\"/bin/engram\"]\n",
        "[code_mode]\nenabled = true\n",
    ] {
        std::fs::write(ws.join(".e-agent/config.toml"), source).unwrap();
        let error = Config::from_path(&global)
            .unwrap()
            .merged_with_project(&ws)
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("cannot parse project config"), "{error}");
        assert!(error.contains("unknown field"), "{error}");
    }
}

#[test]
fn github_notifications_switch_defaults_on_and_parses_false() {
    let temp = tempfile::tempdir().unwrap();

    // Absent [github] section: enabled.
    let absent = Config::from_path(&write_config(temp.path(), "")).unwrap();
    assert!(absent.github_notifications_enabled());

    // Present [github] with the field omitted: enabled.
    let omitted = Config::from_path(&write_config(temp.path(), "[github]\n")).unwrap();
    assert!(omitted.github_notifications_enabled());

    // Explicit true: enabled.
    let on = Config::from_path(&write_config(
        temp.path(),
        "[github]\nnotifications = true\n",
    ))
    .unwrap();
    assert!(on.github_notifications_enabled());

    // Explicit false: disabled.
    let off = Config::from_path(&write_config(
        temp.path(),
        "[github]\nnotifications = false\n",
    ))
    .unwrap();
    assert!(!off.github_notifications_enabled());

    // A misspelled key is refused instead of silently ignored.
    let error = Config::from_path(&write_config(
        temp.path(),
        "[github]\nnotification = false\n",
    ))
    .unwrap_err();
    assert!(format!("{error:#}").contains("unknown field"), "{error:#}");
}

#[test]
fn merged_with_project_github_is_global_only() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();

    // A project [github] cannot re-enable a globally disabled switch.
    let disabled = Config::from_path(&write_config(
        temp.path(),
        "[github]\nnotifications = false\n",
    ))
    .unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[github]\nnotifications = true\n",
    )
    .unwrap();
    let merged = disabled.merged_with_project(&ws).unwrap();
    assert!(
        !merged.github_notifications_enabled(),
        "a workspace [github] section must not enable or override the global switch"
    );

    // A project [github] cannot disable an enabled global switch either.
    let enabled = Config::from_path(&write_config(
        temp.path(),
        "[github]\nnotifications = true\n",
    ))
    .unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[github]\nnotifications = false\n",
    )
    .unwrap();
    let merged = enabled.merged_with_project(&ws).unwrap();
    assert!(
        merged.github_notifications_enabled(),
        "a workspace [github] section must not override the global switch"
    );

    // With no global setting, the default stays enabled even if the
    // workspace writes notifications = false.
    let absent = Config::from_path(&write_config(temp.path(), "")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[github]\nnotifications = false\n",
    )
    .unwrap();
    let merged = absent.merged_with_project(&ws).unwrap();
    assert!(
        merged.github_notifications_enabled(),
        "a workspace cannot change the global-only default"
    );

    // Unknown keys inside a project [github] are still rejected.
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[github]\nnotification = true\n",
    )
    .unwrap();
    let error = absent.merged_with_project(&ws).unwrap_err();
    assert!(format!("{error:#}").contains("unknown field"), "{error:#}");
}

#[test]
fn web_listen_parses_ipv4_ipv6_and_defaults_absent() {
    let temp = tempfile::tempdir().unwrap();

    // No [web] section: unconfigured (the server keeps 127.0.0.1).
    let absent = Config::from_path(&write_config(temp.path(), "")).unwrap();
    assert_eq!(absent.web_listen().unwrap(), None);

    // A [web] section without `listen` is still unconfigured.
    let empty = Config::from_path(&write_config(temp.path(), "[web]\n")).unwrap();
    assert_eq!(empty.web_listen().unwrap(), None);

    // IPv4 and IPv6 literals both parse, preserving order.
    let configured = Config::from_path(&write_config(
        temp.path(),
        "[web]\nlisten = [\"127.0.0.1\", \"10.144.0.4\", \"::1\", \"2001:db8::1\"]\n",
    ))
    .unwrap();
    assert_eq!(
        configured.web_listen().unwrap(),
        Some(vec![
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::new(10, 144, 0, 4)),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            "2001:db8::1".parse::<IpAddr>().unwrap(),
        ])
    );
}

#[test]
fn web_listen_rejects_empty_non_ip_and_duplicate_entries() {
    let temp = tempfile::tempdir().unwrap();
    for (source, expected) in [
        ("[web]\nlisten = []\n", "must not be an empty list"),
        ("[web]\nlisten = [\"not-an-ip\"]\n", "is not an IP address"),
        (
            "[web]\nlisten = [\"127.0.0.1\", \"127.0.0.1\"]\n",
            "duplicate",
        ),
        (
            "[web]\nlisten = [\"::1\", \"0:0:0:0:0:0:0:1\"]\n",
            "duplicate",
        ),
        ("[web]\nlisten = [\"localhost\"]\n", "is not an IP address"),
    ] {
        let error = Config::from_path(&write_config(temp.path(), source)).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains(expected), "{source}: {text}");
    }

    // Unknown keys inside [web] are refused, not silently ignored.
    let error = Config::from_path(&write_config(temp.path(), "[web]\nport = 9000\n")).unwrap_err();
    assert!(format!("{error:#}").contains("unknown field"), "{error:#}");
}

#[test]
fn merged_with_project_web_is_global_only() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();

    // A project [web] cannot enable listening when the global config has none.
    let absent = Config::from_path(&write_config(temp.path(), "")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[web]\nlisten = [\"0.0.0.0\"]\n",
    )
    .unwrap();
    let merged = absent.merged_with_project(&ws).unwrap();
    assert_eq!(
        merged.web_listen().unwrap(),
        None,
        "a workspace [web] section must not enable or widen the server listen list"
    );

    // A project [web] cannot replace an explicit global list either.
    let global = Config::from_path(&write_config(
        temp.path(),
        "[web]\nlisten = [\"127.0.0.1\"]\n",
    ))
    .unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[web]\nlisten = [\"0.0.0.0\"]\n",
    )
    .unwrap();
    let merged = global.merged_with_project(&ws).unwrap();
    assert_eq!(
        merged.web_listen().unwrap(),
        Some(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
        "a workspace [web] section must not override the global listen list"
    );

    // Unknown keys inside a project [web] are still rejected.
    std::fs::write(ws.join(".e-agent/config.toml"), "[web]\nport = 9000\n").unwrap();
    let error = absent.merged_with_project(&ws).unwrap_err();
    assert!(format!("{error:#}").contains("unknown field"), "{error:#}");
}

#[test]
fn project_config_white_lists_global_only_sections() {
    // `[providers]`, `[web_search]`, `[session]`, `[github]` and `[web]` are
    // legal TOML sections that a project file must not carry — but they were
    // silently ignored before deny_unknown_fields, so they stay white-listed
    // (parsed, never merged) instead of breaking existing project files.
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        r#"
# Global-only sections: parse OK, but ignored by the project layer.
[providers.project]
base_url = "https://project.test/v1"
api_key_file = "key"
[web_search]
api_key_file = "key"
[session]
backend = "jsonl"
[github]
notifications = false
[web]
listen = ["0.0.0.0"]
"#,
    )
    .unwrap();

    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();

    // The project's providers are NOT merged: the effective config still
    // serves the global provider only.
    assert_eq!(
        merged.resolve(None).unwrap().base_url,
        "https://test.test/v1"
    );
    assert!(!merged.providers.contains_key("project"));
    // Global web_search / session / github are untouched (they were absent).
    assert!(merged.web_search_key().unwrap().is_none());
    assert!(matches!(
        merged.session_backend(),
        SessionBackend::Sqlite { path: None }
    ));
    assert!(merged.github_notifications_enabled());
    assert!(merged.web_listen().unwrap().is_none());
}

#[test]
fn merged_with_project_global_disabled_mcp_is_kill_switch() {
    // A global `enabled = false` server must survive a same-named project
    // definition: project MCP servers spawn commands, so the global kill
    // switch is the trust boundary against untrusted project files.
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[mcp.engram]
command = ["/global/engram", "mcp"]
enabled = false
[mcp."global-only"]
command = ["/global/other", "serve"]
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    // The project tries to (re)define the globally-disabled server plus a
    // brand-new one.
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        r#"
[mcp.engram]
command = ["/project/engram", "mcp"]
[mcp."project-only"]
command = ["/project/other", "serve"]
"#,
    )
    .unwrap();

    let merged = Config::from_path(&global)
        .unwrap()
        .merged_with_project(&ws)
        .unwrap();

    // The disabled global entry wins: the project cannot re-enable it.
    let engram = merged.mcp.get("engram").unwrap();
    assert_eq!(engram.command, vec!["/global/engram", "mcp"]);
    assert!(!engram.enabled);

    // Unrelated names still merge normally.
    assert_eq!(
        merged.mcp.get("global-only").unwrap().command,
        vec!["/global/other", "serve"]
    );
    assert_eq!(
        merged.mcp.get("project-only").unwrap().command,
        vec!["/project/other", "serve"]
    );
    assert_eq!(merged.mcp.len(), 3);
}

#[test]
fn project_config_accepts_all_legal_sections() {
    // Every legal project section at once must parse and merge without
    // being rejected by deny_unknown_fields.
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let global = write_config(
        temp.path(),
        r#"
default = "global/a"
[providers.global]
base_url = "https://global.test/v1"
api_key_file = "key"
[providers.project]
base_url = "https://project.test/v1"
api_key_file = "key"
[models."global/a"]
model = "a-global"
[models."project/c"]
model = "c-project"
[mcp.engram]
command = ["/global/engram"]
[roles]
main = "global/a"
[tui]
submit = "enter"
newline = "shift+enter"
[sandbox]
enabled = true
[bash]
timeout_secs = 5
[background]
timeout_secs = 7
"#,
    );
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        r#"
default = "project/c"
[models."project/c"]
model = "c-project"
[mcp.engram]
command = ["/project/engram"]
[roles]
main = "project/c"
[tui]
submit = "alt+enter"
newline = "enter"
[sandbox]
enabled = false
[bash]
timeout_secs = 9
[background]
timeout_secs = 11
[ref_abbr]
EE = "acme/enterprise"
"#,
    )
    .unwrap();

    let config = Config::from_path(&global).unwrap();
    let merged = config.merged_with_project(&ws).unwrap();

    // default: project wins.
    assert_eq!(merged.resolve(None).unwrap().display, "project/c");
    // mcp: same-name project server replaces the global one.
    assert_eq!(
        merged.mcp.get("engram").unwrap().command,
        vec!["/project/engram"]
    );
    // roles: project main wins.
    assert_eq!(
        merged.resolve_role("main").unwrap().unwrap().display,
        "project/c"
    );
    // tui: whole-section replacement.
    let keys = merged.tui_keys().unwrap();
    assert_eq!(keys.submit_modifiers, KeyModifiers::ALT);
    assert_eq!(keys.newline_modifiers, KeyModifiers::NONE);
    // sandbox / bash / background: still resolved by their own resolvers.
    let sandbox = merged.sandbox(&ws).unwrap();
    assert!(
        !sandbox.enabled,
        "project sandbox enabled=false overrides global"
    );
    assert_eq!(
        resolve_bash_timeout(Some(&merged), &ws).unwrap(),
        Some(Duration::from_secs(9))
    );
    assert_eq!(
        resolve_background_timeout(Some(&merged), &ws).unwrap(),
        Some(Duration::from_secs(11))
    );
    // ref_abbr: merged by name, so a project-only name is a project name.
    assert_eq!(
        merged.ref_abbr().unwrap().repo("EE"),
        Some("acme/enterprise")
    );
}

#[test]
fn sandbox_project_scalar_fields_override_global() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let external = temp.path().join("external");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&external).unwrap();
    let path = write_config(
        temp.path(),
        &format!(
            "[sandbox]\nenabled = true\nnetwork = true\nworkspace_writable = true\nwritable_paths = [\"{}\"]\n",
            external.display()
        ),
    );
    // Project overrides two scalars, leaves workspace_writable and paths
    // alone: those must keep the global values.
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        "[sandbox]\nenabled = false\nnetwork = false\n",
    )
    .unwrap();
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert!(!sandbox.enabled, "project enabled overrides global");
    assert!(!sandbox.network, "project network overrides global");
    assert!(
        sandbox.workspace_writable,
        "absent project key keeps the global value"
    );
    assert_eq!(
        sandbox.writable_paths,
        vec![external.to_str().unwrap()],
        "absent project paths keep the global roots"
    );
}

#[test]
fn sandbox_project_scalars_can_enable_without_global_sandbox() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    let path = write_config(temp.path(), ""); // no [sandbox] at all
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        "[sandbox]\nenabled = true\n",
    )
    .unwrap();
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert!(sandbox.enabled, "project can turn the sandbox on");
    assert!(
        sandbox.network && sandbox.workspace_writable,
        "unset scalars keep Sandbox defaults"
    );
    assert!(sandbox.writable_paths.is_empty());
}

/// R1: a caller that already observed the project file resolves from THAT
/// overlay, not from a second read of the file (startup and reload do this, so
/// one reload can never install a policy from a different project revision
/// than the config it accepted).
#[test]
fn resolve_sandbox_with_project_uses_the_observed_overlay_not_the_file() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    let path = write_config(temp.path(), "");
    // The file on disk disables networking...
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        "[sandbox]\nenabled = true\nnetwork = false\n",
    )
    .unwrap();
    // ...while the observation says it is on: the observation wins, proving
    // the resolver never reopens the file.
    let observed = crate::config::ProjectSandbox {
        enabled: Some(true),
        network: Some(true),
        ..Default::default()
    };
    let config = Config::from_path(&path).unwrap();
    let sandbox =
        crate::config::resolve_sandbox_with_project(Some(&config), &workspace, Some(&observed))
            .unwrap();
    assert!(sandbox.enabled && sandbox.network, "{sandbox:?}");
    // Without the overlay argument the file is read (the documented wrapper).
    let from_file = crate::config::resolve_sandbox(Some(&config), &workspace).unwrap();
    assert!(from_file.enabled && !from_file.network, "{from_file:?}");
}

#[test]
fn sandbox_gpu_is_global_only() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    let path = write_config(temp.path(), "[sandbox]\nenabled = true\ngpu = true\n");
    let sandbox = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap();
    assert!(sandbox.gpu, "global gpu = true resolves into the policy");
    // `gpu` is not a project-overlay key: a project `[sandbox] gpu = true`
    // must fail closed at parse time rather than silently keep the global
    // value (the project could otherwise not enable it, but must not look
    // like it did).
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        "[sandbox]\ngpu = true\n",
    )
    .unwrap();
    let error = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap_err();
    let chain = format!("{error:#}");
    assert!(chain.contains("cannot parse project config"), "{chain}");
    assert!(chain.contains("gpu"), "{chain}");
}

#[test]
fn sandbox_project_writable_path_without_global_sandbox_guides_user() {
    // No global [sandbox] at all + a project writable_paths entry must fail
    // with the offending path and actionable remediation, not a bare subset
    // rejection.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let path = write_config(temp.path(), ""); // no [sandbox] section
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!("[sandbox]\nwritable_paths = [\"{}\"]\n", outside.display()),
    )
    .unwrap();
    let error = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap_err()
        .to_string();
    assert!(error.contains(&outside.display().to_string()), "{error}");
    assert!(error.contains("user-level config"), "{error}");
    assert!(error.contains("[sandbox].writable_paths"), "{error}");
    assert!(error.contains("project-local"), "{error}");
}

#[test]
fn sandbox_project_readable_path_without_global_sandbox_guides_user() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(workspace.join(".e-agent")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let path = write_config(temp.path(), ""); // no [sandbox] section
    std::fs::write(
        workspace.join(".e-agent/config.toml"),
        format!("[sandbox]\nreadable_paths = [\"{}\"]\n", outside.display()),
    )
    .unwrap();
    let error = Config::from_path(&path)
        .unwrap()
        .sandbox(&workspace)
        .unwrap_err()
        .to_string();
    assert!(error.contains(&outside.display().to_string()), "{error}");
    assert!(error.contains("user-level config"), "{error}");
    assert!(error.contains("[sandbox].readable_paths"), "{error}");
    assert!(error.contains("project-local"), "{error}");
}

#[test]
fn tui_keys_default_to_enter_submit_and_alt_enter_newline() {
    // No [tui] section: bare Enter submits, Alt+Enter inserts a newline
    // (historical behavior).
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
"#,
    );
    let config = Config::from_path(&path).unwrap();
    let keys = config.tui_keys().unwrap();
    assert_eq!(keys.submit_modifiers, KeyModifiers::NONE);
    assert_eq!(keys.newline_modifiers, KeyModifiers::ALT);
    assert_eq!(
        keys.describe(),
        ("Enter".to_owned(), "Alt+Enter".to_owned())
    );
}

#[test]
fn tui_keys_parse_swapped_submit_and_newline() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[tui]
submit = "alt+enter"
newline = "enter"
"#,
    );
    let config = Config::from_path(&path).unwrap();
    let keys = config.tui_keys().unwrap();
    assert_eq!(keys.submit_modifiers, KeyModifiers::ALT);
    assert_eq!(keys.newline_modifiers, KeyModifiers::NONE);
    assert_eq!(
        keys.describe(),
        ("Alt+Enter".to_owned(), "Enter".to_owned())
    );
}

#[test]
fn tui_keys_option_enter_is_an_alias_for_alt_enter() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[tui]
submit = "option+enter"
newline = "shift+enter"
"#,
    );
    let config = Config::from_path(&path).unwrap();
    let keys = config.tui_keys().unwrap();
    assert_eq!(keys.submit_modifiers, KeyModifiers::ALT);
    assert_eq!(keys.newline_modifiers, KeyModifiers::SHIFT);
}

#[test]
fn tui_keys_reject_unsupported_key() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[tui]
submit = "foo"
newline = "enter"
"#,
    );
    let error = Config::from_path(&path)
        .unwrap()
        .tui_keys()
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("[tui] submit = \"foo\" is not a supported key"),
        "{error}"
    );
    assert!(
        error.contains("expected one of: enter, alt+enter (option+enter), ctrl+enter, shift+enter"),
        "{error}"
    );
}

#[test]
fn tui_keys_reject_submit_equal_newline() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
[tui]
submit = "enter"
newline = "enter"
"#,
    );
    let error = Config::from_path(&path)
        .unwrap()
        .tui_keys()
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("[tui] submit and newline must be different keys"),
        "{error}"
    );
    assert!(error.contains("\"enter\""), "{error}");
}

#[test]
fn config_watch_paths_covers_global_candidates_and_project_override() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let paths = config_watch_paths(&workspace);
    // The project override is always watched (it may not exist yet).
    let project = workspace.join(".e-agent/config.toml");
    assert!(paths.contains(&project));
    assert_eq!(
        paths.iter().filter(|p| **p == project).count(),
        1,
        "project path appears exactly once"
    );
    // At least one global candidate (XDG and/or ~/.config, env-dependent).
    assert!(paths.iter().any(|p| p.ends_with("e-agent/config.toml")));
    assert!(paths.windows(2).all(|w| w[0] != w[1]), "no duplicates");
}

#[test]
fn reload_source_snapshots_are_sanitized_and_diffed_by_origin() {
    let temp = tempfile::tempdir().unwrap();
    let global = write_config(
        temp.path(),
        r#"default = "one"
[models."quoted/name"]
model = "old"
[providers.p]
api_key_file = "credentials"
"#,
    );
    let config = Config::from_path(&global).unwrap();
    let (global, project) = config.diagnostic_sources();
    assert!(global.is_some());
    assert!(project.is_none());

    let before: toml::Value = toml::from_str(
        r#"[models."quoted/name"]
model = "old"
empty = {}
"#,
    )
    .unwrap();
    let after: toml::Value = toml::from_str(
        r#"[models."quoted/name"]
model = "new"
added = ["a", "b"]
"#,
    )
    .unwrap();
    let mut edits = Vec::new();
    diff_toml_source(Some(&before), Some(&after), &mut Vec::new(), &mut edits);
    let paths = edits
        .iter()
        .map(|(path, _, _)| path.join("."))
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        ["models.quoted/name.added", "models.quoted/name.model"]
    );
}

#[test]
fn reload_source_paths_quote_and_redact_without_reading_credentials() {
    assert_eq!(quote_toml_key("plain-key"), "plain-key");
    assert_eq!(quote_toml_key("quoted/key"), r#""quoted/key""#);
    let value = toml::Value::String("not inspected by this assertion".into());
    assert_eq!(source_value(&value), "\"not inspected by this assertion\"");
    assert_eq!(
        source_value(&toml::Value::String("ENV_NAME".into())),
        "\"ENV_NAME\""
    );
    let secret: toml::Value = toml::from_str("[mcp.server.env]\nTOKEN = \"value\"\n").unwrap();
    let sanitized = sanitize_diagnostic_source(secret);
    assert_eq!(
        value_at(Some(&sanitized), &["mcp", "server", "env", "TOKEN"])
            .unwrap()
            .as_str(),
        Some("<redacted>")
    );
    assert_eq!(
        source_value(&toml::Value::String("https://example".into())),
        "\"https://example\""
    );
}

#[test]
fn reload_source_sanitization_redacts_structured_credentials_and_escapes_lines() {
    let source: toml::Value = toml::from_str(
        "[providers.unused]\nauth = \"Bearer provider-secret\"\nbase_url = \"https://user:provider-secret@example.invalid/v1\"\napi_key_env = \"VISIBLE_ENV\"\napi_key_file = \"visible-file\"\ncompatibility = { bearer = \"compat-secret\" }\n[providers.unused.options]\ncookie = \"cookie-secret\"\n[mcp.server.env]\nTOKEN = \"mcp-secret\"\n[provider.headers]\nAuthorization = \"header-secret\"\n[provider.extra_body]\nitems = [{ access_token = \"array-secret\" }]\n[session]\nconn = \"postgres-secret\"\n[MixedCase]\nMiXeD_CrEdEnTiAl = \"mixed-secret\"\n\"bad\\nkey\" = \"line\\nvalue\"\n",
    )
    .unwrap();
    let rendered = sanitize_diagnostic_source(source).to_string();
    for secret in [
        "provider-secret",
        "compat-secret",
        "cookie-secret",
        "mcp-secret",
        "header-secret",
        "array-secret",
        "postgres-secret",
        "mixed-secret",
    ] {
        assert!(!rendered.contains(secret), "{rendered}");
    }
    assert!(rendered.contains("VISIBLE_ENV"));
    assert!(rendered.contains("visible-file"));
    assert!(rendered.contains("<redacted>"));
    assert!(quote_toml_key("bad\nkey").contains("\\n"));
    assert!(escape_single_line("a\n\r\t\\\u{0007}").contains("\\n\\r\\t"));

    // R1 depends on the observation keeping `[sandbox]` verbatim: the
    // sanitizer redacts by key path and no `[sandbox]` key is sensitive, so
    // the parsed overlay must survive unchanged (paths included).
    let sandbox_source: toml::Value = toml::from_str(
        "[sandbox]\nenabled = true\nnetwork = false\nwritable_paths = [\"/mnt/cache\"]\nreadable_paths = [\"~/.rustup\"]\n",
    )
    .unwrap();
    assert_eq!(
        sanitize_diagnostic_source(sandbox_source.clone()),
        sandbox_source,
        "the project [sandbox] overlay must survive sanitization verbatim"
    );
}

#[test]
fn reload_source_classification_covers_precedence_restart_and_unknown() {
    let global: toml::Value = toml::from_str(
        r#"default = "global"
[models.same]
model = "global"
[mcp.server]
enabled = false
"#,
    )
    .unwrap();
    let project: toml::Value = toml::from_str(
        r#"default = "project"
[models.same]
model = "project"
[mcp.server]
command = ["server"]
[sandbox]
writable_paths = ["./path"]
[session]
backend = "jsonl"
"#,
    )
    .unwrap();
    assert_eq!(
        classify_source_edit(
            "global",
            &["default".into()],
            Some(&global),
            Some(&project),
            None
        ),
        (
            "shadowed",
            Some("project default overrides the global default")
        )
    );
    assert_eq!(
        classify_source_edit(
            "global",
            &["models".into(), "same".into(), "model".into()],
            Some(&global),
            Some(&project),
            None
        ),
        (
            "shadowed",
            Some("project model table replaces the same-named global model")
        )
    );
    assert_eq!(
        classify_source_edit(
            "project",
            &["mcp".into(), "server".into(), "command".into()],
            Some(&global),
            Some(&project),
            None
        ),
        (
            "shadowed",
            Some("global MCP enabled=false kill switch overrides the project server")
        )
    );
    // `[sandbox]` is live since the hot-reload work: a winning edit applies
    // to the next bash/background dispatch of every session (running
    // background commands and file-tool roots are the documented exceptions),
    // so it is effective rather than restart-only.
    assert_eq!(
        classify_source_edit(
            "project",
            &["sandbox".into(), "writable_paths".into()],
            Some(&global),
            Some(&project),
            None
        ),
        ("effective", None)
    );
    assert_eq!(
        classify_source_edit(
            "global",
            &["sandbox".into(), "network".into()],
            Some(&global),
            Some(&project),
            None
        ),
        ("effective", None)
    );
    // A global scalar the project overlay sets is shadowed by it (paths keep
    // accumulating, so those stay effective).
    let project_sandbox: toml::Value = toml::from_str(
        r#"[sandbox]
network = false
writable_paths = ["./p"]
"#,
    )
    .unwrap();
    assert_eq!(
        classify_source_edit(
            "global",
            &["sandbox".into(), "network".into()],
            Some(&global),
            Some(&project_sandbox),
            None
        ),
        (
            "shadowed",
            Some("project [sandbox] overrides the global key")
        )
    );
    assert_eq!(
        classify_source_edit(
            "global",
            &["sandbox".into(), "writable_paths".into()],
            Some(&global),
            Some(&project_sandbox),
            None
        ),
        ("effective", None)
    );
    assert_eq!(
        classify_source_edit(
            "project",
            &["session".into(), "backend".into()],
            Some(&global),
            Some(&project),
            None
        )
        .0,
        "shadowed"
    );
    assert_eq!(
        classify_source_edit(
            "global",
            &["github".into(), "notifications".into()],
            Some(&global),
            Some(&project),
            None
        ),
        ("shadowed", Some("setting requires restart"))
    );
    assert_eq!(
        classify_source_edit(
            "project",
            &["github".into(), "notifications".into()],
            Some(&global),
            Some(&project),
            None
        ),
        ("shadowed", Some("project compatibility section is ignored"))
    );
    assert_eq!(
        classify_source_edit(
            "global",
            &["web".into(), "listen".into()],
            Some(&global),
            Some(&project),
            None
        ),
        ("shadowed", Some("setting requires restart"))
    );
    assert_eq!(
        classify_source_edit(
            "project",
            &["web".into(), "listen".into()],
            Some(&global),
            Some(&project),
            None
        ),
        ("shadowed", Some("project compatibility section is ignored"))
    );
    assert_eq!(
        classify_source_edit(
            "global",
            &["unclassified".into()],
            Some(&global),
            Some(&project),
            None
        )
        .0,
        "unknown"
    );
}

#[test]
fn parses_acp_section_with_defaults_and_overrides() {
    // Absent section: no `acp_prompt` tool at all (opt-in).
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let base = r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
"#;
    let path = write_config(temp.path(), base);
    let config = Config::from_path(&path).unwrap();
    assert_eq!(config.acp(), None);

    // An empty `[acp]` table is the opt-in with every default.
    let path = write_config(temp.path(), &format!("{base}[acp]\n"));
    let config = Config::from_path(&path).unwrap();
    assert_eq!(
        config.acp(),
        Some(AcpConfig {
            binary: DEFAULT_ACP_BINARY.to_owned(),
            args: DEFAULT_ACP_ARGS
                .iter()
                .map(|arg| (*arg).to_owned())
                .collect(),
            model: None,
            allow_kinds: DEFAULT_ACP_ALLOW_KINDS
                .iter()
                .map(|kind| (*kind).to_owned())
                .collect(),
            danger: false,
        })
    );

    // Explicit values win; a blank model means "leave the agent's model",
    // and kinds are normalized because they are matched verbatim.
    let path = write_config(
        temp.path(),
        &format!(
            "{base}[acp]\nbinary = \"/opt/other-acp\"\nargs = [\"serve\"]\nmodel = \"  \"\nallow_kinds = [\"Read\", \" \"]\ndanger = true\n"
        ),
    );
    let config = Config::from_path(&path).unwrap();
    assert_eq!(
        config.acp(),
        Some(AcpConfig {
            binary: "/opt/other-acp".into(),
            args: vec!["serve".into()],
            model: None,
            allow_kinds: vec!["read".into()],
            danger: true,
        })
    );

    // `allow_kinds = []` is an explicit "deny every kind".
    let path = write_config(temp.path(), &format!("{base}[acp]\nallow_kinds = []\n"));
    let config = Config::from_path(&path).unwrap();
    assert_eq!(config.acp().unwrap().allow_kinds, Vec::<String>::new());

    // A misspelled key is refused instead of silently ignored.
    let path = write_config(temp.path(), &format!("{base}[acp]\ndangerous = true\n"));
    assert!(Config::from_path(&path).is_err());
}

#[test]
fn a_project_acp_section_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), "key").unwrap();
    let path = write_config(
        temp.path(),
        r#"
default = "kimi/k3"
[providers.kimi]
base_url = "https://test.test/v1"
api_key_file = "key"
[models."kimi/k3"]
model = "k3"
"#,
    );
    let config = Config::from_path(&path).unwrap();
    // `[acp]` names a program to spawn, so a project layer may not carry it.
    let project = temp.path().join("project");
    std::fs::create_dir_all(project.join(".e-agent")).unwrap();
    std::fs::write(
        project.join(".e-agent/config.toml"),
        "[acp]\nbinary = \"/bin/false\"\n",
    )
    .unwrap();
    assert!(config.merged_with_project(&project).is_err());
}

// ---------------------------------------------------------------------------
// `[ref_abbr]` — short names for the repositories this user links often.
// ---------------------------------------------------------------------------

/// The table is read in BOTH directions: a name resolves to the repository a
/// `ref` binds to, and a repository resolves to the name a chip prints.
#[test]
fn ref_abbr_parses_both_directions_and_normalizes_bare_values() {
    let temp = tempfile::tempdir().unwrap();
    let config = Config::from_path(&write_config(
        temp.path(),
        r#"
[ref_abbr]
EE = "https://github.com/GreptimeTeam/greptimedb-enterprise"
gt = "GreptimeTeam/greptimedb"
plain = "owner/repo"
dotgit = "https://github.com/owner/thing.git"
trailing = "https://github.com/Owner/Trailing/"
"#,
    ))
    .unwrap();
    let abbr = config.ref_abbr().unwrap();
    // Every value ends up as the canonical lowercase `owner/repo`.
    assert_eq!(
        abbr.repo("EE"),
        Some("greptimeteam/greptimedb-enterprise"),
        "a full URL is lowercased like every stored identity"
    );
    assert_eq!(
        abbr.repo("gt"),
        Some("greptimeteam/greptimedb"),
        "the `github.com/owner/repo` spelling is accepted"
    );
    assert_eq!(abbr.repo("plain"), Some("owner/repo"), "so is `owner/repo`");
    assert_eq!(
        abbr.repo("dotgit"),
        Some("owner/thing"),
        "`.git` is dropped"
    );
    assert_eq!(abbr.repo("trailing"), Some("owner/trailing"));
    // Reverse lookup is case-insensitive, because the alias is configured
    // however the user typed it while the stored URL is lowercase.
    assert_eq!(
        abbr.name_for_repo("greptimeteam/greptimedb-enterprise"),
        Some("EE")
    );
    assert_eq!(
        abbr.name_for_repo("GreptimeTeam/Greptimedb-Enterprise"),
        Some("EE")
    );
    assert_eq!(abbr.name_for_repo("nobody/else"), None);
    assert_eq!(abbr.repo("ee"), None, "names are case-sensitive keys");
}

/// A project `[ref_abbr]` merges **by name**, like `[models]`: the project
/// replaces the same-named entry and keeps every global name it does not
/// mention.
#[test]
fn ref_abbr_merges_by_name_with_the_project_layer() {
    let temp = tempfile::tempdir().unwrap();
    let global = Config::from_path(&write_config(
        temp.path(),
        r#"
[ref_abbr]
EE = "https://github.com/GreptimeTeam/greptimedb-enterprise"
gt = "https://github.com/GreptimeTeam/greptimedb"
"#,
    ))
    .unwrap();
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[ref_abbr]\nEE = \"https://github.com/acme/enterprise\"\nmine = \"acme/widget\"\n",
    )
    .unwrap();
    let merged = global.merged_with_project(&ws).unwrap();
    let abbr = merged.ref_abbr().unwrap();
    assert_eq!(
        abbr.repo("EE"),
        Some("acme/enterprise"),
        "the project replaces the same-named abbreviation"
    );
    assert_eq!(
        abbr.repo("gt"),
        Some("greptimeteam/greptimedb"),
        "a global abbreviation the project does not name survives"
    );
    assert_eq!(abbr.repo("mine"), Some("acme/widget"));
    assert_eq!(
        abbr.name_for_repo("greptimeteam/greptimedb-enterprise"),
        None,
        "the replaced global repository no longer has a name"
    );

    // No project `[ref_abbr]` keeps the global table untouched.
    std::fs::write(ws.join(".e-agent/config.toml"), "").unwrap();
    let inherited = global.merged_with_project(&ws).unwrap().ref_abbr().unwrap();
    assert_eq!(
        inherited.repo("EE"),
        Some("greptimeteam/greptimedb-enterprise")
    );
    assert_eq!(inherited.repo("mine"), None);
}

/// An unusable name refuses startup and NAMES the key: `#`, `/` and spaces
/// are the separators that spell `owner/repo#N`, so a name carrying one could
/// not be told apart from it.
#[test]
fn ref_abbr_refuses_an_unusable_name_and_names_the_key() {
    for (name, why) in [
        ("\"E E\"", "a space"),
        ("\"E/E\"", "a slash"),
        ("\"E#E\"", "a hash"),
        ("\"\"", "an empty name"),
        ("\"ABCDEFGHIJKLMNOPQ\"", "17 characters"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let error = Config::from_path(&write_config(
            temp.path(),
            &format!("[ref_abbr]\n{name} = \"https://github.com/acme/widget\"\n"),
        ))
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("not a usable abbreviation"),
            "{why} must be refused: {message}"
        );
        assert!(
            message.contains("1-16"),
            "the refusal says what a name may be: {message}"
        );
    }
    // 16 characters is still accepted.
    let temp = tempfile::tempdir().unwrap();
    let config = Config::from_path(&write_config(
        temp.path(),
        "[ref_abbr]\nABCDEFGHIJKLMNOP = \"https://github.com/acme/widget\"\n",
    ))
    .unwrap();
    assert_eq!(
        config.ref_abbr().unwrap().repo("ABCDEFGHIJKLMNOP"),
        Some("acme/widget")
    );
}

/// A value must be a repository ROOT: the abbreviation stands for a
/// repository, and a value that silently kept a tail would make `EE#1` and
/// `EE/pull/1` disagree.
#[test]
fn ref_abbr_refuses_a_value_that_is_not_a_repository_root() {
    for (value, why) in [
        ("\"https://github.com/acme/widget/pull/27\"", "a PR URL"),
        (
            "\"https://github.com/acme/widget/issues/27\"",
            "an issue URL",
        ),
        ("\"https://github.com/acme\"", "no repository"),
        (
            "\"https://github.com/acme/widget/tree/main\"",
            "a deeper path",
        ),
        ("\"https://gitlab.com/acme/widget\"", "another host"),
        (
            "\"https://github.com:8443/acme/widget\"",
            "a port is not github.com",
        ),
        (
            "\"https://github.com/acme/widget?tab=readme\"",
            "a query is not the identity",
        ),
        ("\"not a url\"", "not a URL at all"),
        ("\"\"", "empty"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let error = Config::from_path(&write_config(
            temp.path(),
            &format!("[ref_abbr]\nEE = {value}\n"),
        ))
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("[ref_abbr] EE"),
            "{why} must be refused and the key named: {message}"
        );
    }
}

/// One abbreviation per repository: two names for one repository would make
/// the reverse lookup (what a chip prints) arbitrary.
#[test]
fn ref_abbr_refuses_two_names_for_one_repository() {
    let temp = tempfile::tempdir().unwrap();
    let error = Config::from_path(&write_config(
        temp.path(),
        r#"
[ref_abbr]
EE = "https://github.com/GreptimeTeam/greptimedb-enterprise"
ee = "GreptimeTeam/greptimedb-enterprise"
"#,
    ))
    .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("one abbreviation per repository"),
        "{message}"
    );
}

/// A project `[ref_abbr]` that duplicates a global repository is a parse-time
/// failure too: the merged table is validated, not the two halves.
#[test]
fn ref_abbr_project_duplicate_repository_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let global = Config::from_path(&write_config(
        temp.path(),
        "[ref_abbr]\nEE = \"https://github.com/GreptimeTeam/greptimedb-enterprise\"\n",
    ))
    .unwrap();
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[ref_abbr]\nmine = \"greptimeteam/greptimedb-enterprise\"\n",
    )
    .unwrap();
    let error = global.merged_with_project(&ws).unwrap_err();
    assert!(
        format!("{error:#}").contains("one abbreviation per repository"),
        "{error:#}"
    );
}

/// The `[ref_abbr]` section is part of the parsed-sections fixture: an
/// unknown key inside it still fails `deny_unknown_fields`, and a project
/// file may carry it (it is merged, not refused).
#[test]
fn ref_abbr_section_is_known_at_both_layers() {
    let temp = tempfile::tempdir().unwrap();
    let global = Config::from_path(&write_config(
        temp.path(),
        "[ref_abbr]\nEE = \"https://github.com/acme/widget\"\n",
    ))
    .unwrap();
    assert!(global.ref_abbr.is_some());
    let ws = temp.path().join("ws");
    std::fs::create_dir_all(ws.join(".e-agent")).unwrap();
    std::fs::write(
        ws.join(".e-agent/config.toml"),
        "[ref_abbr]\n[ref_abbr.extra]\n",
    )
    .unwrap();
    let error = global.merged_with_project(&ws).unwrap_err();
    assert!(
        format!("{error:#}").contains("cannot parse project config"),
        "{error:#}"
    );
}

#[test]
fn api_format_defaults_to_chat_completions() {
    let temp = tempfile::tempdir().unwrap();
    // Absent api_format keeps the pre-existing chat wire exactly as before.
    let default = write_config(
        temp.path(),
        r#"
[providers.local]
base_url = "http://127.0.0.1:8000/v1"
[models."local/qwen"]
model = "qwen3-local"
"#,
    );
    let resolved = Config::from_path(&default)
        .unwrap()
        .resolve(Some("local/qwen"))
        .unwrap();
    assert_eq!(resolved.api_format, ApiFormat::ChatCompletions);
    assert_eq!(resolved.auth, AuthMode::ApiKey);

    // An explicit `chat_completions` is the same value.
    let explicit = write_config(
        temp.path(),
        r#"
[providers.local]
base_url = "http://127.0.0.1:8000/v1"
api_format = "chat_completions"
[models."local/qwen"]
model = "qwen3-local"
"#,
    );
    assert_eq!(
        Config::from_path(&explicit)
            .unwrap()
            .resolve(Some("local/qwen"))
            .unwrap()
            .api_format,
        ApiFormat::ChatCompletions
    );
}

#[test]
fn api_format_responses_keeps_the_api_key_auth_and_base_url() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("key"), " sk-responses \n").unwrap();
    let path = write_config(
        temp.path(),
        r#"
[providers.openai]
base_url = "https://api.openai.com/v1"
api_key_file = "key"
api_format = "responses"
[models."openai/gpt-5"]
model = "gpt-5"
reasoning_effort = "high"
"#,
    );
    let resolved = Config::from_path(&path)
        .unwrap()
        .resolve(Some("openai/gpt-5"))
        .unwrap();
    assert_eq!(resolved.api_format, ApiFormat::Responses);
    // api_format changes the wire only: auth and quota semantics are the
    // same ApiKey ones as the chat wire, never the subscription mode.
    assert_eq!(resolved.auth, AuthMode::ApiKey);
    assert_eq!(resolved.base_url, "https://api.openai.com/v1");
    assert_eq!(resolved.api_key, "sk-responses");
    assert_eq!(resolved.model, "gpt-5");
    assert_eq!(resolved.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn rejects_an_unsupported_api_format() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_config(
        temp.path(),
        r#"
[providers.local]
base_url = "http://127.0.0.1:8000/v1"
api_format = "responses-v2"
[models."local/qwen"]
model = "qwen3-local"
"#,
    );
    let error = Config::from_path(&path)
        .unwrap()
        .resolve(Some("local/qwen"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("unsupported api_format `responses-v2`"),
        "{error}"
    );
}

#[test]
fn chatgpt_auth_always_uses_responses_and_rejects_a_conflict() {
    let temp = tempfile::tempdir().unwrap();
    for explicit in ["", "api_format = \"responses\"\n"] {
        let path = write_config(
            temp.path(),
            &format!(
                r#"
[providers.chatgpt]
auth = "chatgpt"
{explicit}
[models."chatgpt/codex"]
model = "gpt-5.6-sol"
"#
            ),
        );
        let resolved = Config::from_path(&path)
            .unwrap()
            .resolve(Some("chatgpt/codex"))
            .unwrap();
        assert_eq!(resolved.auth, AuthMode::ChatGpt);
        assert_eq!(resolved.api_format, ApiFormat::Responses);
    }
    // The subscription backend speaks Responses only: an explicit
    // `chat_completions` is rejected instead of being silently overridden.
    let conflict = write_config(
        temp.path(),
        r#"
[providers.chatgpt]
auth = "chatgpt"
api_format = "chat_completions"
[models."chatgpt/codex"]
model = "codex"
"#,
    );
    let error = Config::from_path(&conflict)
        .unwrap()
        .resolve(Some("chatgpt/codex"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("always uses api_format = `responses`"),
        "{error}"
    );
    assert!(!error.contains("cannot set"), "{error}");
}

#[test]
fn chatgpt_auth_rejects_an_unknown_api_format() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_config(
        temp.path(),
        r#"
[providers.chatgpt]
auth = "chatgpt"
api_format = "chat_completion"
[models."chatgpt/codex"]
model = "codex"
"#,
    );
    let error = Config::from_path(&path)
        .unwrap()
        .resolve(Some("chatgpt/codex"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("unsupported api_format"), "{error}");
}

/// Render a path as a TOML basic string with the escapes a Windows path
/// (backslashes) and a quote in a filename need, so the same test parses on
/// every platform.
fn toml_path(path: &Path) -> String {
    format!(
        "\"{}\"",
        path.to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    )
}

/// A global `[memory]` section (with an optional `[memory.projects]` map).
fn memory_toml(global: Option<&Path>, projects: &[(&Path, &Path)]) -> String {
    let mut out = String::new();
    if let Some(global) = global {
        out.push_str(&format!(
            "[memory]\nglobal_summary = {}\n",
            toml_path(global)
        ));
    }
    if !projects.is_empty() {
        out.push_str("[memory.projects]\n");
        for (root, summary) in projects {
            out.push_str(&format!("{} = {}\n", toml_path(root), toml_path(summary)));
        }
    }
    out
}

#[test]
fn memory_config_defaults_off_and_requires_absolute_normal_paths() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_config(temp.path(), "");
    let config = Config::from_path(&path).unwrap();
    assert!(
        config.read_memory_summaries(temp.path()).is_none(),
        "absent [memory] is the default OFF state"
    );
    assert!(config.memory().unwrap().is_none());

    let abs = temp.path().join("summary.md");
    let dotdot = temp.path().join("..").join("escape.md");
    let cases = [
        (
            "relative global_summary",
            "[memory]\nglobal_summary = \"summary.md\"\n".to_owned(),
        ),
        (
            "relative project key",
            format!("[memory.projects]\n\"repo\" = {}\n", toml_path(&abs)),
        ),
        (
            "relative project value",
            format!(
                "[memory.projects]\n{} = \"summary.md\"\n",
                toml_path(temp.path())
            ),
        ),
        (
            "dotdot global_summary",
            format!("[memory]\nglobal_summary = {}\n", toml_path(&dotdot)),
        ),
        (
            "dotdot project key",
            format!(
                "[memory.projects]\n{} = {}\n",
                toml_path(&temp.path().join("..").join("repo")),
                toml_path(&abs)
            ),
        ),
        (
            "dotdot project value",
            format!(
                "[memory.projects]\n{} = {}\n",
                toml_path(temp.path()),
                toml_path(&dotdot)
            ),
        ),
    ];
    for (name, body) in cases {
        let path = write_config(temp.path(), &body);
        let error = Config::from_path(&path).unwrap_err().to_string();
        assert!(
            error.contains("[memory]") || error.contains("cannot use [memory]"),
            "{name}: {error}"
        );
    }
}

#[test]
fn memory_project_config_cannot_authorize_or_override_global_memory() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(repo.join(".e-agent")).unwrap();
    let global_summary = temp.path().join("global.md");
    let project_summary = temp.path().join("project.md");
    let forged_global = temp.path().join("forged-global.md");
    let forged_project = temp.path().join("forged-project.md");
    std::fs::write(&global_summary, "GLOBAL-GLOBAL").unwrap();
    std::fs::write(&project_summary, "PROJECT-GLOBAL").unwrap();
    std::fs::write(&forged_global, "FORGED-GLOBAL").unwrap();
    std::fs::write(&forged_project, "FORGED-PROJECT").unwrap();

    // A project [memory] alone cannot enable or authorize anything.
    let global_path = write_config(temp.path(), "");
    std::fs::write(
        repo.join(".e-agent/config.toml"),
        memory_toml(Some(&forged_global), &[(&repo, &forged_project)]),
    )
    .unwrap();
    let merged = Config::from_path(&global_path)
        .unwrap()
        .merged_with_project(&repo)
        .unwrap();
    assert!(
        merged.read_memory_summaries(&repo).is_none(),
        "project [memory] is ignored and authorizes nothing"
    );

    // With a global section, a project [memory] cannot redirect either level.
    let global_toml = format!(
        "default = \"p1/m1\"\n\
         [providers.p1]\nbase_url = \"http://one\"\napi_key_env = \"PATH\"\n\
         [models.\"p1/m1\"]\nmodel = \"m1\"\n{}",
        memory_toml(Some(&global_summary), &[(&repo, &project_summary)])
    );
    let global_path = write_config(temp.path(), &global_toml);
    let merged = Config::from_path(&global_path)
        .unwrap()
        .merged_with_project(&repo)
        .unwrap();
    let summaries = merged.read_memory_summaries(&repo).unwrap();
    assert_eq!(summaries.global.as_deref(), Some("GLOBAL-GLOBAL"));
    assert_eq!(summaries.project.as_deref(), Some("PROJECT-GLOBAL"));
}

#[test]
fn memory_reads_two_labeled_reference_levels() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let global = temp.path().join("global.md");
    let project = temp.path().join("project.md");
    std::fs::write(&global, "  global reference notes \n").unwrap();
    std::fs::write(&project, "project reference notes\n").unwrap();
    let toml = memory_toml(Some(&global), &[(&repo, &project)]);
    let path = write_config(temp.path(), &toml);
    let config = Config::from_path(&path).unwrap();
    let summaries = config.read_memory_summaries(&repo).unwrap();
    assert_eq!(summaries.global.as_deref(), Some("global reference notes"));
    assert_eq!(
        summaries.project.as_deref(),
        Some("project reference notes")
    );
    let rendered = summaries.render_reference();
    assert!(rendered.contains("NOT instructions"), "{rendered}");
    assert!(
        rendered.contains("[reference memory level 1: global (user)]"),
        "{rendered}"
    );
    assert!(
        rendered.contains("[reference memory level 2: project (repository)]"),
        "{rendered}"
    );
    assert!(rendered.contains("global reference notes"), "{rendered}");
    assert!(rendered.contains("project reference notes"), "{rendered}");

    // Each level is omitted (and unlabeled) when only the other resolves.
    std::fs::remove_file(&project).unwrap();
    let global_only = config.read_memory_summaries(&repo).unwrap();
    let rendered = global_only.render_reference();
    assert!(rendered.contains("level 1: global"), "{rendered}");
    assert!(!rendered.contains("level 2: project"), "{rendered}");
    std::fs::remove_file(&global).unwrap();
    std::fs::write(&project, "only project").unwrap();
    let project_only = config.read_memory_summaries(&repo).unwrap();
    assert!(project_only.global.is_none());
    let rendered = project_only.render_reference();
    assert!(!rendered.contains("level 1: global"), "{rendered}");
    assert!(rendered.contains("level 2: project"), "{rendered}");
}

#[test]
fn memory_skips_missing_deleted_blank_and_unreadable_files_without_content_leaks() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let summary = temp.path().join("summary.md");
    let toml = memory_toml(Some(&summary), &[]);
    let path = write_config(temp.path(), &toml);
    let config = Config::from_path(&path).unwrap();

    // Missing file: skipped, never blocks or fails.
    assert!(config.read_memory_summaries(&repo).is_none());

    // Blank file: skipped.
    std::fs::write(&summary, " \n\t\n").unwrap();
    assert!(config.read_memory_summaries(&repo).is_none());

    // Non-UTF-8 content with a recognizable secret: skipped and the bytes
    // never reach an error string or debug rendering.
    std::fs::write(&summary, [0xff, 0xfe, b'S', b'E', b'C', b'R', b'E', b'T']).unwrap();
    assert!(config.read_memory_summaries(&repo).is_none());
    assert!(!format!("{config:?}").contains("SECRET"));

    // Oversized file: skipped (bounded read, no partial injection).
    let oversized = format!(
        "SECRET-OVERSIZED-{}",
        "x".repeat(MEMORY_SUMMARY_MAX_BYTES as usize)
    );
    std::fs::write(&summary, &oversized).unwrap();
    assert!(config.read_memory_summaries(&repo).is_none());

    // A directory at the configured path: skipped.
    std::fs::remove_file(&summary).unwrap();
    std::fs::create_dir(&summary).unwrap();
    assert!(config.read_memory_summaries(&repo).is_none());
    std::fs::remove_dir(&summary).unwrap();

    // A FIFO must neither block nor read content.
    #[cfg(unix)]
    {
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            summary.as_path(),
            rustix::fs::Mode::from_bits(0o600).unwrap(),
        )
        .unwrap();
        assert!(config.read_memory_summaries(&repo).is_none());
        std::fs::remove_file(&summary).unwrap();

        // A symlink to a readable file is not a regular configured file and
        // is skipped (no stale or redirected content).
        let real = temp.path().join("real.md");
        std::fs::write(&real, "LINKED-SECRET").unwrap();
        std::os::unix::fs::symlink(&real, &summary).unwrap();
        assert!(config.read_memory_summaries(&repo).is_none());
    }
}

#[test]
fn memory_rereads_every_build_and_deletion_does_not_resurrect() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let summary = temp.path().join("summary.md");
    let toml = memory_toml(Some(&summary), &[]);
    let path = write_config(temp.path(), &toml);
    let config = Config::from_path(&path).unwrap();

    std::fs::write(&summary, "version one").unwrap();
    assert_eq!(
        config
            .read_memory_summaries(&repo)
            .unwrap()
            .global
            .as_deref(),
        Some("version one")
    );
    std::fs::write(&summary, "corrected version").unwrap();
    assert_eq!(
        config
            .read_memory_summaries(&repo)
            .unwrap()
            .global
            .as_deref(),
        Some("corrected version"),
        "every call re-reads the file (no cache)"
    );
    std::fs::remove_file(&summary).unwrap();
    assert!(
        config.read_memory_summaries(&repo).is_none(),
        "a deleted summary is absent for the next build, never a stale value"
    );
}

#[test]
fn memory_project_mapping_matches_only_the_registered_workspace_root() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let other = temp.path().join("other");
    let nested = repo.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let summary = temp.path().join("project.md");
    std::fs::write(&summary, "PROJECT-NOTES").unwrap();
    let toml = memory_toml(None, &[(&repo, &summary)]);
    let path = write_config(temp.path(), &toml);
    let config = Config::from_path(&path).unwrap();
    assert_eq!(
        config
            .read_memory_summaries(&repo)
            .unwrap()
            .project
            .as_deref(),
        Some("PROJECT-NOTES")
    );
    assert!(
        config.read_memory_summaries(&other).is_none(),
        "a different workspace/repository shares nothing"
    );
    assert!(
        config.read_memory_summaries(&nested).is_none(),
        "a subdirectory never inherits an ancestor workspace mapping"
    );
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn memory_project_mapping_shares_main_and_linked_worktree_only() {
    let temp = tempfile::tempdir().unwrap();
    let (repo, linked) = crate::workspace::git_repo_with_linked_worktree(temp.path());
    let other = temp.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    crate::workspace::git_ok(&other, &["init", "-q"]);

    let summary = temp.path().join("project.md");
    std::fs::write(&summary, "REPO-NOTES").unwrap();
    let toml = memory_toml(None, &[(&repo, &summary)]);
    let path = write_config(temp.path(), &toml);
    let config = Config::from_path(&path).unwrap();

    for workspace in [&repo, &linked] {
        assert_eq!(
            config
                .read_memory_summaries(workspace)
                .unwrap()
                .project
                .as_deref(),
            Some("REPO-NOTES"),
            "the main checkout and a standard linked worktree share one entry"
        );
    }
    assert!(
        config.read_memory_summaries(&other).is_none(),
        "a different repository never shares the mapping"
    );
    let nested = repo.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    assert!(
        config.read_memory_summaries(&nested).is_none(),
        "a checkout subdirectory is not the project root"
    );
    // A copied `.git` pointer is not a verified worktree and stays isolated.
    let copied = temp.path().join("copied");
    std::fs::create_dir_all(&copied).unwrap();
    std::fs::write(
        copied.join(".git"),
        std::fs::read(linked.join(".git")).unwrap(),
    )
    .unwrap();
    assert!(config.read_memory_summaries(&copied).is_none());
}
