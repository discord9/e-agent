use anyhow::{Context, anyhow, bail};
use axum::body::Bytes;
use base64::Engine;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::agent::{
    AssistantMessage, ImagePart, Message, Model, ModelDeltaKind, ToolCall, ToolSpec, Usage, preview,
};
use crate::codex_auth::CodexAuth;
use crate::model::ImageRejection;

mod ws;

const RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";

/// zstd level for a full-replay ChatGPT Responses HTTP body, matching the
/// official Codex CLI (`zstd::stream::encode_all(body, 3)`). Compression is an
/// upload optimization only: it never changes the JSON the server ends up
/// parsing, and a body that does not shrink is sent as plain JSON.
const ZSTD_COMPRESSION_LEVEL: i32 = 3;

/// Shared transient retry policy for model requests (both the codex wire here
/// and the chat wire in src/model.rs). Three independent layers, matching how
/// far the request got before failing:
///
/// 1. **Connect/timeout** (`CONNECT_RETRY_ATTEMPTS`, 8 attempts, exponential
///    backoff `base * 2^(attempt-1)` — in production 0.5/1/2/4/8/16/32s, a
///    ~63.5s recovery window): only errors where no bytes were exchanged
///    qualify (`is_timeout() || is_connect() || is_request()` — the latter
///    covers TLS-layer send failures such as rustls decrypt errors). Peak-hour
///    network jitter lasting tens of seconds self-heals before a turn fails.
/// 2. **HTTP 403/5xx** (`HTTP_RETRY_ATTEMPTS`, 3 whole-request retries,
///    backoff 0.8/1.6/3.2s): 403 (rate limit) and 5xx (server overload) are
///    transient server-side conditions. The request is an idempotent
///    generation request (no side effects), so re-sending is safe. Other 4xx
///    client errors and 401 auth errors are never retried — retrying a
///    rejected request cannot fix a client bug.
/// 3. **SSE stream decode failures + provider overload terminal error** (same
///    `HTTP_RETRY_ATTEMPTS` budget, see `is_stream_decode_error` and
///    `is_retryable_stream_failure`): a stream cut short mid-flight — an
///    eventsource parse/transport error (e.g. reqwest's "error decoding
///    response body" when the body stream dies) or a data frame that is not
///    valid JSON ("cannot decode ... event") — restarts the whole idempotent
///    request. The Responses wire adds exactly one provider-level terminal
///    error to this budget: the overloaded message "Our servers are currently
///    overloaded." is retried only while the attempt has emitted no visible
///    delta (content/reasoning via `on_delta`); once anything streamed, the
///    error returns instead so the UI/log never shows duplicate fragments.
///    Every other well-formed provider-level terminal event (response.failed /
///    response.incomplete / response.error, chat stream error chunks, any
///    other provider message) is NOT retried.
pub(crate) const CONNECT_RETRY_ATTEMPTS: u32 = 8;
#[cfg(not(test))]
pub(crate) const CONNECT_RETRY_BASE_BACKOFF_MS: u64 = 500;
/// Tests scale the base down (10ms) so exhaustive-retry tests stay fast while
/// still exercising the attempt count and the exponential doubling schedule.
#[cfg(test)]
pub(crate) const CONNECT_RETRY_BASE_BACKOFF_MS: u64 = 10;

/// Whole-request retry budget shared by layers 2 and 3 above (HTTP 403/5xx
/// responses and SSE streams that die mid-flight): 3 attempts with exponential
/// backoff `base * 2^(attempt-1)` — in production 0.8/1.6/3.2s (~5.6s window).
/// Shared with the chat wire in src/model.rs.
pub(crate) const HTTP_RETRY_ATTEMPTS: u32 = 3;
#[cfg(not(test))]
pub(crate) const HTTP_RETRY_BASE_BACKOFF_MS: u64 = 800;
#[cfg(test)]
pub(crate) const HTTP_RETRY_BASE_BACKOFF_MS: u64 = 10;

/// Streaming delta sink shared by both wires' stream consumers
/// (`consume_stream` in this file and in src/model.rs).
pub(crate) type DeltaSink<'a> = Option<&'a mut (dyn for<'b> FnMut(ModelDeltaKind, &'b str) + Send)>;

/// Exponential backoff before retry `attempt` (1-based): `base * 2^(attempt-1)`.
pub(crate) fn retry_backoff_ms(base_ms: u64, attempt: u32) -> u64 {
    base_ms * 2u64.pow(attempt - 1)
}

/// Transient server-side HTTP statuses worth retrying: 403 (rate limit) and
/// any 5xx (overload). Other 4xx client errors and 401 auth errors are not
/// retried.
pub(crate) fn is_retryable_http_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::FORBIDDEN || status.is_server_error()
}

/// True when a stream error means the SSE response was cut short mid-flight:
/// an eventsource parse/transport failure (the transport variant wraps the
/// reqwest body error — e.g. "error decoding response body" when the
/// connection dies mid-stream) or a data frame that is not valid JSON. The
/// request never completed, so re-running the whole idempotent request is
/// safe. Well-formed provider-level errors (response.failed /
/// response.incomplete / response.error and chat stream error chunks) are NOT
/// classified as decode errors; the Responses overloaded terminal error is a
/// separate retry case handled by [`is_retryable_stream_failure`]. The chat
/// wire's typed IncompleteToolCall is included because it is a truncated tool
/// call, not a well-formed provider error; Codex's own
/// incomplete-function-call path stays non-retryable.
pub(crate) fn is_stream_decode_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<eventsource_stream::EventStreamError<reqwest::Error>>()
            || cause.is::<serde_json::Error>()
            || cause.is::<crate::model::IncompleteToolCall>()
    })
}

/// Exact provider message (ChatGPT Responses backend, observed on the `error`
/// SSE event) that marks a transient overload worth retrying. Kept
/// deliberately narrow — never a broad "overloaded" match — so other provider
/// errors stay terminal.
const PROVIDER_OVERLOADED_MESSAGE: &str = "Our servers are currently overloaded";

/// The Responses stream ended with the provider's narrow overloaded terminal
/// error. Carries the full readable error text plus whether this attempt
/// already emitted a visible delta: re-running the request after streamed
/// content would duplicate fragments in the UI/log, so only a delta-free
/// attempt is retryable.
#[derive(Debug)]
struct ProviderOverloaded {
    message: String,
    emitted_delta: bool,
}

impl std::fmt::Display for ProviderOverloaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderOverloaded {}

/// Whether a `consume_stream` failure restarts the whole request within the
/// `HTTP_RETRY_ATTEMPTS` budget: a mid-flight decode failure (unchanged
/// semantics) or the provider overloaded terminal error only when this
/// attempt has not streamed any visible delta to `on_delta`.
fn is_retryable_stream_failure(error: &anyhow::Error) -> bool {
    if is_stream_decode_error(error) {
        return true;
    }
    matches!(
        error.downcast_ref::<ProviderOverloaded>(),
        Some(overloaded) if !overloaded.emitted_delta
    )
}

/// Which Responses dialect a [`CodexModel`] speaks. Exactly two concrete
/// wires, no adapter layer: the ChatGPT subscription backend (Codex headers,
/// account id, OAuth token refresh) and a plain API-key Responses endpoint
/// reached through a provider `base_url`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResponsesWire {
    ChatGpt,
    ApiKey,
}

impl ResponsesWire {
    /// Diagnostics label. The API-key wire never says "ChatGPT": a 401 or a
    /// broken stream there is a provider/key problem, not a subscription one.
    fn label(self) -> &'static str {
        match self {
            Self::ChatGpt => "ChatGPT Responses",
            Self::ApiKey => "Responses API",
        }
    }
}

/// How a [`CodexModel`] authenticates. The subscription variant keeps the
/// existing OAuth/account-id/refresh behavior; the API-key variant sends a
/// plain Bearer header when the key is non-empty and never refreshes.
#[derive(Clone)]
enum ResponsesAuth {
    ChatGpt(CodexAuth),
    ApiKey { api_key: String },
}

/// The single persistent Responses WebSocket of one `CodexModel` instance.
/// The connection is moved out across awaits; cancellation or any error drops
/// it instead of sharing or persisting it.
struct WsState {
    connection: ws::Connection,
    /// Digest of the handshake identity (endpoint, account, auth material,
    /// session). Any change requires dropping this socket and opening a new
    /// one instead of reusing the old authenticated handshake.
    handshake: [u8; 32],
    /// Continuation proof for the response most recently completed on this
    /// connection. `None` means the next request must be a full request.
    continuation: Option<WsContinuation>,
}

/// What the last completed response on this connection proved. A rolling
/// SHA-256 over the full-wire input plus the canonical replay items replaces
/// a second copy of the wire input (which can contain large base64 images).
struct WsContinuation {
    response_id: String,
    /// Number of full-wire input items covered by `prefix_digest`: the
    /// request that produced `response_id` plus its replay items.
    prefix_len: usize,
    /// SHA-256 chain over those items, in order.
    prefix_digest: [u8; 32],
    /// Model/instructions/tools/identity fingerprint; any change forces a
    /// full request.
    request: [u8; 32],
}

pub struct CodexModel {
    client: reqwest::Client,
    auth: ResponsesAuth,
    model: String,
    pub(crate) reasoning_effort: Option<String>,
    endpoint: String,
    /// Whether the model accepts image input (responses wire builds
    /// `input_image` parts only for vision-capable models).
    vision: bool,
    /// Global content-addressed image store (see `agent::image_store_dir`).
    image_store: Option<PathBuf>,
    /// Session-scoped prompt cache key for the ChatGPT Responses wire only:
    /// a short opaque hash of the bound session request identity (never the
    /// raw path or session name). `None` until an identity is bound and
    /// always `None` on the public API-key Responses wire.
    prompt_cache_key: Option<String>,
    /// zstd-compress the HTTP POST body. Opted into only for the official
    /// ChatGPT Codex endpoint (never the API-key wire, a custom `base_url`,
    /// the WebSocket frames, or Chat); no user configuration.
    zstd_http: bool,
    /// Images actually encoded as `input_image` parts on the last successful
    /// request (wire order, missing store files excluded). Recorded during
    /// request assembly and exposed to the agent through
    /// [`Model::wire_request_images`]; never reconstructed from the store.
    last_request_images: Vec<ImagePart>,
    /// ChatGPT Responses WebSocket transport state. Always `None` on the
    /// public API-key wire and before the first turn. Boxed to keep
    /// `ConfiguredModelKind` small.
    ws: Option<Box<WsState>>,
    /// Sticky per-instance fallback: a failed WebSocket handshake means this
    /// model instance uses HTTP SSE for the rest of its life instead of
    /// retrying the same failing upgrade every turn.
    ws_disabled: bool,
}

/// A clone is a new model instance: it inherits configuration and the sticky
/// HTTP fallback decision but never the live socket or continuation.
impl Clone for CodexModel {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            auth: self.auth.clone(),
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            endpoint: self.endpoint.clone(),
            vision: self.vision,
            image_store: self.image_store.clone(),
            prompt_cache_key: self.prompt_cache_key.clone(),
            zstd_http: self.zstd_http,
            last_request_images: self.last_request_images.clone(),
            ws: None,
            ws_disabled: self.ws_disabled,
        }
    }
}

impl CodexModel {
    pub fn new(
        auth: CodexAuth,
        model: String,
        reasoning_effort: Option<String>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(600))
                .build()?,
            auth: ResponsesAuth::ChatGpt(auth),
            model,
            reasoning_effort,
            endpoint: RESPONSES_URL.into(),
            vision: false,
            image_store: crate::agent::image_store_dir(),
            prompt_cache_key: None,
            zstd_http: true,
            last_request_images: Vec::new(),
            ws: None,
            ws_disabled: false,
        })
    }

    /// A public Responses endpoint behind a provider `base_url`: requests go
    /// to `{base_url}/responses` (trailing slashes trimmed) with
    /// `Authorization: Bearer <key>` only when the key is non-empty. No
    /// Codex-specific headers, no OAuth load and no 401 refresh — the
    /// ChatGPT subscription wire above is unchanged.
    pub fn api_key(
        base_url: &str,
        api_key: String,
        model: String,
        reasoning_effort: Option<String>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(600))
                .build()?,
            auth: ResponsesAuth::ApiKey { api_key },
            model,
            reasoning_effort,
            endpoint: format!("{}/responses", base_url.trim_end_matches('/')),
            vision: false,
            image_store: crate::agent::image_store_dir(),
            prompt_cache_key: None,
            zstd_http: false,
            last_request_images: Vec::new(),
            ws: None,
            ws_disabled: false,
        })
    }

    fn wire(&self) -> ResponsesWire {
        match self.auth {
            ResponsesAuth::ChatGpt(_) => ResponsesWire::ChatGpt,
            ResponsesAuth::ApiKey { .. } => ResponsesWire::ApiKey,
        }
    }

    /// Mark the model as vision-capable so user messages with attached
    /// images pass the vision gate.
    pub fn with_vision(mut self, vision: bool) -> Self {
        self.vision = vision;
        self
    }

    #[cfg(test)]
    fn with_image_store(mut self, store: PathBuf) -> Self {
        self.image_store = Some(store);
        self
    }

    #[cfg(test)]
    fn with_endpoint(auth: CodexAuth, endpoint: String) -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(2))
                .build()
                .unwrap(),
            auth: ResponsesAuth::ChatGpt(auth),
            model: "codex".into(),
            reasoning_effort: Some("high".into()),
            endpoint,
            vision: false,
            image_store: crate::agent::image_store_dir(),
            prompt_cache_key: None,
            zstd_http: false,
            last_request_images: Vec::new(),
            ws: None,
            ws_disabled: false,
        }
    }

    /// Test constructor for the ChatGPT wire whose loopback endpoint asks for
    /// the same zstd HTTP body the official endpoint gets; every other
    /// existing mock keeps plain JSON through [`CodexModel::with_endpoint`].
    #[cfg(test)]
    fn with_zstd_endpoint(auth: CodexAuth, endpoint: String) -> Self {
        Self {
            zstd_http: true,
            ..Self::with_endpoint(auth, endpoint)
        }
    }

    /// Test constructor for the API-key wire: the production
    /// [`CodexModel::api_key`] with a short client timeout.
    #[cfg(test)]
    fn with_api_key_endpoint(base_url: &str, api_key: &str) -> Self {
        let mut model = Self::api_key(
            base_url,
            api_key.to_owned(),
            "codex".into(),
            Some("high".into()),
        )
        .unwrap();
        model.client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();
        model
    }

    /// HTTP URL for the configured endpoint. A test (or a WS-only custom
    /// endpoint) may set `ws://`/`wss://`; the full fallback then talks to the
    /// same authority and path over `http://`/`https://`.
    fn http_endpoint(&self) -> String {
        if let Some(rest) = self.endpoint.strip_prefix("ws://") {
            format!("http://{rest}")
        } else if let Some(rest) = self.endpoint.strip_prefix("wss://") {
            format!("https://{rest}")
        } else {
            self.endpoint.clone()
        }
    }

    /// WebSocket URL for the configured endpoint. `https://` (the production
    /// ChatGPT backend) derives `wss://`; explicit `ws://`/`wss://` endpoints
    /// are used as-is. A plain `http://` endpoint never attempts an upgrade,
    /// so existing custom HTTP test endpoints and local shims stay HTTP-only.
    fn websocket_endpoint(&self) -> Option<String> {
        ws::url(&self.endpoint)
    }

    /// The persistent WebSocket is used only for a ChatGPT Responses session
    /// whose prompt cache key is bound, with no proxy configured that the
    /// direct socket cannot reuse, and after no handshake has failed.
    fn ws_eligible(&self) -> bool {
        self.wire() == ResponsesWire::ChatGpt
            && self.prompt_cache_key.is_some()
            && !self.ws_disabled
            && self.websocket_endpoint().is_some()
            && !ws_endpoint_uses_unusable_proxy(&self.endpoint)
    }

    async fn auth_tokens(&self, refresh: bool) -> anyhow::Result<(Option<String>, Option<String>)> {
        match &self.auth {
            ResponsesAuth::ChatGpt(auth) => {
                let (access_token, account_id) = if refresh {
                    auth.access_token_and_account().await?
                } else {
                    auth.current_access_token_and_account().await?
                };
                Ok((Some(access_token), Some(account_id)))
            }
            // Bearer only for a non-empty key: an unauthenticated local
            // Responses shim (vLLM/Ollama) gets the same treatment as the
            // chat wire, and no Codex-specific header is ever sent.
            ResponsesAuth::ApiKey { api_key } => {
                Ok(((!api_key.is_empty()).then(|| api_key.clone()), None))
            }
        }
    }

    /// One POST attempt with the body form currently selected by `bodies`.
    async fn send_once(
        &self,
        request: &ResponsesRequest<'_>,
        bodies: &HttpBodies,
        bearer: Option<&str>,
        account_id: Option<&str>,
    ) -> reqwest::Result<reqwest::Response> {
        let mut builder = self
            .client
            .post(self.http_endpoint())
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        // The same `Accept`/`Content-Type` headers as the plain JSON POST;
        // only `Content-Encoding` and the bytes differ. A `Bytes` clone shares
        // the allocation, so an attempt never copies the body.
        builder = match &bodies.zstd {
            Some(compressed) => builder
                .header(reqwest::header::CONTENT_ENCODING, "zstd")
                .body(compressed.clone()),
            None => builder.body(bodies.json.clone()),
        };
        for (name, value) in request_header_pairs(request, bearer, account_id) {
            builder = builder.header(name, value);
        }
        builder.send().await
    }

    /// POST one Responses request. Connection/timeout failures use the
    /// `CONNECT_RETRY_ATTEMPTS` budget; an explicit HTTP 415 for the zstd body
    /// is not a connection failure: it clears `zstd` and resends the plain
    /// JSON once, even when the budget is already exhausted. A second 415 is
    /// returned as a normal HTTP error.
    async fn send(
        &self,
        request: &ResponsesRequest<'_>,
        bodies: &mut HttpBodies,
        refresh: bool,
    ) -> anyhow::Result<(reqwest::Response, Option<String>)> {
        let (bearer, account_id) = self.auth_tokens(refresh).await?;
        let label = self.wire().label();
        let mut failures = 0u32;
        loop {
            match self
                .send_once(request, bodies, bearer.as_deref(), account_id.as_deref())
                .await
            {
                Ok(response) => {
                    // An explicit 415 means the endpoint does not accept this
                    // `Content-Encoding: zstd`: remove the compressed body and
                    // resend plain JSON once. This does not consume the
                    // connection-failure budget, and `take()` makes a second
                    // 415 return normally instead of looping.
                    if response.status() == reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE
                        && bodies.zstd.take().is_some()
                    {
                        continue;
                    }
                    return Ok((response, bearer));
                }
                Err(error)
                    if failures + 1 < CONNECT_RETRY_ATTEMPTS
                        && (error.is_timeout() || error.is_connect() || error.is_request()) =>
                {
                    failures += 1;
                    tokio::time::sleep(Duration::from_millis(retry_backoff_ms(
                        CONNECT_RETRY_BASE_BACKOFF_MS,
                        failures,
                    )))
                    .await;
                }
                Err(error) => return Err(error).context(format!("{label} request failed")),
            }
        }
    }
}

/// Short opaque cache key for a session's request identity: a domain-
/// separated SHA-256 digest truncated to 32 hex chars. The raw identity is
/// never sent, so no local path or user-given session name can leak.
fn prompt_cache_key(session_id: &str) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"e-agent:codex-prompt-cache-key\0");
    hasher.update(session_id.as_bytes());
    let digest = hasher.finalize();
    digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// All non-`Accept` headers of a ChatGPT Responses request. Shared by the
/// HTTP wire and the WebSocket handshake so both authenticate identically.
fn request_header_pairs(
    request: &ResponsesRequest<'_>,
    bearer: Option<&str>,
    account_id: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut headers = Vec::new();
    if let Some(bearer) = bearer {
        headers.push(("Authorization", format!("Bearer {bearer}")));
    }
    // Mirror the body's session-scoped `prompt_cache_key` into the two
    // ChatGPT Responses headers. The key is `None` on the API-key wire and
    // until a session identity is bound, so nothing is sent there.
    if let Some(key) = request.prompt_cache_key.as_deref() {
        headers.push(("session-id", key.to_string()));
        headers.push(("x-client-request-id", key.to_string()));
    }
    if let Some(account_id) = account_id {
        headers.push(("ChatGPT-Account-ID", account_id.to_string()));
        headers.push(("originator", "codex_cli_rs".to_string()));
        headers.push(("User-Agent", "codex_cli_rs/0.0.0 (e-agent)".to_string()));
    }
    headers
}

/// Wire bodies of one Responses HTTP POST, built once per turn from shared
/// `Bytes`: `json` is the full request exactly as serialized and `zstd` its
/// level-3 form, kept only when compression actually shrinks it. Retries and
/// clones share one allocation, so neither serialization nor compression
/// repeats and no attempt copies the body. `zstd: None` also records that a
/// server already refused the compressed body.
struct HttpBodies {
    json: Bytes,
    zstd: Option<Bytes>,
}

impl HttpBodies {
    /// Only serialization can fail: a failed or useless compression just
    /// leaves `zstd` empty, so the request goes out as the plain JSON.
    fn new(request: &ResponsesRequest<'_>, compress: bool) -> anyhow::Result<Self> {
        let json = Bytes::from(serde_json::to_vec(request).context("serialize request")?);
        let zstd = if compress {
            zstd::stream::encode_all(&json[..], ZSTD_COMPRESSION_LEVEL)
                .ok()
                .map(Bytes::from)
                // A body that does not shrink is never sent larger than plain JSON.
                .filter(|compressed| compressed.len() < json.len())
        } else {
            None
        };
        Ok(Self { json, zstd })
    }
}

/// A WebSocket upgrade bypasses reqwest's proxy support. When any proxy
/// environment variable is configured, keep the HTTP SSE transport unless
/// the target is loopback (which never needs a proxy).
fn ws_endpoint_uses_unusable_proxy(endpoint: &str) -> bool {
    let proxy_configured = [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    if !proxy_configured {
        return false;
    }
    let Ok(url) = url::Url::parse(endpoint) else {
        return true;
    };
    let loopback = url.host_str().is_some_and(|host| {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    !loopback
}

#[async_trait::async_trait]
impl Model for CodexModel {
    /// Bind the session-scoped prompt cache key derived from the stable
    /// request identity. Only the ChatGPT Responses wire uses it.
    fn set_request_session_id(&mut self, id: &str) {
        if self.wire() == ResponsesWire::ChatGpt {
            self.prompt_cache_key = Some(prompt_cache_key(id));
        }
    }

    fn name(&self) -> &str {
        &self.model
    }

    fn supports_vision(&self) -> bool {
        self.vision
    }

    fn wire_request_images(&self, _messages: &[Message]) -> Vec<ImagePart> {
        self.last_request_images.clone()
    }

    async fn complete(
        &mut self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.complete_request(messages, tools, false, on_delta)
            .await
    }

    async fn complete_with_prefix(
        &mut self,
        messages: &[Message],
        tools: &[ToolSpec],
        has_static_prefix: bool,
        on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        self.complete_request(messages, tools, has_static_prefix, on_delta)
            .await
    }
}

impl CodexModel {
    async fn complete_request(
        &mut self,
        messages: &[Message],
        tools: &[ToolSpec],
        has_static_prefix: bool,
        mut on_delta: DeltaSink<'_>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        crate::agent::ensure_vision_supported(&self.model, self.vision, messages)?;
        let wire = self.wire();
        // Resolve WebSocket eligibility and auth before building the request:
        // the request borrows only `model`/`reasoning_effort`, leaving the
        // WebSocket state disjoint for the mutable take-out.
        let ws_eligible = self.ws_eligible();
        let ws_url = self.websocket_endpoint();
        let ws_auth = if ws_eligible {
            Some(self.auth_tokens(true).await?)
        } else {
            None
        };
        let mut request = ResponsesRequest::from_internal(
            &self.model,
            self.reasoning_effort.as_deref(),
            wire,
            messages,
            tools,
            self.image_store.as_deref(),
            has_static_prefix,
        );
        if wire == ResponsesWire::ChatGpt {
            request.prompt_cache_key = self.prompt_cache_key.clone();
        }
        if let (true, Some(url), Some((bearer, account_id))) = (ws_eligible, ws_url, ws_auth) {
            match ws::complete(
                &mut self.ws,
                &mut self.ws_disabled,
                &url,
                &request,
                bearer,
                account_id,
                &mut on_delta,
            )
            .await
            {
                ws::Outcome::Complete { message, usage } => {
                    self.last_request_images = request.encoded_images.clone();
                    return Ok((message, usage));
                }
                ws::Outcome::Fatal(error) => return Err(error),
                ws::Outcome::Fallback => {}
            }
        }
        // Serialize the request once, and zstd-compress it once on the
        // official ChatGPT endpoint: every retry below reuses these exact
        // bytes instead of re-serializing or re-compressing the full replay.
        let mut bodies = HttpBodies::new(&request, self.zstd_http)?;

        // Whole-request retry loop: HTTP 403/5xx responses, SSE streams cut
        // short mid-flight, and the Responses provider's overloaded terminal
        // error on a delta-free attempt all restart the idempotent request
        // (see is_retryable_http_status / is_retryable_stream_failure).
        // Connect/timeout errors never reach this loop — send() already
        // exhausted CONNECT_RETRY_ATTEMPTS and returned. The API-key wire
        // keeps its existing decode retry; on the ChatGPT wire a visible
        // text/reasoning delta forbids that retry. An overloaded error after
        // a visible delta is not retried either, so nothing is duplicated.
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let (mut response, rejected_access_token) =
                self.send(&request, &mut bodies, true).await?;
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                match &self.auth {
                    // The subscription path keeps its established refresh.
                    ResponsesAuth::ChatGpt(auth) => {
                        auth.refresh_after_unauthorized(
                            rejected_access_token.as_deref().unwrap_or_default(),
                        )
                        .await?;
                        response = self.send(&request, &mut bodies, false).await?.0;
                    }
                    // An API-key endpoint has no refresh: report the rejected
                    // key, never a login/subscription problem.
                    ResponsesAuth::ApiKey { .. } => {
                        let body = response.text().await.unwrap_or_default();
                        bail!(
                            "Responses API rejected the API key (HTTP 401); check the provider's `api_key_file` / `api_key_env`: {}",
                            preview(&body, 500)
                        );
                    }
                }
            }
            let status = response.status();
            // Only a 4xx can be an image rejection: read its body here so a
            // qualifying rejection bypasses the transient 403/5xx retry loop
            // (and reaches the runner's one-shot recovery). The 401 refresh
            // above keeps its established order; every other status keeps
            // the existing retry-before-body path.
            if status.is_client_error() {
                let body = response.text().await.unwrap_or_default();
                if let Some(rejection) = ImageRejection::classify(status, &body, messages) {
                    return Err(anyhow::Error::new(rejection));
                }
                if is_retryable_http_status(status) && attempt < HTTP_RETRY_ATTEMPTS {
                    tokio::time::sleep(Duration::from_millis(retry_backoff_ms(
                        HTTP_RETRY_BASE_BACKOFF_MS,
                        attempt,
                    )))
                    .await;
                    continue;
                }
                bail!(
                    "{} returned HTTP {status}: {}",
                    wire.label(),
                    preview(&body, 500)
                );
            }
            if is_retryable_http_status(status) && attempt < HTTP_RETRY_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(retry_backoff_ms(
                    HTTP_RETRY_BASE_BACKOFF_MS,
                    attempt,
                )))
                .await;
                continue;
            }
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                bail!(
                    "{} returned HTTP {status}: {}",
                    wire.label(),
                    preview(&body, 500)
                );
            }
            let (result, emitted_visible) = consume_stream(response, &mut on_delta, wire).await;
            match result {
                Ok(result) => {
                    self.last_request_images = request.encoded_images.clone();
                    return Ok(result);
                }
                Err(error)
                    if attempt < HTTP_RETRY_ATTEMPTS
                        && is_retryable_stream_failure(&error)
                        && !(wire == ResponsesWire::ChatGpt
                            && emitted_visible
                            && is_stream_decode_error(&error)) =>
                {
                    tokio::time::sleep(Duration::from_millis(retry_backoff_ms(
                        HTTP_RETRY_BASE_BACKOFF_MS,
                        attempt,
                    )))
                    .await;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// One Responses stream's accumulated output. Shared by the HTTP SSE reader
/// and the WebSocket reader so both wires interpret provider events
/// identically.
#[derive(Default)]
struct StreamAccumulator {
    content: String,
    reasoning: String,
    calls: Vec<ToolCall>,
    usage: Option<Usage>,
    completed: bool,
    emitted_delta: bool,
    response_id: Option<String>,
    /// `response.output_item.done` items, in stream order. Official Codex
    /// accumulates these for continuation; the terminal `response.output`
    /// may be absent.
    done_items: Vec<Value>,
    /// Terminal `response.output`, when the provider includes it.
    terminal_output: Option<Vec<Value>>,
    /// Capture output items for the WebSocket continuation proof. HTTP SSE
    /// leaves this false and never clones output payloads.
    capture_output: bool,
}

impl StreamAccumulator {
    fn handle_event(
        &mut self,
        value: &Value,
        fallback_kind: &str,
        wire: ResponsesWire,
        on_delta: &mut DeltaSink<'_>,
    ) -> anyhow::Result<()> {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(fallback_kind);
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    self.content.push_str(delta);
                    if let Some(callback) = on_delta {
                        callback(ModelDeltaKind::Content, delta);
                        self.emitted_delta = true;
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    self.reasoning.push_str(delta);
                    if let Some(callback) = on_delta {
                        callback(ModelDeltaKind::Reasoning, delta);
                        self.emitted_delta = true;
                    }
                }
            }
            "response.reasoning_summary_part.added" if !self.reasoning.is_empty() => {
                self.reasoning.push_str("\n\n");
                if let Some(callback) = on_delta {
                    callback(ModelDeltaKind::Reasoning, "\n\n");
                    self.emitted_delta = true;
                }
            }
            "response.output_item.done" => {
                let item = value.get("item").unwrap_or(value);
                // Keep the raw item only for the WS continuation proof.
                // Reasoning items are filtered later and never replayed.
                if self.capture_output {
                    self.done_items.push(item.clone());
                }
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                    if id.is_empty() || name.is_empty() {
                        bail!("{} returned an incomplete function call", wire.label());
                    }
                    self.calls.push(ToolCall {
                        id: id.into(),
                        name: name.into(),
                        arguments: arguments.into(),
                    });
                }
            }
            "response.completed" => {
                let response = value.get("response").unwrap_or(value);
                if self.capture_output
                    && let Some(id) = response.get("id").and_then(Value::as_str)
                {
                    self.response_id = Some(id.to_owned());
                }
                if self.capture_output
                    && let Some(output) = response.get("output")
                    && !output.is_null()
                {
                    let Some(output) = output.as_array() else {
                        bail!("Responses WebSocket terminal output is not an array");
                    };
                    self.terminal_output = Some(output.clone());
                }
                self.usage = response_usage(response, wire)?;
                self.completed = true;
            }
            "response.failed" | "response.incomplete" | "error" | "response.error" => {
                let message = provider_error(value);
                if message.contains(PROVIDER_OVERLOADED_MESSAGE) {
                    return Err(anyhow::Error::new(ProviderOverloaded {
                        message: format!("{} {kind}: {message}", wire.label()),
                        emitted_delta: self.emitted_delta,
                    }));
                }
                bail!("{} {kind}: {message}", wire.label())
            }
            _ => {}
        }
        Ok(())
    }

    fn take_message(&mut self) -> AssistantMessage {
        AssistantMessage {
            content: (!self.content.is_empty()).then(|| std::mem::take(&mut self.content)),
            tool_calls: std::mem::take(&mut self.calls),
            reasoning: (!self.reasoning.is_empty()).then(|| std::mem::take(&mut self.reasoning)),
        }
    }

    fn finish(mut self, wire: ResponsesWire) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        if !self.completed {
            bail!("{} stream ended before response.completed", wire.label());
        }
        let message = self.take_message();
        Ok((message, self.usage))
    }
}

/// Text/function calls recovered from one ordered output-item list (`done`
/// events or the terminal `response.output`). Reasoning items are ignored.
#[derive(Default)]
struct OutputSummary {
    text: String,
    calls: Vec<ToolCall>,
}

fn summarize_output(items: &[Value]) -> anyhow::Result<OutputSummary> {
    let mut summary = OutputSummary::default();
    let mut saw_call = false;
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {}
            Some("message") => {
                if saw_call {
                    bail!("Responses WebSocket returned a message after a function call");
                }
                if item.get("role").and_then(Value::as_str) != Some("assistant") {
                    bail!("Responses WebSocket returned a non-assistant message item");
                }
                let Some(content) = item.get("content").and_then(Value::as_array) else {
                    bail!("Responses WebSocket returned a message without content");
                };
                for part in content {
                    match part.get("type").and_then(Value::as_str) {
                        Some("output_text") => {
                            let Some(text) = part.get("text").and_then(Value::as_str) else {
                                bail!(
                                    "Responses WebSocket returned an output_text part without text"
                                );
                            };
                            summary.text.push_str(text);
                        }
                        _ => bail!("Responses WebSocket returned unsupported message content"),
                    }
                }
            }
            Some("function_call") => {
                saw_call = true;
                let Some(id) = item.get("call_id").and_then(Value::as_str) else {
                    bail!("Responses WebSocket returned a function call without call_id");
                };
                let Some(name) = item.get("name").and_then(Value::as_str) else {
                    bail!("Responses WebSocket returned a function call without a name");
                };
                let Some(arguments) = item.get("arguments").and_then(Value::as_str) else {
                    bail!("Responses WebSocket returned a function call without arguments");
                };
                if id.is_empty() || name.is_empty() {
                    bail!("Responses WebSocket returned an incomplete function call");
                }
                summary.calls.push(ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: arguments.into(),
                });
            }
            Some(other) => bail!("Responses WebSocket returned unsupported output item {other}"),
            None => bail!("Responses WebSocket returned an output item without a type"),
        }
    }
    Ok(summary)
}

/// Every observed call must match a distinct terminal call (call_id, name and
/// arguments). Terminal calls may extend the observed list.
fn calls_fit(done: &[ToolCall], terminal: &[ToolCall]) -> bool {
    let mut used = vec![false; terminal.len()];
    for call in done {
        let mut matched = false;
        for (index, candidate) in terminal.iter().enumerate() {
            if !used[index] && candidate == call {
                used[index] = true;
                matched = true;
                break;
            }
        }
        if !matched {
            return false;
        }
    }
    true
}

impl StreamAccumulator {
    /// Reconcile streamed deltas, `response.output_item.done`, and the terminal
    /// `response.output` before returning a WS success. The terminal output is
    /// complete; done items and deltas are prefixes/subsets that must agree with
    /// it. Missing suffixes are filled from the terminal, while contradictions
    /// fail explicitly instead of returning an empty/partial success.
    fn reconcile_output(&mut self) -> anyhow::Result<()> {
        if !self.capture_output {
            return Ok(());
        }
        let done = summarize_output(&self.done_items)?;
        let streamed = std::mem::take(&mut self.content);
        let (text, calls) = match self.terminal_output.as_deref() {
            Some(items) => {
                let terminal = summarize_output(items)?;
                if !streamed.is_empty() && !terminal.text.starts_with(streamed.as_str()) {
                    bail!("Responses WebSocket text deltas disagree with the completed output");
                }
                if !done.text.is_empty() && !terminal.text.starts_with(done.text.as_str()) {
                    bail!(
                        "Responses WebSocket streamed output text disagrees with the terminal response"
                    );
                }
                if !calls_fit(&done.calls, &terminal.calls) {
                    bail!(
                        "Responses WebSocket streamed function calls disagree with the terminal response"
                    );
                }
                (terminal.text, terminal.calls)
            }
            None => {
                let text = if done.text.is_empty() {
                    streamed
                } else {
                    if !streamed.is_empty() && !done.text.starts_with(streamed.as_str()) {
                        bail!("Responses WebSocket text deltas disagree with the completed output");
                    }
                    done.text
                };
                (text, done.calls)
            }
        };
        self.content = text;
        self.calls = calls;
        Ok(())
    }
}

/// Consume an SSE response stream, accumulating content / reasoning / tool
/// calls / usage into an assistant message. Returns the result plus whether a
/// visible delta was emitted, so the caller can decide retryability
/// (`is_retryable_stream_failure`) without replaying shown fragments.
async fn consume_stream(
    response: reqwest::Response,
    on_delta: &mut DeltaSink<'_>,
    wire: ResponsesWire,
) -> (anyhow::Result<(AssistantMessage, Option<Usage>)>, bool) {
    let mut accumulator = StreamAccumulator::default();
    let mut events = response.bytes_stream().eventsource();
    while let Some(event) = events.next().await {
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                let error = anyhow::Error::new(error)
                    .context(format!("cannot parse {} event", wire.label()));
                return (Err(error), accumulator.emitted_delta);
            }
        };
        if event.data == "[DONE]" {
            break;
        }
        let value: Value = match serde_json::from_str(&event.data) {
            Ok(value) => value,
            Err(error) => {
                let error = anyhow::Error::new(error)
                    .context(format!("cannot decode {} event", wire.label()));
                return (Err(error), accumulator.emitted_delta);
            }
        };
        if let Err(error) = accumulator.handle_event(&value, event.event.as_str(), wire, on_delta) {
            return (Err(error), accumulator.emitted_delta);
        }
    }
    let emitted = accumulator.emitted_delta;
    (accumulator.finish(wire), emitted)
}

/// Read the token usage of a `response.completed` payload into the
/// canonical [`Usage`]. OpenAI-compatible optional fields are parsed
/// best-effort: `input_tokens_details.cached_tokens` (cache hits),
/// `output_tokens_details.reasoning_tokens` (reasoning COUNT only — never
/// reasoning text) and the response-level `finish_reason`, if present;
/// absent fields stay `None`.
fn response_usage(response: &Value, wire: ResponsesWire) -> anyhow::Result<Option<Usage>> {
    let Some(value) = response.get("usage") else {
        return Ok(None);
    };
    let input_tokens = value
        .get("input_tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("{} completed without input token usage", wire.label()))?;
    let output_tokens = value
        .get("output_tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("{} completed without output token usage", wire.label()))?;
    let cached = value
        .get("input_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64);
    Ok(Some(Usage {
        input_tokens,
        output_tokens,
        cache_hit_tokens: cached,
        // Best-effort cache-miss estimate: total input minus cached tokens
        // (only when the provider reported a cached count).
        cache_miss_tokens: cached.map(|cached| input_tokens.saturating_sub(cached)),
        reasoning_tokens: value
            .get("output_tokens_details")
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(Value::as_u64),
        finish_reason: response
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }))
}

fn provider_error(value: &Value) -> String {
    value
        .get("error")
        .and_then(|v| v.get("message"))
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| response.get("error"))
                .and_then(|error| error.get("message"))
        })
        .or_else(|| value.get("message"))
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| response.get("message"))
        })
        .and_then(Value::as_str)
        .map(|v| preview(v, 500))
        .unwrap_or_else(|| preview(&value.to_string(), 500))
}

#[derive(Serialize)]
struct ResponsesRequest<'a> {
    model: &'a str,
    /// Session-scoped cache key: ChatGPT Responses only (`None` on the
    /// public API-key Responses wire and when no session identity is bound).
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    input: Vec<Value>,
    tools: Vec<Value>,
    tool_choice: &'static str,
    parallel_tool_calls: bool,
    store: bool,
    stream: bool,
    include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Value>,
    /// Images actually encoded as `input_image` parts while building
    /// `input`, in wire order. A missing store file becomes an input_text
    /// placeholder and is not listed. `#[serde(skip)]`: internal bookkeeping
    /// for [`Model::wire_request_images`], never wire data.
    #[serde(skip)]
    encoded_images: Vec<ImagePart>,
    /// Whether messages carried image references (including store-missing
    /// placeholders that HTTP image rejection also considers). Internal
    /// bookkeeping for the WS image-recovery fallback; never wire data.
    #[serde(skip)]
    has_image_refs: bool,
}

impl<'a> ResponsesRequest<'a> {
    fn from_internal(
        model: &'a str,
        reasoning_effort: Option<&str>,
        wire: ResponsesWire,
        messages: &[Message],
        tools: &[ToolSpec],
        image_store: Option<&Path>,
        has_static_prefix: bool,
    ) -> Self {
        // `has_static_prefix` is the Agent's structured marker
        // (`Agent::context_prefix.is_some()`); the full message list always
        // begins with that synthetic System item when the marker is set.
        // Only the ChatGPT wire separates it, and only from the marked
        // first item — never by content or from an unmarked first System.
        let (static_prefix, body_messages) = if wire == ResponsesWire::ChatGpt && has_static_prefix
        {
            match messages.split_first() {
                Some((Message::System { content }, rest)) => (Some(content.as_str()), rest),
                _ => (None, messages),
            }
        } else {
            (None, messages)
        };
        let systems = body_messages
            .iter()
            .filter_map(|message| match message {
                Message::System { content } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let instructions = match (wire, systems.is_empty()) {
            (ResponsesWire::ChatGpt, true) => None,
            _ => Some(systems.join("\n\n")),
        };
        let has_image_refs = messages.iter().any(|message| match message {
            Message::User { images, .. } | Message::Tool { images, .. } => !images.is_empty(),
            Message::System { .. } | Message::Assistant(_) => false,
        });
        let mut encoded_images = Vec::new();
        let mut input = Vec::new();
        if let Some(prefix) = static_prefix {
            input.push(json!({"type":"message","role":"developer","content":[{"type":"input_text","text":prefix}]}));
        }
        input.extend(body_messages.iter().filter_map(|message| match message {
            Message::System { .. } => None,
            // A user message with attached images appends `input_image` parts
            // (image_url is a BARE STRING here, unlike the chat wire's object
            // form). A missing store file degrades to a text placeholder part
            // and is not recorded as an encoded image.
            Message::User { content, images } => {
                let mut parts = vec![json!({"type":"input_text","text":content})];
                for image in images {
                    match crate::agent::load_image_bytes(image_store, &image.hash) {
                        Some(bytes) => {
                            parts.push(json!({"type":"input_image","image_url":format!("data:{};base64,{}", image.mime, base64::engine::general_purpose::STANDARD.encode(bytes))}));
                            encoded_images.push(image.clone());
                        }
                        None => parts.push(json!({"type":"input_text","text":format!("[image missing: {}]", image.hash)})),
                    }
                }
                Some(json!({"type":"message","role":"user","content":parts}))
            }
            // Replayed assistant text: the subscription backend keeps the
            // output_text array form, while a public Responses endpoint gets
            // the legal "easy input message" form (a plain string), which
            // does not demand output-item id/status fields on replay.
            Message::Assistant(message) => {
                let mut items = Vec::new();
                if let Some(content) = &message.content {
                    items.push(match wire {
                        ResponsesWire::ChatGpt => json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":content}]}),
                        ResponsesWire::ApiKey => json!({"type":"message","role":"assistant","content":content}),
                    });
                }
                items.extend(message.tool_calls.iter().map(|call| json!({"type":"function_call","name":call.name,"arguments":call.arguments,"call_id":call.id})));
                Some(Value::Array(items))
            }
            // A tool result with attached images is encoded natively as a
            // `function_call_output` whose `output` is an ARRAY of
            // `input_text` + `input_image` parts (scalar string for plain
            // text results). A missing store file degrades to a text
            // placeholder part.
            Message::Tool {
                call_id,
                content,
                is_error,
                images,
                ..
            } => {
                let text = if *is_error {
                    format!("ERROR: {content}")
                } else {
                    content.clone()
                };
                if images.is_empty() {
                    Some(json!({"type":"function_call_output","call_id":call_id,"output":text}))
                } else {
                    let mut parts = vec![json!({"type":"input_text","text":text})];
                    for image in images {
                        match crate::agent::load_image_bytes(image_store, &image.hash) {
                            Some(bytes) => {
                                parts.push(json!({"type":"input_image","image_url":format!("data:{};base64,{}", image.mime, base64::engine::general_purpose::STANDARD.encode(bytes))}));
                                encoded_images.push(image.clone());
                            }
                            None => parts.push(json!({"type":"input_text","text":format!("[image missing: {}]", image.hash)})),
                        }
                    }
                    Some(json!({"type":"function_call_output","call_id":call_id,"output":parts}))
                }
            }
        }).flat_map(|value| match value { Value::Array(values) => values, value => vec![value] }));
        let tools = tools.iter().map(|tool| json!({"type":"function","name":tool.name,"description":tool.description,"parameters":tool.parameters,"strict":false})).collect();
        Self {
            model,
            prompt_cache_key: None,
            instructions,
            input,
            tools,
            tool_choice: "auto",
            parallel_tool_calls: false,
            store: false,
            stream: true,
            include: Vec::new(),
            // Only `reasoning.effort` is required: the public Responses API
            // does not need a summary for effort to take effect, while the
            // subscription backend keeps its existing `summary: "auto"`.
            reasoning: reasoning_effort.map(|effort| match wire {
                ResponsesWire::ChatGpt => json!({"effort": effort, "summary": "auto"}),
                ResponsesWire::ApiKey => json!({"effort": effort}),
            }),
            encoded_images,
            has_image_refs,
        }
    }
}

#[cfg(test)]
mod tests;
