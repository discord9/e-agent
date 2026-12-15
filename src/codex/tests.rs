use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn responses_wire_flattens_system_tools_and_tool_results() {
    let request = ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        ResponsesWire::ChatGpt,
        &[
            Message::System {
                content: "first".into(),
            },
            Message::System {
                content: "second".into(),
            },
            Message::User {
                content: "hello".into(),
                images: vec![],
            },
            Message::Assistant(AssistantMessage {
                content: Some("working".into()),
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
                reasoning: Some("never replayed".into()),
            }),
            Message::Tool {
                call_id: "call-1".into(),
                name: "bash".into(),
                content: "failed".into(),
                is_error: true,
                synthetic: false,
                images: vec![],
            },
        ],
        &[ToolSpec {
            name: "bash".into(),
            description: "run".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "workspace": {"type": "string"},
                    "task": {"type": "string"},
                }
            }),
        }],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["instructions"], "first\n\nsecond");
    assert_eq!(value["input"][0]["content"][0]["type"], "input_text");
    assert_eq!(value["input"][2]["type"], "function_call");
    assert_eq!(value["input"][3]["output"], "ERROR: failed");
    // Default (subscription) compatibility: replayed assistant text keeps
    // the output_text array form. Only the API-key wire uses the plain-string
    // easy input message (see api_key_responses_replays_assistant_text_...).
    assert_eq!(value["input"][1]["content"][0]["type"], "output_text");
    assert_eq!(value["input"][1]["content"][0]["text"], "working");
    assert_eq!(value["tools"][0]["name"], "bash");
    assert!(value["tools"][0].get("function").is_none());
    // parameters.properties must keep input key order (workspace first) on the wire.
    let keys = value["tools"][0]["parameters"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    assert_eq!(keys, ["workspace", "task"]);
    assert_eq!(value["reasoning"]["effort"], "high");
    assert_eq!(value["reasoning"]["summary"], "auto");
    assert_eq!(value["include"], json!([]));
}

#[test]
fn responses_wire_emits_input_image_parts_for_attached_images() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = b"\x89PNG\r\n\x1a\nfake-png";
    let hash = crate::agent::store_image_bytes(temp.path(), bytes).unwrap();
    let request = ResponsesRequest::from_internal(
        "codex",
        None,
        ResponsesWire::ChatGpt,
        &[Message::User {
            content: "what is this?".into(),
            images: vec![crate::agent::ImagePart {
                hash: hash.clone(),
                mime: "image/png".into(),
            }],
        }],
        &[],
        Some(temp.path()),
    );
    let value = serde_json::to_value(request).unwrap();
    let parts = value["input"][0]["content"].as_array().unwrap();
    assert_eq!(parts[0]["type"], "input_text");
    assert_eq!(parts[0]["text"], "what is this?");
    // Codex wire: image_url is a BARE STRING, not an object.
    assert_eq!(parts[1]["type"], "input_image");
    let url = parts[1]["image_url"].as_str().unwrap();
    assert_eq!(
        url,
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        )
    );
}

#[test]
fn responses_wire_degrades_missing_image_to_text_placeholder() {
    let request = ResponsesRequest::from_internal(
        "codex",
        None,
        ResponsesWire::ChatGpt,
        &[Message::User {
            content: "hi".into(),
            images: vec![crate::agent::ImagePart {
                hash: "missing-hash".into(),
                mime: "image/png".into(),
            }],
        }],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let parts = value["input"][0]["content"].as_array().unwrap();
    assert_eq!(parts[1]["type"], "input_text");
    assert_eq!(parts[1]["text"], "[image missing: missing-hash]");
}

#[test]
fn responses_wire_encodes_image_bearing_tool_output_as_output_array() {
    // An image-bearing Tool result is encoded natively: function_call_output
    // with `output` as an ARRAY of input_text + input_image parts (scalar
    // string for plain text results, see
    // responses_wire_flattens_system_tools_and_tool_results).
    let temp = tempfile::tempdir().unwrap();
    let bytes = b"\x89PNG\r\n\x1a\nfake";
    let hash = crate::agent::store_image_bytes(temp.path(), bytes).unwrap();
    let request = ResponsesRequest::from_internal(
        "codex",
        None,
        ResponsesWire::ChatGpt,
        &[
            Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "read_image".into(),
                    arguments: r#"{"path":"a.png"}"#.into(),
                }],
                reasoning: None,
            }),
            Message::Tool {
                call_id: "call-1".into(),
                name: "read_image".into(),
                content: "[image read: a.png] (hash x, image/png, 4 bytes)".into(),
                images: vec![crate::agent::ImagePart {
                    hash,
                    mime: "image/png".into(),
                }],
                is_error: false,
                synthetic: false,
            },
        ],
        &[],
        Some(temp.path()),
    );
    let value = serde_json::to_value(request).unwrap();
    // content: None => the assistant contributes only the function_call
    // item, so the function_call_output lands at input[1].
    let output = &value["input"][1]["output"];
    assert!(output.is_array(), "image-bearing output must be an array");
    assert_eq!(output[0]["type"], "input_text");
    assert_eq!(
        output[0]["text"],
        "[image read: a.png] (hash x, image/png, 4 bytes)"
    );
    assert_eq!(output[1]["type"], "input_image");
    // Codex wire: image_url is a BARE STRING, not an object.
    assert_eq!(
        output[1]["image_url"].as_str().unwrap(),
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        )
    );
}

#[test]
fn responses_wire_degrades_missing_tool_image_to_text_part() {
    // A missing store file on an image-bearing tool degrades to an
    // input_text placeholder part inside the output array.
    let request = ResponsesRequest::from_internal(
        "codex",
        None,
        ResponsesWire::ChatGpt,
        &[
            Message::Assistant(AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "read_image".into(),
                    arguments: r#"{"path":"a.png"}"#.into(),
                }],
                reasoning: None,
            }),
            Message::Tool {
                call_id: "call-1".into(),
                name: "read_image".into(),
                content: "[image read: a.png]".into(),
                images: vec![crate::agent::ImagePart {
                    hash: "gone-hash".into(),
                    mime: "image/png".into(),
                }],
                is_error: false,
                synthetic: false,
            },
        ],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    let output = &value["input"][1]["output"];
    assert!(output.is_array());
    assert_eq!(output[0]["type"], "input_text");
    assert_eq!(output[1]["type"], "input_text");
    assert_eq!(output[1]["text"], "[image missing: gone-hash]");
}

fn stored_test_image(store: &Path, bytes: &[u8]) -> crate::agent::ImagePart {
    crate::agent::ImagePart {
        hash: crate::agent::store_image_bytes(store, bytes).unwrap(),
        mime: "image/png".into(),
    }
}

#[test]
fn responses_wire_image_snapshot_skips_missing_store_files_in_wire_order() {
    let temp = tempfile::tempdir().unwrap();
    let a = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nA");
    let b = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nB");
    let c = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nC");
    // B is missing from the image store: its wire part is text, not an image.
    std::fs::remove_file(temp.path().join(&b.hash)).unwrap();

    let request = ResponsesRequest::from_internal(
        "codex",
        None,
        ResponsesWire::ChatGpt,
        &[Message::User {
            content: "look".into(),
            images: vec![a.clone(), b.clone(), c.clone()],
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

    // Tool images are encoded natively inside function_call_output; only the
    // images actually encoded are recorded, in tool-batch order.
    std::fs::remove_file(temp.path().join(&b.hash)).unwrap();
    let tool = |call_id: &str, images: Vec<crate::agent::ImagePart>| Message::Tool {
        call_id: call_id.into(),
        name: "read_image".into(),
        content: format!("[image read: {call_id}.png]"),
        images,
        is_error: false,
        synthetic: false,
    };
    let request = ResponsesRequest::from_internal(
        "codex",
        None,
        ResponsesWire::ChatGpt,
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
    // Each tool result is its own function_call_output; B's output degrades
    // to a text placeholder while A and C encode images.
    let input = value["input"].as_array().unwrap();
    assert_eq!(input[0]["output"][1]["type"], "input_image");
    assert_eq!(input[1]["output"][1]["type"], "input_text");
    assert_eq!(
        input[1]["output"][1]["text"],
        format!("[image missing: {}]", b.hash)
    );
    assert_eq!(input[2]["output"][1]["type"], "input_image");
}

#[tokio::test]
async fn responses_complete_image_snapshot_records_wire_images_and_configured_model_forwards() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_request_head(&mut stream).await;
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    SSE_COMPLETED.len(),
                    SSE_COMPLETED
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let a = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nA");
    let b = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nB");
    let c = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nC");
    std::fs::remove_file(temp.path().join(&b.hash)).unwrap();
    let messages = [Message::User {
        content: "look".into(),
        images: vec![a.clone(), b, c.clone()],
    }];
    let model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    )
    .with_vision(true)
    .with_image_store(temp.path().to_path_buf());
    let mut configured = crate::model::ConfiguredModel::codex(model);
    configured.complete(&messages, &[], None).await.unwrap();
    assert_eq!(configured.wire_request_images(&messages), vec![a, c]);
}

#[test]
fn usage_requires_completed_usage_fields() {
    // The response payload carries the nested `usage` object; optional
    // enrichment fields are parsed when present.
    assert_eq!(
        response_usage(
            &json!({"usage": {"input_tokens": 3, "output_tokens": 4}}),
            ResponsesWire::ChatGpt,
        )
        .unwrap()
        .unwrap(),
        Usage {
            input_tokens: 3,
            output_tokens: 4,
            ..Default::default()
        }
    );
    // Incomplete usage (missing output_tokens) is an error…
    assert!(
        response_usage(
            &json!({"usage": {"input_tokens": 3}}),
            ResponsesWire::ChatGpt,
        )
        .is_err()
    );
    // …and a response with NO usage object yields Ok(None) (not an error).
    assert_eq!(
        response_usage(&json!({"input_tokens": 3}), ResponsesWire::ChatGpt,).unwrap(),
        None
    );
    // Enrichment fields are threaded through when present.
    assert_eq!(
        response_usage(
            &json!({"finish_reason": "stop", "usage": {
                "input_tokens": 100,
                "output_tokens": 50,
                "input_tokens_details": {"cached_tokens": 30},
                "output_tokens_details": {"reasoning_tokens": 20}
            }}),
            ResponsesWire::ChatGpt,
        )
        .unwrap()
        .unwrap(),
        Usage {
            input_tokens: 100,
            output_tokens: 50,
            cache_hit_tokens: Some(30),
            cache_miss_tokens: Some(70),
            reasoning_tokens: Some(20),
            finish_reason: Some("stop".into()),
        }
    );
}

#[tokio::test]
async fn local_sse_emits_text_reasoning_function_call_and_usage() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let count = stream.read(&mut request).await.unwrap();
        let request = String::from_utf8_lossy(&request[..count]).to_ascii_lowercase();
        assert!(request.contains("chatgpt-account-id: account"));
        assert!(request.contains("user-agent: codex_cli_rs/"));
        assert!(request.contains("originator: codex_cli_rs"));
        let body = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
            "data: {\"type\":\"response.reasoning_summary_part.added\",\"summary_index\":0}\n\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"**Planning**\"}\n\n",
            "data: {\"type\":\"response.reasoning_summary_part.added\",\"summary_index\":1}\n\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"**Working**\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"bash\",\"arguments\":\"{}\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":4}}}\n\n"
        );
        stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await.unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    );
    let mut deltas = Vec::new();
    let (message, usage) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
            }],
            &[],
            Some(&mut |kind, text| deltas.push((kind, text.to_owned()))),
        )
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("hi"));
    assert_eq!(
        message.reasoning.as_deref(),
        Some("**Planning**\n\n**Working**")
    );
    assert_eq!(message.tool_calls[0].id, "c1");
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 3,
            output_tokens: 4,
            ..Default::default()
        })
    );
    assert_eq!(
        deltas,
        [
            (ModelDeltaKind::Content, "hi".into()),
            (ModelDeltaKind::Reasoning, "**Planning**".into()),
            (ModelDeltaKind::Reasoning, "\n\n".into()),
            (ModelDeltaKind::Reasoning, "**Working**".into()),
        ]
    );
}

async fn sse_failure(body: String) -> anyhow::Error {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let _ = stream.read(&mut request).await.unwrap();
        stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await.unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    );
    model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
            }],
            &[],
            None,
        )
        .await
        .unwrap_err()
}

#[tokio::test]
async fn sse_reports_failed_incomplete_and_explicit_error_events() {
    let failed = sse_failure(
        "data: {\"type\":\"response.failed\",\"error\":{\"message\":\"failed reason\"}}\n\n".into(),
    )
    .await;
    assert!(format!("{failed:#}").contains("failed reason"));
    let incomplete = sse_failure("data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n".into()).await;
    assert!(format!("{incomplete:#}").contains("max_output_tokens"));
    let explicit =
        sse_failure("data: {\"type\":\"error\",\"message\":\"explicit reason\"}\n\n".into()).await;
    assert!(format!("{explicit:#}").contains("explicit reason"));
    let response_error = sse_failure(
        "data: {\"type\":\"response.error\",\"error\":{\"message\":\"response reason\"}}\n\n"
            .into(),
    )
    .await;
    assert!(format!("{response_error:#}").contains("response reason"));
}

#[tokio::test]
async fn sse_requires_completed_before_done_or_eof() {
    for body in [
        "data: [DONE]\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
    ] {
        let error = sse_failure(body.into()).await;
        assert!(format!("{error:#}").contains("before response.completed"));
    }
}

#[tokio::test]
async fn backend_401_refreshes_once_persists_rotation_and_retries_once() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let token_endpoint = format!("http://{}/token", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let count = first.read(&mut request).await.unwrap();
        assert!(
            String::from_utf8_lossy(&request[..count])
                .to_ascii_lowercase()
                .contains("authorization: bearer access")
        );
        first
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let (mut token, _) = listener.accept().await.unwrap();
        let count = token.read(&mut request).await.unwrap();
        assert!(String::from_utf8_lossy(&request[..count]).contains("refresh"));
        let refresh = r#"{"access_token":"rotated-access","refresh_token":"rotated-refresh"}"#;
        token.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", refresh.len(), refresh).as_bytes()).await.unwrap();
        let (mut second, _) = listener.accept().await.unwrap();
        let count = second.read(&mut request).await.unwrap();
        assert!(
            String::from_utf8_lossy(&request[..count])
                .to_ascii_lowercase()
                .contains("authorization: bearer rotated-access")
        );
        let done = "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n";
        second.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", done.len(), done).as_bytes()).await.unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("auth.json");
    let auth =
        crate::codex_auth::CodexAuth::test_auth(path.clone()).with_token_endpoint(token_endpoint);
    let mut model = CodexModel::with_endpoint(auth.clone(), endpoint);
    let (_, usage) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    server.await.unwrap();
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 1,
            output_tokens: 2,
            ..Default::default()
        })
    );
    assert_eq!(
        auth.current_access_token_and_account().await.unwrap().0,
        "rotated-access"
    );
    assert!(
        std::fs::read_to_string(path)
            .unwrap()
            .contains("rotated-refresh")
    );
}

#[test]
fn retry_backoff_doubles_exponentially_within_a_63s_window() {
    // Production schedule (base 500ms, 8 attempts): the sleeps before attempts
    // 2..=8 are 0.5/1/2/4/8/16/32s — a ~63.5s recovery window for jittery
    // peak-hour networks (codex flakiness).
    let sleeps: Vec<u64> = (1..CONNECT_RETRY_ATTEMPTS)
        .map(|attempt| retry_backoff_ms(500, attempt))
        .collect();
    assert_eq!(sleeps, [500, 1000, 2000, 4000, 8000, 16000, 32000]);
    let total: u64 = sleeps.iter().sum();
    assert!(
        total >= 60_000,
        "backoff window must be >= 60s, got {total}ms"
    );
    // Doubling invariant holds for any base.
    for attempt in 2..CONNECT_RETRY_ATTEMPTS {
        assert_eq!(
            retry_backoff_ms(500, attempt),
            2 * retry_backoff_ms(500, attempt - 1)
        );
    }
}

#[tokio::test]
async fn transient_connect_errors_are_retried_then_fail_with_context() {
    // A port with no listener: every attempt fails with ECONNREFUSED, which
    // reqwest reports as an is_connect() error (same family as the
    // "tls handshake eof" users hit). The loop must exhaust all 8 attempts
    // before the context-wrapped error surfaces.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        format!("http://{addr}/responses"),
    );
    let started = std::time::Instant::now();
    let error = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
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
    assert!(text.contains("ChatGPT Responses request failed"), "{text}");
}

#[tokio::test]
async fn transient_connect_error_retries_and_recovers() {
    // Bind a listener to learn a free port, then drop it: the model's first
    // send attempt hits ECONNREFUSED (is_connect()). The mock server rebinds
    // that port shortly after, so the retry lands on a live server.
    let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = first.local_addr().unwrap();
    drop(first);
    let endpoint = format!("http://{addr}/responses");
    let server = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let count = stream.read(&mut request).await.unwrap();
        assert!(
            String::from_utf8_lossy(&request[..count])
                .to_ascii_lowercase()
                .contains("authorization: bearer access")
        );
        let done = "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n";
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    done.len(),
                    done
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    );
    let (message, usage) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    server.await.unwrap();
    assert_eq!(message.content, None);
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 1,
            output_tokens: 2,
            ..Default::default()
        })
    );
}

#[tokio::test]
async fn image_rejection_is_typed_and_bypasses_the_retryable_403_path() {
    // The codex wire shares the typed rejection: a 403 naming images with
    // image references submitted is classified after exactly one request
    // (403 is otherwise retried), carrying the full diagnostic.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let body = r#"{"error":{"message":"image input is not supported"}}"#;
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_attempts = attempts.clone();
    tokio::spawn(async move {
        for _ in 0..HTTP_RETRY_ATTEMPTS {
            let Ok(Ok((mut stream, _))) =
                tokio::time::timeout(std::time::Duration::from_millis(150), listener.accept())
                    .await
            else {
                break;
            };
            server_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
    });
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    )
    .with_vision(true);
    let error = model
        .complete(
            &[Message::User {
                content: "what is this?".into(),
                images: vec![crate::agent::ImagePart {
                    hash: "hash-a".into(),
                    mime: "image/png".into(),
                }],
            }],
            &[],
            None,
        )
        .await
        .unwrap_err();
    let rejection = crate::model::image_rejection(&error).expect("typed image rejection");
    assert_eq!(rejection.status, reqwest::StatusCode::FORBIDDEN);
    assert_eq!(rejection.diagnostic, body);
    assert_eq!(rejection.hashes, vec!["hash-a".to_string()]);
    assert!(format!("{error:#}").contains(body));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn http_5xx_is_retried_then_succeeds() {
    // Two 503s (server overloaded), then a completed stream: the codex wire
    // retries transient HTTP errors (same whole-request loop as the chat
    // wire) and recovers on the third attempt.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        }
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let _ = stream.read(&mut request).await.unwrap();
        let done = "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n";
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    done.len(),
                    done
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    );
    let (message, usage) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    server.await.unwrap();
    assert_eq!(message.content, None);
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 1,
            output_tokens: 2,
            ..Default::default()
        })
    );
}

#[tokio::test]
async fn http_5xx_is_retried_then_fails_with_status() {
    // 503 on every attempt: after HTTP_RETRY_ATTEMPTS the error surfaces with
    // the status code, having run the full backoff schedule.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for _ in 0..HTTP_RETRY_ATTEMPTS {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        }
    });
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    );
    let started = std::time::Instant::now();
    let error = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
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
    server.await.unwrap();
}

#[tokio::test]
async fn stream_decode_error_is_retried_then_succeeds() {
    // First response delivers a data frame that is not valid JSON: the stream
    // dies mid-flight with "cannot decode ChatGPT Responses event", and the
    // whole idempotent request is retried, landing on a healthy stream.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let _ = stream.read(&mut request).await.unwrap();
        let bad = b"data: {not-json}\n\n";
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bad.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        stream.write_all(bad).await.unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let _ = stream.read(&mut request).await.unwrap();
        let done = "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n";
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    done.len(),
                    done
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    );
    let (message, usage) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    server.await.unwrap();
    assert_eq!(message.content, None);
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 1,
            output_tokens: 2,
            ..Default::default()
        })
    );
}

#[tokio::test]
async fn responses_request_hot_reloads_disk_login_headers() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for (access, account) in [("access", "account"), ("new-access", "new-account")] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let count = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..count]).to_ascii_lowercase();
            assert!(request.contains(&format!("authorization: bearer {access}")));
            assert!(request.contains(&format!("chatgpt-account-id: {account}")));
            let body = "data: {\"type\":\"response.completed\",\"response\":{}}\n\n";
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await.unwrap();
        }
    });
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("auth.json");
    let auth = crate::codex_auth::CodexAuth::test_auth(path.clone());
    let mut model = CodexModel::with_endpoint(auth, endpoint);
    let messages = [Message::User {
        content: "hello".into(),
        images: vec![],
    }];
    model.complete(&messages, &[], None).await.unwrap();
    std::fs::write(
        &path,
        format!(
            r#"{{"tokens":{{"id_token":"new-id","access_token":"new-access","refresh_token":"new-refresh","account_id":"new-account"}},"last_refresh":"{}"}}"#,
            chrono::Utc::now().to_rfc3339(),
        ),
    )
    .unwrap();
    model.complete(&messages, &[], None).await.unwrap();
    server.await.unwrap();
}

/// Read a mock server's request head (through the blank line) and return it
/// lowercased, so header tests do not depend on body framing.
async fn read_request_head(stream: &mut tokio::net::TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let count = stream.read(&mut chunk).await.unwrap();
        assert!(count > 0, "client closed before sending request headers");
        buffer.extend_from_slice(&chunk[..count]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            return String::from_utf8_lossy(&buffer).to_ascii_lowercase();
        }
    }
}

const SSE_COMPLETED: &str = "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n";

#[test]
fn api_key_responses_replays_assistant_text_as_a_plain_string() {
    // The public Responses API accepts an "easy" input message with a plain
    // string content, so replay must not depend on output-item id/status
    // fields; only `reasoning.effort` is sent, and persisted reasoning stays
    // display-only with store=false.
    let request = ResponsesRequest::from_internal(
        "gpt-5",
        Some("high"),
        ResponsesWire::ApiKey,
        &[Message::Assistant(AssistantMessage {
            content: Some("done".into()),
            tool_calls: vec![ToolCall {
                id: "call-1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
            reasoning: Some("never replayed".into()),
        })],
        &[],
        None,
    );
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["input"][0]["type"], "message");
    assert_eq!(value["input"][0]["role"], "assistant");
    assert_eq!(value["input"][0]["content"], "done");
    assert_eq!(value["input"][1]["type"], "function_call");
    assert_eq!(value["input"][1]["call_id"], "call-1");
    assert_eq!(value["reasoning"], json!({"effort": "high"}));
    assert_eq!(value["store"], false);
    assert!(!value.to_string().contains("never replayed"));
}

#[tokio::test]
async fn api_key_responses_posts_to_base_url_responses_with_plain_bearer() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    // A trailing slash on the provider root must not produce `//responses`.
    let base_url = format!("http://{}/v1/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let head = read_request_head(&mut stream).await;
        assert!(head.starts_with("post /v1/responses http/1.1"), "{head}");
        assert!(head.contains("authorization: bearer sk-test"), "{head}");
        assert!(head.contains("accept: text/event-stream"), "{head}");
        // No Codex-subscription header may leak onto an API-key request.
        assert!(!head.contains("chatgpt-account-id"), "{head}");
        assert!(!head.contains("originator"), "{head}");
        assert!(!head.contains("user-agent: codex_cli_rs"), "{head}");
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    SSE_COMPLETED.len(),
                    SSE_COMPLETED
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let mut model = CodexModel::with_api_key_endpoint(&base_url, "sk-test");
    let (message, usage) = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    server.await.unwrap();
    assert_eq!(message.content, None);
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 1,
            output_tokens: 2,
            ..Default::default()
        })
    );
}

#[tokio::test]
async fn api_key_responses_omits_authorization_for_an_empty_key() {
    // A keyless local Responses endpoint (vLLM/Ollama shim) behaves like the
    // chat wire: no Authorization header at all.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let head = read_request_head(&mut stream).await;
        assert!(head.starts_with("post /responses http/1.1"), "{head}");
        assert!(!head.contains("authorization:"), "{head}");
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    SSE_COMPLETED.len(),
                    SSE_COMPLETED
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let mut model = CodexModel::with_api_key_endpoint(&base_url, "");
    model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
            }],
            &[],
            None,
        )
        .await
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn api_key_responses_401_names_the_key_without_refresh_or_subscription() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let body = r#"{"error":{"message":"Incorrect API key provided"}}"#;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_request_head(&mut stream).await;
        stream
            .write_all(
                format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        // No OAuth refresh and no retry: the rejected request is the only one.
        assert!(
            tokio::time::timeout(Duration::from_millis(250), listener.accept())
                .await
                .is_err(),
            "an API-key 401 must not trigger a second request"
        );
    });
    let mut model = CodexModel::with_api_key_endpoint(&base_url, "bad-key");
    let error = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
            }],
            &[],
            None,
        )
        .await
        .unwrap_err();
    server.await.unwrap();
    let text = format!("{error:#}");
    assert!(text.contains("API key"), "{text}");
    assert!(text.contains("HTTP 401"), "{text}");
    assert!(text.contains("Incorrect API key provided"), "{text}");
    assert!(!text.contains("ChatGPT"), "{text}");
    assert!(
        !text.to_ascii_lowercase().contains("subscription"),
        "{text}"
    );
    assert!(!text.contains("login"), "{text}");
}

#[tokio::test]
async fn api_key_responses_stream_errors_do_not_blame_the_subscription() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_request_head(&mut stream).await;
        let body = "data: {\"type\":\"error\",\"message\":\"model not found\"}\n\n";
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let mut model = CodexModel::with_api_key_endpoint(&base_url, "sk-test");
    let error = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
            }],
            &[],
            None,
        )
        .await
        .unwrap_err();
    server.await.unwrap();
    let text = format!("{error:#}");
    assert!(
        text.contains("Responses API error: model not found"),
        "{text}"
    );
    assert!(!text.contains("ChatGPT"), "{text}");
}

/// Read one full JSON POST request (headers through the body's Content-Length)
/// from a mock server socket.
async fn read_codex_search_request(
    stream: &mut tokio::net::TcpStream,
) -> (String, serde_json::Value) {
    let mut request = Vec::new();
    let mut buffer = [0u8; 2048];
    let header_end = loop {
        let count = stream.read(&mut buffer).await.unwrap();
        assert!(
            count > 0,
            "client closed before completing its request head"
        );
        request.extend_from_slice(&buffer[..count]);
        if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let head = String::from_utf8_lossy(&request[..header_end]).into_owned();
    let content_length = head
        .lines()
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();
            lower
                .strip_prefix("content-length:")
                .map(|value| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    while request.len() < header_end + content_length {
        let count = stream.read(&mut buffer).await.unwrap();
        assert!(count > 0, "client closed before sending its request body");
        request.extend_from_slice(&buffer[..count]);
    }
    let body = serde_json::from_slice(&request[header_end..header_end + content_length])
        .expect("request body must be JSON");
    (head, body)
}

fn codex_search_test_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .unwrap()
}

fn codex_search_sse(value: serde_json::Value) -> String {
    format!("data: {value}\n\n")
}

async fn codex_search_run(body: String) -> anyhow::Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_codex_search_request(&mut stream).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let auth = crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json"));
    let result = codex_web_search_with_endpoint(
        &codex_search_test_client(),
        Duration::from_secs(2),
        &endpoint,
        &auth,
        "gpt-6-luna",
        "exact query",
    )
    .await;
    server.await.unwrap();
    result
}

#[tokio::test]
async fn codex_search_request_is_standalone_with_fixed_headers_and_exact_payload() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, body) = read_codex_search_request(&mut stream).await;
        let item = json!({
            "type": "web_search_call",
            "id": "search-1",
            "status": "completed",
            "action": {
                "type": "search",
                "query": "rust \"ownership\" <exact>&?",
                "queries": ["rust \"ownership\" <exact>&?"],
                "sources": []
            },
            "results": [{"type": "text_result", "title": "Rust", "url": "https://doc.rust-lang.org/", "snippet": "Ownership rules."}]
        });
        let sse = codex_search_sse(json!({"type": "response.output_item.done", "item": item}))
            + &codex_search_sse(json!({"type": "response.completed", "response": {}}));
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        (head, body)
    });
    let temp = tempfile::tempdir().unwrap();
    let auth = crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json"));
    let query = "rust \"ownership\" <exact>&?";
    let output = codex_web_search_with_endpoint(
        &codex_search_test_client(),
        Duration::from_secs(2),
        &endpoint,
        &auth,
        "gpt-6-luna",
        query,
    )
    .await
    .unwrap();
    assert!(output.contains(&format!("query: {query}")), "{output}");
    let (head, body) = server.await.unwrap();
    let lower = head.to_ascii_lowercase();
    assert!(lower.starts_with("post /responses http/1.1"), "{head}");
    assert!(lower.contains("authorization: bearer access"), "{head}");
    assert!(lower.contains("chatgpt-account-id: account"), "{head}");
    assert!(lower.contains("originator: codex_cli_rs"), "{head}");
    assert!(
        lower.contains("user-agent: codex_cli_rs/0.0.0 (e-agent)"),
        "{head}"
    );
    assert!(lower.contains("accept: text/event-stream"), "{head}");
    assert_eq!(body["model"], "gpt-6-luna");
    assert_eq!(
        body["instructions"],
        "Use web_search with the user's exact query verbatim. Do not summarize or answer."
    );
    assert_eq!(
        body["input"],
        json!([{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": query}]
        }])
    );
    assert_eq!(
        body["tools"],
        json!([{"type": "web_search", "external_web_access": true}])
    );
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(
        body["include"],
        json!(["web_search_call.results", "web_search_call.action.sources"])
    );
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["parallel_tool_calls"], false);
    // The request is isolated: no history, project context or system message.
    let serialized = body.to_string();
    for forbidden in [
        "\"messages\"",
        "\"history\"",
        "\"project\"",
        "\"metadata\"",
        "\"conversation\"",
        "\"system\"",
        "\"developer\"",
        "\"reasoning\"",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "standalone request leaked {forbidden}: {serialized}"
        );
    }
}

#[tokio::test]
async fn codex_search_projects_multiple_searches_raw_fields_order_and_dedupes_same_id_snapshots() {
    let search_one = json!({
        "type": "web_search_call",
        "id": "search-1",
        "status": "completed",
        "action": {
            "type": "search",
            "query": "rust",
            "queries": ["rust", "rust borrow checker"],
            "sources": [{"type": "url", "url": "https://sources.example/ignored"}]
        },
        "results": [
            {"type": "text_result", "title": "<b>Rust</b> & ownership", "url": "https://doc.rust-lang.org/?a=1&b=2", "snippet": "**bold** <em>markup</em> ..."},
            {"type": "text_result", "title": "<b>Rust</b> & ownership", "url": "https://doc.rust-lang.org/?a=1&b=2", "snippet": "**bold** <em>markup</em> ..."},
            {"type": "text_result", "title": "Second hit", "url": "https://second.example/", "snippet": "snippet two"}
        ]
    });
    let search_two = json!({
        "type": "web_search_call",
        "id": "search-2",
        "status": "completed",
        "action": {"type": "search", "query": "borrow checker", "queries": ["borrow checker"], "sources": []},
        "results": [{"type": "text_result", "title": "Borrow", "url": "https://borrow.example/", "snippet": "References."}]
    });
    let body = [
        codex_search_sse(json!({"type": "response.reasoning_summary_text.delta", "delta": "hidden reasoning"})),
        codex_search_sse(json!({"type": "response.output_text.delta", "delta": "SECRET ANSWER"})),
        codex_search_sse(json!({"type": "response.output_item.done", "item": search_one})),
        // Same-id snapshot repeated verbatim: must update, not duplicate.
        codex_search_sse(json!({"type": "response.output_item.done", "item": search_one})),
        codex_search_sse(json!({"type": "response.output_item.done", "item": search_two})),
        // Terminal-only copy of the same item inside response.completed.
        codex_search_sse(json!({"type": "response.completed", "response": {"output": [
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "SECRET ANSWER"}]},
            search_one
        ]}})),
    ]
    .concat();
    let output = codex_search_run(body).await.unwrap();
    // Actual queries: query appears once with its queries, and s2 follows s1.
    assert_eq!(
        output.lines().filter(|line| *line == "query: rust").count(),
        1,
        "{output}"
    );
    assert_eq!(
        output
            .lines()
            .filter(|line| *line == "query: rust borrow checker")
            .count(),
        1,
        "{output}"
    );
    assert_eq!(
        output
            .lines()
            .filter(|line| *line == "query: borrow checker")
            .count(),
        1,
        "{output}"
    );
    let first_block_end = output.rfind("<em>markup</em>").unwrap();
    let second_search = output.find("query: borrow checker").unwrap();
    assert!(second_search > first_block_end, "{output}");
    // Duplicate results inside one search are preserved, but the repeated
    // same-id snapshots add no copies; field text keeps its markup verbatim.
    assert_eq!(
        output.matches("<b>Rust</b> & ownership").count(),
        2,
        "{output}"
    );
    assert_eq!(
        output.matches("**bold** <em>markup</em> ...").count(),
        2,
        "{output}"
    );
    assert!(
        output.contains("https://doc.rust-lang.org/?a=1&b=2"),
        "{output}"
    );
    assert!(output.contains("snippet two"), "{output}");
    assert!(
        output.find("<b>Rust</b> & ownership").unwrap() < output.find("Second hit").unwrap(),
        "{output}"
    );
    assert!(!output.contains("SECRET ANSWER"), "{output}");
    assert!(!output.contains("hidden reasoning"), "{output}");
    assert!(
        !output.contains("https://sources.example/ignored"),
        "{output}"
    );
    assert_eq!(output.matches("query: rust\n").count(), 1, "{output}");
}

#[tokio::test]
async fn codex_search_accepts_terminal_only_completed_output_and_url_only_sources() {
    // Terminal-only: no output_item.done event, only response.completed with
    // the output array.
    let terminal = codex_search_sse(json!({
        "type": "response.completed",
        "response": {
            "output": [{
                "type": "web_search_call",
                "id": "terminal-1",
                "status": "completed",
                "action": {
                    "type": "search",
                    "query": "terminal query",
                    "queries": ["terminal query"],
                    "sources": []
                },
                "results": [{
                    "type": "text_result",
                    "title": "Title",
                    "url": "https://terminal.example/",
                    "snippet": "snippet"
                }]
            }]
        }
    }));
    let output = codex_search_run(terminal).await.unwrap();
    assert_eq!(
        output,
        "query: terminal query\n\nTitle\nhttps://terminal.example/\nsnippet"
    );

    // Sources-only item: URLs are the only annotation kept from `sources`.
    let sources = [
        codex_search_sse(json!({
            "type": "response.output_item.done",
            "item": {
                "type": "web_search_call",
                "id": "sources-1",
                "status": "completed",
                "action": {
                    "type": "search",
                    "query": "",
                    "queries": ["sources query"],
                    "sources": [
                        {"type": "url", "url": "https://s1.example/a", "title": "SHOULD NOT SHOW"},
                        "https://s2.example/b"
                    ]
                },
                "results": []
            }
        })),
        codex_search_sse(json!({"type": "response.completed", "response": {"output": []}})),
    ]
    .concat();
    let output = codex_search_run(sources).await.unwrap();
    assert_eq!(
        output,
        "query: sources query\n\nsource: https://s1.example/a\n\nsource: https://s2.example/b"
    );
    assert!(!output.contains("SHOULD NOT SHOW"), "{output}");
}

#[tokio::test]
async fn codex_search_same_id_snapshots_keep_longer_results_and_never_drop_different_ones() {
    let result = |index: usize| {
        json!({
            "type": "text_result",
            "title": format!("Hit {index}"),
            "url": format!("https://hit{index}.example/"),
            "snippet": format!("snippet {index}"),
        })
    };
    let results = |indices: &[usize]| -> serde_json::Value {
        indices
            .iter()
            .copied()
            .map(|index| result(index))
            .collect::<Vec<_>>()
            .into()
    };
    let item = |id: &str, results: serde_json::Value| {
        json!({
            "type": "web_search_call",
            "id": id,
            "status": "completed",
            "action": {"type": "search", "query": "q", "queries": ["q"], "sources": []},
            "results": results
        })
    };
    let done = |item: &serde_json::Value| {
        codex_search_sse(json!({"type": "response.output_item.done", "item": item}))
    };
    let completed = |item: &serde_json::Value| {
        codex_search_sse(json!({
            "type": "response.completed",
            "response": {"output": [item]}
        }))
    };
    let expected = |indices: &[usize]| {
        let mut text = String::from("query: q");
        for index in indices {
            text.push_str(&format!(
                "\n\nHit {index}\nhttps://hit{index}.example/\nsnippet {index}"
            ));
        }
        text
    };
    let all: Vec<usize> = (1..=12).collect();

    // 12 results from output_item.done, then the same id in
    // response.completed carrying only the first result: all 12 stay.
    let output = codex_search_run(
        [
            done(&item("long-1", results(&all))),
            completed(&item("long-1", results(&[1]))),
        ]
        .concat(),
    )
    .await
    .unwrap();
    assert_eq!(output, expected(&all));
    assert_eq!(output.matches("Hit 12\n").count(), 1, "{output}");
    assert_eq!(output.matches("Hit 1\n").count(), 1, "{output}");

    // The shorter prefix first and the 12 later: the 12 still win.
    let output = codex_search_run(
        [
            done(&item("long-2", results(&[1]))),
            completed(&item("long-2", results(&all))),
        ]
        .concat(),
    )
    .await
    .unwrap();
    assert_eq!(output, expected(&all));

    // Identical snapshots add no copies, while repeated hits inside one
    // search survive exactly as returned.
    let repeated = [1, 1, 2];
    let output = codex_search_run(
        [
            done(&item("same-1", results(&repeated))),
            done(&item("same-1", results(&repeated))),
            completed(&item("same-1", results(&repeated))),
        ]
        .concat(),
    )
    .await
    .unwrap();
    assert_eq!(output, expected(&repeated));
    assert_eq!(output.matches("Hit 1\n").count(), 2, "{output}");
    assert_eq!(output.matches("Hit 2\n").count(), 1, "{output}");

    // Different content: neither snapshot replaces the other, both stay in
    // first-seen order and no URL is deduplicated away.
    let output = codex_search_run(
        [
            done(&item("diff-1", results(&[1]))),
            completed(&item("diff-1", results(&[2]))),
        ]
        .concat(),
    )
    .await
    .unwrap();
    assert_eq!(output, expected(&[1, 2]));

    // Overlapping but not prefix-related lists keep both copies of the shared
    // hit rather than dropping either snapshot's data.
    let output = codex_search_run(
        [
            done(&item("overlap-1", results(&[1, 2]))),
            completed(&item("overlap-1", results(&[2, 3]))),
        ]
        .concat(),
    )
    .await
    .unwrap();
    assert_eq!(output, expected(&[1, 2, 2, 3]));
}

#[tokio::test]
async fn codex_search_same_id_snapshots_merge_source_urls_without_deduping_or_reordering() {
    let item = |id: &str, sources: serde_json::Value| {
        json!({
            "type": "web_search_call",
            "id": id,
            "status": "completed",
            "action": {"type": "search", "query": "q", "queries": ["q"], "sources": sources},
            "results": []
        })
    };
    let done = |item: &serde_json::Value| {
        codex_search_sse(json!({"type": "response.output_item.done", "item": item}))
    };
    let completed = |item: &serde_json::Value| {
        codex_search_sse(json!({
            "type": "response.completed",
            "response": {"output": [item]}
        }))
    };

    // Full source URLs from output_item.done stay when the terminal copy for
    // the same id carries only a shorter non-empty prefix.
    let all = json!([
        "https://s1.example/a",
        "https://s2.example/b",
        "https://s3.example/c"
    ]);
    let output = codex_search_run(
        [
            done(&item("sources-long", all.clone())),
            completed(&item("sources-long", json!(["https://s1.example/a"]))),
        ]
        .concat(),
    )
    .await
    .unwrap();
    assert_eq!(
        output,
        "query: q\n\nsource: https://s1.example/a\n\nsource: https://s2.example/b\n\nsource: https://s3.example/c"
    );

    // Identical source snapshots keep each URL once, in order.
    let output = codex_search_run(
        [
            done(&item("sources-same", all.clone())),
            completed(&item("sources-same", all.clone())),
        ]
        .concat(),
    )
    .await
    .unwrap();
    assert_eq!(
        output,
        "query: q\n\nsource: https://s1.example/a\n\nsource: https://s2.example/b\n\nsource: https://s3.example/c"
    );

    // Different source URLs are both kept in first-seen order.
    let output = codex_search_run(
        [
            done(&item("sources-diff", json!(["https://a.example/"]))),
            completed(&item("sources-diff", json!(["https://b.example/"]))),
        ]
        .concat(),
    )
    .await
    .unwrap();
    assert_eq!(
        output,
        "query: q\n\nsource: https://a.example/\n\nsource: https://b.example/"
    );

    // Repeated identical URLs returned by one search survive every snapshot.
    let repeated = json!([
        "https://dup.example/",
        "https://dup.example/",
        "https://other.example/"
    ]);
    let output = codex_search_run(
        [
            done(&item("sources-dup", repeated.clone())),
            done(&item("sources-dup", repeated.clone())),
            completed(&item("sources-dup", repeated.clone())),
        ]
        .concat(),
    )
    .await
    .unwrap();
    assert_eq!(
        output,
        "query: q\n\nsource: https://dup.example/\n\nsource: https://dup.example/\n\nsource: https://other.example/"
    );
}

#[tokio::test]
async fn codex_search_errors_are_explicit_for_missing_incomplete_failed_and_sourceless_results() {
    let valid_item = |extra: serde_json::Value, results: serde_json::Value| {
        let mut item = json!({
            "type": "web_search_call",
            "id": "s-1",
            "status": "completed",
            "action": {
                "type": "search",
                "query": "q",
                "queries": ["q"],
                "sources": []
            },
            "results": results
        });
        for (key, value) in extra.as_object().unwrap() {
            item[key.as_str()] = value.clone();
        }
        item
    };
    let one_result = json!([{"type": "text_result", "title": "T", "url": "https://ok.example/", "snippet": "S"}]);
    let cases: Vec<(String, &str)> = vec![
        (
            [
                codex_search_sse(json!({"type": "response.output_text.delta", "delta": "SECRET ANSWER"})),
                codex_search_sse(json!({"type": "response.output_item.done", "item": {
                    "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "SECRET ANSWER"}]
                }})),
                codex_search_sse(json!({"type": "response.completed", "response": {"output": []}})),
            ]
            .concat(),
            "no search call",
        ),
        (
            [
                codex_search_sse(json!({"type": "response.output_item.done", "item": valid_item(json!({"status": "in_progress"}), one_result.clone())})),
                codex_search_sse(json!({"type": "response.completed", "response": {}})),
            ]
            .concat(),
            "not completed",
        ),
        (
            [
                codex_search_sse(json!({"type": "response.output_item.done", "item": valid_item(json!({"status": "incomplete"}), one_result.clone())})),
                codex_search_sse(json!({"type": "response.completed", "response": {}})),
            ]
            .concat(),
            "not completed",
        ),
        (
            [
                codex_search_sse(json!({"type": "response.output_item.done", "item": valid_item(json!({"action": {"type": "open_page", "query": "q", "queries": ["q"], "sources": []}}), one_result.clone())})),
                codex_search_sse(json!({"type": "response.completed", "response": {}})),
            ]
            .concat(),
            "did not perform a search",
        ),
        (
            [
                codex_search_sse(json!({"type": "response.output_item.done", "item": valid_item(json!({"action": {"type": "search", "query": "", "queries": [], "sources": []}}), one_result.clone())})),
                codex_search_sse(json!({"type": "response.completed", "response": {}})),
            ]
            .concat(),
            "no search query",
        ),
        (
            [
                codex_search_sse(json!({"type": "response.output_item.done", "item": valid_item(json!({}), json!([]))})),
                codex_search_sse(json!({"type": "response.completed", "response": {}})),
            ]
            .concat(),
            "no sources",
        ),
        // Failure events carry a forged model body and sensitive placeholders
        // (message text, response body, provider status values): the error
        // may name only the known event type, never any of that raw content.
        (
            codex_search_sse(json!({
                "type": "response.failed",
                "error": {"message": "failed reason SENSITIVE-EVENT-PLACEHOLDER"},
                "response": {
                    "status": "failed",
                    "error": {"message": "failed reason SENSITIVE-EVENT-PLACEHOLDER"},
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "FORGED MODEL BODY"}]
                    }]
                }
            })),
            "Codex web search failed (response.failed)",
        ),
        (
            codex_search_sse(json!({
                "type": "response.incomplete",
                "error": {"message": "failed reason SENSITIVE-EVENT-PLACEHOLDER"},
                "response": {
                    "status": "incomplete SENSITIVE-EVENT-PLACEHOLDER",
                    "incomplete_details": {"reason": "max_output_tokens SENSITIVE-EVENT-PLACEHOLDER"},
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "FORGED MODEL BODY"}]
                    }]
                }
            })),
            "Codex web search failed (response.incomplete)",
        ),
        (
            codex_search_sse(json!({
                "type": "response.error",
                "error": {"message": "response reason SENSITIVE-EVENT-PLACEHOLDER"},
                "message": "response reason SENSITIVE-EVENT-PLACEHOLDER",
                "response": {"output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "FORGED MODEL BODY"}]
                }]}
            })),
            "Codex web search failed (response.error)",
        ),
        (
            codex_search_sse(json!({
                "type": "error",
                "message": "explicit reason SENSITIVE-EVENT-PLACEHOLDER",
                "error": {"message": "explicit reason SENSITIVE-EVENT-PLACEHOLDER"},
                "response": {"output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "FORGED MODEL BODY"}]
                }]}
            })),
            "Codex web search failed (error)",
        ),
        (
            codex_search_sse(json!({"type": "response.output_item.done", "item": valid_item(json!({}), one_result.clone())})),
            "before response.completed",
        ),
        (
            "data: {not-json}\n\n".into(),
            "cannot decode Codex web search event",
        ),
    ];
    // Raw content that must never reach the error: generated text, provider
    // message/reason values, raw status values and sensitive placeholders.
    let forbidden = [
        "SECRET ANSWER",
        "FORGED MODEL BODY",
        "failed reason",
        "response reason",
        "explicit reason",
        "max_output_tokens",
        "SENSITIVE-EVENT-PLACEHOLDER",
        "in_progress",
    ];
    for (body, expected) in cases {
        let error = codex_search_run(body).await.unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains(expected), "expected {expected:?} in {text:?}");
        for raw in forbidden {
            assert!(!text.contains(raw), "error must not leak {raw:?}: {text}");
        }
    }
}

#[tokio::test]
async fn codex_search_http_failure_and_redirect_are_safe_and_isolated() {
    // HTTP 500: clear status, no response body echoed.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_codex_search_request(&mut stream).await;
        let body = "secret-provider-body-token SENSITIVE-HTTP-PLACEHOLDER";
        let response = format!(
            "HTTP/1.1 500 Forged Reason SENSITIVE-STATUS-PLACEHOLDER\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let auth = crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json"));
    let error = codex_web_search_with_endpoint(
        &codex_search_test_client(),
        Duration::from_secs(2),
        &endpoint,
        &auth,
        "gpt-6-luna",
        "exact query",
    )
    .await
    .unwrap_err();
    server.await.unwrap();
    let text = format!("{error:#}");
    assert!(text.contains("HTTP 500"), "{text}");
    // Only the HTTP number is reported: no reason phrase, body or placeholders.
    for raw in [
        "secret-provider-body-token",
        "SENSITIVE-HTTP-PLACEHOLDER",
        "SENSITIVE-STATUS-PLACEHOLDER",
        "Forged Reason",
    ] {
        assert!(!text.contains(raw), "error must not leak {raw:?}: {text}");
    }

    // Redirect: the OAuth-bearing request is never forwarded.
    let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let target_addr = target.local_addr().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_codex_search_request(&mut stream).await;
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/responses\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    });
    let error = codex_web_search_with_endpoint(
        &codex_search_test_client(),
        Duration::from_secs(2),
        &endpoint,
        &auth,
        "gpt-6-luna",
        "exact query",
    )
    .await
    .unwrap_err();
    server.await.unwrap();
    let text = format!("{error:#}");
    assert!(text.contains("HTTP 302"), "{text}");
    assert!(
        target.accept().is_err(),
        "redirect target must never receive the OAuth request"
    );
}

#[tokio::test]
async fn codex_search_reuses_chatgpt_login_and_refreshes_once_on_401() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let endpoint = format!("{base}/responses");
    let token_endpoint = format!("{base}/token");
    let sse = [
        codex_search_sse(json!({"type": "response.output_item.done", "item": {
            "type": "web_search_call",
            "id": "s-1",
            "status": "completed",
            "action": {"type": "search", "query": "exact query", "queries": ["exact query"], "sources": []},
            "results": [{"type": "text_result", "title": "T", "url": "https://ok.example/", "snippet": "S"}]
        }})),
        codex_search_sse(json!({"type": "response.completed", "response": {}})),
    ]
    .concat();
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        let (head, _) = read_codex_search_request(&mut first).await;
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: bearer access"),
            "{head}"
        );
        first
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let (mut token, _) = listener.accept().await.unwrap();
        let (token_head, token_body) = read_codex_search_request(&mut token).await;
        assert!(
            token_head.starts_with("POST /token HTTP/1.1"),
            "{token_head}"
        );
        assert_eq!(token_body["refresh_token"], "refresh");
        let refresh = r#"{"access_token":"rotated-access","refresh_token":"rotated-refresh"}"#;
        token
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    refresh.len(),
                    refresh
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let (mut second, _) = listener.accept().await.unwrap();
        let (second_head, _) = read_codex_search_request(&mut second).await;
        assert!(
            second_head
                .to_ascii_lowercase()
                .contains("authorization: bearer rotated-access"),
            "{second_head}"
        );
        second
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let auth = crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json"))
        .with_token_endpoint(token_endpoint);
    let output = codex_web_search_with_endpoint(
        &codex_search_test_client(),
        Duration::from_secs(2),
        &endpoint,
        &auth,
        "gpt-6-luna",
        "exact query",
    )
    .await
    .unwrap();
    server.await.unwrap();
    assert!(output.contains("query: exact query"), "{output}");
    assert_eq!(
        auth.current_access_token_and_account().await.unwrap().0,
        "rotated-access"
    );
}
