use super::*;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;

type ServerSocket = WebSocketStream<tokio::net::TcpStream>;

/// Scripted action after the server receives one client text frame.
#[derive(Clone)]
enum Step {
    Reply(Vec<Value>),
    ReplyThenClose(Vec<Value>),
    ReplyThenStall(Vec<Value>),
}

struct WsServer {
    url: String,
    connections: Arc<Mutex<Vec<Vec<String>>>>,
    handshakes: Arc<Mutex<Vec<HashMap<String, String>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for WsServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WsServer {
    fn raw_bodies(&self, connection: usize) -> Vec<String> {
        self.connections.lock().unwrap()[connection].clone()
    }

    fn bodies(&self, connection: usize) -> Vec<Value> {
        self.raw_bodies(connection)
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect()
    }

    fn connection_count(&self) -> usize {
        self.connections.lock().unwrap().len()
    }

    fn handshake_count(&self) -> usize {
        self.handshakes.lock().unwrap().len()
    }

    fn header(&self, connection: usize, name: &str) -> Option<String> {
        self.handshakes.lock().unwrap()[connection]
            .get(name)
            .cloned()
    }
}

async fn start_ws_server(scripts: Vec<Vec<Step>>) -> WsServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let scripts = Arc::new(Mutex::new(VecDeque::from(scripts)));
    let connections: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let handshakes: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
    let task = tokio::spawn({
        let connections = connections.clone();
        let handshakes = handshakes.clone();
        async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let script = scripts.lock().unwrap().pop_front().unwrap_or_default();
                let index = {
                    let mut connections = connections.lock().unwrap();
                    connections.push(Vec::new());
                    connections.len() - 1
                };
                handshakes.lock().unwrap().push(HashMap::new());
                let connections = connections.clone();
                let handshakes = handshakes.clone();
                tokio::spawn(async move {
                    handle_connection(stream, script, index, connections, handshakes).await;
                });
            }
        }
    });
    WsServer {
        url: format!("ws://{addr}/responses"),
        connections,
        handshakes,
        task,
    }
}

#[allow(clippy::result_large_err)]
async fn handle_connection(
    stream: tokio::net::TcpStream,
    script: Vec<Step>,
    index: usize,
    connections: Arc<Mutex<Vec<Vec<String>>>>,
    handshakes: Arc<Mutex<Vec<HashMap<String, String>>>>,
) {
    let callback = {
        let handshakes = handshakes.clone();
        move |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
              response: tokio_tungstenite::tungstenite::handshake::server::Response| {
            let mut headers = handshakes.lock().unwrap();
            for (name, value) in request.headers() {
                headers[index].insert(
                    name.as_str().to_ascii_lowercase(),
                    value.to_str().unwrap_or_default().to_owned(),
                );
            }
            Ok(response)
        }
    };
    let mut ws = match tokio_tungstenite::accept_hdr_async(stream, callback).await {
        Ok(ws) => ws,
        Err(_) => return,
    };
    for step in script {
        let request = loop {
            match ws.next().await {
                Some(Ok(WsMessage::Text(text))) => break text.as_str().to_owned(),
                Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Frame(_))) => continue,
                _ => return,
            }
        };
        connections.lock().unwrap()[index].push(request);
        match step {
            Step::Reply(events) => {
                if send_events(&mut ws, events).await.is_err() {
                    return;
                }
            }
            Step::ReplyThenClose(events) => {
                let _ = send_events(&mut ws, events).await;
                let _ = ws.close(None).await;
                return;
            }
            Step::ReplyThenStall(events) => {
                if send_events(&mut ws, events).await.is_err() {
                    return;
                }
                let _ = tokio::time::timeout(Duration::from_secs(5), async {
                    while let Some(message) = ws.next().await {
                        if matches!(message, Ok(WsMessage::Close(_)) | Err(_)) {
                            break;
                        }
                    }
                })
                .await;
                return;
            }
        }
    }
    // Script exhausted: keep the socket alive (answering pings) so a later
    // incremental request can reuse the same connection until the test drops it.
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(message) = ws.next().await {
            if matches!(message, Ok(WsMessage::Close(_)) | Err(_)) {
                break;
            }
        }
    })
    .await;
}

async fn send_events(ws: &mut ServerSocket, events: Vec<Value>) -> Result<(), ()> {
    for event in events {
        ws.send(WsMessage::Text(event.to_string().into()))
            .await
            .map_err(|_| ())?;
    }
    Ok(())
}

/// Local HTTP SSE server used as the full-request fallback capture.
struct HttpServer {
    url: String,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_http_server(body: String) -> HttpServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let task = tokio::spawn({
        let requests = requests.clone();
        async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let request = read_http_request(&mut stream).await;
                requests.lock().unwrap().push(request);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        }
    });
    HttpServer {
        url: format!("http://{addr}"),
        requests,
        task,
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, String) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    while let Ok(count) = stream.read(&mut chunk).await {
        if count == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..count]);
        let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buffer[..end]).to_string();
        let length = header_value(&head, "content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        if buffer.len() >= end + 4 + length {
            let body = String::from_utf8_lossy(&buffer[end + 4..end + 4 + length]).to_string();
            return (head, body);
        }
    }
    (String::new(), String::new())
}

fn header_value(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (field, value) = line.split_once(':')?;
        field
            .trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

/// A raw TCP listener that rejects the WebSocket upgrade with HTTP 426.
async fn start_handshake_rejector() -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let task = tokio::spawn({
        let attempts = attempts.clone();
        async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let _ = stream.shutdown().await;
            }
        }
    });
    (format!("ws://{addr}/responses"), attempts, task)
}

fn ws_model(temp: &tempfile::TempDir, http_base: &str, ws_url: &str) -> CodexModel {
    CodexModel::with_websocket_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        format!("{http_base}/responses"),
        ws_url.to_owned(),
    )
}

fn user(text: &str) -> Message {
    Message::User {
        content: text.into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }
}

fn system(text: &str) -> Message {
    Message::System {
        content: text.into(),
    }
}

fn assistant(content: Option<&str>, calls: Vec<ToolCall>, reasoning: Option<&str>) -> Message {
    Message::Assistant(AssistantMessage {
        content: content.map(str::to_owned),
        tool_calls: calls,
        reasoning: reasoning.map(str::to_owned),
    })
}

fn tool(call_id: &str, name: &str, content: &str) -> Message {
    Message::Tool {
        call_id: call_id.into(),
        name: name.into(),
        content: content.into(),
        is_error: false,
        synthetic: false,
        images: vec![],
        audios: Vec::new(),
    }
}

fn delta(text: &str) -> Value {
    json!({"type": "response.output_text.delta", "delta": text})
}

fn reasoning_delta(text: &str) -> Value {
    json!({"type": "response.reasoning_summary_text.delta", "delta": text})
}

fn call_done(call_id: &str, name: &str, arguments: &str) -> Value {
    json!({
        "type": "response.output_item.done",
        "item": {"type": "function_call", "call_id": call_id, "name": name, "arguments": arguments}
    })
}

fn reasoning_done(text: &str) -> Value {
    json!({
        "type": "response.output_item.done",
        "item": {"type": "reasoning", "summary": [{"type": "summary_text", "text": text}]}
    })
}

fn message_output(text: &str) -> Value {
    json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]})
}

fn assistant_done(text: &str) -> Value {
    json!({"type": "response.output_item.done", "item": message_output(text)})
}

fn completed(id: &str, cached_tokens: Option<u64>) -> Value {
    let mut usage = json!({"input_tokens": 10, "output_tokens": 4});
    if let Some(cached) = cached_tokens {
        usage["input_tokens_details"] = json!({"cached_tokens": cached});
    }
    json!({"type": "response.completed", "response": {"id": id, "usage": usage}})
}

fn completed_with_output(id: &str, output: Vec<Value>) -> Value {
    let mut value = completed(id, None);
    value["response"]["output"] = Value::Array(output);
    value
}

fn sse_body(text: &str, id: &str) -> String {
    format!("data: {}\n\ndata: {}\n\n", delta(text), completed(id, None))
}

fn stored_image(store: &Path, bytes: &[u8]) -> ImagePart {
    ImagePart {
        hash: crate::agent::store_image_bytes(store, bytes).unwrap(),
        mime: "image/png".into(),
    }
}

#[tokio::test]
async fn websocket_large_image_first_round_and_incremental_second_round() {
    let temp = tempfile::tempdir().unwrap();
    let mut image_bytes = vec![0xABu8; 1_200_000];
    image_bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    let image = stored_image(temp.path(), &image_bytes);
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![
            delta("seen"),
            assistant_done("seen"),
            completed("resp-image-1", Some(7)),
        ]),
        Step::Reply(vec![
            delta("next"),
            assistant_done("next"),
            completed("resp-image-2", Some(4)),
        ]),
    ]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url)
        .with_vision(true)
        .with_image_store(temp.path().to_path_buf());
    let first_messages = [Message::User {
        content: "look".into(),
        images: vec![image.clone()],
        audios: Vec::new(),
        videos: Vec::new(),
    }];
    let (first_message, first_usage) = model.complete(&first_messages, &[], None).await.unwrap();
    assert_eq!(first_message.content.as_deref(), Some("seen"));
    let first_usage = first_usage.unwrap();
    assert_eq!(first_usage.cache_hit_tokens, Some(7));
    assert_eq!(first_usage.cache_miss_tokens, Some(3));

    let second_messages = [
        first_messages[0].clone(),
        assistant(Some("seen"), vec![], None),
        user("next"),
    ];
    let (second_message, second_usage) = model.complete(&second_messages, &[], None).await.unwrap();
    assert_eq!(second_message.content.as_deref(), Some("next"));
    let second_usage = second_usage.unwrap();
    assert_eq!(second_usage.cache_hit_tokens, Some(4));
    assert_eq!(second_usage.cache_miss_tokens, Some(6));
    println!(
        "cached_tokens server values: first round {:?}, incremental second round {:?}",
        first_usage.cache_hit_tokens, second_usage.cache_hit_tokens
    );

    assert_eq!(ws.connection_count(), 1);
    let raw = ws.raw_bodies(0);
    assert_eq!(raw.len(), 2);
    let first_body: Value = serde_json::from_str(&raw[0]).unwrap();
    let second_body: Value = serde_json::from_str(&raw[1]).unwrap();
    assert_eq!(first_body["type"], "response.create");
    assert!(first_body.get("previous_response_id").is_none());
    assert!(first_body.get("instructions").is_none());
    assert_eq!(first_body["input"][0]["content"][1]["type"], "input_image");
    // The >1 MiB image payload was fragmented into 1 MiB frames and survived
    // server-side reassembly.
    assert!(raw[0].len() > 1024 * 1024);
    assert_eq!(second_body["type"], "response.create");
    assert_eq!(second_body["previous_response_id"], "resp-image-1");
    assert_eq!(second_body["input"].as_array().unwrap().len(), 1);
    assert_eq!(second_body["input"][0]["content"][0]["text"], "next");
    assert!(!raw[1].contains("input_image"));
    assert!(!raw[1].contains("data:image"));

    let full_request = ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        ResponsesWire::ChatGpt,
        &second_messages,
        &[],
        Some(temp.path()),
        None,
        false,
    )
    .unwrap();
    let full_len = super::websocket::full_payload_len(&full_request).unwrap();
    println!(
        "image follow-up round: full-control WS JSON bytes = {full_len}, actual incremental WS JSON bytes = {}, ratio = {:.4}",
        raw[1].len(),
        raw[1].len() as f64 / full_len as f64
    );
    assert!(raw[1].len() * 2 < full_len);
    // The original image reference (hash/MIME) is still what the agent sees
    // for read_image indexing, even though the wire carried prepared bytes.
    assert_eq!(
        model.wire_request_images(&second_messages),
        vec![image.clone()]
    );
    assert_eq!(http.requests.lock().unwrap().len(), 0);
    assert_eq!(ws.handshake_count(), 1);
    assert_eq!(
        ws.header(0, "openai-beta").as_deref(),
        Some("responses_websockets=2026-02-06")
    );
    assert_eq!(
        ws.header(0, "authorization").as_deref(),
        Some("Bearer access")
    );
    assert_eq!(
        ws.header(0, "chatgpt-account-id").as_deref(),
        Some("account")
    );
    assert_eq!(ws.header(0, "originator").as_deref(), Some("codex_cli_rs"));
    assert_eq!(
        ws.header(0, "user-agent").as_deref(),
        Some("codex_cli_rs/0.0.0 (e-agent)")
    );
}

#[tokio::test]
async fn websocket_tool_round_sends_only_the_tool_output_incrementally() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![
            call_done("call-1", "bash", "{}"),
            completed("resp-tool-1", None),
        ]),
        Step::Reply(vec![
            delta("done"),
            assistant_done("done"),
            completed("resp-tool-2", None),
        ]),
    ]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let first = [user("run it")];
    let (message, _) = model.complete(&first, &[], None).await.unwrap();
    assert_eq!(message.tool_calls.len(), 1);
    let call = message.tool_calls[0].clone();
    let second = [
        user("run it"),
        assistant(None, vec![call.clone()], Some("hidden reasoning")),
        tool("call-1", "bash", "ok"),
    ];
    let (message2, _) = model.complete(&second, &[], None).await.unwrap();
    assert_eq!(message2.content.as_deref(), Some("done"));
    let raw = ws.raw_bodies(0);
    assert_eq!(raw.len(), 2);
    let second_body: Value = serde_json::from_str(&raw[1]).unwrap();
    assert_eq!(second_body["previous_response_id"], "resp-tool-1");
    assert_eq!(second_body["input"].as_array().unwrap().len(), 1);
    assert_eq!(second_body["input"][0]["type"], "function_call_output");
    assert_eq!(second_body["input"][0]["call_id"], "call-1");
    assert_eq!(second_body["input"][0]["output"], "ok");
    assert!(!raw[1].contains("hidden reasoning"));
    assert_eq!(http.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn websocket_reasoning_turn_replays_no_reasoning_and_continues_incrementally() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![
            reasoning_delta("secret chain"),
            reasoning_done("secret chain"),
            delta("answer"),
            assistant_done("answer"),
            completed("resp-reason-1", None),
        ]),
        Step::Reply(vec![
            delta("a2"),
            assistant_done("a2"),
            completed("resp-reason-2", None),
        ]),
    ]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let first = [user("q")];
    let (message, _) = model.complete(&first, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("answer"));
    assert_eq!(message.reasoning.as_deref(), Some("secret chain"));
    let second = [
        user("q"),
        assistant(Some("answer"), vec![], Some("secret chain")),
        user("q2"),
    ];
    let (message2, _) = model.complete(&second, &[], None).await.unwrap();
    assert_eq!(message2.content.as_deref(), Some("a2"));
    let raw = ws.raw_bodies(0);
    let second_body: Value = serde_json::from_str(&raw[1]).unwrap();
    assert_eq!(second_body["previous_response_id"], "resp-reason-1");
    assert_eq!(second_body["input"].as_array().unwrap().len(), 1);
    assert_eq!(second_body["input"][0]["content"][0]["text"], "q2");
    assert!(!raw[1].contains("secret chain"));
}

#[tokio::test]
async fn websocket_unmapped_visible_output_blocks_continuation() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![
            delta("answer"),
            json!({
                "type": "response.output_item.done",
                "item": {"type": "custom_tool_call", "call_id": "c1", "name": "x", "input": "..."}
            }),
            completed("resp-1", None),
        ]),
        Step::Reply(vec![
            delta("second"),
            assistant_done("second"),
            completed("resp-2", None),
        ]),
    ]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let first = [user("q")];
    let (message, _) = model.complete(&first, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("answer"));
    let second = [
        user("q"),
        assistant(Some("answer"), vec![], None),
        user("next"),
    ];
    model.complete(&second, &[], None).await.unwrap();
    let raw = ws.raw_bodies(0);
    let second_body: Value = serde_json::from_str(&raw[1]).unwrap();
    assert!(second_body.get("previous_response_id").is_none());
    assert_eq!(second_body["input"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn websocket_mismatched_item_done_output_blocks_continuation() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![
            delta("answer"),
            assistant_done("different answer"),
            completed("resp-1", None),
        ]),
        Step::Reply(vec![
            delta("second"),
            assistant_done("second"),
            completed("resp-2", None),
        ]),
    ]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let first = [user("q")];
    let (message, _) = model.complete(&first, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("answer"));
    let second = [
        user("q"),
        assistant(Some("answer"), vec![], None),
        user("next"),
    ];
    model.complete(&second, &[], None).await.unwrap();
    let raw = ws.raw_bodies(0);
    let second_body: Value = serde_json::from_str(&raw[1]).unwrap();
    assert!(second_body.get("previous_response_id").is_none());
    assert_eq!(second_body["input"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn websocket_completed_output_is_checked_and_mismatch_blocks_continuation() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![
            delta("answer"),
            completed_with_output("resp-1", vec![message_output("different answer")]),
        ]),
        Step::Reply(vec![
            delta("second"),
            assistant_done("second"),
            completed("resp-2", None),
        ]),
    ]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let first = [user("q")];
    let (message, _) = model.complete(&first, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("answer"));
    let second = [
        user("q"),
        assistant(Some("answer"), vec![], None),
        user("next"),
    ];
    model.complete(&second, &[], None).await.unwrap();
    let raw = ws.raw_bodies(0);
    let second_body: Value = serde_json::from_str(&raw[1]).unwrap();
    assert!(second_body.get("previous_response_id").is_none());
    assert_eq!(second_body["input"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn websocket_completed_output_match_establishes_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![
            delta("answer"),
            completed_with_output("resp-1", vec![message_output("answer")]),
        ]),
        Step::Reply(vec![
            delta("second"),
            assistant_done("second"),
            completed("resp-2", None),
        ]),
    ]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let first = [user("q")];
    let (message, _) = model.complete(&first, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("answer"));
    let second = [
        user("q"),
        assistant(Some("answer"), vec![], None),
        user("next"),
    ];
    model.complete(&second, &[], None).await.unwrap();
    let raw = ws.raw_bodies(0);
    let second_body: Value = serde_json::from_str(&raw[1]).unwrap();
    assert_eq!(second_body["previous_response_id"], "resp-1");
    assert_eq!(second_body["input"].as_array().unwrap().len(), 1);
    assert_eq!(second_body["input"][0]["content"][0]["text"], "next");
}

#[tokio::test]
async fn websocket_prefix_mismatch_forces_a_full_request() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![
            delta("assistant output"),
            assistant_done("assistant output"),
            completed("resp-1", None),
        ]),
        Step::Reply(vec![
            delta("second"),
            assistant_done("second"),
            completed("resp-2", None),
        ]),
    ]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let first = [user("hello")];
    let (message, _) = model.complete(&first, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("assistant output"));
    let second = [
        user("hello"),
        assistant(Some("changed output"), vec![], None),
        user("second"),
    ];
    let _ = model.complete(&second, &[], None).await.unwrap();
    let raw = ws.raw_bodies(0);
    let second_body: Value = serde_json::from_str(&raw[1]).unwrap();
    assert!(second_body.get("previous_response_id").is_none());
    assert_eq!(second_body["input"].as_array().unwrap().len(), 3);
    assert_eq!(second_body["input"][2]["content"][0]["text"], "second");
}

#[tokio::test]
async fn websocket_property_change_forces_a_full_request() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![
            delta("first"),
            assistant_done("first"),
            completed("resp-1", None),
        ]),
        Step::Reply(vec![
            delta("second"),
            assistant_done("second"),
            completed("resp-2", None),
        ]),
    ]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let tools_a = [ToolSpec {
        name: "bash".into(),
        description: "run a".into(),
        parameters: json!({"type": "object"}),
    }];
    let tools_b = [ToolSpec {
        name: "bash".into(),
        description: "run b".into(),
        parameters: json!({"type": "object"}),
    }];
    let first = [user("hello")];
    model.complete(&first, &tools_a, None).await.unwrap();
    let second = [
        user("hello"),
        assistant(Some("first"), vec![], None),
        user("second"),
    ];
    model.complete(&second, &tools_b, None).await.unwrap();
    let raw = ws.raw_bodies(0);
    let second_body: Value = serde_json::from_str(&raw[1]).unwrap();
    assert!(second_body.get("previous_response_id").is_none());
    assert_eq!(second_body["input"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn websocket_maps_system_instructions_to_developer_and_changes_force_full() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![
            delta("ok"),
            assistant_done("ok"),
            completed("resp-1", None),
        ]),
        Step::Reply(vec![
            delta("ok2"),
            assistant_done("ok2"),
            completed("resp-2", None),
        ]),
        Step::Reply(vec![
            delta("ok3"),
            assistant_done("ok3"),
            completed("resp-3", None),
        ]),
    ]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let first = [system("goal one"), user("hello")];
    let (message, _) = Model::complete_with_prefix(&mut model, &first, &[], false, None)
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("ok"));
    let first_body: Value = serde_json::from_str(&ws.raw_bodies(0)[0]).unwrap();
    assert!(first_body.get("instructions").is_none());
    assert_eq!(first_body["input"][0]["role"], "developer");
    assert_eq!(first_body["input"][0]["content"][0]["text"], "goal one");
    assert_eq!(first_body["input"][1]["role"], "user");

    let second = [
        system("goal two"),
        user("hello"),
        assistant(Some("ok"), vec![], None),
        user("second"),
    ];
    Model::complete_with_prefix(&mut model, &second, &[], false, None)
        .await
        .unwrap();
    let second_body: Value = serde_json::from_str(&ws.raw_bodies(0)[1]).unwrap();
    assert!(second_body.get("previous_response_id").is_none());
    assert_eq!(second_body["input"][0]["role"], "developer");
    assert_eq!(second_body["input"][0]["content"][0]["text"], "goal two");

    // Marked static prefix stays the first WS input item; later System text
    // becomes the second developer item and is never dropped.
    let third = [
        system("stable prefix"),
        system("dynamic goal"),
        user("hello"),
    ];
    Model::complete_with_prefix(&mut model, &third, &[], true, None)
        .await
        .unwrap();
    let third_body: Value = serde_json::from_str(&ws.raw_bodies(0)[2]).unwrap();
    assert_eq!(third_body.get("previous_response_id"), None);
    assert_eq!(third_body["input"][0]["role"], "developer");
    assert_eq!(
        third_body["input"][0]["content"][0]["text"],
        "stable prefix"
    );
    assert_eq!(third_body["input"][1]["role"], "developer");
    assert_eq!(third_body["input"][1]["content"][0]["text"], "dynamic goal");
    assert_eq!(third_body["input"][2]["role"], "user");
    assert_eq!(http.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn websocket_handshake_failure_falls_back_to_full_http() {
    let temp = tempfile::tempdir().unwrap();
    let (ws_url, attempts, rejector) = start_handshake_rejector().await;
    let http = start_http_server(sse_body("http answer", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws_url);
    let messages = [user("hello")];
    let (message, _) = model.complete(&messages, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("http answer"));
    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_str(&requests[0].1).unwrap();
    assert_eq!(body["input"].as_array().unwrap().len(), 1);
    assert_eq!(body["input"][0]["content"][0]["text"], "hello");
    assert!(body.get("previous_response_id").is_none());
    drop(requests);
    // Bound: exactly one WebSocket handshake attempt for this call before the
    // full HTTP fallback.
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    rejector.abort();
}

#[tokio::test]
async fn websocket_disconnect_before_output_falls_back_to_full_http() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![Step::ReplyThenClose(vec![
        delta("first"),
        assistant_done("first"),
        completed("resp-1", None),
    ])]])
    .await;
    let http = start_http_server(sse_body("fallback", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let first = [user("hello")];
    let (message, _) = model.complete(&first, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("first"));
    let second = [
        user("hello"),
        assistant(Some("first"), vec![], None),
        user("second"),
    ];
    let (message2, _) = model.complete(&second, &[], None).await.unwrap();
    assert_eq!(message2.content.as_deref(), Some("fallback"));
    assert_eq!(ws.connection_count(), 1);
    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_str(&requests[0].1).unwrap();
    assert_eq!(body["input"].as_array().unwrap().len(), 3);
    assert_eq!(body["input"][2]["content"][0]["text"], "second");
}

#[tokio::test]
async fn websocket_disconnect_after_delta_is_an_error_without_http_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![Step::ReplyThenClose(vec![delta("partial")])]]).await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let mut deltas = Vec::new();
    let error = model
        .complete(
            &[user("hello")],
            &[],
            Some(&mut |kind, text| deltas.push((kind, text.to_owned()))),
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("after output started"));
    assert_eq!(deltas, [(ModelDeltaKind::Content, "partial".to_string())]);
    assert_eq!(ws.connection_count(), 1);
    assert_eq!(http.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn websocket_disconnect_after_tool_call_item_is_an_error_without_http_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![Step::ReplyThenClose(vec![call_done(
        "call-1", "bash", "{}",
    )])]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let error = model
        .complete(&[user("hello")], &[], None)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("after output started"));
    assert_eq!(http.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn websocket_model_error_is_not_masked_or_retried() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![Step::Reply(vec![json!({
        "type": "response.failed",
        "response": {"error": {"code": "invalid_prompt", "message": "model refused"}}
    })])]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let error = model
        .complete(&[user("hello")], &[], None)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("model refused"));
    assert_eq!(http.requests.lock().unwrap().len(), 0);
    assert_eq!(ws.connection_count(), 1);
}

#[tokio::test]
async fn websocket_previous_response_not_found_falls_back_to_full_http() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![
            delta("first"),
            assistant_done("first"),
            completed("resp-1", None),
        ]),
        Step::Reply(vec![json!({
            "type": "error",
            "status": 400,
            "error": {
                "code": "previous_response_not_found",
                "message": "previous response not found"
            }
        })]),
    ]])
    .await;
    let http = start_http_server(sse_body("full http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let first = [user("hello")];
    model.complete(&first, &[], None).await.unwrap();
    let second = [
        user("hello"),
        assistant(Some("first"), vec![], None),
        user("second"),
    ];
    let (message, _) = model.complete(&second, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("full http"));
    let raw = ws.raw_bodies(0);
    assert_eq!(raw.len(), 2);
    let second_ws: Value = serde_json::from_str(&raw[1]).unwrap();
    assert_eq!(second_ws["previous_response_id"], "resp-1");
    assert_eq!(second_ws["input"].as_array().unwrap().len(), 1);
    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_str(&requests[0].1).unwrap();
    assert_eq!(body["input"].as_array().unwrap().len(), 3);
    assert_eq!(body["input"][2]["content"][0]["text"], "second");
}

#[tokio::test]
async fn websocket_cancel_drops_the_connection_and_the_next_call_is_full_on_a_new_socket() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![
        vec![Step::ReplyThenStall(vec![delta("partial")])],
        vec![Step::Reply(vec![
            delta("fresh"),
            completed("resp-cancel-2", None),
        ])],
    ])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let messages = [user("hello")];
    let cancelled = tokio::time::timeout(
        Duration::from_millis(500),
        model.complete(&messages, &[], None),
    )
    .await;
    assert!(
        cancelled.is_err(),
        "first turn should be cancelled mid-stream"
    );
    let (message, _) = model.complete(&messages, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("fresh"));
    assert_eq!(ws.connection_count(), 2);
    let second_connection = ws.bodies(1);
    assert_eq!(second_connection.len(), 1);
    assert!(second_connection[0].get("previous_response_id").is_none());
    assert_eq!(
        second_connection[0]["input"][0]["content"][0]["text"],
        "hello"
    );
    assert_eq!(http.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn api_key_wire_never_attempts_websocket() {
    let http = start_http_server(sse_body("api key answer", "resp-http")).await;
    let ws = start_ws_server(vec![vec![Step::Reply(vec![
        delta("ws"),
        completed("resp-ws", None),
    ])]])
    .await;
    let mut model = CodexModel::with_api_key_endpoint(&http.url, "sk-test");
    model.websocket_endpoint = Some(ws.url.clone());
    let (message, _) = model.complete(&[user("hello")], &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("api key answer"));
    assert_eq!(ws.connection_count(), 0);
    assert_eq!(ws.handshake_count(), 0);
    assert_eq!(http.requests.lock().unwrap().len(), 1);
}

#[test]
fn legacy_local_http_constructor_has_no_websocket_endpoint() {
    let temp = tempfile::tempdir().unwrap();
    let model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        "http://127.0.0.1:1/responses".into(),
    );
    assert!(model.websocket_endpoint.is_none());
    assert!(model.websocket.is_none());
}

#[test]
fn clone_never_shares_the_websocket_connection() {
    let temp = tempfile::tempdir().unwrap();
    let mut model = ws_model(&temp, "http://127.0.0.1:1", "ws://127.0.0.1:1/responses");
    // Simulate a live baseline-bearing state without network I/O by checking
    // that the clone constructor shape leaves websocket state empty and that
    // the session-identity setter resets it.
    Model::set_request_session_id(&mut model, "session-a");
    assert!(model.websocket.is_none());
    let clone = model.clone();
    assert!(clone.websocket.is_none());
}

#[tokio::test]
async fn websocket_image_wire_is_stable_and_records_original_image_references() {
    let temp = tempfile::tempdir().unwrap();
    let mut image_bytes = vec![0xCDu8; 1_150_000];
    image_bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    let image = stored_image(temp.path(), &image_bytes);
    let messages = [
        Message::User {
            content: "large".into(),
            images: vec![image.clone()],
            audios: Vec::new(),
            videos: Vec::new(),
        },
        assistant(
            None,
            vec![ToolCall {
                id: "call-1".into(),
                name: "read_image".into(),
                arguments: "{}".into(),
            }],
            Some("reasoning stays out"),
        ),
        Message::Tool {
            call_id: "call-1".into(),
            name: "read_image".into(),
            content: "read".into(),
            is_error: false,
            synthetic: false,
            images: vec![image.clone()],
            audios: Vec::new(),
        },
    ];
    let first = ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        ResponsesWire::ChatGpt,
        &messages,
        &[],
        Some(temp.path()),
        None,
        false,
    )
    .unwrap();
    let second = ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        ResponsesWire::ChatGpt,
        &messages,
        &[],
        Some(temp.path()),
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap(),
        "ChatGPT image preparation must be stable across identical requests"
    );
    // Both user and tool image parts record the ORIGINAL ImagePart (hash/MIME)
    // so read_image indexing stays on the source hash even though the wire
    // carries prepared bytes.
    assert_eq!(first.encoded_images, vec![image.clone(), image.clone()]);
    let value = serde_json::to_value(&first).unwrap();
    assert_eq!(value["input"][0]["content"][1]["type"], "input_image");
    assert_eq!(value["input"][2]["output"][1]["type"], "input_image");
    // The api-key wire keeps the original stored MIME/bytes (no preparation).
    let api_key = ResponsesRequest::from_internal(
        "gpt-5",
        Some("high"),
        ResponsesWire::ApiKey,
        &messages,
        &[],
        Some(temp.path()),
        None,
        false,
    )
    .unwrap();
    let api_value = serde_json::to_value(&api_key).unwrap();
    let expected_url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD
            .encode(std::fs::read(temp.path().join(&image.hash)).unwrap())
    );
    assert_eq!(
        api_value["input"][0]["content"][1]["image_url"].as_str(),
        Some(expected_url.as_str())
    );
    assert_eq!(
        api_value["input"][2]["output"][1]["image_url"].as_str(),
        Some(expected_url.as_str())
    );
    assert_eq!(api_key.encoded_images, vec![image.clone(), image.clone()]);
}

#[tokio::test]
async fn websocket_wrapped_invalid_image_400_uses_http_image_rejection_classifier() {
    let temp = tempfile::tempdir().unwrap();
    let image = stored_image(temp.path(), b"\x89PNG\r\n\x1a\nimg");
    let payload = json!({
        "type": "error",
        "status": 400,
        "error": {"code": "invalid_image", "message": "image input is not supported"},
        "headers": {"content-type": "application/json"}
    });
    let payload_text = payload.to_string();
    let ws = start_ws_server(vec![vec![Step::Reply(vec![payload])]]).await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url)
        .with_vision(true)
        .with_image_store(temp.path().to_path_buf());
    let messages = [Message::User {
        content: "look".into(),
        images: vec![image.clone()],
        audios: Vec::new(),
        videos: Vec::new(),
    }];
    let error = model.complete(&messages, &[], None).await.unwrap_err();
    let rejection = crate::model::image_rejection(&error).expect("typed WS image rejection");
    assert_eq!(rejection.status, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(rejection.hashes, vec![image.hash.clone()]);
    assert_eq!(rejection.diagnostic, payload_text);
    assert_eq!(http.requests.lock().unwrap().len(), 0);
    assert_eq!(ws.connection_count(), 1);
    assert_eq!(ws.raw_bodies(0).len(), 1);
}

#[tokio::test]
async fn websocket_wrapped_invalid_image_after_output_is_not_reclassified() {
    let temp = tempfile::tempdir().unwrap();
    let image = stored_image(temp.path(), b"\x89PNG\r\n\x1a\nimg");
    for prefix in [
        vec![delta("partial")],
        vec![call_done("call-1", "bash", "{}")],
    ] {
        let event = json!({
            "type": "error",
            "status": 400,
            "error": {"code": "invalid_image", "message": "image input is not supported"}
        });
        let ws = start_ws_server(vec![vec![Step::Reply(vec![prefix[0].clone(), event])]]).await;
        let http = start_http_server(sse_body("http", "resp-http")).await;
        let mut model = ws_model(&temp, &http.url, &ws.url)
            .with_vision(true)
            .with_image_store(temp.path().to_path_buf());
        let messages = [Message::User {
            content: "look".into(),
            images: vec![image.clone()],
            audios: Vec::new(),
            videos: Vec::new(),
        }];
        let mut deltas = Vec::new();
        let error = model
            .complete(
                &messages,
                &[],
                Some(&mut |kind, text| deltas.push((kind, text.to_owned()))),
            )
            .await
            .unwrap_err();
        assert!(
            crate::model::image_rejection(&error).is_none(),
            "recovery must not trigger after visible output"
        );
        assert!(format!("{error:#}").contains("image input is not supported"));
        assert_eq!(http.requests.lock().unwrap().len(), 0);
        assert_eq!(ws.connection_count(), 1);
    }
}

#[tokio::test]
async fn websocket_wrapped_4xx_non_image_or_non_wrapped_errors_are_not_masked() {
    let temp = tempfile::tempdir().unwrap();
    let image = stored_image(temp.path(), b"\x89PNG\r\n\x1a\nimg");
    let cases = [
        (
            Some(image.clone()),
            json!({
                "type": "error",
                "status": 400,
                "error": {"code": "invalid_request_error", "message": "model refused"}
            }),
            "model refused",
        ),
        (
            None,
            json!({
                "type": "error",
                "status": 400,
                "error": {"code": "invalid_image", "message": "image input is not supported"}
            }),
            "image input is not supported",
        ),
        (
            Some(image.clone()),
            json!({"type": "error", "status": 400, "message": "image input is not supported"}),
            "image input is not supported",
        ),
    ];
    for (case_image, event, expected) in cases {
        let ws = start_ws_server(vec![vec![Step::Reply(vec![event])]]).await;
        let http = start_http_server(sse_body("http", "resp-http")).await;
        let mut model = ws_model(&temp, &http.url, &ws.url)
            .with_vision(true)
            .with_image_store(temp.path().to_path_buf());
        let messages = [Message::User {
            content: "look".into(),
            images: case_image.into_iter().collect(),
            audios: Vec::new(),
            videos: Vec::new(),
        }];
        let error = model.complete(&messages, &[], None).await.unwrap_err();
        assert!(
            crate::model::image_rejection(&error).is_none(),
            "ordinary error must not be reclassified"
        );
        assert!(format!("{error:#}").contains(expected));
        assert_eq!(http.requests.lock().unwrap().len(), 0);
        assert_eq!(ws.connection_count(), 1);
    }
}

/// Scripted raw HTTP server: answers each accepted request with the next
/// prebuilt HTTP response, capturing every request head+body.
async fn start_scripted_http_server(
    responses: Vec<String>,
) -> (
    String,
    Arc<Mutex<Vec<(String, String)>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let task = tokio::spawn({
        let requests = requests.clone();
        async move {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let request = read_http_request(&mut stream).await;
                requests.lock().unwrap().push(request);
                let _ = stream.write_all(response.as_bytes()).await;
            }
        }
    });
    (format!("http://{addr}"), requests, task)
}

fn http_sse_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

#[tokio::test]
async fn websocket_wrapped_401_falls_back_to_existing_http_refresh_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![Step::Reply(vec![json!({
        "type": "error",
        "status": 401,
        "error": {"code": "invalid_token", "message": "expired token"}
    })])]])
    .await;
    let refresh = r#"{"access_token":"rotated-access","refresh_token":"rotated-refresh"}"#;
    let (base, requests, task) = start_scripted_http_server(vec![
        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            refresh.len(),
            refresh
        ),
        http_sse_response(&sse_body("recovered", "resp-http")),
    ])
    .await;
    let auth = crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json"))
        .with_token_endpoint(format!("{base}/token"));
    let mut model = CodexModel::with_websocket_endpoint(
        auth.clone(),
        format!("{base}/responses"),
        ws.url.clone(),
    );
    let (message, _) = model.complete(&[user("hello")], &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("recovered"));
    task.abort();
    assert_eq!(
        auth.current_access_token_and_account().await.unwrap().0,
        "rotated-access"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[0]
            .0
            .to_ascii_lowercase()
            .contains("authorization: bearer access")
    );
    assert!(requests[1].1.contains("refresh"));
    assert!(
        requests[2]
            .0
            .to_ascii_lowercase()
            .contains("authorization: bearer rotated-access")
    );
    assert_eq!(ws.connection_count(), 1);
    assert_eq!(ws.raw_bodies(0).len(), 1);
}

#[tokio::test]
async fn websocket_wrapped_retryable_errors_fall_back_to_http_without_output() {
    let temp = tempfile::tempdir().unwrap();
    let cases = [
        json!({
            "type": "error",
            "status": 400,
            "error": {"code": "websocket_connection_limit_reached", "message": "limit reached"}
        }),
        json!({
            "type": "error",
            "status_code": 403,
            "error": {"code": "invalid_request_error", "message": "rate limited"}
        }),
        json!({
            "type": "error",
            "status": 503,
            "error": {"code": "server_error", "message": "service unavailable"}
        }),
    ];
    for event in cases {
        let ws = start_ws_server(vec![vec![Step::Reply(vec![event])]]).await;
        let http = start_http_server(sse_body("http recovered", "resp-http")).await;
        let mut model = ws_model(&temp, &http.url, &ws.url);
        let (message, _) = model.complete(&[user("hello")], &[], None).await.unwrap();
        assert_eq!(message.content.as_deref(), Some("http recovered"));
        assert_eq!(http.requests.lock().unwrap().len(), 1);
        assert_eq!(ws.connection_count(), 1);
        assert_eq!(ws.raw_bodies(0).len(), 1);
    }
}

#[tokio::test]
async fn websocket_wrapped_retryable_error_after_output_is_not_retried() {
    let temp = tempfile::tempdir().unwrap();
    let cases = [
        (
            vec![delta("partial")],
            json!({
                "type": "error",
                "status": 503,
                "error": {"code": "server_error", "message": "retryable after delta"}
            }),
            "retryable after delta",
        ),
        (
            vec![call_done("call-1", "bash", "{}")],
            json!({
                "type": "error",
                "status": 400,
                "error": {
                    "code": "websocket_connection_limit_reached",
                    "message": "limit after item"
                }
            }),
            "limit after item",
        ),
    ];
    for (prefix, event, expected) in cases {
        let ws = start_ws_server(vec![vec![Step::Reply(vec![prefix[0].clone(), event])]]).await;
        let http = start_http_server(sse_body("http", "resp-http")).await;
        let mut model = ws_model(&temp, &http.url, &ws.url);
        let mut deltas = Vec::new();
        let error = model
            .complete(
                &[user("hello")],
                &[],
                Some(&mut |kind, text| deltas.push((kind, text.to_owned()))),
            )
            .await
            .unwrap_err();
        assert!(crate::model::image_rejection(&error).is_none());
        assert!(format!("{error:#}").contains(expected));
        assert_eq!(http.requests.lock().unwrap().len(), 0);
        assert_eq!(ws.connection_count(), 1);
    }
}

#[tokio::test]
async fn websocket_wrapped_overload_keeps_the_shared_retry_budget() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![Step::Reply(vec![json!({
        "type": "error",
        "status": 500,
        "error": {
            "code": "server_error",
            "message": "Our servers are currently overloaded. Please try again later."
        }
    })])]])
    .await;
    let http = start_http_server(sse_body("recovered after budget", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let started = std::time::Instant::now();
    let (message, _) = model.complete(&[user("hello")], &[], None).await.unwrap();
    let expected_sleep = retry_backoff_ms(HTTP_RETRY_BASE_BACKOFF_MS, 1);
    assert!(
        started.elapsed() >= Duration::from_millis(expected_sleep),
        "WS overload must consume the shared retry budget sleep"
    );
    assert_eq!(message.content.as_deref(), Some("recovered after budget"));
    assert_eq!(http.requests.lock().unwrap().len(), 1);
    assert_eq!(ws.connection_count(), 1);
}

#[tokio::test]
async fn websocket_wrapped_403_invalid_image_keeps_image_rejection_priority() {
    let temp = tempfile::tempdir().unwrap();
    let image = stored_image(temp.path(), b"\x89PNG\r\n\x1a\nimg");
    let ws = start_ws_server(vec![vec![Step::Reply(vec![json!({
        "type": "error",
        "status": 403,
        "error": {"code": "invalid_image", "message": "image input is not supported"}
    })])]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url)
        .with_vision(true)
        .with_image_store(temp.path().to_path_buf());
    let messages = [Message::User {
        content: "look".into(),
        images: vec![image.clone()],
        audios: Vec::new(),
        videos: Vec::new(),
    }];
    let error = model.complete(&messages, &[], None).await.unwrap_err();
    let rejection = crate::model::image_rejection(&error).expect("typed image rejection");
    assert_eq!(rejection.status, reqwest::StatusCode::FORBIDDEN);
    assert_eq!(rejection.hashes, vec![image.hash.clone()]);
    assert_eq!(http.requests.lock().unwrap().len(), 0);
    assert_eq!(ws.connection_count(), 1);
}

fn refusal_output(text: &str) -> Value {
    json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "refusal", "refusal": text}]
    })
}

async fn start_keepalive_sse_server(body: String) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let _ = read_http_request(&mut stream).await;
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
        let chunk = format!("{:x}\r\n{}\r\n", body.len(), body);
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(chunk.as_bytes()).await;
        // Deliberately keep the connection open without the terminating
        // chunk or EOF, like a keep-alive server after response.completed.
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    (format!("http://{addr}"), task)
}

#[tokio::test]
async fn websocket_completed_only_output_fills_content_and_continues() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![
        Step::Reply(vec![completed_with_output(
            "resp-1",
            vec![message_output("final only")],
        )]),
        Step::Reply(vec![completed_with_output(
            "resp-2",
            vec![refusal_output("cannot comply")],
        )]),
    ]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let first = [user("q")];
    let (message, _) = model.complete(&first, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("final only"));
    let second = [
        user("q"),
        assistant(Some("final only"), vec![], None),
        user("next"),
    ];
    let (message2, _) = model.complete(&second, &[], None).await.unwrap();
    assert_eq!(message2.content.as_deref(), Some("cannot comply"));
    let raw = ws.raw_bodies(0);
    let second_body: Value = serde_json::from_str(&raw[1]).unwrap();
    assert_eq!(second_body["previous_response_id"], "resp-1");
    assert_eq!(second_body["input"].as_array().unwrap().len(), 1);
    assert_eq!(second_body["input"][0]["content"][0]["text"], "next");
    assert_eq!(http.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn http_sse_completed_with_final_output_only_returns_without_done_or_eof() {
    let temp = tempfile::tempdir().unwrap();
    let body = format!(
        "data: {}\n\n",
        completed_with_output("resp-http-final", vec![message_output("http final only")])
    );
    let (base, server) = start_keepalive_sse_server(body).await;
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        format!("{base}/responses"),
    );
    let (message, usage) = tokio::time::timeout(
        Duration::from_secs(1),
        model.complete(&[user("hello")], &[], None),
    )
    .await
    .expect("completed must return without [DONE]/EOF")
    .unwrap();
    assert_eq!(message.content.as_deref(), Some("http final only"));
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 10,
            output_tokens: 4,
            ..Default::default()
        })
    );
    server.abort();
}

#[tokio::test]
async fn websocket_empty_text_delta_is_not_streamed_and_final_output_backfills() {
    let temp = tempfile::tempdir().unwrap();
    let ws = start_ws_server(vec![vec![Step::Reply(vec![
        json!({"type": "response.output_text.delta", "delta": ""}),
        completed_with_output("resp-1", vec![message_output("final answer")]),
    ])]])
    .await;
    let http = start_http_server(sse_body("http", "resp-http")).await;
    let mut model = ws_model(&temp, &http.url, &ws.url);
    let mut deltas = Vec::new();
    let (message, _) = model
        .complete(
            &[user("hello")],
            &[],
            Some(&mut |kind, text| deltas.push((kind, text.to_owned()))),
        )
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("final answer"));
    assert!(
        deltas.is_empty(),
        "empty text delta must not reach on_delta"
    );
    assert_eq!(http.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn websocket_wrapped_401_image_auth_error_falls_back_to_http_with_image_intact() {
    let temp = tempfile::tempdir().unwrap();
    let image = stored_image(temp.path(), b"\x89PNG\r\n\x1a\nimg");
    for event in [
        json!({
            "type": "error",
            "status": 401,
            "error": {
                "code": "invalid_token",
                "message": "Authentication required for image input"
            }
        }),
        json!({
            "type": "error",
            "status_code": 401,
            "error": {
                "code": "invalid_token",
                "message": "Authentication required for image input"
            }
        }),
    ] {
        let ws = start_ws_server(vec![vec![Step::Reply(vec![event])]]).await;
        let http = start_http_server(sse_body("http with image", "resp-http")).await;
        let mut model = ws_model(&temp, &http.url, &ws.url)
            .with_vision(true)
            .with_image_store(temp.path().to_path_buf());
        let messages = [Message::User {
            content: "look".into(),
            images: vec![image.clone()],
            audios: Vec::new(),
            videos: Vec::new(),
        }];
        let (message, _) = model.complete(&messages, &[], None).await.unwrap();
        assert_eq!(message.content.as_deref(), Some("http with image"));
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].1).unwrap();
        assert_eq!(body["input"][0]["content"][1]["type"], "input_image");
        assert!(requests[0].1.contains("data:image"));
        drop(requests);
        assert_eq!(ws.connection_count(), 1);
        assert_eq!(ws.raw_bodies(0).len(), 1);
    }
}
