use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::agent::{Agent, Tool, ToolOutput};
use crate::codex_auth::CodexAuth;

#[tokio::test]
async fn opencode_send_chat_sets_session_and_agent_user_agent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (headers, body) = read_request_with_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        (headers, body)
    });
    let mut model = OpenAiModel::new(
        "http://opencode.ai:80/zen/go/v1".into(),
        "".into(),
        "test".into(),
        None,
    )
    .unwrap();
    model.client = reqwest::Client::builder()
        .no_proxy()
        .resolve("opencode.ai", address)
        .build()
        .unwrap();
    model.set_request_session_id("stable-id");
    let request = ChatRequest::from_internal("test", None, false, false, &[], &[], None);
    model.send_chat(&request).await.unwrap();
    let (headers, body) = server.await.unwrap();
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("x-opencode-session: stable-id")
    );
    assert!(
        headers
            .to_ascii_lowercase()
            .contains(concat!("user-agent: e-agent/", env!("CARGO_PKG_VERSION")))
    );
    assert_eq!(body["model"], "test");
    assert!(body.get("x-opencode-session").is_none());
}

#[test]
fn configured_model_clone_rebinding_is_isolated() {
    let model = OpenAiModel::new(
        "https://opencode.ai/v1".into(),
        "".into(),
        "test".into(),
        None,
    )
    .unwrap();
    let original_id = model.request_session_id.clone();
    let parent = ConfiguredModel::chat(model);
    let mut child = parent.clone();
    child.set_request_session_id("child-session");
    let ConfiguredModelKind::Chat(parent_chat) = &parent.kind else {
        panic!("expected chat model")
    };
    let ConfiguredModelKind::Chat(child_chat) = &child.kind else {
        panic!("expected chat model")
    };
    assert_eq!(parent_chat.request_session_id, original_id);
    assert_eq!(child_chat.request_session_id, "child-session");
}

#[test]
fn configured_codex_chatgpt_vision_opts_into_image_budget() {
    let model = ConfiguredModel::codex(
        CodexModel::new(
            CodexAuth::test_auth(std::path::PathBuf::from("unused-codex-auth.json")),
            "codex".into(),
            None,
        )
        .unwrap()
        .with_vision(true),
    );
    assert!(model.supports_vision());
    assert!(model.uses_codex_image_budget());
}

#[test]
fn configured_codex_chatgpt_without_vision_does_not_use_image_budget() {
    let model = ConfiguredModel::codex(
        CodexModel::new(
            CodexAuth::test_auth(std::path::PathBuf::from("unused-codex-auth.json")),
            "codex".into(),
            None,
        )
        .unwrap()
        .with_vision(false),
    );
    assert!(!model.supports_vision());
    assert!(!model.uses_codex_image_budget());
}

#[test]
fn configured_codex_api_key_vision_does_not_use_image_budget() {
    let model = ConfiguredModel::codex(
        CodexModel::api_key(
            "https://example.invalid/v1",
            "test-key".into(),
            "codex".into(),
            None,
        )
        .unwrap()
        .with_vision(true),
    );
    assert!(model.supports_vision());
    assert!(!model.uses_codex_image_budget());
}

#[test]
fn configured_chat_vision_does_not_use_codex_image_budget() {
    let model = ConfiguredModel::chat(
        OpenAiModel::new(
            "https://example.invalid/v1".into(),
            "test-key".into(),
            "test".into(),
            None,
        )
        .unwrap()
        .with_vision(true),
    );
    assert!(model.supports_vision());
    assert!(!model.uses_codex_image_budget());
}

#[tokio::test]
async fn non_opencode_hosts_do_not_send_session_header() {
    for host in ["example.com", "notopencode.ai", "opencode.ai.example"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (headers, _) = read_request_with_headers(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            headers
        });
        let mut model = OpenAiModel::new(
            format!("http://{host}:80/v1"),
            "".into(),
            "test".into(),
            None,
        )
        .unwrap();
        model.client = reqwest::Client::builder()
            .no_proxy()
            .resolve(host, address)
            .build()
            .unwrap();
        model.set_request_session_id("must-not-leak");
        let request = ChatRequest::from_internal("test", None, false, false, &[], &[], None);
        model.send_chat(&request).await.unwrap();
        let headers = server.await.unwrap().to_ascii_lowercase();
        assert!(
            !headers.contains("x-opencode-session:"),
            "unexpected header for {host}: {headers}"
        );
    }
}

#[test]
fn opencode_session_id_is_not_part_of_chat_json() {
    let request = ChatRequest::from_internal("test", None, false, false, &[], &[], None);
    let body = serde_json::to_value(request).unwrap();
    assert!(body.get("x-opencode-session").is_none());
}

#[test]
fn chat_request_body_has_no_prompt_cache_key_field() {
    let mut model = OpenAiModel::new(
        "https://example.invalid/v1".into(),
        "".into(),
        "test".into(),
        None,
    )
    .unwrap();
    model.set_request_session_id("session-identity");
    let request = ChatRequest::from_internal("test", None, false, false, &[], &[], None);
    let body = serde_json::to_string(&request).unwrap();
    assert!(!body.contains("prompt_cache_key"), "{body}");
}

#[tokio::test]
async fn opencode_redirect_to_other_host_does_not_forward_session_header() {
    let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect_address = redirect_listener.local_addr().unwrap();
    let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_address = target_listener.local_addr().unwrap();
    let target = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_millis(250), target_listener.accept()).await
    });
    let redirect = tokio::spawn(async move {
        let (mut stream, _) = redirect_listener.accept().await.unwrap();
        let _ = read_request_with_headers(&mut stream).await;
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{}/next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            target_address.port()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    });
    let mut model = OpenAiModel::new(
        "http://opencode.ai:80/zen/go/v1".into(),
        "".into(),
        "test".into(),
        None,
    )
    .unwrap();
    model.client = reqwest::Client::builder()
        .no_proxy()
        .resolve("opencode.ai", redirect_address)
        .redirect(openai_redirect_policy())
        .build()
        .unwrap();
    model.set_request_session_id("must-not-leave-opencode");
    let request = ChatRequest::from_internal("test", None, false, false, &[], &[], None);
    let response = model.send_chat(&request).await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::FOUND);
    redirect.await.unwrap();
    assert!(
        target.await.unwrap().is_err(),
        "redirect target was contacted"
    );
}

#[tokio::test]
async fn opencode_session_header_is_stable_across_complete_retries_and_calls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut headers_seen = Vec::new();
        for attempt in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (headers, _) = read_request_with_headers(&mut stream).await;
            headers_seen.push(headers.to_ascii_lowercase());
            if attempt == 0 {
                stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            } else {
                reply_sse(
                    &mut stream,
                    &[
                        json!({"choices":[{"delta":{"content":"ok"},"finish_reason":null}]}),
                        json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
                    ],
                )
                .await;
            }
        }
        headers_seen
    });
    let mut model = OpenAiModel::new(
        "http://opencode.ai:80/v1".into(),
        "".into(),
        "test".into(),
        None,
    )
    .unwrap();
    model.client = reqwest::Client::builder()
        .no_proxy()
        .resolve("opencode.ai", address)
        .build()
        .unwrap();
    model.set_request_session_id("same-session");
    for _ in 0..2 {
        let (message, _) = model.complete(&[], &[], None).await.unwrap();
        assert_eq!(message.content.as_deref(), Some("ok"));
    }
    let headers = server.await.unwrap();
    assert_eq!(headers.len(), 3);
    for request in headers {
        assert!(
            request.contains("x-opencode-session: same-session"),
            "{request}"
        );
    }
}

#[test]
fn converts_internal_messages_and_function_schemas() {
    let tools = [ToolSpec {
        name: "read_file".into(),
        description: "read".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "workspace": {"type": "string"},
                "role": {"type": "string"},
            }
        }),
    }];
    let request = ChatRequest::from_internal(
        "test-model",
        None,
        false,
        false,
        &[
            Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"a.txt"}"#.into(),
                }],
                reasoning: None,
            }),
            Message::Tool {
                call_id: "call-1".into(),
                name: "read_file".into(),
                content: "not found".into(),
                is_error: true,
                synthetic: false,
                images: vec![],
                audios: Vec::new(),
            },
        ],
        &tools,
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["tools"][0]["type"], "function");
    assert_eq!(value["tools"][0]["function"]["name"], "read_file");
    // parameters.properties must keep input key order (workspace first) on the wire.
    let keys = value["tools"][0]["function"]["parameters"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    assert_eq!(keys, ["workspace", "role"]);
    assert_eq!(
        value["messages"][0]["tool_calls"][0]["function"]["arguments"],
        r#"{"path":"a.txt"}"#
    );
    assert_eq!(value["messages"][1]["content"], "ERROR: not found");
    assert_eq!(value["messages"][1]["tool_call_id"], "call-1");
}

#[test]
fn omits_empty_tool_calls_on_plain_assistant_messages() {
    let request = ChatRequest::from_internal(
        "test-model",
        None,
        false,
        false,
        &[Message::Assistant(AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![],
            reasoning: None,
        })],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["messages"][0]["content"], "done");
    assert!(value["messages"][0].get("tool_calls").is_none());
}

#[test]
fn serializes_reasoning_effort_at_the_top_level() {
    let request =
        ChatRequest::from_internal("test-model", Some("max"), false, false, &[], &[], None);
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["reasoning_effort"], "max");
}

#[test]
fn omits_reasoning_effort_when_unset() {
    let request = ChatRequest::from_internal("test-model", None, false, false, &[], &[], None);
    let value = serde_json::to_value(request).unwrap();
    assert!(value.get("reasoning_effort").is_none());
    assert!(!value.as_object().unwrap().contains_key("reasoning_effort"));
}

#[test]
fn chat_omit_effort_serializes_without_reasoning_effort_key() {
    use crate::session_factory::{EffortOverride, SessionFactory};

    let temp = tempfile::tempdir().unwrap();
    let config: crate::config::Config = toml::from_str(
        r#"
[providers.p]
base_url = "http://localhost"
api_key_env = "PATH"

[models."p/m"]
model = "m"
reasoning_effort = "high"
thinking = true
deepseek_compat = true
"#,
    )
    .unwrap();
    let factory = SessionFactory::test_factory_with_config(temp.path().to_path_buf(), Some(config));

    let wire = |effort| {
        let (configured, _) = factory.resolve_profile("p/m", effort).unwrap();
        let crate::model::ConfiguredModelKind::Chat(model) = configured.kind else {
            panic!("expected Chat model");
        };
        let request = ChatRequest::from_internal(
            model.name(),
            model.reasoning_effort.as_deref(),
            model.thinking,
            model.deepseek_compat,
            &[tool_call_assistant(None, Some("need pwd"))],
            &[],
            None,
        );
        serde_json::to_value(request).unwrap()
    };

    let with_effort = wire(None);
    assert_eq!(with_effort["reasoning_effort"], "high");
    assert_eq!(with_effort["thinking"]["type"], "enabled");
    assert_eq!(with_effort["messages"][0]["reasoning_content"], "need pwd");

    let omitted = wire(Some(EffortOverride::Omit));
    assert!(
        !omitted
            .as_object()
            .unwrap()
            .contains_key("reasoning_effort")
    );
    assert_eq!(omitted["thinking"]["type"], "enabled");
    assert_eq!(omitted["messages"][0]["reasoning_content"], "need pwd");
}

#[test]
fn serializes_thinking_switch_when_enabled() {
    let request =
        ChatRequest::from_internal("test-model", Some("max"), true, false, &[], &[], None);
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["thinking"]["type"], "enabled");
}

#[test]
fn thinking_switch_follows_profile_flag_even_without_effort() {
    // `thinking = false` must not emit the field even with an effort set.
    let disabled = serde_json::to_value(ChatRequest::from_internal(
        "test-model",
        Some("max"),
        false,
        false,
        &[],
        &[],
        None,
    ))
    .unwrap();
    assert!(disabled.get("thinking").is_none());

    // `thinking = true` emits it independently of reasoning_effort.
    let no_effort = serde_json::to_value(ChatRequest::from_internal(
        "test-model",
        None,
        true,
        false,
        &[],
        &[],
        None,
    ))
    .unwrap();
    assert_eq!(no_effort["thinking"]["type"], "enabled");
}

/// Read one HTTP request, returning the raw header block (request line plus
/// headers, blank-line terminated) alongside the decoded JSON body. Header
/// assertions (e.g. whether `Authorization` was sent) read the first element;
/// existing wire tests keep using `read_request`, which drops it.
async fn read_request_with_headers(stream: &mut TcpStream) -> (String, serde_json::Value) {
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut chunk = [0; 1024];
        let count = stream.read(&mut chunk).await.unwrap();
        assert!(count > 0, "connection closed before headers");
        bytes.extend_from_slice(&chunk[..count]);
        assert!(bytes.len() <= 16 * 1024, "headers exceeded limit");
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let headers = std::str::from_utf8(&bytes[..header_end])
        .unwrap()
        .to_owned();
    let content_length = headers
        .split("\r\n")
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    let mut body = bytes[header_end..].to_vec();
    assert!(body.len() <= content_length);
    body.resize(content_length, 0);
    stream
        .read_exact(&mut body[bytes.len() - header_end..])
        .await
        .unwrap();
    (headers, serde_json::from_slice(&body).unwrap())
}

async fn read_request(stream: &mut TcpStream) -> serde_json::Value {
    read_request_with_headers(stream).await.1
}

async fn reply_sse(stream: &mut TcpStream, chunks: &[serde_json::Value]) {
    let mut body = Vec::new();
    for chunk in chunks {
        body.extend_from_slice(
            format!("data: {}\n\n", serde_json::to_string(chunk).unwrap()).as_bytes(),
        );
    }
    body.extend_from_slice(b"data: [DONE]\n\n");
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await.unwrap();
    for chunk in body.chunks(7) {
        stream.write_all(chunk).await.unwrap();
    }
}

/// An empty `api_key` marks an unauthenticated local provider (vLLM / Ollama
/// / llama.cpp): the chat wire must omit the Authorization header entirely
/// instead of sending `Bearer ` with an empty token. A configured key keeps
/// sending `Bearer <key>`.
#[tokio::test]
async fn empty_api_key_omits_authorization_header() {
    for (api_key, expected) in [("", None), ("secret-key", Some("Bearer secret-key"))] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (headers, request) = read_request_with_headers(&mut stream).await;
            assert_eq!(request["stream"], true);
            reply_sse(
                &mut stream,
                &[
                    json!({"choices":[{"delta":{"content":"ok"},"finish_reason":null}]}),
                    json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
                ],
            )
            .await;
            headers
        });
        let mut model = OpenAiModel::with_timeout(
            format!("http://{address}/v1"),
            api_key.into(),
            "test-model".into(),
            None,
            false,
            Duration::from_secs(1),
        )
        .unwrap();
        let (message, _) = model
            .complete(
                &[Message::User {
                    content: "hello".into(),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                }],
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(message.content.as_deref(), Some("ok"));
        let headers = server.await.unwrap();
        let authorization = headers.split("\r\n").skip(1).find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("authorization")
                .then(|| value.trim().to_owned())
        });
        assert_eq!(authorization.as_deref(), expected, "api_key={api_key:?}");
    }
}

#[tokio::test]
async fn sse_accumulates_text_and_tool_call_fragments() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;
        assert_eq!(request["stream"], true);
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"content":"hel","reasoning_content":"ignore","tool_calls":[{"index":0,"id":"call-1","type":"function","function":{"name":"bash","arguments":""}}]},"finish_reason":null}]}),
                json!({"choices":[{"delta":{"content":"lo","tool_calls":[{"index":0,"function":{"arguments":r#"{"command":"p"#}}]},"finish_reason":null}]}),
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":r#"wd"}"#}}]},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"tool_calls","usage":{"prompt_tokens":174,"completion_tokens":156}}]}),
            ],
        )
        .await;
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let mut deltas = Vec::new();
    let (message, usage) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            Some(&mut |kind, delta| deltas.push((kind, delta.to_owned()))),
        )
        .await
        .unwrap();
    assert_eq!(
        deltas,
        [
            (ModelDeltaKind::Content, "hel".into()),
            (ModelDeltaKind::Reasoning, "ignore".into()),
            (ModelDeltaKind::Content, "lo".into()),
        ]
    );
    assert_eq!(message.content.as_deref(), Some("hello"));
    assert_eq!(message.reasoning.as_deref(), Some("ignore"));
    assert_eq!(message.tool_calls[0].name, "bash");
    assert_eq!(message.tool_calls[0].arguments, r#"{"command":"pwd"}"#);
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 174,
            output_tokens: 156,
            finish_reason: Some("tool_calls".into()),
            ..Default::default()
        })
    );
}

/// DeepSeek/OpenAI-compatible usage enrichment: `prompt_cache_hit_tokens`,
/// `prompt_cache_miss_tokens`, the nested
/// `completion_tokens_details.reasoning_tokens`, and the stream's
/// `finish_reason` are parsed into the canonical [`Usage`] when the
/// provider supplies them; providers that don't keep them `None`.
#[tokio::test]
async fn sse_usage_carries_cache_reasoning_and_finish_reason() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _request = read_request(&mut stream).await;
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop","usage":{
                    "prompt_tokens":100,
                    "completion_tokens":50,
                    "prompt_cache_hit_tokens":30,
                    "prompt_cache_miss_tokens":70,
                    "completion_tokens_details":{"reasoning_tokens":20}
                }}]}),
            ],
        )
        .await;
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let (message, usage) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("hi"));
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 100,
            output_tokens: 50,
            cache_hit_tokens: Some(30),
            cache_miss_tokens: Some(70),
            reasoning_tokens: Some(20),
            finish_reason: Some("stop".into()),
        })
    );
}

/// Providers without the enrichment fields keep them `None` (absent
/// fields deserialize as `None`; nothing is forced).
#[tokio::test]
async fn sse_usage_without_enrichment_stays_null() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _request = read_request(&mut stream).await;
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop","usage":{
                    "prompt_tokens":10,
                    "completion_tokens":5
                }}]}),
            ],
        )
        .await;
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let (_, usage) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_hit_tokens: None,
            cache_miss_tokens: None,
            reasoning_tokens: None,
            finish_reason: Some("stop".into()),
        })
    );
}

#[tokio::test]
async fn first_empty_reasoning_delta_creates_no_thinking_block() {
    // DeepSeek streams an initial `reasoning_content: ""` chunk before real
    // reasoning. The wire must drop that empty delta at the source: a UI
    // thinking block is created per ReasoningDelta event, so an empty first
    // delta would paint an empty thinking block. Only the non-empty deltas
    // may reach the callback.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;
        assert_eq!(request["stream"], true);
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"reasoning_content":""},"finish_reason":null}]}),
                json!({"choices":[{"delta":{"reasoning_content":"plan "},"finish_reason":null}]}),
                json!({"choices":[{"delta":{"reasoning_content":""},"finish_reason":null}]}),
                json!({"choices":[{"delta":{"reasoning_content":"more"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}),
            ],
        )
        .await;
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let mut deltas = Vec::new();
    let (message, _) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            Some(&mut |kind, delta| deltas.push((kind, delta.to_owned()))),
        )
        .await
        .unwrap();
    // No Reasoning delta for the empty chunks — nothing for a thinking
    // block to be created from — and no empty block anywhere in the stream.
    assert_eq!(
        deltas,
        [
            (ModelDeltaKind::Reasoning, "plan ".into()),
            (ModelDeltaKind::Reasoning, "more".into()),
            (ModelDeltaKind::Content, "done".into()),
        ]
    );
    assert_eq!(message.reasoning.as_deref(), Some("plan more"));
    assert_eq!(message.content.as_deref(), Some("done"));
}

#[tokio::test]
async fn empty_only_reasoning_delta_preserves_empty_reasoning_field() {
    // A tool-call stream whose ONLY reasoning deltas are `reasoning_content:
    // ""`: the empty text must never reach the UI (no Reasoning callback,
    // so no empty thinking block), yet the canonical assistant must keep
    // `Some("")` so the DeepSeek compat wire can echo the field on the next
    // round.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;
        assert_eq!(request["stream"], true);
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"reasoning_content":""},"finish_reason":null}]}),
                json!({"choices":[{"delta":{"reasoning_content":""},"finish_reason":null}]}),
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-1","type":"function","function":{"name":"bash","arguments":"{}"}}]},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            ],
        )
        .await;
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let mut deltas = Vec::new();
    let (message, _) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            Some(&mut |kind, delta| deltas.push((kind, delta.to_owned()))),
        )
        .await
        .unwrap();
    // No Reasoning callback for the empty chunks — nothing to paint.
    assert!(deltas.is_empty(), "unexpected deltas: {deltas:?}");
    // Field presence survives as Some("").
    assert_eq!(message.reasoning.as_deref(), Some(""));
    assert_eq!(message.tool_calls.len(), 1);
    assert_eq!(message.tool_calls[0].name, "bash");

    // The next-round compat wire echoes the empty field on the tool-call turn.
    let request = ChatRequest::from_internal(
        "deepseek-chat",
        Some("high"),
        true,
        true,
        &[Message::Assistant(message)],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["messages"][0]["reasoning_content"], "");
}

#[test]
fn wire_messages_never_echo_reasoning() {
    let request = ChatRequest::from_internal(
        "test-model",
        None,
        false,
        false,
        &[Message::Assistant(AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![],
            reasoning: Some("secret thinking".into()),
        })],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let message = &value["messages"][0];
    assert!(message.get("reasoning").is_none());
    assert!(message.get("reasoning_content").is_none());
}

fn tool_call_assistant(content: Option<&str>, reasoning: Option<&str>) -> Message {
    Message::Assistant(AssistantMessage {
        content: content.map(str::to_owned),
        tool_calls: vec![ToolCall {
            id: "call-1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"pwd"}"#.into(),
        }],
        reasoning: reasoning.map(str::to_owned),
    })
}

#[test]
fn deepseek_compat_replays_reasoning_on_tool_call_assistant() {
    // Official DeepSeek thinking-mode contract (DSH §1 C2): an assistant
    // turn that carries tool_calls must echo its original reasoning_content
    // back to the API on the next request, or DeepSeek 400s.
    let request = ChatRequest::from_internal(
        "deepseek-chat",
        Some("high"),
        true,
        true,
        &[tool_call_assistant(None, Some("need pwd"))],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let message = &value["messages"][0];
    assert_eq!(message["content"], "");
    assert_eq!(message["reasoning_content"], "need pwd");
    assert_eq!(message["tool_calls"][0]["id"], "call-1");
}

#[test]
fn deepseek_compat_replays_empty_reasoning_on_tool_call_assistant() {
    // Field presence matters, not just non-empty text: when the stream only
    // carried `reasoning_content: ""`, the canonical assistant keeps
    // `Some("")` and the compat wire must echo `"reasoning_content": ""`
    // (not omit it) on the next tool-call round.
    let request = ChatRequest::from_internal(
        "deepseek-chat",
        Some("high"),
        true,
        true,
        &[tool_call_assistant(None, Some(""))],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let message = &value["messages"][0];
    assert_eq!(message["content"], "");
    assert_eq!(message["reasoning_content"], "");
    assert_eq!(message["tool_calls"][0]["id"], "call-1");
}

#[test]
fn deepseek_compat_emits_empty_reasoning_for_foreign_tool_turn() {
    // Verified against the live API: the field must be PRESENT (empty
    // string accepted) on a thinking-mode tool-call assistant turn that
    // immediately precedes a trailing tool result. An assistant turn whose
    // reasoning is `None` — e.g. a Codex turn carried into a DeepSeek
    // profile mid tool-loop, or a compaction `retained` snapshot of it —
    // therefore emits `""` instead of omitting the field (an absent field
    // is a hard 400: "The `reasoning_content` in the thinking mode must be
    // passed back to the API").
    let request = ChatRequest::from_internal(
        "deepseek-chat",
        Some("high"),
        true,
        true,
        &[tool_call_assistant(None, None)],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let message = &value["messages"][0];
    assert_eq!(message["content"], "");
    // Field PRESENCE, not just value: `Some("")` is the wire contract.
    assert_eq!(
        message.get("reasoning_content").and_then(|v| v.as_str()),
        Some("")
    );
    assert_eq!(value["messages"][0]["reasoning_content"], "");
    assert_eq!(message["tool_calls"][0]["id"], "call-1");
}

#[test]
fn deepseek_compat_foreign_tool_turn_without_thinking_omits_reasoning_content() {
    // Without tools, thinking mode off: the 400 does not exist, so no
    // synthesized field even for a reasoning-less tool-call turn. (With
    // non-empty tools the field is required regardless of the flag.)
    let request = ChatRequest::from_internal(
        "deepseek-chat",
        Some("high"),
        false,
        true,
        &[tool_call_assistant(None, None)],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let message = &value["messages"][0];
    assert_eq!(message["content"], "");
    assert!(message.get("reasoning_content").is_none());
    assert_eq!(message["tool_calls"][0]["id"], "call-1");
}

#[test]
fn non_compat_foreign_tool_turn_omits_reasoning_content() {
    // Every non-DeepSeek profile stays byte-identical: no synthesized
    // reasoning_content on a reasoning-less tool-call assistant turn.
    let request = ChatRequest::from_internal(
        "kimi-k3",
        Some("high"),
        true,
        false,
        &[tool_call_assistant(None, None)],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let message = &value["messages"][0];
    assert!(message.get("content").is_none());
    assert!(message.get("reasoning_content").is_none());
    assert_eq!(message["tool_calls"][0]["id"], "call-1");
}

#[test]
fn deepseek_compat_plain_assistant_reasoning_is_not_replayed() {
    // WITHOUT tools, a plain assistant turn (no tool_calls) keeps its
    // reasoning out of the wire: DeepSeek ignores it across user-turn
    // boundaries and only requires it inside tool-call loops. With
    // non-empty tools the replay covers every assistant turn.
    let request = ChatRequest::from_internal(
        "deepseek-chat",
        Some("high"),
        true,
        true,
        &[Message::Assistant(AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![],
            reasoning: Some("plain thinking".into()),
        })],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let message = &value["messages"][0];
    assert_eq!(message["content"], "done");
    assert!(message.get("reasoning_content").is_none());
}

#[test]
fn deepseek_compat_without_thinking_does_not_replay() {
    // WITHOUT tools, the replay only fires when thinking mode is on (the
    // 400 only exists with thinking enabled). The content:"" rule is
    // unconditional for the compat profile. With non-empty tools the thinking
    // flag no longer gates the replay (see the with-tools tests below).
    let request = ChatRequest::from_internal(
        "deepseek-chat",
        None,
        false,
        true,
        &[tool_call_assistant(None, Some("need pwd"))],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let message = &value["messages"][0];
    assert_eq!(message["content"], "");
    assert!(message.get("reasoning_content").is_none());
    assert_eq!(message["tool_calls"][0]["id"], "call-1");
}

fn tool_spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: "run a command".into(),
        parameters: json!({"type": "object"}),
    }
}

#[test]
fn deepseek_compat_with_tools_replays_reasoning_on_completed_plain_assistant() {
    // DeepSeek now defaults to thinking on: with tools on the request, a
    // completed assistant turn (no tool_calls) must replay its stored
    // reasoning_content too, not just tool-call turns.
    let tools = [tool_spec("bash")];
    let request = ChatRequest::from_internal(
        "deepseek-chat",
        None,
        true,
        true,
        &[
            Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: Some("plain thinking".into()),
            }),
        ],
        &tools,
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["tools"][0]["function"]["name"], "bash");
    assert_eq!(value["messages"][1]["role"], "assistant");
    assert_eq!(value["messages"][1]["content"], "done");
    assert_eq!(value["messages"][1]["reasoning_content"], "plain thinking");
}

#[test]
fn deepseek_compat_with_tools_wires_empty_reasoning_when_missing() {
    // Field presence is mandatory for every assistant turn when tools are
    // on the request: a missing/None reasoning still wires as "".
    let tools = [tool_spec("bash")];
    let request = ChatRequest::from_internal(
        "deepseek-chat",
        None,
        true,
        true,
        &[
            tool_call_assistant(None, None),
            Message::Assistant(AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            }),
        ],
        &tools,
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    for index in 0..2 {
        let message = &value["messages"][index];
        assert_eq!(message["role"], "assistant");
        assert_eq!(
            message
                .get("reasoning_content")
                .and_then(|value| value.as_str()),
            Some(""),
            "assistant turn {index} must carry reasoning_content: {message}"
        );
    }
    assert_eq!(value["messages"][0]["content"], "");
    assert_eq!(value["messages"][0]["tool_calls"][0]["id"], "call-1");
    assert_eq!(value["messages"][1]["content"], "done");
}

#[test]
fn deepseek_compat_with_tools_replays_even_without_thinking_flag() {
    // With tools present the replay no longer depends on the `thinking`
    // flag (or on the explicit `thinking` switch in the payload).
    let tools = [tool_spec("bash")];
    let request = ChatRequest::from_internal(
        "deepseek-chat",
        None,
        false,
        true,
        &[
            tool_call_assistant(None, Some("need pwd")),
            Message::Assistant(AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: Some("plain thinking".into()),
            }),
        ],
        &tools,
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    assert!(value.get("thinking").is_none());
    assert_eq!(value["messages"][0]["content"], "");
    assert_eq!(value["messages"][0]["reasoning_content"], "need pwd");
    assert_eq!(value["messages"][1]["content"], "done");
    assert_eq!(value["messages"][1]["reasoning_content"], "plain thinking");
}

#[test]
fn deepseek_compat_with_tools_replays_parallel_tool_calls_and_final_reply() {
    // Two parallel calls stay in ONE assistant message, followed by a
    // completed assistant reply; both assistant turns replay their reasoning.
    let tools = [tool_spec("read_file"), tool_spec("bash")];
    let parallel = Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: vec![
            ToolCall {
                id: "call-1".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"a.txt"}"#.into(),
            },
            ToolCall {
                id: "call-2".into(),
                name: "bash".into(),
                arguments: r#"{"command":"pwd"}"#.into(),
            },
        ],
        reasoning: Some("run both".into()),
    });
    let request = ChatRequest::from_internal(
        "deepseek-chat",
        None,
        true,
        true,
        &[
            Message::User {
                content: "look".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            },
            parallel,
            Message::Tool {
                call_id: "call-1".into(),
                name: "read_file".into(),
                content: "contents".into(),
                images: vec![],
                is_error: false,
                synthetic: false,
                audios: Vec::new(),
            },
            Message::Tool {
                call_id: "call-2".into(),
                name: "bash".into(),
                content: "/work".into(),
                images: vec![],
                is_error: false,
                synthetic: false,
                audios: Vec::new(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: Some("final thinking".into()),
            }),
        ],
        &tools,
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let messages = value["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"], "");
    assert_eq!(messages[1]["reasoning_content"], "run both");
    let tool_calls = messages[1]["tool_calls"].as_array().unwrap();
    assert_eq!(tool_calls.len(), 2);
    assert_eq!(tool_calls[0]["id"], "call-1");
    assert_eq!(tool_calls[0]["function"]["name"], "read_file");
    assert_eq!(tool_calls[1]["id"], "call-2");
    assert_eq!(tool_calls[1]["function"]["name"], "bash");
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], "call-1");
    assert_eq!(messages[3]["role"], "tool");
    assert_eq!(messages[3]["tool_call_id"], "call-2");
    assert_eq!(messages[4]["role"], "assistant");
    assert_eq!(messages[4]["content"], "done");
    assert_eq!(messages[4]["reasoning_content"], "final thinking");
}

#[test]
fn deepseek_compat_without_tools_keeps_old_replay_behavior() {
    // No tools on the request: nothing changed — thinking-mode tool-call
    // turns replay reasoning_content, plain assistant turns and
    // thinking-off tool-call turns still omit it.
    let messages = [
        tool_call_assistant(None, Some("need pwd")),
        Message::Assistant(AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![],
            reasoning: Some("plain thinking".into()),
        }),
    ];
    let on = serde_json::to_value(ChatRequest::from_internal(
        "deepseek-chat",
        None,
        true,
        true,
        &messages,
        &[],
        None,
    ))
    .unwrap();
    assert!(
        on.get("tools")
            .is_none_or(|tools| tools.as_array().unwrap().is_empty())
    );
    assert_eq!(on["messages"][0]["content"], "");
    assert_eq!(on["messages"][0]["reasoning_content"], "need pwd");
    assert_eq!(on["messages"][1]["content"], "done");
    assert!(on["messages"][1].get("reasoning_content").is_none());

    let off = serde_json::to_value(ChatRequest::from_internal(
        "deepseek-chat",
        None,
        false,
        true,
        &messages,
        &[],
        None,
    ))
    .unwrap();
    assert_eq!(off["messages"][0]["content"], "");
    assert!(off["messages"][0].get("reasoning_content").is_none());
    assert_eq!(off["messages"][1]["content"], "done");
    assert!(off["messages"][1].get("reasoning_content").is_none());
}

#[test]
fn non_compat_with_tools_adds_no_reasoning_content() {
    // `deepseek_compat = false` keeps the standard wire even when tools are
    // present and thinking is on: no reasoning_content on any assistant
    // turn, and content-less tool-call turns keep `content` omitted.
    let tools = [tool_spec("bash")];
    let request = ChatRequest::from_internal(
        "kimi-k3",
        Some("high"),
        true,
        false,
        &[
            tool_call_assistant(None, Some("internal reasoning")),
            Message::Assistant(AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: Some("more reasoning".into()),
            }),
        ],
        &tools,
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    for index in 0..2 {
        let message = &value["messages"][index];
        assert!(message.get("reasoning_content").is_none(), "{message}");
    }
    assert!(value["messages"][0].get("content").is_none());
    assert_eq!(value["messages"][0]["tool_calls"][0]["id"], "call-1");
    assert_eq!(value["messages"][1]["content"], "done");
}

#[test]
fn non_deepseek_chat_wire_is_unchanged() {
    // OpenAI/Kimi/other chat providers keep the pre-existing wire: no
    // reasoning_content, and a content-less tool-call assistant keeps its
    // `content` key omitted (no "", no null, no reasoning echo).
    let request = ChatRequest::from_internal(
        "kimi-k3",
        Some("high"),
        true,
        false,
        &[tool_call_assistant(None, Some("internal reasoning"))],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let message = &value["messages"][0];
    assert!(message.get("content").is_none());
    assert!(message.get("reasoning_content").is_none());
    assert_eq!(message["tool_calls"][0]["id"], "call-1");

    // A plain assistant with reasoning also stays untouched.
    let request = ChatRequest::from_internal(
        "kimi-k3",
        Some("high"),
        true,
        false,
        &[Message::Assistant(AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![],
            reasoning: Some("internal reasoning".into()),
        })],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["messages"][0]["content"], "done");
    assert!(value["messages"][0].get("reasoning_content").is_none());
}

#[test]
fn chat_wire_empty_tool_result_stays_empty_string() {
    // Successful empty tool output stays empty; errored empty output keeps
    // the ordinary error prefix.
    let request = ChatRequest::from_internal(
        "test-model",
        None,
        false,
        false,
        &[Message::Tool {
            call_id: "c1".into(),
            name: "bash".into(),
            content: String::new(),
            images: vec![],
            is_error: false,
            synthetic: false,
            audios: Vec::new(),
        }],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["messages"][0]["content"], "");
    assert_eq!(value["messages"][0]["tool_call_id"], "c1");

    let request = ChatRequest::from_internal(
        "test-model",
        None,
        false,
        false,
        &[Message::Tool {
            call_id: "c2".into(),
            name: "bash".into(),
            content: String::new(),
            images: vec![],
            is_error: true,
            synthetic: false,
            audios: Vec::new(),
        }],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["messages"][0]["content"], "ERROR: ");
}

#[test]
fn build_assistant_rejects_reasoning_only_half_messages() {
    let error = build_assistant(
        "".into(),
        "truncated thinking".into(),
        true,
        vec![],
        None,
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("without content or tool calls"),
        "unexpected error: {error}"
    );
}

#[test]
fn build_assistant_accepts_content_or_tool_calls() {
    let (with_content, _) =
        build_assistant("hello".into(), "thinking".into(), true, vec![], None, None).unwrap();
    assert_eq!(with_content.content.as_deref(), Some("hello"));
    assert_eq!(with_content.reasoning.as_deref(), Some("thinking"));
    assert!(with_content.tool_calls.is_empty());

    let (with_tool_call, _) = build_assistant(
        "".into(),
        "thinking".into(),
        true,
        vec![AccumulatedToolCall {
            id: "call-1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"pwd"}"#.into(),
        }],
        None,
        None,
    )
    .unwrap();
    assert!(with_tool_call.content.is_none());
    assert_eq!(with_tool_call.tool_calls.len(), 1);
    assert_eq!(with_tool_call.tool_calls[0].name, "bash");
}

#[test]
fn build_assistant_still_rejects_incomplete_tool_calls() {
    let error = build_assistant(
        "".into(),
        "".into(),
        false,
        vec![AccumulatedToolCall {
            id: "call-1".into(),
            name: "".into(),
            arguments: "{}".into(),
        }],
        None,
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("incomplete tool call"),
        "unexpected error: {error}"
    );
}

#[test]
fn is_poisoned_assistant_detects_only_empty_content_and_tool_calls() {
    assert!(is_poisoned_assistant(&Message::Assistant(
        AssistantMessage {
            content: None,
            tool_calls: vec![],
            reasoning: Some("truncated".into()),
        }
    )));
    assert!(!is_poisoned_assistant(&Message::Assistant(
        AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![],
            reasoning: None,
        }
    )));
    assert!(!is_poisoned_assistant(&Message::Assistant(
        AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
            reasoning: None,
        }
    )));
    assert!(!is_poisoned_assistant(&Message::User {
        content: "hello".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    }));
}

#[test]
fn from_internal_filters_poisoned_assistant_messages() {
    let request = ChatRequest::from_internal(
        "test-model",
        None,
        false,
        false,
        &[
            Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![],
                reasoning: Some("truncated".into()),
            }),
            Message::Assistant(AssistantMessage {
                content: Some("done".into()),
                tool_calls: vec![],
                reasoning: None,
            }),
        ],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let messages = value["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["content"], "done");
    assert!(messages[0].get("tool_calls").is_none());
}

#[tokio::test]
async fn request_times_out_when_server_stalls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        // Every attempt must reach the server and stall (each request times
        // out); CONNECT_RETRY_ATTEMPTS = 8 attempts in total.
        let mut streams = Vec::new();
        for _ in 0..CONNECT_RETRY_ATTEMPTS {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut stream).await;
            streams.push(stream);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        drop(streams);
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_millis(50),
    )
    .unwrap();
    let error = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("timed out"));
}

#[tokio::test]
async fn retries_once_after_a_send_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut first).await;
        let (mut second, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut second).await;
        reply_sse(
            &mut second,
            &[
                json!({"choices":[{"delta":{"content":"recovered"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ],
        )
        .await;
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_millis(100),
    )
    .unwrap();
    let (message, _) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("recovered"));
}

#[tokio::test]
async fn transient_connect_errors_are_retried_then_fail_with_context() {
    // A port with no listener: every attempt fails with ECONNREFUSED, which
    // reqwest reports as an is_connect() error (same family as the
    // "tls handshake eof" users hit). The chat-wire loop must exhaust all 8
    // attempts (shared with the codex wire) before the error surfaces.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let error = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap_err();
    // 8 attempts => the sum of all retry backoffs (tests run with a 10ms
    // base, so 10+20+40+80+160+320+640ms); this proves all retries ran.
    let expected_sleep: u64 = (1..CONNECT_RETRY_ATTEMPTS)
        .map(|attempt| retry_backoff_ms(CONNECT_RETRY_BASE_BACKOFF_MS, attempt))
        .sum();
    assert!(
        started.elapsed() >= Duration::from_millis(expected_sleep),
        "expected at least {expected_sleep}ms of backoff"
    );
    let text = format!("{error:#}");
    assert!(text.contains("provider request failed"), "{text}");
}

#[tokio::test]
async fn http_5xx_is_retried_then_succeeds() {
    // Two 503s (server overloaded), then a healthy stream: the chat wire must
    // retry transient server errors (same whole-request loop as 403) and
    // recover on the third attempt.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        }
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut stream).await;
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"content":"recovered"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ],
        )
        .await;
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let (message, _) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("recovered"));
}

#[tokio::test]
async fn http_5xx_is_retried_then_fails_with_status() {
    // 503 on every attempt: after HTTP_RETRY_ATTEMPTS the error surfaces with
    // the status code, and the full backoff schedule has run.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for _ in 0..HTTP_RETRY_ATTEMPTS {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        }
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let error = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap_err();
    // 3 attempts => the sum of the retry backoffs (tests run with a 10ms
    // base, so 10+20ms) before the final 503 surfaces.
    let expected_sleep: u64 = (1..HTTP_RETRY_ATTEMPTS)
        .map(|attempt| retry_backoff_ms(HTTP_RETRY_BASE_BACKOFF_MS, attempt))
        .sum();
    assert!(
        started.elapsed() >= Duration::from_millis(expected_sleep),
        "expected at least {expected_sleep}ms of backoff"
    );
    let text = format!("{error:#}");
    assert!(text.contains("HTTP 503"), "{text}");
}

#[tokio::test]
async fn http_403_is_retried_then_succeeds() {
    // Bare 403 (rate limit) twice, then a healthy stream: 403 joins the same
    // transient-HTTP retry loop as 5xx.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        }
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut stream).await;
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"content":"rate limit lifted"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ],
        )
        .await;
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let (message, _) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("rate limit lifted"));
}

#[tokio::test]
async fn incomplete_tool_call_stream_is_retried_then_succeeds() {
    // A truncated stream can end with a tool call whose id/name never
    // arrived. That is a transport truncation signature, not a semantic
    // failure: the whole idempotent request must be retried once instead of
    // poisoning the session with an unusable turn.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut stream).await;
        reply_sse(
            &mut stream,
            &[json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-1","function":{"name":"","arguments":"{}"}}]},"finish_reason":null}]})],
        )
        .await;
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut stream).await;
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"content":"recovered"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ],
        )
        .await;
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let (message, _) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("recovered"));
}

/// Serve a fixed status/body for every accepted request until 150ms pass
/// without a new connection, counting attempts. A wire that (incorrectly)
/// retries shows up in the counter instead of a connect error.
async fn serve_error_responses(
    status_line: &'static str,
    body: String,
    attempts: Arc<AtomicUsize>,
) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let accepted =
                tokio::time::timeout(Duration::from_millis(150), listener.accept()).await;
            let Ok(Ok((mut stream, _))) = accepted else {
                break;
            };
            attempts.fetch_add(1, Ordering::SeqCst);
            let _ = read_request(&mut stream).await;
            let _ = stream
                .write_all(
                    format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
        }
    });
    address
}

fn image_request() -> Vec<Message> {
    vec![Message::User {
        content: "what is in this image?".into(),
        images: vec![ImagePart {
            hash: "hash-a".into(),
            mime: "image/png".into(),
        }],
        audios: Vec::new(),
        videos: Vec::new(),
    }]
}

#[tokio::test]
async fn image_rejection_is_typed_with_the_full_untruncated_diagnostic() {
    // "image" appears PAST the 500-char display preview: classification must
    // match the full body and carry it verbatim, not the truncated preview.
    let attempts = Arc::new(AtomicUsize::new(0));
    let body = format!(
        "{{\"error\":{{\"message\":\"{} image input is not supported\"}}}}",
        "x".repeat(600)
    );
    let address = serve_error_responses("400 Bad Request", body.clone(), attempts.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "vision-model".into(),
        None,
        true,
        Duration::from_secs(1),
    )
    .unwrap()
    .with_image_store(temp.path().to_path_buf());
    let error = model
        .complete(&image_request(), &[], None)
        .await
        .unwrap_err();
    let rejection = image_rejection(&error).expect("typed image rejection");
    assert_eq!(rejection.status, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(rejection.diagnostic, body);
    assert_eq!(rejection.hashes, vec!["hash-a".to_string()]);
    assert!(
        format!("{error:#}").contains(&body),
        "the full diagnostic must be carried verbatim"
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "a 400 image rejection must not be retried"
    );
}

#[tokio::test]
async fn image_rejection_bypasses_the_retryable_403_path() {
    // 403 is normally retried; an image rejection must reach recovery after
    // exactly one request.
    let attempts = Arc::new(AtomicUsize::new(0));
    let body = r#"{"error":{"message":"image input is not supported"}}"#;
    let address = serve_error_responses("403 Forbidden", body.into(), attempts.clone()).await;
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "vision-model".into(),
        None,
        true,
        Duration::from_secs(1),
    )
    .unwrap();
    let error = model
        .complete(&image_request(), &[], None)
        .await
        .unwrap_err();
    assert!(image_rejection(&error).is_some(), "{error:#}");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn image_wording_without_submitted_images_is_not_a_rejection() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let body = r#"{"error":{"message":"image input is not supported"}}"#;
    let address = serve_error_responses("400 Bad Request", body.into(), attempts.clone()).await;
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "vision-model".into(),
        None,
        true,
        Duration::from_secs(1),
    )
    .unwrap();
    let error = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap_err();
    assert!(image_rejection(&error).is_none());
    assert!(format!("{error:#}").contains("HTTP 400"), "{error:#}");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn image_wording_on_a_server_error_keeps_the_existing_retry_path() {
    // A 5xx is not a 4xx: no image rejection, and 5xx retries are unchanged.
    let attempts = Arc::new(AtomicUsize::new(0));
    let body = r#"{"error":{"message":"image backend unavailable"}}"#;
    let address =
        serve_error_responses("500 Internal Server Error", body.into(), attempts.clone()).await;
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "vision-model".into(),
        None,
        true,
        Duration::from_secs(1),
    )
    .unwrap();
    let error = model
        .complete(&image_request(), &[], None)
        .await
        .unwrap_err();
    assert!(image_rejection(&error).is_none());
    assert!(format!("{error:#}").contains("HTTP 500"), "{error:#}");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        HTTP_RETRY_ATTEMPTS as usize
    );
}

#[tokio::test]
async fn stream_decode_error_is_retried_then_succeeds() {
    // First response delivers a data frame that is not valid JSON: the stream
    // dies mid-flight with "cannot decode provider stream chunk", and the
    // whole idempotent request is retried, landing on a healthy stream.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut stream).await;
        let body = b"data: {not-json}\n\ndata: [DONE]\n\n";
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(header.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut stream).await;
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"content":"clean"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ],
        )
        .await;
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let (message, _) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("clean"));
}

struct FailingTool;

#[async_trait::async_trait]
impl Tool for FailingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fail".into(),
            description: "fails for test".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: serde_json::Value) -> Result<ToolOutput, String> {
        Err("intentional failure".into())
    }
}

#[tokio::test]
async fn real_http_agent_loop_returns_tool_error_to_provider() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        let first_request = read_request(&mut first).await;
        reply_sse(
            &mut first,
            &[
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-fail","type":"function","function":{"name":"fail","arguments":"{}"}}]},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            ],
        )
        .await;
        let (mut second, _) = listener.accept().await.unwrap();
        let second_request = read_request(&mut second).await;
        reply_sse(
            &mut second,
            &[
                json!({"choices":[{"delta":{"content":"final answer"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ],
        )
        .await;
        (first_request, second_request)
    });
    let model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let mut agent = Agent::new(Box::new(model), vec![Box::new(FailingTool)]);
    assert_eq!(agent.run("hello".into()).await.unwrap(), "final answer");
    let (first, second) = server.await.unwrap();
    assert_eq!(first["messages"][0]["content"], "hello");
    assert_eq!(second["messages"][1]["role"], "assistant");
    assert_eq!(second["messages"][1]["tool_calls"][0]["id"], "call-fail");
    assert_eq!(second["messages"][2]["role"], "tool");
    assert_eq!(second["messages"][2]["tool_call_id"], "call-fail");
    assert!(
        second["messages"][2]["content"]
            .as_str()
            .unwrap()
            .contains("ERROR: intentional failure")
    );
}

/// Every Chat Completions tool declaration must be a flat object schema:
/// OpenAI rejects a top-level `oneOf`/`anyOf`/`allOf` (and friends) with a 400.
/// Nested enums such as `history.action` stay valid, so only top-level keys are
/// checked here.
fn assert_flat_tool_schemas(tools: &serde_json::Value) {
    let tools = tools.as_array().expect("tools must be an array");
    assert!(
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == json!("history")),
        "real builtin tools must include history: {tools:?}"
    );
    for tool in tools {
        let name = tool["function"]["name"].as_str().unwrap_or("<unnamed>");
        let parameters = &tool["function"]["parameters"];
        assert_eq!(
            parameters["type"], "object",
            "tool `{name}` must declare an object schema: {parameters}"
        );
        for keyword in ["oneOf", "anyOf", "allOf", "enum", "const", "not"] {
            assert!(
                parameters.get(keyword).is_none(),
                "tool `{name}` must not use top-level `{keyword}`: {parameters}"
            );
        }
    }
}

#[test]
fn chat_wire_builtin_tool_schemas_are_flat_objects() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = crate::workspace::Workspace::new(temp.path()).unwrap();
    let (tools, _background) = crate::tools::builtins(
        workspace,
        crate::config::SandboxPolicy::fixed(None),
        false,
        None,
    );
    let specs = tools.iter().map(|tool| tool.spec()).collect::<Vec<_>>();
    let request = ChatRequest::from_internal("test", None, false, false, &[], &specs, None);
    let body = serde_json::to_value(request).unwrap();
    assert_flat_tool_schemas(&body["tools"]);
}

#[test]
fn chat_wire_emits_image_url_object_parts_for_attached_images() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = b"\x89PNG\r\n\x1a\nfake-png-bytes";
    let hash = crate::agent::store_image_bytes(temp.path(), bytes).unwrap();
    let request = ChatRequest::from_internal(
        "vision-model",
        None,
        false,
        false,
        &[Message::User {
            content: "what is this?".into(),
            images: vec![ImagePart {
                hash: hash.clone(),
                mime: "image/png".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        }],
        &[],
        Some(temp.path()),
    );
    let value = serde_json::to_value(request).unwrap();
    // content switches from a plain string to a parts array.
    let parts = value["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts[0]["type"], "text");
    assert_eq!(parts[0]["text"], "what is this?");
    assert_eq!(parts[1]["type"], "image_url");
    // Chat wire: image_url is an OBJECT with a data-URL `url`.
    let url = parts[1]["image_url"]["url"].as_str().unwrap();
    assert!(url.starts_with("data:image/png;base64,"));
    let encoded = url.trim_start_matches("data:image/png;base64,");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap(),
        bytes
    );
    // Non-user messages stay plain strings even with images elsewhere.
    let request = ChatRequest::from_internal(
        "vision-model",
        None,
        false,
        false,
        &[Message::System {
            content: "sys".into(),
        }],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["messages"][0]["content"], "sys");
}

#[test]
fn chat_wire_degrades_missing_image_file_to_text_placeholder() {
    let request = ChatRequest::from_internal(
        "vision-model",
        None,
        false,
        false,
        &[Message::User {
            content: "hi".into(),
            images: vec![ImagePart {
                hash: "deadbeef".into(),
                mime: "image/png".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        }],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let parts = value["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts[1]["type"], "text");
    assert_eq!(parts[1]["text"], "[image missing: deadbeef]");
}

#[test]
fn chat_wire_tool_batch_without_images_adds_no_user_message() {
    // A consecutive tool batch with no images stays exactly one role:tool
    // text message per tool — no aggregated user wire message appears.
    let request = ChatRequest::from_internal(
        "vision-model",
        None,
        false,
        false,
        &[
            Message::Tool {
                call_id: "c1".into(),
                name: "bash".into(),
                content: "ok".into(),
                images: vec![],
                is_error: false,
                synthetic: false,
                audios: Vec::new(),
            },
            Message::Tool {
                call_id: "c2".into(),
                name: "bash".into(),
                content: "boom".into(),
                images: vec![],
                is_error: true,
                synthetic: false,
                audios: Vec::new(),
            },
        ],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let messages = value["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert!(messages.iter().all(|message| message["role"] == "tool"));
}

#[test]
fn chat_wire_aggregates_one_temporary_user_image_message_per_tool_batch() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = b"\x89PNG\r\n\x1a\nfake";
    let hash = crate::agent::store_image_bytes(temp.path(), bytes).unwrap();
    let image = ImagePart {
        hash,
        mime: "image/png".into(),
    };
    let request = ChatRequest::from_internal(
        "vision-model",
        None,
        false,
        false,
        &[
            Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![
                    ToolCall {
                        id: "call-1".into(),
                        name: "read_image".into(),
                        arguments: r#"{"path":"a.png"}"#.into(),
                    },
                    ToolCall {
                        id: "call-2".into(),
                        name: "read_image".into(),
                        arguments: r#"{"path":"b.png"}"#.into(),
                    },
                ],
                reasoning: None,
            }),
            Message::Tool {
                call_id: "call-1".into(),
                name: "read_image".into(),
                content: "[image read: a.png] (hash x, image/png, 4 bytes)".into(),
                images: vec![image.clone()],
                is_error: false,
                synthetic: false,
                audios: Vec::new(),
            },
            Message::Tool {
                call_id: "call-2".into(),
                name: "read_image".into(),
                content: "[image read: b.png] (hash x, image/png, 4 bytes)".into(),
                images: vec![image.clone()],
                is_error: false,
                synthetic: false,
                audios: Vec::new(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("final".into()),
                tool_calls: vec![],
                reasoning: None,
            }),
        ],
        &[],
        Some(temp.path()),
    );
    let value = serde_json::to_value(request).unwrap();
    let messages = value["messages"].as_array().unwrap();
    // assistant + 2 tool text messages + ONE aggregated user + assistant.
    assert_eq!(messages.len(), 5);
    // Every tool result is a valid role:tool plain-text message.
    assert_eq!(messages[1]["role"], "tool");
    assert_eq!(
        messages[1]["content"],
        "[image read: a.png] (hash x, image/png, 4 bytes)"
    );
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(
        messages[2]["content"],
        "[image read: b.png] (hash x, image/png, 4 bytes)"
    );
    // At most one aggregated temporary user image wire message per batch.
    assert_eq!(messages[3]["role"], "user");
    let parts = messages[3]["content"].as_array().unwrap();
    assert_eq!(parts[0]["type"], "text");
    assert!(
        parts[0]["text"]
            .as_str()
            .unwrap()
            .contains("[image attached: 2 image(s)]")
    );
    assert_eq!(parts[1]["type"], "image_url");
    assert_eq!(parts[2]["type"], "image_url");
    assert!(
        parts[1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert_eq!(messages[4]["role"], "assistant");
}

#[test]
fn chat_wire_tool_batch_with_single_image_aggregates_one_user_message() {
    // A batch of one image-bearing tool: tool text + one aggregated user.
    let request = ChatRequest::from_internal(
        "vision-model",
        None,
        false,
        false,
        &[
            Message::Tool {
                call_id: "c1".into(),
                name: "read_image".into(),
                content: "[image read: a.png]".into(),
                images: vec![ImagePart {
                    hash: "missing-hash".into(),
                    mime: "image/png".into(),
                }],
                is_error: false,
                synthetic: false,
                audios: Vec::new(),
            },
            Message::Tool {
                call_id: "c2".into(),
                name: "bash".into(),
                content: "plain".into(),
                images: vec![],
                is_error: false,
                synthetic: false,
                audios: Vec::new(),
            },
        ],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let messages = value["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "tool");
    assert_eq!(messages[1]["role"], "tool");
    assert_eq!(messages[2]["role"], "user");
    // Missing store file degrades to a text placeholder part.
    let parts = messages[2]["content"].as_array().unwrap();
    assert_eq!(parts[1]["type"], "text");
    assert_eq!(parts[1]["text"], "[image missing: missing-hash]");
}

fn stored_test_image(store: &Path, bytes: &[u8]) -> ImagePart {
    ImagePart {
        hash: crate::agent::store_image_bytes(store, bytes).unwrap(),
        mime: "image/png".into(),
    }
}

#[test]
fn chat_wire_image_snapshot_skips_missing_store_files_in_wire_order() {
    let temp = tempfile::tempdir().unwrap();
    let a = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nA");
    let b = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nB");
    let c = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nC");
    // B is missing from the image store: its wire part is text, not an image.
    std::fs::remove_file(temp.path().join(&b.hash)).unwrap();

    let request = ChatRequest::from_internal(
        "vision-model",
        None,
        false,
        false,
        &[Message::User {
            content: "look".into(),
            images: vec![a.clone(), b.clone(), c.clone()],
            audios: Vec::new(),
            videos: Vec::new(),
        }],
        &[],
        Some(temp.path()),
    );
    assert_eq!(request.encoded_images, vec![a.clone(), c.clone()]);
    // 1 is the LAST image actually sent, so 2 is A.
    assert_eq!(request.encoded_images[request.encoded_images.len() - 2], a);
    // The payload itself is unchanged: bookkeeping is never serialized.
    assert!(
        serde_json::to_value(&request)
            .unwrap()
            .get("encoded_images")
            .is_none()
    );
    // B recovering later cannot retroactively join this request's snapshot.
    std::fs::write(temp.path().join(&b.hash), b"\x89PNG\r\n\x1a\nB").unwrap();
    assert_eq!(request.encoded_images, vec![a.clone(), c.clone()]);

    // Image-bearing tool results are aggregated into one temporary user
    // message; the recorded snapshot follows that wire order and still skips
    // the missing B.
    std::fs::remove_file(temp.path().join(&b.hash)).unwrap();
    let tool = |call_id: &str, images: Vec<ImagePart>| Message::Tool {
        call_id: call_id.into(),
        name: "read_image".into(),
        content: format!("[image read: {call_id}.png]"),
        images,
        is_error: false,
        synthetic: false,
        audios: Vec::new(),
    };
    let request = ChatRequest::from_internal(
        "vision-model",
        None,
        false,
        false,
        &[
            tool("c1", vec![a.clone()]),
            tool("c2", vec![b.clone()]),
            tool("c3", vec![c.clone()]),
        ],
        &[],
        Some(temp.path()),
    );
    assert_eq!(request.encoded_images, vec![a.clone(), c.clone()]);
    let value = serde_json::to_value(&request).unwrap();
    // Three role:tool text messages, then ONE aggregated temporary user.
    let parts = value["messages"][3]["content"].as_array().unwrap();
    assert_eq!(parts[1]["type"], "image_url");
    assert_eq!(parts[2]["type"], "text");
    assert_eq!(parts[2]["text"], format!("[image missing: {}]", b.hash));
    assert_eq!(parts[3]["type"], "image_url");
}

#[tokio::test]
async fn chat_complete_image_snapshot_records_wire_images_and_configured_model_forwards() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;
        let parts = request["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[2]["type"], "text");
        assert_eq!(parts[3]["type"], "image_url");
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"content":"ok"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ],
        )
        .await;
    });
    let temp = tempfile::tempdir().unwrap();
    let a = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nA");
    let b = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nB");
    let c = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nC");
    std::fs::remove_file(temp.path().join(&b.hash)).unwrap();
    let messages = [Message::User {
        content: "look".into(),
        images: vec![a.clone(), b, c.clone()],
        audios: Vec::new(),
        videos: Vec::new(),
    }];
    let model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "vision-model".into(),
        None,
        true,
        Duration::from_secs(1),
    )
    .unwrap()
    .with_image_store(temp.path().to_path_buf());
    let mut configured = ConfiguredModel::chat(model);
    let (message, _) = configured.complete(&messages, &[], None).await.unwrap();
    assert_eq!(message.content.as_deref(), Some("ok"));
    assert_eq!(configured.wire_request_images(&messages), vec![a, c]);
}

#[test]
fn vision_gate_rejects_images_on_non_vision_models() {
    let error = crate::agent::ensure_vision_supported(
        "deepseek-v3",
        false,
        &[Message::User {
            content: "hi".into(),
            images: vec![ImagePart {
                hash: "x".into(),
                mime: "image/png".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        }],
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("deepseek-v3 does not support image input"));

    // No images: passes even without vision. Images: passes with vision.
    crate::agent::ensure_vision_supported(
        "deepseek-v3",
        false,
        &[Message::User {
            content: "hi".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        }],
    )
    .unwrap();
    crate::agent::ensure_vision_supported(
        "kimi-k3",
        true,
        &[Message::User {
            content: "hi".into(),
            images: vec![ImagePart {
                hash: "x".into(),
                mime: "image/png".into(),
            }],
            audios: Vec::new(),
            videos: Vec::new(),
        }],
    )
    .unwrap();
}

#[tokio::test]
async fn complete_rejects_images_before_any_request_on_non_vision_models() {
    // Nothing listens on this address; the vision gate must fire first.
    let mut model = OpenAiModel::with_timeout(
        "http://127.0.0.1:1".into(),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_millis(50),
    )
    .unwrap();
    let error = model
        .complete(
            &[Message::User {
                content: "hi".into(),
                images: vec![ImagePart {
                    hash: "x".into(),
                    mime: "image/png".into(),
                }],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("does not support image input"));
}

#[tokio::test]
async fn chat_wire_sends_image_url_parts_over_http() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let bytes = b"\x89PNG\r\n\x1a\nfake-http";
    let hash = crate::agent::store_image_bytes(temp.path(), bytes).unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;
        let parts = request["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(
            parts[1]["image_url"]["url"].as_str().unwrap(),
            format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )
        );
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"content":"seen it"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ],
        )
        .await;
    });
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        true,
        Duration::from_secs(1),
    )
    .unwrap()
    .with_image_store(temp.path().to_path_buf());
    let (message, _) = model
        .complete(
            &[Message::User {
                content: "what is this?".into(),
                images: vec![ImagePart {
                    hash,
                    mime: "image/png".into(),
                }],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("seen it"));
}

#[tokio::test]
async fn config_profile_without_vision_accepts_image_input_end_to_end() {
    use crate::session_factory::SessionFactory;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("image-store");
    let bytes = b"\x89PNG\r\n\x1a\nprofile-default";
    let hash = crate::agent::store_image_bytes(&store, bytes).unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;
        let parts = request["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[1]["type"], "image_url");
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"content":"seen it"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ],
        )
        .await;
    });
    // The profile omits `vision`: the default is vision-capable, so the
    // resolved model passes the gate and the image reaches the wire.
    let config: crate::config::Config = toml::from_str(&format!(
        r#"
[providers.p]
base_url = "http://{address}"

[models."p/m"]
model = "m"
"#
    ))
    .unwrap();
    let factory = SessionFactory::test_factory_with_config(temp.path().to_path_buf(), Some(config));
    let (configured, _) = factory.resolve_profile("p/m", None).unwrap();
    let ConfiguredModelKind::Chat(model) = configured.kind else {
        panic!("expected Chat model");
    };
    let mut model = model.with_image_store(store);
    let (message, _) = model
        .complete(
            &[Message::User {
                content: "what is this?".into(),
                images: vec![ImagePart {
                    hash,
                    mime: "image/png".into(),
                }],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("seen it"));
}

#[tokio::test]
async fn chat_complete_with_prefix_keeps_original_system_message_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let body = read_request(&mut stream).await;
        reply_sse(
            &mut stream,
            &[
                json!({"choices":[{"delta":{"content":"ok"},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ],
        )
        .await;
        body
    });
    let model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "".into(),
        "test".into(),
        None,
        false,
        Duration::from_secs(1),
    )
    .unwrap();
    let mut configured = ConfiguredModel::chat(model);
    let messages = [
        Message::System {
            content: "STATIC PREFIX".into(),
        },
        Message::System {
            content: "[session goal]\ngoal text".into(),
        },
        Message::User {
            content: "hello".into(),
            images: vec![],
            audios: Vec::new(),
            videos: Vec::new(),
        },
    ];
    let (message, _) = Model::complete_with_prefix(&mut configured, &messages, &[], true, None)
        .await
        .unwrap();
    let body = server.await.unwrap();
    let expected = serde_json::to_value(ChatRequest::from_internal(
        "test",
        None,
        false,
        false,
        &messages,
        &[],
        None,
    ))
    .unwrap();
    assert_eq!(body, expected);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][0]["content"], "STATIC PREFIX");
    assert_eq!(body["messages"][1]["role"], "system");
    assert_eq!(body["messages"][1]["content"], "[session goal]\ngoal text");
    assert!(
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message["role"] != "developer")
    );
    assert_eq!(message.content.as_deref(), Some("ok"));
}

// ---- Audio input on the Chat Completions wire (never supported) ----

fn audio_part_for_gate() -> crate::agent::AudioPart {
    crate::agent::AudioPart {
        hash: "a".repeat(64),
        mime: "audio/wav".into(),
        format: Some("audio/wav".into()),
    }
}

#[test]
fn audio_gate_rejects_audio_on_wire_without_audio_support() {
    let with_audio = [Message::User {
        content: "listen".into(),
        images: vec![],
        audios: vec![audio_part_for_gate()],
        videos: Vec::new(),
    }];
    let error =
        crate::agent::ensure_audio_supported("deepseek-v3", false, &with_audio).unwrap_err();
    assert!(format!("{error:#}").contains("deepseek-v3 does not support audio input"));
    crate::agent::ensure_audio_supported("responses-model", true, &with_audio).unwrap();
    let text_only = [Message::User {
        content: "hi".into(),
        images: vec![],
        audios: vec![],
        videos: Vec::new(),
    }];
    crate::agent::ensure_audio_supported("deepseek-v3", false, &text_only).unwrap();
}

#[tokio::test]
async fn complete_rejects_user_audio_before_any_request_on_the_chat_wire() {
    // A bound listener proves the audio gate fires BEFORE any provider
    // request: exactly one error, zero connections.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_millis(50),
    )
    .unwrap();
    assert!(!model.supports_audio());
    let error = model
        .complete(
            &[Message::User {
                content: "listen".into(),
                images: vec![],
                audios: vec![audio_part_for_gate()],
                videos: Vec::new(),
            }],
            &[],
            None,
        )
        .await
        .unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("does not support audio input"), "{text}");
    assert!(
        tokio::time::timeout(Duration::from_millis(150), listener.accept())
            .await
            .is_err(),
        "the chat wire must not send a provider request carrying user audio"
    );
}

#[test]
fn audio_gate_rejects_tool_audio_and_keeps_user_audio_strict() {
    let tool_audio = [Message::Tool {
        call_id: "call-audio".into(),
        name: "read_audio".into(),
        content: "[audio read]".into(),
        images: vec![],
        audios: vec![audio_part_for_gate()],
        is_error: false,
        synthetic: false,
    }];
    let error = crate::agent::ensure_audio_supported("chat-model", false, &tool_audio).unwrap_err();
    assert!(format!("{error:#}").contains("chat-model does not support audio input"));
    crate::agent::ensure_audio_supported("responses-model", true, &tool_audio).unwrap();
    let user_audio = [Message::User {
        content: "listen".into(),
        images: vec![],
        audios: vec![audio_part_for_gate()],
        videos: vec![],
    }];
    let error = crate::agent::ensure_audio_supported("chat-model", false, &user_audio).unwrap_err();
    assert!(format!("{error:#}").contains("chat-model does not support audio input"));
}

#[tokio::test]
async fn complete_rejects_tool_audio_before_any_request_on_the_chat_wire() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut model = OpenAiModel::with_timeout(
        format!("http://{address}/v1"),
        "test-key".into(),
        "test-model".into(),
        None,
        false,
        Duration::from_millis(50),
    )
    .unwrap();
    assert!(!model.supports_audio());
    let error = model
        .complete(
            &[Message::Tool {
                call_id: "call-audio".into(),
                name: "read_audio".into(),
                content: "[audio read]".into(),
                images: vec![],
                audios: vec![audio_part_for_gate()],
                is_error: false,
                synthetic: false,
            }],
            &[],
            None,
        )
        .await
        .unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("does not support audio input"), "{text}");
    assert!(
        tokio::time::timeout(Duration::from_millis(150), listener.accept())
            .await
            .is_err(),
        "the chat wire must not send a provider request carrying tool audio"
    );
}
