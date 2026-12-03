use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use crossterm::event::KeyModifiers;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    default: Option<String>,
    #[serde(default)]
    providers: HashMap<String, Provider>,
    #[serde(default)]
    models: HashMap<String, ModelProfile>,
    /// MCP server definitions (`[mcp.<name>]`), shared with mcp.rs.
    #[serde(default)]
    pub mcp: HashMap<String, crate::mcp::McpServerConfig>,
    /// Built-in role -> model profile routing (`[roles]`). Roles fall back
    /// to the main profile when not routed. Currently only `subagent`
    /// exists; new roles are added where they are spawned.
    #[serde(default)]
    roles: HashMap<String, String>,
    /// Optional `[web_search]` section: the `web_search` backend (Exa
    /// credentials, a SearXNG base URL or DeepSeek) plus the independent
    /// `web_fetch` backend (`fetch_provider`, local by default).
    #[serde(default)]
    web_search: Option<WebSearch>,
    /// Optional `[sandbox]` policy shared by bash mounts and file tools.
    #[serde(default)]
    sandbox: Option<Sandbox>,
    /// Optional `[session]` backend configuration.
    #[serde(default)]
    session: Option<SessionConfig>,
    /// Optional `[background]` policy (background-task timeout).
    #[serde(default)]
    background: Option<BackgroundConfig>,
    /// Optional `[bash]` policy (foreground bash timeout).
    #[serde(default)]
    bash: Option<BashConfig>,
    /// Optional `[acp]` section: the external ACP (Agent Client Protocol)
    /// stdio agent behind the main session's `acp_prompt` tool. Absent = no
    /// tool (opt-in, like a `[web_search]` without a usable credential).
    #[serde(default)]
    acp: Option<Acp>,
    #[serde(default)]
    code_mode: Option<CodeModeConfig>,
    /// Optional `[tui]` submit/newline key mapping. A project-level
    /// `[tui]` section replaces this one wholesale (fields the project
    /// omits fall back to the built-in defaults, not to these values); no
    /// project `[tui]` keeps this global section (see
    /// `merged_with_project`).
    #[serde(default)]
    tui: Option<TuiConfig>,
    /// Optional `[pet]` desktop sprite-sheet configuration. Like `[tui]`,
    /// a project-level section replaces the global section wholesale.
    #[serde(default)]
    pet: Option<PetConfig>,
    /// Optional `[ref_abbr]` map: a short name for a repository this user
    /// links often (`EE = "https://github.com/GreptimeTeam/greptimedb-enterprise"`).
    /// Display and input alias only — the stored link stays its canonical
    /// URL. Merged **by name**, like `[models]`: a project name replaces the
    /// same-named global one, other names survive. Validated by
    /// [`Config::ref_abbr`], which every consumer goes through.
    #[serde(default)]
    ref_abbr: Option<HashMap<String, String>>,
    #[serde(skip)]
    path: PathBuf,
    /// Sanitized source snapshots retained solely for reload diagnostics.
    /// They are produced before storage and never contain credential values.
    /// One slot per model/config source (see [`ConfigSources`]).
    #[serde(skip)]
    diagnostic_global: Option<toml::Value>,
    #[serde(skip)]
    diagnostic_models_global: Option<toml::Value>,
    #[serde(skip)]
    diagnostic_project: Option<toml::Value>,
    #[serde(skip)]
    diagnostic_models_project: Option<toml::Value>,
    /// Which of the four model sources won each profile name (whole-entry
    /// override by name). Feeds `GET /api/models/definitions`.
    #[serde(skip)]
    model_sources: HashMap<String, ModelSource>,
    /// The winning definition of each profile exactly as written in its
    /// source file (after that file's `[defaults]` filling, which is what the
    /// runtime uses), for the web panel's read view.
    #[serde(skip)]
    model_fields: HashMap<String, toml::Value>,
    /// The two `[defaults]` tables as written (global, project), for the web
    /// panel: editing a defaults table must not silently materialize the
    /// fields it inherits.
    #[serde(skip)]
    model_defaults: [Option<toml::Value>; 2],
    /// Signature of each `models.toml` at the moment this config was loaded
    /// (global, project). The server's write path compares it with the file
    /// before writing, so a second workspace server editing the same global
    /// models.toml gets a 409 instead of clobbering the first one's edit.
    #[serde(skip)]
    models_signatures: [Option<crate::models_toml::FileSignature>; 2],
}

/// Which of the four model sources defines a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelSource {
    /// Global `config.toml [models]` (deprecated home of model profiles).
    GlobalConfig,
    /// Global `models.toml` (next to the winning global `config.toml`).
    GlobalModels,
    /// Project `<workspace>/.e-agent/config.toml [models]` (deprecated).
    ProjectConfig,
    /// Project `<workspace>/.e-agent/models.toml`.
    ProjectModels,
}

impl ModelSource {
    /// The stable wire name used by `GET /api/models/definitions` and the
    /// reload diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            ModelSource::GlobalConfig => "global-config",
            ModelSource::GlobalModels => "global-models",
            ModelSource::ProjectConfig => "project-config",
            ModelSource::ProjectModels => "project-models",
        }
    }

    /// Only the two `models.toml` sources are writable through the API; the
    /// legacy `config.toml [models]` tables are read-only here ("migrate it by
    /// hand").
    pub fn is_models_file(self) -> bool {
        matches!(self, ModelSource::GlobalModels | ModelSource::ProjectModels)
    }

    /// Index into the two-slot `models.toml` arrays (global, project).
    pub fn slot(self) -> Option<usize> {
        match self {
            ModelSource::GlobalConfig | ModelSource::ProjectConfig => None,
            ModelSource::GlobalModels => Some(0),
            ModelSource::ProjectModels => Some(1),
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "global-config" => Some(ModelSource::GlobalConfig),
            "global-models" => Some(ModelSource::GlobalModels),
            "project-config" => Some(ModelSource::ProjectConfig),
            "project-models" => Some(ModelSource::ProjectModels),
            _ => None,
        }
    }
}

/// The four config/model sources of one workspace load, as sanitized TOML
/// snapshots (`None` = the file is absent). One snapshot per source is taken
/// from the SAME load: a reload replaces all four or none.
#[derive(Clone, Debug, Default)]
pub(crate) struct ConfigSources {
    pub global_config: Option<toml::Value>,
    pub global_models: Option<toml::Value>,
    pub project_config: Option<toml::Value>,
    pub project_models: Option<toml::Value>,
}

impl ConfigSources {
    /// The four `(origin, snapshot)` pairs in the fixed reload order.
    pub(crate) fn pairs(&self) -> [(&'static str, Option<&toml::Value>); 4] {
        [
            ("global-config", self.global_config.as_ref()),
            ("global-models", self.global_models.as_ref()),
            ("project-config", self.project_config.as_ref()),
            ("project-models", self.project_models.as_ref()),
        ]
    }

    /// Snapshot lookup by origin name (the reload diff walks these).
    fn get(&self, origin: &str) -> Option<&toml::Value> {
        match origin {
            "global-config" | "global" => self.global_config.as_ref(),
            "global-models" => self.global_models.as_ref(),
            "project-config" | "project" => self.project_config.as_ref(),
            "project-models" => self.project_models.as_ref(),
            _ => None,
        }
    }

    /// The `[models]` table of a source, when the source carries one.
    fn models(&self, origin: &str) -> Option<&toml::Value> {
        self.get(origin)?.get("models")
    }

    fn has_model(&self, origin: &str, name: &str) -> bool {
        self.models(origin)
            .and_then(|models| models.get(name))
            .is_some()
    }
}

/// Desktop pet sprite-sheet settings from `[pet]`. The section is optional:
/// without it (or without `spritesheet`) the desktop pet is not rendered.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PetConfig {
    #[serde(default)]
    pub spritesheet: Option<PathBuf>,
    #[serde(default)]
    pub sprite_cols: Option<u32>,
    #[serde(default)]
    pub sprite_rows: Option<u32>,
    #[serde(default)]
    pub frame_width: Option<u32>,
    #[serde(default)]
    pub frame_height: Option<u32>,
    #[serde(default)]
    pub idle_row: Option<u32>,
    #[serde(default)]
    pub idle_frames: Option<u32>,
    #[serde(default)]
    pub loop_ms: Option<u64>,
}

pub const DEFAULT_PET_SPRITE_COLS: u32 = 8;
pub const DEFAULT_PET_SPRITE_ROWS: u32 = 11;
pub const DEFAULT_PET_FRAME_WIDTH: u32 = 192;
pub const DEFAULT_PET_FRAME_HEIGHT: u32 = 208;
pub const DEFAULT_PET_IDLE_FRAMES: u32 = 6;
pub const DEFAULT_PET_IDLE_ROW: u32 = 0;
pub const DEFAULT_PET_LOOP_MS: u64 = 1_200;

/// Background-task policy, from `[background]`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct BackgroundConfig {
    /// Background bash timeout in seconds. `0` disables the timeout
    /// (runs until the task finishes or is cancelled). Absent defaults
    /// to [`DEFAULT_BACKGROUND_TIMEOUT_SECS`].
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// Default background-task timeout: 30 minutes.
pub const DEFAULT_BACKGROUND_TIMEOUT_SECS: u64 = 30 * 60;

/// Foreground bash tool policy, from `[bash]`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct BashConfig {
    /// Foreground residence threshold in seconds: a command still running
    /// after this long continues in the background. `0` disables adoption
    /// (runs until the command finishes). Absent defaults to
    /// [`DEFAULT_BASH_TIMEOUT_SECS`].
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// Default foreground bash residence threshold: 30 seconds.
pub const DEFAULT_BASH_TIMEOUT_SECS: u64 = 30;

/// User-level `[code_mode]` enabling the experimental `run_rust` tool.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct CodeModeConfig {
    #[serde(default)]
    pub enabled: bool,
}

/// The `[tui]` section: submit/newline key mapping. A project-level
/// `[tui]` section replaces the global one wholesale (see
/// `merged_with_project`): fields the project omits fall back to the
/// built-in defaults, not to the global values. No project `[tui]` keeps
/// the global section.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct TuiConfig {
    /// Key string that submits the prompt (default `"enter"`).
    #[serde(default)]
    pub submit: Option<String>,
    /// Key string that inserts a newline (default `"alt+enter"`).
    #[serde(default)]
    pub newline: Option<String>,
}

/// Every `[tui]` key string `parse_enter_key` accepts, listed in the
/// unsupported-key error so the user sees the full vocabulary at once.
pub const SUPPORTED_ENTER_KEYS: &str = "enter, alt+enter (option+enter), ctrl+enter, shift+enter";

/// Resolved TUI submit/newline key mapping (from `Config::tui_keys`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputKeys {
    /// Modifiers that submit the prompt. `NONE` = bare Enter.
    pub submit_modifiers: KeyModifiers,
    /// Modifiers that insert a newline. `NONE` = bare Enter.
    pub newline_modifiers: KeyModifiers,
}

impl Default for InputKeys {
    /// Bare Enter submits, Alt+Enter inserts a newline (historical default).
    fn default() -> Self {
        InputKeys {
            submit_modifiers: KeyModifiers::NONE,
            newline_modifiers: KeyModifiers::ALT,
        }
    }
}

impl InputKeys {
    /// Human-readable labels for the TUI hint bar: `(submit, newline)`.
    pub fn describe(&self) -> (String, String) {
        (
            describe_enter_key(self.submit_modifiers),
            describe_enter_key(self.newline_modifiers),
        )
    }
}

fn describe_enter_key(modifiers: KeyModifiers) -> String {
    if modifiers == KeyModifiers::ALT {
        "Alt+Enter".to_owned()
    } else if modifiers == KeyModifiers::CONTROL {
        "Ctrl+Enter".to_owned()
    } else if modifiers == KeyModifiers::SHIFT {
        "Shift+Enter".to_owned()
    } else {
        "Enter".to_owned()
    }
}

/// Parse a `[tui]` key string (matched literally) into the modifier set for
/// a bare Enter. `option+enter` is the macOS alias for `alt+enter`.
fn parse_enter_key(key: &str) -> Option<KeyModifiers> {
    match key {
        "enter" => Some(KeyModifiers::NONE),
        "alt+enter" => Some(KeyModifiers::ALT),
        "option+enter" => Some(KeyModifiers::ALT),
        "ctrl+enter" => Some(KeyModifiers::CONTROL),
        "shift+enter" => Some(KeyModifiers::SHIFT),
        _ => None,
    }
}

/// How often the config hot-reload watcher polls the config files for mtime
/// changes (server and TUI). A poll is a stat on one or two small files, so
/// 2s keeps edits feel near-instant without any load.
pub const CONFIG_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Runtime sandbox configuration for the bash tool, from `[sandbox]`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Sandbox {
    /// Master switch. Absent section or `enabled = false` means no sandbox.
    #[serde(default)]
    pub enabled: bool,
    /// Allow network access inside the sandbox (default true).
    #[serde(default = "default_true")]
    pub network: bool,
    /// Mount the workspace read-write inside the sandbox (default true).
    #[serde(default = "default_true")]
    pub workspace_writable: bool,
    /// Expose GPU device nodes (/dev/kfd, /dev/dri, /dev/nvidia*) inside the
    /// sandbox (default false). Global config only; project [sandbox] cannot
    /// enable it.
    #[serde(default)]
    pub gpu: bool,
    /// Extra writable roots shared by bash mounts and file tools.
    #[serde(default)]
    pub writable_paths: Vec<String>,
    /// Extra readable roots shared by bash mounts and file tools.
    #[serde(default)]
    pub readable_paths: Vec<String>,
    /// Mount points as configured: (canonical source, configured dest).
    /// Kept separate from `readable_paths`/`writable_paths` (which stay
    /// canonical) so a configured path that is a symlink alias of a canonical
    /// root still appears inside the sandbox at its configured location.
    /// Filled by `resolve_sandbox`; never read from config.
    #[serde(default, skip)]
    pub readable_mounts: Vec<(String, String)>,
    #[serde(default, skip)]
    pub writable_mounts: Vec<(String, String)>,
}

impl Default for Sandbox {
    /// An absent `[sandbox]` section: disabled, but with the documented
    /// defaults (`network` and `workspace_writable` true) materialized so a
    /// project `[sandbox] enabled = true` starts from the same baseline as
    /// a parsed section.
    fn default() -> Self {
        Sandbox {
            enabled: false,
            network: true,
            workspace_writable: true,
            gpu: false,
            writable_paths: Vec::new(),
            readable_paths: Vec::new(),
            readable_mounts: Vec::new(),
            writable_mounts: Vec::new(),
        }
    }
}

/// Shared `[sandbox]` policy cell (`None` inside = sandbox disabled). The
/// session factory owns one cell and reloads it in place; shell tools take a
/// snapshot per dispatch.
#[derive(Clone, Debug)]
pub struct SandboxPolicy(Arc<RwLock<Option<Sandbox>>>);

impl SandboxPolicy {
    /// A cell nobody reloads (tests, `run_rust`, `RequestHead`).
    pub fn fixed(policy: Option<Sandbox>) -> Self {
        Self(Arc::new(RwLock::new(policy)))
    }

    /// The policy in force right now.
    pub fn snapshot(&self) -> Option<Sandbox> {
        self.0.read().unwrap().clone()
    }

    /// Install an already-validated policy (config reload).
    pub fn replace(&self, policy: Option<Sandbox>) {
        *self.0.write().unwrap() = policy;
    }
}

/// The validated `[ref_abbr]` map: a short name for a repository this user
/// links often, both directions.
///
/// The alias is DISPLAY AND INPUT ONLY. A stored link is still its canonical
/// URL (`https://github.com/owner/repo/pull/123`), so renaming or dropping an
/// abbreviation never rewrites a row: the map only decides what a chip prints
/// (`EE#123`) and what `link_ref`'s `ref` accepts (`EE#123`,
/// `EE/issues/45`, `EE/stack/66`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefAbbr {
    /// Short name -> `owner/repo` (lowercased, like every stored identity).
    by_name: HashMap<String, String>,
    /// `owner/repo` -> short name, for display.
    by_repo: HashMap<String, String>,
}

/// The longest accepted abbreviation. The charset and the length are what
/// keep a name unambiguous against the `owner/repo#N` readings of `ref`.
pub const REF_ABBR_MAX_LEN: usize = 16;

impl RefAbbr {
    /// Validate one `[ref_abbr]` table into its two lookups.
    ///
    /// A name is 1..=[`REF_ABBR_MAX_LEN`] characters of `A-Z a-z 0-9 _ -`: no
    /// `#`, `/` or space, because those are the separators that spell
    /// `owner/repo#N` — a name carrying one could not be told apart from it.
    /// A value must be a GitHub repository ROOT (see
    /// `session_store::canonical_repo_root`). One abbreviation per
    /// repository: two names for one repository would make the reverse
    /// lookup arbitrary.
    pub fn parse(raw: &HashMap<String, String>) -> anyhow::Result<Self> {
        let mut abbr = Self::default();
        // Sorted, so a bad table always reports the same key first.
        let mut names: Vec<&String> = raw.keys().collect();
        names.sort();
        for name in names {
            let usable = !name.is_empty()
                && name.len() <= REF_ABBR_MAX_LEN
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !usable {
                bail!(
                    "[ref_abbr] key {name:?} is not a usable abbreviation: use 1-{REF_ABBR_MAX_LEN} \
                     characters of A-Z a-z 0-9 `_` `-` (no `#`, `/` or spaces)"
                );
            }
            let repo = crate::session_store::canonical_repo_root(&raw[name])
                .map_err(|why| anyhow!("[ref_abbr] {name} = {:?}: {why}", raw[name]))?;
            if let Some(other) = abbr.by_repo.get(&repo) {
                bail!(
                    "[ref_abbr] {name:?} and {other:?} both name the repository {repo}: one \
                     abbreviation per repository"
                );
            }
            abbr.by_name.insert(name.clone(), repo.clone());
            abbr.by_repo.insert(repo, name.clone());
        }
        Ok(abbr)
    }

    /// The `owner/repo` a short name stands for, if it is configured.
    pub fn repo(&self, name: &str) -> Option<&str> {
        self.by_name.get(name).map(String::as_str)
    }

    /// The short name a repository is displayed as, if one is configured.
    /// `owner/repo` is case-insensitive (the alias is configured however the
    /// user typed it, the stored URL is lowercase).
    pub fn name_for_repo(&self, repo: &str) -> Option<&str> {
        self.by_repo
            .get(&repo.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// Shared `[ref_abbr]` cell, exactly like [`SandboxPolicy`]: the session
/// factory owns one and replaces it in place on a config reload, the link
/// tools and the web chip/sidebar renderers take a snapshot per call — so a
/// newly added abbreviation is live without a restart.
#[derive(Clone, Debug, Default)]
pub struct RefAbbrPolicy(Arc<RwLock<RefAbbr>>);

impl RefAbbrPolicy {
    /// A cell nobody reloads (tests, subagent forks built directly).
    pub fn fixed(abbr: RefAbbr) -> Self {
        Self(Arc::new(RwLock::new(abbr)))
    }

    /// The map in force right now.
    pub fn snapshot(&self) -> RefAbbr {
        self.0.read().unwrap().clone()
    }

    /// Install an already-validated map (config reload).
    pub fn replace(&self, abbr: RefAbbr) {
        *self.0.write().unwrap() = abbr;
    }
}

/// Backend selection for session persistence.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "backend", rename_all = "lowercase")]
pub enum SessionBackend {
    /// Local SQLite/turso database file backend (default). `path` is a path
    /// to a SQLite-compatible database file (e.g. "/data/sessions.db";
    /// ":memory:" works for tests; `~` is NOT expanded). `None` resolves
    /// to `<workspace>/.e-agent/sessions.db`. Requires the `sqlite` feature.
    Sqlite { path: Option<String> },
    /// JSONL file backend (legacy default, still selectable).
    Jsonl,
    /// GreptimeDB backend. `conn` is a tokio-postgres connection string
    /// (e.g. "host=127.0.0.1 port=4002 dbname=public"). Requires the `greptime` feature.
    Greptime { conn: String },
}

impl Default for SessionBackend {
    fn default() -> Self {
        SessionBackend::Sqlite { path: None }
    }
}

/// The `[session]` config section.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct SessionConfig {
    /// Backend type: `"sqlite"` (default), `"jsonl"` or `"greptime"`.
    #[serde(flatten)]
    pub backend: SessionBackend,
}

fn default_true() -> bool {
    true
}

/// Default `[acp] binary`: the ACP-capable agent CLI.
pub const DEFAULT_ACP_BINARY: &str = "agy";

/// Default `[acp] args`: speak ACP over stdio.
pub const DEFAULT_ACP_ARGS: [&str; 2] = ["acp", "--stdio"];

/// Default `[acp] allow_kinds`: the read-only tool kinds the reviewer may do
/// freely. Everything else (edit / delete / move / execute / unknown) is
/// denied by default: an oracle that silently edits the workspace is not an
/// oracle.
pub const DEFAULT_ACP_ALLOW_KINDS: [&str; 4] = ["read", "search", "fetch", "think"];

/// The `[acp]` config section: ONE external ACP stdio agent the main session
/// may prompt through the `acp_prompt` tool. Global-only, matching
/// `[web_search]` / `[session]`: a project `[acp]` is a parse error, because
/// the section names a program to spawn and `<workspace>/.e-agent/config.toml`
/// is untrusted input.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Acp {
    /// Program to spawn; [`DEFAULT_ACP_BINARY`] when absent.
    binary: Option<PathBuf>,
    /// Program arguments; [`DEFAULT_ACP_ARGS`] when absent. An explicit
    /// empty list means "no arguments".
    args: Option<Vec<String>>,
    /// Model id applied with `session/set_model` after `session/new`;
    /// absent = leave the agent's own model choice alone.
    model: Option<String>,
    /// Tool kinds answered "allow once" on a `session/request_permission`
    /// request; [`DEFAULT_ACP_ALLOW_KINDS`] when absent. An explicit empty
    /// list denies everything.
    allow_kinds: Option<Vec<String>>,
    /// Answer EVERY permission request "allow once", whatever its tool kind.
    /// The only effect of this flag.
    #[serde(default)]
    danger: bool,
}

/// Resolved `[acp]` settings handed to the `acp_prompt` tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpConfig {
    pub binary: String,
    pub args: Vec<String>,
    pub model: Option<String>,
    pub allow_kinds: Vec<String>,
    pub danger: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct WebSearch {
    /// Backend: `"exa"` (default when absent), `"searxng"` or `"deepseek"`.
    provider: Option<String>,
    /// `web_fetch` backend, independent of `provider`: `"local"` (default
    /// when absent; this process fetches the page) or `"deepseek"` (the
    /// remote `tools/fetch`, which needs the credential below).
    fetch_provider: Option<String>,
    /// SearXNG only: the base URL, e.g. `http://127.0.0.1:8088`.
    /// Rejected for `provider = "deepseek"`, whose endpoints are fixed.
    base_url: Option<String>,
    /// The credential for Exa/DeepSeek search, and for a DeepSeek fetch. With
    /// `provider = "searxng"` it is allowed only when
    /// `fetch_provider = "deepseek"`, where it belongs to the fetch.
    api_key_file: Option<PathBuf>,
    api_key_env: Option<String>,
}

/// The provider selected by `[web_search]` (`exa` when `provider` is unset).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebSearchProvider {
    /// Exa (the default): the credential comes from `web_search_key`.
    Exa,
    /// SearXNG: searches go to `{base_url}/search` with no credential.
    Searxng { base_url: String },
    /// DeepSeek: `tools/search` at the fixed `https://api.deepseek.com`
    /// endpoint; the credential comes from `web_search_key`.
    Deepseek,
}

/// The `web_fetch` backend selected by `[web_search] fetch_provider`, which
/// is independent of [`WebSearchProvider`]: a SearXNG search may pair with a
/// DeepSeek fetch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebFetchProvider {
    /// The default: this process GETs the URL, so it reaches whatever the
    /// process reaches (the same network as `bash`).
    Local,
    /// DeepSeek `tools/fetch` at the fixed endpoint; a credential is
    /// required, from the same `api_key_file` / `api_key_env` fields.
    Deepseek,
}

/// A provider's resolved endpoint plus credential, for the model-list proxy.
/// `api_key` is empty for an unauthenticated local provider (vLLM / Ollama /
/// llama.cpp), which is exactly when the request carries no Authorization
/// header.
#[derive(Clone, Debug)]
pub struct ProviderEndpoint {
    pub base_url: String,
    pub api_key: String,
}

#[derive(Clone, Debug, Deserialize)]
struct Provider {
    auth: Option<String>,
    base_url: Option<String>,
    api_key_file: Option<PathBuf>,
    api_key_env: Option<String>,
}

/// One configured provider with its resolved credential, as returned by
/// [`Config::provider_accounts`]. Read-only view for the account/quota
/// overview; it never exposes anything beyond what the config already holds.
#[derive(Clone, Debug)]
pub struct ProviderAccount {
    pub name: String,
    pub base_url: Option<String>,
    pub auth: Option<String>,
    pub api_key: String,
}

/// One `[models."<profile>"]` entry, from any of the four model sources
/// (global/project `config.toml [models]`, global/project `models.toml`).
/// Every field is optional: a `models.toml` `[defaults]` table may fill the
/// capability fields for the profiles its own file defines (see
/// [`crate::models_toml`]). Serialized back out by the web panel's
/// read-modify-write of a `models.toml`, so an unset field stays unset
/// instead of being written as `false`/`null`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning_effort: Option<String>,
    /// Force the OpenAI-compatible `thinking` switch (`thinking:
    /// {"type": "enabled"}`) on chat requests. DeepSeek V4's `max`
    /// reasoning effort needs the explicit switch (high enables thinking
    /// by default); most other providers ignore unknown top-level fields.
    /// Defaults to false; set `thinking = true` to enable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) thinking: Option<bool>,
    /// Maximum context window in tokens (e.g. 131072). When set, the agent
    /// auto-compacts when usage exceeds 80% of this value, and the TUI
    /// shows a percentage alongside the token count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) context_window: Option<u64>,
    /// Whether the model accepts image input. Defaults to true: user
    /// messages with attached images are sent to the model, including
    /// references already recorded in the session history. A text-only
    /// model must opt out explicitly with `vision = false`: image parts are
    /// then stripped from each outgoing request (the message text notes
    /// that the images were skipped) while the session history keeps the
    /// references, and an explicit `/image` attach is refused before
    /// anything is committed — the error is reported and the session stays
    /// alive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) vision: Option<bool>,
    /// DeepSeek Chat wire compatibility (default false). Solely for
    /// DeepSeek Chat profiles in thinking mode: when `thinking = true`,
    /// assistant turns that carry `tool_calls` echo their original
    /// `reasoning_content` back to the API on the next request (DeepSeek
    /// 400s without it), and content-less assistant turns wire as
    /// `content: ""` instead of absent/null. Other providers keep the
    /// default wire and are unaffected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) deepseek_compat: Option<bool>,
}

#[derive(Debug)]
pub struct ResolvedModel {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
    /// Force the OpenAI-compatible `thinking` switch (`thinking:
    /// {"type": "enabled"}`) on chat requests; DeepSeek V4 `max` needs it.
    pub thinking: bool,
    /// DeepSeek Chat wire compatibility (`deepseek_compat = true`):
    /// thinking-mode tool-call turns replay `reasoning_content` and
    /// content-less assistant turns wire as `content: ""`. False for every
    /// other provider.
    pub deepseek_compat: bool,
    pub auth: AuthMode,
    pub display: String,
    pub context_window: Option<u64>,
    pub vision: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMode {
    ApiKey,
    ChatGpt,
}

/// One profile as the read view reports it: the winning source, and that
/// source's fields.
#[derive(Clone, Debug, Serialize)]
pub struct ModelDefinition {
    pub profile: String,
    pub source: ModelSource,
    /// The profile's fields as TOML, so the panel renders exactly what the
    /// file says (with that file's `[defaults]` applied).
    pub fields: toml::Value,
}

/// The outcome of one workspace config load: the four source snapshots plus
/// the project `config.toml` observation the sandbox overlay is parsed from.
pub(crate) struct LoadedSources {
    pub sources: ConfigSources,
    pub project: ProjectSourceObservation,
}

/// Candidate `models.toml` content substituted for one or both files of a
/// load. Production always loads from disk; only the web panel's pre-write
/// validation passes an override.
#[derive(Clone, Copy, Default)]
pub(crate) struct ModelsOverrides<'a> {
    pub global: Option<&'a crate::models_toml::ModelsFile>,
    pub project: Option<&'a crate::models_toml::ModelsFile>,
}

#[derive(Debug)]
pub(crate) enum ProjectSourceObservation {
    Observed(toml::Value),
    Absent,
    Unavailable,
}

/// Load one `models.toml` into (parsed file, sanitized raw snapshot, file
/// signature); `None` when the file does not exist. An unreadable or
/// unparseable file is an error: a broken models file refuses startup exactly
/// like a broken `config.toml`, and a reload keeps the previous four sources.
fn load_models_file(
    path: &Path,
) -> anyhow::Result<
    Option<(
        crate::models_toml::ModelsFile,
        toml::Value,
        crate::models_toml::FileSignature,
    )>,
> {
    let snapshot = crate::models_toml::FileSnapshot::read(path)?;
    let Some(bytes) = snapshot.bytes.as_deref() else {
        return Ok(None);
    };
    let signature = snapshot
        .signature
        .ok_or_else(|| anyhow!("{} has no signature", path.display()))?;
    let source = std::str::from_utf8(bytes)
        .with_context(|| format!("{} is not valid UTF-8", path.display()))?;
    let file = crate::models_toml::ModelsFile::parse(source, path)?;
    let raw: toml::Value =
        toml::from_str(source).with_context(|| format!("cannot parse {}", path.display()))?;
    Ok(Some((file, raw, signature)))
}

/// Best-effort sanitized snapshot of one models file for the no-global-config
/// case (a file that is unreadable or unparseable is simply not observed).
fn observe_models_source_best_effort(path: &Path) -> Option<toml::Value> {
    let source = std::fs::read_to_string(path).ok()?;
    let value: toml::Value = toml::from_str(&source).ok()?;
    Some(sanitize_diagnostic_source(value))
}

/// A profile rendered back to TOML for the read view / diff snapshots.
fn profile_value(profile: &ModelProfile) -> toml::Value {
    toml::Value::try_from(profile).unwrap_or_else(|_| toml::Value::Table(toml::map::Map::new()))
}

/// The project `models.toml` path (may not exist yet).
pub fn project_models_path(workspace: &Path) -> PathBuf {
    workspace
        .join(".e-agent")
        .join(crate::models_toml::MODELS_FILE_NAME)
}

/// The global `models.toml` path: the directory of the WINNING global
/// `config.toml` ([`config_paths`] candidates, first existing one). With no
/// global `config.toml` at all there is no effective global config, so the
/// first candidate directory is used — the file is inert there and the path
/// still names the place the user expects.
pub fn global_models_path() -> Option<PathBuf> {
    let candidates = config_paths();
    for path in &candidates {
        if std::fs::symlink_metadata(path).is_ok() {
            return Some(path.with_file_name(crate::models_toml::MODELS_FILE_NAME));
        }
    }
    candidates
        .first()
        .map(|path| path.with_file_name(crate::models_toml::MODELS_FILE_NAME))
}

/// Every global `models.toml` candidate, one per [`config_paths`] directory
/// (they may not exist yet). The write-protection set uses all of them: a
/// `config.toml` appearing in another candidate directory makes that
/// directory's `models.toml` the effective one.
pub fn global_models_candidates() -> Vec<PathBuf> {
    config_paths()
        .into_iter()
        .map(|path| path.with_file_name(crate::models_toml::MODELS_FILE_NAME))
        .collect()
}

/// Both models files, as the write-protection sets want them (they may not
/// exist yet).
pub fn models_file_paths(workspace: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(global) = global_models_path() {
        paths.push(global);
    }
    paths.push(project_models_path(workspace));
    paths
}

fn observe_project_source_best_effort(workspace: &Path) -> ProjectSourceObservation {
    let path = workspace.join(".e-agent/config.toml");
    match std::fs::read_to_string(path) {
        Ok(source) => match toml::from_str(&source) {
            Ok(value) => ProjectSourceObservation::Observed(sanitize_diagnostic_source(value)),
            Err(_) => ProjectSourceObservation::Unavailable,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ProjectSourceObservation::Absent
        }
        Err(_) => ProjectSourceObservation::Unavailable,
    }
}

impl Config {
    /// Current desktop pet section. `None` means no desktop pet is rendered.
    pub fn pet(&self) -> Option<&PetConfig> {
        self.pet.as_ref()
    }

    pub fn load() -> anyhow::Result<Option<Self>> {
        Self::load_with_models(ModelsOverrides::default())
    }

    /// [`Config::load`] plus the global `models.toml` layer and its sanitized
    /// snapshot. `overrides` replaces one models file with candidate content
    /// (the web panel validates a candidate before writing it).
    fn load_with_models(overrides: ModelsOverrides<'_>) -> anyhow::Result<Option<Self>> {
        for path in config_paths() {
            // ONLY a confirmed absence (`NotFound`, i.e. no entry at all) may
            // read as "no global config" and try the next candidate. A
            // candidate that exists as something other than a regular file — a
            // directory, a device, or a symlink that dangles or resolves to a
            // directory — is an error: silently skipping it would clear the
            // effective config (and, through a reload, an enabled sandbox
            // policy).
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot inspect {}", path.display()));
                }
            };
            let resolved = if metadata.file_type().is_symlink() {
                match std::fs::metadata(&path) {
                    Ok(resolved) => resolved,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Err(anyhow!(
                            "config candidate {} is a dangling symlink",
                            path.display()
                        ));
                    }
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("cannot resolve {}", path.display()));
                    }
                }
            } else {
                metadata
            };
            if !resolved.is_file() {
                return Err(anyhow!(
                    "config candidate {} is not a regular file",
                    path.display()
                ));
            }
            let mut config = Self::from_path(&path)?;
            // Layer 2: the global models.toml lives next to the WINNING
            // global config.toml, so a relative `api_key_file` still resolves
            // against the global config directory (`Config::path`).
            let models_path = path.with_file_name(crate::models_toml::MODELS_FILE_NAME);
            let (file, snapshot, signature) = match overrides.global {
                Some(file) => (Some(file.clone()), None, None),
                None => match load_models_file(&models_path)? {
                    Some((file, snapshot, signature)) => {
                        (Some(file), Some(snapshot), Some(signature))
                    }
                    None => (None, None, None),
                },
            };
            if let Some(file) = &file {
                config.apply_models_file(ModelSource::GlobalModels, file);
            }
            if let Some(snapshot) = snapshot {
                config.diagnostic_models_global = Some(sanitize_diagnostic_source(snapshot));
            }
            config.models_signatures[0] = signature;
            return Ok(Some(config));
        }
        Ok(None)
    }

    /// Load the effective config for a workspace: the global config
    /// (`$XDG_CONFIG_HOME`/`~/.config/e-agent/config.toml`) with the
    /// project-level overrides from `<workspace>/.e-agent/config.toml`
    /// applied on top ([`Self::merged_with_project`]). Returns `None` when
    /// there is no global config — the project file is an override layer on
    /// top of the global config, not a standalone config.
    pub fn load_for_workspace(workspace: &Path) -> anyhow::Result<Option<Self>> {
        Ok(Self::load_for_workspace_with_sources(workspace)?.0)
    }

    /// Load the effective config and its four model/config source snapshots.
    /// One load produces all four or none: a reload swaps them together, and
    /// a source that fails to parse rejects the whole load (the previous four
    /// stay installed).
    pub(crate) fn load_for_workspace_with_sources(
        workspace: &Path,
    ) -> anyhow::Result<(Option<Self>, LoadedSources)> {
        Self::load_workspace(workspace, ModelsOverrides::default())
    }

    /// [`Config::load_for_workspace_with_sources`] with candidate content for
    /// one `models.toml` (the web panel's pre-write validation). The override
    /// never feeds the recorded file signatures: those always describe what is
    /// on disk.
    pub(crate) fn load_workspace(
        workspace: &Path,
        overrides: ModelsOverrides<'_>,
    ) -> anyhow::Result<(Option<Self>, LoadedSources)> {
        match Self::load_with_models(overrides)? {
            Some(config) => {
                let merged = config.merged_with_project_models(workspace, overrides.project)?;
                let observation = if merged.diagnostic_project.is_some() {
                    ProjectSourceObservation::Observed(
                        merged.diagnostic_project.clone().expect("checked above"),
                    )
                } else {
                    ProjectSourceObservation::Absent
                };
                let sources = merged.sources();
                Ok((
                    Some(merged),
                    LoadedSources {
                        sources,
                        project: observation,
                    },
                ))
            }
            None => {
                // No global config: the project files are not a standalone
                // configuration, so nothing is effective — but their sanitized
                // snapshots are still observed so a reload diff can explain
                // an edit that changed nothing.
                let project = observe_project_source_best_effort(workspace);
                let sources = ConfigSources {
                    project_config: match &project {
                        ProjectSourceObservation::Observed(value) => Some(value.clone()),
                        ProjectSourceObservation::Absent
                        | ProjectSourceObservation::Unavailable => None,
                    },
                    project_models: observe_models_source_best_effort(&project_models_path(
                        workspace,
                    )),
                    ..ConfigSources::default()
                };
                Ok((None, LoadedSources { sources, project }))
            }
        }
    }

    /// Overlay the project-level overrides from
    /// `<workspace>/.e-agent/config.toml` over this (global) config and
    /// return the effective config for the workspace. When the project
    /// file is absent the global config is returned unchanged.
    ///
    /// Merged sections:
    /// - `default`: scalar override — a project `default` replaces the
    ///   global default profile; no project `default` keeps the global one.
    /// - `[models."<name>"]`: merged **by model name** — a project model
    ///   replaces the same-named global model; models the project does not
    ///   define keep their global definitions. An absent or empty `[models]`
    ///   table keeps every global model.
    /// - `[mcp."<name>"]`: merged **by server name**, same as `[models]` —
    ///   a project server replaces the same-named global server; servers
    ///   the project does not define keep their global definitions. A
    ///   global server with `enabled = false` is a kill switch: a
    ///   same-named project server does NOT re-enable it — the disabled
    ///   global entry is kept, because project MCP servers spawn commands
    ///   and the global `enabled = false` is the trust boundary against
    ///   untrusted project files.
    /// - `[roles]`: merged per key — a project role replaces the same-named
    ///   global role; other roles survive.
    /// - `[tui]`: replaced **wholesale** — a project `[tui]` section
    ///   replaces the global section entirely; fields the project omits
    ///   fall back to the built-in defaults, not the global values. No
    ///   project `[tui]` keeps the global section.
    /// - `[pet]`: replaced **wholesale**, matching `[tui]`; omitted fields
    ///   use the built-in sprite defaults, while an absent project section
    ///   keeps the global pet section.
    /// - `[ref_abbr]`: merged **by name**, like `[models]` — a project
    ///   abbreviation replaces the same-named global one (and its repository
    ///   is re-validated against the merged table), abbreviations the project
    ///   does not define keep their global values.
    ///
    /// `[sandbox]`, `[background]` and `[bash]` are not merged here: they
    /// keep their workspace-aware resolvers (`resolve_sandbox`,
    /// `resolve_background_timeout`, `resolve_bash_timeout`), which read
    /// the project file themselves and apply per-key overrides. The
    /// remaining sections (`providers`, `web_search`, `session`) stay
    /// global-only — a project file that carries them is accepted for
    /// compatibility but the sections are ignored. `[acp]` is global-only
    /// too, but is NOT white-listed: it names a program to spawn, so a
    /// project `[acp]` fails `deny_unknown_fields` instead of being
    /// silently dropped.
    ///
    /// The project file is parsed with `deny_unknown_fields` (see
    /// [`ProjectConfig`]): an unknown section is a parse error, refusing
    /// startup rather than being silently dropped.
    ///
    /// The merged config keeps the global config's file path, so relative
    /// `api_key_file` paths keep resolving against the global config
    /// directory.
    pub fn merged_with_project(&self, workspace: &Path) -> anyhow::Result<Self> {
        self.merged_with_project_models(workspace, None)
    }

    /// [`Config::merged_with_project`] with candidate content for the project
    /// `models.toml` (the web panel's pre-write validation): the override is
    /// layered in place of the file on disk, which itself is not re-read.
    pub(crate) fn merged_with_project_models(
        &self,
        workspace: &Path,
        project_models: Option<&crate::models_toml::ModelsFile>,
    ) -> anyhow::Result<Self> {
        let mut merged = self.clone();
        // Every profile that came with this config came from a
        // `config.toml [models]` table (the global one; the project one is
        // layered below), so that is its source unless a models.toml wins.
        merged.seed_model_sources(ModelSource::GlobalConfig);
        let project = project_config(workspace)?;
        let Some(project) = project else {
            merged.diagnostic_project = None;
            return merged.apply_project_models_file(workspace, project_models);
        };
        merged.diagnostic_project = project.diagnostic_source;
        if let Some(default) = project.default {
            merged.default = Some(default);
        }
        if let Some(models) = project.models {
            merged.apply_models_layer(ModelSource::ProjectConfig, models);
        }
        if let Some(project_mcp) = project.mcp {
            for (name, server) in project_mcp {
                // Global `enabled = false` is a kill switch: a same-named
                // project server must not re-enable a server the user
                // disabled globally (project MCP servers spawn commands, so
                // this is the trust boundary against untrusted project
                // files). Otherwise the project server replaces the
                // same-named global one, and new names are added.
                let globally_disabled = merged
                    .mcp
                    .get(&name)
                    .is_some_and(|existing| !existing.enabled);
                if !globally_disabled {
                    merged.mcp.insert(name, server);
                }
            }
        }
        if let Some(roles) = project.roles {
            merged.roles.extend(roles);
        }
        if let Some(tui) = project.tui {
            merged.tui = Some(tui);
        }
        if let Some(pet) = project.pet {
            merged.pet = Some(pet);
        }
        if let Some(abbr) = project.ref_abbr {
            merged
                .ref_abbr
                .get_or_insert_with(HashMap::new)
                .extend(abbr);
            // Validate the MERGED table: a project name that duplicates a
            // global repository (or a bad project value) must fail here, not
            // on the first chip that tries to render it.
            merged.ref_abbr()?;
        }
        merged.apply_project_models_file(workspace, project_models)
    }

    /// The validated `[ref_abbr]` map. Validation happens on load (see
    /// [`Config::from_path`]) so a bad key or a non-root value refuses
    /// startup — this re-runs it for callers that only hold an in-memory
    /// config, and never caches: a hot reload swaps the whole config.
    pub fn ref_abbr(&self) -> anyhow::Result<RefAbbr> {
        match &self.ref_abbr {
            Some(raw) => RefAbbr::parse(raw),
            None => Ok(RefAbbr::default()),
        }
    }

    /// Layer 4: the project `models.toml`, from `candidate` when the caller is
    /// validating an edit or from disk otherwise, and record its snapshot and
    /// file signature.
    fn apply_project_models_file(
        mut self,
        workspace: &Path,
        candidate: Option<&crate::models_toml::ModelsFile>,
    ) -> anyhow::Result<Self> {
        let path = workspace
            .join(".e-agent")
            .join(crate::models_toml::MODELS_FILE_NAME);
        let (file, snapshot, signature) = match candidate {
            Some(file) => (Some(file.clone()), None, None),
            None => match load_models_file(&path)? {
                Some((file, snapshot, signature)) => (Some(file), Some(snapshot), Some(signature)),
                None => (None, None, None),
            },
        };
        if let Some(file) = &file {
            self.apply_models_file(ModelSource::ProjectModels, file);
        }
        if let Some(snapshot) = snapshot {
            self.diagnostic_models_project = Some(sanitize_diagnostic_source(snapshot));
        }
        self.models_signatures[1] = signature;
        Ok(self)
    }

    /// Mark every profile of this config as coming from `source`, unless a
    /// higher model layer already claimed it.
    fn seed_model_sources(&mut self, source: ModelSource) {
        for name in self.models.keys() {
            self.model_sources.entry(name.clone()).or_insert(source);
        }
    }

    /// Override whole entries by name: `layer` replaces the same-named
    /// profiles and adds the new ones. A profile the layer does not define
    /// keeps its lower-layer definition (nothing is borrowed field by field).
    fn apply_models_layer(
        &mut self,
        source: ModelSource,
        layer: impl IntoIterator<Item = (String, ModelProfile)>,
    ) {
        for (name, profile) in layer {
            self.model_sources.insert(name.clone(), source);
            self.model_fields
                .insert(name.clone(), profile_value(&profile));
            self.models.insert(name, profile);
        }
    }

    /// Layer one parsed `models.toml`: its own `[defaults]` fill only the
    /// profiles that file defines, then every entry overrides by name.
    fn apply_models_file(&mut self, source: ModelSource, file: &crate::models_toml::ModelsFile) {
        self.apply_models_layer(source, file.filled_layer());
        if let Some(slot) = source.slot() {
            self.model_defaults[slot] = file.defaults_value();
        }
    }

    /// The four source snapshots of this config (see [`ConfigSources`]).
    pub(crate) fn sources(&self) -> ConfigSources {
        ConfigSources {
            global_config: self.diagnostic_global.clone(),
            global_models: self.diagnostic_models_global.clone(),
            project_config: self.diagnostic_project.clone(),
            project_models: self.diagnostic_models_project.clone(),
        }
    }

    /// One row per known profile: its winning source and its fields as the
    /// runtime sees them (its own file's `[defaults]` applied). Feeds
    /// `GET /api/models/definitions`.
    pub fn model_definitions(&self) -> Vec<ModelDefinition> {
        let mut names: Vec<&String> = self.models.keys().collect();
        names.sort();
        names
            .into_iter()
            .map(|name| ModelDefinition {
                profile: name.clone(),
                source: self
                    .model_sources
                    .get(name)
                    .copied()
                    .unwrap_or(ModelSource::GlobalConfig),
                fields: self
                    .model_fields
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| profile_value(&self.models[name])),
            })
            .collect()
    }

    /// The two `[defaults]` tables as written (global, project).
    pub fn model_defaults(&self) -> [Option<toml::Value>; 2] {
        self.model_defaults.clone()
    }

    /// The `models.toml` signature this config was loaded from, per scope.
    pub fn models_signature(
        &self,
        source: ModelSource,
    ) -> Option<crate::models_toml::FileSignature> {
        source.slot().and_then(|slot| self.models_signatures[slot])
    }

    fn from_path(path: &Path) -> anyhow::Result<Self> {
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config file {}", path.display()))?;
        let mut config: Self = toml::from_str(&source)
            .with_context(|| format!("cannot parse config file {}", path.display()))?;
        let diagnostic: toml::Value = toml::from_str(&source)
            .with_context(|| format!("cannot parse config diagnostics {}", path.display()))?;
        config.path = path.to_path_buf();
        config.diagnostic_global = Some(sanitize_diagnostic_source(diagnostic));
        // `[ref_abbr]` is validated HERE, not at first use: an unusable name
        // or a value that is not a repository root refuses startup with the
        // key named, instead of surfacing later as a chip that renders
        // wrongly or a `ref` that cannot be read.
        config
            .ref_abbr()
            .with_context(|| format!("cannot use [ref_abbr] in {}", path.display()))?;
        Ok(config)
    }

    pub fn resolve(&self, requested_profile: Option<&str>) -> anyhow::Result<ResolvedModel> {
        let profile = requested_profile
            .or(self.default.as_deref())
            .or_else(|| self.roles.get("main").map(String::as_str))
            .ok_or_else(|| {
                anyhow!("config requires `default`, `[roles] main`, or --profile PROFILE")
            })?;
        self.resolve_profile(profile)
    }

    /// Resolve the profile routed to a built-in role. Returns None when the
    /// role is not routed (callers then fall back to the main profile).
    pub fn resolve_role(&self, role: &str) -> anyhow::Result<Option<ResolvedModel>> {
        match self.roles.get(role) {
            Some(profile) => Ok(Some(self.resolve_profile(profile)?)),
            None => Ok(None),
        }
    }

    /// Resolve every routed role to its model (role name -> resolved model).
    pub fn resolve_roles(&self) -> anyhow::Result<HashMap<String, ResolvedModel>> {
        let mut resolved = HashMap::new();
        for role in self.roles.keys() {
            if let Some(model) = self.resolve_role(role)? {
                resolved.insert(role.clone(), model);
            }
        }
        Ok(resolved)
    }

    /// Log once, at startup, that a `config.toml [models]` table is the
    /// deprecated home of model profiles. Only emitted when such a table
    /// actually defines a profile (an empty one is not worth a line), and
    /// never on a reload: the migration hint is a startup-time nudge.
    pub fn warn_deprecated_models_section(&self) {
        let mut layers = Vec::new();
        if self
            .model_sources
            .values()
            .any(|source| *source == ModelSource::GlobalConfig)
        {
            layers.push("global config.toml");
        }
        if self
            .model_sources
            .values()
            .any(|source| *source == ModelSource::ProjectConfig)
        {
            layers.push("project config.toml");
        }
        if !layers.is_empty() {
            tracing::info!(
                "e-agent: [models] in {} is deprecated; move these model profiles to models.toml ({} or {}) — config.toml [models] still works and participates in the four-source precedence",
                layers.join(" and "),
                global_models_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "~/.config/e-agent/models.toml".to_owned()),
                "<workspace>/.e-agent/models.toml",
            );
        }
    }

    /// The profile names a `default` / `[roles]` entry routes to, with where
    /// they are referenced. Deleting one of these through the API is refused
    /// even when a lower layer defines the same name: the fallback profile's
    /// wire model / vision may differ, so the deletion would silently change
    /// what runs.
    pub fn profile_references(&self, profile: &str) -> Vec<String> {
        let mut references = Vec::new();
        if self.default.as_deref() == Some(profile) {
            references.push("default".to_owned());
        }
        let mut roles: Vec<&String> = self.roles.keys().collect();
        roles.sort();
        for role in roles {
            if self.roles.get(role).map(String::as_str) == Some(profile) {
                references.push(format!("roles.{role}"));
            }
        }
        references
    }

    /// Every switchable model profile name: `[models]` keys plus `[roles]`
    /// values (roles route to profiles, so they are switchable too),
    /// deduplicated and sorted for a stable display. Feeds the web `/model`
    /// autocomplete (`GET /api/models`).
    pub fn model_profiles(&self) -> Vec<String> {
        let mut profiles: Vec<String> = self.models.keys().cloned().collect();
        for role_profile in self.roles.values() {
            if !profiles.iter().any(|p| p == role_profile) {
                profiles.push(role_profile.clone());
            }
        }
        profiles.sort();
        profiles
    }

    /// Configured providers with their resolved credentials, sorted by
    /// provider name so callers get a stable order. A credential that cannot
    /// be resolved (both `api_key_file` and `api_key_env` set, unreadable key
    /// file, unset or empty env variable) leaves `api_key` empty rather than
    /// dropping the provider: the account overview then reports an explicit
    /// credential error card instead of silently hiding a configured provider.
    /// A provider with `auth = "chatgpt"` is also kept with an empty
    /// `api_key`; it queries through the ChatGPT credentials instead.
    pub fn provider_accounts(&self) -> Vec<ProviderAccount> {
        let mut names: Vec<&String> = self.providers.keys().collect();
        names.sort();
        names
            .into_iter()
            .map(|name| {
                let provider = &self.providers[name];
                let api_key = match (&provider.api_key_file, &provider.api_key_env) {
                    (Some(file), None) => self.read_key_file(name, file).unwrap_or_default(),
                    (None, Some(variable)) => std::env::var(variable)
                        .map(|value| value.trim().to_owned())
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                ProviderAccount {
                    name: name.clone(),
                    base_url: provider.base_url.clone(),
                    auth: provider.auth.clone(),
                    api_key,
                }
            })
            .collect()
    }

    /// The provider selected by `[web_search]`, or None when the section is
    /// absent; `exa` is the default when `provider` is unset. Validated
    /// without resolving credentials: `provider = "searxng"` requires
    /// `base_url` and forbids `api_key_file` / `api_key_env` unless
    /// `fetch_provider = "deepseek"` needs the credential, `provider =
    /// "deepseek"` forbids `base_url` (its endpoints are fixed), and any
    /// other provider value (for either field) is a config error.
    /// Credentials come from [`Self::web_search_key`].
    pub fn web_search_provider(&self) -> anyhow::Result<Option<WebSearchProvider>> {
        let Some(web_search) = &self.web_search else {
            return Ok(None);
        };
        // Validated here too, so a bad `fetch_provider` cannot slip through
        // a caller that only asks about the search backend.
        let fetch = self.web_fetch_provider()?;
        match web_search.provider.as_deref() {
            None | Some("exa") => Ok(Some(WebSearchProvider::Exa)),
            Some("searxng") => {
                // A SearXNG search carries no credential; the fields are
                // allowed only when they belong to a DeepSeek fetch.
                if fetch != Some(WebFetchProvider::Deepseek)
                    && (web_search.api_key_file.is_some() || web_search.api_key_env.is_some())
                {
                    bail!(
                        "[web_search] provider `searxng` must not set `api_key_file` or `api_key_env`"
                    );
                }
                let base_url = web_search
                    .base_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|base_url| !base_url.is_empty())
                    .ok_or_else(|| {
                        anyhow!("[web_search] provider `searxng` requires `base_url`")
                    })?;
                Ok(Some(WebSearchProvider::Searxng {
                    base_url: base_url.to_owned(),
                }))
            }
            Some("deepseek") => {
                if web_search
                    .base_url
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|base_url| !base_url.is_empty())
                {
                    bail!(
                        "[web_search] provider `deepseek` must not set `base_url` (the DeepSeek Search/Fetch endpoints are fixed at https://api.deepseek.com)"
                    );
                }
                Ok(Some(WebSearchProvider::Deepseek))
            }
            Some(provider) => bail!(
                "[web_search] provider `{provider}` is not supported (expected `exa`, `searxng` or `deepseek`)"
            ),
        }
    }

    /// The `web_fetch` backend selected by `[web_search] fetch_provider`, or
    /// None when the section is absent. `local` is the default when the field
    /// is unset: this process fetches the URL, so the tool has the same
    /// network reach as `bash`. `deepseek` keeps the remote `tools/fetch` and
    /// is the only reason a `provider = "searxng"` section may carry
    /// `api_key_file` / `api_key_env`. Any other value is a config error.
    pub fn web_fetch_provider(&self) -> anyhow::Result<Option<WebFetchProvider>> {
        let Some(web_search) = &self.web_search else {
            return Ok(None);
        };
        match web_search.fetch_provider.as_deref().map(str::trim) {
            None | Some("") | Some("local") => Ok(Some(WebFetchProvider::Local)),
            Some("deepseek") => Ok(Some(WebFetchProvider::Deepseek)),
            Some(fetch_provider) => bail!(
                "[web_search] `fetch_provider` `{fetch_provider}` is not supported (expected `local` or `deepseek`)"
            ),
        }
    }

    /// The credential from `[web_search]`: the search key for the Exa and
    /// DeepSeek providers, and the fetch key when `fetch_provider =
    /// "deepseek"` (the only case where `provider = "searxng"` may carry
    /// one). None when the section is absent or needs no credential, i.e. a
    /// SearXNG search with a local fetch. Process env `EXA_API_KEY` always
    /// wins over this for Exa (callers check it first). Exactly one of
    /// `api_key_file` / `api_key_env` must be set whenever it is needed.
    pub fn web_search_key(&self) -> anyhow::Result<Option<String>> {
        match self.web_search_provider()? {
            // SearXNG carries no credential for the search itself; the
            // fields are resolved only when a DeepSeek fetch needs them.
            Some(WebSearchProvider::Searxng { .. }) => {
                if self.web_fetch_provider()? != Some(WebFetchProvider::Deepseek) {
                    return Ok(None);
                }
            }
            // An absent section has nothing to resolve.
            None => return Ok(None),
            Some(WebSearchProvider::Exa) | Some(WebSearchProvider::Deepseek) => {}
        }
        let Some(web_search) = &self.web_search else {
            return Ok(None);
        };
        let key = match (&web_search.api_key_file, &web_search.api_key_env) {
            (Some(_), Some(_)) => {
                bail!("[web_search] must set exactly one of `api_key_file` or `api_key_env`")
            }
            (None, None) => {
                bail!("[web_search] requires exactly one of `api_key_file` or `api_key_env`")
            }
            (Some(file), None) => match self.read_key_file("web_search", file) {
                // Web search is optional: a missing or unreadable key file
                // disables the tool instead of failing startup (unlike
                // provider credentials, which are required).
                Ok(key) => key,
                Err(_) => return Ok(None),
            },
            (None, Some(variable)) => std::env::var(variable)
                .with_context(|| format!("api_key_env `{variable}` for [web_search] is not set"))?
                .trim()
                .to_owned(),
        };
        if key.is_empty() {
            bail!("credential for [web_search] is empty");
        }
        Ok(Some(key))
    }

    /// The resolved `[acp]` settings, or None when the section is absent —
    /// the `acp_prompt` tool is then not registered at all (opt-in, exactly
    /// like a `[web_search]` without a usable credential). A blank `binary`
    /// or `model` falls back to the default / "leave the agent's model
    /// alone"; an explicit `args = []` is honored as "no arguments", and an
    /// explicit `allow_kinds = []` as "deny every tool kind".
    pub fn acp(&self) -> Option<AcpConfig> {
        let acp = self.acp.as_ref()?;
        let binary = acp
            .binary
            .as_deref()
            .map(|binary| binary.to_string_lossy().trim().to_owned())
            .filter(|binary| !binary.is_empty())
            .unwrap_or_else(|| DEFAULT_ACP_BINARY.to_owned());
        let args = acp.args.clone().unwrap_or_else(|| {
            DEFAULT_ACP_ARGS
                .iter()
                .map(|arg| (*arg).to_owned())
                .collect()
        });
        let model = acp
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned);
        // Kinds are matched verbatim against the agent's `toolCall.kind`, so
        // they are normalized once here (`"Read"` == `"read"`); an explicit
        // empty list stays empty (deny everything).
        let allow_kinds = acp.allow_kinds.clone().unwrap_or_else(|| {
            DEFAULT_ACP_ALLOW_KINDS
                .iter()
                .map(|kind| (*kind).to_owned())
                .collect()
        });
        let allow_kinds = allow_kinds
            .iter()
            .map(|kind| kind.trim().to_ascii_lowercase())
            .filter(|kind| !kind.is_empty())
            .collect();
        Some(AcpConfig {
            binary,
            args,
            model,
            allow_kinds,
            danger: acp.danger,
        })
    }

    /// Resolve the shared bash/file path policy for a workspace.
    pub fn sandbox(&self, workspace: &Path) -> anyhow::Result<Sandbox> {
        resolve_sandbox(Some(self), workspace)
    }

    pub fn code_mode_enabled(&self) -> bool {
        self.code_mode.as_ref().is_some_and(|c| c.enabled)
    }
    /// The session backend from `[session] backend`, defaulting to Sqlite
    /// (`<workspace>/.e-agent/sessions.db`).
    pub fn session_backend(&self) -> SessionBackend {
        match &self.session {
            Some(session) => session.backend.clone(),
            None => SessionBackend::default(),
        }
    }

    /// The TUI submit/newline key mapping from `[tui]`. An absent section
    /// (or field) falls back to the defaults: submit=Enter, newline=Alt+Enter.
    /// Unsupported key strings and submit == newline are configuration
    /// errors — startup refuses rather than silently falling back.
    pub fn tui_keys(&self) -> anyhow::Result<InputKeys> {
        let Some(tui) = &self.tui else {
            return Ok(InputKeys::default());
        };
        let submit = tui.submit.as_deref().unwrap_or("enter");
        let newline = tui.newline.as_deref().unwrap_or("alt+enter");
        let submit_modifiers = parse_enter_key(submit).ok_or_else(|| {
            anyhow!(
                "[tui] submit = \"{submit}\" is not a supported key; expected one of: {SUPPORTED_ENTER_KEYS}"
            )
        })?;
        let newline_modifiers = parse_enter_key(newline).ok_or_else(|| {
            anyhow!(
                "[tui] newline = \"{newline}\" is not a supported key; expected one of: {SUPPORTED_ENTER_KEYS}"
            )
        })?;
        if submit_modifiers == newline_modifiers {
            bail!(
                "[tui] submit and newline must be different keys; both are configured as \"{submit}\""
            );
        }
        Ok(InputKeys {
            submit_modifiers,
            newline_modifiers,
        })
    }

    /// Resolve a single named profile (`provider/model`) to its wire
    /// settings. Public so runtime model switches (web/TUI `/model`) reuse
    /// the exact same resolution the startup path uses.
    pub fn resolve_profile(&self, profile: &str) -> anyhow::Result<ResolvedModel> {
        let provider_name = profile
            .split_once('/')
            .map(|(provider, _)| provider)
            .filter(|provider| !provider.is_empty())
            .ok_or_else(|| anyhow!("profile `{profile}` must be named provider/model"))?;
        let model_profile = self
            .models
            .get(profile)
            .ok_or_else(|| anyhow!("model profile `{profile}` is not defined"))?;
        let model = model_profile
            .model
            .as_deref()
            .filter(|model| !model.is_empty())
            .ok_or_else(|| anyhow!("model profile `{profile}` requires `model`"))?
            .to_owned();
        let reasoning_effort = model_profile.reasoning_effort.clone();
        let thinking = model_profile.thinking.unwrap_or(false);
        let provider = self.providers.get(provider_name).ok_or_else(|| {
            anyhow!("provider `{provider_name}` for profile `{profile}` is not defined")
        })?;
        if let Some(auth) = provider.auth.as_deref() {
            if auth != "chatgpt" {
                bail!("provider `{provider_name}` has unsupported auth `{auth}`");
            }
            if provider.base_url.is_some()
                || provider.api_key_file.is_some()
                || provider.api_key_env.is_some()
            {
                bail!(
                    "provider `{provider_name}` with auth = `chatgpt` cannot set `base_url`, `api_key_file`, or `api_key_env`"
                );
            }
            return Ok(ResolvedModel {
                base_url: String::new(),
                api_key: String::new(),
                model,
                reasoning_effort,
                thinking,
                deepseek_compat: model_profile.deepseek_compat.unwrap_or(false),
                auth: AuthMode::ChatGpt,
                display: profile.to_owned(),
                context_window: model_profile.context_window,
                vision: model_profile.vision.unwrap_or(true),
            });
        }
        let base_url = provider
            .base_url
            .as_deref()
            .filter(|url| !url.is_empty())
            .ok_or_else(|| anyhow!("provider `{provider_name}` requires `base_url`"))?
            .to_owned();
        // Neither key field means an unauthenticated local provider (vLLM,
        // Ollama, llama.cpp): the key stays empty and the chat wire omits the
        // Authorization header. A configured-but-empty credential is still an
        // error.
        let configured = provider.api_key_file.is_some() || provider.api_key_env.is_some();
        let api_key = match (&provider.api_key_file, &provider.api_key_env) {
            (Some(_), Some(_)) => bail!(
                "provider `{provider_name}` must set exactly one of `api_key_file` or `api_key_env`"
            ),
            (None, None) => String::new(),
            (Some(file), None) => self.read_key_file(provider_name, file)?,
            (None, Some(variable)) => std::env::var(variable)
                .with_context(|| {
                    format!("api_key_env `{variable}` for provider `{provider_name}` is not set")
                })?
                .trim()
                .to_owned(),
        };
        if configured && api_key.is_empty() {
            bail!("credential for provider `{provider_name}` is empty");
        }
        Ok(ResolvedModel {
            base_url,
            api_key,
            model,
            reasoning_effort,
            thinking,
            deepseek_compat: model_profile.deepseek_compat.unwrap_or(false),
            auth: AuthMode::ApiKey,
            display: profile.to_owned(),
            context_window: model_profile.context_window,
            vision: model_profile.vision.unwrap_or(true),
        })
    }

    /// Resolve a provider's endpoint and credential for
    /// `GET /api/providers/{name}/models`, with EXACTLY the rules
    /// [`Config::resolve_profile`] applies: both key fields set is an error, an
    /// unreadable `api_key_file` is an error (never a silent fall-through to an
    /// anonymous request), an unset `api_key_env` is an error, and a provider
    /// with NO key field is a local/unauthenticated endpoint whose key stays
    /// empty. `auth = "chatgpt"` providers have no `/models` endpoint here and
    /// are rejected by the caller.
    pub fn provider_endpoint(&self, provider_name: &str) -> anyhow::Result<ProviderEndpoint> {
        let provider = self
            .providers
            .get(provider_name)
            .ok_or_else(|| anyhow!("provider `{provider_name}` is not defined"))?;
        if let Some(auth) = provider.auth.as_deref() {
            bail!("provider `{provider_name}` uses auth = `{auth}`, which has no models listing");
        }
        let base_url = provider
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| anyhow!("provider `{provider_name}` requires `base_url`"))?
            .to_owned();
        let configured = provider.api_key_file.is_some() || provider.api_key_env.is_some();
        let api_key = match (&provider.api_key_file, &provider.api_key_env) {
            (Some(_), Some(_)) => bail!(
                "provider `{provider_name}` must set exactly one of `api_key_file` or `api_key_env`"
            ),
            (None, None) => String::new(),
            (Some(file), None) => self.read_key_file(provider_name, file)?,
            (None, Some(variable)) => std::env::var(variable).with_context(|| {
                format!("api_key_env `{variable}` for provider `{provider_name}` is not set")
            })?,
        };
        let api_key = api_key.trim().to_owned();
        if configured && api_key.is_empty() {
            bail!("credential for provider `{provider_name}` is empty");
        }
        Ok(ProviderEndpoint { base_url, api_key })
    }

    fn read_key_file(&self, provider_name: &str, file: &Path) -> anyhow::Result<String> {
        let path = if file.is_absolute() {
            file.to_path_buf()
        } else {
            self.path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(file)
        };
        let key = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "cannot read api_key_file for provider `{provider_name}` at {}",
                path.display()
            )
        })?;
        Ok(key.trim().to_owned())
    }
}

/// The user-level config directory (`$XDG_CONFIG_HOME/e-agent` or
/// `~/.config/e-agent`), without requiring a `config.toml` to exist. Used by
/// roles.rs to locate the global agents directory.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join("e-agent"));
    }
    crate::home_dir().map(|home| home.join(".config/e-agent"))
}

// `gpu` is deliberately absent (global-config-only): a project `[sandbox]
// gpu = true` is a parse error here.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectSandbox {
    /// Per-key scalar overrides: a project key replaces the global key;
    /// absent project keys keep the global value. Paths below keep the
    /// narrowing merge (project subpaths of global roots replace them).
    enabled: Option<bool>,
    pub(crate) network: Option<bool>,
    workspace_writable: Option<bool>,
    writable_paths: Option<Vec<String>>,
    readable_paths: Option<Vec<String>>,
}

/// Resolve global roots and the optional project selection, merged with
/// narrowing semantics: project roots that are strict subpaths of a global
/// root replace that global root (least privilege), while unrelated project
/// roots accumulate alongside the global ones. Missing global roots are
/// ignored for compatibility; all returned paths are canonical. The
/// project `[sandbox]` scalars (`enabled`, `network`, `workspace_writable`)
/// override the global keys per-key; absent project keys keep the global
/// values. In addition, every configured root is surfaced as a
/// (canonical source, configured dest) pair in `readable_mounts` /
/// `writable_mounts` so a configured alias (e.g. a `~/.cargo` symlink onto a
/// canonical writable root) stays visible inside the sandbox at the
/// configured location even when the readable root itself is shadowed by a
/// writable root during normalization. Two configured aliases of the same
/// canonical source with different destinations are BOTH preserved as
/// separate mount entries (dedup only collapses identical source+dest
/// pairs); the canonical authority path vectors still deduplicate by source,
/// so aliases never multiply authority. After the merge/narrowing, the
/// configured mounts are filtered by the final canonical roots: a stale
/// mount whose source is no longer inside any final writable root (a
/// narrowed-away global writable parent) is dropped so bash cannot regain
/// the removed authority, while unrelated global mounts and independent RO
/// alias mounts whose source lies inside a final writable root survive.
pub fn resolve_sandbox(config: Option<&Config>, workspace: &Path) -> anyhow::Result<Sandbox> {
    resolve_sandbox_with_project(config, workspace, project_sandbox(workspace)?.as_ref())
}

/// [`resolve_sandbox`] against an ALREADY OBSERVED project `[sandbox]` overlay
/// instead of reopening `<workspace>/.e-agent/config.toml`: the caller installs
/// a policy from exactly the project revision it loaded (startup and config
/// reload pass the table parsed out of their own observation). `project` is
/// `None` when the project file was absent.
pub(crate) fn resolve_sandbox_with_project(
    config: Option<&Config>,
    workspace: &Path,
    project: Option<&ProjectSandbox>,
) -> anyhow::Result<Sandbox> {
    let mut result = config.and_then(|c| c.sandbox.clone()).unwrap_or_default();
    // Collect configured (canonical source, configured dest) mount pairs
    // from the RAW canonical_roots output, before merge/normalize narrowing.
    // normalize_roots drops a readable root shadowed by a writable root, but
    // the configured alias (e.g. `~/.cargo` symlinked onto a canonical
    // writable root) must still appear inside the sandbox at its configured
    // location — that is exactly the scenario this feature fixes.
    let global_writable = canonical_roots(&result.writable_paths, workspace, true)?;
    let global_readable = canonical_roots(&result.readable_paths, workspace, true)?;
    let mut readable_mounts: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut writable_mounts: Vec<(PathBuf, PathBuf)> = Vec::new();
    writable_mounts.extend(global_writable.iter().cloned());
    readable_mounts.extend(global_readable.iter().cloned());

    let local = project;
    if let Some(local) = &local {
        if let Some(enabled) = local.enabled {
            result.enabled = enabled;
        }
        if let Some(network) = local.network {
            result.network = network;
        }
        if let Some(workspace_writable) = local.workspace_writable {
            result.workspace_writable = workspace_writable;
        }
    }
    let selecting = local
        .as_ref()
        .is_some_and(|s| s.writable_paths.is_some() || s.readable_paths.is_some());
    let (writable, readable) = if selecting {
        let local = local.expect("selection has a sandbox");
        let local_writable = canonical_roots(
            local.writable_paths.as_deref().unwrap_or_default(),
            workspace,
            false,
        )?;
        let local_readable = canonical_roots(
            local.readable_paths.as_deref().unwrap_or_default(),
            workspace,
            false,
        )?;
        writable_mounts.extend(local_writable.iter().cloned());
        readable_mounts.extend(local_readable.iter().cloned());
        for (path, _) in &local_writable {
            if !global_writable
                .iter()
                .any(|(root, _)| path.starts_with(root))
            {
                bail!(
                    "project writable path {} is not within any globally authorized writable root; \
                     add this path or an ancestor to [sandbox].writable_paths in the user-level \
                     config, or remove/narrow the project-local writable_paths entry",
                    path.display()
                );
            }
        }
        for (path, _) in &local_readable {
            if !global_readable
                .iter()
                .chain(&global_writable)
                .any(|(root, _)| path.starts_with(root))
            {
                bail!(
                    "project readable path {} is not within any globally authorized readable or \
                     writable root; add this path or an ancestor to [sandbox].readable_paths in \
                     the user-level config (or to writable_paths if writes are intended), or \
                     remove/narrow the project-local readable_paths entry",
                    path.display()
                );
            }
        }
        (
            merge_roots(
                canonical_only(global_writable),
                canonical_only(local_writable),
            ),
            merge_roots(
                canonical_only(global_readable),
                canonical_only(local_readable),
            ),
        )
    } else {
        (
            canonical_only(global_writable),
            canonical_only(global_readable),
        )
    };
    let (writable, mut readable) = normalize_roots(writable, readable)?;

    // Linked-worktree support: when the workspace is a `git worktree`, its
    // `.git` is a pointer file (`gitdir: <main-repo>/.git/worktrees/<name>`).
    // The main repository (with its full object store and other branches)
    // lives OUTSIDE the workspace, so a subagent (oracle / fixer) running in
    // the worktree cannot read it — its reads and bash mounts only cover the
    // workspace. Bind the main repo read-only into the readable roots so
    // review/comparison against the main branch keeps working.
    if let Some(main_repo) = linked_worktree_main_repo(workspace)?
        && !writable.iter().any(|root| root == &main_repo)
        && !readable.iter().any(|root| root == &main_repo)
    {
        readable.push(main_repo.clone());
        // The main repo was never user-configured under an alias, so its
        // mount is the canonical self-mount (source == dest == canonical).
        readable_mounts.push((main_repo.clone(), main_repo));
    }

    // Filter the configured mounts by the FINAL canonical roots. The mounts
    // were collected from the RAW roots before merge/narrowing, so they
    // still carry narrowed-away global ancestors: a writable mount whose
    // source is no longer inside any final writable root is stale (e.g. a
    // global writable parent replaced by a project subpath) and is dropped,
    // so bash cannot regain the narrowed-away authority through the stale
    // bind. Unrelated global mounts keep their sources inside final roots
    // and survive; an independent RO alias mount whose source lies inside a
    // final writable root survives too (its dest differs from the writable
    // self-mount, so it stays an independent mount point).
    writable_mounts.retain(|(source, _)| {
        writable
            .iter()
            .any(|root| Path::new(source).starts_with(root))
    });
    readable_mounts.retain(|(source, _)| {
        readable
            .iter()
            .any(|root| Path::new(source).starts_with(root))
            || writable
                .iter()
                .any(|root| Path::new(source).starts_with(root))
    });

    result.writable_paths = utf8_roots(writable)?;
    result.readable_paths = utf8_roots(readable)?;
    // Deduplicate the configured mounts: identical (source, dest) pairs
    // collapse, and a readable dest shadowed by a writable mount at the same
    // dest is dropped (the writable bind wins at that mount point).
    let mut writable_mounts = utf8_mounts(writable_mounts)?;
    writable_mounts.sort();
    writable_mounts.dedup();
    let mut readable_mounts = utf8_mounts(readable_mounts)?;
    readable_mounts.sort();
    readable_mounts.dedup();
    readable_mounts.retain(|(_, dest)| !writable_mounts.iter().any(|(_, wdest)| wdest == dest));
    result.writable_mounts = writable_mounts;
    result.readable_mounts = readable_mounts;
    Ok(result)
}

/// Resolve the main repository of a linked worktree. When `workspace/.git`
/// is a regular file starting with `gitdir: `, it points at the main repo's
/// gitdir (e.g. `<main>/.git/worktrees/<name>`); the main repository root is
/// that path's grandparent's parent (strip `.git/worktrees/<name>`). Returns
/// `Ok(None)` for a normal repository (`.git` is a directory or absent).
fn linked_worktree_main_repo(workspace: &Path) -> anyhow::Result<Option<PathBuf>> {
    let git_path = workspace.join(".git");
    let metadata = match std::fs::metadata(&git_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot inspect {}", git_path.display()));
        }
    };
    if metadata.is_dir() {
        return Ok(None);
    }
    let pointer = std::fs::read_to_string(&git_path)
        .with_context(|| format!("cannot read {}", git_path.display()))?;
    let Some(target) = pointer.trim().strip_prefix("gitdir:") else {
        return Ok(None);
    };
    let target = PathBuf::from(target.trim());
    // Structural validation (HIGH-1): the pointer must be an absolute,
    // component-clean path of the shape <main>/.git/worktrees/<name>. A
    // malicious project archive could otherwise point gitdir: at ~/.ssh or
    // / and get that path auto-added as a read-only external root.
    if !target.is_absolute()
        || target
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Ok(None);
    }
    // <main>/.git/worktrees/<name>  →  main repo root = <main>
    let Some(git_dir) = target.parent().and_then(|p| p.parent()) else {
        return Ok(None);
    };
    let Some(main_repo) = git_dir.parent() else {
        return Ok(None);
    };
    // Reject the filesystem root and require <main>/.git to be a real
    // directory (the gitdir of the main repository).
    if main_repo.as_os_str().is_empty() || main_repo == Path::new("/") {
        return Ok(None);
    }
    if !git_dir.is_dir() {
        return Ok(None);
    }
    let main_repo = main_repo.to_path_buf();
    // Canonicalize to defeat symlink tricks and normalize the root (the
    // Windows `\\?\` verbatim prefix is stripped so the result compares
    // equal to the roots produced by `canonical_roots`).
    match crate::canonicalize_path(&main_repo) {
        Ok(canonical) if canonical.is_dir() => Ok(Some(canonical)),
        _ => Ok(None),
    }
}

/// Resolve the background-task timeout policy for a workspace: workspace
/// `<workspace>/.e-agent/config.toml` `[background]` overrides the global
/// config; `timeout_secs = 0` means no timeout (`None`); absent everywhere
/// returns the default 1800s. Mirrors `resolve_sandbox`/`project_sandbox`.
pub fn resolve_background_timeout(
    config: Option<&Config>,
    workspace: &Path,
) -> anyhow::Result<Option<Duration>> {
    let global = config
        .and_then(|c| c.background.as_ref())
        .and_then(|b| b.timeout_secs);
    let local = project_background(workspace)?.and_then(|b| b.timeout_secs);
    match local.or(global) {
        Some(0) => Ok(None),
        Some(secs) => Ok(Some(Duration::from_secs(secs))),
        None => Ok(Some(Duration::from_secs(DEFAULT_BACKGROUND_TIMEOUT_SECS))),
    }
}

/// Project-level overrides parsed from `<workspace>/.e-agent/config.toml`
/// (see [`project_config`]).
///
/// `#[serde(deny_unknown_fields)]` makes an unknown section (a typo, or a
/// section the project file cannot carry) a hard parse error instead of a
/// silent ignore — the file is an override layer, so a misspelled section
/// would otherwise be silently dropped. Every legal section is declared
/// below: the merged ones (`default`, `[models]`, `[mcp]`, `[roles]`,
/// `[tui]`, `[pet]`, `[ref_abbr]`) are applied by `merged_with_project`; `[sandbox]`, `[bash]`,
/// `[background]` is consumed by its own workspace-aware resolver; and `[providers]`, `[web_search]`,
/// `[session]` are white-listed for compatibility — they parse but stay
/// global-only and are silently ignored by the project layer (a project
/// file that carried them before this strictness was added keeps starting).
/// `[acp]` is deliberately absent from this list: it names a program to
/// spawn, so a project file carrying it is refused rather than ignored.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectConfig {
    /// Default model profile override; replaces the global `default` when
    /// present (scalar override, absent keeps the global value). It
    /// participates in the normal resolve priority chain — an explicit
    /// `--profile` wins over it, and it wins over `[roles] main`.
    default: Option<String>,
    models: Option<HashMap<String, ModelProfile>>,
    /// Project `[mcp."<name>"]` servers, merged by name (see
    /// `merged_with_project`). Project MCP servers start the commands they
    /// configure, so `<workspace>/.e-agent/config.toml` is trusted input
    /// (documented in the README).
    mcp: Option<HashMap<String, crate::mcp::McpServerConfig>>,
    roles: Option<HashMap<String, String>>,
    /// `[sandbox]` per-key overrides, consumed by `resolve_sandbox`.
    sandbox: Option<ProjectSandbox>,
    /// `[bash]` override, consumed by `resolve_bash_timeout`.
    bash: Option<BashConfig>,
    /// `[background]` override, consumed by `resolve_background_timeout`.
    background: Option<BackgroundConfig>,
    /// Whole-section `[tui]` replacement; absent keeps the global section.
    tui: Option<TuiConfig>,
    /// Whole-section `[pet]` replacement; absent keeps the global section.
    pet: Option<PetConfig>,
    /// `[ref_abbr]` entries, merged **by name** over the global table (see
    /// `merged_with_project`).
    ref_abbr: Option<HashMap<String, String>>,
    /// Global-only sections white-listed for compatibility: parsed so the
    /// project file does not fail `deny_unknown_fields`, but never merged
    /// into the effective config (see the struct doc).
    #[allow(dead_code)]
    providers: Option<HashMap<String, Provider>>,
    #[allow(dead_code)]
    web_search: Option<WebSearch>,
    #[allow(dead_code)]
    session: Option<SessionConfig>,
    #[serde(skip)]
    diagnostic_source: Option<toml::Value>,
}

/// Read the project-level overrides from
/// `<workspace>/.e-agent/config.toml` (same pattern as `project_sandbox`);
/// `None` when the file is absent. Unknown sections are a parse error
/// (`deny_unknown_fields`, see [`ProjectConfig`]); the merged sections are
/// applied by `merged_with_project`, and `[sandbox]` / `[bash]` /
/// `[background]` are picked up by their own resolvers.
fn project_config(workspace: &Path) -> anyhow::Result<Option<ProjectConfig>> {
    let path = workspace.join(".e-agent/config.toml");
    let source = match std::fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut parsed: ProjectConfig = toml::from_str(&source)
        .with_context(|| format!("cannot parse project config {}", path.display()))?;
    let diagnostic: toml::Value = toml::from_str(&source)
        .with_context(|| format!("cannot parse project diagnostics {}", path.display()))?;
    parsed.diagnostic_source = Some(sanitize_diagnostic_source(diagnostic));
    Ok(Some(parsed))
}

/// Read `[background]` from `<workspace>/.e-agent/config.toml` (same
/// pattern as `project_sandbox`); `None` when absent or unparseable-free.
fn project_background(workspace: &Path) -> anyhow::Result<Option<BackgroundConfig>> {
    let path = workspace.join(".e-agent/config.toml");
    let source = match std::fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let parsed: ProjectConfig = toml::from_str(&source)
        .with_context(|| format!("cannot parse project config {}", path.display()))?;
    Ok(parsed.background)
}

/// Resolve the foreground bash residence policy for a workspace: workspace
/// `<workspace>/.e-agent/config.toml` `[bash]` overrides the global config;
/// `timeout_secs = 0` means no threshold (`None`, so never adopt); absent
/// everywhere returns the default 30s. Mirrors
/// `resolve_background_timeout`/`project_background`.
pub fn resolve_bash_timeout(
    config: Option<&Config>,
    workspace: &Path,
) -> anyhow::Result<Option<Duration>> {
    let global = config
        .and_then(|c| c.bash.as_ref())
        .and_then(|b| b.timeout_secs);
    let local = project_bash(workspace)?.and_then(|b| b.timeout_secs);
    match local.or(global) {
        Some(0) => Ok(None),
        Some(secs) => Ok(Some(Duration::from_secs(secs))),
        None => Ok(Some(Duration::from_secs(DEFAULT_BASH_TIMEOUT_SECS))),
    }
}

/// Read `[bash]` from `<workspace>/.e-agent/config.toml` (same pattern as
/// `project_background`); `None` when absent.
fn project_bash(workspace: &Path) -> anyhow::Result<Option<BashConfig>> {
    let path = workspace.join(".e-agent/config.toml");
    let source = match std::fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let parsed: ProjectConfig = toml::from_str(&source)
        .with_context(|| format!("cannot parse project config {}", path.display()))?;
    Ok(parsed.bash)
}

/// Parse the `[sandbox]` overlay out of an ALREADY OBSERVED project source
/// (`Config::load_for_workspace_with_sources`). The diagnostic sanitizer
/// redacts by key path and `[sandbox]` carries no sensitive key, so the table
/// survives verbatim; `None` means the file had no `[sandbox]` section, and a
/// field the loader would have rejected is still an error.
pub(crate) fn project_sandbox_from_observation(
    source: Option<&toml::Value>,
) -> anyhow::Result<Option<ProjectSandbox>> {
    match source.and_then(|source| source.get("sandbox")) {
        // A present `[sandbox]` value must be a TABLE. serde would also accept
        // a positional sequence for the struct fields, while the input
        // comparison (`as_table`) would read that same value as absent — so
        // startup and reload could disagree about whether it is an input.
        Some(value) if !value.is_table() => Err(anyhow!(
            "the project [sandbox] overlay must be a table, not {}",
            value.type_str()
        )),
        Some(value) => value
            .clone()
            .try_into()
            .map(Some)
            .with_context(|| "cannot use the project [sandbox] overlay".to_owned()),
        None => Ok(None),
    }
}

fn project_sandbox(workspace: &Path) -> anyhow::Result<Option<ProjectSandbox>> {
    let path = workspace.join(".e-agent/config.toml");
    let source = match std::fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let parsed: ProjectConfig = toml::from_str(&source)
        .with_context(|| format!("cannot parse project config {}", path.display()))?;
    Ok(parsed.sandbox)
}

/// Resolve configured sandbox roots into (canonical path, configured path)
/// pairs. The canonical path is what file tools and merge/normalize use; the
/// configured path is the `~`-expanded, workspace-joined form the user wrote
/// (before canonicalization), so a symlink alias still mounts inside the
/// sandbox at the user's configured location while the security boundary
/// stays canonical. `skip_missing` silently ignores NotFound (compatibility
/// for global roots); everything else still fails loudly. Deduplication
/// collapses only identical (canonical source, configured dest) pairs: two
/// configured aliases of the same canonical source with DIFFERENT
/// destinations are both preserved as separate mount entries (each appears
/// inside the sandbox and is addressable by the file tools at its own
/// configured location). The canonical authority path vectors derived from
/// these pairs are still deduplicated by source in `normalize_roots`, so
/// multiple aliases never multiply authority.
fn canonical_roots(
    paths: &[String],
    workspace: &Path,
    skip_missing: bool,
) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
    let mut roots = Vec::new();
    for configured in paths {
        let expanded = expand_sandbox_path(configured, workspace)?;
        let path = match crate::canonicalize_path(&expanded) {
            Ok(path) => path,
            Err(error) if skip_missing && error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("cannot canonicalize external path {}", expanded.display())
                });
            }
        };
        let kind = std::fs::metadata(&path)
            .with_context(|| format!("cannot inspect external path {}", path.display()))?
            .file_type();
        if !kind.is_dir() && !kind.is_file() {
            bail!(
                "external path {} is not a regular file or directory",
                path.display()
            );
        }
        if !roots
            .iter()
            .any(|(canonical, dest)| canonical == &path && dest == &expanded)
        {
            roots.push((path, expanded));
        }
    }
    Ok(roots)
}

/// Strip the configured dest from canonical_roots pairs: merge/normalize
/// operate only on the canonical roots.
fn canonical_only(pairs: Vec<(PathBuf, PathBuf)>) -> Vec<PathBuf> {
    pairs.into_iter().map(|(canonical, _)| canonical).collect()
}

/// Merge project-selected roots into global roots with narrowing semantics:
///
/// - A project root that is a strict subpath of a global root (`W != G` and
///   `W.starts_with(G)`) replaces that global root: the global ancestor is
///   dropped and the narrower project roots are kept (least privilege).
///   Multiple project subpaths of the same global root all survive as
///   separate narrowing points.
/// - A project root equal to a global root is a no-op: the global root stays
///   and the duplicate is folded away by `normalize_roots`.
/// - A project root with no ancestor relationship to any global root is
///   simply accumulated alongside the global roots.
///
/// The subset validation in `resolve_sandbox` has already guaranteed every
/// project root is inside some global root, so no widening is possible here.
fn merge_roots(global: Vec<PathBuf>, local: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut merged: Vec<PathBuf> = global
        .into_iter()
        .filter(|root| {
            !local
                .iter()
                .any(|candidate| *candidate != *root && candidate.starts_with(root))
        })
        .collect();
    merged.extend(local);
    merged
}

fn normalize_roots(
    mut writable: Vec<PathBuf>,
    mut readable: Vec<PathBuf>,
) -> anyhow::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    for read in &readable {
        if let Some(write) = writable
            .iter()
            .find(|write| read != *write && read.starts_with(write))
        {
            bail!(
                "read-only child {} under writable root {} is unsupported; select a narrower writable root or downgrade the whole selected root",
                read.display(),
                write.display()
            );
        }
    }
    writable.sort_by_key(|p| p.components().count());
    let mut compact_writable: Vec<PathBuf> = Vec::new();
    for path in writable {
        if !compact_writable.iter().any(|root| path.starts_with(root)) {
            compact_writable.push(path);
        }
    }
    writable = compact_writable;
    readable.sort_by_key(|p| p.components().count());
    let mut compact_readable: Vec<PathBuf> = Vec::new();
    for path in readable {
        if !compact_readable.iter().any(|root| path.starts_with(root))
            && !writable.iter().any(|root| path.starts_with(root))
        {
            compact_readable.push(path);
        }
    }
    readable = compact_readable;
    Ok((writable, readable))
}

fn utf8_roots(roots: Vec<PathBuf>) -> anyhow::Result<Vec<String>> {
    roots
        .into_iter()
        .map(|path| {
            path.into_os_string().into_string().map_err(|path| {
                anyhow!(
                    "canonical external path {} is not valid UTF-8",
                    PathBuf::from(path).display()
                )
            })
        })
        .collect()
}

fn utf8_mounts(mounts: Vec<(PathBuf, PathBuf)>) -> anyhow::Result<Vec<(String, String)>> {
    mounts
        .into_iter()
        .map(|(source, dest)| {
            let source = source.into_os_string().into_string().map_err(|path| {
                anyhow!(
                    "canonical external path {} is not valid UTF-8",
                    PathBuf::from(path).display()
                )
            })?;
            let dest = dest.into_os_string().into_string().map_err(|path| {
                anyhow!(
                    "configured external path {} is not valid UTF-8",
                    PathBuf::from(path).display()
                )
            })?;
            Ok((source, dest))
        })
        .collect()
}

fn expand_sandbox_path(path: &str, workspace: &Path) -> anyhow::Result<PathBuf> {
    if path == "~" || path.starts_with("~/") {
        let home =
            crate::home_dir().ok_or_else(|| anyhow!("cannot expand `{path}`: HOME is not set"))?;
        return Ok(home.join(path.strip_prefix("~/").unwrap_or("")));
    }
    let candidate = PathBuf::from(path);
    Ok(if candidate.is_absolute() {
        candidate
    } else {
        workspace.join(candidate)
    })
}

fn config_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        paths.push(PathBuf::from(xdg).join("e-agent/config.toml"));
    }
    if let Some(home) = crate::home_dir() {
        let fallback = home.join(".config/e-agent/config.toml");
        if !paths.contains(&fallback) {
            paths.push(fallback);
        }
    }
    paths
}

/// Every file that feeds the effective config of a workspace: the global
/// candidates ([`config_paths`], the first existing one wins) plus the
/// project override `<workspace>/.e-agent/config.toml`. The hot-reload
/// watcher polls these for mtime changes; a path may not exist yet (a
/// config created while the server runs is picked up too).
pub fn config_watch_paths(workspace: &Path) -> Vec<PathBuf> {
    let mut paths = config_paths();
    // The models files that sit beside them: every global candidate directory
    // (a global models.toml may exist where the winning config.toml is not
    // yet) plus the project file.
    for path in config_paths() {
        let models = path.with_file_name(crate::models_toml::MODELS_FILE_NAME);
        if !paths.contains(&models) {
            paths.push(models);
        }
    }
    for project in [
        workspace.join(".e-agent/config.toml"),
        project_models_path(workspace),
    ] {
        if !paths.contains(&project) {
            paths.push(project);
        }
    }
    paths
}

/// Emit tracing-only diagnostics for sanitized source edits after a validated swap.
pub(crate) fn trace_reload_source_edits(
    old_sources: &ConfigSources,
    new_sources: &ConfigSources,
    profile: Option<&str>,
) -> bool {
    let mut emitted = false;
    for ((origin, before), (_, after)) in old_sources.pairs().iter().zip(new_sources.pairs()) {
        let origin = *origin;
        let mut edits = Vec::new();
        diff_toml_source(*before, after, &mut Vec::new(), &mut edits);
        for (path, before, after) in edits {
            emitted = true;
            let (status, reason) = classify_source_edit_with_snapshots(
                origin,
                &path,
                old_sources,
                new_sources,
                profile,
            );
            let path = path
                .iter()
                .map(|key| quote_toml_key(key))
                .collect::<Vec<_>>()
                .join(".");
            let values = match (before, after) {
                (None, Some(value)) => format!("add after={}", source_value(value)),
                (Some(value), None) => format!("remove before={}", source_value(value)),
                (Some(before), Some(after)) => format!(
                    "change before={} after={}",
                    source_value(before),
                    source_value(after)
                ),
                (None, None) => continue,
            };
            if status == "effective" {
                tracing::info!(
                    "config source edit: origin={origin} path={path} {values} status=effective"
                );
            } else if status == "unknown" {
                tracing::warn!(
                    "config source edit: origin={origin} path={path} {values} status=unknown; reason=source edit; effective status unknown"
                );
            } else {
                tracing::warn!(
                    "config source edit: origin={origin} path={path} {values} status=shadowed; reason={}",
                    reason.unwrap_or("not effective")
                );
            }
        }
    }
    emitted
}

fn diff_toml_source<'a>(
    before: Option<&'a toml::Value>,
    after: Option<&'a toml::Value>,
    path: &mut Vec<String>,
    edits: &mut Vec<(
        Vec<String>,
        Option<&'a toml::Value>,
        Option<&'a toml::Value>,
    )>,
) {
    match (before, after) {
        (Some(toml::Value::Table(left)), Some(toml::Value::Table(right))) => {
            if left.is_empty() && right.is_empty() {
                return;
            }
            let mut keys = left.keys().chain(right.keys()).cloned().collect::<Vec<_>>();
            keys.sort();
            keys.dedup();
            for key in keys {
                path.push(key.clone());
                diff_toml_source(left.get(&key), right.get(&key), path, edits);
                path.pop();
            }
        }
        (Some(toml::Value::Table(left)), None) => {
            for (key, value) in left {
                path.push(key.clone());
                diff_toml_source(Some(value), None, path, edits);
                path.pop();
            }
        }
        (None, Some(toml::Value::Table(right))) => {
            for (key, value) in right {
                path.push(key.clone());
                diff_toml_source(None, Some(value), path, edits);
                path.pop();
            }
        }
        (Some(left), Some(right)) if left != right => {
            edits.push((path.clone(), before, after));
        }
        (None, Some(_)) => edits.push((path.clone(), before, after)),
        (Some(_), None) => edits.push((path.clone(), before, after)),
        (None, None) => {}
        (Some(_), Some(_)) => {}
    }
}

fn quote_toml_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        key.to_owned()
    } else {
        format!("\"{}\"", escape_single_line(key).replace('"', "\\\""))
    }
}

fn escape_single_line(value: &str) -> String {
    let mut escaped = String::new();
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{{{:04x}}}", character as u32))
            }
            character => escaped.push(character),
        }
    }
    escaped
}

fn source_value(value: &toml::Value) -> String {
    escape_single_line(&value.to_string())
}

fn sensitive_segment(segment: &str) -> bool {
    let name = segment.to_ascii_lowercase();
    if matches!(name.as_str(), "api_key_env" | "api_key_file") {
        return false;
    }
    name == "conn"
        || name == "headers"
        || name == "extra_body"
        || name.contains("authorization")
        || name == "auth"
        || name.contains("credential")
        || name.contains("token")
        || name.contains("secret")
        || name.contains("password")
        || name.contains("private_key")
        || name.contains("access_key")
        || name == "api_key"
}

/// Redact while the TOML is still structured. In particular, do not make a
/// security decision from a formatted dotted path: quoted keys are data too.
fn sanitize_diagnostic_source(value: toml::Value) -> toml::Value {
    fn visit(value: toml::Value, path: &mut Vec<String>) -> toml::Value {
        if path.first().is_some_and(|segment| segment == "providers") && path.len() >= 3 {
            let known = matches!(
                path.last().map(String::as_str),
                Some("api_key_env" | "api_key_file")
            );
            if !known {
                return toml::Value::String("<redacted>".into());
            }
        }
        let known_provider_field = path.first().is_some_and(|segment| segment == "providers")
            && path.len() == 3
            && matches!(
                path.last().map(String::as_str),
                Some("auth" | "base_url" | "api_key_env" | "api_key_file")
            );
        if !known_provider_field && path.iter().any(|segment| sensitive_segment(segment)) {
            return toml::Value::String("<redacted>".into());
        }
        if path
            .last()
            .is_some_and(|segment| segment.eq_ignore_ascii_case("env"))
        {
            if let toml::Value::Table(table) = value {
                return toml::Value::Table(
                    table
                        .into_iter()
                        .map(|(key, _)| (key, toml::Value::String("<redacted>".into())))
                        .collect(),
                );
            }
            return toml::Value::String("<redacted>".into());
        }
        match value {
            toml::Value::Table(table) => toml::Value::Table(
                table
                    .into_iter()
                    .map(|(key, value)| {
                        path.push(key.clone());
                        let value = visit(value, path);
                        path.pop();
                        (key, value)
                    })
                    .collect(),
            ),
            toml::Value::Array(values) => {
                toml::Value::Array(values.into_iter().map(|value| visit(value, path)).collect())
            }
            value => value,
        }
    }
    visit(value, &mut Vec::new())
}

#[cfg(test)]
fn classify_source_edit(
    origin: &str,
    path: &[String],
    global: Option<&toml::Value>,
    project: Option<&toml::Value>,
    profile: Option<&str>,
) -> (&'static str, Option<&'static str>) {
    let sources = ConfigSources {
        global_config: global.cloned(),
        project_config: project.cloned(),
        ..ConfigSources::default()
    };
    classify_source_edit_with_snapshots(origin, path, &sources, &sources, profile)
}

/// Classify one source edit for the reload log. `origin` is one of the four
/// source names; only the two `config.toml` slots participate in the
/// `[sandbox]` comparison, while a `[models."<name>"]` edit is shadowed when
/// ANY higher model layer defines the same profile (whole-entry override by
/// name across all four sources).
fn classify_source_edit_with_snapshots(
    origin: &str,
    path: &[String],
    old_sources: &ConfigSources,
    new_sources: &ConfigSources,
    profile: Option<&str>,
) -> (&'static str, Option<&'static str>) {
    let section = path.first().map(String::as_str).unwrap_or("");
    let name = path.get(1).map(String::as_str);
    let global = new_sources.get("global-config");
    let project = new_sources.get("project-config");
    let is_models_file = matches!(origin, "global-models" | "project-models");
    let is_global = matches!(origin, "global-config" | "global" | "global-models");
    let is_project = matches!(origin, "project-config" | "project" | "project-models");
    let has = |root: Option<&toml::Value>, keys: &[&str]| value_at(root, keys).is_some();
    if section == "sandbox" {
        if is_models_file {
            // `models.toml` cannot carry `[sandbox]` (deny_unknown_fields), so
            // this is an unrecognized edit rather than a policy change.
            return ("unknown", None);
        }
        // `[sandbox]` is live (the shell policy reloads), but a global SCALAR
        // the project overlay sets is overridden by it. Configured paths keep
        // accumulating/narrowing, so those leaves stay effective.
        if is_global
            && matches!(name, Some("enabled" | "network" | "workspace_writable"))
            && let Some(key) = name
            && has(project, &["sandbox", key])
        {
            return (
                "shadowed",
                Some("project [sandbox] overrides the global key"),
            );
        }
        return ("effective", None);
    }
    if section == "models" && name.is_some() {
        let name = name.unwrap_or_default();
        let higher = |origins: &[&str]| {
            origins
                .iter()
                .any(|candidate| new_sources.has_model(candidate, name))
        };
        let shadowed = match origin {
            "global-config" | "global" => {
                higher(&["global-models", "project-config", "project-models"])
            }
            "global-models" => higher(&["project-config", "project-models"]),
            "project-config" | "project" => higher(&["project-models"]),
            _ => false,
        };
        if shadowed {
            return (
                "shadowed",
                Some(if is_models_file {
                    "a higher-priority model source defines the same profile"
                } else if is_global && higher(&["project-config"]) {
                    "project model table replaces the same-named global model"
                } else if is_global {
                    "a higher-priority model source defines the same profile"
                } else {
                    "project models.toml replaces the same-named project model"
                }),
            );
        }
        return ("effective", None);
    }
    if section == "defaults" {
        // A `[defaults]` edit fills only the profiles its OWN file defines and
        // that leave the field unset; a profile already setting the field (or
        // one defined by a higher layer) keeps its value.
        return ("effective", None);
    }
    if is_models_file {
        return ("unknown", None);
    }
    if is_project {
        if section == "default" {
            return if profile.is_some() {
                (
                    "shadowed",
                    Some("explicit profile overrides project default"),
                )
            } else {
                ("effective", None)
            };
        }
        if section == "pet" {
            return ("effective", None);
        }
        if matches!(section, "models" | "roles" | "mcp" | "bash" | "background") {
            if section == "mcp"
                && name.is_some()
                && has(global, &["mcp", name.unwrap(), "enabled"])
                && value_at(global, &["mcp", name.unwrap(), "enabled"])
                    .and_then(toml::Value::as_bool)
                    == Some(false)
            {
                return (
                    "shadowed",
                    Some("global MCP enabled=false kill switch overrides the project server"),
                );
            }
            return ("effective", None);
        }
        if matches!(section, "providers" | "web_search" | "session") {
            return ("shadowed", Some("project compatibility section is ignored"));
        }
        if section == "tui" {
            return ("shadowed", Some("TUI input mapping requires restart"));
        }
        return ("unknown", None);
    }
    if section == "default" {
        return if profile.is_some() {
            (
                "shadowed",
                Some("explicit profile overrides global default"),
            )
        } else if has(project, &["default"]) {
            (
                "shadowed",
                Some("project default overrides the global default"),
            )
        } else {
            ("effective", None)
        };
    }
    if section == "roles" && name.is_some() && has(project, &["roles", name.unwrap()]) {
        return ("shadowed", Some("project role replaces global role"));
    }
    if section == "pet" {
        return if has(project, &["pet"]) {
            ("shadowed", Some("project pet replaces the global pet"))
        } else {
            ("effective", None)
        };
    }
    if let Some(name) = name
        && section == "mcp"
        && has(project, &["mcp", name])
    {
        let old_global = old_sources.get("global-config");
        let old_kill = value_at(old_global, &["mcp", name, "enabled"])
            .and_then(toml::Value::as_bool)
            == Some(false);
        let new_kill = value_at(global, &["mcp", name, "enabled"]).and_then(toml::Value::as_bool)
            == Some(false);
        if !old_kill || new_kill {
            return (
                "shadowed",
                Some("project MCP server replaces global server"),
            );
        }
        return ("effective", None);
    }
    if matches!(
        section,
        "session" | "web_search" | "code_mode" | "tui" | "acp"
    ) {
        return ("shadowed", Some("setting requires restart"));
    }
    if section == "providers"
        && matches!(
            path.get(2).map(String::as_str),
            Some("auth" | "base_url" | "api_key_env" | "api_key_file")
        )
    {
        return ("effective", None);
    }
    ("unknown", None)
}

fn value_at<'a>(root: Option<&'a toml::Value>, keys: &[&str]) -> Option<&'a toml::Value> {
    let mut value = root?;
    for key in keys {
        value = value.as_table()?.get(*key)?;
    }
    Some(value)
}

#[cfg(test)]
mod tests;
