//! Minimal persistent Responses WebSocket transport.
//!
//! Only the ChatGPT Codex wire uses this. One [`Connection`] belongs to one
//! `CodexModel` instance: it is moved out of the model for a turn, and is
//! dropped (not shared, not persisted) on cancellation or any transport
//! error. HTTP SSE remains the complete fallback.

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{Value, json};

use crate::agent::{AssistantMessage, Usage};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use super::{
    DeltaSink, ResponsesRequest, ResponsesWire, StreamAccumulator, WsContinuation, WsState,
    is_retryable_stream_failure, request_header_pairs,
};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) struct Connection {
    socket: Socket,
    max_message_bytes: Option<usize>,
}

impl Connection {
    /// Open one WebSocket connection with the same auth/session headers as
    /// the HTTP wire. Redirects are never followed: a 3xx is a handshake
    /// failure, and the caller falls back to the same host over HTTP.
    pub(super) async fn connect(
        url: &str,
        headers: &[(&str, String)],
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        let mut request = url.into_client_request().map_err(|error| {
            anyhow!("cannot build Responses WebSocket request for {url}: {error}")
        })?;
        for (name, value) in headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                anyhow!("invalid Responses WebSocket header name {name}: {error}")
            })?;
            let header_value = HeaderValue::from_str(value)
                .map_err(|error| anyhow!("invalid Responses WebSocket header {name}: {error}"))?;
            request.headers_mut().insert(header_name, header_value);
        }
        let (socket, response) = tokio::time::timeout(timeout, connect_async(request))
            .await
            .map_err(|_| anyhow!("Responses WebSocket connect timed out"))?
            .map_err(|error| match error {
                tokio_tungstenite::tungstenite::Error::Http(response) => {
                    let status = response.status();
                    if status.is_redirection() {
                        anyhow!("Responses WebSocket refused redirect HTTP {status}")
                    } else {
                        anyhow!("Responses WebSocket handshake failed: HTTP {status}")
                    }
                }
                other => anyhow!("Responses WebSocket handshake failed: {other}"),
            })?;
        if response.status()
            != tokio_tungstenite::tungstenite::http::StatusCode::SWITCHING_PROTOCOLS
        {
            bail!(
                "Responses WebSocket handshake failed: HTTP {}",
                response.status()
            );
        }
        let max_message_bytes = response
            .headers()
            .get("x-codex-websocket-max-message-bytes")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok());
        Ok(Self {
            socket,
            max_message_bytes,
        })
    }

    /// Send one `response.create` JSON text message.
    pub(super) async fn send_text(&mut self, text: String) -> anyhow::Result<()> {
        if self
            .max_message_bytes
            .is_some_and(|limit| text.len() > limit)
        {
            bail!("Responses WebSocket message exceeds the server's limit");
        }
        self.socket
            .send(Message::Text(text.into()))
            .await
            .map_err(|error| anyhow!("Responses WebSocket send failed: {error}"))
    }

    /// Read the next JSON text message. `Ok(None)` means the server closed the
    /// connection before `response.completed`.
    pub(super) async fn next_text(&mut self) -> anyhow::Result<Option<String>> {
        loop {
            let Some(message) = self.socket.next().await else {
                return Ok(None);
            };
            let message =
                message.map_err(|error| anyhow!("Responses WebSocket receive failed: {error}"))?;
            match message {
                Message::Text(text) => {
                    if self
                        .max_message_bytes
                        .is_some_and(|limit| text.len() > limit)
                    {
                        bail!("Responses WebSocket message exceeds the server's limit");
                    }
                    return Ok(Some(text.as_str().to_owned()));
                }
                Message::Binary(_) => bail!("Responses WebSocket returned a binary frame"),
                Message::Close(_) => return Ok(None),
                Message::Ping(payload) => {
                    self.socket
                        .send(Message::Pong(payload))
                        .await
                        .map_err(|error| anyhow!("Responses WebSocket pong failed: {error}"))?;
                }
                Message::Pong(_) | Message::Frame(_) => {}
            }
        }
    }
}

const WS_BETA_HEADER_VALUE: &str = "responses_websockets=2026-02-06";
#[cfg(not(test))]
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(not(test))]
const WS_RESPONSE_TIMEOUT: Duration = Duration::from_secs(600);
#[cfg(test)]
const WS_RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Result of one WebSocket attempt. `Fallback` is only returned before any
/// visible delta; errors after a delta are `Fatal` so the UI/log never sees a
/// silent replay over HTTP.
pub(super) enum Outcome {
    Complete {
        message: AssistantMessage,
        usage: Option<Usage>,
    },
    Fallback,
    Fatal(anyhow::Error),
}

/// WebSocket URL for an endpoint. Production `https://` becomes `wss://`;
/// explicit `ws://`/`wss://` is kept. Plain `http://` is deliberately not
/// upgraded, so custom HTTP test endpoints and local shims never see a
/// surprise handshake.
pub(super) fn url(endpoint: &str) -> Option<String> {
    if endpoint.starts_with("ws://") || endpoint.starts_with("wss://") {
        Some(endpoint.to_owned())
    } else {
        endpoint
            .strip_prefix("https://")
            .map(|rest| format!("wss://{rest}"))
    }
}

/// Identity fields that must not change between a completed response and its
/// continuation. Token refresh is allowed (the bearer itself is not hashed);
/// account, session cache key, model, instructions, tools and wire options
/// are not.
fn ws_request_fingerprint(
    request: &ResponsesRequest<'_>,
    url: &str,
    account_id: Option<&str>,
) -> [u8; 32] {
    json_digest(&json!({
        "endpoint": url,
        "account_id": account_id,
        "model": request.model,
        "prompt_cache_key": request.prompt_cache_key,
        "instructions": request.instructions,
        "tools": request.tools,
        "tool_choice": request.tool_choice,
        "parallel_tool_calls": request.parallel_tool_calls,
        "store": request.store,
        "include": request.include,
        "reasoning": request.reasoning,
    }))
}

fn nested_error_code(value: &Value) -> Option<&str> {
    value
        .get("error")
        .and_then(|error| error.get("code"))
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| response.get("error"))
                .and_then(|error| error.get("code"))
        })
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| response.get("code"))
        })
        .or_else(|| value.get("code"))
        .and_then(Value::as_str)
}

fn nested_error_message(value: &Value) -> Option<&str> {
    value
        .get("error")
        .and_then(|error| error.get("message"))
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
}

fn event_status(value: &Value) -> Option<u64> {
    value
        .get("status")
        .and_then(Value::as_u64)
        .or_else(|| value.get("status_code").and_then(Value::as_u64))
        .or_else(|| {
            value
                .get("error")
                .and_then(|error| error.get("status"))
                .and_then(Value::as_u64)
        })
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| response.get("status"))
                .and_then(Value::as_u64)
        })
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| response.get("error"))
                .and_then(|error| error.get("status"))
                .and_then(Value::as_u64)
        })
}

/// Only a client-error event that names an image, on a request whose messages
/// carry image references, is sent through the existing HTTP 4xx image
/// classification. The WS path never duplicates that classification.
fn is_image_rejection_event(value: &Value, has_images: bool) -> bool {
    has_images
        && event_status(value).is_some_and(|status| (400..500).contains(&status))
        && (nested_error_code(value)
            .is_some_and(|code| code.to_ascii_lowercase().contains("image"))
            || nested_error_message(value)
                .is_some_and(|message| message.to_ascii_lowercase().contains("image")))
}

fn ws_stream_failure(error: anyhow::Error, emitted_delta: bool) -> Outcome {
    if emitted_delta {
        Outcome::Fatal(error)
    } else {
        Outcome::Fallback
    }
}

/// One WebSocket turn. The connection is taken out of the model before the
/// first await and is put back only after a completed response; cancellation
/// or any error drops it. A new connection always sends a full request
/// because the server's continuation cache is connection-local.
pub(super) async fn complete(
    state: &mut Option<Box<WsState>>,
    disabled: &mut bool,
    url: &str,
    request: &ResponsesRequest<'_>,
    bearer: Option<String>,
    account_id: Option<String>,
    on_delta: &mut DeltaSink<'_>,
) -> Outcome {
    let handshake = handshake_identity(
        url,
        account_id.as_deref(),
        bearer.as_deref(),
        request.prompt_cache_key.as_deref(),
    );
    // A changed account, credential, session, or endpoint must never reuse
    // the old authenticated socket, even for a full request.
    if state
        .as_ref()
        .is_some_and(|state| state.handshake != handshake)
    {
        *state = None;
    }
    let mut ws_state = match state.take() {
        Some(state) => state,
        None => {
            let mut headers =
                request_header_pairs(request, bearer.as_deref(), account_id.as_deref());
            headers.push(("OpenAI-Beta", WS_BETA_HEADER_VALUE.to_owned()));
            match Connection::connect(url, &headers, WS_CONNECT_TIMEOUT).await {
                Ok(connection) => Box::new(WsState {
                    connection,
                    handshake,
                    continuation: None,
                }),
                Err(_) => {
                    // Sticky: do not retry the same failing upgrade on every
                    // turn of this model instance.
                    *disabled = true;
                    return Outcome::Fallback;
                }
            }
        }
    };

    let fingerprint = ws_request_fingerprint(request, url, account_id.as_deref());
    let prefix_len = ws_state.continuation.as_ref().and_then(|continuation| {
        if continuation.request != fingerprint || request.input.len() <= continuation.prefix_len {
            return None;
        }
        (ws_prefix_digest(&request.input[..continuation.prefix_len], &[])
            == continuation.prefix_digest)
            .then_some(continuation.prefix_len)
    });
    let text = {
        let input = match prefix_len {
            Some(prefix) => &request.input[prefix..],
            None => request.input.as_slice(),
        };
        let previous_response_id = prefix_len.and_then(|_| {
            ws_state
                .continuation
                .as_ref()
                .map(|continuation| continuation.response_id.as_str())
        });
        match encode_request(request, input, previous_response_id) {
            Ok(text) => text,
            Err(error) => return Outcome::Fatal(error),
        }
    };

    let deadline = tokio::time::Instant::now() + WS_RESPONSE_TIMEOUT;
    match tokio::time::timeout_at(deadline, ws_state.connection.send_text(text)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) | Err(_) => return Outcome::Fallback,
    }

    let mut accumulator = StreamAccumulator {
        capture_output: true,
        ..Default::default()
    };
    loop {
        let text = match tokio::time::timeout_at(deadline, ws_state.connection.next_text()).await {
            Ok(Ok(Some(text))) => text,
            Ok(Ok(None)) => {
                let error = anyhow!("Responses WebSocket closed before response.completed");
                return ws_stream_failure(error, accumulator.emitted_delta);
            }
            Ok(Err(error)) => {
                let error = error.context("Responses WebSocket ended before response.completed");
                return ws_stream_failure(error, accumulator.emitted_delta);
            }
            Err(_) => {
                let error = anyhow!("Responses WebSocket timed out before response.completed");
                return ws_stream_failure(error, accumulator.emitted_delta);
            }
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                let error = anyhow!(error).context("cannot decode Responses WebSocket event");
                return ws_stream_failure(error, accumulator.emitted_delta);
            }
        };
        // The connection-local cache can evict store=false responses, and a
        // failed response may nest previous_response_not_found under
        // response.error.code. Before any visible delta, retry as full HTTP
        // SSE. A client-error event that clearly names an image on a request
        // carrying images also falls back so the existing HTTP 4xx image
        // classification runs; other business errors stay fatal.
        if !accumulator.emitted_delta {
            if nested_error_code(&value) == Some("previous_response_not_found") {
                return Outcome::Fallback;
            }
            if is_image_rejection_event(&value, request.has_image_refs) {
                return Outcome::Fallback;
            }
        }
        if let Err(error) = accumulator.handle_event(&value, "", ResponsesWire::ChatGpt, on_delta) {
            // Keep the HTTP classifier: a delta-free overload is retryable
            // over SSE, while a visible delta or a substantive provider error
            // is returned instead of being replayed.
            if !accumulator.emitted_delta && is_retryable_stream_failure(&error) {
                return Outcome::Fallback;
            }
            return Outcome::Fatal(error);
        }
        if accumulator.completed {
            break;
        }
    }

    if let Err(error) = accumulator.reconcile_output() {
        return Outcome::Fatal(error);
    }
    let response_id = accumulator.response_id.clone();
    let message = accumulator.take_message();
    let usage = accumulator.usage.take();
    // Only an explicit completed response with an id and reconciled output
    // may seed a continuation. Done items are authoritative; the terminal
    // response.output may fill missing text/calls when the provider omits
    // done items.
    let continuation = response_id.filter(|id| !id.is_empty()).map(|response_id| {
        let output = replay_items(&message);
        WsContinuation {
            response_id,
            prefix_len: request.input.len() + output.len(),
            prefix_digest: ws_prefix_digest(&request.input, &output),
            request: fingerprint,
        }
    });
    ws_state.continuation = continuation;
    *state = Some(ws_state);
    Outcome::Complete { message, usage }
}

/// Digest of what authenticated the socket: endpoint, account, auth material
/// and session cache key. The bearer itself is never stored, only hashed.
fn handshake_identity(
    url: &str,
    account_id: Option<&str>,
    bearer: Option<&str>,
    session: Option<&str>,
) -> [u8; 32] {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"e-agent:codex-ws-handshake\0");
    for part in [Some(url), account_id, bearer, session] {
        match part {
            Some(value) => {
                hasher.update([1u8]);
                hasher.update((value.len() as u64).to_le_bytes());
                hasher.update(value.as_bytes());
            }
            None => hasher.update([0u8]),
        }
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Borrowed `response.create` body. `input`, tools, instructions and reasoning
/// are serialized by reference, so a full WS turn never deep-copies the
/// history (which can contain large base64 image data).
#[derive(Serialize)]
struct CreateBody<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    model: &'a str,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    input: &'a [Value],
    tools: &'a [Value],
    tool_choice: &'a str,
    parallel_tool_calls: bool,
    store: bool,
    include: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<&'a Value>,
}

fn encode_request(
    request: &ResponsesRequest<'_>,
    input: &[Value],
    previous_response_id: Option<&str>,
) -> anyhow::Result<String> {
    serde_json::to_string(&CreateBody {
        kind: "response.create",
        model: request.model,
        stream: true,
        previous_response_id,
        prompt_cache_key: request.prompt_cache_key.as_deref(),
        instructions: request.instructions.as_deref(),
        input,
        tools: request.tools.as_slice(),
        tool_choice: request.tool_choice,
        parallel_tool_calls: request.parallel_tool_calls,
        store: request.store,
        include: request.include.as_slice(),
        reasoning: request.reasoning.as_ref(),
    })
    .context("cannot encode Responses WebSocket request")
}

fn json_digest(value: &Value) -> [u8; 32] {
    use sha2::Digest;
    let bytes = serde_json::to_vec(value).expect("wire items are always JSON serializable");
    let digest = sha2::Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Rolling SHA-256 over a wire-input prefix followed by the canonical replay
/// items. Length prefixes keep item boundaries unambiguous, and no base64
/// item copy is retained across turns.
fn ws_prefix_digest(input: &[Value], output: &[Value]) -> [u8; 32] {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"e-agent:codex-ws-prefix\0");
    for item in input.iter().chain(output) {
        let bytes = serde_json::to_vec(item).expect("wire items are always JSON serializable");
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Canonical non-reasoning items this crate replays in the next request,
/// built from the reconciled assistant message. Reasoning is never replayed.
fn replay_items(message: &AssistantMessage) -> Vec<Value> {
    let mut replay = Vec::new();
    if let Some(content) = &message.content {
        replay.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": content}],
        }));
    }
    replay.extend(message.tool_calls.iter().map(|call| {
        json!({
            "type": "function_call",
            "name": call.name,
            "arguments": call.arguments,
            "call_id": call.id,
        })
    }));
    replay
}
