//! Provider model discovery (`GET /api/providers/{name}/models`).
//!
//! One EXPLICIT request fetches exactly one configured provider's
//! `{base_url}/models` and reads the OpenAI-shaped `data[].id` list. It is
//! never background polling: the route is only called by the browser when the
//! user opens/refreshes a provider's model list.
//!
//! Safety boundaries for that single request:
//! - redirects are NOT followed (a 3xx is a failure, the `Location` target is
//!   never contacted);
//! - a fixed timeout and a fixed response-body cap bound time and memory;
//! - an unauthenticated local provider (no configured key) sends no
//!   `Authorization` header at all;
//! - only `http`/`https` endpoints are accepted;
//! - failures are never raw upstream output: every note below is a fixed
//!   short sentence and never carries the upstream body, URL, or key.

use std::collections::HashSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Fixed short notes. These are the ONLY failure/empty text the API returns;
/// upstream bodies, URLs, and credentials never leave this module.
pub(super) const NOTE_UNKNOWN: &str = "该供应商未配置";
pub(super) const NOTE_BAD_CONFIG: &str = "该供应商已配置但无法用于模型发现";
pub(super) const NOTE_UNSUPPORTED: &str = "该供应商不支持模型发现";
pub(super) const NOTE_EMPTY: &str = "供应商未返回任何模型";
pub(super) const NOTE_FAILED: &str = "无法获取供应商模型列表";

/// One discovery request's hard deadline.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound for one `/models` response body. Real catalogs are far below
/// this; the cap only exists so a hostile or broken endpoint cannot make the
/// server buffer an unbounded body.
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// `GET /api/providers` item: name plus whether this server may probe it.
#[derive(Debug, Serialize)]
pub(super) struct ProviderListEntry {
    pub name: String,
    pub discoverable: bool,
}

/// `GET /api/providers/{name}/models` answer. `note` is present when the
/// list is empty or the request failed, so callers can tell an empty catalog
/// apart from a failure through a fixed short sentence.
#[derive(Debug, Serialize)]
pub(super) struct ProviderModelsResponse {
    pub provider: String,
    pub ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl ProviderModelsResponse {
    pub(super) fn new(
        provider: impl Into<String>,
        ids: Vec<String>,
        note: Option<&'static str>,
    ) -> Self {
        Self {
            provider: provider.into(),
            ids,
            note: note.map(str::to_owned),
        }
    }
}

#[derive(Deserialize)]
struct ModelsResponse {
    /// Required: a body without `data` is a malformed answer (failure), not
    /// an empty catalog.
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    #[serde(default)]
    id: Option<String>,
}

/// Fetch one provider's model ids. `Some(ids)` is a completed request — the
/// vector may be empty (the provider reported no models). `None` is any
/// failure (invalid endpoint, transport/timeout, non-success status,
/// oversized body, malformed JSON); the caller maps both to fixed notes.
pub(super) async fn fetch_model_ids(base_url: &str, api_key: &str) -> Option<Vec<String>> {
    let endpoint = models_endpoint(base_url)?;
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .ok()?;
    let mut request = client
        .get(endpoint)
        .header(reqwest::header::ACCEPT, "application/json");
    let api_key = api_key.trim();
    if !api_key.is_empty() {
        request = request.bearer_auth(api_key);
    }
    let mut response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY_BYTES as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    let parsed: ModelsResponse = serde_json::from_slice(&body).ok()?;
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for entry in parsed.data {
        let Some(id) = entry.id else { continue };
        let id = id.trim();
        if id.is_empty() || !seen.insert(id.to_owned()) {
            continue;
        }
        ids.push(id.to_owned());
    }
    Some(ids)
}

/// `{base_url}/models`, accepting only `http`/`https`. A trailing slash on
/// the configured root is trimmed so `/v1/` and `/v1` both produce
/// `/v1/models`.
fn models_endpoint(base_url: &str) -> Option<reqwest::Url> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let url = reqwest::Url::parse(&format!("{base}/models")).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_requires_http_and_appends_models_once() {
        assert_eq!(
            models_endpoint("http://127.0.0.1:9/v1/").unwrap().as_str(),
            "http://127.0.0.1:9/v1/models"
        );
        assert_eq!(
            models_endpoint("https://example.test").unwrap().as_str(),
            "https://example.test/models"
        );
        assert!(models_endpoint("ftp://example.test").is_none());
        assert!(models_endpoint("not a url").is_none());
        assert!(models_endpoint("   ").is_none());
    }
}
