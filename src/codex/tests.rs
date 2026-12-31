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
        false,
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
        false,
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
        false,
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
        false,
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
        false,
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
        false,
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
        false,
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
        false,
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
    let mut request = ResponsesRequest::from_internal(
        &inner.model,
        inner.reasoning_effort.as_deref(),
        ResponsesWire::ChatGpt,
        messages,
        tools,
        inner.image_store.as_deref(),
        false,
    );
    request.prompt_cache_key = inner.prompt_cache_key.clone();
    serde_json::to_value(request).unwrap()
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
    let request = ResponsesRequest::from_internal(
        &model.model,
        model.reasoning_effort.as_deref(),
        ResponsesWire::ApiKey,
        &[Message::User {
            content: "hello".into(),
            images: vec![],
        }],
        &[],
        model.image_store.as_deref(),
        false,
    );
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
            },
        ],
        &[ToolSpec {
            name: "bash".into(),
            description: "run".into(),
            parameters: json!({"type": "object"}),
        }],
        None,
        true,
    );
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
        serde_json::to_value(ResponsesRequest::from_internal(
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
                },
            ],
            &[],
            None,
            true,
        ))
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
    let prefixed = serde_json::to_value(ResponsesRequest::from_internal(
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
            },
        ],
        &[],
        None,
        true,
    ))
    .unwrap();
    assert!(prefixed.get("instructions").is_none());
    assert_eq!(prefixed["input"][0]["role"], "developer");
    assert_eq!(prefixed["input"][0]["content"][0]["text"], "STATIC PREFIX");
    assert_eq!(prefixed["input"][1]["role"], "user");
    assert_eq!(prefixed["input"].as_array().unwrap().len(), 2);

    // No static prefix and no System message: no developer item and still
    // no empty instructions field on ChatGPT.
    let plain = serde_json::to_value(ResponsesRequest::from_internal(
        "codex",
        None,
        ResponsesWire::ChatGpt,
        &[Message::User {
            content: "hello".into(),
            images: vec![],
        }],
        &[],
        None,
        false,
    ))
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
    let forged = serde_json::to_value(ResponsesRequest::from_internal(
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
            },
        ],
        &[],
        None,
        false,
    ))
    .unwrap();
    assert_eq!(forged["instructions"], "STATIC PREFIX");
    assert_eq!(forged["input"].as_array().unwrap().len(), 1);
    assert_eq!(forged["input"][0]["role"], "user");

    // With the explicit marker, only the marked first synthetic System is
    // separated; an identical historical System stays in instructions.
    let both = serde_json::to_value(ResponsesRequest::from_internal(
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
            },
        ],
        &[],
        None,
        true,
    ))
    .unwrap();
    assert_eq!(both["instructions"], "STATIC PREFIX");
    assert_eq!(both["input"].as_array().unwrap().len(), 2);
    assert_eq!(both["input"][0]["role"], "developer");
    assert_eq!(both["input"][0]["content"][0]["text"], "STATIC PREFIX");
    assert_eq!(both["input"][1]["role"], "user");

    // A non-leading historical System likewise remains in instructions.
    let trailing = serde_json::to_value(ResponsesRequest::from_internal(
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
            },
            Message::System {
                content: "HISTORICAL SYSTEM".into(),
            },
        ],
        &[],
        None,
        true,
    ))
    .unwrap();
    assert_eq!(trailing["instructions"], "HISTORICAL SYSTEM");
    assert_eq!(trailing["input"][0]["role"], "developer");
    assert_eq!(trailing["input"][0]["content"][0]["text"], "REAL PREFIX");
    assert_eq!(trailing["input"][1]["role"], "user");

    // Even a marked request never promotes a non-System first item.
    let malformed = serde_json::to_value(ResponsesRequest::from_internal(
        "codex",
        None,
        ResponsesWire::ChatGpt,
        &[
            Message::User {
                content: "hello".into(),
                images: vec![],
            },
            Message::System {
                content: "HISTORICAL SYSTEM".into(),
            },
        ],
        &[],
        None,
        true,
    ))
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
        },
    ];
    let marked = ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        ResponsesWire::ApiKey,
        &messages,
        &[],
        None,
        true,
    );
    let unmarked = ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        ResponsesWire::ApiKey,
        &messages,
        &[],
        None,
        false,
    );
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
    let empty = serde_json::to_value(ResponsesRequest::from_internal(
        "codex",
        None,
        ResponsesWire::ApiKey,
        &[Message::User {
            content: "hello".into(),
            images: vec![],
        }],
        &[],
        None,
        false,
    ))
    .unwrap();
    assert_eq!(empty["instructions"], "");
}

// ===========================================================================
// ChatGPT Responses HTTP body compression (zstd).
//
// The official Codex endpoint gets the full replay as one zstd level-3 POST
// body (`Content-Encoding: zstd`, with the same `application/json` /
// `text/event-stream` headers as the plain POST), and only when that is
// smaller than the JSON: decompressing what was actually sent must give back
// the equivalent uncompressed request byte for byte. An explicit HTTP 415
// resends the original JSON exactly once instead of looping, and every other
// wire keeps sending plain JSON: the API-key `responses` provider here, Chat,
// and the existing HTTP mocks — including the WS fallback fake, which reads
// POST bodies as text — because `CodexModel::with_endpoint` opts out.
// ===========================================================================

/// The body the client would post without compression: the same
/// `ResponsesRequest` the mock model builds for the turn.
fn plain_request_body(wire: ResponsesWire, messages: &[Message]) -> Vec<u8> {
    serde_json::to_vec(&ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        wire,
        messages,
        &[],
        None,
        false,
    ))
    .unwrap()
}

/// A long, highly compressible user turn: zstd wins clearly on this.
fn compressible_messages() -> Vec<Message> {
    vec![Message::User {
        content: "keep every line of this transcript in mind\n".repeat(80),
        images: vec![],
    }]
}

/// One mock request's head plus its raw body bytes: zstd payloads are binary,
/// so the lossy text helper above cannot be reused.
async fn read_raw_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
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
            return (head, buffer[end + 4..end + 4 + length].to_vec());
        }
    }
}

fn sse_completed_response() -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        SSE_COMPLETED.len(),
        SSE_COMPLETED
    )
}

#[test]
fn http_bodies_never_use_a_larger_zstd_body() {
    let messages = compressible_messages();
    let request = ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        ResponsesWire::ChatGpt,
        &messages,
        &[],
        None,
        false,
    );
    let long = HttpBodies::new(&request, true).unwrap();
    let compressed = long.zstd.expect("a long replay compresses");
    assert!(compressed.len() < long.json.len());
    assert_eq!(
        zstd::stream::decode_all(&compressed[..]).unwrap(),
        long.json
    );
    // A body that does not shrink is never sent larger than its JSON.
    let small = ResponsesRequest::from_internal(
        "codex",
        None,
        ResponsesWire::ChatGpt,
        &[Message::User {
            content: "hi".into(),
            images: vec![],
        }],
        &[],
        None,
        false,
    );
    let small = HttpBodies::new(&small, true).unwrap();
    if let Some(compressed) = &small.zstd {
        assert!(compressed.len() < small.json.len());
    }
    // The ChatGPT-only opt-in: an API-key / custom endpoint model is plain.
    assert!(HttpBodies::new(&request, false).unwrap().zstd.is_none());
}

#[tokio::test]
async fn chatgpt_http_post_body_is_zstd_level3_and_decompresses_to_the_plain_request() {
    let messages = compressible_messages();
    let expected = plain_request_body(ResponsesWire::ChatGpt, &messages);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, body) = read_raw_request(&mut stream).await;
        eprintln!(
            "zstd wire body {} bytes, plain request {} bytes",
            body.len(),
            expected.len()
        );
        assert!(head.starts_with("POST /responses HTTP/1.1"), "{head}");
        // Unchanged headers, plus the compressed encoding.
        assert_eq!(
            header_value(&head, "content-type").as_deref(),
            Some("application/json")
        );
        assert_eq!(
            header_value(&head, "accept").as_deref(),
            Some("text/event-stream")
        );
        assert_eq!(
            header_value(&head, "content-encoding").as_deref(),
            Some("zstd")
        );
        // Smaller on the wire, byte-identical after decompression.
        assert!(
            body.len() < expected.len(),
            "{} !< {}",
            body.len(),
            expected.len()
        );
        assert_eq!(zstd::stream::decode_all(body.as_slice()).unwrap(), expected);
        stream
            .write_all(sse_completed_response().as_bytes())
            .await
            .unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_zstd_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    );
    model.complete(&messages, &[], None).await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn chatgpt_http_415_resends_the_original_json_once() {
    let messages = compressible_messages();
    let expected = plain_request_body(ResponsesWire::ChatGpt, &messages);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        // First attempt: the compressed body is refused explicitly.
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, body) = read_raw_request(&mut stream).await;
        assert_eq!(
            header_value(&head, "content-encoding").as_deref(),
            Some("zstd")
        );
        assert_eq!(zstd::stream::decode_all(body.as_slice()).unwrap(), expected);
        let refusal = "{\"error\":\"unsupported content-encoding\"}";
        stream
            .write_all(
                format!(
                    "HTTP/1.1 415 Unsupported Media Type\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    refusal.len(),
                    refusal
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        // Exactly one plain-JSON resend of the very same bytes.
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, body) = read_raw_request(&mut stream).await;
        assert!(header_value(&head, "content-encoding").is_none(), "{head}");
        assert_eq!(
            header_value(&head, "content-type").as_deref(),
            Some("application/json")
        );
        assert_eq!(body, expected);
        stream
            .write_all(sse_completed_response().as_bytes())
            .await
            .unwrap();
        // No further attempt: a 415 is not a retry loop.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err(),
            "a 415 must not loop"
        );
    });
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_zstd_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        endpoint,
    );
    model.complete(&messages, &[], None).await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn api_key_responses_body_stays_plain_json() {
    let messages = compressible_messages();
    let expected = plain_request_body(ResponsesWire::ApiKey, &messages);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, body) = read_raw_request(&mut stream).await;
        assert!(header_value(&head, "content-encoding").is_none(), "{head}");
        assert_eq!(body, expected);
        stream
            .write_all(sse_completed_response().as_bytes())
            .await
            .unwrap();
    });
    let mut model = CodexModel::with_api_key_endpoint(&base_url, "sk-test");
    model.complete(&messages, &[], None).await.unwrap();
    server.await.unwrap();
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
        },
    ];
    Model::complete_with_prefix(&mut configured, &messages, &[], true, None)
        .await
        .unwrap();
    server.await.unwrap();
}

// ===========================================================================
// Codex Responses WebSocket (WS) transport tests.
//
// Assumed production surface: `CodexModel::with_endpoint(.., "ws://host:port/
// responses")` forces WS (the same address over `http://` is the SSE fallback)
// and requires a bound session id. One turn is one `response.create` text frame
// (`stream: true`, `store: false`, no reasoning text) whose handshake carries
// `OpenAI-Beta: responses_websockets=2026-02-06`; the next turn reuses
// `response.completed.response.id` and sends only the suffix not covered by the
// previous request plus its `response.output_item.done` output (a rewritten
// static prefix forces a full request). Rebinding the session id or switching
// the ChatGPT account must start a NEW handshake, send a full request, and
// leave the old socket silent. A delta-free retryable provider error
// (overloaded) falls back to the full-history HTTP SSE, as does
// `previous_response_not_found` before any delta; a disconnect after a delta
// fails the turn and is never replayed.
//
// The loopback fake below answers both the `GET` upgrade (scripted event
// frames) and the `POST` SSE fallback on one port, records every request, and
// closes/drops sockets on demand; scripts are consumed in arrival order, so an
// unexpected retry or transport change desynchronizes the script.
// ===========================================================================

use futures_util::SinkExt;
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// One client request recorded by [`fake_responses_server`].
struct FakeRequest {
    /// 0-based index of the accepted TCP connection.
    connection: usize,
    /// true for a Responses WebSocket text frame, false for the same-address
    /// HTTP SSE fallback.
    ws: bool,
    /// HTTP request head / WebSocket upgrade request head.
    head: String,
    body: String,
}

/// Scripted answer for one client request. Consumed in arrival order.
#[derive(Clone)]
enum FakeReply {
    /// Text frames on the current WebSocket; the socket stays open for the
    /// next turn (or a reconnect).
    Ws(Vec<Value>),
    /// Text frames, then an orderly WebSocket close.
    WsClose(Vec<Value>),
    /// Text frames, then an abrupt TCP drop (mid-stream disconnect).
    WsDrop(Vec<Value>),
    /// Plain HTTP response (status/body) at the same address.
    Http { status: u16, body: String },
    /// Plain HTTP SSE response at the same address (fallback wire).
    HttpSse(String),
}

/// Loopback fake Responses server on one port serving BOTH transports: a
/// `GET` upgrade is answered as a Responses WebSocket, a `POST` is answered as
/// the HTTP SSE fallback. Every request is recorded; replies come from
/// `script` in arrival order.
async fn fake_responses_server(
    script: Vec<FakeReply>,
) -> (String, String, tokio::task::JoinHandle<Vec<FakeRequest>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let ws_url = format!("ws://{address}/responses");
    let http_url = format!("http://{address}/responses");
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        let mut next = 0usize;
        let mut connections = 0usize;
        loop {
            let Ok(Ok((stream, _))) =
                tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
            else {
                break;
            };
            let connection = connections;
            connections += 1;
            let head = peek_http_head(&stream).await;
            if head.starts_with("GET ") {
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                loop {
                    let message =
                        tokio::time::timeout(Duration::from_millis(200), socket.next()).await;
                    let Ok(Some(Ok(message))) = message else {
                        break;
                    };
                    match message {
                        WsMessage::Text(text) => {
                            requests.push(FakeRequest {
                                connection,
                                ws: true,
                                head: head.clone(),
                                body: text.to_string(),
                            });
                            let reply = script.get(next).cloned();
                            next += 1;
                            match reply {
                                Some(FakeReply::Ws(frames)) => {
                                    for frame in frames {
                                        socket
                                            .send(WsMessage::Text(frame.to_string().into()))
                                            .await
                                            .unwrap();
                                    }
                                }
                                Some(FakeReply::WsClose(frames)) => {
                                    for frame in frames {
                                        socket
                                            .send(WsMessage::Text(frame.to_string().into()))
                                            .await
                                            .unwrap();
                                    }
                                    let _ = socket.close(None).await;
                                    break;
                                }
                                Some(FakeReply::WsDrop(frames)) => {
                                    for frame in frames {
                                        let _ = socket
                                            .send(WsMessage::Text(frame.to_string().into()))
                                            .await;
                                    }
                                    break;
                                }
                                Some(_) => {
                                    panic!("websocket request got a non-WebSocket script entry")
                                }
                                None => break,
                            }
                        }
                        WsMessage::Close(frame) => {
                            let _ = socket.send(WsMessage::Close(frame)).await;
                            break;
                        }
                        WsMessage::Ping(payload) => {
                            let _ = socket.send(WsMessage::Pong(payload)).await;
                        }
                        _ => {}
                    }
                }
            } else {
                let mut stream = stream;
                let (head, body) = read_request_head_and_body(&mut stream).await;
                requests.push(FakeRequest {
                    connection,
                    ws: false,
                    head,
                    body,
                });
                let reply = script.get(next).cloned();
                next += 1;
                match reply {
                    Some(FakeReply::HttpSse(sse)) => {
                        stream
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
                        let _ = stream.shutdown().await;
                    }
                    Some(FakeReply::Http {
                        status,
                        body: payload,
                    }) => {
                        stream
                            .write_all(
                                format!(
                                    "HTTP/1.1 {status} Rejected\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    payload.len(),
                                    payload
                                )
                                .as_bytes(),
                            )
                            .await
                            .unwrap();
                        let _ = stream.shutdown().await;
                    }
                    Some(_) => panic!("HTTP fallback request got a non-HTTP script entry"),
                    // A stray request past the script (e.g. an unwanted
                    // retry) is recorded and dropped so the test can count it.
                    None => {}
                }
            }
        }
        requests
    });
    (ws_url, http_url, server)
}

/// Peek (without consuming) the head of the next connection so one port can
/// route the `GET` upgrade and the `POST` SSE fallback.
async fn peek_http_head(stream: &tokio::net::TcpStream) -> String {
    let mut head = Vec::new();
    for _ in 0..1000 {
        let mut chunk = [0u8; 4096];
        let count = stream.peek(&mut chunk).await.unwrap_or(0);
        if count == 0 {
            break;
        }
        if count > head.len() {
            head = chunk[..count].to_vec();
        }
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    String::from_utf8_lossy(&head).to_string()
}

/// Parse one client WS text frame. Pins the protocol fields every fake reply
/// relies on: a Responses WebSocket request is a `response.create` document
/// that keeps `stream: true` and `store: false`.
fn ws_request(body: &str) -> Value {
    let frame: Value = serde_json::from_str(body)
        .unwrap_or_else(|error| panic!("WS frame is not JSON: {error}: {body}"));
    assert_eq!(frame["type"], "response.create", "{frame}");
    assert_eq!(frame["stream"], json!(true), "{frame}");
    assert_eq!(frame["store"], json!(false), "{frame}");
    frame
}

/// The upgrade request must advertise the official Responses WebSocket beta.
fn assert_ws_handshake(head: &str) {
    let head = head.to_ascii_lowercase();
    assert!(
        head.starts_with("get /responses http/1.1"),
        "unexpected upgrade request: {head}"
    );
    assert!(
        head.contains("openai-beta: responses_websockets=2026-02-06"),
        "the WS upgrade must advertise the Responses websocket beta: {head}"
    );
}

fn assert_no_previous_response(value: &Value, context: &str) {
    assert!(
        value.get("previous_response_id").is_none_or(Value::is_null),
        "{context} must be a full request without previous_response_id: {value}"
    );
}

fn ws_message_item(text: &str) -> Value {
    json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]})
}

/// `response.completed` intentionally omits `response.output`: the incremental
/// baseline must come from the `response.output_item.done` frames, as on the
/// real wire.
fn ws_completed(response_id: &str) -> Value {
    json!({
        "type": "response.completed",
        "response": {"id": response_id, "usage": {"input_tokens": 10, "output_tokens": 5}}
    })
}

fn ws_text_reply(response_id: &str, text: &str) -> Vec<Value> {
    vec![
        json!({"type": "response.created", "response": {"id": response_id}}),
        json!({"type": "response.output_text.delta", "delta": text}),
        json!({"type": "response.output_item.done", "item": ws_message_item(text)}),
        ws_completed(response_id),
    ]
}

fn ws_function_call_reply(
    response_id: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
) -> Vec<Value> {
    let item =
        json!({"type": "function_call", "name": name, "arguments": arguments, "call_id": call_id});
    vec![
        json!({"type": "response.created", "response": {"id": response_id}}),
        json!({"type": "response.output_item.done", "item": item}),
        ws_completed(response_id),
    ]
}

fn ws_error_reply(code: &str, message: &str) -> Vec<Value> {
    vec![json!({"type": "error", "status": 400, "error": {"code": code, "message": message}})]
}

/// The provider's observed overload terminal event (`error` with the exact
/// message the existing SSE classification treats as retryable) as WS frames.
fn ws_overloaded_reply() -> Vec<Value> {
    vec![json!({
        "type": "error",
        "message": "Our servers are currently overloaded. Please try again later.",
    })]
}

fn sse_reply(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type": "response.output_text.delta", "delta": text}),
        json!({
            "type": "response.completed",
            "response": {"id": "resp-http", "usage": {"input_tokens": 10, "output_tokens": 5}}
        })
    )
}

/// Equivalent non-incremental ChatGPT Responses request for `messages`,
/// assembled by the production request builder (no network). Used as the
/// "full request" the incremental frames are measured against. It carries the
/// model's actual `prompt_cache_key`, so the byte baseline is never a JSON
/// body that is smaller only because the key is missing.
fn full_chatgpt_request(
    model: &CodexModel,
    messages: &[Message],
    tools: &[ToolSpec],
    has_static_prefix: bool,
) -> Value {
    let mut request = ResponsesRequest::from_internal(
        "codex",
        Some("high"),
        ResponsesWire::ChatGpt,
        messages,
        tools,
        None,
        has_static_prefix,
    );
    request.prompt_cache_key = model.prompt_cache_key.clone();
    serde_json::to_value(request).unwrap()
}

#[tokio::test]
async fn codex_ws_sends_full_chinese_history_then_incremental_deltas() {
    let system = "系统提示：只用中文回答，并遵守工具调用约定。".to_string();
    let old_user = format!(
        "历史问题：{}",
        "请解释增量回放为什么不能重复发送全部历史。".repeat(20)
    );
    let old_answer = format!(
        "历史回答：{}",
        "因为服务端已保存上一轮响应，只发送新增输入即可。".repeat(20)
    );
    let hidden_reasoning = "内部推理只用于审计，绝不能进入任何请求".to_string();
    let first_user = "第一轮：请继续说明工具轮的增量输入。".to_string();
    let second_user = "第二轮：请调用 bash 验证。".to_string();
    let tool_output = "工具输出：done".to_string();
    assert!(
        old_user.len() > 1_000 && old_answer.len() > 1_000,
        "the history must be long enough for a full resend to be visible"
    );

    let tools = vec![ToolSpec {
        name: "bash".into(),
        description: "run".into(),
        parameters: json!({"type": "object", "properties": {"command": {"type": "string"}}}),
    }];
    let mut messages = vec![
        Message::System {
            content: system.clone(),
        },
        Message::User {
            content: old_user.clone(),
            images: vec![],
        },
        Message::Assistant(AssistantMessage {
            content: Some(old_answer.clone()),
            tool_calls: vec![],
            reasoning: Some(hidden_reasoning.clone()),
        }),
    ];
    messages.push(Message::User {
        content: first_user.clone(),
        images: vec![],
    });

    let (ws_url, _http_url, server) = fake_responses_server(vec![
        FakeReply::Ws(ws_text_reply("resp-1", "第一轮回复")),
        FakeReply::Ws(ws_function_call_reply("resp-2", "call-1", "bash", "{}")),
        FakeReply::Ws(ws_text_reply("resp-3", "第三轮回复")),
    ])
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        ws_url,
    );
    Model::set_request_session_id(&mut model, "ws-session-中文");

    // Turn 1: full history.
    let full1 = full_chatgpt_request(&model, &messages, &tools, false);
    let (reply1, _) = model.complete(&messages, &tools, None).await.unwrap();
    assert_eq!(reply1.content.as_deref(), Some("第一轮回复"));

    // Turn 2: the assistant answer plus one new user item.
    messages.push(Message::Assistant(reply1));
    messages.push(Message::User {
        content: second_user.clone(),
        images: vec![],
    });
    let full2 = full_chatgpt_request(&model, &messages, &tools, false);
    let (reply2, _) = model.complete(&messages, &tools, None).await.unwrap();
    assert_eq!(reply2.tool_calls.len(), 1);
    assert_eq!(reply2.tool_calls[0].id, "call-1");
    assert_eq!(reply2.tool_calls[0].name, "bash");

    // Turn 3: the tool call plus its function_call_output.
    messages.push(Message::Assistant(reply2));
    messages.push(Message::Tool {
        call_id: "call-1".into(),
        name: "bash".into(),
        content: tool_output.clone(),
        is_error: false,
        synthetic: false,
        images: vec![],
    });
    let full3 = full_chatgpt_request(&model, &messages, &tools, false);
    let (reply3, _) = model.complete(&messages, &tools, None).await.unwrap();
    assert_eq!(reply3.content.as_deref(), Some("第三轮回复"));

    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 3, "one WS request per turn, no retries");
    assert!(requests.iter().all(|request| request.ws));
    assert_ws_handshake(&requests[0].head);
    let frames = requests
        .iter()
        .map(|request| ws_request(&request.body))
        .collect::<Vec<_>>();

    // Turn 1: the complete long Chinese history, equivalent to the full
    // request the same model would send without incremental replay.
    assert_eq!(
        frames[0]["input"], full1["input"],
        "first WS frame must carry the full history"
    );
    assert_eq!(frames[0]["instructions"], full1["instructions"]);
    assert_eq!(frames[0]["tools"], full1["tools"]);
    assert_eq!(frames[0]["model"], full1["model"]);
    assert_eq!(frames[0]["reasoning"], full1["reasoning"]);
    eprintln!(
        "turn 1: ws_frame_bytes={} full_request_bytes={}",
        requests[0].body.len(),
        serde_json::to_vec(&full1).unwrap().len()
    );
    assert_no_previous_response(&frames[0], "the first request");
    for text in [&system, &old_user, &old_answer, &first_user] {
        assert!(
            requests[0].body.contains(text.as_str()),
            "first frame is missing history text of {} chars",
            text.chars().count()
        );
    }
    assert!(
        !requests[0].body.contains(&hidden_reasoning),
        "reasoning text must never enter a request"
    );

    // Turn 2: only the new user item plus the previous response id.
    let full2_input = full2["input"].as_array().unwrap();
    let delta2 = frames[1]["input"].as_array().unwrap();
    assert_eq!(frames[1]["previous_response_id"], json!("resp-1"));
    assert_eq!(delta2.len(), 1, "turn 2 must send only the new user item");
    assert_eq!(delta2[0]["role"], "user");
    assert_eq!(delta2[0]["content"][0]["text"], json!(second_user));
    assert_eq!(
        delta2.as_slice(),
        &full2_input[full2_input.len() - 1..],
        "the delta must be the tail of the equivalent full request"
    );
    assert!(
        !requests[1].body.contains(&old_answer),
        "turn 2 must not resend history"
    );

    // Turn 3: only the function_call_output for the previous tool call.
    let full3_input = full3["input"].as_array().unwrap();
    let delta3 = frames[2]["input"].as_array().unwrap();
    assert_eq!(frames[2]["previous_response_id"], json!("resp-2"));
    assert_eq!(
        delta3.len(),
        1,
        "the tool turn must send only function_call_output"
    );
    assert_eq!(delta3[0]["type"], "function_call_output");
    assert_eq!(delta3[0]["call_id"], "call-1");
    assert_eq!(delta3[0]["output"], json!(tool_output));
    assert_eq!(delta3.as_slice(), &full3_input[full3_input.len() - 1..]);
    assert!(
        !requests[2].body.contains(&second_user),
        "the tool turn must not resend history"
    );

    // Byte accounting: the incremental frames are a small fraction of the
    // equivalent full requests they extend.
    for (full, request, turn) in [
        (&full2, &requests[1], "turn 2"),
        (&full3, &requests[2], "tool turn"),
    ] {
        let full_bytes = serde_json::to_vec(full).unwrap().len();
        let delta_bytes = request.body.len();
        eprintln!("{turn}: ws_frame_bytes={delta_bytes} full_request_bytes={full_bytes}");
        assert!(
            delta_bytes * 2 < full_bytes,
            "{turn}: incremental frame {delta_bytes} B should be far below the equivalent full request {full_bytes} B"
        );
    }
}

#[tokio::test]
async fn codex_ws_prefix_rewrite_resends_the_full_request() {
    let prefix_a = format!("静态前缀甲：{}", "固定系统提示。".repeat(10));
    let prefix_b = format!("静态前缀乙：{}", "改写后的系统提示。".repeat(10));
    let first_question = "第一问：前缀保持不变时会复用响应。".to_string();
    let second_question = "第二问：前缀改写后应该怎么办？".to_string();
    let first_answer = "第一答：前缀改写后必须全量重发。".to_string();

    let tools = vec![ToolSpec {
        name: "bash".into(),
        description: "run".into(),
        parameters: json!({"type": "object", "properties": {"command": {"type": "string"}}}),
    }];
    let (ws_url, _http_url, server) = fake_responses_server(vec![
        FakeReply::Ws(ws_text_reply("resp-1", &first_answer)),
        FakeReply::Ws(ws_text_reply("resp-2", "第二答")),
    ])
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        ws_url,
    );
    Model::set_request_session_id(&mut model, "ws-prefix-session");

    let mut messages = vec![
        Message::System {
            content: prefix_a.clone(),
        },
        Message::User {
            content: first_question.clone(),
            images: vec![],
        },
    ];
    let full1 = full_chatgpt_request(&model, &messages, &tools, true);
    let (reply1, _) = model
        .complete_with_prefix(&messages, &tools, true, None)
        .await
        .unwrap();
    assert_eq!(reply1.content.as_deref(), Some(first_answer.as_str()));

    messages.push(Message::Assistant(reply1));
    messages.push(Message::User {
        content: second_question.clone(),
        images: vec![],
    });
    messages[0] = Message::System {
        content: prefix_b.clone(),
    };
    let full2 = full_chatgpt_request(&model, &messages, &tools, true);
    let (reply2, _) = model
        .complete_with_prefix(&messages, &tools, true, None)
        .await
        .unwrap();
    assert_eq!(reply2.content.as_deref(), Some("第二答"));

    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 2);
    let frames = requests
        .iter()
        .map(|request| ws_request(&request.body))
        .collect::<Vec<_>>();
    assert_eq!(frames[0]["input"][0]["role"], "developer");
    assert_eq!(frames[0]["input"][0]["content"][0]["text"], json!(prefix_a));
    assert_eq!(frames[0]["input"], full1["input"]);
    assert_no_previous_response(&frames[0], "the first request");

    assert_eq!(
        frames[1]["input"], full2["input"],
        "a rewritten static prefix must resend the full request"
    );
    assert_eq!(frames[1]["input"].as_array().unwrap().len(), 4);
    assert_eq!(frames[1]["input"][0]["content"][0]["text"], json!(prefix_b));
    assert_no_previous_response(&frames[1], "the prefix rewrite");
    assert!(
        !requests[1].body.contains(&prefix_a),
        "the stale static prefix must not be replayed"
    );
}

#[tokio::test]
async fn codex_ws_previous_response_not_found_falls_back_to_full_http_sse() {
    let system = "系统提示：回退时必须带上全部历史。".to_string();
    let old_user = format!("旧问题：{}", "这段中文历史不能在回退时丢失。".repeat(20));
    let first_answer = "第一轮回复".to_string();
    let second_question = "第二轮：上一轮响应已经不存在了怎么办？".to_string();
    let tools: Vec<ToolSpec> = vec![];

    let (ws_url, _http_url, server) = fake_responses_server(vec![
        FakeReply::Ws(ws_text_reply("resp-1", &first_answer)),
        FakeReply::WsClose(ws_error_reply(
            "previous_response_not_found",
            "Previous response was not found. Retrying the full request.",
        )),
        FakeReply::HttpSse(sse_reply("回退成功")),
    ])
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        ws_url,
    );
    Model::set_request_session_id(&mut model, "ws-fallback-session");

    let mut messages = vec![
        Message::System {
            content: system.clone(),
        },
        Message::User {
            content: old_user.clone(),
            images: vec![],
        },
    ];
    let mut deltas = Vec::new();
    let (reply1, _) = model
        .complete(
            &messages,
            &tools,
            Some(&mut |kind, text| {
                deltas.push((kind, text.to_owned()));
            }),
        )
        .await
        .unwrap();
    assert_eq!(reply1.content.as_deref(), Some(first_answer.as_str()));

    messages.push(Message::Assistant(reply1));
    messages.push(Message::User {
        content: second_question.clone(),
        images: vec![],
    });
    let full2 = full_chatgpt_request(&model, &messages, &tools, false);
    let (reply2, _) = model
        .complete(
            &messages,
            &tools,
            Some(&mut |kind, text| {
                deltas.push((kind, text.to_owned()));
            }),
        )
        .await
        .unwrap();
    assert_eq!(reply2.content.as_deref(), Some("回退成功"));
    assert_eq!(
        deltas,
        [
            (ModelDeltaKind::Content, first_answer.clone()),
            (ModelDeltaKind::Content, "回退成功".to_string()),
        ],
        "the failed WS attempt must not stream a delta before the HTTP fallback"
    );

    let requests = server.await.unwrap();
    assert_eq!(
        requests.len(),
        3,
        "WS turn 1, the WS turn-2 error, then the HTTP SSE fallback"
    );
    assert!(requests[0].ws && requests[1].ws);
    assert!(
        !requests[2].ws,
        "previous_response_not_found must fall back to the same-address HTTP SSE"
    );
    assert_ws_handshake(&requests[0].head);

    let turn2 = ws_request(&requests[1].body);
    assert_eq!(turn2["previous_response_id"], json!("resp-1"));
    assert_eq!(
        turn2["input"].as_array().unwrap().len(),
        1,
        "turn 2 starts incremental before the server rejects the response id"
    );

    assert!(
        requests[2].head.starts_with("POST /responses HTTP/1.1"),
        "the fallback must POST the same path: {}",
        requests[2].head
    );
    let fallback: Value = serde_json::from_str(&requests[2].body).unwrap();
    assert_eq!(fallback["store"], json!(false));
    assert_eq!(
        fallback["input"], full2["input"],
        "the fallback must carry the complete history"
    );
    assert_no_previous_response(&fallback, "the HTTP fallback");
    assert!(
        requests[2].body.contains(&old_user),
        "the fallback lost the long Chinese history"
    );
    assert!(requests[2].body.contains(&second_question));
}

#[tokio::test]
async fn codex_ws_disconnect_after_a_delta_is_not_replayed() {
    let question = "问题：如果流在中途断开，会发生什么？".to_string();
    let tools: Vec<ToolSpec> = vec![];
    let (ws_url, _http_url, server) = fake_responses_server(vec![FakeReply::WsDrop(vec![
        json!({"type": "response.created", "response": {"id": "resp-1"}}),
        json!({"type": "response.output_text.delta", "delta": "断流前半段"}),
    ])])
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        ws_url,
    );
    Model::set_request_session_id(&mut model, "ws-disconnect-session");

    let messages = [Message::User {
        content: question,
        images: vec![],
    }];
    let mut deltas = Vec::new();
    let error = model
        .complete(
            &messages,
            &tools,
            Some(&mut |kind, text| {
                deltas.push((kind, text.to_owned()));
            }),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("completed"),
        "unexpected disconnect error: {error:#}"
    );
    assert_eq!(
        deltas,
        [(ModelDeltaKind::Content, "断流前半段".to_string())],
        "the visible delta must be emitted exactly once"
    );

    let requests = server.await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "a disconnect after a visible delta must not replay the request"
    );
    assert!(requests[0].ws);
    ws_request(&requests[0].body);
}

/// Independent-review counterexample: rebinding the session identity on the
/// same model, and a disk login that switches the ChatGPT account, must both
/// start a NEW WebSocket handshake and send the full history. The old socket
/// must never receive another request.
#[tokio::test]
async fn codex_ws_identity_change_reconnects_and_replays_full() {
    let first = "第一问：同一个模型内换会话会怎样？".to_string();
    let second = "第二问：换账号之后呢？".to_string();
    let third = "第三问：旧连接还会收到请求吗？".to_string();
    let (ws_url, _http_url, server) = fake_responses_server(vec![
        FakeReply::Ws(ws_text_reply("resp-1", "答一")),
        FakeReply::Ws(ws_text_reply("resp-2", "答二")),
        FakeReply::Ws(ws_text_reply("resp-3", "答三")),
    ])
    .await;
    let temp = tempfile::tempdir().unwrap();
    let auth_path = temp.path().join("auth.json");
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(auth_path.clone()),
        ws_url,
    );
    Model::set_request_session_id(&mut model, "ws-identity-session");

    let mut messages = vec![Message::User {
        content: first,
        images: vec![],
    }];
    let full1 = full_chatgpt_request(&model, &messages, &[], false);
    let (reply1, _) = model.complete(&messages, &[], None).await.unwrap();
    assert_eq!(reply1.content.as_deref(), Some("答一"));

    // Same model, new session identity: full request on a fresh handshake.
    Model::set_request_session_id(&mut model, "ws-identity-session-2");
    messages.push(Message::Assistant(reply1));
    messages.push(Message::User {
        content: second,
        images: vec![],
    });
    let full2 = full_chatgpt_request(&model, &messages, &[], false);
    let (reply2, _) = model.complete(&messages, &[], None).await.unwrap();
    assert_eq!(reply2.content.as_deref(), Some("答二"));

    // A disk login for another account reaches the same model: handshake
    // again with that account and replay everything.
    std::fs::write(
        &auth_path,
        format!(
            r#"{{"tokens":{{"id_token":"new-id","access_token":"new-access","refresh_token":"new-refresh","account_id":"new-account"}},"last_refresh":"{}"}}"#,
            chrono::Utc::now().to_rfc3339(),
        ),
    )
    .unwrap();
    messages.push(Message::Assistant(reply2));
    messages.push(Message::User {
        content: third,
        images: vec![],
    });
    let full3 = full_chatgpt_request(&model, &messages, &[], false);
    let (reply3, _) = model.complete(&messages, &[], None).await.unwrap();
    assert_eq!(reply3.content.as_deref(), Some("答三"));

    let requests = server.await.unwrap();
    assert_eq!(
        requests.len(),
        3,
        "one request per turn; the superseded sockets stay silent"
    );
    assert_eq!(
        requests
            .iter()
            .map(|request| request.connection)
            .collect::<Vec<_>>(),
        [0, 1, 2],
        "each identity change must open a new handshake, not reuse the old socket"
    );
    for (index, full) in [(0, &full1), (1, &full2), (2, &full3)] {
        let frame = ws_request(&requests[index].body);
        assert_eq!(
            frame["input"],
            full["input"],
            "turn {} must send the full history after an identity change",
            index + 1
        );
        assert_no_previous_response(&frame, "an identity change");
    }
    assert!(
        requests[2]
            .head
            .to_ascii_lowercase()
            .contains("chatgpt-account-id: new-account"),
        "the switched account must handshake with its own credentials: {}",
        requests[2].head
    );
}

/// Independent-review counterexample: a delta-free provider overload on the WS
/// wire is retryable by the existing classification, so the turn must continue
/// as the full-history HTTP SSE request instead of failing or replaying.
#[tokio::test]
async fn codex_ws_delta_free_overload_falls_back_to_full_http_sse() {
    let question = "问题：WS 先返回过载错误时怎么办？".to_string();
    let (ws_url, _http_url, server) = fake_responses_server(vec![
        FakeReply::WsClose(ws_overloaded_reply()),
        FakeReply::HttpSse(sse_reply("过载回退成功")),
    ])
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        ws_url,
    );
    Model::set_request_session_id(&mut model, "ws-overload-session");

    let messages = [Message::User {
        content: question,
        images: vec![],
    }];
    let full = full_chatgpt_request(&model, &messages, &[], false);
    let mut deltas = Vec::new();
    let (message, _) = model
        .complete(
            &messages,
            &[],
            Some(&mut |kind, text| {
                deltas.push((kind, text.to_owned()));
            }),
        )
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("过载回退成功"));
    assert_eq!(
        deltas,
        [(ModelDeltaKind::Content, "过载回退成功".to_string())],
        "a delta-free overload must fall back without failing or duplicating"
    );

    let requests = server.await.unwrap();
    assert_eq!(
        requests.len(),
        2,
        "one delta-free WS attempt, then the full HTTP SSE fallback"
    );
    assert!(requests[0].ws && !requests[1].ws);
    let ws_frame = ws_request(&requests[0].body);
    assert_eq!(
        ws_frame["input"], full["input"],
        "the overloaded WS attempt starts from the full history"
    );
    assert!(
        requests[1].head.starts_with("POST /responses HTTP/1.1"),
        "the overload fallback must POST the same path: {}",
        requests[1].head
    );
    let fallback: Value = serde_json::from_str(&requests[1].body).unwrap();
    assert_eq!(
        fallback["input"], full["input"],
        "the overload fallback must carry the full history"
    );
    assert_no_previous_response(&fallback, "the overload fallback");
}

/// Oracle blocker: a completed response whose `response.output` is the only
/// place carrying the assistant text and function call (no deltas and no
/// `response.output_item.done`) must still produce that message instead of an
/// empty success.
#[tokio::test]
async fn codex_ws_recovers_completed_terminal_output_without_deltas() {
    let text_item = json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": "完整文本"}],
    });
    let call_item = json!({
        "type": "function_call",
        "name": "bash",
        "arguments": "{}",
        "call_id": "call-1",
    });
    let (ws_url, _http_url, server) = fake_responses_server(vec![FakeReply::Ws(vec![
        json!({"type": "response.created", "response": {"id": "resp-1"}}),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp-1",
                "output": [text_item, call_item],
                "usage": {"input_tokens": 10, "output_tokens": 5},
            },
        }),
    ])])
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        ws_url,
    );
    Model::set_request_session_id(&mut model, "ws-terminal-output-session");

    let messages = [Message::User {
        content: "问题：只看 response.output 时怎么恢复？".into(),
        images: vec![],
    }];
    let mut deltas = Vec::new();
    let (message, usage) = model
        .complete(
            &messages,
            &[],
            Some(&mut |kind, text| {
                deltas.push((kind, text.to_owned()));
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        message.content.as_deref(),
        Some("完整文本"),
        "terminal response.output text must not be lost"
    );
    assert_eq!(message.tool_calls.len(), 1);
    assert_eq!(message.tool_calls[0].id, "call-1");
    assert_eq!(message.tool_calls[0].name, "bash");
    assert_eq!(message.tool_calls[0].arguments, "{}");
    assert!(deltas.is_empty(), "terminal-output recovery emits no delta");
    assert_eq!(usage.unwrap().input_tokens, 10);

    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 1);
    ws_request(&requests[0].body);
}

/// Oracle blocker: `previous_response_not_found` nested inside
/// `response.failed.response.error.code` must trigger the same complete HTTP
/// SSE fallback as the top-level `error.code` shape.
#[tokio::test]
async fn codex_ws_nested_previous_response_not_found_falls_back_to_full_sse() {
    let first_answer = "第一轮回复".to_string();
    let second_user = "第二问：嵌套错误也要回退".to_string();
    let (ws_url, _http_url, server) = fake_responses_server(vec![
        FakeReply::Ws(ws_text_reply("resp-1", &first_answer)),
        FakeReply::WsClose(vec![json!({
            "type": "response.failed",
            "response": {
                "error": {
                    "code": "previous_response_not_found",
                    "message": "Previous response was not found.",
                },
            },
        })]),
        FakeReply::HttpSse(sse_reply("嵌套回退成功")),
    ])
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        ws_url,
    );
    Model::set_request_session_id(&mut model, "ws-nested-error-session");

    let mut messages = vec![Message::User {
        content: "第一问".into(),
        images: vec![],
    }];
    let (reply1, _) = model.complete(&messages, &[], None).await.unwrap();
    assert_eq!(reply1.content.as_deref(), Some(first_answer.as_str()));
    messages.push(Message::Assistant(reply1));
    messages.push(Message::User {
        content: second_user,
        images: vec![],
    });
    let full2 = full_chatgpt_request(&model, &messages, &[], false);

    let (reply2, _) = model.complete(&messages, &[], None).await.unwrap();
    assert_eq!(reply2.content.as_deref(), Some("嵌套回退成功"));

    let requests = server.await.unwrap();
    assert_eq!(
        requests.len(),
        3,
        "WS turn 1, the nested WS error, then the full HTTP SSE fallback"
    );
    assert!(requests[0].ws && requests[1].ws && !requests[2].ws);
    let turn2 = ws_request(&requests[1].body);
    assert_eq!(turn2["previous_response_id"], json!("resp-1"));
    let fallback: Value = serde_json::from_str(&requests[2].body).unwrap();
    assert_eq!(
        fallback["input"], full2["input"],
        "the nested error fallback must carry the full history"
    );
    assert_no_previous_response(&fallback, "the nested error fallback");
}

/// Oracle blocker: after the HTTP SSE fallback has already streamed text, a
/// malformed event must fail the turn instead of silently re-sending the
/// idempotent request and duplicating the visible fragment.
#[tokio::test]
async fn codex_ws_fallback_sse_bad_json_after_text_is_not_replayed() {
    let first_answer = "第一轮回复".to_string();
    let bad_sse = format!(
        "data: {}\n\ndata: {{not-json}}\n\n",
        json!({"type": "response.output_text.delta", "delta": "回退前半段"})
    );
    let (ws_url, _http_url, server) = fake_responses_server(vec![
        FakeReply::Ws(ws_text_reply("resp-1", &first_answer)),
        FakeReply::WsClose(ws_error_reply(
            "previous_response_not_found",
            "Previous response was not found.",
        )),
        FakeReply::HttpSse(bad_sse),
    ])
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        ws_url,
    );
    Model::set_request_session_id(&mut model, "ws-bad-json-session");

    let mut messages = vec![Message::User {
        content: "第一问".into(),
        images: vec![],
    }];
    let (reply1, _) = model.complete(&messages, &[], None).await.unwrap();
    messages.push(Message::Assistant(reply1));
    messages.push(Message::User {
        content: "第二问：回退后坏帧不能重发".into(),
        images: vec![],
    });

    let mut deltas = Vec::new();
    let error = model
        .complete(
            &messages,
            &[],
            Some(&mut |kind, text| {
                deltas.push((kind, text.to_owned()));
            }),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("cannot decode"),
        "unexpected fallback error: {error:#}"
    );
    assert_eq!(
        deltas,
        [(ModelDeltaKind::Content, "回退前半段".to_string())],
        "the visible fallback fragment must be emitted exactly once"
    );

    let requests = server.await.unwrap();
    assert_eq!(
        requests.len(),
        3,
        "no automatic resend after the fallback already streamed text"
    );
}

/// Second-round review regression: `output_item.done` is a partial view. A
/// commentary message A plus a text delta A, a terminal response carrying
/// messages A and B, an independent reasoning item and calls C1/C2, and done
/// carrying A and only C1 must return content AB and both calls exactly once.
/// B is the second assistant text, not reasoning, so the reasoning item must
/// not be needed to complete the content.
#[tokio::test]
async fn codex_ws_reconciles_commentary_done_with_terminal_output() {
    let commentary = json!({
        "type": "message",
        "role": "assistant",
        "phase": "commentary",
        "content": [{"type": "output_text", "text": "A"}],
    });
    let message_a = json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": "A"}],
    });
    let message_b = json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": "B"}],
    });
    let reasoning = json!({
        "type": "reasoning",
        "summary": [{"type": "summary_text", "text": "not answer text"}],
    });
    let call = |id: &str, arguments: &str| {
        json!({
            "type": "function_call",
            "name": "bash",
            "arguments": arguments,
            "call_id": id,
        })
    };
    let (ws_url, _http_url, server) = fake_responses_server(vec![FakeReply::Ws(vec![
        json!({"type": "response.created", "response": {"id": "resp-1"}}),
        json!({"type": "response.output_text.delta", "delta": "A"}),
        json!({"type": "response.output_item.done", "item": commentary}),
        json!({"type": "response.output_item.done", "item": call("call-1", "{}")}),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp-1",
                "output": [
                    message_a,
                    reasoning,
                    message_b,
                    call("call-1", "{}"),
                    call("call-2", "{\"n\":2}"),
                ],
                "usage": {"input_tokens": 10, "output_tokens": 5},
            },
        }),
    ])])
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        ws_url,
    );
    Model::set_request_session_id(&mut model, "ws-reconcile-session");

    let messages = [Message::User {
        content: "问题：done 只是终态的一部分时怎么合并？".into(),
        images: vec![],
    }];
    let mut deltas = Vec::new();
    let (message, _) = model
        .complete(
            &messages,
            &[],
            Some(&mut |kind, text| {
                deltas.push((kind, text.to_owned()));
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        message.content.as_deref(),
        Some("AB"),
        "B is assistant text completed from the terminal output"
    );
    assert_eq!(
        message
            .tool_calls
            .iter()
            .map(|call| (call.id.as_str(), call.arguments.as_str()))
            .collect::<Vec<_>>(),
        [("call-1", "{}"), ("call-2", "{\"n\":2}")],
        "terminal calls win without duplicating the done call"
    );
    assert_eq!(
        deltas,
        [(ModelDeltaKind::Content, "A".to_string())],
        "no duplicate delta; the missing B may be backfilled without one"
    );

    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 1);
    ws_request(&requests[0].body);
}

/// Second-round review regression: the WS handshake succeeds and the server
/// receives a real image-bearing frame, then returns a 403 image-rejection
/// error event. With no delta the turn must fall back to the full SSE request,
/// whose HTTP 403 carries the typed ImageRejection for one-shot recovery.
#[tokio::test]
async fn codex_ws_image_rejection_event_falls_back_to_full_sse() {
    let temp = tempfile::tempdir().unwrap();
    let image = stored_test_image(temp.path(), b"\x89PNG\r\n\x1a\nimage");
    let http_body = r#"{"error":{"message":"image input is not supported"}}"#;
    let (ws_url, _http_url, server) = fake_responses_server(vec![
        FakeReply::Ws(vec![json!({
            "type": "error",
            "status": 403,
            "error": {"message": "image rejected"},
        })]),
        FakeReply::Http {
            status: 403,
            body: http_body.to_string(),
        },
    ])
    .await;
    let mut model = CodexModel::with_endpoint(
        crate::codex_auth::CodexAuth::test_auth(temp.path().join("auth.json")),
        ws_url,
    )
    .with_image_store(temp.path().to_path_buf())
    .with_vision(true);
    Model::set_request_session_id(&mut model, "ws-image-rejection-session");

    let messages = [Message::User {
        content: "what is this?".into(),
        images: vec![image.clone()],
    }];
    let mut deltas = Vec::new();
    let error = model
        .complete(
            &messages,
            &[],
            Some(&mut |kind, text| {
                deltas.push((kind, text.to_owned()));
            }),
        )
        .await
        .unwrap_err();
    let rejection = crate::model::image_rejection(&error).expect("typed image rejection");
    assert_eq!(rejection.status, reqwest::StatusCode::FORBIDDEN);
    assert_eq!(rejection.diagnostic, http_body);
    assert_eq!(rejection.hashes, vec![image.hash.clone()]);
    assert!(deltas.is_empty(), "the rejection event streams no delta");

    let requests = server.await.unwrap();
    assert_eq!(
        requests.len(),
        2,
        "one real WS frame exchange, then the full HTTP SSE request"
    );
    assert!(requests[0].ws && !requests[0].body.is_empty());
    assert!(
        requests[0].body.contains("input_image"),
        "the WS frame must carry the real image"
    );
    assert!(!requests[1].ws);
    let fallback: Value = serde_json::from_str(&requests[1].body).unwrap();
    assert_eq!(
        fallback["input"][0]["content"][1]["type"], "input_image",
        "the fallback must replay the image it was given"
    );
    assert_no_previous_response(&fallback, "the image-rejection fallback");
}
