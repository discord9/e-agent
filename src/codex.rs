use anyhow::{Context, anyhow, bail};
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
/// 3. **SSE stream decode failures** (same `HTTP_RETRY_ATTEMPTS` budget, see
///    `is_stream_decode_error`): a stream cut short mid-flight — an
///    eventsource parse/transport error (e.g. reqwest's "error decoding
///    response body" when the body stream dies) or a data frame that is not
///    valid JSON ("cannot decode ... event") — restarts the whole idempotent
///    request. Well-formed provider-level terminal events (response.failed /
///    response.incomplete / response.error, chat stream error chunks) are NOT
///    retried.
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
/// classified as decode errors and are not retried. The chat wire's typed
/// IncompleteToolCall is included because it is a truncated tool call, not a
/// well-formed provider error; Codex's own incomplete-function-call path stays
/// non-retryable.
pub(crate) fn is_stream_decode_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<eventsource_stream::EventStreamError<reqwest::Error>>()
            || cause.is::<serde_json::Error>()
            || cause.is::<crate::model::IncompleteToolCall>()
    })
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

#[derive(Clone)]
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
    /// Images actually encoded as `input_image` parts on the last successful
    /// request (wire order, missing store files excluded). Recorded during
    /// request assembly and exposed to the agent through
    /// [`Model::wire_request_images`]; never reconstructed from the store.
    last_request_images: Vec<ImagePart>,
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
            vision: false,
            image_store: crate::agent::image_store_dir(),
            last_request_images: Vec::new(),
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
            last_request_images: Vec::new(),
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

    async fn send(
        &self,
        request: &ResponsesRequest<'_>,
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

#[async_trait::async_trait]
impl Model for CodexModel {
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
        mut on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        crate::agent::ensure_vision_supported(&self.model, self.vision, messages)?;
        let wire = self.wire();
        let request = ResponsesRequest::from_internal(
            &self.model,
            self.reasoning_effort.as_deref(),
            wire,
            messages,
            tools,
            self.image_store.as_deref(),
        );
        // Whole-request retry loop: HTTP 403/5xx responses and SSE streams cut
        // short mid-flight both restart the idempotent request (see
        // is_retryable_http_status / is_stream_decode_error). Connect/timeout
        // errors never reach this loop — send() already exhausted
        // CONNECT_RETRY_ATTEMPTS and returned. Deltas streamed to on_delta
        // before a decode failure are discarded: only the last successful
        // attempt's accumulation is returned, and re-running an idempotent
        // generation request is safe.
        let mut attempt = 0u32;
        loop {
            attempt += 1;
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
                Err(error) if attempt < HTTP_RETRY_ATTEMPTS && is_stream_decode_error(&error) => {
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

/// Consume an SSE response stream, accumulating content / reasoning / tool
/// calls / usage into an assistant message. Returns Err for any stream
/// failure; the caller decides whether a decode failure is retryable
/// (`is_stream_decode_error`).
async fn consume_stream(
    response: reqwest::Response,
    on_delta: &mut DeltaSink<'_>,
    wire: ResponsesWire,
) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    let mut usage = None;
    let mut completed = false;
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
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    content.push_str(delta);
                    if let Some(callback) = on_delta {
                        callback(ModelDeltaKind::Content, delta);
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    reasoning.push_str(delta);
                    if let Some(callback) = on_delta {
                        callback(ModelDeltaKind::Reasoning, delta);
                    }
                }
            }
            "response.reasoning_summary_part.added" if !reasoning.is_empty() => {
                reasoning.push_str("\n\n");
                if let Some(callback) = on_delta {
                    callback(ModelDeltaKind::Reasoning, "\n\n");
                }
            }
            "response.output_item.done" => {
                let item = value.get("item").unwrap_or(&value);
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                    if id.is_empty() || name.is_empty() {
                        bail!("{} returned an incomplete function call", wire.label());
                    }
                    calls.push(ToolCall {
                        id: id.into(),
                        name: name.into(),
                        arguments: arguments.into(),
                    });
                }
            }
            "response.completed" => {
                let response = value.get("response").unwrap_or(&value);
                usage = response_usage(response, wire)?;
                completed = true;
            }
            "response.failed" | "response.incomplete" | "error" | "response.error" => {
                bail!("{} {kind}: {}", wire.label(), provider_error(&value))
            }
            _ => {}
        }
    }
    if !completed {
        bail!("{} stream ended before response.completed", wire.label());
    }
    Ok((
        AssistantMessage {
            content: (!content.is_empty()).then_some(content),
            tool_calls: calls,
            reasoning: (!reasoning.is_empty()).then_some(reasoning),
        },
        usage,
    ))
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

/// Fixed ChatGPT Codex endpoint for the standalone `web_search` backend. The
/// OAuth bearer is sent only here: the address is not configurable, it is
/// never derived from a provider `base_url`, and the request client never
/// follows redirects.
pub(crate) const CODEX_WEB_SEARCH_ENDPOINT: &str = RESPONSES_URL;
/// The standalone search instruction: the backend must search the exact
/// query verbatim and must not answer or summarize it.
pub(crate) const CODEX_WEB_SEARCH_INSTRUCTIONS: &str =
    "Use web_search with the user's exact query verbatim. Do not summarize or answer.";

/// One standalone Codex `web_search` request body: no conversation history,
/// no project/system context, and no tool other than `web_search`.
#[derive(Serialize)]
struct CodexWebSearchRequest<'a> {
    model: &'a str,
    instructions: &'static str,
    input: Vec<Value>,
    tools: Vec<Value>,
    tool_choice: &'static str,
    parallel_tool_calls: bool,
    store: bool,
    stream: bool,
    include: [&'static str; 2],
}

impl<'a> CodexWebSearchRequest<'a> {
    fn new(model: &'a str, query: &str) -> Self {
        Self {
            model,
            instructions: CODEX_WEB_SEARCH_INSTRUCTIONS,
            input: vec![json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": query}],
            })],
            tools: vec![json!({"type": "web_search", "external_web_access": true})],
            tool_choice: "auto",
            parallel_tool_calls: false,
            store: false,
            stream: true,
            include: ["web_search_call.results", "web_search_call.action.sources"],
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct CodexSearchResult {
    title: Option<String>,
    url: Option<String>,
    snippet: Option<String>,
}

#[derive(Debug, Default)]
struct CodexSearchItem {
    id: String,
    status: Option<String>,
    action_type: Option<String>,
    query: Option<String>,
    queries: Vec<String>,
    sources: Vec<String>,
    results: Vec<CodexSearchResult>,
}

impl CodexSearchItem {
    /// The actual searches this item reports: `action.query` followed by
    /// `action.queries`, preserving order and never repeating an identical
    /// value (when `query` also appears in `queries`, it is shown once).
    fn display_queries(&self) -> Vec<&str> {
        let mut displayed = Vec::new();
        if let Some(query) = self.query.as_deref().filter(|query| !query.is_empty()) {
            displayed.push(query);
        }
        for query in &self.queries {
            if !query.is_empty() && !displayed.iter().any(|seen| *seen == query) {
                displayed.push(query);
            }
        }
        displayed
    }
}

/// One standalone Codex `web_search` on the existing ChatGPT login. Errors are
/// safe to show to the model: they name only a fixed category, an HTTP number
/// or a known failure event type (login, HTTP status, stream failure, no
/// completed search, no sources) without echoing response bodies, provider
/// status values, underlying error chains, request headers or credentials.
pub(crate) async fn codex_web_search(
    client: &reqwest::Client,
    timeout: Duration,
    auth: &CodexAuth,
    model: &str,
    query: &str,
) -> anyhow::Result<String> {
    codex_web_search_with_endpoint(
        client,
        timeout,
        CODEX_WEB_SEARCH_ENDPOINT,
        auth,
        model,
        query,
    )
    .await
}

async fn codex_web_search_with_endpoint(
    client: &reqwest::Client,
    timeout: Duration,
    endpoint: &str,
    auth: &CodexAuth,
    model: &str,
    query: &str,
) -> anyhow::Result<String> {
    let request = CodexWebSearchRequest::new(model, query);
    let (mut response, rejected_token) =
        send_codex_web_search(client, timeout, endpoint, auth, &request, true).await?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        auth.refresh_after_unauthorized(&rejected_token)
            .await
            .map_err(|_| {
                anyhow!("Codex web search ChatGPT login refresh failed; run `e-agent login`")
            })?;
        response = send_codex_web_search(client, timeout, endpoint, auth, &request, false)
            .await?
            .0;
    }
    let status = response.status();
    if !status.is_success() {
        // Numeric status only: no reason phrase, body or provider value.
        bail!("Codex web search failed with HTTP {}", status.as_u16());
    }
    consume_codex_web_search(response).await
}

async fn send_codex_web_search(
    client: &reqwest::Client,
    timeout: Duration,
    endpoint: &str,
    auth: &CodexAuth,
    request: &CodexWebSearchRequest<'_>,
    refresh: bool,
) -> anyhow::Result<(reqwest::Response, String)> {
    let (token, account_id) = if refresh {
        auth.access_token_and_account().await
    } else {
        auth.current_access_token_and_account().await
    }
    .map_err(|_| anyhow!("Codex web search ChatGPT login failed; run `e-agent login`"))?;
    let response = client
        .post(endpoint)
        .timeout(timeout)
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .bearer_auth(&token)
        .header("ChatGPT-Account-ID", account_id)
        .header("originator", "codex_cli_rs")
        .header(reqwest::header::USER_AGENT, "codex_cli_rs/0.0.0 (e-agent)")
        .json(request)
        .send()
        .await
        .map_err(|_| anyhow!("Codex web search request failed"))?;
    Ok((response, token))
}

async fn consume_codex_web_search(response: reqwest::Response) -> anyhow::Result<String> {
    let mut items = Vec::new();
    let mut completed = false;
    let mut events = response.bytes_stream().eventsource();
    while let Some(event) = events.next().await {
        let event = event.map_err(|_| anyhow!("cannot parse Codex web search event"))?;
        if event.data == "[DONE]" {
            break;
        }
        let value: Value = serde_json::from_str(&event.data)
            .map_err(|_| anyhow!("cannot decode Codex web search event"))?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(event.event.as_str());
        match kind {
            "response.output_item.done" => {
                let item = value.get("item").unwrap_or(&value);
                if let Some(item) = parse_codex_search_item(item) {
                    collect_codex_search_item(item, &mut items);
                }
            }
            // Terminal-only responses carry the completed output items inside
            // `response.completed.response.output` instead of (or in addition
            // to) `response.output_item.done`; the same-id merge keeps both
            // forms from duplicating one search.
            "response.completed" => {
                let response = value.get("response").unwrap_or(&value);
                if let Some(output) = response.get("output").and_then(Value::as_array) {
                    for item in output {
                        if let Some(item) = parse_codex_search_item(item) {
                            collect_codex_search_item(item, &mut items);
                        }
                    }
                }
                completed = true;
            }
            // Only the known event type is reported: `error.message`, the
            // `response` payload and any provider status/reason values stay
            // out of the error, so generated model text never reaches it.
            "response.failed" | "response.incomplete" | "error" | "response.error" => {
                bail!("Codex web search failed ({kind})")
            }
            // Generated answer text, citations and reasoning are deliberately
            // ignored: this tool returns search hits only.
            _ => {}
        }
    }
    if !completed {
        bail!("Codex web search stream ended before response.completed");
    }
    project_codex_search_items(&items)
}

/// Parse one `web_search_call` item. Non-search items (generated messages,
/// reasoning, etc.) return None and are discarded.
fn parse_codex_search_item(value: &Value) -> Option<CodexSearchItem> {
    if value.get("type").and_then(Value::as_str) != Some("web_search_call") {
        return None;
    }
    let action = value.get("action");
    let string =
        |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let queries = action
        .and_then(|action| action.get("queries"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|query| !query.is_empty())
        .map(str::to_owned)
        .collect();
    let sources = action
        .and_then(|action| action.get("sources"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|source| match source {
            Value::String(url) => Some(url.as_str()),
            _ => source.get("url").and_then(Value::as_str),
        })
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .collect();
    let results = value
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|result| {
            let kind = result.get("type").and_then(Value::as_str);
            if kind.is_some_and(|kind| kind != "text_result") {
                return None;
            }
            let parsed = CodexSearchResult {
                title: string(result, "title"),
                url: string(result, "url"),
                snippet: string(result, "snippet"),
            };
            (parsed.title.is_some() || parsed.url.is_some() || parsed.snippet.is_some())
                .then_some(parsed)
        })
        .collect();
    Some(CodexSearchItem {
        id: string(value, "id").unwrap_or_default(),
        status: string(value, "status"),
        action_type: action
            .and_then(|action| action.get("type"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        query: action
            .and_then(|action| action.get("query"))
            .and_then(Value::as_str)
            .filter(|query| !query.is_empty())
            .map(str::to_owned),
        queries,
        sources,
        results,
    })
}

/// Merge one repeated snapshot's result list or source URLs into what is
/// already kept for the item. An identical list, or one that is a prefix of
/// the other, keeps the more complete list (a short terminal snapshot can
/// never shrink an earlier longer `output_item.done` snapshot). Lists that
/// differ are appended instead of replacing each other, so no snapshot's
/// data is lost, order is never rewritten, nothing is deduplicated by URL,
/// and repeated hits survive exactly as returned.
fn merge_codex_search_snapshot<T: PartialEq>(existing: &mut Vec<T>, incoming: Vec<T>) {
    if incoming.is_empty() {
        return;
    }
    let existing_longer = existing.len() >= incoming.len();
    if existing_longer && existing.starts_with(&incoming) {
        return;
    }
    if !existing_longer && incoming.starts_with(existing.as_slice()) {
        *existing = incoming;
        return;
    }
    existing.extend(incoming);
}

/// Keep one item per id: repeated snapshots of the same `web_search_call`
/// (e.g. `output_item.done` followed by the copy inside
/// `response.completed`) update the existing item in place instead of
/// duplicating it, while distinct ids keep their first-seen order. Results
/// and source URLs are merged per snapshot (see
/// [`merge_codex_search_snapshot`]) and never deduplicated by URL, so
/// repeated hits inside a search survive exactly as returned.
fn collect_codex_search_item(item: CodexSearchItem, items: &mut Vec<CodexSearchItem>) {
    if !item.id.is_empty()
        && let Some(existing) = items.iter_mut().find(|existing| existing.id == item.id)
    {
        if item.status.is_some() {
            existing.status = item.status;
        }
        if item.action_type.is_some() {
            existing.action_type = item.action_type;
        }
        if item.query.is_some() {
            existing.query = item.query;
        }
        if !item.queries.is_empty() {
            existing.queries = item.queries;
        }
        merge_codex_search_snapshot(&mut existing.sources, item.sources);
        merge_codex_search_snapshot(&mut existing.results, item.results);
        return;
    }
    items.push(item);
}

/// Project the completed searches to plain text: each search's actual query
/// (ies), then its hits as exact title/URL/snippet lines in order, or — when
/// an item carries only `action.sources` — those URLs and nothing else from
/// them. Any incomplete call, non-search call, missing query, or response
/// without a single source is an explicit error.
fn project_codex_search_items(items: &[CodexSearchItem]) -> anyhow::Result<String> {
    if items.is_empty() {
        bail!("Codex web search returned no search call");
    }
    let mut blocks = Vec::new();
    let mut any_source = false;
    for item in items {
        // The provider-supplied status value is never echoed.
        if item.status.as_deref() != Some("completed") {
            bail!("Codex web search call was not completed");
        }
        if item.action_type.as_deref() != Some("search") {
            bail!("Codex web search call did not perform a search");
        }
        let queries = item.display_queries();
        if queries.is_empty() {
            bail!("Codex web search call returned no search query");
        }
        let mut parts = vec![
            queries
                .into_iter()
                .map(|query| format!("query: {query}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ];
        let mut rendered_results = Vec::new();
        for result in &item.results {
            let fields: Vec<&str> = [&result.title, &result.url, &result.snippet]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .filter(|field| !field.is_empty())
                .collect();
            if !fields.is_empty() {
                any_source = true;
                rendered_results.push(fields.join("\n"));
            }
        }
        if !rendered_results.is_empty() {
            parts.extend(rendered_results);
        } else {
            // Sources are annotated as bare URLs only: no titles, types or
            // snippets from the `sources` entries are projected.
            for url in &item.sources {
                any_source = true;
                parts.push(format!("source: {url}"));
            }
        }
        blocks.push(parts.join("\n\n"));
    }
    if !any_source {
        bail!("Codex web search returned no sources");
    }
    Ok(blocks.join("\n\n"))
}

#[derive(Serialize)]
struct ResponsesRequest<'a> {
    model: &'a str,
    instructions: String,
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
}

impl<'a> ResponsesRequest<'a> {
    fn from_internal(
        model: &'a str,
        reasoning_effort: Option<&str>,
        wire: ResponsesWire,
        messages: &[Message],
        tools: &[ToolSpec],
        image_store: Option<&Path>,
    ) -> Self {
        let instructions = messages
            .iter()
            .filter_map(|message| match message {
                Message::System { content } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut encoded_images = Vec::new();
        let input = messages.iter().filter_map(|message| match message {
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
        }).flat_map(|value| match value { Value::Array(values) => values, value => vec![value] }).collect();
        let tools = tools.iter().map(|tool| json!({"type":"function","name":tool.name,"description":tool.description,"parameters":tool.parameters,"strict":false})).collect();
        Self {
            model,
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
        }
    }
}

#[cfg(test)]
mod tests;
