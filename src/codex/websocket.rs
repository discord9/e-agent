//! Incremental Responses WebSocket v2 transport for the real ChatGPT
//! subscription wire. `src/codex.rs` owns the HTTP path, request assembly and
//! the shared event accumulation/usage/tool/error rules.
//!
//! Protocol contract followed from the official Codex client:
//! - same URL as the HTTP endpoint with `wss://` (`/backend-api/codex/responses`);
//! - handshake reuses the existing auth/account/originator/user-agent/session
//!   headers plus `OpenAI-Beta: responses_websockets=2026-02-06`;
//! - each frame is a `response.create` JSON object (no `instructions` field:
//!   local System messages become developer input items);
//! - an incremental follow-up sends `previous_response_id` plus only the new
//!   input items, on the same connection, when every non-input property is
//!   unchanged and the current input has the previous full input plus the
//!   server-returned assistant output as an exact prefix;
//! - text payloads larger than 1 MiB are fragmented in 1 MiB frames.

use super::*;
use anyhow::anyhow;
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// Official Codex `OPENAI_BETA_HEADER` value for the v2 responses websocket.
const RESPONSES_WEBSOCKETS_BETA: &str = "responses_websockets=2026-02-06";
/// Official `FRAGMENT_SIZE`: text messages are sent as 1 MiB frames.
const FRAGMENT_SIZE: usize = 1024 * 1024;
/// Bounded transport timeouts: handshake, a single write/flush, and waiting
/// between server frames.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

type ResponsesSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Live connection owned by one model instance plus its incremental baseline.
/// Credentials are represented only by an irreversible fingerprint, never by
/// plaintext tokens.
pub(super) struct WsState {
    stream: ResponsesSocket,
    credential: [u8; 32],
    baseline: Option<Baseline>,
}

/// Everything needed to safely continue on this same socket: the unique
/// successful `response.completed` id, a digest of the non-input request
/// properties, and per-item SHA-256 fingerprints of the last full input plus
/// the server-returned assistant output mapped to history. No image bytes or
/// request bodies are retained.
struct Baseline {
    response_id: String,
    properties: [u8; 32],
    input: Vec<[u8; 32]>,
}

/// A single WebSocket attempt's result. `Fallback` and `Overloaded` are only
/// returned before any output was produced; any failure after output was
/// produced is a terminal `Err`.
pub(super) enum WsOutcome {
    Completed((AssistantMessage, Option<Usage>)),
    /// Safe to reissue the full request over HTTP right away.
    Fallback,
    /// Delta-free provider overload: counted against the existing retry budget.
    Overloaded(anyhow::Error),
}

/// True when the process has an HTTP(S) proxy environment configured.
/// tokio-tungstenite does not implement proxy support, so the subscription
/// wire must keep using the original HTTP path instead of bypassing the proxy.
/// Tests use local loopback WS endpoints and are never gated by ambient proxy
/// variables (test-only exception; production stays conservative).
#[cfg(not(test))]
pub(super) fn proxy_configured() -> bool {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .any(|value| !value.is_empty())
}

#[cfg(test)]
pub(super) fn proxy_configured() -> bool {
    false
}

fn credential_fingerprint(access_token: &str, account_id: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"e-agent:codex-ws-credential\0");
    hasher.update(access_token.as_bytes());
    hasher.update(b"\0");
    hasher.update(account_id.as_bytes());
    digest_array(hasher)
}

fn digest_array(hasher: Sha256) -> [u8; 32] {
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn item_fingerprint(value: &Value) -> anyhow::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(value)?);
    Ok(digest_array(hasher))
}

fn handshake_headers(
    access_token: &str,
    account_id: &str,
    prompt_cache_key: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("Authorization", format!("Bearer {access_token}")),
        ("ChatGPT-Account-ID", account_id.to_owned()),
        ("originator", "codex_cli_rs".to_owned()),
        ("user-agent", "codex_cli_rs/0.0.0 (e-agent)".to_owned()),
        ("OpenAI-Beta", RESPONSES_WEBSOCKETS_BETA.to_owned()),
    ];
    if let Some(key) = prompt_cache_key {
        headers.push(("session-id", key.to_owned()));
        headers.push(("x-client-request-id", key.to_owned()));
    }
    headers
}

async fn connect(
    endpoint: &str,
    headers: &[(&'static str, String)],
    credential: [u8; 32],
) -> Option<WsState> {
    let mut request = endpoint.into_client_request().ok()?;
    for (name, value) in headers {
        let value = HeaderValue::from_str(value).ok()?;
        request.headers_mut().insert(*name, value);
    }
    let connect = tokio_tungstenite::connect_async_with_config(request, None, true);
    let (stream, _response) = tokio::time::timeout(CONNECT_TIMEOUT, connect)
        .await
        .ok()?
        .ok()?;
    Some(WsState {
        stream,
        credential,
        baseline: None,
    })
}

/// A clean `response.completed` ends the response; any frame already buffered
/// on a reused socket is stale and must not be consumed as the next request's
/// response. Retire the socket (the caller falls back to full HTTP) instead.
async fn has_stale_frames(stream: &mut ResponsesSocket) -> bool {
    for _ in 0..8 {
        match tokio::time::timeout(Duration::ZERO, stream.next()).await {
            Err(_) => return false,
            Ok(None) | Ok(Some(Err(_))) => return true,
            Ok(Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Frame(_)))) => continue,
            Ok(Some(Ok(_))) => return true,
        }
    }
    true
}

fn instructions_item(request: &ResponsesRequest) -> Option<Value> {
    request.instructions.as_ref().map(|text| {
        json!({
            "type": "message",
            "role": "developer",
            "content": [{"type": "input_text", "text": text}],
        })
    })
}

/// The local System instructions (`instructions` field on the HTTP wire) have
/// no `instructions` field on the official WebSocket `response.create`, so
/// they are mapped to a developer input item and never dropped. The marked
/// static prefix (when present) stays the first input item.
fn ws_input_items<'a>(
    request: &'a ResponsesRequest,
    instructions: &'a Option<Value>,
) -> Vec<&'a Value> {
    let insert_at = if request.static_prefix && !request.input.is_empty() {
        1
    } else {
        0
    };
    let mut items = Vec::with_capacity(request.input.len() + usize::from(instructions.is_some()));
    for (index, item) in request.input.iter().enumerate() {
        if index == insert_at
            && let Some(instructions) = instructions
        {
            items.push(instructions);
        }
        items.push(item);
    }
    if insert_at >= request.input.len()
        && let Some(instructions) = instructions
    {
        items.push(instructions);
    }
    items
}

/// Non-input request properties that must be identical before an incremental
/// continuation is allowed (the official `responses_request_properties_mismatch`
/// rule). `instructions` is included because its change must force a full
/// request even though the WS body carries it as an input item.
#[derive(Serialize)]
struct WsProperties<'a> {
    model: &'a str,
    instructions: &'a Option<String>,
    tools: &'a [Value],
    tool_choice: &'a str,
    parallel_tool_calls: bool,
    reasoning: &'a Option<Value>,
    store: bool,
    stream: bool,
    include: &'a [String],
    prompt_cache_key: &'a Option<String>,
}

fn properties_hash(request: &ResponsesRequest) -> anyhow::Result<[u8; 32]> {
    let properties = WsProperties {
        model: request.model.as_str(),
        instructions: &request.instructions,
        tools: &request.tools,
        tool_choice: request.tool_choice,
        parallel_tool_calls: request.parallel_tool_calls,
        reasoning: &request.reasoning,
        store: request.store,
        stream: request.stream,
        include: &request.include,
        prompt_cache_key: &request.prompt_cache_key,
    };
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(&properties)?);
    Ok(digest_array(hasher))
}

/// One `response.create` WebSocket payload. Routing fields (`type`, `model`,
/// `stream`) precede `input`, mirroring the official `ResponseCreateWsRequest`
/// field order. There is deliberately no `instructions` field.
#[derive(Serialize)]
struct WsRequestPayload<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    model: &'a str,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<String>,
    input: &'a [&'a Value],
    tools: &'a [Value],
    tool_choice: &'a str,
    parallel_tool_calls: bool,
    reasoning: Option<&'a Value>,
    store: bool,
    include: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
}

fn request_frames(text: &str) -> Vec<WsMessage> {
    let bytes = text.as_bytes();
    if bytes.len() <= FRAGMENT_SIZE {
        return vec![WsMessage::Text(text.to_owned().into())];
    }
    let mut frames = Vec::with_capacity(bytes.len().div_ceil(FRAGMENT_SIZE));
    for (index, chunk) in bytes.chunks(FRAGMENT_SIZE).enumerate() {
        let opcode = if index == 0 {
            Data::Text
        } else {
            Data::Continue
        };
        let is_final = (index + 1) * FRAGMENT_SIZE >= bytes.len();
        frames.push(WsMessage::Frame(Frame::message(
            chunk.to_vec(),
            OpCode::Data(opcode),
            is_final,
        )));
    }
    frames
}

async fn send_request(stream: &mut ResponsesSocket, text: &str) -> anyhow::Result<()> {
    let send = async {
        for frame in request_frames(text) {
            stream
                .feed(frame)
                .await
                .map_err(|error| anyhow!("websocket write failed: {error}"))?;
        }
        stream
            .flush()
            .await
            .map_err(|error| anyhow!("websocket flush failed: {error}"))?;
        Ok::<(), anyhow::Error>(())
    };
    tokio::time::timeout(WRITE_TIMEOUT, send)
        .await
        .map_err(|_| anyhow!("websocket write timed out"))?
}

/// Byte length of the full (non-incremental) WS request JSON for a request,
/// used by tests to report the real incremental transmission saving.
#[cfg(test)]
pub(super) fn full_payload_len(request: &ResponsesRequest) -> anyhow::Result<usize> {
    let instructions_item = instructions_item(request);
    let items = ws_input_items(request, &instructions_item);
    let payload = WsRequestPayload {
        kind: "response.create",
        model: request.model.as_str(),
        stream: request.stream,
        previous_response_id: None,
        input: &items,
        tools: &request.tools,
        tool_choice: request.tool_choice,
        parallel_tool_calls: request.parallel_tool_calls,
        reasoning: request.reasoning.as_ref(),
        store: request.store,
        include: &request.include,
        prompt_cache_key: request.prompt_cache_key.as_deref(),
    };
    Ok(serde_json::to_string(&payload)?.len())
}

fn error_code(error: Option<&Value>) -> Option<&str> {
    error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
}

/// An explicit wrapped WebSocket error event (`type:"error"` with a numeric
/// 4xx `status` and an `error` object) uses the existing HTTP
/// [`ImageRejection::classify`] classifier on the original event payload.
/// Returns `None` for every other event, so ordinary provider errors are
/// never reclassified or masked.
fn wrapped_image_rejection(
    value: &Value,
    payload: &str,
    messages: &[Message],
) -> Option<ImageRejection> {
    if value.get("type").and_then(Value::as_str) != Some("error")
        || value.get("error").and_then(Value::as_object).is_none()
    {
        return None;
    }
    let status = wrapped_status(value)?;
    if !status.is_client_error() {
        return None;
    }
    ImageRejection::classify(status, payload, messages)
}

/// Top-level wrapped WebSocket error status: official servers use `status`
/// (some send `status_code`); numeric strings are accepted too.
fn wrapped_status(value: &Value) -> Option<reqwest::StatusCode> {
    let raw = value.get("status").or_else(|| value.get("status_code"))?;
    let code = raw
        .as_u64()
        .and_then(|code| u16::try_from(code).ok())
        .or_else(|| raw.as_str().and_then(|code| code.parse::<u16>().ok()))?;
    reqwest::StatusCode::from_u16(code).ok()
}

fn wrapped_error_code(value: &Value) -> Option<&str> {
    value
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
}

/// Wrapped `type:"error"` event that the existing HTTP path would recover
/// from (official `websocket_connection_limit_reached`, 401 refresh, or the
/// existing 403/5xx retryable HTTP statuses). Only used before any output.
fn wrapped_retryable_error(value: &Value) -> bool {
    if value.get("type").and_then(Value::as_str) != Some("error") {
        return false;
    }
    if wrapped_error_code(value) == Some("websocket_connection_limit_reached") {
        return true;
    }
    wrapped_status(value).is_some_and(|status| {
        status == reqwest::StatusCode::UNAUTHORIZED || is_retryable_http_status(status)
    })
}

fn is_previous_response_not_found(value: &Value) -> bool {
    error_code(value.get("error")) == Some("previous_response_not_found")
        || error_code(
            value
                .get("response")
                .and_then(|response| response.get("error")),
        ) == Some("previous_response_not_found")
}

/// A transport failure is only fallback-safe before any real output (delta or
/// output item/tool call) reached the caller.
fn failure_after_output(accumulator: &StreamAccumulator, detail: &str) -> Option<anyhow::Error> {
    accumulator
        .received_output()
        .then(|| anyhow!("ChatGPT Responses websocket failed after output started: {detail}"))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn complete(
    state: &mut Option<Box<WsState>>,
    endpoint: &str,
    access_token: &str,
    account_id: &str,
    prompt_cache_key: Option<&str>,
    request: &ResponsesRequest,
    messages: &[Message],
    on_delta: &mut DeltaSink<'_>,
) -> anyhow::Result<WsOutcome> {
    let credential = credential_fingerprint(access_token, account_id);
    // Take the connection out for the whole request: a cancelled future drops
    // the socket together with its baseline, so the next call cannot read a
    // previous response's residual frames or continue a stale response id.
    let mut connection: Option<Box<WsState>> = state.take();
    if connection
        .as_ref()
        .is_some_and(|connection| connection.credential != credential)
    {
        // Rotated access token/account: never reuse a socket opened with the
        // old credential.
        connection = None;
    }
    let reused = connection.is_some();
    let headers = handshake_headers(access_token, account_id, prompt_cache_key);
    let mut connection = match connection {
        Some(connection) => connection,
        None => match connect(endpoint, &headers, credential).await {
            Some(connection) => Box::new(connection),
            None => return Ok(WsOutcome::Fallback),
        },
    };
    if reused && has_stale_frames(&mut connection.stream).await {
        return Ok(WsOutcome::Fallback);
    }

    let instructions_item = instructions_item(request);
    let items = ws_input_items(request, &instructions_item);
    let fingerprints = items
        .iter()
        .map(|item| item_fingerprint(item))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let properties = properties_hash(request)?;
    let (previous_response_id, start) = match connection.baseline.as_ref() {
        Some(baseline)
            if baseline.properties == properties
                && fingerprints.len() >= baseline.input.len()
                && fingerprints[..baseline.input.len()] == baseline.input[..] =>
        {
            (Some(baseline.response_id.clone()), baseline.input.len())
        }
        _ => (None, 0),
    };
    let sent_previous_response_id = previous_response_id.is_some();
    let payload = WsRequestPayload {
        kind: "response.create",
        model: request.model.as_str(),
        stream: request.stream,
        previous_response_id,
        input: &items[start..],
        tools: &request.tools,
        tool_choice: request.tool_choice,
        parallel_tool_calls: request.parallel_tool_calls,
        reasoning: request.reasoning.as_ref(),
        store: request.store,
        include: &request.include,
        prompt_cache_key: request.prompt_cache_key.as_deref(),
    };
    let text = serde_json::to_string(&payload)?;
    // Existing tracing mechanism only: transport/incremental item count/bytes,
    // never request content or response IDs.
    tracing::debug!(
        transport = "responses_websocket",
        incremental = sent_previous_response_id,
        delta_items = items.len() - start,
        bytes = text.len(),
        "responses websocket request"
    );
    if send_request(&mut connection.stream, &text).await.is_err() {
        return Ok(WsOutcome::Fallback);
    }

    let mut accumulator = StreamAccumulator::new(ResponsesWire::ChatGpt);
    loop {
        let next = match tokio::time::timeout(READ_IDLE_TIMEOUT, connection.stream.next()).await {
            Ok(next) => next,
            Err(_) => {
                if let Some(error) = failure_after_output(&accumulator, "idle timeout") {
                    return Err(error);
                }
                return Ok(WsOutcome::Fallback);
            }
        };
        let message = match next {
            Some(Ok(message)) => message,
            Some(Err(error)) => {
                let detail = error.to_string();
                if let Some(error) = failure_after_output(&accumulator, &detail) {
                    return Err(error);
                }
                return Ok(WsOutcome::Fallback);
            }
            None => {
                if let Some(error) = failure_after_output(&accumulator, "connection closed") {
                    return Err(error);
                }
                return Ok(WsOutcome::Fallback);
            }
        };
        match message {
            WsMessage::Text(text) => {
                let value: Value = match serde_json::from_str(text.as_str()) {
                    Ok(value) => value,
                    Err(error) => {
                        if accumulator.received_output() {
                            return Err(anyhow::Error::new(error)
                                .context("cannot decode ChatGPT Responses websocket event"));
                        }
                        return Ok(WsOutcome::Fallback);
                    }
                };
                let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
                if kind == "error"
                    && !accumulator.received_output()
                    && wrapped_status(&value) == Some(reqwest::StatusCode::UNAUTHORIZED)
                {
                    // A wrapped 401 always uses the existing HTTP auth
                    // recovery first, even when its message mentions images
                    // or overload: it must not be misclassified as an image
                    // rejection or an overload retry.
                    return Ok(WsOutcome::Fallback);
                }
                if kind == "error"
                    && !accumulator.received_output()
                    && let Some(rejection) =
                        wrapped_image_rejection(&value, text.as_str(), messages)
                {
                    // Same typed classifier as the HTTP 4xx path, but only
                    // before any delta/output item: a recovery retry after
                    // visible output would regenerate/duplicate content, and
                    // non-image errors keep their ordinary model-error path.
                    return Err(anyhow::Error::new(rejection));
                }
                if sent_previous_response_id
                    && matches!(
                        kind,
                        "response.failed" | "response.incomplete" | "error" | "response.error"
                    )
                    && !accumulator.received_output()
                    && is_previous_response_not_found(&value)
                {
                    // The server rejected our previous_response_id before any
                    // output: retrying as a full request is safe. Ordinary
                    // model errors are never converted into this fallback.
                    return Ok(WsOutcome::Fallback);
                }
                let overload_error = matches!(
                    kind,
                    "response.failed" | "response.incomplete" | "error" | "response.error"
                ) && provider_error(&value)
                    .contains(PROVIDER_OVERLOADED_MESSAGE);
                if !accumulator.received_output()
                    && !overload_error
                    && wrapped_retryable_error(&value)
                {
                    // Explicit wrapped retryable errors (connection limit,
                    // 401, existing 403/5xx rule) reuse the existing HTTP
                    // recovery path only before any output. Overload keeps
                    // its own shared retry budget below.
                    return Ok(WsOutcome::Fallback);
                }
                if let Err(error) = accumulator.handle_event(&value, kind, on_delta) {
                    if error.downcast_ref::<ProviderOverloaded>().is_some()
                        && !accumulator.received_output()
                        && !accumulator.emitted_delta()
                    {
                        return Ok(WsOutcome::Overloaded(error));
                    }
                    return Err(error);
                }
                if accumulator.completed() {
                    break;
                }
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Frame(_) => {}
            WsMessage::Close(_) => {
                if let Some(error) = failure_after_output(&accumulator, "server closed") {
                    return Err(error);
                }
                return Ok(WsOutcome::Fallback);
            }
            WsMessage::Binary(_) => {
                if let Some(error) = failure_after_output(&accumulator, "unexpected binary frame") {
                    return Err(error);
                }
                return Ok(WsOutcome::Fallback);
            }
        }
    }

    let (message, usage, completed_id, output_matches) = accumulator.finish_checked()?;
    let baseline = match completed_id {
        // Only a unique completed id whose server-visible output losslessly
        // maps to the local assistant history may seed a continuation.
        Some(response_id) if output_matches => {
            let mut input = fingerprints;
            for item in assistant_input_items(&message, ResponsesWire::ChatGpt) {
                input.push(item_fingerprint(&item)?);
            }
            Some(Baseline {
                response_id,
                properties,
                input,
            })
        }
        _ => None,
    };
    connection.baseline = baseline;
    *state = Some(connection);
    Ok(WsOutcome::Completed((message, usage)))
}
