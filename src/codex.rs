use anyhow::{Context, anyhow, bail};
use base64::Engine;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::agent::{
    AssistantMessage, AudioPart, ImagePart, Message, Model, ModelDeltaKind, ToolCall, ToolSpec,
    Usage, preview,
};
use crate::codex_auth::CodexAuth;
use crate::model::ImageRejection;

mod websocket;

const RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";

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

pub struct CodexModel {
    client: reqwest::Client,
    auth: ResponsesAuth,
    model: String,
    pub(crate) reasoning_effort: Option<String>,
    endpoint: String,
    /// WebSocket endpoint for the real ChatGPT subscription wire. `Some` only
    /// for [`CodexModel::new`] and the local WS test constructor: API-key
    /// endpoints and the legacy local HTTP test constructor stay HTTP-only.
    websocket_endpoint: Option<String>,
    /// The single live Responses WebSocket connection (and its incremental
    /// baseline) owned by this model instance. Never shared across clones,
    /// never persisted; taken out for the duration of a request so a
    /// cancelled future drops the connection with it.
    websocket: Option<Box<websocket::WsState>>,
    /// Whether the model accepts image input (responses wire builds
    /// `input_image` parts only for vision-capable models).
    vision: bool,
    /// Whether the model accepts native audio input. Explicit per profile
    /// (`audio = true` on a Responses profile); never inferred from the
    /// model name. The responses wire builds `input_audio` parts only here.
    audio: bool,
    /// Global content-addressed image store (see `agent::image_store_dir`).
    image_store: Option<PathBuf>,
    /// Global content-addressed audio store (see `agent::audio_store_dir`).
    audio_store: Option<PathBuf>,
    /// Session-scoped prompt cache key for the ChatGPT Responses wire only:
    /// a short opaque hash of the bound session request identity (never the
    /// raw path or session name). `None` until an identity is bound and
    /// always `None` on the public API-key Responses wire.
    prompt_cache_key: Option<String>,
    /// Images actually encoded as `input_image` parts on the last successful
    /// request (wire order, missing store files excluded). Recorded during
    /// request assembly and exposed to the agent through
    /// [`Model::wire_request_images`]; never reconstructed from the store.
    last_request_images: Vec<ImagePart>,
}

impl Clone for CodexModel {
    /// Clone settings and auth, never the live WebSocket connection or its
    /// incremental baseline: each model instance owns its own connection and
    /// a cloned model (e.g. another session/subagent) must start clean.
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            auth: self.auth.clone(),
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            endpoint: self.endpoint.clone(),
            websocket_endpoint: self.websocket_endpoint.clone(),
            websocket: None,
            vision: self.vision,
            audio: self.audio,
            image_store: self.image_store.clone(),
            audio_store: self.audio_store.clone(),
            prompt_cache_key: self.prompt_cache_key.clone(),
            last_request_images: self.last_request_images.clone(),
        }
    }
}

/// The Responses WebSocket endpoint is the same URL as the HTTP endpoint with
/// the `https`/`http` scheme swapped for `wss`/`ws` (the official Codex
/// `websocket_url_for_path` rule).
fn websocket_url(http_url: &str) -> String {
    if let Some(rest) = http_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = http_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        http_url.to_owned()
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
            websocket_endpoint: Some(websocket_url(RESPONSES_URL)),
            websocket: None,
            vision: false,
            audio: false,
            image_store: crate::agent::image_store_dir(),
            audio_store: crate::agent::audio_store_dir(),
            prompt_cache_key: None,
            last_request_images: Vec::new(),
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
            websocket_endpoint: None,
            websocket: None,
            vision: false,
            audio: false,
            image_store: crate::agent::image_store_dir(),
            audio_store: crate::agent::audio_store_dir(),
            prompt_cache_key: None,
            last_request_images: Vec::new(),
        })
    }

    fn wire(&self) -> ResponsesWire {
        match self.auth {
            ResponsesAuth::ChatGpt(_) => ResponsesWire::ChatGpt,
            ResponsesAuth::ApiKey { .. } => ResponsesWire::ApiKey,
        }
    }

    /// Build the wire body for one model call. Only the ChatGPT Responses
    /// wire carries the session-scoped `prompt_cache_key` and, when the
    /// Agent's structured marker says so, moves the first System message to
    /// the static `developer` input item; the public API-key Responses body
    /// is unchanged.
    fn responses_request(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        has_static_prefix: bool,
    ) -> anyhow::Result<ResponsesRequest> {
        let mut request = ResponsesRequest::from_internal(
            &self.model,
            self.reasoning_effort.as_deref(),
            self.wire(),
            messages,
            tools,
            self.image_store.as_deref(),
            self.audio_store.as_deref(),
            has_static_prefix,
        )?;
        if self.wire() == ResponsesWire::ChatGpt {
            request.prompt_cache_key = self.prompt_cache_key.clone();
        }
        Ok(request)
    }

    /// Mark the model as vision-capable so user messages with attached
    /// images pass the vision gate.
    pub fn with_vision(mut self, vision: bool) -> Self {
        self.vision = vision;
        self
    }

    /// Mark the model as natively audio-capable (only an explicit
    /// `audio = true` Responses profile).
    pub fn with_audio(mut self, audio: bool) -> Self {
        self.audio = audio;
        self
    }

    #[cfg(test)]
    fn with_image_store(mut self, store: PathBuf) -> Self {
        self.image_store = Some(store);
        self
    }

    #[cfg(test)]
    fn with_audio_store(mut self, store: PathBuf) -> Self {
        self.audio_store = Some(store);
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
            websocket_endpoint: None,
            websocket: None,
            vision: false,
            audio: false,
            image_store: crate::agent::image_store_dir(),
            audio_store: crate::agent::audio_store_dir(),
            prompt_cache_key: None,
            last_request_images: Vec::new(),
        }
    }

    /// Test constructor for the ChatGPT subscription wire with a local WebSocket
    /// endpoint (and a local HTTP endpoint for fallback captures).
    #[cfg(test)]
    fn with_websocket_endpoint(auth: CodexAuth, endpoint: String, websocket: String) -> Self {
        let mut model = Self::with_endpoint(auth, endpoint);
        model.websocket_endpoint = Some(websocket);
        model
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

    async fn send(
        &self,
        request: &ResponsesRequest,
        refresh: bool,
    ) -> anyhow::Result<(reqwest::Response, Option<String>)> {
        let (bearer, account_id) = match &self.auth {
            ResponsesAuth::ChatGpt(auth) => {
                let (access_token, account_id) = if refresh {
                    auth.access_token_and_account().await?
                } else {
                    auth.current_access_token_and_account().await?
                };
                (Some(access_token), Some(account_id))
            }
            // Bearer only for a non-empty key: an unauthenticated local
            // Responses shim (vLLM/Ollama) gets the same treatment as the
            // chat wire, and no Codex-specific header is ever sent.
            ResponsesAuth::ApiKey { api_key } => {
                ((!api_key.is_empty()).then(|| api_key.clone()), None)
            }
        };
        let label = self.wire().label();
        // Transient connectivity hiccups (e.g. "tls handshake eof") recover on
        // retry; only connection/timeout errors qualify, HTTP status errors are
        // handled by the caller (401 refresh, then the HTTP 403/5xx retry loop
        // in complete()). 8 attempts with exponential backoff
        // (0.5/1/2/4/8/16/32s, ~63.5s window) so network jitter lasting tens of
        // seconds self-heals; shared with src/model.rs's chat wire.
        let mut last_error = None;
        for attempt in 1..=CONNECT_RETRY_ATTEMPTS {
            let mut builder = self
                .client
                .post(&self.endpoint)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .json(request);
            if let Some(bearer) = bearer.as_deref() {
                builder = builder.bearer_auth(bearer);
            }
            // Mirror the body's session-scoped `prompt_cache_key` into the two
            // ChatGPT Responses headers. The key is `None` on the API-key wire
            // and until a session identity is bound, so nothing is sent there.
            if let Some(key) = request.prompt_cache_key.as_deref() {
                builder = builder
                    .header("session-id", key)
                    .header("x-client-request-id", key);
            }
            if let Some(account_id) = account_id.as_deref() {
                builder = builder
                    .header("ChatGPT-Account-ID", account_id)
                    .header("originator", "codex_cli_rs")
                    .header(reqwest::header::USER_AGENT, "codex_cli_rs/0.0.0 (e-agent)");
            }
            match builder.send().await {
                Ok(response) => return Ok((response, bearer)),
                Err(error)
                    if attempt < CONNECT_RETRY_ATTEMPTS
                        && (error.is_timeout() || error.is_connect() || error.is_request()) =>
                {
                    last_error = Some(error);
                    tokio::time::sleep(Duration::from_millis(retry_backoff_ms(
                        CONNECT_RETRY_BASE_BACKOFF_MS,
                        attempt,
                    )))
                    .await;
                }
                Err(error) => return Err(error).context(format!("{label} request failed")),
            }
        }
        // Unreachable in practice (every arm above returns); defensive.
        Err(anyhow::anyhow!("{label} request failed: {last_error:?}"))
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

#[async_trait::async_trait]
impl Model for CodexModel {
    /// Bind the session-scoped prompt cache key derived from the stable
    /// request identity. Only the ChatGPT Responses wire uses it.
    fn set_request_session_id(&mut self, id: &str) {
        if self.wire() == ResponsesWire::ChatGpt {
            let key = prompt_cache_key(id);
            if self.prompt_cache_key.as_deref() != Some(key.as_str()) {
                // A rebound session identity must never continue another
                // session's socket or incremental baseline.
                self.websocket = None;
            }
            self.prompt_cache_key = Some(key);
        }
    }

    fn name(&self) -> &str {
        &self.model
    }

    fn supports_vision(&self) -> bool {
        self.vision
    }

    fn supports_audio(&self) -> bool {
        self.audio
    }

    fn uses_codex_image_budget(&self) -> bool {
        self.vision && self.wire() == ResponsesWire::ChatGpt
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
        // Audio is an explicit per-profile capability: `supports_audio()`
        // returns exactly this `audio` flag and the preflight gate rejects a
        // request copy that still carries audio when it is off. The agent's
        // request copy placeholders unsupported-model tool audio before the
        // wire sees it (see `agent::strip_audio`).
        crate::agent::ensure_audio_supported(&self.model, self.audio, messages)?;
        let wire = self.wire();
        // A user audio reference that cannot be sent reliably fails this
        // model call BEFORE any request is attempted (see
        // [`plan_request_audio`]): never silently degraded or dropped.
        let request = self.responses_request(messages, tools, has_static_prefix)?;
        // Whole-request retry loop: HTTP 403/5xx responses, SSE streams cut
        // short mid-flight, and the Responses provider's overloaded terminal
        // error on a delta-free attempt all restart the idempotent request
        // (see is_retryable_http_status / is_retryable_stream_failure).
        // Connect/timeout errors never reach this loop — send() already
        // exhausted CONNECT_RETRY_ATTEMPTS and returned. Deltas streamed to
        // on_delta before a decode failure are discarded: only the last
        // successful attempt's accumulation is returned, and re-running an
        // idempotent generation request is safe. An overloaded error after a
        // visible delta is not retried (consume_stream records it), so the
        // streamed fragment is never duplicated.
        //
        // The ChatGPT subscription wire first tries its owned WebSocket
        // connection. A safe WebSocket fallback (handshake/transport/decode/
        // invalid previous_response_id before any output) runs the full HTTP
        // request in the same attempt. A delta-free provider overload counts
        // against the same HTTP_RETRY_ATTEMPTS budget. Any WebSocket failure
        // after output was produced is terminal so nothing is regenerated.
        let mut attempt = 0u32;
        let mut websocket_pending = wire == ResponsesWire::ChatGpt
            && self.websocket_endpoint.is_some()
            && !websocket::proxy_configured();
        loop {
            attempt += 1;
            if websocket_pending {
                websocket_pending = false;
                let endpoint = self
                    .websocket_endpoint
                    .clone()
                    .expect("websocket endpoint checked above");
                let prompt_cache_key = self.prompt_cache_key.clone();
                let (access_token, account_id) = match &self.auth {
                    ResponsesAuth::ChatGpt(auth) => auth.access_token_and_account().await?,
                    ResponsesAuth::ApiKey { .. } => unreachable!(),
                };
                match websocket::complete(
                    &mut self.websocket,
                    &endpoint,
                    &access_token,
                    &account_id,
                    prompt_cache_key.as_deref(),
                    &request,
                    messages,
                    &mut on_delta,
                )
                .await?
                {
                    websocket::WsOutcome::Completed(result) => {
                        self.last_request_images = request.encoded_images.clone();
                        return Ok(result);
                    }
                    websocket::WsOutcome::Fallback => {}
                    websocket::WsOutcome::Overloaded(error) => {
                        if attempt < HTTP_RETRY_ATTEMPTS {
                            tokio::time::sleep(Duration::from_millis(retry_backoff_ms(
                                HTTP_RETRY_BASE_BACKOFF_MS,
                                attempt,
                            )))
                            .await;
                            continue;
                        }
                        return Err(error);
                    }
                }
            }
            let (mut response, rejected_access_token) = self.send(&request, true).await?;
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                match &self.auth {
                    // The subscription path keeps its established refresh.
                    ResponsesAuth::ChatGpt(auth) => {
                        auth.refresh_after_unauthorized(
                            rejected_access_token.as_deref().unwrap_or_default(),
                        )
                        .await?;
                        response = self.send(&request, false).await?.0;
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
            match consume_stream(response, &mut on_delta, wire).await {
                Ok(result) => {
                    self.last_request_images = request.encoded_images.clone();
                    return Ok(result);
                }
                Err(error)
                    if attempt < HTTP_RETRY_ATTEMPTS && is_retryable_stream_failure(&error) =>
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

/// A server-returned output item normalized to what e-agent history can
/// represent. Reasoning items are ignored (never replayed); any other item
/// type is `Unmapped` and blocks a WebSocket continuation baseline.
#[derive(Clone, Debug, PartialEq, Eq)]
enum VisibleOutput {
    Message(String),
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
}

enum ClassifiedOutput {
    Reasoning,
    Visible(VisibleOutput),
    Unmapped,
}

fn classify_output_item(item: &Value) -> ClassifiedOutput {
    match item.get("type").and_then(Value::as_str) {
        Some("reasoning") => ClassifiedOutput::Reasoning,
        Some("message") => {
            if item
                .get("role")
                .and_then(Value::as_str)
                .is_some_and(|role| role != "assistant")
            {
                return ClassifiedOutput::Unmapped;
            }
            let Some(content) = item.get("content").and_then(Value::as_array) else {
                return ClassifiedOutput::Unmapped;
            };
            let mut text = String::new();
            for part in content {
                let part_text = match part.get("type").and_then(Value::as_str) {
                    Some("output_text") => part.get("text").and_then(Value::as_str),
                    Some("refusal") => part
                        .get("refusal")
                        .and_then(Value::as_str)
                        .or_else(|| part.get("text").and_then(Value::as_str)),
                    _ => None,
                };
                let Some(part_text) = part_text else {
                    return ClassifiedOutput::Unmapped;
                };
                text.push_str(part_text);
            }
            ClassifiedOutput::Visible(VisibleOutput::Message(text))
        }
        Some("function_call") => {
            let Some(call_id) = item.get("call_id").and_then(Value::as_str) else {
                return ClassifiedOutput::Unmapped;
            };
            let Some(name) = item.get("name").and_then(Value::as_str) else {
                return ClassifiedOutput::Unmapped;
            };
            if call_id.is_empty() || name.is_empty() {
                return ClassifiedOutput::Unmapped;
            }
            let arguments = item
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            ClassifiedOutput::Visible(VisibleOutput::FunctionCall {
                call_id: call_id.to_owned(),
                name: name.to_owned(),
                arguments,
            })
        }
        _ => ClassifiedOutput::Unmapped,
    }
}

/// Final assistant message text carried by `response.completed.response.output`
/// (used when the server sent no body deltas): only `role:"assistant"` message
/// items and only `output_text`/`refusal` parts. Reasoning items are ignored.
fn completed_assistant_text(response: &Value) -> Option<String> {
    let items = response.get("output")?.as_array()?;
    let mut text = String::new();
    let mut found = false;
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("message")
            || item.get("role").and_then(Value::as_str) != Some("assistant")
        {
            continue;
        }
        let Some(parts) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            let part_text = match part.get("type").and_then(Value::as_str) {
                Some("output_text") => part.get("text").and_then(Value::as_str),
                Some("refusal") => part
                    .get("refusal")
                    .and_then(Value::as_str)
                    .or_else(|| part.get("text").and_then(Value::as_str)),
                _ => None,
            };
            if let Some(part_text) = part_text {
                text.push_str(part_text);
                found = true;
            }
        }
    }
    found.then_some(text)
}

/// Shared Responses event accumulator for the SSE and WebSocket transports:
/// identical content / reasoning / tool-call / usage / provider-error rules
/// for both wires. Also tracks whether any output was produced so a
/// WebSocket failure after a delta or an output item (especially a tool call)
/// is never reissued, and records the server's visible output items so a
/// WebSocket continuation baseline only forms when they losslessly map to the
/// local assistant history.
struct StreamAccumulator {
    wire: ResponsesWire,
    content: String,
    reasoning: String,
    calls: Vec<ToolCall>,
    usage: Option<Usage>,
    completed: bool,
    completed_id: Option<String>,
    /// Any visible delta reached `on_delta` (existing overload retry gate).
    emitted_delta: bool,
    /// The server produced real output (delta, output item, content part...).
    received_output: bool,
    visible_done: Vec<VisibleOutput>,
    visible_completed: Option<Vec<VisibleOutput>>,
    visible_unmapped: bool,
}

impl StreamAccumulator {
    fn new(wire: ResponsesWire) -> Self {
        Self {
            wire,
            content: String::new(),
            reasoning: String::new(),
            calls: Vec::new(),
            usage: None,
            completed: false,
            completed_id: None,
            emitted_delta: false,
            received_output: false,
            visible_done: Vec::new(),
            visible_completed: None,
            visible_unmapped: false,
        }
    }

    fn emitted_delta(&self) -> bool {
        self.emitted_delta
    }

    fn received_output(&self) -> bool {
        self.received_output
    }

    fn completed(&self) -> bool {
        self.completed
    }

    fn handle_event(
        &mut self,
        value: &Value,
        kind: &str,
        on_delta: &mut DeltaSink<'_>,
    ) -> anyhow::Result<()> {
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.content.push_str(delta);
                    self.received_output = true;
                    if let Some(callback) = on_delta {
                        callback(ModelDeltaKind::Content, delta);
                        self.emitted_delta = true;
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.reasoning.push_str(delta);
                    self.received_output = true;
                    if let Some(callback) = on_delta {
                        callback(ModelDeltaKind::Reasoning, delta);
                        self.emitted_delta = true;
                    }
                }
            }
            "response.reasoning_summary_part.added" => {
                if !self.reasoning.is_empty() {
                    self.reasoning.push_str("\n\n");
                    self.received_output = true;
                    if let Some(callback) = on_delta {
                        callback(ModelDeltaKind::Reasoning, "\n\n");
                        self.emitted_delta = true;
                    }
                }
            }
            "response.output_item.done" => {
                self.received_output = true;
                let item = value.get("item").unwrap_or(value);
                match classify_output_item(item) {
                    ClassifiedOutput::Reasoning => {}
                    ClassifiedOutput::Visible(output) => self.visible_done.push(output),
                    ClassifiedOutput::Unmapped => self.visible_unmapped = true,
                }
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                    if id.is_empty() || name.is_empty() {
                        bail!("{} returned an incomplete function call", self.wire.label());
                    }
                    self.calls.push(ToolCall {
                        id: id.into(),
                        name: name.into(),
                        arguments: arguments.into(),
                    });
                }
            }
            "response.output_item.added"
            | "response.content_part.added"
            | "response.content_part.done"
            | "response.output_text.done"
            | "response.function_call_arguments.delta"
            | "response.function_call_arguments.done"
            | "response.custom_tool_call_input.delta"
            | "response.custom_tool_call_input.done"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_summary_text.done" => {
                self.received_output = true;
            }
            "response.completed" => {
                let response = value.get("response").unwrap_or(value);
                self.usage = response_usage(response, self.wire)?;
                if let Some(items) = response.get("output").and_then(Value::as_array) {
                    let mut visible = Vec::new();
                    for item in items {
                        match classify_output_item(item) {
                            ClassifiedOutput::Reasoning => {}
                            ClassifiedOutput::Visible(output) => visible.push(output),
                            ClassifiedOutput::Unmapped => self.visible_unmapped = true,
                        }
                    }
                    self.visible_completed = Some(visible);
                }
                if self.content.is_empty()
                    && let Some(text) = completed_assistant_text(response)
                {
                    self.content = text;
                }
                self.completed_id = response
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                self.completed = true;
            }
            "response.failed" | "response.incomplete" | "error" | "response.error" => {
                let message = provider_error(value);
                if message.contains(PROVIDER_OVERLOADED_MESSAGE) {
                    return Err(anyhow::Error::new(ProviderOverloaded {
                        message: format!("{} {kind}: {message}", self.wire.label()),
                        emitted_delta: self.emitted_delta,
                    }));
                }
                bail!("{} {kind}: {message}", self.wire.label())
            }
            kind if kind.ends_with(".delta") => {
                self.received_output = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> anyhow::Result<(AssistantMessage, Option<Usage>, Option<String>)> {
        let (message, usage, completed_id, _) = self.finish_checked()?;
        Ok((message, usage, completed_id))
    }

    /// The server's visible output must map losslessly to the local assistant
    /// history we are about to treat as the continuation prefix: same message
    /// text and function calls in the same order, with no unmapped visible
    /// item. Reasoning items are ignored (never replayed). A completed
    /// `response.output` array is authoritative when present; any
    /// `output_item.done` items observed alongside it must agree.
    fn baseline_output_matches(&self, content: &str, calls: &[ToolCall]) -> bool {
        if self.visible_unmapped {
            return false;
        }
        let mut local = Vec::new();
        if !content.is_empty() {
            local.push(VisibleOutput::Message(content.to_owned()));
        }
        for call in calls {
            local.push(VisibleOutput::FunctionCall {
                call_id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            });
        }
        match &self.visible_completed {
            Some(completed) => {
                if !self.visible_done.is_empty() && &self.visible_done != completed {
                    return false;
                }
                completed == &local
            }
            None => self.visible_done == local,
        }
    }

    fn finish_checked(
        self,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>, Option<String>, bool)> {
        if !self.completed {
            bail!(
                "{} stream ended before response.completed",
                self.wire.label()
            );
        }
        let baseline_output_matches = self.baseline_output_matches(&self.content, &self.calls);
        Ok((
            AssistantMessage {
                content: (!self.content.is_empty()).then_some(self.content),
                tool_calls: self.calls,
                reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
            },
            self.usage,
            self.completed_id,
            baseline_output_matches,
        ))
    }
}

/// Consume an SSE response stream, accumulating content / reasoning / tool
/// calls / usage into an assistant message. Returns Err for any stream
/// failure; the caller decides retryability (`is_retryable_stream_failure`).
async fn consume_stream(
    response: reqwest::Response,
    on_delta: &mut DeltaSink<'_>,
    wire: ResponsesWire,
) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
    let mut accumulator = StreamAccumulator::new(wire);
    let mut events = response.bytes_stream().eventsource();
    while let Some(event) = events.next().await {
        let event = event.with_context(|| format!("cannot parse {} event", wire.label()))?;
        if event.data == "[DONE]" {
            break;
        }
        let value: Value = serde_json::from_str(&event.data)
            .with_context(|| format!("cannot decode {} event", wire.label()))?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(event.event.as_str());
        accumulator.handle_event(&value, kind, on_delta)?;
        if accumulator.completed() {
            // The response is complete: never wait for [DONE]/EOF on a
            // keep-alive server that keeps the connection open.
            break;
        }
    }
    let (message, usage, _) = accumulator.finish()?;
    Ok((message, usage))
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
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .map(|v| preview(v, 500))
        .unwrap_or_else(|| preview(&value.to_string(), 500))
}

#[derive(Serialize)]
struct ResponsesRequest {
    model: String,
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
    /// Whether `input[0]` is the marked static-prefix developer item. Internal
    /// bookkeeping for the WebSocket payload, where the separate HTTP
    /// `instructions` field becomes a developer input item placed right after
    /// it; never serialized.
    #[serde(skip)]
    static_prefix: bool,
}

/// Replayed assistant history items for one wire. Extracted so the WebSocket
/// continuation baseline hashes exactly what the next request will encode.
fn assistant_input_items(message: &AssistantMessage, wire: ResponsesWire) -> Vec<Value> {
    let mut items = Vec::new();
    if let Some(content) = &message.content {
        items.push(match wire {
            ResponsesWire::ChatGpt => {
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":content}]})
            }
            ResponsesWire::ApiKey => {
                json!({"type":"message","role":"assistant","content":content})
            }
        });
    }
    items.extend(message.tool_calls.iter().map(|call| {
        json!({"type":"function_call","name":call.name,"arguments":call.arguments,"call_id":call.id})
    }));
    items
}

/// One `input_image` data URL for the given wire. Only the ChatGPT
/// subscription wire prepares Codex-size images (`prepare_codex_image`,
/// returning the actual MIME + bytes); the API-key wire keeps the original
/// stored bytes and declared MIME. `encoded_images` always records the
/// original [`ImagePart`], so read_image/crop addressing stays on the source
/// hash even when the subscription wire prepared downscaled bytes.
fn image_data_url(
    wire: ResponsesWire,
    image_store: Option<&Path>,
    image: &ImagePart,
) -> Option<String> {
    match wire {
        ResponsesWire::ChatGpt => {
            crate::tools::prepare_codex_image(image_store, image).map(|(mime, bytes)| {
                format!(
                    "data:{mime};base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                )
            })
        }
        ResponsesWire::ApiKey => {
            crate::agent::load_image_bytes(image_store, &image.hash).map(|bytes| {
                format!(
                    "data:{};base64,{}",
                    image.mime,
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                )
            })
        }
    }
}

impl ResponsesRequest {
    // One positional argument per wire input keeps the constructor explicit;
    // the image and audio stores are two independent content-addressed caches.
    #[allow(clippy::too_many_arguments)]
    fn from_internal(
        model: &str,
        reasoning_effort: Option<&str>,
        wire: ResponsesWire,
        messages: &[Message],
        tools: &[ToolSpec],
        image_store: Option<&Path>,
        audio_store: Option<&Path>,
        has_static_prefix: bool,
    ) -> anyhow::Result<Self> {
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
        let planned_audio = plan_request_audio(messages, audio_store)?;
        // `body_messages` may drop the leading static-prefix System item;
        // keep the audio-slot index aligned with the full message list.
        let body_start = messages.len() - body_messages.len();
        let mut encoded_images = Vec::new();
        let mut input = Vec::new();
        if let Some(prefix) = static_prefix {
            input.push(json!({"type":"message","role":"developer","content":[{"type":"input_text","text":prefix}]}));
        }
        input.extend(body_messages.iter().enumerate().filter_map(|(index, message)| match message {
            Message::System { .. } => None,
            // A user message with attached media appends native parts:
            // - images: `input_image` whose image_url is a BARE STRING here
            //   (unlike the chat wire's object form). A missing store file
            //   degrades to a text placeholder and is not recorded as encoded.
            // - audio: `input_audio` with a data URL. The ChatGPT
            //   subscription wire sends only `type` + `audio_url`, while the
            //   API-key Responses wire keeps the original `format` object
            //   (container formats carry no sample_rate). Every user audio
            //   reference was verified by `plan_request_audio`; one that
            //   cannot be sent reliably already failed this call and is never
            //   degraded to placeholder text.
            Message::User {
                content, images, ..
            } => {
                let mut parts = vec![json!({"type":"input_text","text":content})];
                for image in images {
                    match image_data_url(wire, image_store, image) {
                        Some(url) => {
                            parts.push(json!({"type":"input_image","image_url":url}));
                            encoded_images.push(image.clone());
                        }
                        None => parts.push(json!({"type":"input_text","text":format!("[image missing: {}]", image.hash)})),
                    }
                }
                for audio in &planned_audio.user[body_start + index] {
                    parts.push(input_audio_part(audio, wire == ResponsesWire::ApiKey));
                }
                Some(json!({"type":"message","role":"user","content":parts}))
            }
            // Replayed assistant text: the subscription backend keeps the
            // output_text array form, while a public Responses endpoint gets
            // the legal "easy input message" form (a plain string), which
            // does not demand output-item id/status fields on replay.
            Message::Assistant(message) => {
                Some(Value::Array(assistant_input_items(message, wire)))
            }
            // A tool result with attached media is encoded natively as a
            // `function_call_output` whose `output` is an ARRAY of
            // `input_text` + `input_image` + `input_audio` parts (scalar
            // string for plain text results). Missing images degrade to a
            // text placeholder part; tool audio is replayable history, so a
            // missing/corrupt/invalid/overlong/over-budget clip degrades to
            // a visible text placeholder (hash + re-read hint) instead of
            // failing the call or locking the session.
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
                let tool_audio = &planned_audio.tool[body_start + index];
                if images.is_empty() && tool_audio.is_empty() {
                    Some(json!({"type":"function_call_output","call_id":call_id,"output":text}))
                } else {
                    let mut parts = vec![json!({"type":"input_text","text":text})];
                    for image in images {
                        match image_data_url(wire, image_store, image) {
                            Some(url) => {
                                parts.push(json!({"type":"input_image","image_url":url}));
                                encoded_images.push(image.clone());
                            }
                            None => parts.push(json!({"type":"input_text","text":format!("[image missing: {}]", image.hash)})),
                        }
                    }
                    for slot in tool_audio {
                        match slot {
                            ToolAudioSlot::Send(audio) => {
                                parts.push(input_audio_part(audio, false));
                            }
                            ToolAudioSlot::Unsent(text) => {
                                parts.push(json!({"type":"input_text","text":text}));
                            }
                        }
                    }
                    Some(json!({"type":"function_call_output","call_id":call_id,"output":parts}))
                }
            }
        }).flat_map(|value| match value { Value::Array(values) => values, value => vec![value] }));
        let tools = tools.iter().map(|tool| json!({"type":"function","name":tool.name,"description":tool.description,"parameters":tool.parameters,"strict":false})).collect();
        Ok(Self {
            model: model.to_owned(),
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
            static_prefix: static_prefix.is_some(),
        })
    }
}

/// One verified audio reference ready to inline into a Responses request
/// (`input_audio`).
struct RequestAudio {
    bytes: Vec<u8>,
    mime: &'static str,
    /// Responses `input_audio.format.type` value (`audio/wav` |
    /// `audio/mpeg`); only the API-key Responses wire serializes it for user
    /// audio, the ChatGPT subscription wire sends `type` + `audio_url` only.
    format: &'static str,
}

/// One tool audio reference's decided request-copy fate.
enum ToolAudioSlot {
    Send(RequestAudio),
    /// Visible placeholder text for a clip that is not sent (missing,
    /// corrupt, invalid, overlong, or over the local request budget).
    Unsent(String),
}

/// Planned audio slots aligned with the full message list.
struct PlannedAudio {
    /// Verified user audio per message. User audio is explicit: every
    /// reference is either sent or the whole call fails (never degraded).
    user: Vec<Vec<RequestAudio>>,
    /// Historical tool audio per message, in original audio order. Newest
    /// references claim the remaining request budget; the rest are visible
    /// placeholders.
    tool: Vec<Vec<ToolAudioSlot>>,
}

/// One `input_audio` wire part. The ChatGPT subscription wire sends only
/// `type` + `audio_url`; the API-key Responses wire keeps `format` for user
/// audio (`include_format` true) and sends tool audio without it.
fn input_audio_part(audio: &RequestAudio, include_format: bool) -> Value {
    let data_url = format!(
        "data:{};base64,{}",
        audio.mime,
        base64::engine::general_purpose::STANDARD.encode(&audio.bytes)
    );
    if include_format {
        json!({
            "type": "input_audio",
            "audio_url": data_url,
            "format": {"type": audio.format},
        })
    } else {
        json!({"type": "input_audio", "audio_url": data_url})
    }
}

/// Visible placeholder for a tool audio reference that is not sent. It names
/// the cache hash and how to re-attach the clip so the omission is never
/// silent and never locks the session.
fn unsent_tool_audio_placeholder(hash: &str, reason: &str) -> String {
    format!("[audio not sent: {reason} (hash {hash}); re-read the source audio to attach it again]")
}

/// Load, validate, and budget EVERY audio reference in the request copy.
///
/// User audio is prioritized and never degraded: a user-submitted reference
/// that cannot be sent reliably fails the whole model call (the error names
/// the reference hash and reason — never audio bytes): missing or corrupt
/// cache entry, non-whitelisted container, clip over the 20-minute limit, or
/// a request whose raw bytes exceed
/// [`crate::agent::AUDIO_MAX_REQUEST_BYTES`] or whose metadata-derived
/// decoded PCM (see [`crate::agent::AudioInfo::decoded_bytes`]) exceeds
/// [`crate::agent::AUDIO_MAX_REQUEST_DECODED_BYTES`]. All user audio is
/// counted first so historical tool clips can never crowd it out.
///
/// Historical tool audio is replayable context, not an explicit user
/// submission: a missing, corrupt, invalid, overlong, or over-budget clip
/// becomes a visible text placeholder naming its hash and how to re-read it
/// instead of failing the call or locking the session. Newest references
/// claim the remaining request budget first (`messages` and each message's
/// audios are walked in reverse), and every reference is loaded and decided
/// on the spot so an unsent clip's bytes are dropped immediately rather than
/// holding the whole history in memory.
fn plan_request_audio(
    messages: &[Message],
    audio_store: Option<&Path>,
) -> anyhow::Result<PlannedAudio> {
    let mut user: Vec<Vec<RequestAudio>> = messages.iter().map(|_| Vec::new()).collect();
    let mut raw_used = 0usize;
    let mut decoded_used = 0u64;
    for (index, message) in messages.iter().enumerate() {
        let Message::User { audios, .. } = message else {
            continue;
        };
        for audio in audios {
            let hash = &audio.hash;
            let bytes = crate::agent::load_audio_bytes(audio_store, hash).ok_or_else(|| {
                anyhow!(
                    "audio attachment {hash} is missing or corrupt in the audio store; refusing to send the request without it"
                )
            })?;
            let info = crate::agent::inspect_audio(&bytes, &audio.mime).map_err(|_| {
                anyhow!(
                    "audio attachment {hash} is not a valid whitelisted WAV/MP3 clip (expected audio/wav or audio/mpeg); refusing to send the request"
                )
            })?;
            let format = audio
                .wire_format()
                .filter(|format| *format == info.mime)
                .ok_or_else(|| {
                    anyhow!(
                        "audio attachment {hash} has an unsupported audio MIME/format; refusing to send the request"
                    )
                })?;
            if info.duration_secs > crate::agent::AUDIO_MAX_DURATION_SECS {
                bail!(
                    "audio attachment {hash} is {:.2}s, exceeding the {}-minute clip limit; refusing to send the request",
                    info.duration_secs,
                    crate::agent::AUDIO_MAX_DURATION_SECS / 60.0
                );
            }
            let raw = bytes.len();
            let decoded = info.decoded_bytes();
            raw_used = raw_used.saturating_add(raw);
            decoded_used = decoded_used.saturating_add(decoded);
            if raw_used > crate::agent::AUDIO_MAX_REQUEST_BYTES {
                bail!(
                    "audio attachments exceed the local request raw audio guard of {} MiB (at attachment {hash}); refusing to send the request",
                    crate::agent::AUDIO_MAX_REQUEST_BYTES / (1024 * 1024)
                );
            }
            if decoded_used > crate::agent::AUDIO_MAX_REQUEST_DECODED_BYTES {
                bail!(
                    "audio attachments exceed the local request decoded PCM guard of {} MiB (at attachment {hash}); refusing to send the request",
                    crate::agent::AUDIO_MAX_REQUEST_DECODED_BYTES / (1024 * 1024)
                );
            }
            user[index].push(RequestAudio {
                bytes,
                mime: info.mime,
                format,
            });
        }
    }
    let mut tool: Vec<Vec<ToolAudioSlot>> = messages.iter().map(|_| Vec::new()).collect();
    for (index, message) in messages.iter().enumerate().rev() {
        let Message::Tool { audios, .. } = message else {
            continue;
        };
        let mut slots = Vec::with_capacity(audios.len());
        for audio in audios.iter().rev() {
            slots.push(plan_tool_audio(
                audio,
                audio_store,
                &mut raw_used,
                &mut decoded_used,
            ));
        }
        // The reverse walk decided newest-first; restore this message's
        // original audio order for the wire.
        slots.reverse();
        tool[index] = slots;
    }
    Ok(PlannedAudio { user, tool })
}

/// Load and decide one historical tool audio reference against the
/// remaining request budget. Never fails the call: every unsendable case
/// becomes a visible placeholder, and an over-budget clip's bytes are
/// dropped here instead of being retained.
fn plan_tool_audio(
    audio: &AudioPart,
    audio_store: Option<&Path>,
    raw_used: &mut usize,
    decoded_used: &mut u64,
) -> ToolAudioSlot {
    let hash = &audio.hash;
    let Some(bytes) = crate::agent::load_audio_bytes(audio_store, hash) else {
        return ToolAudioSlot::Unsent(unsent_tool_audio_placeholder(
            hash,
            "clip is missing or corrupt in the audio store",
        ));
    };
    let Ok(info) = crate::agent::inspect_audio(&bytes, &audio.mime) else {
        return ToolAudioSlot::Unsent(unsent_tool_audio_placeholder(
            hash,
            "clip is not a valid whitelisted WAV/MP3 clip",
        ));
    };
    let Some(format) = audio.wire_format().filter(|format| *format == info.mime) else {
        return ToolAudioSlot::Unsent(unsent_tool_audio_placeholder(
            hash,
            "clip has an unsupported audio MIME/format",
        ));
    };
    if info.duration_secs > crate::agent::AUDIO_MAX_DURATION_SECS {
        let reason = format!(
            "clip is {:.2}s, exceeding the {}-minute clip limit",
            info.duration_secs,
            crate::agent::AUDIO_MAX_DURATION_SECS / 60.0
        );
        return ToolAudioSlot::Unsent(unsent_tool_audio_placeholder(hash, &reason));
    }
    let raw = bytes.len();
    let decoded = info.decoded_bytes();
    if raw_used.saturating_add(raw) > crate::agent::AUDIO_MAX_REQUEST_BYTES {
        let reason = format!(
            "local request raw audio guard of {} MiB exceeded",
            crate::agent::AUDIO_MAX_REQUEST_BYTES / (1024 * 1024)
        );
        return ToolAudioSlot::Unsent(unsent_tool_audio_placeholder(hash, &reason));
    }
    if decoded_used.saturating_add(decoded) > crate::agent::AUDIO_MAX_REQUEST_DECODED_BYTES {
        let reason = format!(
            "local request decoded PCM guard of {} MiB exceeded",
            crate::agent::AUDIO_MAX_REQUEST_DECODED_BYTES / (1024 * 1024)
        );
        return ToolAudioSlot::Unsent(unsent_tool_audio_placeholder(hash, &reason));
    }
    *raw_used += raw;
    *decoded_used += decoded;
    ToolAudioSlot::Send(RequestAudio {
        bytes,
        mime: info.mime,
        format,
    })
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod websocket_tests;
