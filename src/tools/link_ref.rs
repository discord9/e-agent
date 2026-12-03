//! Session PR/issue/stack/plain links, split by verb: `link_ref` adds,
//! `unlink_ref` removes, `list_refs` reads. The URL is the identity. The one
//! input is `ref` — a number, resolved against the session workspace's
//! `origin` remote (or an explicit `repo`) and DETECTED as a PR or an issue
//! through GitHub, only where that mapping is known (github.com); a
//! `owner/repo/stack/N` path (a stack number is its own number space, so no
//! bare number can name one); a full URL, whose own path says what it is; or
//! a `[ref_abbr]` name (`EE#123`, `EE/issues/45`, `EE/stack/66`), which binds
//! those same forms to the repository that abbreviation was configured for.
//! No input states a kind; `kind` is stored and derived, and the stored value
//! is always the canonical URL — an alias never becomes an identity.

use std::path::Path;

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use crate::agent::{Tool, ToolOutput, ToolSpec};
use crate::session_store::{SessionRef, SessionStore, canonical_ref_object, canonical_ref_url};

/// The three registered tools. Zero state: the runner intercepts execution
/// by name and binds the session's store/root/session.
pub(crate) struct LinkRef;
pub(crate) struct UnlinkRef;
pub(crate) struct ListRefs;

/// The closed schema shared by `link_ref` and `unlink_ref`: ONE `ref` — a
/// number (`27` or `#27`) or a full URL — plus an optional `repo` for a
/// number. There is no kind input: a number's kind is detected (GitHub
/// decides), and a URL's kind is derived from its path. `unlink_ref` accepts
/// only the URL form, and never a `[ref_abbr]` name (a name can be re-pointed,
/// and a delete names what `list_refs` returned).
fn ref_spec(name: &str, description: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "ref": {
                    "type": "string",
                    "description": "a pull request, issue, stacked pull request, or plain link: a number (27 or #27) resolved against this workspace's git origin, an owner/repo/stack/N stack path, a full http(s) URL, or (link_ref only) — when [ref_abbr] configures that repository — a configured short name (EE#123, EE/issues/45, EE/stack/66); unlink_ref takes the exact URL list_refs returned"
                },
                "repo": {
                    "type": "string",
                    "description": "for a number: optional owner/repo or github.com/owner/repo; defaults to this workspace's git origin (github.com remotes only)"
                }
            },
            "required": ["ref"],
            "additionalProperties": false
        }),
    }
}

#[async_trait]
impl Tool for LinkRef {
    fn spec(&self) -> ToolSpec {
        ref_spec(
            "link_ref",
            "Link this session to a pull request, issue, or plain link. `ref` is either a \
             NUMBER, `27` or `#27` (no other spelling: GitHub decides whether that number is a \
             pull request or an issue, because one repository shares a number space), resolved \
             against this workspace's git `origin` when it is a github.com remote, or against \
             an explicit `repo` (owner/repo, or github.com/owner/repo), or a full `url`: a \
             GitHub `/pull/N`, `/issues/N` or `/stack/N` URL is that pull request, issue, or \
             stacked pull request, `owner/repo/stack/N` is that stack (its number is its own \
             space, so no bare number can name it), and every \
             other URL is a plain link. A number GitHub cannot answer for — not found, or the \
             lookup could not run — is an ERROR and nothing is stored: pass the full URL \
             instead. Returns the session's current links: \
             {\"prs\": [{\"label\": \"owner/repo#25\", \"url\": \
             \"https://github.com/owner/repo/pull/25\", \"status\": \"ready\"}], \"issues\": \
             [...], \"stacks\": [{\"label\": \"owner/repo⧉10811\", \"url\": \
             \"https://github.com/owner/repo/stack/10811\", \"status\": \"draft\"}], \"links\": \
             [...]}. `status` appears only when this process already has a \
             cached observation; a cache miss omits it (no fetch is made), and a failed \
             observation is \"unknown\".",
        )
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("link_ref is executed by the session runner".into())
    }
}

#[async_trait]
impl Tool for UnlinkRef {
    fn spec(&self) -> ToolSpec {
        ref_spec(
            "unlink_ref",
            "Remove one pull request, issue, or plain link from this session by its exact \
             URL: pass the `url` `list_refs` returned, verbatim. The URL ALONE is the stored \
             identity, so it removes exactly that one link whatever it was added as, and a \
             NUMBER is refused (a number can name two canonical rows, and this is a delete). \
             A `[ref_abbr]` name is refused too (`EE/issues/45`): a name can be re-pointed at \
             another repository, and a delete must name the URL that was listed. \
             Removing something that is not linked is an error naming it. Returns the \
             session's current links: {\"prs\": [{\"label\": \
             \"owner/repo#25\", \"url\": \"https://github.com/owner/repo/pull/25\", \
             \"status\": \"ready\"}], \"issues\": [...], \"stacks\": [...], \"links\": [...]}. `status` appears \
             only when this process already has a cached observation; a cache miss omits it \
             (no fetch is made), and a failed observation is \"unknown\".",
        )
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("unlink_ref is executed by the session runner".into())
    }
}

#[async_trait]
impl Tool for ListRefs {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_refs".into(),
            description: "Return this session's current pull-request, issue, and plain links \
                          without changing them. Takes no arguments. Every entry carries both \
                          the display `label` AND the `url` — take the `url` from here and pass \
                          it to `unlink_ref` verbatim, because two links can share a label \
                          (`example.org/search?q=a` vs `?q=b`). The result is {\"prs\": \
                          [{\"label\": \"owner/repo#25\", \"url\": \"https://github.com/owner/repo/pull/25\", \
                          \"status\": \"ready\"}], \"issues\": [...], \"stacks\": [...], \"links\": [...]}. \
                          `status` appears only when this process already has a cached observation; \
                          a cache miss omits it (no fetch is made), and a failed observation is \"unknown\"."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("list_refs is executed by the session runner".into())
    }
}

/// What `ref` spells. There is no kind variant: a number's kind is DETECTED
/// and a URL's is derived from its path.
#[derive(Debug)]
enum Selector {
    Number { number: u64, repo: Option<String> },
    Url { url: String },
}

/// One resolved number selector: the kind GitHub (or the caller) settled on,
/// and the canonical URL that kind implies.
pub(crate) struct Resolved {
    pub(crate) kind: &'static str,
    pub(crate) url: String,
}

/// Execute one of the three tools with the runner-bound session context.
///
/// `root` is the persistence root the store is bound to; `workspace` is the
/// session's EXECUTION workspace, the only directory a Git remote may be read
/// from (`None` = unknown, e.g. a historical session, so the number form
/// requires a full URL). A delegate's two directories differ: its rows and
/// its transcript live under the parent's persistence root, but it works in
/// its own workspace, and only that workspace's origin may be resolved.
///
/// `abbr` is the `[ref_abbr]` map in force: a snapshot, so a reload applies
/// to the next call. It only ever EXPANDS an input (`EE#123` → the
/// abbreviation's repository) — what is stored is still the canonical URL.
pub(crate) async fn execute(
    tool: &str,
    store: &SessionStore,
    root: &Path,
    workspace: Option<&Path>,
    session: &str,
    arguments: &Value,
    abbr: &crate::config::RefAbbr,
) -> Result<String, String> {
    // The backend check comes first: on JSONL every selector must report the
    // explicit unsupported error, never a git-resolution failure.
    if !store.supports_session_refs() {
        return Err(crate::session_store::SESSION_REFS_UNSUPPORTED.into());
    }
    if tool == "list_refs" {
        let object = arguments
            .as_object()
            .ok_or("list_refs arguments must be a JSON object")?;
        if !object.is_empty() {
            return Err("list_refs takes no arguments".into());
        }
        return Ok(render(
            store
                .list_refs(root, session)
                .await
                .map_err(|e| format!("{e:#}"))?,
        ));
    }
    if tool != "link_ref" && tool != "unlink_ref" {
        return Err(format!("unknown tool {tool:?}"));
    }
    let object = arguments
        .as_object()
        .ok_or_else(|| format!("{tool} arguments must be a JSON object"))?;
    let selector = parse_selector(tool, object, abbr)?;
    if tool == "unlink_ref" {
        // The URL is the stored identity, and `list_refs` hands out exactly
        // that URL — so an unlink takes one, never a number. (A number could
        // name two canonical rows, and a delete is no place to guess.)
        let Selector::Url { url } = selector else {
            return Err(
                "unlink_ref removes one link by its exact URL: take the `url` `list_refs` \
                 returned and pass that (not a number)"
                    .to_owned(),
            );
        };
        let url = canonical_ref_url(&url)?;
        // Read FIRST, delete second: a link this call never saw is not this
        // call's to delete. (Deleting blind let a concurrent add that inserted
        // the URL in between be destroyed by a caller who then reported "no
        // such link".)
        let refs = store
            .list_refs(root, session)
            .await
            .map_err(|e| format!("{e:#}"))?;
        if !refs.iter().any(|link| link.url == url) {
            return Err(format!("no such link: {url}"));
        }
        let (removed, refs) = store
            .remove_ref(root, session, &url)
            .await
            .map_err(|e| format!("{e:#}"))?;
        // The store reports what it ACTUALLY removed; a row that vanished
        // between this read and the delete is "no such link", and only a
        // REMOVED row clears a cache entry — by its own kind and URL.
        let Some(removed) = removed else {
            return Err(format!("no such link: {url}"));
        };
        crate::link_status::forget(session, &removed.kind, &removed.url);
        return Ok(render(refs));
    }
    let resolved = resolve_selector(workspace, selector).await?;
    // The store canonicalizes the URL, and only a row this add CREATES gets a
    // new add-time baseline: an idempotent re-add of an already-linked object
    // keeps the one that is still running, and the row, label and url it
    // returns are the existing ones.
    let refs = store
        .add_ref(root, session, resolved.kind, &resolved.url)
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok(render(refs))
}

fn parse_selector(
    tool: &str,
    object: &Map<String, Value>,
    abbr: &crate::config::RefAbbr,
) -> Result<Selector, String> {
    // `link_ref`/`unlink_ref` take ONE `ref`. A stale caller still passing
    // `kind`/`number`/`url` is told so instead of being silently re-read: the
    // number form is `ref`, and a URL is `ref` too.
    for stale in ["kind", "number", "url"] {
        if object.contains_key(stale) {
            return Err(format!(
                "{tool} takes `ref` (a number such as 27, #27, pr27, issue27, or a full URL), \
                 not `{stale}`"
            ));
        }
    }
    let text = optional_string(object.get("ref"), "ref")?
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| format!("{tool} needs `ref`: a number (27 or #27) or a full http(s) URL"))?;
    let repo = optional_string(object.get("repo"), "repo")?;
    // `[ref_abbr]` before every other form: `EE#123`, `EE/issues/45` and
    // `EE/stack/66` name an object in the repository the abbreviation was
    // configured for. Only those two shapes are claimed, so a bare
    // `owner/repo/stack/N` path keeps reading as a stack and an unknown name
    // is refused instead of being guessed at as an `owner`.
    match abbr_ref(&text) {
        AbbrRef::No => {}
        AbbrRef::BadNumber(name) => {
            return Err(format!(
                "`{trimmed}` is not a number: an abbreviated ref reads `{name}#123`, \
                 `{name}/issues/45` or `{name}/stack/66`",
                trimmed = text.trim()
            ));
        }
        AbbrRef::Shape { name, form } => {
            // A delete names the EXACT URL `list_refs` handed out. A name is
            // not that: it can be re-pointed (`EE` A → B) between the list and
            // the delete, and expanding it here would delete B's object for an
            // input that named A's. Only an add may read a name.
            if tool == "unlink_ref" {
                return Err(format!(
                    "unlink_ref takes the exact URL from `list_refs`; abbreviations are not \
                     accepted (`{name}` names a repository, and that mapping can point elsewhere \
                     by the time a delete runs)"
                ));
            }
            let Some(path) = abbr.repo(name) else {
                return Err(unknown_abbreviation(name));
            };
            if repo.is_some() {
                return Err(match form {
                    AbbrForm::Number(number) => format!(
                        "{tool} `repo` cannot be combined with a [ref_abbr] name: \
                         `{name}#{number}` already names its repository ({path})"
                    ),
                    AbbrForm::Url { .. } => {
                        format!("{tool} `repo` only applies to a number, not to a URL")
                    }
                });
            }
            return Ok(match form {
                AbbrForm::Number(number) => Selector::Number {
                    number,
                    repo: Some(path.to_owned()),
                },
                AbbrForm::Url { action, number } => Selector::Url {
                    url: format!("https://{GITHUB_HOST}/{path}/{action}/{number}"),
                },
            });
        }
    }
    if let Some(number) = number_of(&text) {
        return Ok(Selector::Number { number, repo });
    }
    if let Some(url) = stack_path(&text) {
        if repo.is_some() {
            return Err(format!(
                "{tool} `repo` only applies to a number, not to a stack path"
            ));
        }
        return Ok(Selector::Url { url });
    }
    if repo.is_some() {
        return Err(format!(
            "{tool} `repo` only applies to a number, not to a URL"
        ));
    }
    Ok(Selector::Url {
        url: text.trim().to_owned(),
    })
}

/// The two `ref` shapes a `[ref_abbr]` name can spell.
enum AbbrForm {
    /// `<name>#<number>` — the number form, bound to the abbreviation's
    /// repository.
    Number(u64),
    /// `<name>/<action>/<number>` — the object URL, with the action already
    /// canonicalized (`pulls` → `pull`, `stacks` → `stack`).
    Url { action: &'static str, number: u64 },
}

/// What a `ref` that starts with a name-shaped token spells.
///
/// This is PURE SYNTAX — it never consults the `[ref_abbr]` map — so a caller
/// that must NOT expand a name (`unlink_ref`, which deletes by the exact URL)
/// can still recognize the shape and refuse it.
enum AbbrRef<'a> {
    /// Not an abbreviated ref: the caller keeps reading `ref` as it did
    /// before abbreviations existed (a URL, a number, a stack path).
    No,
    /// `EE#abc`: a name-shaped token and a `#`, but the tail is not a number.
    /// Refused with the forms spelled out instead of being read as a URL.
    BadNumber(&'a str),
    /// `<name>#<number>` / `<name>/<action>/<number>`. The name is NOT
    /// resolved here — a caller with no map still needs to see the shape.
    Shape { name: &'a str, form: AbbrForm },
}

/// Read the SHAPE of an abbreviated `ref`: `<name>#<number>` or
/// `<name>/<action>/<number>`.
///
/// Only those two shapes are claimed. A short name and an `owner` are spelled
/// the same way, so claiming more would steal forms that already mean
/// something (`owner/repo/stack/N` has four segments, a URL has a scheme, a
/// bare number has none of these) — while claiming less would leave
/// `EE#123` to fail as "not a URL", which is exactly the confusion the
/// abbreviation exists to remove.
fn abbr_ref(raw: &str) -> AbbrRef<'_> {
    let text = raw.trim();
    let split = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(text.len());
    let (name, rest) = text.split_at(split);
    if name.is_empty() || name.len() > crate::config::REF_ABBR_MAX_LEN {
        return AbbrRef::No;
    }
    if let Some(number) = rest.strip_prefix('#') {
        let parsed = number.parse::<u64>().ok().filter(|number| *number > 0);
        let Some(number) = parsed else {
            return AbbrRef::BadNumber(name);
        };
        return AbbrRef::Shape {
            name,
            form: AbbrForm::Number(number),
        };
    }
    let Some(path) = rest.strip_prefix('/') else {
        return AbbrRef::No;
    };
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let [action, number] = parts.as_slice() else {
        return AbbrRef::No;
    };
    // The same three actions `session_store::github_object` reads, spelled the
    // same way it accepts them, so an abbreviated ref and its URL form land on
    // the same canonical row.
    let action = match *action {
        "pull" | "pulls" => "pull",
        "issues" | "issue" => "issues",
        "stack" | "stacks" => "stack",
        _ => return AbbrRef::No,
    };
    let parsed = number.parse::<u64>().ok().filter(|number| *number > 0);
    let Some(number) = parsed else {
        return AbbrRef::No;
    };
    AbbrRef::Shape {
        name,
        form: AbbrForm::Url { action, number },
    }
}

/// Why a name that is not in `[ref_abbr]` is refused instead of being guessed
/// at as an `owner`: `ZZ#123` means "the repository I call ZZ", and a lookup
/// under a repository that merely happens to be called `zz` would link the
/// wrong object.
fn unknown_abbreviation(name: &str) -> String {
    format!(
        "unknown ref abbreviation `{name}`: add it to `[ref_abbr]` \
         ({name} = \"https://github.com/owner/repo\") or pass the full URL"
    )
}

/// `owner/repo/stack/N` as a `ref` spells a STACKED pull request. It is the
/// one object whose number lives in its own space, so no bare number can name
/// it — `10811` is a PR number, not stack 10811. The path is turned into the
/// GitHub URL the ONE classifier already reads, so a stack typed as a path and
/// the same stack typed as a URL land on the same canonical row.
fn stack_path(raw: &str) -> Option<String> {
    let text = raw.trim();
    if text.contains("://") {
        return None;
    }
    let parts: Vec<&str> = text.split('/').filter(|part| !part.is_empty()).collect();
    let [owner, repo, action, number] = parts.as_slice() else {
        return None;
    };
    if !matches!(*action, "stack" | "stacks") {
        return None;
    }
    let usable = |part: &str| !part.is_empty() && !part.chars().any(char::is_whitespace);
    if !usable(owner) || !usable(repo) {
        return None;
    }
    let number = number.parse::<u64>().ok().filter(|number| *number > 0)?;
    Some(format!(
        "https://{GITHUB_HOST}/{owner}/{repo}/stack/{number}"
    ))
}

/// The number a `ref` spells: exactly `^#?[0-9]+$`, applied to the
/// OUTER-TRIMMED text — `27`, `#27`, ` #27 ` and `\t27\n` are numbers;
/// `# 27` (a space inside), `pr27`, `issue27` and `pull 29` are not.
///
/// ONE syntax for both paths (tool and web editor). No spelling may claim a
/// kind, and a non-number falls through to the URL path, which refuses it with
/// the accepted forms. `0` is refused: GitHub numbers from 1.
fn number_of(raw: &str) -> Option<u64> {
    let text = raw.trim();
    let digits = text.strip_prefix('#').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // `bytes().all(is_ascii_digit)` above is the whole check: the `#` must be
    // the FIRST character and digits must follow it directly.
    digits.parse::<u64>().ok().filter(|number| *number > 0)
}

/// Resolve one selector into the exact (kind, url) pair that is compared,
/// inserted and deleted. Every arm produces the NORMALIZED URL, so the value
/// used for the `unlink_ref` compare is byte-identical to the stored row's.
///
/// The KIND is derived, never taken from the input: a number is detected
/// through GitHub (one repository shares a number space), and a URL's own
/// path says what it is — a GitHub `/pull/N` or `/issues/N` is that pull
/// request or issue, and every other URL is a plain link.
async fn resolve_selector(
    workspace: Option<&Path>,
    selector: Selector,
) -> Result<Resolved, String> {
    match selector {
        Selector::Url { url } => {
            // ONE classifier, the same one the HTTP add uses: it decides the
            // kind and the canonical (object) form together, so a raw URL and
            // a canonicalized one can never answer differently. A `ref` that
            // is neither a number nor a URL is refused HERE, naming the
            // accepted forms (so `pr27` and `issue27` cannot smuggle a kind).
            let (kind, url) = canonical_ref_object(&url).map_err(|why| {
                format!("`ref` must be a number (27 or #27) or a full http(s) URL — {why}")
            })?;
            Ok(Resolved { kind, url })
        }
        Selector::Number { number, repo } => {
            resolve_bare_number(workspace, number, repo.as_deref()).await
        }
    }
}

/// Render the public view shared by all three tools: entries split by kind,
/// each carrying the display `label` AND the exact stored `url`.
///
/// The URL is not decoration: labels are lossy (`example.org/search?q=a` and
/// `?q=b` render identically), so a caller that wants to `unlink_ref` what it
/// just listed must pass the `url` back, never the label.
fn render(refs: Vec<SessionRef>) -> String {
    let mut prs = Vec::new();
    let mut issues = Vec::new();
    // Stacks get their own array rather than joining `links`: a stack is an
    // OBJECT with a state, not a plain URL, and its number is a different
    // number space than `prs`' — mixing the two would make `#10811` and
    // `⧉10811` look like the same thing.
    let mut stacks = Vec::new();
    let mut links = Vec::new();
    for link in refs {
        // The cache is consulted, never filled: `status` is present only when
        // this process already observed the link, and carries `unknown` when
        // that observation failed. A cold cache omits the field entirely —
        // "we did not look" is not the same claim as "we looked and failed".
        let mut entry = json!({ "label": link.label, "url": link.url });
        if let Some(status) = crate::link_status::cached_status(&link.kind, &link.url) {
            // The state word says what the link IS (`open`, `draft`, …); what
            // stands in the way rides beside it as `blocked`, in the UI's own
            // words — there is no `needs` state to report any more, and a
            // terminal link lists nothing because it is not asking for
            // anything.
            entry["status"] = json!(status.state);
            if !status.blockers.is_empty() {
                entry["blocked"] = json!(status.blockers);
            }
        }
        match link.kind.as_str() {
            "pr" => prs.push(entry),
            "issue" => issues.push(entry),
            "stack" => stacks.push(entry),
            _ => links.push(entry),
        }
    }
    json!({ "prs": prs, "issues": issues, "stacks": stacks, "links": links }).to_string()
}

fn optional_string(value: Option<&Value>, name: &str) -> Result<Option<String>, String> {
    value
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("`{name}` must be a string"))
        })
        .transpose()
}

/// The one host whose PR/issue URL shape is known without being told:
/// GitHub's `/pull/N` and `/issues/N`.
const GITHUB_HOST: &str = "github.com";

/// Why an implicit number resolution is refused when the session workspace is
/// unknown (a historical session): no directory to read `origin` from.
const WORKSPACE_UNKNOWN: &str = "this session's workspace is unknown — pass a full URL instead";

/// Resolve a KNOWN `kind` and `number` through an explicit `repo` or the
/// workspace's `origin` remote. The kind is never user input any more: it is
/// what detection learned (or "pr"/"issue" while building both candidate URLs
/// for an unlink).
///
/// The result is NORMALIZED exactly like a user-supplied URL
/// ([`parse_ref_url`]), so the value `unlink_ref` compares against is the
/// value `link_ref` stored — `git@GITHUB.COM:acme/widget.git` resolves to the
/// same lowercase identity every backend stores, instead of a second,
/// differently-cased one.
pub(crate) async fn resolve_number(
    workspace: Option<&Path>,
    kind: &str,
    number: u64,
    repo: Option<&str>,
) -> Result<String, String> {
    if kind != "pr" && kind != "issue" {
        return Err(format!(
            "unknown link kind {kind:?}; expected \"pr\" or \"issue\""
        ));
    }
    let path = repo_path(workspace, repo).await?;
    let action = if kind == "pr" { "pull" } else { "issues" };
    canonical_ref_url(&format!("https://{GITHUB_HOST}/{path}/{action}/{number}"))
}

/// The `owner/repo` a number is resolved against: an explicit `repo`, else the
/// workspace's `origin` remote — the one place both number forms read it from.
async fn repo_path(workspace: Option<&Path>, repo: Option<&str>) -> Result<String, String> {
    match repo {
        Some(repo) => parse_repo_selector(repo),
        None => {
            let Some(workspace) = workspace else {
                return Err(WORKSPACE_UNKNOWN.into());
            };
            let remote = origin_remote(workspace).await?;
            parse_origin_remote(&remote).map_err(|why| {
                format!(
                    "cannot map 'origin' ({remote}) to a GitHub web URL ({why}) — pass a full URL instead"
                )
            })
        }
    }
}

/// What GitHub says a bare number is.
enum Asked {
    /// A pull request or an issue: the number EXISTS in that repository.
    Kind(&'static str),
    /// `404`: the repository has neither an issue nor a pull request `number`.
    Missing,
    /// The lookup could not run at all (no `gh`, no auth, no network, an
    /// unusable answer): nothing is known, and nothing may be invented.
    Unavailable(String),
}

/// Resolve a number whose `kind` was NOT given: a repository shares one number
/// space between issues and pull requests, so GitHub — not a guess — decides.
///
/// `<repo>/issues/N` serves BOTH kinds, and only a pull request carries a
/// `pull_request` object, so its presence (not a guessed URL path) is the
/// answer. The URL is then built by [`resolve_number`], the same canonical
/// path an explicit kind takes.
///
/// Fails when GitHub cannot answer at all — a 404 (nothing is written) and,
/// just as firmly, a lookup that cannot RUN: a guessed kind would store a row
/// (and a chip, and a watch) pointing at the WRONG object, which no note can
/// repair. The caller passes the full URL instead.
pub(crate) async fn resolve_bare_number(
    workspace: Option<&Path>,
    number: u64,
    repo: Option<&str>,
) -> Result<Resolved, String> {
    let path = repo_path(workspace, repo).await?;
    // The message names the repository the way the stored row does: the
    // canonical lowercase identity, not whatever case the remote was cloned
    // with (`Acme/Widget` and `acme/widget` are one GitHub repository).
    let named = path.to_ascii_lowercase();
    let kind = match ask_github(gh_program().as_str(), &path, number).await {
        Asked::Kind(kind) => kind,
        Asked::Missing => {
            return Err(format!(
                "GitHub answered 404 for {named}#{number}: not found, or not visible to this token."
            ));
        }
        Asked::Unavailable(why) => {
            return Err(format!(
                "cannot tell what {named}#{number} is: {why} — pass the full URL instead"
            ));
        }
    };
    let url = resolve_number(workspace, kind, number, Some(&path)).await?;
    Ok(Resolved { kind, url })
}

/// The `gh` program the lookup runs: `gh`, or the fixture a test armed.
fn gh_program() -> String {
    #[cfg(test)]
    if let Some(program) = LOOKUP_PROGRAM.with(|program| program.borrow().clone()) {
        return program;
    }
    "gh".to_owned()
}

// Test seam: the kind lookup is the one place a read of the WEB happens on the
// add path, so a fixture script (or a path that cannot run, standing in for a
// machine without `gh`) is what the tests point at. Thread-local, like the
// cache-only tripwire, because one test per thread runs at a time.
#[cfg(test)]
thread_local! {
    static LOOKUP_PROGRAM: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Arms [`LOOKUP_PROGRAM`] for the current thread and disarms it on drop.
#[cfg(test)]
pub(crate) struct LookupProgramGuard;

#[cfg(test)]
impl LookupProgramGuard {
    pub(crate) fn arm(program: &str) -> Self {
        LOOKUP_PROGRAM.with(|slot| *slot.borrow_mut() = Some(program.to_owned()));
        Self
    }
}

#[cfg(test)]
impl Drop for LookupProgramGuard {
    fn drop(&mut self) {
        LOOKUP_PROGRAM.with(|slot| *slot.borrow_mut() = None);
    }
}

/// One `gh api` read of `<repo>/issues/<number>`, through the watcher's own
/// invocation helper (`gh api -i --hostname github.com …`), so the lookup adds
/// no second way to call `gh`.
async fn ask_github(program: &str, repo: &str, number: u64) -> Asked {
    let request = crate::ref_watch::Request {
        path: format!("repos/{repo}/issues/{number}"),
        etag: None,
        query: None,
    };
    let reply = crate::ref_watch::gh_get(program, request).await;
    match reply.status {
        200 => match serde_json::from_slice::<Value>(&reply.body) {
            // A pull request is served by this endpoint too; it is the only
            // shape that carries `pull_request`, so that field is the answer.
            Ok(json)
                if json
                    .get("pull_request")
                    .is_some_and(|value| !value.is_null()) =>
            {
                Asked::Kind("pr")
            }
            Ok(json) if json.get("number").is_some() => Asked::Kind("issue"),
            Ok(_) => Asked::Unavailable("the `gh api` answer is not an issue document".into()),
            Err(error) => Asked::Unavailable(format!("the `gh api` answer is not JSON: {error}")),
        },
        404 => Asked::Missing,
        0 => Asked::Unavailable(
            "`gh` did not run (is it installed, and is it authenticated?)".into(),
        ),
        status => Asked::Unavailable(format!("`gh api` answered HTTP {status}")),
    }
}

fn is_github_host(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    host == GITHUB_HOST || host == "www.github.com"
}

/// Parse an explicit `owner/repo` (documented as the GitHub default) or
/// `github.com/owner/repo` selector.
///
/// Implicit resolution only covers a mapping that is actually known. Any
/// other host does not share GitHub's URL shape (GitLab's pull requests live
/// at `/-/merge_requests/N`), so it must pass a full URL instead of being
/// guessed at.
fn parse_repo_selector(repo: &str) -> Result<String, String> {
    let repo = repo.trim().trim_end_matches('/');
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let parts: Vec<&str> = repo.split('/').collect();
    let usable = |part: &str| !part.is_empty() && !part.chars().any(char::is_whitespace);
    match parts.as_slice() {
        [owner, name] if usable(owner) && usable(name) => Ok(format!("{owner}/{name}")),
        [host, owner, name] if usable(owner) && usable(name) && is_github_host(host) => {
            Ok(format!("{owner}/{name}"))
        }
        _ => Err(
            "`repo` must be owner/repo or github.com/owner/repo — any other host must pass a full URL"
                .into(),
        ),
    }
}

async fn origin_remote(root: &Path) -> Result<String, String> {
    let output = run_git(root, &["remote", "get-url", "origin"]).await?;
    if output.status.success() {
        let remote = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if remote.is_empty() {
            return Err(format!(
                "no git remote 'origin' in {} — pass a full URL instead",
                root.display()
            ));
        }
        return Ok(remote);
    }
    // Distinguish "not a repository" from "a repository without origin".
    let inside = run_git(root, &["rev-parse", "--is-inside-work-tree"]).await?;
    if inside.status.success() {
        Err(format!(
            "no git remote 'origin' in {} — pass a full URL instead",
            root.display()
        ))
    } else {
        Err(format!(
            "not a git repository: {} — pass a full URL instead",
            root.display()
        ))
    }
}

async fn run_git(root: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    tokio::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .await
        .map_err(|error| format!("cannot run git: {error} — pass a full URL instead"))
}

/// Parse a git remote into `owner/repo`, but ONLY when the web mapping is
/// known: a plain github.com transport, scp-like (`git@github.com:owner/repo
/// .git`) or a `https://`/`ssh://`/`git://` URL, without a port.
///
/// Everything else is refused with the reason, because the transport does not
/// tell us the web endpoint: an SSH port is not an HTTPS port, a mirror or
/// alias host is not the forge, and a non-GitHub forge does not serve
/// GitHub's `/pull/N` path. The caller turns the reason into "pass a full URL
/// instead" rather than inventing `https://host:2222/group/project/pull/25`.
fn parse_origin_remote(remote: &str) -> Result<String, &'static str> {
    let remote = remote.trim();
    let (host, path) = if let Some((_scheme, rest)) = remote.split_once("://") {
        // URL form: the authority may carry `user@` and a `:port`.
        let authority_end = rest.find('/').ok_or("it has no repository path")?;
        let authority = &rest[..authority_end];
        let path = &rest[authority_end + 1..];
        if authority
            .rsplit('@')
            .next()
            .unwrap_or(authority)
            .contains(':')
        {
            return Err("it carries a port");
        }
        (authority.rsplit('@').next().unwrap_or(authority), path)
    } else if let Some((authority, path)) = remote.split_once(':') {
        // scp-like form: `user@host:owner/repo`.
        (authority.rsplit('@').next().unwrap_or(authority), path)
    } else {
        return Err("it is not a git remote URL");
    };
    if host.is_empty() {
        return Err("it has no host");
    }
    if host.chars().any(char::is_whitespace) {
        return Err("its host is not a host name");
    }
    if !is_github_host(host) {
        return Err("its host is not github.com");
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    match segments.as_slice() {
        [owner, repo] if !owner.chars().any(char::is_whitespace) => Ok(format!("{owner}/{repo}")),
        _ => Err("it is not owner/repo"),
    }
}

/// The `owner/repo` this workspace's `origin` names, when that mapping is
/// known (a github.com remote). `None` means "cannot claim same repository":
/// an unknown workspace, no repository, no origin, or a transport whose web
/// endpoint we refuse to invent.
pub(crate) async fn origin_repo(workspace: Option<&Path>) -> Option<String> {
    let workspace = workspace?;
    let remote = origin_remote(workspace).await.ok()?;
    parse_origin_remote(&remote).ok()
}

#[cfg(test)]
fn git_workspace(origin: Option<&str>) -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(temp.path())
        .status()
        .unwrap();
    assert!(status.success());
    if let Some(origin) = origin {
        let status = std::process::Command::new("git")
            .args(["remote", "add", "origin", origin])
            .current_dir(temp.path())
            .status()
            .unwrap();
        assert!(status.success());
    }
    temp
}

#[cfg(test)]
mod tests {
    use super::tool_tests::{PR_DOC, execute, gh_answer};
    use super::*;

    #[test]
    fn parses_github_remotes_only() {
        for (remote, path) in [
            ("git@github.com:acme/widget.git", "acme/widget"),
            ("https://github.com/acme/widget.git", "acme/widget"),
            ("https://github.com/acme/widget", "acme/widget"),
            ("ssh://git@github.com/acme/widget.git", "acme/widget"),
            ("git://github.com/acme/widget.git", "acme/widget"),
            ("git@GITHUB.COM:acme/widget.git", "acme/widget"),
        ] {
            assert_eq!(parse_origin_remote(remote).unwrap(), path, "{remote}");
        }
        // Not a git transport, not a host, or a host whose web mapping is
        // UNKNOWN: every one of these must be refused instead of guessed.
        for (remote, why) in [
            ("/home/me/repo", "it is not a git remote URL"),
            ("file:///home/me/repo", "it has no host"),
            ("git@github.com:repo", "it is not owner/repo"),
            (
                "ssh://git@github.com:2222/acme/widget.git",
                "it carries a port",
            ),
            (
                "ssh://git@gitlab.example.com:2222/group/project.git",
                "it carries a port",
            ),
            (
                "git@gitlab.example.com:group/project.git",
                "its host is not github.com",
            ),
            (
                "https://mirror.example.com/github.com/acme/widget.git",
                "its host is not github.com",
            ),
        ] {
            assert_eq!(parse_origin_remote(remote).unwrap_err(), why, "{remote}");
        }
    }

    #[tokio::test]
    async fn number_form_resolves_against_origin() {
        let temp = git_workspace(Some("git@github.com:acme/widget.git"));
        let root = Some(temp.path());
        assert_eq!(
            resolve_number(root, "pr", 25, None).await.unwrap(),
            "https://github.com/acme/widget/pull/25"
        );
        assert_eq!(
            resolve_number(root, "issue", 22, None).await.unwrap(),
            "https://github.com/acme/widget/issues/22"
        );
    }

    /// Blocker 3: an SSH-with-port (or mirror/alias) origin has no known web
    /// endpoint — the number form must refuse, never invent
    /// `https://gitlab.example.com:2222/group/project/pull/25`.
    #[tokio::test]
    async fn ssh_port_origin_refuses_to_invent_a_web_url() {
        let temp = git_workspace(Some("ssh://git@gitlab.example.com:2222/group/project.git"));
        let error = resolve_number(Some(temp.path()), "pr", 25, None)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            "cannot map 'origin' (ssh://git@gitlab.example.com:2222/group/project.git) \
             to a GitHub web URL (it carries a port) — pass a full URL instead"
        );
        assert!(!error.contains("2222/pull"), "{error}");
        // A GitHub origin behind an SSH port is refused the same way.
        let temp = git_workspace(Some("ssh://git@github.com:2222/acme/widget.git"));
        assert!(
            resolve_number(Some(temp.path()), "pr", 25, None)
                .await
                .unwrap_err()
                .contains("it carries a port")
        );
        // A non-GitHub forge without a port is still not a known mapping.
        let temp = git_workspace(Some("git@gitlab.example.com:group/project.git"));
        assert!(
            resolve_number(Some(temp.path()), "pr", 25, None)
                .await
                .unwrap_err()
                .contains("its host is not github.com")
        );
    }

    #[tokio::test]
    async fn explicit_repo_skips_origin_resolution() {
        let temp = tempfile::tempdir().unwrap(); // deliberately NOT a git repo
        assert_eq!(
            resolve_number(Some(temp.path()), "pr", 25, Some("discord9/e-agent"))
                .await
                .unwrap(),
            "https://github.com/discord9/e-agent/pull/25"
        );
        assert_eq!(
            resolve_number(Some(temp.path()), "pr", 25, Some("github.com/acme/widget"))
                .await
                .unwrap(),
            "https://github.com/acme/widget/pull/25"
        );
        assert_eq!(parse_repo_selector("acme/widget").unwrap(), "acme/widget");
        assert!(parse_repo_selector("owner").is_err());
        assert!(parse_repo_selector("host/owner/repo/extra").is_err());
        // A non-GitHub host does not share GitHub's URL shape: refuse.
        assert!(
            parse_repo_selector("gitlab.example.com/group/project")
                .unwrap_err()
                .contains("must pass a full URL")
        );
    }

    /// Blocker 4: a session whose workspace is unknown (historical session)
    /// has no directory to read `origin` from, so the number form asks for a
    /// full URL; an explicit `repo` still resolves.
    #[tokio::test]
    async fn number_form_without_a_known_workspace_requires_a_url() {
        assert_eq!(
            resolve_number(None, "pr", 25, None).await.unwrap_err(),
            "this session's workspace is unknown — pass a full URL instead"
        );
        assert_eq!(
            resolve_number(None, "pr", 25, Some("acme/widget"))
                .await
                .unwrap(),
            "https://github.com/acme/widget/pull/25"
        );
    }

    #[tokio::test]
    async fn number_form_without_git_repo_errors_readably() {
        let temp = tempfile::tempdir().unwrap();
        let error = resolve_number(Some(temp.path()), "pr", 1, None)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            format!(
                "not a git repository: {} — pass a full URL instead",
                temp.path().display()
            )
        );
    }

    #[tokio::test]
    async fn number_form_without_origin_errors_readably() {
        let temp = git_workspace(None);
        let error = resolve_number(Some(temp.path()), "issue", 22, None)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            format!(
                "no git remote 'origin' in {} — pass a full URL instead",
                temp.path().display()
            )
        );
    }

    /// A remote that is not a remote at all (a local path) cannot be mapped
    /// to a web URL either, and the error names the raw remote.
    #[tokio::test]
    async fn unparsable_origin_names_the_raw_remote() {
        let temp = git_workspace(Some("/local/path/repo"));
        let error = resolve_number(Some(temp.path()), "pr", 25, None)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            "cannot map 'origin' (/local/path/repo) to a GitHub web URL \
             (it is not a git remote URL) — pass a full URL instead"
        );
    }

    /// Blocker 2: the resolved URL is built (and normalized) ONCE, so the
    /// `unlink_ref` compare sees exactly the value `link_ref` stored even
    /// when the origin spells its host in another case.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn uppercase_host_origin_add_and_unlink_share_one_identity() {
        let store = tool_tests::in_memory_store().await;
        let (_gh, _guard) = gh_answer("200 OK", PR_DOC);
        let temp = git_workspace(Some("git@GITHUB.COM:acme/widget.git"));
        let root = temp.path();
        let workspace = Some(temp.path());
        let linked = execute(
            "link_ref",
            &store,
            root,
            workspace,
            "refs-upper",
            &json!({"ref": "25"}),
        )
        .await
        .unwrap();
        assert_eq!(
            linked,
            r#"{"prs":[{"label":"acme/widget#25","url":"https://github.com/acme/widget/pull/25"}],"issues":[],"stacks":[],"links":[]}"#
        );
        let stored = store.list_refs(root, "refs-upper").await.unwrap();
        assert_eq!(
            stored
                .iter()
                .map(|link| link.url.as_str())
                .collect::<Vec<_>>(),
            ["https://github.com/acme/widget/pull/25"],
            "the stored identity is the lowercase form"
        );
        // The unlink names the URL — an alias of the object still hits the
        // one stored identity.
        let unlinked = execute(
            "unlink_ref",
            &store,
            root,
            workspace,
            "refs-upper",
            &json!({"ref": "https://github.com/Acme/Widget/pulls/25/"}),
        )
        .await
        .expect("the URL form must unlink what it just linked");
        assert_eq!(unlinked, r#"{"prs":[],"issues":[],"stacks":[],"links":[]}"#);
    }
}

#[cfg(test)]
mod tool_tests {
    use super::*;

    /// Every test here links with NO `[ref_abbr]` configured — the tests that
    /// need one go through `super::execute` with a map. This shim shadows the
    /// glob-imported `execute` so the fixture-heavy tests below keep reading
    /// as "link this `ref`", and it is test-only: production has one entry.
    pub(super) async fn execute(
        tool: &str,
        store: &SessionStore,
        root: &Path,
        workspace: Option<&Path>,
        session: &str,
        arguments: &Value,
    ) -> Result<String, String> {
        super::execute(
            tool,
            store,
            root,
            workspace,
            session,
            arguments,
            &crate::config::RefAbbr::default(),
        )
        .await
    }

    /// What `repos/{owner}/{repo}/issues/{n}` answers for a PULL REQUEST: the
    /// endpoint serves both kinds, and only a pull request carries
    /// `pull_request`, so that field is what detection reads.
    #[cfg(all(feature = "sqlite", unix))]
    pub(super) const PR_DOC: &str = r#"{"number":1,"title":"One identity","state":"open","pull_request":{"url":"https://api.github.com/repos/acme/widget/pulls/1"}}"#;
    /// The same read for an ISSUE: same endpoint, no `pull_request`.
    #[cfg(all(feature = "sqlite", unix))]
    pub(super) const ISSUE_DOC: &str = r#"{"number":1,"title":"Chips overlap","state":"open"}"#;

    /// A `gh` stand-in for the DETECTION path: `gh api -i` answered from one
    /// status line and one body, armed for this test's thread. The temp dir
    /// keeps the script alive as long as the guard.
    #[cfg(all(feature = "sqlite", unix))]
    pub(super) fn gh_answer(status: &str, body: &str) -> (tempfile::TempDir, LookupProgramGuard) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("gh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf 'HTTP/2.0 {status}\\r\\n\\r\\n%s' '{body}'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let guard = LookupProgramGuard::arm(&script.display().to_string());
        (dir, guard)
    }

    #[test]
    fn tool_output_carries_labels_and_urls() {
        let rendered = render(vec![
            SessionRef {
                kind: "pr".into(),
                url: "https://github.com/acme/widget/pull/25".into(),
                label: "acme/widget#25".into(),
            },
            SessionRef {
                kind: "issue".into(),
                url: "https://gitlab.com/acme/widget/-/issues/22".into(),
                label: "gitlab.com/acme/widget#22".into(),
            },
            SessionRef {
                kind: "link".into(),
                url: "https://example.com/docs/x".into(),
                label: "example.com/docs/x".into(),
            },
        ]);
        assert_eq!(
            rendered,
            r#"{"prs":[{"label":"acme/widget#25","url":"https://github.com/acme/widget/pull/25"}],"issues":[{"label":"gitlab.com/acme/widget#22","url":"https://gitlab.com/acme/widget/-/issues/22"}],"stacks":[],"links":[{"label":"example.com/docs/x","url":"https://example.com/docs/x"}]}"#
        );
    }

    #[tokio::test]
    async fn jsonl_reports_unsupported_before_touching_git() {
        let temp = tempfile::tempdir().unwrap();
        for (tool, arguments) in [
            ("link_ref", json!({"ref": "25"})),
            ("unlink_ref", json!({"ref": "25"})),
            ("list_refs", json!({})),
        ] {
            let error = execute(
                tool,
                &SessionStore::Jsonl,
                temp.path(),
                None,
                "s",
                &arguments,
            )
            .await
            .unwrap_err();
            assert_eq!(
                error, "this backend does not support session links",
                "{tool} must not probe git on JSONL"
            );
        }
    }

    #[cfg(feature = "sqlite")]
    pub(super) async fn in_memory_store() -> SessionStore {
        let session = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::session_sqlite::SqliteSession::connect(":memory:", "workspace", "s")
                .await
                .expect("in-memory SQLite"),
        ));
        SessionStore::Sqlite {
            session,
            path: ":memory:".into(),
        }
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn link_then_list_then_unlink_round_trip() {
        let store = in_memory_store().await;
        let (_gh, _guard) = gh_answer("200 OK", PR_DOC);
        let temp = git_workspace(Some("git@github.com:discord9/e-agent.git"));
        let root = temp.path();
        let workspace = Some(root);
        let linked = execute(
            "link_ref",
            &store,
            root,
            workspace,
            "s",
            &json!({"ref": "25"}),
        )
        .await
        .unwrap();
        assert_eq!(
            linked,
            r#"{"prs":[{"label":"discord9/e-agent#25","url":"https://github.com/discord9/e-agent/pull/25"}],"issues":[],"stacks":[],"links":[]}"#
        );
        let listed = execute("list_refs", &store, root, workspace, "s", &json!({}))
            .await
            .unwrap();
        assert_eq!(listed, linked);
        // The URL list_refs returned is what unlink_ref accepts verbatim.
        let listed: Value = serde_json::from_str(&listed).unwrap();
        let url = listed["prs"][0]["url"].as_str().unwrap();
        let unlinked = execute(
            "unlink_ref",
            &store,
            root,
            workspace,
            "s",
            &json!({ "ref": url }),
        )
        .await
        .unwrap();
        assert_eq!(unlinked, r#"{"prs":[],"issues":[],"stacks":[],"links":[]}"#);
    }

    /// Item A: the tool stores and reports the OBJECT a GitHub URL denotes.
    /// Adding an alias of a linked pull request is an idempotent no-op that
    /// answers with the existing row — canonical url, canonical label — and an
    /// alias unlinks that one row.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn an_alias_of_a_linked_pr_is_the_same_one_link() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        let canonical = r#"{"prs":[{"label":"alias-probe/widget#27","url":"https://github.com/alias-probe/widget/pull/27"}],"issues":[],"stacks":[],"links":[]}"#;
        for alias in [
            "https://github.com/Alias-Probe/Widget/pull/27#discussion_r1729",
            "https://github.com/ALIAS-PROBE/WIDGET/pulls/27/",
            "https://github.com/alias-probe/widget/pull/27",
        ] {
            let listed = execute(
                "link_ref",
                &store,
                root,
                None,
                "s",
                &json!({ "ref": alias }),
            )
            .await
            .unwrap();
            assert_eq!(listed, canonical, "{alias} is the same pull request");
        }
        // The alias removes the one row it denotes.
        let unlinked = execute(
            "unlink_ref",
            &store,
            root,
            None,
            "s",
            &json!({ "ref": "https://github.com/Alias-Probe/Widget/pull/27#discussion_r1729" }),
        )
        .await
        .unwrap();
        assert_eq!(unlinked, r#"{"prs":[],"issues":[],"stacks":[],"links":[]}"#);
    }

    /// Item 5: two links that render to the same label stay distinguishable,
    /// because every list entry carries its URL.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn identical_labels_stay_unlinkable_through_their_urls() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        for url in [
            "https://example.org/search?q=a",
            "https://example.org/search?q=b",
        ] {
            execute("link_ref", &store, root, None, "s", &json!({ "ref": url }))
                .await
                .unwrap();
        }
        let listed: Value = serde_json::from_str(
            &execute("list_refs", &store, root, None, "s", &json!({}))
                .await
                .unwrap(),
        )
        .unwrap();
        let links = listed["links"].as_array().unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!(
            links[0]["label"], links[1]["label"],
            "the two URLs really do render identically"
        );
        let urls: Vec<&str> = links
            .iter()
            .map(|link| link["url"].as_str().unwrap())
            .collect();
        assert_eq!(
            urls,
            [
                "https://example.org/search?q=a",
                "https://example.org/search?q=b"
            ]
        );
        // Removing the second URL leaves exactly the first.
        let left = execute(
            "unlink_ref",
            &store,
            root,
            None,
            "s",
            &json!({ "ref": urls[1] }),
        )
        .await
        .unwrap();
        let left: Value = serde_json::from_str(&left).unwrap();
        assert_eq!(left["links"].as_array().unwrap().len(), 1);
        assert_eq!(left["links"][0]["url"], urls[0]);
    }

    /// A URL's kind comes from its OWN path, and nothing else: a GitHub
    /// `/pull/N` is a pull request, `/issues/N` an issue, and any other URL —
    /// another forge, a GitHub page that is not an object — is a plain link.
    /// An unlink of something that is not linked names what was asked for —
    /// the canonical URL, because a URL is what an unlink takes.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn unlink_of_an_unlinked_url_names_it() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        let error = execute(
            "unlink_ref",
            &store,
            root,
            None,
            "s",
            &json!({ "ref": "https://github.com/Acme/Widget/pulls/25/" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error, "no such link: https://github.com/acme/widget/pull/25",
            "the refusal names the canonical form of what was asked for"
        );
        let error = execute(
            "unlink_ref",
            &store,
            root,
            None,
            "s",
            &json!({ "ref": "https://example.org/docs/x" }),
        )
        .await
        .unwrap_err();
        assert_eq!(error, "no such link: https://example.org/docs/x");
    }

    /// A link removed by another caller between this call's listing and its
    /// delete: the unlink reports "no such link" and clears NOTHING — no row
    /// (a no-op delete) and, above all, no status cache entry for a row it
    /// never removed.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn unlink_of_a_link_gone_meanwhile_reports_it_and_keeps_its_cached_status() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        let url = "https://github.com/race-probe/widget/pull/41";
        execute("link_ref", &store, root, None, "s", &json!({ "ref": url }))
            .await
            .unwrap();
        crate::link_status::seed_for_test(
            "pr",
            url,
            crate::link_status::status_for_test(crate::link_status::READY, None, Vec::new(), None),
        );
        assert_eq!(
            crate::link_status::cached_state("pr", url),
            Some(crate::link_status::READY)
        );

        // The concurrent writer's delete lands first.
        let (removed, left) = store.remove_ref(root, "s", url).await.unwrap();
        assert!(removed.is_some() && left.is_empty());

        let error = execute(
            "unlink_ref",
            &store,
            root,
            None,
            "s",
            &json!({ "ref": url }),
        )
        .await
        .unwrap_err();
        assert_eq!(error, format!("no such link: {url}"));
        assert!(
            store.list_refs(root, "s").await.unwrap().is_empty(),
            "nothing was re-created or half-removed"
        );
        assert_eq!(
            crate::link_status::cached_state("pr", url),
            Some(crate::link_status::READY),
            "a failed unlink must not evict a cached status"
        );
    }

    /// A bare number is DETECTED, not assumed: the same `ref` becomes a PR
    /// row or an ISSUE row depending on what GitHub answers. `pr27` /
    /// `issue27` / `#27` are only spelling — the number is what is resolved,
    /// so a `pr30` that is really an issue is stored as an issue.
    #[cfg(all(feature = "sqlite", unix))]
    #[tokio::test]
    async fn a_number_resolves_to_a_pr_or_an_issue() {
        let store = in_memory_store().await;
        let temp = git_workspace(Some("git@github.com:acme/widget.git"));
        let root = temp.path();
        let workspace = Some(root);

        let (_gh, guard) = gh_answer("200 OK", PR_DOC);
        for spelling in ["27", "#27", " 27 ", " #27"] {
            let linked: Value = serde_json::from_str(
                &execute(
                    "link_ref",
                    &store,
                    root,
                    workspace,
                    "s",
                    &json!({ "ref": spelling }),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            assert_eq!(
                linked["prs"][0]["url"], "https://github.com/acme/widget/pull/27",
                "{spelling} is number 27, and 27 is a pull request"
            );
            assert_eq!(
                linked["prs"].as_array().unwrap().len(),
                1,
                "{spelling} is the SAME link, not a second row"
            );
        }
        drop(guard);

        // The same input, an ISSUE on GitHub's side: the row says issue.
        let (_gh, _guard) = gh_answer("200 OK", ISSUE_DOC);
        let linked: Value = serde_json::from_str(
            &execute(
                "link_ref",
                &store,
                root,
                workspace,
                "s",
                &json!({ "ref": "30" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            linked["issues"][0]["url"],
            "https://github.com/acme/widget/issues/30"
        );
        assert_eq!(
            store
                .list_refs(root, "s")
                .await
                .unwrap()
                .iter()
                .map(|link| (link.kind.as_str(), link.url.as_str()))
                .collect::<Vec<_>>(),
            [
                ("pr", "https://github.com/acme/widget/pull/27"),
                ("issue", "https://github.com/acme/widget/issues/30"),
            ],
            "the detected kind is what the row carries"
        );

        // ONE number syntax: a prefix may not name a kind, and every
        // non-number goes down the URL path, which refuses it with the
        // accepted forms (and stores nothing).
        let before = store.list_refs(root, "s").await.unwrap().len();
        for not_a_number in ["pr27", "issue27", "#pr27", "pull 29", "pr #30"] {
            let error = execute(
                "link_ref",
                &store,
                root,
                workspace,
                "s",
                &json!({ "ref": not_a_number }),
            )
            .await
            .unwrap_err();
            assert!(
                error.contains("27 or #27") && error.contains("full http(s) URL"),
                "{not_a_number:?} is not a number, and the refusal names the accepted \
                 forms: {error}"
            );
        }
        assert_eq!(
            store.list_refs(root, "s").await.unwrap().len(),
            before,
            "no refused spelling stored a row"
        );
    }

    /// A URL's kind comes from its OWN path, and nothing else: a GitHub
    /// `/pull/N` is a pull request, `/issues/N` an issue, and any other URL —
    /// another forge, a GitHub page that is not an object — is a plain link.
    /// There is no kind input left to override or to require.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_urls_kind_comes_from_its_own_path() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        let linked: Value = serde_json::from_str(
            &execute(
                "link_ref",
                &store,
                root,
                None,
                "s",
                &json!({ "ref": "https://github.com/acme/widget/pull/8" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(linked["prs"].as_array().unwrap().len(), 1);
        assert_eq!(
            linked["prs"][0]["url"],
            "https://github.com/acme/widget/pull/8"
        );
        let linked: Value = serde_json::from_str(
            &execute(
                "link_ref",
                &store,
                root,
                None,
                "s",
                &json!({ "ref": "https://github.com/acme/widget/issues/9" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            linked["issues"][0]["url"],
            "https://github.com/acme/widget/issues/9"
        );
        // `+27` IS 27, exactly as on the HTTP path: the stored object is what
        // decides, never a looser second classifier.
        let linked: Value = serde_json::from_str(
            &execute(
                "link_ref",
                &store,
                root,
                None,
                "s",
                &json!({ "ref": "https://github.com/acme/widget/pull/+27" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            linked["prs"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["url"] == "https://github.com/acme/widget/pull/27")
                .count(),
            1,
            "`+27` is pull 27 on this path exactly as on the HTTP one"
        );
        // No GitHub object in the path — another forge's `issues/7`, a GitLab
        // merge request, a GitHub page, a case-sensitive action — a plain
        // link, stored as given.
        for url in [
            "https://example.org/tracker/7",
            "https://example.org/a/b/issues/7",
            "https://gitlab.com/a/b/-/merge_requests/2",
            "https://github.com/acme/widget",
            "https://github.com/acme/widget/Pull/6",
        ] {
            let linked: Value = serde_json::from_str(
                &execute("link_ref", &store, root, None, "s", &json!({ "ref": url }))
                    .await
                    .unwrap(),
            )
            .unwrap();
            let stored = store.list_refs(root, "s").await.unwrap();
            assert!(
                stored
                    .iter()
                    .any(|link| link.url == url && link.kind == "link"),
                "{url} is a plain link"
            );
            assert!(!linked["links"].as_array().unwrap().is_empty());
        }
    }

    /// ONE number grammar, and a delete that only happens for a row this call
    /// SAW. `# 27` is not a number (a space inside), ` #27 ` is, `0` is not a
    /// link — and every refusal names the accepted forms.
    #[cfg(all(feature = "sqlite", unix))]
    #[tokio::test]
    async fn a_number_is_exactly_hash_digits_and_refusals_name_the_forms() {
        let store = in_memory_store().await;
        let temp = git_workspace(Some("git@github.com:acme/widget.git"));
        let root = temp.path();
        let workspace = Some(root);
        let (_gh, _guard) = gh_answer("200 OK", PR_DOC);

        // ` #27 ` — outer whitespace only — IS 27.
        let linked: Value = serde_json::from_str(
            &execute(
                "link_ref",
                &store,
                root,
                workspace,
                "s",
                &json!({ "ref": " #27 " }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            linked["prs"][0]["url"],
            "https://github.com/acme/widget/pull/27"
        );

        for refused in ["# 27", "0", "#0"] {
            let error = execute(
                "link_ref",
                &store,
                root,
                workspace,
                "s",
                &json!({ "ref": refused }),
            )
            .await
            .unwrap_err();
            assert!(
                error.contains("27 or #27") && error.contains("full http(s) URL"),
                "{refused:?} is not a number, and the refusal names the forms: {error}"
            );
        }
        assert_eq!(
            store.list_refs(root, "s").await.unwrap().len(),
            1,
            "no refused spelling stored a row"
        );
    }

    /// An unlink whose read finds no row issues NO delete: a concurrent add
    /// that inserted that URL in between stays, and the caller is told the
    /// link is not there. A row that IS there is deleted, and its stored kind
    /// is what clears the status cache.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn unlink_deletes_only_a_row_it_saw() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        let absent = "https://github.com/absent/widget/pull/7";
        assert_eq!(
            crate::session_store::take_remove_ref_calls_for_test(),
            0,
            "the tripwire starts at zero"
        );
        let error = execute(
            "unlink_ref",
            &store,
            root,
            None,
            "s",
            &json!({ "ref": absent }),
        )
        .await
        .unwrap_err();
        assert_eq!(error, format!("no such link: {absent}"));
        assert_eq!(
            crate::session_store::take_remove_ref_calls_for_test(),
            0,
            "an absent link must not reach the backend delete at all"
        );
        assert!(store.list_refs(root, "s").await.unwrap().is_empty());

        // The found-row path: delete, then forget the STORED kind.
        let url = "https://github.com/found/widget/pull/9";
        execute("link_ref", &store, root, None, "s", &json!({ "ref": url }))
            .await
            .unwrap();
        crate::link_status::seed_for_test(
            "pr",
            url,
            crate::link_status::status_for_test(crate::link_status::READY, None, Vec::new(), None),
        );
        assert_eq!(
            crate::link_status::cached_state("pr", url),
            Some(crate::link_status::READY)
        );
        let left: Value = serde_json::from_str(
            &execute(
                "unlink_ref",
                &store,
                root,
                None,
                "s",
                &json!({ "ref": url }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(left["prs"].as_array().unwrap().is_empty());
        assert_eq!(
            crate::session_store::take_remove_ref_calls_for_test(),
            1,
            "exactly one backend delete, for the row that was there"
        );
        assert_eq!(
            crate::link_status::cached_state("pr", url),
            None,
            "the removed row's stored kind evicts its cached status"
        );
    }

    /// `unlink_ref` removes by EXACT URL only. A number is refused outright and
    /// NOTHING is deleted: one repository shares a number space, so a number
    /// can name two canonical rows — and a delete is no place to guess.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn unlink_ref_refuses_a_number_and_deletes_nothing() {
        let store = in_memory_store().await;
        let temp = git_workspace(Some("git@github.com:acme/widget.git"));
        let root = temp.path();
        let workspace = Some(root);
        for (kind, url) in [
            ("pr", "https://github.com/acme/widget/pull/27"),
            ("issue", "https://github.com/acme/widget/issues/27"),
        ] {
            store.add_ref(root, "s", kind, url).await.unwrap();
        }
        for number in ["27", "#27"] {
            let error = execute(
                "unlink_ref",
                &store,
                root,
                workspace,
                "s",
                &json!({ "ref": number }),
            )
            .await
            .unwrap_err();
            assert!(
                error.contains("exact URL") && error.contains("not a number"),
                "{number} is not a removal selector, and the refusal says what is: {error}"
            );
        }
        assert_eq!(
            store.list_refs(root, "s").await.unwrap().len(),
            2,
            "a refused unlink deletes nothing"
        );
    }

    /// A URL removes exactly that link — the PR form and the issue form alike.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn unlink_by_url_removes_each_kind() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        let pr = "https://github.com/acme/widget/pull/27";
        let issue = "https://github.com/acme/widget/issues/30";
        for url in [pr, issue] {
            execute("link_ref", &store, root, None, "s", &json!({ "ref": url }))
                .await
                .unwrap();
        }
        let left: Value = serde_json::from_str(
            &execute(
                "unlink_ref",
                &store,
                root,
                None,
                "s",
                &json!({ "ref": "https://github.com/Acme/Widget/pulls/27/" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(left["prs"].as_array().unwrap().is_empty(), "the PR is gone");
        assert_eq!(left["issues"].as_array().unwrap().len(), 1);
        let left: Value = serde_json::from_str(
            &execute(
                "unlink_ref",
                &store,
                root,
                None,
                "s",
                &json!({ "ref": issue }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(left["issues"].as_array().unwrap().is_empty());
        assert!(store.list_refs(root, "s").await.unwrap().is_empty());
        // Linking one and unlinking the OTHER canonical URL of the same number
        // is "no such link": different objects, different rows.
        execute("link_ref", &store, root, None, "s", &json!({ "ref": pr }))
            .await
            .unwrap();
        let error = execute(
            "unlink_ref",
            &store,
            root,
            None,
            "s",
            &json!({ "ref": "https://github.com/acme/widget/issues/27" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            "no such link: https://github.com/acme/widget/issues/27"
        );
        assert_eq!(store.list_refs(root, "s").await.unwrap().len(), 1);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn plain_link_round_trip_uses_host_path_label() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        let linked = execute(
            "link_ref",
            &store,
            root,
            None,
            "s",
            &json!({ "ref": "https://example.com/docs/x" }),
        )
        .await
        .unwrap();
        assert_eq!(
            linked,
            r#"{"prs":[],"issues":[],"stacks":[],"links":[{"label":"example.com/docs/x","url":"https://example.com/docs/x"}]}"#
        );
        let listed = execute("list_refs", &store, root, None, "s", &json!({}))
            .await
            .unwrap();
        assert_eq!(listed, linked);
        let unlinked = execute(
            "unlink_ref",
            &store,
            root,
            None,
            "s",
            &json!({ "ref": "https://example.com/docs/x" }),
        )
        .await
        .unwrap();
        assert_eq!(unlinked, r#"{"prs":[],"issues":[],"stacks":[],"links":[]}"#);
        let error = execute(
            "unlink_ref",
            &store,
            root,
            None,
            "s",
            &json!({ "ref": "https://example.com/docs/x" }),
        )
        .await
        .unwrap_err();
        assert_eq!(error, "no such link: https://example.com/docs/x");
    }

    /// Blocker 4 at the tool boundary: the Git a number resolves against is
    /// the session's EXECUTION workspace, not the persistence root the store
    /// is bound to. Here the store root (repo A) must be ignored.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn number_resolution_reads_the_execution_workspace_not_the_store_root() {
        let store = in_memory_store().await;
        let (_gh, _guard) = gh_answer("200 OK", PR_DOC);
        let parent = git_workspace(Some("git@github.com:acme/parent.git"));
        let child = git_workspace(Some("git@github.com:acme/child.git"));
        let linked: Value = serde_json::from_str(
            &execute(
                "link_ref",
                &store,
                parent.path(),
                Some(child.path()),
                "s",
                &json!({"ref": "7"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            linked["prs"][0]["url"], "https://github.com/acme/child/pull/7",
            "the child's own origin resolves, never the persistence root's"
        );
    }

    /// ONE `ref` (a number or a URL), plus an optional `repo` for a number.
    /// A stale caller still naming `kind`/`number`/`url` is told, not guessed.
    #[test]
    fn the_selector_is_one_ref_and_is_closed() {
        let abbr = crate::config::RefAbbr::default();
        let parse = |value: Value| {
            let object = value.as_object().unwrap();
            parse_selector("link_ref", object, &abbr)
        };
        assert!(matches!(
            parse(json!({"ref": "https://github.com/a/b/pull/1"})).unwrap(),
            Selector::Url { .. }
        ));
        assert!(matches!(
            parse(json!({"ref": "27"})).unwrap(),
            Selector::Number {
                number: 27,
                repo: None
            }
        ));
        assert!(matches!(
            parse(json!({"ref": "27", "repo": "a/b"})).unwrap(),
            Selector::Number { repo: Some(_), .. }
        ));
        for invalid in [
            // A `repo` names a repository for a NUMBER only.
            json!({"ref": "https://github.com/a/b/pull/1", "repo": "a/b"}),
            // The old inputs are gone: say so instead of re-reading them.
            json!({"kind": "pr", "number": 1}),
            json!({"url": "https://github.com/a/b/pull/1"}),
            json!({"kind": "link", "number": 1}),
            json!({}),
            json!({"ref": ""}),
        ] {
            assert!(parse(invalid.clone()).is_err(), "{invalid}");
        }
        // ONE number syntax: digits, optionally behind a single `#`. No prefix
        // may claim a kind, so `pr27`/`issue27`/`#pr27` are not numbers.
        for (text, number) in [("27", 27), ("#27", 27), (" 27 ", 27), (" #27 ", 27)] {
            assert_eq!(number_of(text), Some(number), "{text}");
        }
        for not_a_number in [
            "", "#", "pr", "issue", "0", "#0", "pr0", "prx", "27.5", "pr27", "issue27", "#pr27",
            "# 27", "pull 29",
        ] {
            assert_eq!(number_of(not_a_number), None, "{not_a_number}");
        }
    }

    /// A DELETE takes the exact URL `list_refs` returned and NEVER a
    /// `[ref_abbr]` name: a name can be re-pointed at another repository, so
    /// expanding it would delete an object the caller never named. The full
    /// URL of the SAME object still deletes it — that is the only identity a
    /// delete accepts.
    #[cfg(all(feature = "sqlite", unix))]
    #[tokio::test]
    async fn an_abbreviated_ref_cannot_delete_anything() {
        let store = in_memory_store().await;
        let temp = git_workspace(Some("git@github.com:acme/widget.git"));
        let root = temp.path();
        let workspace = Some(root);
        let abbr = crate::config::RefAbbr::parse(
            &[(
                "EE".to_owned(),
                "https://github.com/GreptimeTeam/greptimedb-enterprise".to_owned(),
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        super::execute(
            "link_ref",
            &store,
            root,
            workspace,
            "s",
            &json!({ "ref": "EE/stack/66" }),
            &abbr,
        )
        .await
        .unwrap();
        for spelling in ["EE/stack/66", "EE#66"] {
            let error = super::execute(
                "unlink_ref",
                &store,
                root,
                workspace,
                "s",
                &json!({ "ref": spelling }),
                &abbr,
            )
            .await
            .unwrap_err();
            assert!(
                error.contains("takes the exact URL")
                    && error.contains("abbreviations are not accepted"),
                "{spelling}: {error}"
            );
        }
        assert_eq!(
            store.list_refs(root, "s").await.unwrap().len(),
            1,
            "the refused deletes removed nothing"
        );
        // The exact URL `list_refs` returns still deletes it.
        let left = super::execute(
            "unlink_ref",
            &store,
            root,
            workspace,
            "s",
            &json!({
                "ref": "https://github.com/greptimeteam/greptimedb-enterprise/stack/66"
            }),
            &abbr,
        )
        .await
        .unwrap();
        assert_eq!(left, r#"{"prs":[],"issues":[],"stacks":[],"links":[]}"#);
    }

    /// `[ref_abbr]` binds a short name to a repository: `<name>#N` is the
    /// number form IN THAT repository, `<name>/issues/N` and `<name>/stack/N`
    /// are the object URLs. An unknown name is an ERROR naming it — never an
    /// `owner` guess, which would link the wrong object — and a `repo`
    /// argument cannot be combined with a name that already has one.
    #[test]
    fn an_abbreviated_ref_names_its_repository() {
        let abbr = crate::config::RefAbbr::parse(
            &[(
                "EE".to_owned(),
                "https://github.com/GreptimeTeam/greptimedb-enterprise".to_owned(),
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        let parse = |value: Value| parse_selector("link_ref", value.as_object().unwrap(), &abbr);

        match parse(json!({ "ref": "EE#123" })).unwrap() {
            Selector::Number { number, repo } => {
                assert_eq!(number, 123);
                assert_eq!(
                    repo.as_deref(),
                    Some("greptimeteam/greptimedb-enterprise"),
                    "the number is bound to the abbreviation's repository, not to `origin`"
                );
            }
            _ => panic!("`EE#123` is the number form"),
        }
        for (spelling, expected) in [
            (
                "EE/issues/45",
                "https://github.com/greptimeteam/greptimedb-enterprise/issues/45",
            ),
            (
                "EE/issue/45",
                "https://github.com/greptimeteam/greptimedb-enterprise/issues/45",
            ),
            (
                "EE/pull/45",
                "https://github.com/greptimeteam/greptimedb-enterprise/pull/45",
            ),
            (
                "EE/pulls/45",
                "https://github.com/greptimeteam/greptimedb-enterprise/pull/45",
            ),
            (
                "EE/stack/66",
                "https://github.com/greptimeteam/greptimedb-enterprise/stack/66",
            ),
            (
                " EE/stacks/66 ",
                "https://github.com/greptimeteam/greptimedb-enterprise/stack/66",
            ),
        ] {
            match parse(json!({ "ref": spelling })).unwrap() {
                Selector::Url { url } => assert_eq!(url, expected, "{spelling}"),
                _ => panic!("{spelling} is an abbreviated URL"),
            }
        }
        // A name does not steal the forms that already mean something: a bare
        // `owner/repo/stack/N` path still reads as that stack, and a URL and a
        // number are untouched.
        assert!(matches!(
            parse(json!({ "ref": "acme/widget/stack/10811" })).unwrap(),
            Selector::Url { .. }
        ));
        assert!(matches!(
            parse(json!({ "ref": "27" })).unwrap(),
            Selector::Number { number: 27, .. }
        ));
        assert!(matches!(
            parse(json!({ "ref": "https://github.com/a/b/pull/1" })).unwrap(),
            Selector::Url { .. }
        ));

        // An unknown name is REFUSED, in both shapes, and the refusal names it.
        for spelling in ["ZZ#123", "ZZ/issues/45", "ZZ/stack/66"] {
            let error = parse(json!({ "ref": spelling })).unwrap_err();
            assert!(
                error.contains("unknown ref abbreviation `ZZ`"),
                "{spelling}: {error}"
            );
            assert!(
                error.contains("[ref_abbr]"),
                "the refusal says where to configure it: {error}"
            );
        }
        // A `repo` argument plus an abbreviated number is two repositories.
        let error = parse(json!({ "ref": "EE#123", "repo": "acme/widget" })).unwrap_err();
        assert!(error.contains("cannot be combined"), "{error}");
        // A DELETE never reads a name: `EE` A → B between the list and the
        // delete would make the same input delete B's object. Both shapes are
        // refused, configured or not, with the message naming the rule.
        for spelling in ["EE/issues/45", "EE/stack/66", "EE#45", "ZZ#45"] {
            let error = parse_selector(
                "unlink_ref",
                json!({ "ref": spelling }).as_object().unwrap(),
                &abbr,
            )
            .unwrap_err();
            assert!(
                error.contains("takes the exact URL")
                    && error.contains("abbreviations are not accepted"),
                "{spelling}: {error}"
            );
        }
        // The name alone names no object: it stays a URL-shaped `ref`, which
        // the one classifier then refuses for not being a URL.
        let alone = parse(json!({ "ref": "EE" })).unwrap();
        assert!(matches!(alone, Selector::Url { .. }));
        assert!(crate::session_store::canonical_ref_object("EE").is_err());
        // An abbreviated number must still be a number.
        let error = parse(json!({ "ref": "EE#abc" })).unwrap_err();
        assert!(error.contains("EE#123"), "{error}");
    }

    /// The same spellings through the real tool: `EE#123` links the enterprise
    /// PR (the workspace's own origin is a DIFFERENT repository), and
    /// `EE/stack/66` links that stack — both stored as canonical URLs, because
    /// the abbreviation is an input alias, not an identity.
    #[cfg(all(feature = "sqlite", unix))]
    #[tokio::test]
    async fn abbreviated_refs_store_the_canonical_urls() {
        let store = in_memory_store().await;
        let temp = git_workspace(Some("git@github.com:acme/widget.git"));
        let root = temp.path();
        let workspace = Some(root);
        let abbr = crate::config::RefAbbr::parse(
            &[(
                "EE".to_owned(),
                "https://github.com/GreptimeTeam/greptimedb-enterprise".to_owned(),
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        let (_gh, _guard) = gh_answer("200 OK", PR_DOC);
        let linked: Value = serde_json::from_str(
            &super::execute(
                "link_ref",
                &store,
                root,
                workspace,
                "s",
                &json!({ "ref": "EE#123" }),
                &abbr,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            linked["prs"][0]["url"],
            "https://github.com/greptimeteam/greptimedb-enterprise/pull/123",
            "the abbreviation's repository, not the workspace's origin"
        );

        let stacked: Value = serde_json::from_str(
            &super::execute(
                "link_ref",
                &store,
                root,
                workspace,
                "s",
                &json!({ "ref": "EE/stack/66" }),
                &abbr,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            stacked["stacks"][0]["url"],
            "https://github.com/greptimeteam/greptimedb-enterprise/stack/66"
        );
        assert_eq!(
            stacked["stacks"][0]["label"], "greptimeteam/greptimedb-enterprise\u{29c9}66",
            "the stored label is still the full identity"
        );

        let error = super::execute(
            "link_ref",
            &store,
            root,
            workspace,
            "s",
            &json!({ "ref": "ZZ#7" }),
            &abbr,
        )
        .await
        .unwrap_err();
        assert!(
            error.contains("unknown ref abbreviation `ZZ`"),
            "an unknown name links nothing: {error}"
        );
        assert_eq!(
            store.list_refs(root, "s").await.unwrap().len(),
            2,
            "only the two abbreviated links were stored"
        );
    }

    /// A stack number is a different number space, so it cannot be spelled as
    /// a bare number: the ONE form that names it is `owner/repo/stack/N`, which
    /// resolves to the same canonical URL the URL form does. Nothing else in
    /// that shape is read as a stack.
    #[test]
    fn a_stack_is_named_by_its_repo_path_never_by_a_bare_number() {
        let abbr = crate::config::RefAbbr::default();
        let parse = |value: Value| parse_selector("link_ref", value.as_object().unwrap(), &abbr);
        for spelling in [
            "acme/widget/stack/10811",
            " acme/widget/stacks/10811 ",
            "/acme/widget/stack/10811",
        ] {
            match parse(json!({ "ref": spelling })).unwrap() {
                Selector::Url { url } => assert_eq!(
                    crate::session_store::canonical_ref_object(&url).unwrap(),
                    (
                        "stack",
                        "https://github.com/acme/widget/stack/10811".to_owned()
                    ),
                    "{spelling}"
                ),
                _ => panic!("{spelling} is a stack URL, not a number"),
            }
        }
        // The number itself stays a NUMBER selector: GitHub decides what PR or
        // issue 10811 is, and nothing may quietly call it a stack.
        assert!(matches!(
            parse(json!({ "ref": "10811" })).unwrap(),
            Selector::Number { number: 10811, .. }
        ));
        for not_a_stack in [
            "acme/widget/pull/10811",
            "acme/widget/stack/",
            "acme/widget/stack/not-a-number",
            "acme/widget/stack/0",
            "acme/widget/extra/stack/10811",
            "acme/widget/issues/7",
        ] {
            assert_eq!(stack_path(not_a_stack), None, "{not_a_stack}");
        }
        // `repo` names a repository for a NUMBER only — a stack path already
        // carries its own.
        assert!(parse(json!({"ref": "a/b/stack/1", "repo": "a/b"})).is_err());
    }

    /// A stack is stored as its own kind with its own canonical URL and its
    /// own label — and it lands in `stacks`, never in `links` or `prs`, so the
    /// two PRE-EXISTING arrays keep their exact shape.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_stack_is_linked_as_a_stack_and_lists_beside_prs_and_issues() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        let linked: Value = serde_json::from_str(
            &execute(
                "link_ref",
                &store,
                root,
                None,
                "s",
                &json!({ "ref": "acme/widget/stack/10811" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(linked["prs"].as_array().unwrap().len(), 0);
        assert_eq!(linked["issues"].as_array().unwrap().len(), 0);
        assert_eq!(linked["links"].as_array().unwrap().len(), 0);
        assert_eq!(linked["stacks"].as_array().unwrap().len(), 1);
        assert_eq!(
            linked["stacks"][0]["url"],
            "https://github.com/acme/widget/stack/10811"
        );
        assert_eq!(linked["stacks"][0]["label"], "acme/widget\u{29c9}10811");
        // The idempotent re-add of another spelling is the SAME row: the URL
        // is the identity, so a stack typed as a path and as a URL collapse.
        let linked: Value = serde_json::from_str(
            &execute(
                "link_ref",
                &store,
                root,
                None,
                "s",
                &json!({ "ref": "https://github.com/Acme/Widget/stacks/10811" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(linked["stacks"].as_array().unwrap().len(), 1);
        assert_eq!(
            linked["stacks"][0]["url"],
            "https://github.com/acme/widget/stack/10811"
        );
        // A PR keeps its own array and its own label: the stack did not move
        // the pre-existing shapes.
        let linked: Value = serde_json::from_str(
            &execute(
                "link_ref",
                &store,
                root,
                None,
                "s",
                &json!({ "ref": "https://github.com/acme/widget/pull/27" }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(linked["prs"].as_array().unwrap().len(), 1);
        assert_eq!(linked["prs"][0]["label"], "acme/widget#27");
        assert_eq!(linked["stacks"].as_array().unwrap().len(), 1);
    }

    /// The tool's status field is a CACHE READ, never a fetch. A cold cache
    /// omits the field (no gh at all); a cached failure is `unknown`; a warm
    /// token is the token. The shared `render` is used by all three verbs.
    /// Adding a link asks for exactly one immediate status observation. The
    /// test-only prewarm recorder proves the call happens once; the actual
    /// one-fetch/warm-skip behavior lives in `link_status`'s seam test.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn adding_a_link_requests_exactly_one_immediate_observation() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        let url = "https://github.com/prewarm-call/widget/pull/303";
        let before = crate::link_status::take_prewarm_urls_for_test();
        let listed = execute("link_ref", &store, root, None, "s", &json!({ "ref": url }))
            .await
            .unwrap();
        let after = crate::link_status::take_prewarm_urls_for_test();
        let observation = format!("pr {url}");
        assert_eq!(
            after
                .iter()
                .filter(|recorded| *recorded == &observation)
                .count(),
            1,
            "adding one link must request one observation, not zero or two: before={before:?} after={after:?}"
        );
        assert!(listed.contains(&format!("\"url\":\"{url}\"")));
    }

    /// An IDEMPOTENT re-add keeps the row (and its original position) and
    /// must keep its original add-time baseline too: re-observing the link
    /// would move the baseline past any change between the two adds, and the
    /// watcher would never report it. Only a row the add actually CREATED
    /// asks for an observation.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn readding_a_still_linked_url_keeps_its_original_baseline() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        let url = "https://github.com/readd-call/widget/pull/304";
        let arguments = json!({ "ref": url });
        let _ = crate::link_status::take_prewarm_urls_for_test();
        execute("link_ref", &store, root, None, "s", &arguments)
            .await
            .unwrap();
        let observation = format!("pr {url}");
        assert_eq!(
            crate::link_status::take_prewarm_urls_for_test(),
            vec![observation],
            "a new row asks for exactly one observation"
        );

        // The same URL, again: the row already exists, so the ROW's baseline
        // stays the one captured when it was added.
        execute("link_ref", &store, root, None, "s", &arguments)
            .await
            .unwrap();
        assert!(
            crate::link_status::take_prewarm_urls_for_test().is_empty(),
            "an idempotent re-add must not re-baseline a live link"
        );

        // Unlinked and re-added is a real re-insert: exactly one observation,
        // and it is the baseline of the NEW lifetime.
        execute(
            "unlink_ref",
            &store,
            root,
            None,
            "s",
            &json!({ "ref": url }),
        )
        .await
        .unwrap();
        execute("link_ref", &store, root, None, "s", &arguments)
            .await
            .unwrap();
        assert_eq!(
            crate::link_status::take_prewarm_urls_for_test(),
            vec![format!("pr {url}")],
            "a real re-insert seeds exactly one new baseline"
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn link_views_only_report_an_existing_cached_observation() {
        let store = in_memory_store().await;
        let root = std::path::Path::new("/not-a-repo");
        let ready = "https://github.com/status-probe/widget/pull/301";
        let failed = "https://github.com/status-probe/widget/pull/302";
        let plain = "https://example.com/status-probe/docs";
        for url in [ready, failed, plain] {
            execute("link_ref", &store, root, None, "s", &json!({ "ref": url }))
                .await
                .unwrap();
        }
        // Cold cache: no `status` key, and the tripwire proves no gh call.
        let cold = {
            let _no_gh = crate::link_status::NoGhGuard::arm();
            execute("list_refs", &store, root, None, "s", &json!({}))
                .await
                .unwrap()
        };
        let cold: Value = serde_json::from_str(&cold).unwrap();
        for entry in cold["prs"]
            .as_array()
            .unwrap()
            .iter()
            .chain(cold["links"].as_array().unwrap())
        {
            assert!(
                entry.get("status").is_none(),
                "a cold cache must omit status entirely: {entry}"
            );
        }

        // Warm observations: one token, one failed lookup.
        crate::link_status::seed_for_test(
            "pr",
            ready,
            crate::link_status::status_for_test(crate::link_status::READY, None, Vec::new(), None),
        );
        crate::link_status::seed_for_test("pr", failed, crate::link_status::LinkStatus::unknown());
        let warm = execute("list_refs", &store, root, None, "s", &json!({}))
            .await
            .unwrap();
        let warm: Value = serde_json::from_str(&warm).unwrap();
        let find = |value: &Value, url: &str| {
            value["prs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["url"] == url)
                .and_then(|entry| entry.get("status"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        assert_eq!(find(&warm, ready).as_deref(), Some("ready"));
        assert_eq!(find(&warm, failed).as_deref(), Some("unknown"));
        assert!(
            warm["links"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry.get("status").is_none()),
            "a plain link has no status"
        );
        crate::link_status::forget("s", "pr", ready);
        crate::link_status::forget("s", "pr", failed);
    }
}
