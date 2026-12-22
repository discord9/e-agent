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
                audios: Vec::new(),
                videos: Vec::new(),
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
                audios: Vec::new(),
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
        None,
        false,
    )
    .unwrap();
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
            audios: Vec::new(),
            videos: Vec::new(),
        }],
        &[],
        Some(temp.path()),
        None,
        false,
    )
    .unwrap();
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
            audios: Vec::new(),
            videos: Vec::new(),
        }],
        &[],
        None,
        None,
        false,
    )
    .unwrap();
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
                audios: Vec::new(),
            },
        ],
        &[],
        Some(temp.path()),
        None,
        false,
    )
    .unwrap();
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
                audios: Vec::new(),
            },
        ],
        &[],
        None,
        None,
        false,
    )
    .unwrap();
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
            audios: Vec::new(),
            videos: Vec::new(),
        }],
        &[],
        Some(temp.path()),
        None,
        false,
    )
    .unwrap();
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
        audios: Vec::new(),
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
        None,
        false,
    )
    .unwrap();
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
        audios: Vec::new(),
        videos: Vec::new(),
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
                audios: Vec::new(),
                videos: Vec::new(),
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
                audios: Vec::new(),
                videos: Vec::new(),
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
async fn completed_event_returns_without_waiting_for_connection_close() {
    // A real SSE server that keeps the connection OPEN after
    // `response.completed` until the client has returned. The response is
    // close-delimited (no Content-Length / chunked framing), so the old
    // consumer waited for an EOF the server never sent and hung until the
    // request timeout.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_request_head(&mut stream).await;
        let body = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n"
        );
        stream
            .write_all(
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{body}")
                    .as_bytes(),
            )
            .await
            .unwrap();
        // Hold the socket open until the client returned (with a safety
        // timeout so a broken client fails the assertion instead of hanging
        // the test forever).
        let _ = tokio::time::timeout(Duration::from_secs(5), done_rx).await;
        let _ = stream.shutdown().await;
    });
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    );
    let (message, usage) = tokio::time::timeout(
        Duration::from_secs(2),
        model.complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
        ),
    )
    .await
    .expect("response.completed must finish the stream without waiting for EOF")
    .unwrap();
    assert_eq!(message.content.as_deref(), Some("hi"));
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 1,
            output_tokens: 2,
            ..Default::default()
        })
    );
    let _ = done_tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn completed_output_text_is_used_when_no_content_delta_arrived() {
    // No non-empty output_text delta: a leading EMPTY content delta must not
    // invoke the Content callback (the runner would then skip the final
    // AssistantText) and the final assistant message in the completed
    // payload supplies the text. Reasoning, non-assistant roles, non-text
    // parts and tool items are ignored.
    let body = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{",
        "\"output\":[",
        "{\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"hidden reasoning\"}]},",
        "{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"output_text\",\"text\":\"user text\"}]},",
        "{\"type\":\"message\",\"role\":\"assistant\",\"content\":[",
        "{\"type\":\"output_text\",\"text\":\"final \"},",
        "{\"type\":\"reasoning_text\",\"text\":\"hidden part\"},",
        "{\"type\":\"output_text\",\"text\":\"answer\"}]},",
        "{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"bash\",\"arguments\":\"{}\"}",
        "],",
        "\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}",
        "\n\n"
    );
    let (base_url, server) = sse_script(vec![body.into()]).await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        format!("{base_url}/responses"),
    );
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
            Some(&mut |kind, text| deltas.push((kind, text.to_owned()))),
        )
        .await
        .unwrap();
    assert_eq!(server.await.unwrap(), 1);
    assert_eq!(message.content.as_deref(), Some("final answer"));
    assert_eq!(message.reasoning, None);
    // A function_call in the completed payload's output is not a tool call;
    // only `response.output_item.done` produces them.
    assert!(message.tool_calls.is_empty());
    assert!(deltas.is_empty());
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
async fn completed_output_refusal_is_used_as_content_when_no_delta_arrived() {
    // A refusal content part is assistant text too; a reasoning delta does
    // not suppress the fallback because no CONTENT delta arrived.
    let body = concat!(
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"thinking\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[",
        "{\"type\":\"message\",\"role\":\"assistant\",\"content\":[",
        "{\"type\":\"refusal\",\"refusal\":\"I cannot help with that.\"}]}",
        "]}}\n\n"
    );
    let (base_url, server) = sse_script(vec![body.into()]).await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        format!("{base_url}/responses"),
    );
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
            Some(&mut |kind, text| deltas.push((kind, text.to_owned()))),
        )
        .await
        .unwrap();
    assert_eq!(server.await.unwrap(), 1);
    assert_eq!(message.content.as_deref(), Some("I cannot help with that."));
    assert_eq!(message.reasoning.as_deref(), Some("thinking"));
    // The reasoning delta still reaches the callback; only CONTENT is
    // suppressed when no content delta arrived.
    assert_eq!(
        deltas,
        [(ModelDeltaKind::Reasoning, "thinking".to_string())]
    );
    assert_eq!(usage, None);
}

#[tokio::test]
async fn completed_output_does_not_duplicate_streamed_content() {
    // A content delta already streamed: the completed payload's assistant
    // text is not appended a second time, and existing tool call / usage
    // handling is unchanged.
    let body = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"bash\",\"arguments\":\"{}\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[",
        "{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}",
        "],\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n"
    );
    let (base_url, server) = sse_script(vec![body.into()]).await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        format!("{base_url}/responses"),
    );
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
            Some(&mut |kind, text| deltas.push((kind, text.to_owned()))),
        )
        .await
        .unwrap();
    assert_eq!(server.await.unwrap(), 1);
    assert_eq!(message.content.as_deref(), Some("hi"));
    assert_eq!(message.tool_calls.len(), 1);
    assert_eq!(message.tool_calls[0].id, "c1");
    assert_eq!(deltas, [(ModelDeltaKind::Content, "hi".to_string())]);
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
async fn completed_output_without_assistant_text_keeps_empty_reply_semantics() {
    // Reasoning, other roles and tool items in the completed output must not
    // turn a completely empty reply into non-empty content or a tool call.
    let body = concat!(
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[",
        "{\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"only reasoning\"}]},",
        "{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"output_text\",\"text\":\"not assistant\"}]},",
        "{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"bash\",\"arguments\":\"{}\"}",
        "],\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n"
    );
    let (base_url, server) = sse_script(vec![body.into()]).await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        format!("{base_url}/responses"),
    );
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
    assert_eq!(server.await.unwrap(), 1);
    assert_eq!(message.content, None);
    assert_eq!(message.reasoning, None);
    assert!(message.tool_calls.is_empty());
}

/// Multi-connection mock Responses server for retry tests: serves `bodies` in
/// order (one SSE response per accepted connection), then watches briefly for
/// a stray extra connection so an unexpected retry is counted instead of
/// vanishing on a closed port. The returned handle yields the number of
/// requests the server accepted.
async fn sse_script(bodies: Vec<String>) -> (String, tokio::task::JoinHandle<usize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut requests = 0usize;
        for body in bodies {
            let Ok(Ok((mut stream, _))) =
                tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
            else {
                break;
            };
            requests += 1;
            let _ = read_request_head(&mut stream).await;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
        if let Ok(Ok((mut stream, _))) =
            tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
        {
            requests += 1;
            let _ = stream.shutdown().await;
        }
        requests
    });
    (base_url, server)
}

/// The provider's observed overload terminal event (`error` carrying the exact
/// message the ChatGPT Responses backend sends under overload).
fn overloaded_error_sse() -> String {
    "data: {\"type\":\"error\",\"message\":\"Our servers are currently overloaded. Please try again later.\"}\n\n"
        .into()
}

#[tokio::test]
async fn provider_overload_sse_error_is_retried_then_succeeds() {
    // The provider's overload terminal event fails the first attempt before
    // any visible delta; the whole request is retried and recovers on the
    // second attempt within the existing HTTP_RETRY_ATTEMPTS backoff budget.
    let success = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n".to_string();
    let (base_url, server) = sse_script(vec![overloaded_error_sse(), success]).await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        format!("{base_url}/responses"),
    );
    let started = std::time::Instant::now();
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
    // Tests run with a 10ms HTTP retry base, so the retry sleep is 10ms.
    let expected_sleep = retry_backoff_ms(HTTP_RETRY_BASE_BACKOFF_MS, 1);
    assert!(
        started.elapsed() >= Duration::from_millis(expected_sleep),
        "expected at least {expected_sleep}ms of backoff"
    );
    assert_eq!(server.await.unwrap(), 2);
    assert_eq!(message.content.as_deref(), Some("hi"));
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
async fn provider_overload_sse_error_exhausts_http_retry_budget() {
    // Persistent overload: the loop must run exactly HTTP_RETRY_ATTEMPTS
    // whole-request attempts, then surface the readable provider error text.
    let (base_url, server) =
        sse_script(vec![overloaded_error_sse(); HTTP_RETRY_ATTEMPTS as usize]).await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        format!("{base_url}/responses"),
    );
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
    // 3 attempts => the sum of the retry backoffs (10ms base: 10+20ms).
    let expected_sleep: u64 = (1..HTTP_RETRY_ATTEMPTS)
        .map(|attempt| retry_backoff_ms(HTTP_RETRY_BASE_BACKOFF_MS, attempt))
        .sum();
    assert!(
        started.elapsed() >= Duration::from_millis(expected_sleep),
        "expected at least {expected_sleep}ms of backoff"
    );
    assert_eq!(server.await.unwrap(), HTTP_RETRY_ATTEMPTS as usize);
    assert_eq!(
        format!("{error:#}"),
        "ChatGPT Responses error: Our servers are currently overloaded. Please try again later."
    );
}

#[tokio::test]
async fn provider_overload_after_visible_delta_is_not_retried() {
    // A visible delta already reached on_delta: retrying would duplicate the
    // fragment in the UI/log, so the overload error returns immediately.
    let body = format!(
        "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}}\n\n{}",
        overloaded_error_sse()
    );
    let (base_url, server) = sse_script(vec![body]).await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        format!("{base_url}/responses"),
    );
    let mut deltas = Vec::new();
    let error = model
        .complete(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            Some(&mut |kind, text| deltas.push((kind, text.to_owned()))),
        )
        .await
        .unwrap_err();
    assert_eq!(server.await.unwrap(), 1);
    assert_eq!(deltas, [(ModelDeltaKind::Content, "partial".to_string())]);
    assert_eq!(
        format!("{error:#}"),
        "ChatGPT Responses error: Our servers are currently overloaded. Please try again later."
    );
}

#[tokio::test]
async fn non_overloaded_provider_errors_are_not_retried() {
    // Terminal provider errors that are not the exact overloaded message must
    // stay single-attempt, preserving their original readable text — even one
    // that happens to contain the word "overloaded".
    for (body, expected) in [
        (
            "data: {\"type\":\"error\",\"message\":\"model not found\"}\n\n".to_string(),
            "ChatGPT Responses error: model not found",
        ),
        (
            "data: {\"type\":\"error\",\"message\":\"service overloaded, try later\"}\n\n"
                .to_string(),
            "ChatGPT Responses error: service overloaded, try later",
        ),
    ] {
        let (base_url, server) = sse_script(vec![body]).await;
        let temp = tempfile::tempdir().unwrap();
        let mut model = CodexModel::with_endpoint(
            crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
            format!("{base_url}/responses"),
        );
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
        assert_eq!(server.await.unwrap(), 1, "{expected}");
        assert_eq!(format!("{error:#}"), expected);
    }
}

#[tokio::test]
async fn api_key_responses_provider_overload_retries_with_api_key_label() {
    // The API-key Responses wire shares the same retry loop and keeps its
    // "Responses API" diagnostics label (never "ChatGPT").
    let (base_url, server) =
        sse_script(vec![overloaded_error_sse(); HTTP_RETRY_ATTEMPTS as usize]).await;
    let mut model = CodexModel::with_api_key_endpoint(&base_url, "sk-test");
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
    assert_eq!(server.await.unwrap(), HTTP_RETRY_ATTEMPTS as usize);
    let text = format!("{error:#}");
    assert_eq!(
        text,
        "Responses API error: Our servers are currently overloaded. Please try again later."
    );
    assert!(!text.contains("ChatGPT"), "{text}");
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
                audios: Vec::new(),
                videos: Vec::new(),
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
                audios: Vec::new(),
                videos: Vec::new(),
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
                audios: Vec::new(),
                videos: Vec::new(),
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
                audios: Vec::new(),
                videos: Vec::new(),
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
                audios: Vec::new(),
                videos: Vec::new(),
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
            let request = read_request_head(&mut stream).await;
            assert!(request.contains(&format!("authorization: bearer {access}")));
            assert!(request.contains(&format!("chatgpt-account-id: {account}")));
            // No session identity is bound on this model: the cache-key
            // headers stay absent.
            assert!(!request.contains("session-id"), "{request}");
            assert!(!request.contains("x-client-request-id"), "{request}");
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
        audios: Vec::new(),
        videos: Vec::new(),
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

/// Like [`read_request_head`], but also returns the request body as text.
/// The head keeps its original values; callers match field names through
/// [`header_value`] and compare values verbatim.
async fn read_request_head_and_body(stream: &mut tokio::net::TcpStream) -> (String, String) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let count = stream.read(&mut chunk).await.unwrap();
        assert!(count > 0, "client closed before sending the request");
        buffer.extend_from_slice(&chunk[..count]);
        let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buffer[..end]).to_string();
        let length = header_value(&head, "Content-Length")
            .and_then(|value| value.parse::<usize>().ok())
            .expect("request carries Content-Length");
        if buffer.len() >= end + 4 + length {
            let body = String::from_utf8_lossy(&buffer[end + 4..end + 4 + length]).to_string();
            return (head, body);
        }
    }
}

/// Header value from a head returned by [`read_request_head_and_body`]: the
/// field name is compared ASCII-case-insensitively, the value stays verbatim.
fn header_value(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (field, value) = line.split_once(':')?;
        field
            .trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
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
        None,
        false,
    )
    .unwrap();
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
        // Nor the ChatGPT-only cache-key session headers, even with a bound
        // session identity (set below).
        assert!(!head.contains("session-id"), "{head}");
        assert!(!head.contains("x-client-request-id"), "{head}");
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
    Model::set_request_session_id(&mut model, "session-identity");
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
                audios: Vec::new(),
                videos: Vec::new(),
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
                audios: Vec::new(),
                videos: Vec::new(),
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
                audios: Vec::new(),
                videos: Vec::new(),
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

/// Build a ChatGPT-wire request through the production model path
/// (`ConfiguredModel::codex` forwards the session identity, the model builds
/// the same `ResponsesRequest` its `complete` would serialize) and return
/// the serialized JSON body. No network is touched.
fn chatgpt_request_body(
    auth_path: PathBuf,
    session_id: &str,
    messages: &[Message],
    tools: &[ToolSpec],
) -> serde_json::Value {
    let model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(auth_path),
        "http://127.0.0.1:1/responses".into(),
    );
    let mut configured = crate::model::ConfiguredModel::codex(model);
    Model::set_request_session_id(&mut configured, session_id);
    let crate::model::ConfiguredModelKind::Codex(inner) = &configured.kind else {
        panic!("expected codex model");
    };
    serde_json::to_value(inner.responses_request(messages, tools, false).unwrap()).unwrap()
}

#[test]
fn chatgpt_responses_prompt_cache_key_is_stable_across_tool_result_turns() {
    let temp = tempfile::tempdir().unwrap();
    let auth_path = temp.path().join("auth.json");
    let tools = vec![ToolSpec {
        name: "bash".into(),
        description: "run".into(),
        parameters: json!({"type": "object", "properties": {"workspace": {"type": "string"}}}),
    }];
    let system = Message::System {
        content: "system instructions".into(),
    };
    let user = Message::User {
        content: "hello".into(),
        images: vec![],
        audios: Vec::new(),
        videos: Vec::new(),
    };
    let session = "/home/secret-workspace/my-session";
    let first = chatgpt_request_body(
        auth_path.clone(),
        session,
        &[system.clone(), user.clone()],
        &tools,
    );
    let key = first["prompt_cache_key"]
        .as_str()
        .expect("ChatGPT Codex body carries prompt_cache_key")
        .to_owned();
    assert_eq!(key.len(), 32, "{key}");
    assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()), "{key}");
    assert!(!key.contains("secret"), "{key}");
    assert!(!key.contains("my-session"), "{key}");

    // Append a tool-call turn and its tool result: the key, instructions,
    // tools and the whole previous input prefix stay byte-identical.
    let messages = vec![
        system,
        user,
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
            reasoning: None,
        }),
        Message::Tool {
            call_id: "call-1".into(),
            name: "bash".into(),
            content: "ok".into(),
            images: vec![],
            is_error: false,
            synthetic: false,
            audios: Vec::new(),
        },
    ];
    let second = chatgpt_request_body(auth_path.clone(), session, &messages, &tools);
    assert_eq!(second["prompt_cache_key"], key);
    assert_eq!(second["instructions"], first["instructions"]);
    assert_eq!(second["tools"], first["tools"]);
    let first_input = first["input"].as_array().unwrap();
    let second_input = second["input"].as_array().unwrap();
    assert!(second_input.len() > first_input.len());
    assert_eq!(
        serde_json::to_string(&second_input[..first_input.len()]).unwrap(),
        serde_json::to_string(first_input).unwrap()
    );

    // A rebuilt model for the same session re-derives the same key; an
    // independent session gets a distinct key.
    let rebuilt = chatgpt_request_body(auth_path.clone(), session, &messages, &tools);
    assert_eq!(rebuilt["prompt_cache_key"], key);
    let other = chatgpt_request_body(
        auth_path,
        "/home/secret-workspace/other-session",
        &messages,
        &tools,
    );
    assert_ne!(other["prompt_cache_key"], key);
}

#[test]
fn configured_model_clone_rebinding_isolates_codex_prompt_cache_key() {
    let temp = tempfile::tempdir().unwrap();
    let model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        "http://127.0.0.1:1/responses".into(),
    );
    let shared = crate::model::ConfiguredModel::codex(model);
    let mut first = shared.clone();
    Model::set_request_session_id(&mut first, "session-a");
    let mut second = shared.clone();
    Model::set_request_session_id(&mut second, "session-b");
    let key = |configured: &crate::model::ConfiguredModel| {
        let crate::model::ConfiguredModelKind::Codex(inner) = &configured.kind else {
            panic!("expected codex model");
        };
        inner.prompt_cache_key.clone()
    };
    assert!(key(&shared).is_none(), "shared model was polluted");
    assert!(key(&first).is_some());
    assert!(key(&second).is_some());
    assert_ne!(key(&first), key(&second));
}

#[tokio::test]
async fn chatgpt_responses_sends_the_prompt_cache_key_as_session_headers_on_every_attempt() {
    // The ChatGPT Responses wire sends a `session-id` and an
    // `x-client-request-id` header carrying exactly the body's
    // `prompt_cache_key`, on the first attempt and on the retry after a
    // transient 503.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut keys = Vec::new();
        for attempt in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (head, body) = read_request_head_and_body(&mut stream).await;
            let parsed: Value = serde_json::from_str(&body).unwrap();
            let body_key = parsed["prompt_cache_key"]
                .as_str()
                .expect("attempt body carries prompt_cache_key")
                .to_owned();
            assert_eq!(
                header_value(&head, "session-id").as_deref(),
                Some(body_key.as_str())
            );
            assert_eq!(
                header_value(&head, "x-client-request-id").as_deref(),
                Some(body_key.as_str())
            );
            keys.push(body_key);
            let response = if attempt == 0 {
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    SSE_COMPLETED.len(),
                    SSE_COMPLETED
                )
            };
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        assert_eq!(keys[0], keys[1], "retry changed the cache key");
    });
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    );
    Model::set_request_session_id(&mut model, "session-identity");
    model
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
    server.await.unwrap();
}

#[test]
fn api_key_responses_body_has_no_prompt_cache_key() {
    let mut model = CodexModel::with_api_key_endpoint("http://127.0.0.1:1/v1", "sk-test");
    Model::set_request_session_id(&mut model, "session-identity");
    let request = model
        .responses_request(
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            false,
        )
        .unwrap();
    let body = serde_json::to_string(&request).unwrap();
    assert!(!body.contains("prompt_cache_key"), "{body}");
    assert!(
        serde_json::to_value(&request)
            .unwrap()
            .get("prompt_cache_key")
            .is_none()
    );
}

#[test]
fn chatgpt_marked_static_prefix_is_first_developer_and_goal_stays_instructions() {
    let prefix = "static workspace prefix\nwith a second line";
    let request = ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        ResponsesWire::ChatGpt,
        &[
            Message::System {
                content: prefix.into(),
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
        ],
        &[ToolSpec {
            name: "bash".into(),
            description: "run".into(),
            parameters: json!({"type": "object"}),
        }],
        None,
        None,
        true,
    )
    .unwrap();
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["instructions"], "[session goal]\ngoal text");
    assert_eq!(value["input"][0]["type"], "message");
    assert_eq!(value["input"][0]["role"], "developer");
    assert_eq!(value["input"][0]["content"][0]["type"], "input_text");
    assert_eq!(value["input"][0]["content"][0]["text"], prefix);
    assert_eq!(value["input"][1]["role"], "user");
    assert_eq!(value["input"].as_array().unwrap().len(), 2);
    assert_eq!(value["reasoning"]["summary"], "auto");
}

#[test]
fn chatgpt_dynamic_goal_and_cleared_change_instructions_but_prefix_stays_identical() {
    let build = |goal: &str| {
        serde_json::to_value(
            ResponsesRequest::from_internal(
                "codex",
                None,
                ResponsesWire::ChatGpt,
                &[
                    Message::System {
                        content: "STATIC PREFIX".into(),
                    },
                    Message::System {
                        content: goal.into(),
                    },
                    Message::User {
                        content: "hello".into(),
                        images: vec![],
                        audios: Vec::new(),
                        videos: Vec::new(),
                    },
                ],
                &[],
                None,
                None,
                true,
            )
            .unwrap(),
        )
        .unwrap()
    };
    let first = build("[session goal]\nfirst");
    let second = build("[session goal]\nsecond");
    let cleared = build("[session goal]\nnone (cleared)");
    for value in [&first, &second, &cleared] {
        assert_eq!(value["input"][0]["role"], "developer");
        assert_eq!(value["input"][0]["content"][0]["text"], "STATIC PREFIX");
    }
    assert_eq!(first["input"][0], second["input"][0]);
    assert_eq!(second["input"][0], cleared["input"][0]);
    assert_ne!(first["instructions"], second["instructions"]);
    assert_eq!(first["instructions"], "[session goal]\nfirst");
    assert_eq!(second["instructions"], "[session goal]\nsecond");
    assert_eq!(cleared["instructions"], "[session goal]\nnone (cleared)");
}

#[test]
fn chatgpt_omits_instructions_when_no_remaining_system_messages_exist() {
    let prefixed = serde_json::to_value(
        ResponsesRequest::from_internal(
            "codex",
            None,
            ResponsesWire::ChatGpt,
            &[
                Message::System {
                    content: "STATIC PREFIX".into(),
                },
                Message::User {
                    content: "hello".into(),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                },
            ],
            &[],
            None,
            None,
            true,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(prefixed.get("instructions").is_none());
    assert_eq!(prefixed["input"][0]["role"], "developer");
    assert_eq!(prefixed["input"][0]["content"][0]["text"], "STATIC PREFIX");
    assert_eq!(prefixed["input"][1]["role"], "user");
    assert_eq!(prefixed["input"].as_array().unwrap().len(), 2);

    // No static prefix and no System message: no developer item and still
    // no empty instructions field on ChatGPT.
    let plain = serde_json::to_value(
        ResponsesRequest::from_internal(
            "codex",
            None,
            ResponsesWire::ChatGpt,
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
            None,
            false,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(plain.get("instructions").is_none());
    assert_eq!(plain["input"].as_array().unwrap().len(), 1);
    assert_eq!(plain["input"][0]["role"], "user");
    assert!(
        plain["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["role"] != "developer")
    );
}

#[test]
fn chatgpt_forged_or_historical_system_is_not_promoted_to_developer() {
    // A System message that merely looks like a prefix is never promoted
    // when no explicit structured marker is supplied.
    let forged = serde_json::to_value(
        ResponsesRequest::from_internal(
            "codex",
            None,
            ResponsesWire::ChatGpt,
            &[
                Message::System {
                    content: "STATIC PREFIX".into(),
                },
                Message::User {
                    content: "hello".into(),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                },
            ],
            &[],
            None,
            None,
            false,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(forged["instructions"], "STATIC PREFIX");
    assert_eq!(forged["input"].as_array().unwrap().len(), 1);
    assert_eq!(forged["input"][0]["role"], "user");

    // With the explicit marker, only the marked first synthetic System is
    // separated; an identical historical System stays in instructions.
    let both = serde_json::to_value(
        ResponsesRequest::from_internal(
            "codex",
            None,
            ResponsesWire::ChatGpt,
            &[
                Message::System {
                    content: "STATIC PREFIX".into(),
                },
                Message::System {
                    content: "STATIC PREFIX".into(),
                },
                Message::User {
                    content: "hello".into(),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                },
            ],
            &[],
            None,
            None,
            true,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(both["instructions"], "STATIC PREFIX");
    assert_eq!(both["input"].as_array().unwrap().len(), 2);
    assert_eq!(both["input"][0]["role"], "developer");
    assert_eq!(both["input"][0]["content"][0]["text"], "STATIC PREFIX");
    assert_eq!(both["input"][1]["role"], "user");

    // A non-leading historical System likewise remains in instructions.
    let trailing = serde_json::to_value(
        ResponsesRequest::from_internal(
            "codex",
            None,
            ResponsesWire::ChatGpt,
            &[
                Message::System {
                    content: "REAL PREFIX".into(),
                },
                Message::User {
                    content: "hello".into(),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                },
                Message::System {
                    content: "HISTORICAL SYSTEM".into(),
                },
            ],
            &[],
            None,
            None,
            true,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(trailing["instructions"], "HISTORICAL SYSTEM");
    assert_eq!(trailing["input"][0]["role"], "developer");
    assert_eq!(trailing["input"][0]["content"][0]["text"], "REAL PREFIX");
    assert_eq!(trailing["input"][1]["role"], "user");

    // Even a marked request never promotes a non-System first item.
    let malformed = serde_json::to_value(
        ResponsesRequest::from_internal(
            "codex",
            None,
            ResponsesWire::ChatGpt,
            &[
                Message::User {
                    content: "hello".into(),
                    images: vec![],
                    audios: Vec::new(),
                    videos: Vec::new(),
                },
                Message::System {
                    content: "HISTORICAL SYSTEM".into(),
                },
            ],
            &[],
            None,
            None,
            true,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(malformed["instructions"], "HISTORICAL SYSTEM");
    assert_eq!(malformed["input"].as_array().unwrap().len(), 1);
    assert_eq!(malformed["input"][0]["role"], "user");
}

#[test]
fn api_key_responses_serialization_keeps_static_prefix_in_instructions_unchanged() {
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
    let marked = ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        ResponsesWire::ApiKey,
        &messages,
        &[],
        None,
        None,
        true,
    )
    .unwrap();
    let unmarked = ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        ResponsesWire::ApiKey,
        &messages,
        &[],
        None,
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&marked).unwrap(),
        serde_json::to_value(&unmarked).unwrap()
    );
    let value = serde_json::to_value(&marked).unwrap();
    assert_eq!(
        value["instructions"],
        "STATIC PREFIX\n\n[session goal]\ngoal text"
    );
    assert_eq!(value["input"][0]["role"], "user");
    assert!(
        value["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["role"] != "developer")
    );

    // The public API-key wire keeps its original empty-string instructions
    // field when a request carries no System messages at all.
    let empty = serde_json::to_value(
        ResponsesRequest::from_internal(
            "codex",
            None,
            ResponsesWire::ApiKey,
            &[Message::User {
                content: "hello".into(),
                images: vec![],
                audios: Vec::new(),
                videos: Vec::new(),
            }],
            &[],
            None,
            None,
            false,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(empty["instructions"], "");
}

#[tokio::test]
async fn configured_codex_forwards_static_prefix_on_chatgpt_wire_and_retry() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut keys = Vec::new();
        for attempt in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_, body) = read_request_head_and_body(&mut stream).await;
            let parsed: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(parsed["input"][0]["role"], "developer");
            assert_eq!(parsed["input"][0]["content"][0]["type"], "input_text");
            assert_eq!(parsed["input"][0]["content"][0]["text"], "STATIC PREFIX");
            assert_eq!(parsed["input"][1]["role"], "user");
            assert_eq!(parsed["instructions"], "[session goal]\ngoal text");
            let key = parsed["prompt_cache_key"]
                .as_str()
                .expect("ChatGPT wire carries prompt_cache_key")
                .to_owned();
            keys.push(key);
            let response = if attempt == 0 {
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    SSE_COMPLETED.len(),
                    SSE_COMPLETED
                )
            };
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        assert_eq!(keys[0], keys[1], "retry changed the cache key");
    });
    let temp = tempfile::tempdir().unwrap();
    let model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    );
    let mut configured = crate::model::ConfiguredModel::codex(model);
    Model::set_request_session_id(&mut configured, "session-identity");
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
    Model::complete_with_prefix(&mut configured, &messages, &[], true, None)
        .await
        .unwrap();
    server.await.unwrap();
}

// ---- Audio input (`input_audio` on the Responses wire) ----

/// Minimal mono PCM16 WAV (44-byte header + zero samples).
fn audio_test_wav(sample_rate: u32, samples: usize) -> Vec<u8> {
    let data_len = (samples * 2) as u32;
    let byte_rate = sample_rate * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.resize(44 + data_len as usize, 0);
    out
}

/// `frames` copies of a valid MPEG-1 Layer III 128 kbps / 44.1 kHz frame.
fn audio_test_mp3(frames: usize) -> Vec<u8> {
    let mut frame = vec![0u8; 417];
    frame[0] = 0xFF;
    frame[1] = 0xFB;
    frame[2] = 0x90;
    frame[3] = 0x00;
    let mut out = Vec::with_capacity(417 * frames);
    for _ in 0..frames {
        out.extend_from_slice(&frame);
    }
    out
}

fn stored_test_audio(store: &Path, bytes: &[u8], mime: &str) -> crate::agent::AudioPart {
    let hash = crate::agent::store_audio_bytes(store, bytes).unwrap();
    crate::agent::AudioPart {
        hash,
        mime: mime.into(),
        format: crate::agent::audio_wire_format(mime).map(str::to_owned),
    }
}

/// 16-bit mono PCM WAV of `target` bytes (even): a high sample rate keeps the
/// metadata-derived decoded PCM size close to the raw size while staying far
/// below the 20-minute clip limit.
fn audio_test_wav_of_size(target: usize) -> Vec<u8> {
    let data_len = (target - 44) / 2 * 2;
    audio_test_wav(192_000, data_len / 2)
}

/// Same size/duration as [`audio_test_wav_of_size`] but a distinct content
/// hash (mutated PCM byte), for budget tests with several distinct clips.
fn audio_test_wav_of_size_variant(target: usize, variant: u8) -> Vec<u8> {
    let mut bytes = audio_test_wav_of_size(target);
    bytes[44] = variant;
    bytes
}

#[test]
fn responses_wire_encodes_user_audio_on_both_wires_and_keeps_api_key_format() {
    let temp = tempfile::tempdir().unwrap();
    let wav = audio_test_wav(8000, 80);
    let mp3 = audio_test_mp3(2);
    let wav_part = stored_test_audio(temp.path(), &wav, "audio/wav");
    let mp3_part = stored_test_audio(temp.path(), &mp3, "audio/mpeg");
    let messages = [Message::User {
        content: "listen".into(),
        images: vec![],
        audios: vec![wav_part.clone(), mp3_part.clone()],
        videos: Vec::new(),
    }];
    let wav_url = format!(
        "data:audio/wav;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&wav)
    );
    let mp3_url = format!(
        "data:audio/mpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&mp3)
    );

    // ChatGPT subscription wire: user `input_audio` is only `type` +
    // `audio_url` (the `format` object is removed).
    let request = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ChatGpt,
        &messages,
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .unwrap();
    let value = serde_json::to_value(request).unwrap();
    let content = value["input"][0]["content"].as_array().unwrap();
    assert_eq!(content[0], json!({"type": "input_text", "text": "listen"}));
    assert_eq!(
        content[1],
        json!({"type": "input_audio", "audio_url": wav_url})
    );
    assert_eq!(
        content[2],
        json!({"type": "input_audio", "audio_url": mp3_url})
    );
    assert!(content[1].get("format").is_none());
    assert!(content[2].get("format").is_none());
    // Nothing else leaks into the wire (no raw bytes, no base64 in text).
    assert_eq!(content.len(), 3);

    // API-key Responses wire keeps the original user `format` object.
    let request = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ApiKey,
        &messages,
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .unwrap();
    let value = serde_json::to_value(request).unwrap();
    let content = value["input"][0]["content"].as_array().unwrap();
    assert_eq!(
        content[1],
        json!({
            "type": "input_audio",
            "audio_url": wav_url,
            "format": {"type": "audio/wav"}
        })
    );
    assert_eq!(
        content[2],
        json!({
            "type": "input_audio",
            "audio_url": mp3_url,
            "format": {"type": "audio/mpeg"}
        })
    );
}

#[test]
fn responses_wire_rejects_missing_and_unsupported_audio_instead_of_placeholder() {
    let temp = tempfile::tempdir().unwrap();
    let wav = audio_test_wav(8000, 80);
    // Missing store entry (valid 64-hex hash, never stored).
    let missing = crate::agent::AudioPart {
        hash: "a".repeat(64),
        mime: "audio/wav".into(),
        format: Some("audio/wav".into()),
    };
    let messages = [Message::User {
        content: "listen".into(),
        images: vec![],
        audios: vec![missing],
        videos: Vec::new(),
    }];
    let error = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ApiKey,
        &messages,
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .err()
    .expect("a missing audio attachment must fail the request");
    let text = format!("{error:#}");
    assert!(text.contains("missing or corrupt"), "{text}");
    assert!(text.contains(&"a".repeat(64)), "{text}");
    // The error names the reference hash only — never audio bytes/base64.
    assert!(!text.contains(&base64::engine::general_purpose::STANDARD.encode(&wav)));
    assert!(
        text.len() < 512,
        "error must stay small and readable: {text}"
    );

    // Stored bytes whose real container disagrees with the claimed MIME.
    let forged = stored_test_audio(temp.path(), &wav, "audio/mpeg");
    let messages = [Message::User {
        content: "listen".into(),
        images: vec![],
        audios: vec![forged],
        videos: Vec::new(),
    }];
    let error = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ApiKey,
        &messages,
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .err()
    .expect("a MIME/container mismatch must fail the request");
    let text = format!("{error:#}");
    assert!(
        text.contains("not a valid whitelisted WAV/MP3 clip"),
        "{text}"
    );

    // A non-whitelisted MIME/format is refused too.
    let unsupported = stored_test_audio(temp.path(), &wav, "audio/ogg");
    let messages = [Message::User {
        content: "listen".into(),
        images: vec![],
        audios: vec![unsupported],
        videos: Vec::new(),
    }];
    let error = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ChatGpt,
        &messages,
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .err()
    .expect("an unsupported MIME must fail the request");
    assert!(format!("{error:#}").contains("not a valid whitelisted WAV/MP3 clip"));
}

#[test]
fn responses_wire_rejects_over_twenty_minute_audio_instead_of_placeholder() {
    let temp = tempfile::tempdir().unwrap();
    // 8-bit mono WAV at 8 kHz: 8000 bytes/s, so just past 20 minutes stays
    // under the 10 MiB per-file cap but exceeds the 20-minute clip limit.
    let too_long = audio_test_wav8(8000, 9_600_001);
    let part = stored_test_audio(temp.path(), &too_long, "audio/wav");
    let messages = [Message::User {
        content: "listen".into(),
        images: vec![],
        audios: vec![part],
        videos: Vec::new(),
    }];
    let error = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ChatGpt,
        &messages,
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .err()
    .expect("an over-20-minute clip must fail the request");
    assert!(format!("{error:#}").contains("20-minute clip limit"));
}

#[test]
fn responses_wire_rejects_audio_over_decoded_budget_using_real_metadata() {
    let temp = tempfile::tempdir().unwrap();
    // MPEG-2 Layer III 8 kbps 22.05 kHz STEREO: 26 raw bytes per frame but
    // 2304 decoded PCM16 bytes (576 samples x 2 channels x 2 bytes). 29129
    // frames stay under the raw/25 MiB and 20-minute limits (~0.76 MiB,
    // ~761s) while metadata-derived decoded PCM is ~64.0 MiB > the 64 MiB
    // guard (the old fixed 24 kHz mono estimate reported ~36.5 MiB and
    // would have let this through).
    let mp3 = audio_test_mp3_mpeg2_stereo(29_129);
    let part = stored_test_audio(temp.path(), &mp3, "audio/mpeg");
    let messages = [Message::User {
        content: "listen".into(),
        images: vec![],
        audios: vec![part],
        videos: Vec::new(),
    }];
    let error = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ApiKey,
        &messages,
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .err()
    .expect("a metadata-decoded over-budget clip must fail the request");
    let text = format!("{error:#}");
    assert!(text.contains("decoded PCM guard"), "{text}");
    assert!(text.contains("64 MiB"), "{text}");
}

#[test]
fn responses_wire_rejects_audio_over_raw_budget_including_48k_stereo_wav() {
    let temp = tempfile::tempdir().unwrap();
    // 48 kHz stereo 16-bit WAV filling the 10 MiB per-file cap (~54.6s).
    // The same stored hash referenced from three user turns totals >25 MiB
    // raw (each reference counts), so the local raw guard rejects it even
    // though every clip is individually under the per-file cap and under
    // the 20-minute duration limit.
    let bytes = audio_test_wav_stereo_48k_16bit_filling_cap();
    assert_eq!(bytes.len(), crate::agent::AUDIO_MAX_BYTES);
    let part = stored_test_audio(temp.path(), &bytes, "audio/wav");
    let messages: Vec<Message> = (0..3)
        .map(|_| Message::User {
            content: "listen".into(),
            images: vec![],
            audios: vec![part.clone()],
            videos: Vec::new(),
        })
        .collect();
    let error = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ChatGpt,
        &messages,
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .err()
    .expect("raw audio over the local 25 MiB guard must fail the request");
    let text = format!("{error:#}");
    assert!(text.contains("raw audio guard"), "{text}");
    assert!(text.contains("25 MiB"), "{text}");
}

fn audio_test_wav8(sample_rate: u32, samples: usize) -> Vec<u8> {
    let data_len = samples as u32;
    let byte_rate = sample_rate;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.resize(44 + data_len as usize, 0);
    out
}

/// 48 kHz stereo 16-bit mono-sample WAV whose total size is exactly
/// `AUDIO_MAX_BYTES` (header included).
fn audio_test_wav_stereo_48k_16bit_filling_cap() -> Vec<u8> {
    let total = crate::agent::AUDIO_MAX_BYTES;
    let data_len = total - 44;
    assert_eq!(data_len % 4, 0, "stereo 16-bit block align is 4 bytes");
    let block_align = 4u16;
    let byte_rate = 48_000u32 * 4;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((total - 8) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&48_000u32.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    out.resize(total, 0);
    out
}

/// `frames` copies of an MPEG-2 Layer III 8 kbps / 22.05 kHz STEREO frame.
fn audio_test_mp3_mpeg2_stereo(frames: usize) -> Vec<u8> {
    let mut frame = vec![0u8; 26];
    frame[0] = 0xFF;
    frame[1] = 0xF3; // MPEG-2, Layer III, protection bit set
    frame[2] = 0x10; // bitrate index 1 = 8 kbps, sample-rate index 0 (22.05 kHz)
    frame[3] = 0x00; // stereo
    let mut out = Vec::with_capacity(26 * frames);
    for _ in 0..frames {
        out.extend_from_slice(&frame);
    }
    out
}

#[tokio::test]
async fn codex_model_supports_audio_and_configured_model_delegates_it() {
    let temp = tempfile::tempdir().unwrap();
    let model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        "http://127.0.0.1:1".into(),
    )
    .with_audio_store(temp.path().to_path_buf());
    // Explicit per-profile opt-in: audio defaults to false on both wires and
    // is never inferred from the model name.
    assert!(!model.supports_audio());
    assert!(
        !CodexModel::api_key(
            "http://127.0.0.1:1",
            "sk-test".into(),
            "gpt-6.3-astra".into(),
            None
        )
        .unwrap()
        .supports_audio()
    );
    let model = model.with_audio(true);
    assert!(model.supports_audio());
    let configured = crate::model::ConfiguredModel::codex(model);
    assert!(configured.supports_audio());
    // The ChatGPT Responses wire carries the audio store through assembly.
    assert!(temp.path().exists());
}

#[tokio::test]
async fn codex_audio_disabled_rejects_tool_audio_before_any_request() {
    let temp = tempfile::tempdir().unwrap();
    let wav = audio_test_wav(8000, 80);
    let part = stored_test_audio(temp.path(), &wav, "audio/wav");
    let messages = [Message::Tool {
        call_id: "call-1".into(),
        name: "read_audio".into(),
        content: "[audio read: a.wav]".into(),
        images: vec![],
        audios: vec![part],
        is_error: false,
        synthetic: false,
    }];
    // Port 1 is not listening: the audio=false preflight gate (the same flag
    // `supports_audio()` reports) must fail before any connection.
    let mut model = CodexModel::with_api_key_endpoint("http://127.0.0.1:1", "sk-test")
        .with_audio_store(temp.path().to_path_buf());
    let error = model.complete(&messages, &[], None).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("does not support audio input"),
        "{error:#}"
    );
}

#[test]
fn responses_wire_encodes_tool_audio_on_both_wires_without_format() {
    let temp = tempfile::tempdir().unwrap();
    let wav = audio_test_wav(8000, 80);
    let mp3 = audio_test_mp3(2);
    let wav_part = stored_test_audio(temp.path(), &wav, "audio/wav");
    let mp3_part = stored_test_audio(temp.path(), &mp3, "audio/mpeg");
    let image = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nAUDIO");
    let messages = [
        Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-1".into(),
                name: "read_audio".into(),
                arguments: r#"{"path":"a.wav"}"#.into(),
            }],
            reasoning: None,
        }),
        Message::Tool {
            call_id: "call-1".into(),
            name: "read_audio".into(),
            content: "[audio read: a.wav] (hash x, audio/wav, 4 bytes)".into(),
            images: vec![image.clone()],
            audios: vec![wav_part.clone(), mp3_part.clone()],
            is_error: false,
            synthetic: false,
        },
    ];
    let wav_url = format!(
        "data:audio/wav;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&wav)
    );
    let mp3_url = format!(
        "data:audio/mpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&mp3)
    );
    let image_url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nAUDIO")
    );
    for wire in [ResponsesWire::ChatGpt, ResponsesWire::ApiKey] {
        let request = ResponsesRequest::from_internal(
            "gpt-6.3-astra",
            None,
            wire,
            &messages,
            &[],
            Some(temp.path()),
            Some(temp.path()),
            false,
        )
        .unwrap();
        assert_eq!(request.encoded_images, vec![image.clone()]);
        let value = serde_json::to_value(&request).unwrap();
        let output = value["input"][1]["output"].as_array().unwrap();
        // Text + image stay intact and in place; audio follows them.
        assert_eq!(output.len(), 4);
        assert_eq!(output[0]["type"], "input_text");
        assert_eq!(
            output[0]["text"],
            "[audio read: a.wav] (hash x, audio/wav, 4 bytes)"
        );
        assert_eq!(output[1]["type"], "input_image");
        assert_eq!(output[1]["image_url"].as_str().unwrap(), image_url);
        // Tool audio is `type` + `audio_url` only on BOTH wires.
        assert_eq!(
            output[2],
            json!({"type": "input_audio", "audio_url": wav_url})
        );
        assert_eq!(
            output[3],
            json!({"type": "input_audio", "audio_url": mp3_url})
        );
        assert!(output[2].get("format").is_none());
        assert!(output[3].get("format").is_none());
    }
}

#[test]
fn responses_wire_degrades_unsendable_tool_audio_to_hash_placeholders() {
    let temp = tempfile::tempdir().unwrap();
    // Missing store entry (valid 64-hex hash, never stored).
    let missing = crate::agent::AudioPart {
        hash: "a".repeat(64),
        mime: "audio/wav".into(),
        format: Some("audio/wav".into()),
    };
    // Corrupt cached bytes (hash no longer matches).
    let corrupt = stored_test_audio(temp.path(), &audio_test_wav(8000, 80), "audio/wav");
    std::fs::write(temp.path().join(&corrupt.hash), b"tampered").unwrap();
    // Claimed MIME disagrees with the cached container (WAV bytes as MP3).
    let forged = stored_test_audio(temp.path(), &audio_test_wav(8000, 82), "audio/mpeg");
    // Hash-valid cache entry whose bytes are not audio at all.
    let garbage = crate::agent::AudioPart {
        hash: crate::agent::store_audio_bytes(temp.path(), b"not audio").unwrap(),
        mime: "audio/wav".into(),
        format: Some("audio/wav".into()),
    };
    // Stored format metadata disagrees with both the MIME and the container.
    let wav = audio_test_wav(8000, 84);
    let format_mismatch = crate::agent::AudioPart {
        hash: crate::agent::store_audio_bytes(temp.path(), &wav).unwrap(),
        mime: "audio/wav".into(),
        format: Some("audio/mpeg".into()),
    };
    // Valid but >20-minute WAV cached before the duration limit existed.
    let overlong = stored_test_audio(temp.path(), &audio_test_wav8(8000, 9_600_001), "audio/wav");
    let parts = [
        missing.clone(),
        corrupt.clone(),
        forged.clone(),
        garbage.clone(),
        format_mismatch.clone(),
        overlong.clone(),
    ];
    let messages = [Message::Tool {
        call_id: "call-1".into(),
        name: "read_audio".into(),
        content: "mixed clips".into(),
        images: vec![],
        audios: parts.to_vec(),
        is_error: false,
        synthetic: false,
    }];
    let request = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ApiKey,
        &messages,
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .unwrap();
    let value = serde_json::to_value(&request).unwrap();
    let output = value["input"][0]["output"].as_array().unwrap();
    assert_eq!(
        output[0],
        json!({"type": "input_text", "text": "mixed clips"})
    );
    assert_eq!(output.len(), 7);
    for (slot, part) in output[1..].iter().zip(parts.iter()) {
        assert_eq!(slot["type"], "input_text");
        let text = slot["text"].as_str().unwrap();
        assert!(text.contains("[audio not sent:"), "{text}");
        assert!(text.contains(&part.hash), "{text}");
        assert!(text.contains("re-read the source audio"), "{text}");
    }
    assert!(
        output[1]["text"]
            .as_str()
            .unwrap()
            .contains("missing or corrupt")
    );
    assert!(
        output[2]["text"]
            .as_str()
            .unwrap()
            .contains("missing or corrupt")
    );
    assert!(
        output[3]["text"]
            .as_str()
            .unwrap()
            .contains("not a valid whitelisted WAV/MP3 clip")
    );
    assert!(
        output[4]["text"]
            .as_str()
            .unwrap()
            .contains("not a valid whitelisted WAV/MP3 clip")
    );
    assert!(
        output[5]["text"]
            .as_str()
            .unwrap()
            .contains("unsupported audio MIME/format")
    );
    assert!(output[6]["text"].as_str().unwrap().contains("20-minute"));
    // Missing/over-limit tool audio never fails the request or locks the
    // session, and never leaks bytes into text.
    assert!(!value.to_string().contains("input_audio"));
}

#[test]
fn responses_wire_tool_audio_budget_is_newest_first_and_keeps_message_order() {
    let temp = tempfile::tempdir().unwrap();
    // Three distinct 9 MiB WAVs: newest-first allocation keeps the newest
    // (new) and the middle (mid) under the 25 MiB raw cap and drops the
    // oldest (old) with a visible placeholder, while the wire keeps original
    // message order.
    let old = stored_test_audio(
        temp.path(),
        &audio_test_wav_of_size_variant(9 * 1024 * 1024, 1),
        "audio/wav",
    );
    let mid = stored_test_audio(
        temp.path(),
        &audio_test_wav_of_size_variant(9 * 1024 * 1024, 2),
        "audio/wav",
    );
    let new = stored_test_audio(
        temp.path(),
        &audio_test_wav_of_size_variant(9 * 1024 * 1024, 3),
        "audio/wav",
    );
    let tool = |call_id: &str, audios: Vec<crate::agent::AudioPart>| Message::Tool {
        call_id: call_id.into(),
        name: "read_audio".into(),
        content: format!("clips {call_id}"),
        images: vec![],
        audios,
        is_error: false,
        synthetic: false,
    };
    let request = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ChatGpt,
        &[
            tool("old", vec![old.clone()]),
            tool("mid", vec![mid.clone()]),
            tool("new", vec![new.clone()]),
        ],
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .unwrap();
    let value = serde_json::to_value(&request).unwrap();
    let input = value["input"].as_array().unwrap();
    assert_eq!(input.len(), 3);
    // Across messages: the oldest message's audio drops to a visible
    // placeholder naming its hash and the re-read hint.
    assert_eq!(input[0]["output"][1]["type"], "input_text");
    let placeholder = input[0]["output"][1]["text"].as_str().unwrap();
    assert!(placeholder.contains("[audio not sent:"), "{placeholder}");
    assert!(placeholder.contains("25 MiB"), "{placeholder}");
    assert!(placeholder.contains(&old.hash), "{placeholder}");
    assert!(
        placeholder.contains("re-read the source audio"),
        "{placeholder}"
    );
    for index in [1usize, 2] {
        assert_eq!(input[index]["output"][1]["type"], "input_audio");
        assert!(input[index]["output"][1].get("format").is_none());
    }
    assert_eq!(
        value
            .to_string()
            .matches("\"type\":\"input_audio\"")
            .count(),
        2
    );

    // Within one message: newest audios claim budget first, but the output
    // parts keep the message's original audio order.
    let request = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ChatGpt,
        &[tool("batch", vec![old.clone(), mid.clone(), new.clone()])],
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .unwrap();
    let value = serde_json::to_value(&request).unwrap();
    let output = value["input"][0]["output"].as_array().unwrap();
    assert_eq!(output.len(), 4);
    assert_eq!(output[1]["type"], "input_text");
    let placeholder = output[1]["text"].as_str().unwrap();
    assert!(placeholder.contains(&old.hash), "{placeholder}");
    assert_eq!(output[2]["type"], "input_audio");
    assert_eq!(output[3]["type"], "input_audio");
    assert_eq!(
        value
            .to_string()
            .matches("\"type\":\"input_audio\"")
            .count(),
        2
    );
}

#[test]
fn responses_wire_tool_audio_decoded_budget_is_newest_first() {
    let temp = tempfile::tempdir().unwrap();
    // Two ~39.6 MiB decoded MP3s (18k frames each): raw stays tiny, but both
    // exceed the 64 MiB decoded PCM guard, so only the newest fits.
    let old = stored_test_audio(
        temp.path(),
        &audio_test_mp3_mpeg2_stereo(18_000),
        "audio/mpeg",
    );
    let mut new_bytes = audio_test_mp3_mpeg2_stereo(18_000);
    new_bytes[4] = 1; // distinct content hash, identical frame metadata
    let new = stored_test_audio(temp.path(), &new_bytes, "audio/mpeg");
    let tool = |call_id: &str, audio: crate::agent::AudioPart| Message::Tool {
        call_id: call_id.into(),
        name: "read_audio".into(),
        content: format!("clip {call_id}"),
        images: vec![],
        audios: vec![audio],
        is_error: false,
        synthetic: false,
    };
    let request = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ApiKey,
        &[tool("old", old.clone()), tool("new", new.clone())],
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .unwrap();
    let value = serde_json::to_value(&request).unwrap();
    let input = value["input"].as_array().unwrap();
    assert_eq!(input[0]["output"][1]["type"], "input_text");
    let placeholder = input[0]["output"][1]["text"].as_str().unwrap();
    assert!(placeholder.contains("[audio not sent:"), "{placeholder}");
    assert!(placeholder.contains("64 MiB"), "{placeholder}");
    assert!(placeholder.contains(&old.hash), "{placeholder}");
    assert!(
        placeholder.contains("re-read the source audio"),
        "{placeholder}"
    );
    assert_eq!(input[1]["output"][1]["type"], "input_audio");
    assert!(input[1]["output"][1].get("format").is_none());
    assert_eq!(
        value
            .to_string()
            .matches("\"type\":\"input_audio\"")
            .count(),
        1
    );
}

#[test]
fn responses_wire_user_audio_takes_priority_over_historical_tool_audio() {
    let temp = tempfile::tempdir().unwrap();
    let cap = crate::agent::AUDIO_MAX_BYTES;
    let tool_audio = stored_test_audio(
        temp.path(),
        &audio_test_wav_of_size_variant(cap, 1),
        "audio/wav",
    );
    let user_a = stored_test_audio(
        temp.path(),
        &audio_test_wav_of_size_variant(cap, 2),
        "audio/wav",
    );
    let user_b = stored_test_audio(
        temp.path(),
        &audio_test_wav_of_size_variant(cap, 3),
        "audio/wav",
    );
    // The historical tool message comes FIRST in history, but both 10 MiB
    // user clips (20 MiB) claim budget before it: the tool clip cannot fit in
    // the remaining 5 MiB and becomes a visible placeholder, never displacing
    // a user clip.
    let messages = [
        Message::Tool {
            call_id: "call-1".into(),
            name: "read_audio".into(),
            content: "old tool clip".into(),
            images: vec![],
            audios: vec![tool_audio.clone()],
            is_error: false,
            synthetic: false,
        },
        Message::User {
            content: "first".into(),
            images: vec![],
            audios: vec![user_a],
            videos: Vec::new(),
        },
        Message::User {
            content: "second".into(),
            images: vec![],
            audios: vec![user_b],
            videos: Vec::new(),
        },
    ];
    let request = ResponsesRequest::from_internal(
        "gpt-6.3-astra",
        None,
        ResponsesWire::ChatGpt,
        &messages,
        &[],
        None,
        Some(temp.path()),
        false,
    )
    .unwrap();
    let value = serde_json::to_value(&request).unwrap();
    let output = value["input"][0]["output"].as_array().unwrap();
    assert_eq!(output[0]["type"], "input_text");
    assert_eq!(output[1]["type"], "input_text");
    let placeholder = output[1]["text"].as_str().unwrap();
    assert!(placeholder.contains("[audio not sent:"), "{placeholder}");
    assert!(placeholder.contains("25 MiB"), "{placeholder}");
    assert!(placeholder.contains(&tool_audio.hash), "{placeholder}");
    assert!(
        placeholder.contains("re-read the source audio"),
        "{placeholder}"
    );
    for index in [1usize, 2] {
        let content = value["input"][index]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[1]["type"], "input_audio");
        assert!(content[1].get("format").is_none());
        assert!(
            content[1]["audio_url"]
                .as_str()
                .unwrap()
                .starts_with("data:audio/wav;base64,")
        );
    }
    assert_eq!(
        value
            .to_string()
            .matches("\"type\":\"input_audio\"")
            .count(),
        2
    );
}
