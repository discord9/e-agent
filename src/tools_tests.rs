use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::agent::BACKGROUND_REMINDER;
use crate::config::SandboxPolicy;

fn web_search(endpoint: String) -> WebSearch {
    WebSearch::for_test("test-api-key".into(), endpoint, Duration::from_secs(1))
}

fn http_response(status: &str, body: impl AsRef<[u8]>) -> Vec<u8> {
    let body = body.as_ref();
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn empty_captured() -> Captured {
    Captured {
        bytes: Vec::new(),
        tail: Vec::new(),
        total: 0,
        truncated: false,
        full: Vec::new(),
    }
}

fn redirect_response(location: &str) -> Vec<u8> {
    format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    let header_end = loop {
        let count = socket.read(&mut buffer).await.unwrap();
        assert!(count > 0, "client closed before completing its request");
        request.extend_from_slice(&buffer[..count]);
        if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers = std::str::from_utf8(&request[..header_end]).unwrap();
    let content_length = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap()
        .parse::<usize>()
        .unwrap();
    while request.len() < header_end + content_length {
        let count = socket.read(&mut buffer).await.unwrap();
        assert!(count > 0, "client closed before sending its request body");
        request.extend_from_slice(&buffer[..count]);
    }
    request
}

async fn web_server(
    response: Vec<u8>,
    delay: Duration,
) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/context", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_http_request(&mut socket).await;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let _ = socket.write_all(&response).await;
        request
    });
    (endpoint, task)
}

#[test]
fn request_user_input_schema_and_validation_are_strict() {
    let tool = RequestUserInput;
    let spec = tool.spec();
    assert_eq!(spec.name, "request_user_input");
    assert_eq!(spec.parameters["properties"]["questions"]["type"], "array");
    // A blocking call may ask a batch of questions; the cap keeps one call
    // from turning into a 50-card survey a human must clear.
    assert_eq!(spec.parameters["properties"]["questions"]["minItems"], 1);
    assert_eq!(spec.parameters["properties"]["questions"]["maxItems"], 8);
    assert_eq!(spec.parameters["properties"]["async"]["type"], "boolean");
    for args in [
        "{}",
        r#"{"questions":[]}"#,
        r#"{"questions":[{"id":"","prompt":"ok"}]}"#,
        r#"{"questions":[{"id":"a/b","prompt":"ok"}]}"#,
        r#"{"questions":[{"id":"a","prompt":""}]}"#,
        // Question ids are the identity of an answer, so they must be unique.
        r#"{"questions":[{"id":"a","prompt":"ok"},{"id":"a","prompt":"no"}]}"#,
        // `async` is optional and strictly boolean; unknown keys stay fatal.
        r#"{"async":"yes","questions":[{"id":"a","prompt":"ok"}]}"#,
        r#"{"async":null,"questions":[{"id":"a","prompt":"ok"}]}"#,
        r#"{"mode":true,"questions":[{"id":"a","prompt":"ok"}]}"#,
    ] {
        assert!(
            parse_questions(args).is_err(),
            "accepted invalid arguments: {args}"
        );
    }
    let parsed = parse_questions(r#"{"questions":[{"id":"ask_1","prompt":"Need it?"}]}"#).unwrap();
    assert_eq!(parsed.questions.len(), 1);
    assert_eq!(parsed.questions[0].id, "ask_1");
    assert_eq!(parsed.questions[0].prompt, "Need it?");
    assert!(!parsed.is_async);
    let parsed =
        parse_questions(r#"{"async":true,"questions":[{"id":"ask_1","prompt":"Need it?"}]}"#)
            .unwrap();
    assert_eq!(parsed.questions[0].id, "ask_1");
    assert!(parsed.is_async);
    let parsed =
        parse_questions(r#"{"async":false,"questions":[{"id":"ask_1","prompt":"Need it?"}]}"#)
            .unwrap();
    assert!(!parsed.is_async);
}

/// A blocking call may ask SEVERAL questions — each one becomes its own card —
/// while an asynchronous call must keep asking exactly one: its answer arrives
/// later as a single user message quoting one question.
#[test]
fn request_user_input_asks_a_batch_but_async_stays_one_at_a_time() {
    let parsed = parse_questions(
        r#"{"questions":[{"id":"region","prompt":"部署区域？"},{"id":"env","prompt":"环境？","options":[{"id":"prod","label":"生产"}]}]}"#,
    )
    .expect("a two-question call parses");
    assert!(!parsed.is_async);
    assert_eq!(parsed.questions.len(), 2);
    assert_eq!(parsed.questions[0].id, "region");
    assert_eq!(parsed.questions[0].prompt, "部署区域？");
    assert!(parsed.questions[0].options.is_empty());
    assert_eq!(parsed.questions[1].id, "env");
    assert_eq!(parsed.questions[1].options.len(), 1);
    assert!(parsed.questions[1].free_text, "options stay suggestions");

    // `async` is one question at a time, and the error says so.
    let error = match parse_questions(
        r#"{"async":true,"questions":[{"id":"a","prompt":"A?"},{"id":"b","prompt":"B?"}]}"#,
    ) {
        Ok(_) => panic!("async must reject a batch"),
        Err(error) => error,
    };
    assert!(error.contains("one at a time"), "{error}");
    assert!(
        parse_questions(
            r#"{"async":true,"questions":[{"id":"a","prompt":"A?"},{"id":"b","prompt":"B?"}]}"#
        )
        .is_err()
    );

    // The cap is enforced with a clear message, not a silent truncation.
    let questions = (0..9)
        .map(|index| format!(r#"{{"id":"q{index}","prompt":"Q{index}?"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let error = match parse_questions(&format!(r#"{{"questions":[{questions}]}}"#)) {
        Ok(_) => panic!("nine questions must be rejected"),
        Err(error) => error,
    };
    assert!(error.contains("at most 8"), "{error}");
}

#[test]
fn request_user_input_options_schema_and_validation_are_strict() {
    let tool = RequestUserInput;
    let spec = tool.spec();
    let questions = &spec.parameters["properties"]["questions"];
    assert_eq!(questions["maxItems"], 8);
    let options = &questions["items"]["properties"]["options"];
    assert_eq!(options["type"], "array");
    assert_eq!(options["minItems"], 1);
    assert_eq!(options["items"]["type"], "object");
    assert_eq!(options["items"]["additionalProperties"], false);
    assert_eq!(
        options["items"]["required"],
        serde_json::json!(["id", "label"])
    );
    assert_eq!(
        options["items"]["properties"]["description"]["type"],
        "string"
    );
    // The description must state the suggestion / typed-answer contract.
    let described = options["description"].as_str().unwrap();
    assert!(
        described.contains("Suggested choices")
            && described.contains("`id`")
            && described.contains("their own words"),
        "options description: {described}"
    );

    let parsed = parse_questions(
        r#"{"questions":[{"id":"perm","prompt":"Allow?","options":[
            {"id":"allow-once","label":"允许一次","description":"仅此一次"},
            {"id":"deny","label":"拒绝"}]}]}"#,
    )
    .unwrap();
    assert_eq!(parsed.questions[0].options.len(), 2);
    assert_eq!(parsed.questions[0].options[0].id, "allow-once");
    assert_eq!(parsed.questions[0].options[0].label, "允许一次");
    assert_eq!(
        parsed.questions[0].options[0].description.as_deref(),
        Some("仅此一次")
    );
    assert_eq!(parsed.questions[0].options[1].id, "deny");
    assert_eq!(parsed.questions[0].options[1].description, None);
    assert!(
        parse_questions(r#"{"questions":[{"id":"name","prompt":"Your name?"}]}"#)
            .unwrap()
            .questions[0]
            .options
            .is_empty()
    );

    for args in [
        // duplicate option ids
        r#"{"questions":[{"id":"q","prompt":"p","options":[{"id":"a","label":"A"},{"id":"a","label":"B"}]}]}"#,
        // empty ids
        r#"{"questions":[{"id":"q","prompt":"p","options":[{"id":"","label":"A"}]}]}"#,
        r#"{"questions":[{"id":"q","prompt":"p","options":[{"id":"  ","label":"A"}]}]}"#,
        // empty labels
        r#"{"questions":[{"id":"q","prompt":"p","options":[{"id":"a","label":""}]}]}"#,
        r#"{"questions":[{"id":"q","prompt":"p","options":[{"id":"a","label":" "}]}]}"#,
        // schema violations: empty list, missing label, extra field,
        // non-string description, non-object option
        r#"{"questions":[{"id":"q","prompt":"p","options":[]}]}"#,
        r#"{"questions":[{"id":"q","prompt":"p","options":[{"id":"a"}]}]}"#,
        r#"{"questions":[{"id":"q","prompt":"p","options":[{"id":"a","label":"A","extra":1}]}]}"#,
        r#"{"questions":[{"id":"q","prompt":"p","options":[{"id":"a","label":"A","description":2}]}]}"#,
        r#"{"questions":[{"id":"q","prompt":"p","options":[{"id":"a","label":"A"},"b"]}]}"#,
        r#"{"questions":[{"id":"q","prompt":"p","options":{}}]}"#,
    ] {
        assert!(
            parse_questions(args).is_err(),
            "accepted invalid options: {args}"
        );
    }
    let error = match parse_questions(
        r#"{"questions":[{"id":"q","prompt":"p","options":[{"id":"dup","label":"A"},{"id":"dup","label":"B"}]}]}"#,
    ) {
        Ok(_) => panic!("duplicate option ids must be rejected"),
        Err(error) => error,
    };
    assert!(error.contains("unique") && error.contains("dup"), "{error}");
}

#[test]
fn request_user_input_is_not_in_common_builtins() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let (tools, _) = builtins_with_web_search(
        workspace.clone(),
        None,
        None,
        SandboxPolicy::fixed(None),
        false,
        None,
        None,
    );
    assert!(
        !tools
            .iter()
            .any(|tool| tool.spec().name == "request_user_input")
    );
    let background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
    let tools = builtins_with_background(
        workspace,
        background,
        SandboxPolicy::fixed(None),
        false,
        true,
        Some("sub".into()),
    );
    assert!(
        !tools
            .iter()
            .any(|tool| tool.spec().name == "request_user_input")
    );
}

/// The session-link verbs are MAIN-AGENT ONLY, and they are installed by the
/// root session construction, not by the common builtins: a link is what the
/// PR watcher turns into an automatic model turn, so a writable subagent that
/// could link a PR could schedule turns of its own. A read-only root keeps the
/// read verb only.
#[test]
fn session_link_verbs_are_root_session_only() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let names = |tools: &[Box<dyn Tool>]| -> Vec<String> {
        tools.iter().map(|tool| tool.spec().name).collect()
    };
    let links = ["link_ref", "unlink_ref", "list_refs"];

    // The child path: `delegate`/`btw`/`fork` build exactly this, and it
    // carries none of the three — writable and read-only alike.
    for read_only in [false, true] {
        let background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
        let tools = builtins_with_background(
            workspace.clone(),
            background,
            SandboxPolicy::fixed(None),
            read_only,
            true,
            Some("sub-refs".into()),
        );
        let names = names(&tools);
        for link in links {
            assert!(
                !names.iter().any(|name| name == link),
                "a subagent must never get {link}: {names:?}"
            );
        }
    }

    // The root construction installs them next to the other main-only tools.
    let (mut tools, _) = builtins_with_web_search(
        workspace.clone(),
        None,
        None,
        SandboxPolicy::fixed(None),
        false,
        None,
        None,
    );
    let common = names(&tools);
    assert!(
        !links
            .iter()
            .any(|link| common.iter().any(|name| name == link)),
        "the common builtins must not carry a link verb: {common:?}"
    );
    add_root_ref_tools(&mut tools, false);
    assert_eq!(
        names(&tools)[common.len()..],
        links,
        "a writable root gets all three"
    );

    let (mut read_only, _) = builtins_with_web_search(
        workspace,
        None,
        None,
        SandboxPolicy::fixed(None),
        true,
        None,
        None,
    );
    let common = names(&read_only).len();
    add_root_ref_tools(&mut read_only, true);
    assert_eq!(
        names(&read_only)[common..],
        ["list_refs"],
        "a read-only root keeps the read verb only"
    );
}

#[test]
fn web_search_spec_exposes_only_query() {
    assert_eq!(
            WebSearch::new("key".into()).spec(),
            ToolSpec {
                name: "web_search".into(),
                description: "Search public web documentation and code examples. Never include secrets, private source code, internal URLs, or personal data in the query.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "A specific public-web research query."
                        }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }),
            }
        );
}

/// The always-on runner-intercepted tools are registered on EVERY session:
/// main, read-only main (with and without a sandbox), and subagent builds.
#[test]
fn request_compaction_registered_for_main_read_only_and_subagent_builds() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let names = |tools: Vec<Box<dyn Tool>>| -> Vec<String> {
        let mut names: Vec<String> = tools.iter().map(|tool| tool.spec().name).collect();
        names.sort();
        names
    };

    // Main build (no key, no sandbox).
    let (tools, _) = builtins_with_web_search(
        workspace.clone(),
        None,
        None,
        SandboxPolicy::fixed(None),
        false,
        None,
        None,
    );
    let main_names = names(tools);
    assert!(main_names.contains(&"request_compaction".to_string()));
    assert!(main_names.contains(&"get_context_usage".to_string()));
    assert!(main_names.contains(&"read_output".to_string()));
    assert!(main_names.contains(&"history".to_string()));

    // Read-only main build without a sandbox (fail-closed bash).
    let (tools, _) = builtins_with_web_search(
        workspace.clone(),
        None,
        None,
        SandboxPolicy::fixed(None),
        true,
        None,
        None,
    );
    let n = names(tools);
    assert!(n.contains(&"request_compaction".to_string()), "{n:?}");
    assert!(n.contains(&"get_context_usage".to_string()), "{n:?}");
    assert!(n.contains(&"read_output".to_string()), "{n:?}");
    assert!(n.contains(&"history".to_string()), "{n:?}");

    // Subagent build (shared background registry).
    let background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
    let sub = builtins_with_background(
        workspace.clone(),
        background.clone(),
        SandboxPolicy::fixed(None),
        false,
        true,
        Some("sub-1".into()),
    );
    let sub_names = names(sub);
    assert!(sub_names.contains(&"request_compaction".to_string()));
    assert!(sub_names.contains(&"get_context_usage".to_string()));
    assert!(sub_names.contains(&"read_output".to_string()));
    assert!(sub_names.contains(&"history".to_string()));

    // Read-only subagent build.
    let sub_ro = builtins_with_background(
        workspace,
        background,
        SandboxPolicy::fixed(None),
        true,
        true,
        Some("sub-2".into()),
    );
    let sub_ro_names = names(sub_ro);
    assert!(sub_ro_names.contains(&"request_compaction".to_string()));
    assert!(sub_ro_names.contains(&"get_context_usage".to_string()));
    assert!(sub_ro_names.contains(&"read_output".to_string()));
    assert!(sub_ro_names.contains(&"history".to_string()));

    // The schema is CLOSED and the tool is read-only by construction: its
    // spec declares exactly ref/offset/limit with additionalProperties
    // false and a required ref.
    let (tools, _) = builtins_with_web_search(
        Workspace::new(temp.path()).unwrap(),
        None,
        None,
        SandboxPolicy::fixed(None),
        false,
        None,
        None,
    );
    let spec = tools
        .iter()
        .find(|tool| tool.spec().name == "read_output")
        .unwrap()
        .spec();
    assert_eq!(spec.parameters["additionalProperties"], false);
    assert_eq!(spec.parameters["required"], json!(["ref"]));
    let properties = spec.parameters["properties"].as_object().unwrap();
    let mut keys: Vec<&String> = properties.keys().collect();
    keys.sort();
    assert_eq!(keys, vec!["limit", "offset", "ref"]);
}

#[test]
fn web_search_registration_requires_a_nonempty_key() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let local_tools = vec![
        "read_file".to_string(),
        "read_image".to_string(),
        "compare_images".to_string(),
        "write_file".to_string(),
        "edit_file".to_string(),
        "notes".to_string(),
        "get_background_tasks".to_string(),
        "cancel_background_task".to_string(),
        "bash".to_string(),
        "get_goal".to_string(),
        "update_goal".to_string(),
        "request_compaction".to_string(),
        "get_context_usage".to_string(),
        "read_output".to_string(),
        "history".to_string(),
    ];
    // A blank search credential registers no web tool at all: the local
    // `web_fetch` rides the search opt-in and does not stand alone.
    for key in [None, Some(WebSearchSource::Exa("   ".into()))] {
        let (tools, _) = builtins_with_web_search(
            workspace.clone(),
            key,
            Some(WebFetchSource::Local),
            SandboxPolicy::fixed(None),
            false,
            None,
            None,
        );
        let names: Vec<String> = tools.iter().map(|tool| tool.spec().name).collect();
        assert_eq!(names, local_tools);
    }
    let (tools, _) = builtins_with_web_search(
        workspace,
        Some(WebSearchSource::Exa(" key ".into())),
        Some(WebFetchSource::Local),
        SandboxPolicy::fixed(None),
        false,
        None,
        None,
    );
    let names: Vec<String> = tools.iter().map(|tool| tool.spec().name).collect();
    assert_eq!(
        names,
        [
            "read_file",
            "read_image",
            "compare_images",
            "write_file",
            "edit_file",
            "notes",
            "get_background_tasks",
            "cancel_background_task",
            "bash",
            "web_search",
            "web_fetch",
            "get_goal",
            "update_goal",
            "request_compaction",
            "get_context_usage",
            "read_output",
            "history",
        ]
        .map(String::from)
    );
}

#[test]
fn searxng_registration_needs_no_key() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let (tools, _) = builtins_with_web_search(
        workspace.clone(),
        Some(WebSearchSource::Searxng("http://127.0.0.1:8088".into())),
        Some(WebFetchSource::Local),
        SandboxPolicy::fixed(None),
        false,
        None,
        None,
    );
    assert!(
        tools.iter().any(|tool| tool.spec().name == "web_search"),
        "a SearXNG base URL registers web_search with no credential"
    );
    // A blank base URL is ignored exactly like a blank Exa key.
    let (tools, _) = builtins_with_web_search(
        workspace,
        Some(WebSearchSource::Searxng("  ".into())),
        Some(WebFetchSource::Local),
        SandboxPolicy::fixed(None),
        false,
        None,
        None,
    );
    assert!(!tools.iter().any(|tool| tool.spec().name == "web_search"));
}

/// A minimal GET-only HTTP server: unlike `web_server`, it must not expect
/// a request body (`searxng` searches are GETs).
async fn searxng_server(
    status: &str,
    body: impl AsRef<[u8]>,
) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let response = http_response(status, body);
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let count = socket.read(&mut buffer).await.unwrap();
            assert!(count > 0, "client closed before sending its request head");
            request.extend_from_slice(&buffer[..count]);
        }
        let _ = socket.write_all(&response).await;
        request
    });
    (base_url, task)
}

#[tokio::test]
async fn searxng_searches_without_a_key_and_formats_results() {
    let (base_url, server) = searxng_server(
        "200 OK",
        br#"{"results":[
            {"title":"Rust ownership","url":"https://doc.rust-lang.org/book/ch04-00.html","content":"Ownership rules."},
            {"title":" Borrowing ","url":"https://example.test/borrow","content":"References."}
        ],"unresponsive_engines":[["google","timeout"]]}"#,
    )
    .await;
    let result = WebSearch::for_test_searxng(base_url, Duration::from_secs(1))
        .execute(json!({"query": "rust ownership"}))
        .await
        .unwrap();
    assert_eq!(
        result.content,
        "Rust ownership\nhttps://doc.rust-lang.org/book/ch04-00.html\nOwnership rules.\n\nBorrowing\nhttps://example.test/borrow\nReferences."
    );
    assert!(
        !result.content.contains("failed") && !result.content.contains("degraded"),
        "a non-empty result set must not surface partial engine failures: {}",
        result.content
    );

    let request = String::from_utf8(server.await.unwrap()).unwrap();
    let request_line = request.lines().next().unwrap();
    assert!(
        request_line.starts_with("GET /search?") && request_line.contains("format=json"),
        "unexpected SearXNG request line: {request_line}"
    );
    assert!(request_line.contains("q=rust+ownership"), "{request_line}");
    assert!(!request.to_lowercase().contains("x-api-key"), "{request}");
}

#[tokio::test]
async fn searxng_empty_results_surface_engine_failures() {
    let (base_url, _server) = searxng_server(
        "200 OK",
        br#"{"results":[],"unresponsive_engines":[["google","CAPTCHA"],["brave","too many requests"]]}"#,
    )
    .await;
    let result = WebSearch::for_test_searxng(base_url, Duration::from_secs(1))
        .execute(json!({"query": "a game that exists"}))
        .await
        .unwrap();
    assert_eq!(
        result.content,
        "no results; 2 engine(s) failed: google (CAPTCHA), brave (too many requests) — the search backend is degraded, so this is not evidence the topic does not exist"
    );
}

#[tokio::test]
async fn searxng_empty_results_without_engine_failures_stay_bare() {
    for body in [
        // Field absent ...
        br#"{"results":[]}"#.as_slice(),
        // ... and present but empty.
        br#"{"results":[],"unresponsive_engines":[]}"#.as_slice(),
    ] {
        let (base_url, _server) = searxng_server("200 OK", body).await;
        let result = WebSearch::for_test_searxng(base_url, Duration::from_secs(1))
            .execute(json!({"query": "nothing matches this"}))
            .await
            .unwrap();
        assert_eq!(result.content, "no results");
    }
}

fn deepseek_search(base: String) -> WebSearch {
    WebSearch::for_test_deepseek("test-api-key".into(), base, Duration::from_secs(1))
}

fn deepseek_fetch(base: String) -> WebFetch {
    WebFetch::for_test("test-api-key".into(), base, Duration::from_secs(1))
}

/// A POST-capable server whose URL has no path: the DeepSeek tools append
/// `/v1/tools/search` / `/v1/tools/fetch` themselves.
async fn deepseek_server(response: Vec<u8>) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_http_request(&mut socket).await;
        let _ = socket.write_all(&response).await;
        request
    });
    (base, task)
}

/// Split a captured HTTP request into (head, JSON body).
fn request_parts(request: &[u8]) -> (String, Value) {
    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap()
        + 4;
    let head = std::str::from_utf8(&request[..header_end])
        .unwrap()
        .to_owned();
    let body: Value = serde_json::from_slice(&request[header_end..]).unwrap();
    (head, body)
}

/// Drift guard for the shared sandbox strip list: both sandbox backends read
/// [`SANDBOX_SECRET_ENV`], so a credential that is missing here is inherited by
/// a sandboxed `env`. It does not fork a sandbox; it proves the list contains
/// the user-visible DeepSeek key and the internal transport variable the
/// session factory injects, and that no entry is duplicated.
#[test]
fn sandbox_secret_env_covers_the_internal_deepseek_key() {
    assert!(
        SANDBOX_SECRET_ENV.contains(&"DEEPSEEK_API_KEY"),
        "the user-visible DeepSeek key must be stripped: {SANDBOX_SECRET_ENV:?}"
    );
    assert!(
        SANDBOX_SECRET_ENV.contains(&DEEPSEEK_API_KEY_ENV),
        "the internal DeepSeek transport key must be stripped too: {SANDBOX_SECRET_ENV:?}"
    );
    // The provider selectors carry no credential, so `env` may print them.
    for selector in [WEB_SEARCH_PROVIDER_ENV, WEB_FETCH_PROVIDER_ENV] {
        assert!(
            !SANDBOX_SECRET_ENV.contains(&selector),
            "a non-credential selector must not be stripped: {selector}"
        );
    }
    let mut unique = SANDBOX_SECRET_ENV.to_vec();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique.len(),
        SANDBOX_SECRET_ENV.len(),
        "duplicate entry in {SANDBOX_SECRET_ENV:?}"
    );
}

#[test]
fn every_usable_source_registers_web_fetch_next_to_web_search() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let tool_names =
        |search: Option<WebSearchSource>, fetch: Option<WebFetchSource>| -> Vec<String> {
            let (tools, _) = builtins_with_web_search(
                workspace.clone(),
                search,
                fetch,
                SandboxPolicy::fixed(None),
                false,
                None,
                None,
            );
            tools.iter().map(|tool| tool.spec().name).collect()
        };

    // All three search sources pair with the local fetch, in that order.
    for source in [
        WebSearchSource::Exa("key".into()),
        WebSearchSource::Searxng("http://127.0.0.1:8088".into()),
        WebSearchSource::Deepseek(" key ".into()),
    ] {
        let names = tool_names(Some(source), Some(WebFetchSource::Local));
        let search_at = names
            .iter()
            .position(|name| name == "web_search")
            .expect("a usable source registers web_search");
        assert_eq!(names[search_at + 1], "web_fetch", "{names:?}");
    }

    // `provider = "searxng"` + `fetch_provider = "deepseek"`: both tools, the
    // search to SearXNG and the fetch to DeepSeek.
    let names = tool_names(
        Some(WebSearchSource::Searxng("http://127.0.0.1:8088".into())),
        Some(WebFetchSource::Deepseek("key".into())),
    );
    let search_at = names.iter().position(|name| name == "web_search").unwrap();
    assert_eq!(names[search_at + 1], "web_fetch", "{names:?}");

    // A blank search value registers neither, exactly like a blank Exa key
    // (the local fetch never stands alone).
    for source in [
        WebSearchSource::Exa("  ".into()),
        WebSearchSource::Searxng("  ".into()),
        WebSearchSource::Deepseek("   ".into()),
    ] {
        let names = tool_names(Some(source), Some(WebFetchSource::Local));
        assert!(!names.iter().any(|name| name == "web_search"), "{names:?}");
        assert!(!names.iter().any(|name| name == "web_fetch"), "{names:?}");
    }

    // No search source configured: neither tool.
    let names = tool_names(None, Some(WebFetchSource::Local));
    assert!(!names.iter().any(|name| name == "web_search"), "{names:?}");
    assert!(!names.iter().any(|name| name == "web_fetch"), "{names:?}");

    // A DeepSeek fetch has its own credential, so it registers without a
    // usable search source; a blank one registers nothing.
    let names = tool_names(None, Some(WebFetchSource::Deepseek("key".into())));
    assert!(!names.iter().any(|name| name == "web_search"), "{names:?}");
    assert!(names.iter().any(|name| name == "web_fetch"), "{names:?}");
    let names = tool_names(None, Some(WebFetchSource::Deepseek("  ".into())));
    assert!(!names.iter().any(|name| name == "web_fetch"), "{names:?}");
}

#[test]
fn web_search_selector_beats_credential_precedence() {
    let resolve = |selector: Option<&str>,
                   deepseek: Option<&str>,
                   searxng: Option<&str>,
                   exa: Option<&str>| {
        web_search_source_from(
            selector.map(str::to_owned),
            deepseek.map(str::to_owned),
            searxng.map(str::to_owned),
            exa.map(str::to_owned),
        )
    };

    // The explicit selector wins even when another credential is present:
    // a SearXNG search with a DeepSeek fetch key must not hit DeepSeek.
    assert_eq!(
        resolve(
            Some("searxng"),
            Some("ds-key"),
            Some("http://sx"),
            Some("exa-key")
        ),
        Some(WebSearchSource::Searxng("http://sx".into()))
    );
    assert_eq!(
        resolve(
            Some("exa"),
            Some("ds-key"),
            Some("http://sx"),
            Some("exa-key")
        ),
        Some(WebSearchSource::Exa("exa-key".into()))
    );
    assert_eq!(
        resolve(Some("deepseek"), Some(" ds-key "), None, Some("exa-key")),
        Some(WebSearchSource::Deepseek("ds-key".into()))
    );

    // A selected backend without its credential resolves to nothing instead
    // of silently falling back to another provider.
    assert_eq!(
        resolve(Some("deepseek"), None, Some("http://sx"), Some("exa")),
        None
    );
    assert_eq!(
        resolve(Some("exa"), Some("ds-key"), Some("http://sx"), Some("  ")),
        None
    );

    // With no selector the legacy precedence still applies, so an
    // EXA_API_KEY-only setup keeps working.
    assert_eq!(
        resolve(None, Some("ds-key"), Some("http://sx"), Some("exa-key")),
        Some(WebSearchSource::Deepseek("ds-key".into()))
    );
    assert_eq!(
        resolve(None, None, Some("http://sx"), Some("exa-key")),
        Some(WebSearchSource::Searxng("http://sx".into()))
    );
    assert_eq!(
        resolve(None, None, None, Some("exa-key")),
        Some(WebSearchSource::Exa("exa-key".into()))
    );
    assert_eq!(
        resolve(Some("   "), Some("   "), Some("  "), Some("exa-key")),
        Some(WebSearchSource::Exa("exa-key".into()))
    );
    assert_eq!(resolve(None, None, None, None), None);
}

#[test]
fn web_fetch_selector_defaults_to_local_and_requires_a_key_for_deepseek() {
    let resolve = |selector: Option<&str>, deepseek: Option<&str>| {
        web_fetch_source_from(selector.map(str::to_owned), deepseek.map(str::to_owned))
    };
    for selector in [None, Some(""), Some("local"), Some("  ")] {
        assert_eq!(resolve(selector, None), Some(WebFetchSource::Local));
        assert_eq!(
            resolve(selector, Some("ds-key")),
            Some(WebFetchSource::Local)
        );
    }
    assert_eq!(
        resolve(Some("deepseek"), Some(" ds-key ")),
        Some(WebFetchSource::Deepseek("ds-key".into()))
    );
    // The remote fetch without its credential registers nothing: the choice
    // is explicit, so it must not become a local fetch.
    for key in [None, Some("   ")] {
        assert_eq!(resolve(Some("deepseek"), key), None);
    }
}

#[tokio::test]
async fn deepseek_search_sends_count_and_need_content_and_formats_results() {
    let (base, server) = deepseek_server(http_response(
        "200 OK",
        br#"{"results":[
            {"title":"Rust ownership","url":"https://doc.rust-lang.org/book/ch04-00.html","summary":" Ownership rules. ","date":"2024-01-02","content":"raw page body","site_name":"docs","authority":"high","rerank_score":0.9},
            {"title":" Borrowing ","url":"https://example.test/borrow","summary":"References."}
        ]}"#,
    ))
    .await;
    let result = deepseek_search(base)
        .execute(json!({"query": "  rust ownership  "}))
        .await
        .unwrap();
    // Title, URL, summary and the optional date; no JSON, no raw response and
    // no `content`.
    assert_eq!(
        result.content,
        "Rust ownership\nhttps://doc.rust-lang.org/book/ch04-00.html\nOwnership rules.\n2024-01-02\n\nBorrowing\nhttps://example.test/borrow\nReferences."
    );
    assert!(!result.content.contains("raw page body"));

    let (head, body) = request_parts(&server.await.unwrap());
    assert!(
        head.starts_with("POST /v1/tools/search HTTP/1.1\r\n"),
        "{head}"
    );
    assert!(
        head.contains("authorization: Bearer test-api-key\r\n"),
        "{head}"
    );
    assert!(
        head.contains("content-type: application/json\r\n"),
        "{head}"
    );
    assert_eq!(
        body,
        json!({"query": "rust ownership", "count": 5, "need_content": false})
    );
}

#[tokio::test]
async fn deepseek_empty_results_stay_bare() {
    for body in [
        // Field absent ...
        br#"{}"#.as_slice(),
        // ... and present but empty.
        br#"{"results":[]}"#.as_slice(),
    ] {
        let (base, _server) = deepseek_server(http_response("200 OK", body)).await;
        let result = deepseek_search(base)
            .execute(json!({"query": "nothing matches this"}))
            .await
            .unwrap();
        assert_eq!(result.content, "no results");
    }
}

#[tokio::test]
async fn deepseek_fetch_posts_the_url_and_returns_title_and_markdown() {
    let (base, server) = deepseek_server(http_response(
        "200 OK",
        br##"{"title":"Page title","content":"# Heading\n\nBody text."}"##,
    ))
    .await;
    let result = deepseek_fetch(base)
        .execute(json!({"url": "  https://example.test/page  "}))
        .await
        .unwrap();
    assert_eq!(result.content, "Page title\n\n# Heading\n\nBody text.");

    let (head, body) = request_parts(&server.await.unwrap());
    assert!(
        head.starts_with("POST /v1/tools/fetch HTTP/1.1\r\n"),
        "{head}"
    );
    assert!(
        head.contains("authorization: Bearer test-api-key\r\n"),
        "{head}"
    );
    assert_eq!(body, json!({"url": "https://example.test/page"}));
}

/// A response with an explicit content type, for the local-fetch tests.
fn typed_http_response(status: &str, content_type: &str, body: impl AsRef<[u8]>) -> Vec<u8> {
    let body = body.as_ref();
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

/// Read one request head (GET has no body), for the local-fetch servers.
async fn read_request_head(socket: &mut tokio::net::TcpStream) -> String {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let count = socket.read(&mut buffer).await.unwrap();
        assert!(
            count > 0,
            "client closed before completing its request head"
        );
        request.extend_from_slice(&buffer[..count]);
    }
    String::from_utf8_lossy(&request).into_owned()
}

/// A one-shot GET server: serves `response` and returns the request head.
async fn fetch_server(response: Vec<u8>) -> (String, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/page", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let head = read_request_head(&mut socket).await;
        let _ = socket.write_all(&response).await;
        head
    });
    (url, task)
}

/// Serve `hops` redirects (`/hop0` → `/hop1` → ...) and then one HTML page.
async fn redirect_server(
    hops: usize,
    final_body: &'static [u8],
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let redirect_base = base.clone();
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for hop in 0..=hops {
            let (mut socket, _) = listener.accept().await.unwrap();
            requests.push(read_request_head(&mut socket).await);
            let response = if hop < hops {
                redirect_response(&format!("{redirect_base}/hop{}", hop + 1))
            } else {
                typed_http_response("200 OK", "text/html; charset=utf-8", final_body)
            };
            let _ = socket.write_all(&response).await;
        }
        requests
    });
    (format!("{base}/hop0"), task)
}

#[tokio::test]
async fn web_fetch_extracts_the_article_and_drops_chrome() {
    let html = br#"<!DOCTYPE html>
<html><head><title>Rust ownership explained</title>
<script>var analytics = "script-body";</script>
</head>
<body>
<nav><a href="/start">Getting started</a> <a href="/guide">The guide</a></nav>
<header>Site header text</header>
<div id="content">
<h1>Rust ownership explained</h1>
<p>Ownership is Rust's most distinctive feature. It enables memory safety
guarantees without a garbage collector, and it is checked at compile time.</p>
<h2>Rules</h2>
<ul><li>Each value has an owner.</li><li>There is only one owner at a time.</li></ul>
<p>When the owner goes out of scope the value is dropped, and its memory is
reclaimed immediately. This is what makes ownership different from a
reference-counted or garbage-collected design.</p>
</div>
<footer>Footer text</footer>
</body></html>"#;
    let (url, server) = fetch_server(typed_http_response(
        "200 OK",
        "text/html; charset=utf-8",
        html,
    ))
    .await;
    let result = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap();
    let content = result.content;
    // The title leads, the article body follows, and the page chrome and
    // scripts do not.
    assert!(
        content.starts_with("Rust ownership explained\n\n"),
        "{content}"
    );
    assert!(
        content.contains("Ownership is Rust's most distinctive feature"),
        "{content}"
    );
    assert!(content.contains("Each value has an owner"), "{content}");
    for absent in [
        "script-body",
        "Getting started",
        "Site header text",
        "Footer text",
        "<p>",
    ] {
        assert!(!content.contains(absent), "{absent} in {content}");
    }
    let head = server.await.unwrap();
    assert!(head.starts_with("GET /page HTTP/1.1\r\n"), "{head}");
    assert!(!head.to_lowercase().contains("authorization"), "{head}");
}

/// A server that answers 403 unless the request carries a `User-Agent` — what
/// Wikipedia and much of the web do to a UA-less client. Returns the request
/// head it saw.
async fn user_agent_gate_server() -> (String, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/page", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let head = read_request_head(&mut socket).await;
        // Header names arrive lowercase from reqwest's `HeaderMap`, so the
        // whole head is lowercased before the comparison.
        let response = if head.to_lowercase().contains(&format!(
            "user-agent: {}\r\n",
            WEB_FETCH_USER_AGENT.to_lowercase()
        )) {
            typed_http_response(
                "200 OK",
                "text/html",
                "<title>Fetched</title><p>body text</p>",
            )
        } else {
            typed_http_response("403 Forbidden", "text/plain", "no user agent")
        };
        let _ = socket.write_all(&response).await;
        head
    });
    (url, task)
}

#[tokio::test]
async fn web_fetch_sends_a_user_agent_and_so_passes_a_ua_gate() {
    let (url, server) = user_agent_gate_server().await;
    let result = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap();
    assert_eq!(result.content, "Fetched\n\nbody text");
    // Still credential-free: the two browser headers are the only additions.
    let head = server.await.unwrap();
    assert!(!head.to_lowercase().contains("authorization"), "{head}");
}

#[tokio::test]
async fn web_fetch_sends_the_browser_accept_header() {
    let (url, server) = fetch_server(typed_http_response(
        "200 OK",
        "text/plain; charset=utf-8",
        "ok",
    ))
    .await;
    WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap();
    let head = server.await.unwrap();
    assert!(
        head.contains(&format!("accept: {WEB_FETCH_ACCEPT}\r\n")),
        "{head}"
    );
    // One value, not a second one appended by the client or the tool.
    assert_eq!(head.matches("\r\naccept: ").count(), 1, "{head}");
}

#[tokio::test]
async fn web_fetch_reports_the_transport_reason() {
    // Port 0 can never be listened on, so this connect is always refused —
    // unlike a released ephemeral port, which another test could re-bind. The
    // model is told why instead of seeing a bare "request failed".
    let error = WebFetch::local()
        .execute(json!({"url": "http://127.0.0.1:0/page"}))
        .await
        .unwrap_err();
    assert!(error.starts_with("web fetch request failed: "), "{error}");
    assert!(!error.contains('\n'), "{error}");
    let reason = error.to_lowercase();
    assert!(reason.contains("connect"), "{error}");
    assert!(reason.contains("refused"), "{error}");
}

#[tokio::test]
async fn web_fetch_reports_the_body_read_reason() {
    // A body shorter than its declared length: the read fails mid-body, and
    // the cause reaches the model.
    let (url, _server) = fetch_server(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort"
            .to_vec(),
    )
    .await;
    let error = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap_err();
    assert!(
        error.starts_with("web fetch response body failed: "),
        "{error}"
    );
    assert!(!error.contains('\n'), "{error}");
}

#[tokio::test]
async fn web_fetch_keeps_markdown_headings_lists_and_resolved_links() {
    let html = br#"<html><head><title>Notes</title></head><body>
<article>
<h2>Install</h2>
<p>Run the installer and wait for it to finish, then restart the shell so the
new PATH is picked up by the next invocation. See the
<a href="/rel">release notes</a> for the details.</p>
<ul><li>first step</li><li>second step</li></ul>
</article></body></html>"#;
    let (url, _server) = fetch_server(typed_http_response("200 OK", "text/html", html)).await;
    let base = url.trim_end_matches("/page").to_owned();
    let result = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap();
    let content = result.content;
    // Markdown mode keeps the structure the model can read best.
    assert!(content.contains("## Install"), "{content}");
    assert!(content.contains("- first step"), "{content}");
    assert!(content.contains("- second step"), "{content}");
    // The requested URL is the document base, so a relative link in the
    // article comes back absolute.
    assert!(
        content.contains(&format!("[release notes]({base}/rel)")),
        "{content}"
    );
}

#[tokio::test]
async fn web_fetch_errors_when_no_article_is_readable() {
    // An empty document has no article to extract; the tool says so instead
    // of returning an empty or tag-laden page.
    let (url, _server) = fetch_server(typed_http_response(
        "200 OK",
        "text/html",
        "<html><head><title>t</title></head><body></body></html>",
    ))
    .await;
    let error = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "could not extract readable content: failed to grab the article"
    );
}

#[tokio::test]
async fn web_fetch_decodes_a_gbk_page() {
    let title = "中文页面的标题";
    let paragraph = "这是一个中文段落的示例，用来验证 GBK 解码是否正确。如果解码错了，这段文字会变成乱码，模型就完全读不懂了。";
    let html = format!(
        "<html><head><title>{title}</title></head><body><article><h1>{title}</h1><p>{paragraph}</p><p>{paragraph}</p></article></body></html>"
    );
    let (gbk, _, had_errors) = encoding_rs::GBK.encode(&html);
    assert!(!had_errors, "the fixture must be pure GBK");
    let (url, _server) =
        fetch_server(typed_http_response("200 OK", "text/html; charset=gbk", gbk)).await;
    let result = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap();
    let content = result.content;
    assert!(content.starts_with(title), "{content}");
    assert!(content.contains(paragraph), "{content}");
    // Lossy decoding would leave U+FFFD where a GBK byte pair was.
    assert!(!content.contains('\u{fffd}'), "{content}");
}

#[test]
fn web_fetch_sniffs_a_meta_charset_when_the_header_omits_one() {
    for html in [
        "<meta charset=gbk><p>你好，世界</p>",
        "<meta http-equiv=\"content-type\" content=\"text/html; charset=gbk\"><p>你好，世界</p>",
    ] {
        let (gbk, _, _) = encoding_rs::GBK.encode(html);
        assert_eq!(decode_body(&gbk, "text/html"), html);
    }
    // A declared charset wins over the sniff, and invalid bytes decode
    // lossily instead of failing.
    assert_eq!(
        decode_body("你好".as_bytes(), "text/plain; charset=utf-8"),
        "你好"
    );
    assert_eq!(decode_body(b"ok \xff", "text/plain"), "ok \u{fffd}");
    assert_eq!(decode_body(b"plain", ""), "plain");
}

#[tokio::test]
async fn web_fetch_follows_a_short_redirect_chain() {
    let (url, server) = redirect_server(2, b"<title>Final</title><p>landed</p>").await;
    let result = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap();
    assert_eq!(result.content, "Final\n\nlanded");
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 3, "two redirects and the final page");
    assert!(
        requests[0].starts_with("GET /hop0 HTTP/1.1\r\n"),
        "{}",
        requests[0]
    );
    assert!(
        requests[2].starts_with("GET /hop2 HTTP/1.1\r\n"),
        "{}",
        requests[2]
    );
}

#[tokio::test]
async fn web_fetch_stops_a_redirect_chain_past_the_limit() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let redirect_base = base.clone();
    let task = tokio::spawn(async move {
        let mut served = 0;
        // Every request is answered with one more redirect, forever: a client
        // that does not stop would loop here instead of failing.
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_request_head(&mut socket).await;
            served += 1;
            let _ = socket
                .write_all(&redirect_response(&format!("{redirect_base}/hop{served}")))
                .await;
        }
    });
    let error = WebFetch::local()
        .execute(json!({"url": format!("{base}/hop0")}))
        .await
        .unwrap_err();
    assert!(error.contains("web fetch request failed"), "{error}");
    task.abort();
}

#[tokio::test]
async fn web_fetch_returns_plain_text_verbatim() {
    let body = "line one\nline two\n\n   indented & <not a tag>";
    let (url, _server) = fetch_server(typed_http_response(
        "200 OK",
        "text/plain; charset=utf-8",
        body,
    ))
    .await;
    let result = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap();
    assert_eq!(result.content, body);

    // An empty body has nothing to show; say so instead of returning "".
    let (url, _server) = fetch_server(typed_http_response("200 OK", "text/plain", "")).await;
    let result = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap();
    assert_eq!(result.content, "no content");
}

#[tokio::test]
async fn web_fetch_rejects_an_unsupported_content_type() {
    let (url, _server) = fetch_server(typed_http_response(
        "200 OK",
        "application/pdf",
        b"%PDF-1.4 not text",
    ))
    .await;
    let error = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap_err();
    assert!(error.contains("content type"), "{error}");
    assert!(error.contains("application/pdf"), "{error}");
}

#[tokio::test]
async fn web_fetch_rejects_a_body_over_two_mebibytes() {
    let body = "x".repeat(WEB_FETCH_BODY_LIMIT + 1);
    let (url, _server) = fetch_server(typed_http_response("200 OK", "text/html", body)).await;
    let error = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap_err();
    assert!(
        error.contains(&format!(
            "web fetch response body exceeds {WEB_FETCH_BODY_LIMIT} bytes"
        )),
        "{error}"
    );
}

#[tokio::test]
async fn web_fetch_reports_a_status_error_without_a_credential() {
    let (url, server) = fetch_server(typed_http_response(
        "500 Internal Server Error",
        "text/plain",
        "boom",
    ))
    .await;
    let error = WebFetch::local()
        .execute(json!({"url": url}))
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "web fetch failed with status 500 Internal Server Error: boom"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn web_fetch_spec_exposes_only_a_required_url() {
    let spec = WebFetch::deepseek("key".into()).spec();
    let local = WebFetch::local().spec();
    // The transport is a config choice, not a different tool: name and
    // schema are identical, only the description states the local reach.
    assert_eq!(local.name, spec.name);
    assert_eq!(local.parameters, spec.parameters);
    assert_ne!(local.description, spec.description);
    assert!(local.description.contains("same reach as `bash`"));
    assert_eq!(spec.name, "web_fetch");
    assert_eq!(
        spec.parameters,
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "An absolute http or https URL."
                }
            },
            "required": ["url"],
            "additionalProperties": false
        })
    );
}

#[tokio::test]
async fn web_fetch_validates_the_url_before_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let tools = [
        deepseek_fetch(base),
        WebFetch::local(),
        // The URL checks are shared, so a local fetch is covered too.
        WebFetch::for_test("test-api-key".into(), String::new(), Duration::from_secs(1)),
    ];
    for arguments in [
        json!({"url": ""}),
        json!({"url": "   "}),
        json!({"url": 7}),
        json!({"url": "example.test/page"}),
        json!({"url": "ftp://example.test/page"}),
        json!({"url": "file:///etc/passwd"}),
        json!({"url": format!("https://example.test/{}", "a".repeat(WEB_FETCH_URL_LIMIT))}),
    ]
    .into_iter()
    {
        for tool in &tools {
            assert!(tool.execute(arguments.clone()).await.is_err());
        }
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "an invalid URL must not reach the network"
    );
}

#[tokio::test]
async fn deepseek_errors_are_bounded_and_redact_the_key() {
    for status in ["401 Unauthorized", "429 Too Many Requests"] {
        let (base, server) = deepseek_server(http_response(
            status,
            format!(r#"{{"error":{{"message":"bad key test-api-key","type":"auth"}}}} ({status})"#),
        ))
        .await;
        let error = deepseek_search(base)
            .execute(json!({"query": "public query"}))
            .await
            .unwrap_err();
        assert!(
            error.contains(status.split_whitespace().next().unwrap()),
            "{error}"
        );
        assert!(error.contains("bad key"), "{error}");
        assert!(!error.contains("test-api-key"), "{error}");
        server.await.unwrap();
    }

    let (base, server) = deepseek_server(http_response(
        "500 Internal Server Error",
        "fetch failed for test-api-key",
    ))
    .await;
    let error = deepseek_fetch(base)
        .execute(json!({"url": "https://example.test/page"}))
        .await
        .unwrap_err();
    assert!(
        error.starts_with("web fetch failed with status 500 Internal Server Error"),
        "{error}"
    );
    assert!(!error.contains("test-api-key"), "{error}");
    server.await.unwrap();
}

#[tokio::test]
async fn deepseek_caps_success_and_error_bodies() {
    // A summary larger than OUTPUT_LIMIT is truncated with the shared marker.
    let summary = "界".repeat(OUTPUT_LIMIT / 2);
    let response = json!({"results": [{"title": "big", "summary": summary}]}).to_string();
    let (base, server) = deepseek_server(http_response("200 OK", response)).await;
    let result = deepseek_search(base)
        .execute(json!({"query": "public query"}))
        .await
        .unwrap();
    assert!(result.content.len() <= OUTPUT_LIMIT);
    assert!(result.content.is_char_boundary(result.content.len()));
    assert!(result.content.ends_with("\n...[truncated]"));
    server.await.unwrap();

    // Both tools reject a response body past the shared response limit.
    let response =
        json!({"results": [{"summary": "x".repeat(WEB_SEARCH_RESPONSE_LIMIT * 2)}]}).to_string();
    let (base, server) = deepseek_server(http_response("200 OK", response)).await;
    assert!(
        deepseek_search(base)
            .execute(json!({"query": "public query"}))
            .await
            .unwrap_err()
            .contains("web search response body exceeds")
    );
    server.await.unwrap();

    let response =
        json!({"title": "big", "content": "x".repeat(WEB_SEARCH_RESPONSE_LIMIT * 2)}).to_string();
    let (base, server) = deepseek_server(http_response("200 OK", response)).await;
    assert!(
        deepseek_fetch(base)
            .execute(json!({"url": "https://example.test/page"}))
            .await
            .unwrap_err()
            .contains("web fetch response body exceeds")
    );
    server.await.unwrap();

    // An oversized error body is bounded like the Exa preview.
    let (base, server) = deepseek_server(http_response(
        "500 Internal Server Error",
        "e".repeat(WEB_SEARCH_ERROR_PREVIEW_LIMIT * 2),
    ))
    .await;
    let error = deepseek_search(base)
        .execute(json!({"query": "public query"}))
        .await
        .unwrap_err();
    assert!(
        error.len()
            <= "web search failed with status 500 Internal Server Error: ".len()
                + WEB_SEARCH_ERROR_PREVIEW_LIMIT
    );
    assert!(error.ends_with("\n...[truncated]"));
    server.await.unwrap();
}

/// A key that straddles the error-preview limit must not survive even as a
/// prefix: redaction runs before truncation.
#[tokio::test]
async fn deepseek_error_redacts_a_key_across_the_preview_limit() {
    const KEY: &str = "test-api-key";
    const MARKER: usize = "\n...[truncated]".len();
    // Truncation keeps the first `limit - MARKER` bytes, so a truncate-then-
    // redact ordering would leave the first 8 bytes of the key in the output.
    let body = format!(
        "{}{KEY}{}",
        "x".repeat(WEB_SEARCH_ERROR_PREVIEW_LIMIT - MARKER - 8),
        "y".repeat(64)
    );
    let (base, server) = deepseek_server(http_response("500 Internal Server Error", &body)).await;
    let error = deepseek_search(base)
        .execute(json!({"query": "public query"}))
        .await
        .unwrap_err();
    assert!(error.contains("[redact"), "{error}");
    assert!(error.ends_with("\n...[truncated]"), "{error}");
    for start in 0..=KEY.len() - 8 {
        assert!(
            !error.contains(&KEY[start..start + 8]),
            "leaked {:?} in {error}",
            &KEY[start..start + 8]
        );
    }
    server.await.unwrap();
}

#[tokio::test]
async fn web_search_sends_the_expected_request_and_returns_response() {
    let (endpoint, server) = web_server(
        http_response(
            "200 OK",
            br#"{"response":"public test-api-key context","requestId":"id"}"#,
        ),
        Duration::ZERO,
    )
    .await;
    let result = web_search(endpoint)
        .execute(json!({"query": "  Rust ownership docs  "}))
        .await
        .unwrap();
    assert_eq!(result.content, "public [redacted] context");

    let request = server.await.unwrap();
    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap()
        + 4;
    let headers = std::str::from_utf8(&request[..header_end]).unwrap();
    assert!(headers.starts_with("POST /context HTTP/1.1\r\n"));
    assert!(headers.contains("x-api-key: test-api-key\r\n"));
    assert!(headers.contains("content-type: application/json\r\n"));
    let body: Value = serde_json::from_slice(&request[header_end..]).unwrap();
    assert_eq!(
        body,
        json!({"query": "Rust ownership docs", "tokensNum": 5000})
    );
}

#[tokio::test]
async fn web_search_validates_before_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/context", listener.local_addr().unwrap());
    let tool = web_search(endpoint.clone());
    for arguments in [
        json!({"query": ""}),
        json!({"query": "   "}),
        json!({"query": 7}),
        json!({"query": "界".repeat(WEB_SEARCH_QUERY_LIMIT + 1)}),
    ] {
        assert!(tool.execute(arguments).await.is_err());
    }
    let invalid_key_tool =
        WebSearch::for_test("invalid\nkey".into(), endpoint, Duration::from_secs(1));
    let error = invalid_key_tool
        .execute(json!({"query": "public query"}))
        .await
        .unwrap_err();
    assert_eq!(error, "web search API key is invalid");
    assert!(!error.contains("invalid\nkey"));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn web_search_provider_errors_are_bounded_and_redact_the_key() {
    for status in [
        "401 Unauthorized",
        "402 Payment Required",
        "429 Too Many Requests",
        "500 Internal Server Error",
    ] {
        let (endpoint, server) = web_server(
            http_response(
                status,
                format!("provider error for test-api-key ({status})"),
            ),
            Duration::ZERO,
        )
        .await;
        let error = web_search(endpoint)
            .execute(json!({"query": "public query"}))
            .await
            .unwrap_err();
        assert!(error.contains(status.split_whitespace().next().unwrap()));
        assert!(error.contains("provider error"));
        assert!(!error.contains("test-api-key"));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn web_search_does_not_follow_redirects() {
    let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let location = format!("http://{}/context", second.local_addr().unwrap());
    let (endpoint, first) = web_server(redirect_response(&location), Duration::ZERO).await;

    let error = web_search(endpoint)
        .execute(json!({"query": "public query"}))
        .await
        .unwrap_err();
    assert!(error.contains("302"));
    first.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), second.accept())
            .await
            .is_err(),
        "redirect target received a request"
    );
}

#[tokio::test]
async fn web_search_handles_malformed_missing_and_unavailable_responses() {
    for body in [
        br#"{"response":"unterminated"#.as_slice(),
        br#"{}"#.as_slice(),
    ] {
        let (endpoint, server) = web_server(http_response("200 OK", body), Duration::ZERO).await;
        assert!(
            web_search(endpoint)
                .execute(json!({"query": "public query"}))
                .await
                .unwrap_err()
                .contains("malformed JSON or no response")
        );
        server.await.unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/context", listener.local_addr().unwrap());
    drop(listener);
    assert_eq!(
        web_search(endpoint)
            .execute(json!({"query": "public query"}))
            .await
            .unwrap_err(),
        "web search request failed"
    );

    let (endpoint, server) = web_server(
        http_response("200 OK", br#"{"response":"late"}"#),
        Duration::from_millis(250),
    )
    .await;
    let timeout_tool =
        WebSearch::for_test("test-api-key".into(), endpoint, Duration::from_millis(25));
    assert_eq!(
        timeout_tool
            .execute(json!({"query": "public query"}))
            .await
            .unwrap_err(),
        "web search request failed"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn web_search_caps_success_and_error_bodies() {
    let response = json!({"response": "界".repeat(OUTPUT_LIMIT / 2)}).to_string();
    let (endpoint, server) = web_server(http_response("200 OK", response), Duration::ZERO).await;
    let result = web_search(endpoint)
        .execute(json!({"query": "public query"}))
        .await
        .unwrap();
    assert!(result.content.len() <= OUTPUT_LIMIT);
    assert!(result.content.is_char_boundary(result.content.len()));
    assert!(result.content.ends_with("\n...[truncated]"));
    server.await.unwrap();

    let response = json!({"response": "x".repeat(WEB_SEARCH_RESPONSE_LIMIT * 2)}).to_string();
    let (endpoint, server) = web_server(http_response("200 OK", response), Duration::ZERO).await;
    assert!(
        web_search(endpoint)
            .execute(json!({"query": "public query"}))
            .await
            .unwrap_err()
            .contains("response body exceeds")
    );
    server.await.unwrap();

    let (endpoint, server) = web_server(
        http_response(
            "500 Internal Server Error",
            "e".repeat(WEB_SEARCH_ERROR_PREVIEW_LIMIT * 2),
        ),
        Duration::ZERO,
    )
    .await;
    let error = web_search(endpoint)
        .execute(json!({"query": "public query"}))
        .await
        .unwrap_err();
    assert!(
        error.len()
            <= "web search failed with status 500 Internal Server Error: ".len()
                + WEB_SEARCH_ERROR_PREVIEW_LIMIT
    );
    assert!(error.ends_with("\n...[truncated]"));
    server.await.unwrap();
}

async fn edit(temp: &tempfile::TempDir, old: &str, new: &str) -> Result<ToolOutput, String> {
    EditFile {
        workspace: Workspace::new(temp.path()).unwrap(),
    }
    .execute(json!({"path": "file.txt", "old": old, "new": new}))
    .await
}

#[tokio::test]
async fn edit_requires_exactly_one_match() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file.txt");
    std::fs::write(&path, "one two one").unwrap();
    // 0 matches: guide the model to re-read (via read_file) and copy the
    // exact text verbatim.
    let zero = edit(&temp, "missing", "x").await.unwrap_err();
    assert!(zero.contains("found 0"), "{zero}");
    assert!(zero.contains("use `read_file`"), "{zero}");
    assert!(
        zero.contains("re-read the file and copy the exact text verbatim"),
        "{zero}"
    );
    // Multiple matches: guide the model to add context until unique.
    let many = edit(&temp, "one", "x").await.unwrap_err();
    assert!(many.contains("found 2"), "{many}");
    assert!(
        many.contains("add more surrounding context to `old` until it matches exactly once"),
        "{many}"
    );
    assert_eq!(
        edit(&temp, "two", "x").await.unwrap().content,
        "file edited (line 1)"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "one x one");
}

#[tokio::test]
async fn edit_preserves_crlf_line_endings() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file.txt");
    // CRLF file (Windows-style); the model's old/new use LF.
    std::fs::write(&path, "line one\r\nline two\r\nline three\r\n").unwrap();
    let result = edit(&temp, "line two", "line TWO").await.unwrap().content;
    assert_eq!(result, "file edited (line 2)");
    // The whole file must still be CRLF — no fake whole-line diffs.
    let after = std::fs::read_to_string(path).unwrap();
    assert_eq!(after, "line one\r\nline TWO\r\nline three\r\n");
    // Every line ending is CRLF (no lone LF introduced by the edit).
    assert_eq!(after.matches("\r\n").count(), 3);
    assert_eq!(after.replace("\r\n", "").matches('\n').count(), 0);
}

#[tokio::test]
async fn edit_matches_lf_old_against_crlf_file() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file.txt");
    // Old text passed by the model without \r must still match a CRLF file.
    std::fs::write(&path, "alpha\r\nbeta\r\n").unwrap();
    let result = edit(&temp, "beta", "BETA").await.unwrap().content;
    assert_eq!(result, "file edited (line 2)");
    assert_eq!(std::fs::read_to_string(path).unwrap(), "alpha\r\nBETA\r\n");
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Undo stack
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// Serialize undo tests against the process-global undo stack and reset it,
/// so each scenario starts from a known empty state.
async fn undo_test_guard() -> tokio::sync::MutexGuard<'static, ()> {
    let guard = UNDO_TEST_LOCK.lock().await;
    clear_undo_stack();
    guard
}

#[tokio::test]
async fn undo_write_restores_old_content() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file.txt");
    std::fs::write(&path, "old content").unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    WriteFile {
        workspace: workspace.clone(),
    }
    .execute(json!({"path": "file.txt", "content": "new content"}))
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new content");

    let message = undo_file_op().unwrap();
    assert!(message.contains("已撤销 write_file: file.txt"), "{message}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "old content");
    // An undone operation is gone from the stack: nothing left to undo.
    assert!(undo_file_op().unwrap_err().contains("没有可撤销"));
}

#[tokio::test]
async fn undo_edit_reverses_fragments() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file.txt");
    std::fs::write(&path, "one two three").unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    EditFile {
        workspace: workspace.clone(),
    }
    .execute(json!({"path": "file.txt", "old": "two", "new": "TWO"}))
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one TWO three");

    let message = undo_file_op().unwrap();
    assert!(message.contains("已撤销 edit_file: file.txt"), "{message}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one two three");
}

#[tokio::test]
async fn undo_created_write_deletes_the_file() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    WriteFile {
        workspace: workspace.clone(),
    }
    .execute(json!({"path": "new.txt", "content": "brand new"}))
    .await
    .unwrap();
    assert!(temp.path().join("new.txt").exists());

    let message = undo_file_op().unwrap();
    assert!(message.contains("已撤销 write_file: new.txt"), "{message}");
    assert!(!temp.path().join("new.txt").exists());
}

#[tokio::test]
async fn undo_fails_when_file_modified_afterwards() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file.txt");
    let workspace = Workspace::new(temp.path()).unwrap();

    // edit path: the `new` fragment has been overwritten by a later edit.
    std::fs::write(&path, "one two three").unwrap();
    EditFile {
        workspace: workspace.clone(),
    }
    .execute(json!({"path": "file.txt", "old": "two", "new": "TWO"}))
    .await
    .unwrap();
    std::fs::write(&path, "one THREE three").unwrap();
    let error = undo_file_op().unwrap_err();
    assert!(error.contains("无法撤销"), "{error}");
    assert!(error.contains("已被后续修改"), "{error}");

    // write path: the written content has been tampered with.
    clear_undo_stack();
    std::fs::write(&path, "original").unwrap();
    WriteFile {
        workspace: workspace.clone(),
    }
    .execute(json!({"path": "file.txt", "content": "written"}))
    .await
    .unwrap();
    std::fs::write(&path, "tampered").unwrap();
    let error = undo_file_op().unwrap_err();
    assert!(error.contains("无法撤销"), "{error}");
    assert!(error.contains("已被后续修改"), "{error}");
}

#[tokio::test]
async fn undo_stack_is_bounded() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    for i in 0..UNDO_STACK_LIMIT + 5 {
        WriteFile {
            workspace: workspace.clone(),
        }
        .execute(json!({"path": format!("f{i}.txt"), "content": format!("content {i}")}))
        .await
        .unwrap();
    }
    let stack = UNDO_STACK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(stack.len(), UNDO_STACK_LIMIT);
    // The oldest operations were dropped, the newest kept.
    assert_eq!(stack.first().unwrap().path, "f5.txt");
    assert_eq!(
        stack.last().unwrap().path,
        format!("f{}.txt", UNDO_STACK_LIMIT + 4)
    );
}

async fn read(temp: &tempfile::TempDir, arguments: Value) -> Result<ToolOutput, String> {
    ReadFile {
        workspace: Workspace::new(temp.path()).unwrap(),
    }
    .execute(arguments)
    .await
}

#[tokio::test]
async fn external_absolute_file_tools_enforce_policy_and_reuse_semantics() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let readable = temp.path().join("readable");
    let writable = temp.path().join("writable");
    std::fs::create_dir(&workspace_dir).unwrap();
    std::fs::create_dir(&readable).unwrap();
    std::fs::create_dir(&writable).unwrap();
    std::fs::write(readable.join("file"), "r1\nr2\nr3\n").unwrap();
    std::fs::write(writable.join("file"), "one two one").unwrap();
    let policy = crate::config::Sandbox {
        enabled: false,
        workspace_writable: false,
        readable_paths: vec![readable.to_str().unwrap().to_owned()],
        writable_paths: vec![writable.to_str().unwrap().to_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    let read_tool = ReadFile {
        workspace: workspace.clone(),
    };
    assert!(
        read_tool
            .execute(json!({"path": readable.join("file"), "limit": 2}))
            .await
            .unwrap()
            .content
            .contains("use offset 3")
    );
    let write_tool = WriteFile {
        workspace: workspace.clone(),
    };
    assert!(
        write_tool
            .execute(json!({"path": readable.join("file"), "content": "no"}))
            .await
            .is_err()
    );
    write_tool
        .execute(json!({"path": writable.join("new"), "content": "created"}))
        .await
        .unwrap();
    write_tool
        .execute(json!({"path": "relative", "content": "allowed"}))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace_dir.join("relative")).unwrap(),
        "allowed"
    );
    let edit_tool = EditFile { workspace };
    assert!(
        edit_tool
            .execute(json!({"path": readable.join("file"), "old": "r1", "new": "x"}))
            .await
            .is_err()
    );
    assert!(
        edit_tool
            .execute(json!({"path": writable.join("file"), "old": "one", "new": "x"}))
            .await
            .unwrap_err()
            .contains("found 2")
    );
    edit_tool
        .execute(json!({"path": writable.join("file"), "old": "two", "new": "x"}))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(writable.join("file")).unwrap(),
        "one x one"
    );
}

#[tokio::test]
async fn policy_file_tools_allow_read_but_reject_relative_and_external_absolute_writes() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join(".e-agent")).unwrap();
    let policy_path = temp.path().join(".e-agent/config.toml");
    std::fs::write(&policy_path, "[sandbox]\n").unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![temp.path().to_str().unwrap().to_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(temp.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    let read = ReadFile {
        workspace: workspace.clone(),
    };
    assert!(
        read.execute(json!({"path": ".e-agent/config.toml"}))
            .await
            .unwrap()
            .content
            .contains("[sandbox]")
    );
    assert!(
        read.execute(json!({"path": policy_path}))
            .await
            .unwrap()
            .content
            .contains("[sandbox]")
    );
    for path in [
        ".e-agent/config.toml".to_owned(),
        policy_path.to_str().unwrap().to_owned(),
    ] {
        let error = WriteFile {
            workspace: workspace.clone(),
        }
        .execute(json!({"path": path, "content": ""}))
        .await
        .unwrap_err();
        assert!(error.contains("outside the agent"));
    }
    let error = EditFile { workspace }
        .execute(json!({
            "path": policy_path,
            "old": "sandbox",
            "new": "x"
        }))
        .await
        .unwrap_err();
    assert!(error.contains("outside the agent"));
}

#[cfg(unix)]
#[tokio::test]
async fn policy_file_tools_reject_workspace_symlink_alias_writes() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join(".e-agent")).unwrap();
    std::fs::write(temp.path().join(".e-agent/config.toml"), "[sandbox]\n").unwrap();
    symlink(".e-agent/config.toml", temp.path().join("policy-alias")).unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    assert!(
        ReadFile {
            workspace: workspace.clone(),
        }
        .execute(json!({"path": "policy-alias"}))
        .await
        .unwrap()
        .content
        .contains("[sandbox]")
    );
    let error = WriteFile { workspace }
        .execute(json!({"path": "policy-alias", "content": "no"}))
        .await
        .unwrap_err();
    assert!(error.contains("outside the agent"));
}

#[tokio::test]
async fn read_pages_lines_with_a_continuation_hint() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("file.txt"), "a\nb\nc\nd\ne\n").unwrap();
    assert_eq!(
        read(&temp, json!({"path": "file.txt", "limit": 2}))
            .await
            .unwrap()
            .content,
        "a\nb\n[showing lines 1-2 of 5; use offset 3 to continue]"
    );
    assert_eq!(
        read(&temp, json!({"path": "file.txt", "offset": 3, "limit": 2}))
            .await
            .unwrap()
            .content,
        "c\nd\n[showing lines 3-4 of 5; use offset 5 to continue]"
    );
    assert_eq!(
        read(&temp, json!({"path": "file.txt", "offset": 5}))
            .await
            .unwrap()
            .content,
        "e"
    );
}

#[tokio::test]
async fn read_reports_offset_past_end_and_empty_files() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("file.txt"), "a\nb\n").unwrap();
    assert_eq!(
        read(&temp, json!({"path": "file.txt", "offset": 9}))
            .await
            .unwrap()
            .content,
        "[offset 9 is past end of file (2 lines)]"
    );
    std::fs::write(temp.path().join("empty.txt"), "").unwrap();
    assert_eq!(
        read(&temp, json!({"path": "empty.txt"}))
            .await
            .unwrap()
            .content,
        "[empty file]"
    );
}

#[tokio::test]
async fn read_truncates_long_lines_to_the_byte_limit() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("file.txt"), "x".repeat(READ_LIMIT + 1)).unwrap();
    let output = read(&temp, json!({"path": "file.txt"}))
        .await
        .unwrap()
        .content;
    assert!(output.ends_with("\n...[truncated]"));
    assert_eq!(output.len(), READ_LIMIT + "\n...[truncated]".len());
}

#[tokio::test]
async fn read_truncates_multibyte_lines_at_a_char_boundary() {
    let temp = tempfile::tempdir().unwrap();
    // "测" is 3 bytes in UTF-8 and READ_LIMIT % 3 == 1, so byte READ_LIMIT
    // always lands inside a character. The old `output.truncate(READ_LIMIT)`
    // panicked here (`assertion failed: self.is_char_boundary`); the fixed
    // version must back off to the nearest char boundary.
    let content = "测".repeat(READ_LIMIT / 3 + 10);
    std::fs::write(temp.path().join("cjk.txt"), &content).unwrap();
    let output = read(&temp, json!({"path": "cjk.txt"}))
        .await
        .unwrap()
        .content;
    assert!(output.ends_with("\n...[truncated]"));
    // Valid UTF-8 throughout: the truncation point is a char boundary.
    assert!(std::str::from_utf8(output.as_bytes()).is_ok());
    // Truncated at READ_LIMIT rounded down to a char boundary (65535), plus
    // the marker on top (same budget semantics as the ASCII case above).
    assert_eq!(
        output.len(),
        (READ_LIMIT / 3) * 3 + "\n...[truncated]".len()
    );
    assert!(output.starts_with(&"测".repeat(READ_LIMIT / 3)));
}

#[tokio::test]
async fn read_rejects_invalid_paging_arguments() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("file.txt"), "a\n").unwrap();
    assert!(
        read(&temp, json!({"path": "file.txt", "offset": 0}))
            .await
            .unwrap_err()
            .contains(">= 1")
    );
    assert!(
        read(&temp, json!({"path": "file.txt", "limit": 0}))
            .await
            .unwrap_err()
            .contains(">= 1")
    );
    assert!(
        read(&temp, json!({"path": "file.txt", "offset": "x"}))
            .await
            .unwrap_err()
            .contains("non-negative integer")
    );
}

#[tokio::test]
async fn write_creates_a_new_nested_file() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let tool = WriteFile {
        workspace: Workspace::new(temp.path()).unwrap(),
    };
    assert_eq!(
        tool.execute(json!({"path": "new/file.txt", "content": "hello"}))
            .await
            .unwrap()
            .content,
        "file written"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("new/file.txt")).unwrap(),
        "hello"
    );
}

#[tokio::test]
async fn capture_splits_truncated_streams_into_head_and_tail() {
    async fn captured(bytes: Vec<u8>) -> Captured {
        let (mut writer, reader) = tokio::io::duplex(1024);
        tokio::spawn(async move { writer.write_all(&bytes).await.unwrap() });
        capture(reader, None, None).await.unwrap()
    }

    // Well under the budget: full text, no truncation marker.
    let short = captured(vec![b'a'; 1024]).await;
    let output = format_output(Some(0), &short, &empty_captured());
    assert!(!short.truncated);
    assert!(output.contains("aaa"), "{output}");
    assert!(!output.contains("[truncated"), "{output}");

    // A stream straddling HEAD_LIMIT but still within the budget is
    // reconstructed exactly (head + overlapping tail window glued back).
    let mid = captured(vec![b'b'; HEAD_LIMIT + TAIL_LIMIT / 2]).await;
    let output = format_output(Some(0), &mid, &empty_captured());
    assert!(!mid.truncated);
    assert!(!output.contains("[truncated"), "{output}");
    assert_eq!(output.matches('b').count(), HEAD_LIMIT + TAIL_LIMIT / 2);

    // Over the budget: head start survives, tail end survives, middle marked.
    let big = captured(vec![b'o'; 100 * 1024]).await;
    assert!(big.truncated);
    assert_eq!(big.bytes.len(), HEAD_LIMIT);
    assert_eq!(big.tail.len(), TAIL_LIMIT);
    let output = format_output(Some(0), &big, &empty_captured());
    assert!(
        output.starts_with("exit code: 0\nstdout:\noooo"),
        "{output}"
    );
    assert!(
        output.contains(&format!(
            "[truncated: {} bytes omitted]",
            100 * 1024 - HEAD_LIMIT - TAIL_LIMIT
        )),
        "{output}"
    );
    let stdout_section = output.split("\nstderr:\n").next().unwrap();
    assert!(stdout_section.trim_end().ends_with('o'), "{output}");
    assert!(output.contains("\nstderr:\n"), "{output}");

    // Both streams truncated: each gets its own head + marker + tail.
    let err = captured(vec![b'e'; 80 * 1024]).await;
    let output = format_output(Some(1), &big, &err);
    assert!(output.contains(&format!(
        "[truncated: {} bytes omitted]",
        100 * 1024 - HEAD_LIMIT - TAIL_LIMIT
    )));
    assert!(output.contains(&format!(
        "[truncated: {} bytes omitted]",
        80 * 1024 - HEAD_LIMIT - TAIL_LIMIT
    )));
}

#[tokio::test]
async fn capture_truncation_keeps_utf8_boundaries() {
    async fn captured(bytes: Vec<u8>) -> Captured {
        let (mut writer, reader) = tokio::io::duplex(1024);
        tokio::spawn(async move { writer.write_all(&bytes).await.unwrap() });
        capture(reader, None, None).await.unwrap()
    }
    // "a" + 你×21846 = 65539 bytes > OUTPUT_LIMIT: both the head cut (at
    // 49152) and the tail window front land inside a 3-byte character.
    let mut bytes = vec![b'a'];
    for _ in 0..21846 {
        bytes.extend_from_slice("你".as_bytes());
    }
    assert!(bytes.len() > OUTPUT_LIMIT);
    let captured = captured(bytes).await;
    assert!(captured.truncated);
    let rendered = format_output(Some(1), &captured, &empty_captured());
    // No split multibyte char: from_utf8_lossy must not emit U+FFFD.
    assert!(!rendered.contains('\u{FFFD}'), "{rendered}");
    assert!(rendered.contains("[truncated: "), "{rendered}");
    let stdout_section = rendered.split("stderr:\n").next().unwrap();
    // Head ends and tail starts on complete 你 characters (the head section
    // carries the separator newline before the marker, so trim it).
    let head = stdout_section.split("[truncated: ").next().unwrap();
    assert!(head.trim_end().ends_with('你'), "{rendered}");
    let after_marker = stdout_section.split("[truncated: ").nth(1).unwrap();
    let tail = after_marker.split_once('\n').unwrap().1;
    assert!(tail.starts_with('你'), "{rendered}");
}

#[cfg(unix)]
#[tokio::test]
async fn failed_truncated_bash_writes_full_output_log() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let shell = Shell::detect().unwrap();
    let text = run_bash(
        &shell,
        &workspace,
        "printf 'x%.0s' {1..100000}; exit 1",
        None,
        false,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap_err();
    // The displayed text is head + tail with a marker and a log hint.
    assert!(text.contains("[truncated: "), "{text}");
    let path = text
        .split("[full output: ")
        .nth(1)
        .and_then(|rest| rest.split(']').next())
        .expect("failed+truncated output must hint the full log");
    let expected_dir = temp
        .path()
        .join(".e-agent/logs/")
        .to_string_lossy()
        .into_owned();
    assert!(path.starts_with(&expected_dir), "hint path {path}");
    // The log holds the complete untruncated stdout (100000 'x') plus the
    // command echo and stream separators.
    let content = std::fs::read_to_string(path).unwrap();
    assert!(content.starts_with("$ printf"), "{content}");
    assert!(content.contains("--- stdout ---"), "{content}");
    assert!(content.contains("--- stderr ---"), "{content}");
    let stdout_section = content.split("--- stdout ---").nth(1).unwrap();
    let stdout_only = stdout_section.split("--- stderr ---").next().unwrap();
    assert_eq!(stdout_only.matches('x').count(), 100000);
}

#[cfg(unix)]
#[tokio::test]
async fn successful_truncated_bash_writes_full_output_log() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let shell = Shell::detect().unwrap();
    let text = run_bash(
        &shell,
        &workspace,
        "for i in {1..100}; do printf 'y%.0s' {1..1000}; printf '\\n'; done",
        None,
        false,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(text.contains("[truncated: "), "{text}");
    let path = text
        .split("[full output: ")
        .nth(1)
        .and_then(|rest| rest.split(']').next())
        .expect("successful+truncated output must hint the full log");
    let content = std::fs::read_to_string(path).unwrap();
    let stdout_section = content.split("--- stdout ---").nth(1).unwrap();
    let stdout_only = stdout_section.split("--- stderr ---").next().unwrap();
    assert_eq!(stdout_only.matches('y').count(), 100_000);

    // The recovery hint is a workspace path accepted by read_file.
    let recovered = ReadFile {
        workspace: workspace.clone(),
    }
    .execute(json!({"path": path, "limit": 3}))
    .await
    .unwrap();
    assert!(recovered.content.starts_with("$ for i in"), "{recovered:?}");
    assert!(
        recovered.content.contains(&"y".repeat(1000)),
        "{recovered:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn successful_untruncated_bash_output_does_not_write_a_log() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let shell = Shell::detect().unwrap();
    let text = run_bash(
        &shell,
        &workspace,
        "printf 'y'",
        None,
        false,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(!text.contains("[truncated: "), "{text}");
    assert!(!text.contains("[full output: "), "{text}");
    assert!(!temp.path().join(".e-agent/logs").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn successful_truncated_bash_ignores_archive_failure() {
    let temp = tempfile::tempdir().unwrap();
    // A file at this path makes create_dir_all fail without relying on
    // permission behavior that can vary for privileged test runners.
    std::fs::write(temp.path().join(".e-agent"), "not a directory").unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let shell = Shell::detect().unwrap();
    let text = run_bash(
        &shell,
        &workspace,
        "printf 'z%.0s' {1..100000}",
        None,
        false,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect("archive failure must not change successful command result");
    assert!(text.contains("[truncated: "), "{text}");
    assert!(!text.contains("[full output: "), "{text}");
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn unsandboxed_background_shell_dies_with_parent() {
    // The child test process is the helper parent. The shell uses `exec` so
    // the marker is the directly spawned top-level process, not a descendant
    // that would require process-tree containment.
    if let Some(marker) = std::env::var_os("E_AGENT_PDEATH_MARKER") {
        let marker = std::path::PathBuf::from(marker);
        let workspace = Workspace::new(marker.parent().expect("marker parent")).unwrap();
        let shell = Shell::detect().unwrap();
        let slot = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let token = std::env::var("E_AGENT_PDEATH_TOKEN").expect("missing pdeath token");
        let command = format!(
            "echo $$ > {}; exec -a {} /bin/sleep 30",
            marker.display(),
            token
        );
        let _ = run_bash(
            &shell,
            &workspace,
            &command,
            None,
            false,
            Some(slot),
            None,
            None,
            None,
            None,
        )
        .await;
        return;
    }

    use std::os::fd::AsFd;

    struct PdeathGuard {
        helper: Option<std::process::Child>,
        helper_fd: rustix::fd::OwnedFd,
        marker_fd: Option<rustix::fd::OwnedFd>,
    }

    impl PdeathGuard {
        fn kill_helper_and_wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
            let _ =
                rustix::process::pidfd_send_signal(&self.helper_fd, rustix::process::Signal::KILL);
            self.helper.take().expect("helper already reaped").wait()
        }

        fn kill_marker(&self) {
            if let Some(fd) = &self.marker_fd {
                let _ = rustix::process::pidfd_send_signal(fd, rustix::process::Signal::KILL);
            }
        }
    }

    impl Drop for PdeathGuard {
        fn drop(&mut self) {
            self.kill_marker();
            let _ =
                rustix::process::pidfd_send_signal(&self.helper_fd, rustix::process::Signal::KILL);
            if let Some(helper) = self.helper.as_mut() {
                let _ = helper.wait();
            }
        }
    }

    async fn marker_is_terminated(marker_fd: &rustix::fd::OwnedFd) {
        // pidfds become readable when their process exits. Unlike waitid,
        // polling a pidfd does not require the caller to be the process's
        // parent, so this remains valid after the marker is reparented.
        let async_fd = tokio::io::unix::AsyncFd::new(rustix::io::dup(marker_fd.as_fd()).unwrap())
            .expect("failed to register marker pidfd for polling");
        let mut readiness = async_fd
            .readable()
            .await
            .expect("failed to poll marker pidfd");
        readiness.clear_ready();
    }

    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("top-level.pid");
    let unique = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let marker_token = format!("e-agent-pdeath-marker-{unique}");
    let exe = std::env::current_exe().expect("cannot locate the test binary");
    let helper = std::process::Command::new(exe)
        .args([
            "--exact",
            "tools::tests::unsandboxed_background_shell_dies_with_parent",
            "--test-threads=1",
            "--nocapture",
        ])
        .env("E_AGENT_PDEATH_MARKER", &marker)
        .env("E_AGENT_PDEATH_TOKEN", &marker_token)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("failed to spawn the helper parent");
    let helper_pid = helper.id() as i32;
    let helper_fd = rustix::process::pidfd_open(
        rustix::process::Pid::from_raw(helper_pid).expect("invalid helper pid"),
        rustix::process::PidfdFlags::empty(),
    )
    .expect("pidfds are required for identity-safe cleanup");
    let mut guard = PdeathGuard {
        helper: Some(helper),
        helper_fd,
        marker_fd: None,
    };

    // The event is "the pid is published", not "the file exists": the shell's
    // `echo $$ > marker` creates the file before it writes into it, so a reader
    // that stops at existence can parse an empty file. Poll the CONTENT until
    // it is a pid, bounded by a generous upper bound instead of a 5 s
    // expectation that a loaded machine can miss.
    let marker_pid: i32 = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(pid) = std::fs::read_to_string(&marker)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok())
                .filter(|pid| *pid > 0)
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "helper did not publish a parseable top-level pid within 30s (marker: {:?})",
            std::fs::read_to_string(&marker)
        )
    });
    let marker_fd = rustix::process::pidfd_open(
        rustix::process::Pid::from_raw(marker_pid).expect("invalid marker pid"),
        rustix::process::PidfdFlags::empty(),
    )
    .expect("pidfds are required for identity-safe cleanup");
    guard.marker_fd = Some(marker_fd);

    // Pin identity before accepting the published PID. The pidfd then makes
    // all later cleanup identity-safe.
    let stat = std::fs::read_to_string(format!("/proc/{marker_pid}/stat"))
        .expect("marker process disappeared before identity check");
    let fields: Vec<&str> = stat
        .split_once(") ")
        .expect("invalid marker stat")
        .1
        .split_whitespace()
        .collect();
    let marker_ppid: i32 = fields
        .get(1)
        .expect("marker stat missing ppid")
        .parse()
        .expect("marker ppid was not numeric");
    assert_eq!(
        marker_ppid, helper_pid,
        "marker was not still owned by helper"
    );
    let exec_ready = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(cmdline) = std::fs::read(format!("/proc/{marker_pid}/cmdline"))
                && cmdline.split(|byte| *byte == 0).next() == Some(marker_token.as_bytes())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        exec_ready.is_ok(),
        "marker process did not reach its unique argv"
    );
    // Killing the helper exercises the parent-death path rather than the
    // normal process-group cancellation guard.
    let helper_status = guard
        .kill_helper_and_wait()
        .expect("failed to reap helper parent");
    assert!(
        !helper_status.success(),
        "helper was not killed: {helper_status}"
    );

    let gone = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(marker_fd) = &guard.marker_fd {
                marker_is_terminated(marker_fd).await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    // Cleanup is deliberately before the assertion: a failed check must not
    // leave the directly spawned process behind.
    if gone.is_err() {
        guard.kill_marker();
    }
    assert!(
        gone.is_ok(),
        "top-level bash process survived helper SIGKILL"
    );
}

#[cfg(unix)]
fn write_shell_wrapper(path: &Path, body: &str) -> Shell {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut shell = Shell::detect().unwrap();
    shell.executable = path.to_string_lossy().into_owned();
    shell
}

#[cfg(target_os = "linux")]
fn process_stat(pid: u32) -> Option<(u8, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat
        .rsplit_once(") ")?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    Some((fields[0].as_bytes()[0], fields[19].parse().ok()?))
}

#[cfg(target_os = "linux")]
async fn wait_for_original_process_gone(pid: u32, starttime: u64) {
    while process_stat(pid).is_some_and(|(state, started)| state != b'Z' && starttime == started) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
async fn wait_for_original_process_gone(pid: u32, _starttime: u64) {
    loop {
        let status = std::process::Command::new("/bin/kill")
            .arg("-0")
            .arg(pid.to_string())
            .status()
            .expect("failed to check child pid");
        if !status.success() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_foreground_waiter_cancels_registered_command() {
    let temp = tempfile::tempdir().unwrap();
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
    let pid_file = temp.path().join("child.pid");
    let wrapper = write_shell_wrapper(
        &temp.path().join("pid-shell"),
        &format!(
            "/bin/bash \"$@\" & echo $! > '{0}.tmp' && mv '{0}.tmp' '{0}' ; wait",
            pid_file.display()
        ),
    );
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: None,
        sender: Some(sender),
        background: background.clone(),
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell: wrapper,
        owner_session: None,
    };
    let task = tokio::spawn(async move { tool.execute(json!({"command":"sleep 30"})).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while background.all_running_ids().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("command was not registered");
    wait_for_path(&pid_file).await;
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("wrapper did not publish child pid")
        .trim()
        .parse()
        .expect("child pid was not numeric");
    #[cfg(target_os = "linux")]
    let starttime = process_stat(pid)
        .expect("child process stat was not available")
        .1;
    #[cfg(all(unix, not(target_os = "linux")))]
    let starttime = 0;
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !background.all_running_ids().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dropping the foreground waiter left its command running");
    tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_original_process_gone(pid, starttime),
    )
    .await
    .expect("foreground process survived dropped waiter");
    assert!(
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("completion channel stayed open after cancellation")
            .is_none(),
        "dropped foreground task emitted completion"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_cancel_before_threshold_returns_error_without_event() {
    let temp = tempfile::tempdir().unwrap();
    let shell = Shell::detect().unwrap();
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(60)),
        sender: Some(sender),
        background: background.clone(),
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell,
        owner_session: None,
    };
    let task = tokio::spawn(async move { tool.execute(json!({"command":"sleep 5"})).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while background.all_running_ids().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // The fresh registry allocates id 1; cancellation intentionally accepts hidden entries by id.
    let id = background.all_running_ids()[0];
    background
        .cancel_with_source(id, crate::agent::CancellationSource::User)
        .unwrap();
    let error = task.await.unwrap().unwrap_err();
    assert!(error.contains("background task cancelled"), "{error}");
    assert!(events.try_recv().is_err());
    assert!(background.running().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_without_threshold_waits_for_command_result() {
    let temp = tempfile::tempdir().unwrap();
    let wrapper = temp.path().join("delayed-shell");
    let shell = write_shell_wrapper(&wrapper, "/bin/sleep 1.1; exec /bin/bash \"$@\"");
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: None,
        sender: Some(sender),
        background: background.clone(),
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell,
        owner_session: None,
    };
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        tool.execute(json!({"command":"printf finished"})),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.content.contains("finished"));
    assert!(!result.content.contains("foreground threshold"));
    assert!(events.try_recv().is_err());
    assert!(background.running().is_empty());
}

#[cfg(unix)]
const BASH_STDIN_HELPER: &str = "E_AGENT_BASH_STDIN_HELPER";

/// A bash child never inherits a stdin: the agent has nobody on the other end
/// of a descriptor, so `cat` (any command that reads stdin) must see EOF and
/// exit instead of blocking on the agent's — or an adopted task's — stdin
/// forever. The incident this encodes: a read-only `sed` command blocked 3
/// hours waiting for input that could never arrive.
#[cfg(unix)]
#[tokio::test]
async fn bash_children_read_eof_instead_of_inheriting_stdin() {
    if std::env::var_os(BASH_STDIN_HELPER).is_some() {
        let temp = tempfile::tempdir().unwrap();
        // A live completion channel is what makes the threshold real: without
        // one, adoption is refused and the command stays foreground forever.
        let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
        let tool = Bash {
            is_main: false,
            workspace: Workspace::new(temp.path()).unwrap(),
            // `cat` needs a few milliseconds with /dev/null stdin and can only
            // end by hitting this threshold when it reads an inherited fd.
            timeout: Some(Duration::from_secs(5)),
            sender: Some(sender),
            background: BackgroundTasks::new(
                Some(Duration::from_secs(30)),
                SandboxPolicy::fixed(None),
            ),
            sandbox: SandboxPolicy::fixed(None),
            read_only: false,
            protect_git: false,
            shell: Shell::detect().unwrap(),
            owner_session: None,
        };
        let outcome = tool.execute(json!({"command": "cat"})).await.unwrap();
        assert!(
            !outcome.content.contains("foreground threshold"),
            "cat waited on an inherited stdin instead of reading EOF:\n{}",
            outcome.content
        );
        assert!(
            outcome.content.contains("exit code: 0"),
            "cat did not read EOF from /dev/null:\n{}",
            outcome.content
        );
        return;
    }
    // Re-exec this test with a stdin pipe nobody writes to and nobody closes,
    // so an inherited fd 0 is an open descriptor that never reaches EOF. The
    // assertion above then fails deterministically whether or not the test
    // runner's own stdin happens to be /dev/null.
    let temp = tempfile::tempdir().unwrap();
    let log_path = temp.path().join("helper.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tools::tests::bash_children_read_eof_instead_of_inheriting_stdin",
            "--test-threads=1",
            "--nocapture",
        ])
        .env(BASH_STDIN_HELPER, "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::from(log.try_clone().unwrap()))
        .stderr(std::process::Stdio::from(log))
        .spawn()
        .expect("failed to spawn the stdin helper");
    // Held open (never written, never closed) until the helper exits.
    let _held_stdin = child.stdin.take().expect("helper stdin is piped");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "the stdin helper never finished; log:\n{}",
                std::fs::read_to_string(&log_path).unwrap_or_default()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        status.success(),
        "helper failed: a bash child inherited stdin\n{}",
        std::fs::read_to_string(&log_path).unwrap_or_default()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_adoption_then_cancel_kills_its_process_group() {
    let temp = tempfile::tempdir().unwrap();
    let pid_file = temp.path().join("child.pid");
    // Exercise 300 ms of shell startup latency without host-wide load.
    // The one-second fixture timeout leaves time for PID publication before cleanup.
    use std::os::unix::fs::PermissionsExt;
    let wrapper = temp.path().join("delayed-bash");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\n/bin/sleep 0.3\nexec /bin/bash \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut shell = Shell::detect().unwrap();
    shell.executable = wrapper.to_string_lossy().into_owned();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(1)),
        sender: Some(sender.clone()),
        background: BackgroundTasks::new(
            Some(Duration::from_secs(30 * 60)),
            SandboxPolicy::fixed(None),
        ),
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell,
        owner_session: None,
    };
    let outcome = tool
        .execute(json!({"command": "sleep 30 & echo $! > child.pid; wait"}))
        .await
        .unwrap();
    assert!(outcome.content.contains("foreground threshold"));
    let task_id = 1;
    assert!(
        tool.background
            .cancel_with_source(task_id, crate::agent::CancellationSource::User)
            .is_some()
    );
    let event = receiver.recv().await.unwrap();
    assert!(matches!(event, AgentEvent::BackgroundCompleted { .. }));
    let pid = std::fs::read_to_string(pid_file).unwrap();
    let pid = pid.trim().parse::<u32>().expect("child PID is numeric");
    assert!(pid > 0, "child PID must be nonzero");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let status = std::process::Command::new("/bin/kill")
        .arg("-0")
        .arg(pid.to_string())
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "adopted command child survived explicit cancellation"
    );
}

#[test]
fn bash_description_explains_the_sandbox_only_when_enabled() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let background =
        BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None));

    // No sandbox: plain description, no sandbox caveats.
    let plain = Bash {
        is_main: false,
        workspace: workspace.clone(),
        timeout: Some(Duration::from_secs(1)),
        sender: None,
        background: background.clone(),
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    let plain_desc = plain.spec().description;
    #[cfg(windows)]
    assert!(
        !plain_desc.contains("restricted primary token"),
        "{plain_desc}"
    );
    #[cfg(not(windows))]
    assert!(!plain_desc.contains("sandbox"), "{plain_desc}");

    // Sandboxed with writable workspace AND protect_git = true (subagent).
    let sandboxed = Bash {
        is_main: false,
        workspace: workspace.clone(),
        timeout: Some(Duration::from_secs(1)),
        sender: None,
        background: background.clone(),
        sandbox: SandboxPolicy::fixed(Some(crate::config::Sandbox {
            apply_to_main: true,
            enabled: true,
            network: false,
            workspace_writable: true,
            gpu: false,
            writable_paths: vec!["/mnt/big/cargo-home".into()],
            readable_paths: vec!["~/.rustup".into()],
            readable_mounts: Vec::new(),
            writable_mounts: Vec::new(),
        })),
        read_only: false,
        protect_git: true,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    let desc = sandboxed.spec().description;
    #[cfg(windows)]
    {
        assert!(desc.contains("Windows restricted primary token"), "{desc}");
        assert!(!desc.to_lowercase().contains("bubblewrap"), "{desc}");
        assert!(
            desc.contains("workspace is an allowed write root"),
            "{desc}"
        );
        assert!(desc.contains("not read isolation"), "{desc}");
        assert!(desc.contains("Everyone"), "{desc}");
    }
    #[cfg(not(windows))]
    {
        assert!(desc.contains("bubblewrap sandbox"), "{desc}");
        assert!(desc.contains("workspace is writable"), "{desc}");
    }
    #[cfg(not(windows))]
    {
        assert!(desc.contains("OUTSIDE the sandbox"), "{desc}");
        assert!(desc.contains("network is disabled"), "{desc}");
        assert!(desc.contains("~/.rustup"), "{desc}");
        assert!(desc.contains("read_file/write_file/edit_file"), "{desc}");
        assert!(desc.contains("linked-worktree pointer"), "{desc}");
        assert!(desc.contains("read-only to prevent"), "{desc}");
    }
    assert!(desc.contains("/mnt/big/cargo-home"), "{desc}");
    #[cfg(windows)]
    assert!(desc.contains("protect_git = false"), "{desc}");
    #[cfg(not(windows))]
    assert!(desc.contains("`.git`"), "{desc}");

    // Sandboxed with read-only workspace, protect_git = false (main).
    let sandboxed_ro = Bash {
        is_main: false,
        workspace: workspace.clone(),
        timeout: Some(Duration::from_secs(1)),
        sender: None,
        background: background.clone(),
        sandbox: SandboxPolicy::fixed(Some(crate::config::Sandbox {
            apply_to_main: true,
            enabled: true,
            network: true,
            workspace_writable: false,
            gpu: false,
            writable_paths: vec![],
            readable_paths: vec![],
            readable_mounts: Vec::new(),
            writable_mounts: Vec::new(),
        })),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    let desc_ro = sandboxed_ro.spec().description;
    #[cfg(windows)]
    assert!(
        desc_ro.contains("workspace is not an allowed write root"),
        "{desc_ro}"
    );
    #[cfg(not(windows))]
    assert!(desc_ro.contains("workspace is read-only"), "{desc_ro}");
    // Use a precise marker: the protect-git text includes backtick-wrapped `.git`.
    assert!(
        !desc_ro.contains("`.git`"),
        "main agent description must not claim .git is read-only: {desc_ro}"
    );

    // Sandboxed with writable workspace, protect_git = false (main):
    // must NOT mention .git.
    let sandboxed_main = Bash {
        is_main: false,
        workspace,
        timeout: Some(Duration::from_secs(1)),
        sender: None,
        background,
        sandbox: SandboxPolicy::fixed(Some(crate::config::Sandbox {
            apply_to_main: true,
            enabled: true,
            network: true,
            workspace_writable: true,
            gpu: false,
            writable_paths: vec![],
            readable_paths: vec![],
            readable_mounts: Vec::new(),
            writable_mounts: Vec::new(),
        })),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    let desc_main = sandboxed_main.spec().description;
    assert!(
        !desc_main.contains("`.git`"),
        "main agent description must not claim .git is read-only: {desc_main}"
    );
}

#[test]
fn bash_spec_explains_async_command_choice_and_preserves_schema() {
    let temp = tempfile::tempdir().unwrap();
    let (tool, _) = background_bash(&temp, Duration::from_secs(30));
    let spec = tool.spec();
    let properties = spec.parameters.get("properties").unwrap();
    let description = spec.description;
    let background = properties["background"]["description"].as_str().unwrap();
    let detached = properties["detached"]["description"].as_str().unwrap();

    assert!(description.contains("if unsure, use `background: true` without `detached`"));
    assert!(
        ["builds", "tests", "downloads", "translations", "scripts"]
            .iter()
            .all(|example| background.contains(example))
            && background.contains("long computations expected to finish")
            && background.contains("completion is delivered")
            && background.contains("BackgroundCompletionNotice")
            && background.contains("Do NOT poll, sleep, or wait for it")
            && background.contains("continue other work or end your turn")
    );
    assert!(
        detached.starts_with("RARE: ONLY")
            && detached.contains("Requires background:true")
            && detached.contains("completion is never delivered")
            && detached.contains("does not keep the session alive")
            && detached.contains("NEVER use for builds/tests/downloads/translations/scripts")
            && detached.contains("whose result/output the agent needs")
    );
    assert_eq!(spec.parameters["type"], json!("object"));
    assert_eq!(spec.parameters["required"], json!(["command"]));
    assert_eq!(properties["command"]["type"], json!("string"));
    assert_eq!(properties["background"]["type"], json!("boolean"));
    assert_eq!(properties["detached"]["type"], json!("boolean"));
    assert_eq!(properties["title"]["type"], json!("string"));
    assert!(
        properties["title"]["description"]
            .as_str()
            .unwrap()
            .contains("blank titles fall back")
    );
    assert!(properties["background"].get("default").is_none());
    assert!(properties["detached"].get("default").is_none());
}

#[tokio::test]
async fn bash_detached_requires_background_and_keeps_title() {
    let temp = tempfile::tempdir().unwrap();
    let (tool, _) = background_bash(&temp, Duration::from_secs(30));
    let error = tool
        .execute(json!({"command": "true", "detached": true}))
        .await
        .unwrap_err();
    assert!(error.contains("detached` requires `background: true"));

    tool.execute(json!({
        "command": "sleep 30",
        "background": true,
        "detached": true,
        "title": "daemon title"
    }))
    .await
    .unwrap();
    assert_eq!(tool.background.running()[0].label, "daemon title");
    assert_eq!(
        tool.background.running()[0].full_command.as_deref(),
        Some("sleep 30")
    );
    tool.background
        .cancel_with_source(1, crate::agent::CancellationSource::System);
}

#[test]
fn read_only_builtins_exclude_write_edit_and_bash_without_sandbox() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let (tools, _) = builtins_with_web_search(
        workspace,
        None,
        None,
        SandboxPolicy::fixed(None),
        true,
        None,
        None,
    );
    let names: Vec<String> = tools.iter().map(|tool| tool.spec().name).collect();
    assert_eq!(
        names,
        [
            "read_file",
            "read_image",
            "compare_images",
            "notes",
            "get_background_tasks",
            "cancel_background_task",
            "get_goal",
            "update_goal",
            "request_compaction",
            "get_context_usage",
            "read_output",
            "history",
        ],
        "read-only without a sandbox: no write/edit and fail-closed no bash"
    );
}

#[test]
fn read_only_builtins_keep_bash_with_a_narrowed_sandbox() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let (tools, _) = builtins_with_web_search(
        workspace,
        Some(WebSearchSource::Exa("key".into())),
        Some(WebFetchSource::Local),
        SandboxPolicy::fixed(Some(crate::config::Sandbox {
            apply_to_main: true,
            enabled: true,
            network: true,
            workspace_writable: true,
            gpu: false,
            writable_paths: vec!["/mnt/big/cargo-home".into()],
            readable_paths: vec!["~/.rustup".into()],
            readable_mounts: Vec::new(),
            writable_mounts: Vec::new(),
        })),
        true,
        None,
        None,
    );
    let names: Vec<String> = tools.iter().map(|tool| tool.spec().name).collect();
    #[cfg(windows)]
    let shell_name = "pwsh";
    #[cfg(not(windows))]
    let shell_name = "bash";
    assert_eq!(
        names,
        [
            "read_file",
            "read_image",
            "compare_images",
            "notes",
            "get_background_tasks",
            "cancel_background_task",
            shell_name,
            "web_search",
            "web_fetch",
            "get_goal",
            "update_goal",
            "request_compaction",
            "get_context_usage",
            "read_output",
            "history",
        ],
        "read-only with a sandbox keeps the shell and web_search"
    );
    // The shell description must reflect the narrowed policy.
    let bash_desc = tools
        .iter()
        .find(|tool| tool.spec().name == shell_name)
        .unwrap()
        .spec()
        .description;
    #[cfg(windows)]
    {
        assert!(
            bash_desc.contains("workspace is not an allowed write root"),
            "{bash_desc}"
        );
        assert!(bash_desc.contains("no network isolation"), "{bash_desc}");
    }
    #[cfg(not(windows))]
    {
        assert!(bash_desc.contains("workspace is read-only"), "{bash_desc}");
        assert!(
            !bash_desc.contains("network is disabled"),
            "read-only bash follows the main network=true: {bash_desc}"
        );
        assert!(
            bash_desc.contains("~/.rustup"),
            "readable roots survive the narrowing: {bash_desc}"
        );
    }
    assert!(
        !bash_desc.contains("/mnt/big/cargo-home"),
        "writable roots are dropped from the description: {bash_desc}"
    );
}

#[test]
fn read_only_sandbox_derivation_narrows_and_keeps_readable_roots() {
    let sandbox = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: vec!["/mnt/big/cargo-home".into()],
        readable_paths: vec!["~/.rustup".into(), "~/.local".into()],
        writable_mounts: vec![("/mnt/big/cargo-home".into(), "/mnt/big/cargo-home".into())],
        readable_mounts: vec![("/home/x/.rustup".into(), "/home/x/.rustup".into())],
    };
    let narrowed = read_only_sandbox(&sandbox);
    assert!(narrowed.enabled);
    assert!(
        narrowed.network,
        "network follows the main config (true here) — read-only roles keep read-only network ops"
    );
    assert!(!narrowed.workspace_writable, "workspace must be read-only");
    assert!(
        narrowed.writable_paths.is_empty(),
        "extra writable roots must be dropped"
    );
    assert_eq!(
        narrowed.readable_paths,
        vec!["~/.rustup".to_owned(), "~/.local".to_owned()],
        "readable roots must be preserved"
    );
    assert!(
        narrowed.writable_mounts.is_empty(),
        "writable mounts must be dropped in read-only mode"
    );
    assert_eq!(
        narrowed.readable_mounts,
        vec![("/home/x/.rustup".to_owned(), "/home/x/.rustup".to_owned())],
        "readable mounts must be preserved"
    );
    // The gpu opt-in is a host-resource grant like network: read-only roles
    // keep the main configuration's value.
    let gpu_policy = crate::config::Sandbox {
        apply_to_main: true,
        gpu: true,
        ..sandbox.clone()
    };
    assert!(read_only_sandbox(&gpu_policy).gpu);
}

#[test]
fn read_only_sandbox_follows_main_network_config() {
    let mut sandbox = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: vec!["/mnt/big/cargo-home".into()],
        readable_paths: vec!["~/.rustup".into()],
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    };
    // Main config network = true → the read-only role keeps networking.
    let narrowed = read_only_sandbox(&sandbox);
    assert!(
        narrowed.network,
        "network=true in the main config must carry over to the read-only sandbox"
    );
    // Main config network = false → the read-only role is offline too.
    sandbox.network = false;
    let narrowed = read_only_sandbox(&sandbox);
    assert!(
        !narrowed.network,
        "network=false in the main config must carry over to the read-only sandbox"
    );
    // The read-only guarantees hold either way.
    assert!(!narrowed.workspace_writable, "workspace must be read-only");
    assert!(
        narrowed.writable_paths.is_empty(),
        "extra writable roots must be dropped"
    );
    assert_eq!(
        narrowed.readable_paths,
        vec!["~/.rustup".to_owned()],
        "readable roots must be preserved"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn background_bash_uses_the_facade_sandbox_not_the_registry_one() {
    // Regression: a background command must run under THIS Bash facade's
    // sandbox (a read-only role's narrowed policy), never the shared
    // registry's wider one — otherwise a read-only subagent's background
    // bash could write to the workspace.
    let Some(mut registry_sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    // The registry (parent) policy is deliberately writable + networked.
    registry_sandbox.workspace_writable = true;
    registry_sandbox.network = true;
    let narrowed = read_only_sandbox(&registry_sandbox);

    let temp = tempfile::tempdir().unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut bash = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(30)),
        sender: None,
        background: BackgroundTasks::new(
            Some(Duration::from_secs(30 * 60)),
            SandboxPolicy::fixed(Some(registry_sandbox)),
        ),
        sandbox: SandboxPolicy::fixed(Some(narrowed)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    bash.set_event_sender(sender.clone());
    bash.background.set_event_sender(sender);

    let started = bash
        .execute(json!({"command": "touch escape.txt", "background": true}))
        .await
        .unwrap()
        .content;
    assert!(started.starts_with("started background task"), "{started}");

    let event = tokio::time::timeout(Duration::from_secs(10), receiver.recv())
        .await
        .expect("timed out waiting for the background completion")
        .unwrap();
    let AgentEvent::BackgroundCompleted { output, .. } = event else {
        panic!("expected BackgroundCompleted");
    };
    assert!(
        !temp.path().join("escape.txt").exists(),
        "background bash escaped the facade's read-only sandbox; output: {output}"
    );
}

#[tokio::test]
async fn foreground_or_adopt_fast_command_returns_result_without_completion_event() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));
    let result = bash
        .execute(json!({"command": "printf fast"}))
        .await
        .unwrap();
    assert!(result.content.contains("stdout:\nfast\n"));
    assert!(!result.background_started);
    assert!(receiver.try_recv().is_err());
    assert!(bash.background.running().is_empty());
}

#[tokio::test]
async fn foreground_zero_threshold_adopts_immediately_and_delivers_output_once() {
    // Completion wins with a nonzero real threshold in foreground_or_adopt_fast_command_returns_result_without_completion_event;
    // at zero, timeout necessarily beats shell startup, so adoption must win.
    let temp = tempfile::tempdir().unwrap();
    let wrapper = temp.path().join("zero-threshold-shell");
    // The shell parks on a gate file instead of sleeping for 0.1 s: the zero
    // threshold can only lose the adoption race to a child that has already
    // EXITED, and a loaded machine can delay the executor's first poll of the
    // timeout past any fixed sleep. Parked, the child cannot exit until the
    // test releases it — after the adoption receipt has been observed.
    let gate = temp.path().join("zero-threshold-gate");
    let shell = write_shell_wrapper(
        &wrapper,
        &format!(
            "printf fast; i=0; while [ ! -f '{}' ] && [ $i -lt 3000 ]; do /bin/sleep 0.01; i=$((i+1)); done; exec /bin/bash \"$@\"",
            gate.display()
        ),
    );
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
    let task = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::ZERO),
        sender: Some(sender),
        background: background.clone(),
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell,
        owner_session: None,
    };
    let adopted = task.execute(json!({"command":"ignored"})).await.unwrap();
    assert!(
        adopted.background_started,
        "auto-adoption starts background work"
    );
    assert!(
        !adopted.content.contains(BACKGROUND_REMINDER),
        "the reminder is delivered as a separate Notice, never in the tool result"
    );
    let receipt = adopted.content;
    assert!(receipt.contains("foreground threshold"));
    assert!(receipt.contains("started background task"));
    // Release the parked shell: its completion is the next event, so wait for
    // it (bounded) instead of assuming it arrives inside a short sleep.
    std::fs::write(&gate, "").unwrap();
    let AgentEvent::BackgroundCompleted { output, .. } =
        tokio::time::timeout(Duration::from_secs(30), events.recv())
            .await
            .expect("adopted task never published its completion")
            .expect("completion channel closed")
    else {
        panic!("expected completion")
    };
    assert!(output.contains("fast"), "{output}");
    assert!(
        tokio::time::timeout(Duration::from_millis(30), events.recv())
            .await
            .is_err()
    );
    assert!(background.running().is_empty());
}

#[cfg(unix)]
async fn wait_for_path(path: &Path) {
    // Bounded by a generous upper bound, and sleeping instead of spinning so a
    // loaded machine is not asked to schedule a busy waiter.
    tokio::time::timeout(Duration::from_secs(30), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("command did not reach its synchronization point");
}

#[cfg(unix)]
fn gated_command(temp: &tempfile::TempDir) -> String {
    format!(
        "printf before; touch '{}'; while [ ! -f '{}' ]; do :; done; printf after",
        temp.path().join("ready").display(),
        temp.path().join("gate").display()
    )
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_zero_threshold_parking_command_is_adopted_once_with_output() {
    let temp = tempfile::tempdir().unwrap();
    let shell = write_shell_wrapper(
        &temp.path().join("zero-park-shell"),
        "echo before; /bin/sleep 1; printf before; exec /bin/bash \"$@\"",
    );
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
    let task = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::ZERO),
        sender: Some(sender),
        background: background.clone(),
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell,
        owner_session: None,
    };
    let adopted = task
        .execute(json!({"command":"printf after"}))
        .await
        .unwrap();
    assert!(
        adopted.background_started,
        "auto-adoption starts background work"
    );
    assert!(
        !adopted.content.contains(BACKGROUND_REMINDER),
        "the reminder is delivered as a separate Notice, never in the tool result"
    );
    let receipt = adopted.content;
    assert!(receipt.contains("foreground threshold"));
    let AgentEvent::BackgroundCompleted { output, .. } =
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("expected completion")
    };
    assert!(output.contains("before"), "{output}");
    assert!(output.contains("after"), "{output}");
    assert!(
        tokio::time::timeout(Duration::from_millis(30), events.recv())
            .await
            .is_err()
    );
    assert!(background.running().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_adoption_keeps_process_output_and_exposes_task() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(30));
    let background = bash.background.clone();
    let mut bash = bash;
    bash.timeout = Some(Duration::from_secs(5));
    let command = gated_command(&temp);
    let running = tokio::spawn(async move { bash.execute(json!({"command": command})).await });
    wait_for_path(&temp.path().join("ready")).await;
    assert!(background.running().is_empty());
    let adopted = running.await.unwrap().unwrap();
    assert!(
        adopted.background_started,
        "auto-adoption starts background work"
    );
    assert!(
        !adopted.content.contains(BACKGROUND_REMINDER),
        "the reminder is delivered as a separate Notice, never in the tool result"
    );
    let receipt = adopted.content;
    assert!(receipt.contains("foreground threshold"));
    let task = background.running();
    assert_eq!(task.len(), 1);
    std::fs::write(temp.path().join("gate"), "").unwrap();
    let event = receiver.recv().await.unwrap();
    let AgentEvent::BackgroundCompleted { output, .. } = event else {
        panic!("expected completion")
    };
    assert!(output.contains("before"), "{output}");
    assert!(output.contains("after"), "{output}");
    assert!(receiver.try_recv().is_err());
}

fn background_bash(
    temp: &tempfile::TempDir,
    timeout: Duration,
) -> (Bash, tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut bash = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(30)),
        sender: None,
        background: BackgroundTasks::new(Some(timeout), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    bash.set_event_sender(sender.clone());
    // This helper also exercises BackgroundTasks directly in a few tests.
    // Registry-origin work therefore uses the same test receiver.
    bash.background.set_event_sender(sender);
    (bash, receiver)
}

/// Upper bound for "a real background command reached this state". It bounds
/// the wait; it is never the expected duration.
const BACKGROUND_EVENT_BOUND: Duration = Duration::from_secs(30);

/// Wait until task `id`'s spooled output contains `needle`. The task's output
/// growing is the event; a fixed sleep only guesses when it happened.
async fn wait_for_background_output(background: &BackgroundTasks, id: u64, needle: &[u8]) {
    tokio::time::timeout(BACKGROUND_EVENT_BOUND, async {
        loop {
            if let Some(bytes) = background.output(id)
                && bytes.windows(needle.len()).any(|window| window == needle)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "background task {id} never spooled {:?} (spool: {:?})",
            String::from_utf8_lossy(needle),
            background
                .output(id)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        )
    });
}

/// Wait until no background task is registered any more: a cancelled task
/// leaves the registry before its completion event is emitted, so this is the
/// ordering-safe point to start the next task.
async fn wait_for_no_running_background_task(background: &BackgroundTasks) {
    tokio::time::timeout(BACKGROUND_EVENT_BOUND, async {
        while !background.all_running_ids().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cancelled background task stayed registered");
}

/// Wait for the completion event OF task `id`, ignoring any completion that
/// belongs to an earlier task.
async fn wait_for_background_completion(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    id: u64,
) {
    tokio::time::timeout(BACKGROUND_EVENT_BOUND, async {
        loop {
            match events.recv().await {
                Some(AgentEvent::BackgroundCompleted { id: done, .. }) if done == id => return,
                Some(_) => continue,
                None => panic!("completion channel closed before task {id} completed"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("background task {id} never published its completion"));
}

fn sandbox() -> Option<crate::config::Sandbox> {
    // Only run when bwrap is actually installed and user namespaces work.
    bwrap_available().then(|| crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: Vec::new(),
        readable_paths: Vec::new(),
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    })
}

/// Sandbox A (live: workspace writable, network on, `extra` writable) and
/// B (workspace read-only, no network, `extra` read-only), so every part of
/// the argv and of the tool description changes between them.
#[cfg(unix)]
fn sandbox_a_and_b(extra: &std::path::Path) -> (crate::config::Sandbox, crate::config::Sandbox) {
    let extra = extra.to_string_lossy().into_owned();
    let a = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: vec![extra.clone()],
        readable_paths: Vec::new(),
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    };
    let b = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        network: false,
        workspace_writable: false,
        gpu: false,
        writable_paths: Vec::new(),
        readable_paths: vec![extra],
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    };
    (a, b)
}

/// The bash facade a session build produces: bound to the factory's LIVE
/// policy cell (not a copy), so a `[sandbox]` reload reaches its next
/// dispatch.
#[cfg(unix)]
fn live_bash(workspace: &std::path::Path, policy: &SandboxPolicy, read_only: bool) -> Bash {
    live_bash_as(workspace, policy, read_only, false)
}

/// Like [`live_bash`], with an explicit tool-assembly identity: `is_main`
/// true mirrors the main-session builder, false a delegate/subagent builder.
#[cfg(unix)]
fn live_bash_as(
    workspace: &std::path::Path,
    policy: &SandboxPolicy,
    read_only: bool,
    is_main: bool,
) -> Bash {
    Bash {
        workspace: Workspace::new(workspace).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), policy.clone()),
        sandbox: policy.clone(),
        read_only,
        protect_git: false,
        is_main,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    }
}

#[cfg(unix)]
fn child_only(sandbox: crate::config::Sandbox) -> crate::config::Sandbox {
    crate::config::Sandbox {
        apply_to_main: false,
        ..sandbox
    }
}

/// `--bind-try SRC DST` / `--ro-bind-try SRC DST` presence in a plan argv.
#[cfg(unix)]
fn has_mount(args: &[String], flag: &str, path: &str) -> bool {
    args.windows(3)
        .any(|w| w[0] == flag && w[1] == path && w[2] == path)
}

/// The workspace self-bind flag in a plan argv (`--bind` vs `--ro-bind`).
#[cfg(unix)]
fn workspace_bind(args: &[String], root: &str) -> &'static str {
    args.windows(3)
        .rposition(|w| (w[0] == "--bind" || w[0] == "--ro-bind") && w[1] == root && w[2] == root)
        .map(|at| {
            if args[at] == "--bind" {
                "--bind"
            } else {
                "--ro-bind"
            }
        })
        .expect("workspace bind missing")
}

/// Sandbox hot reload, execution level: the SAME already-built bash tool
/// re-reads the live policy at each dispatch, so the next invocation's bwrap
/// plan (mounts + network) and its model-facing description follow the edit —
/// no session rebuild. Plan-only (no bwrap run, no bwrap required).
#[cfg(unix)]
#[test]
fn bash_dispatch_follows_the_live_sandbox_policy() {
    let extra = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (a, b) = sandbox_a_and_b(extra.path());
    let root = crate::canonicalize_path(workspace.path()).unwrap();
    let root_str = root.to_string_lossy().into_owned();
    let extra_str = extra.path().to_string_lossy().into_owned();
    // The factory's cell, handed to the tool at build time.
    let policy = SandboxPolicy::fixed(Some(a));
    let bash = live_bash(workspace.path(), &policy, false);

    let before = bash.dispatch_args("true").unwrap().expect("policy A");
    assert!(
        has_mount(&before, "--bind-try", &extra_str),
        "policy A mounts the extra writable root: {before:?}"
    );
    assert_eq!(workspace_bind(&before, &root_str), "--bind", "{before:?}");
    assert!(
        !before.iter().any(|arg| arg == "--unshare-net"),
        "{before:?}"
    );
    let description = bash.spec().description;
    assert!(
        description.contains(&format!("Extra writable paths: {extra_str}")),
        "{description}"
    );

    // `[sandbox]` reload: same tool, new live policy.
    policy.replace(Some(b));

    let after = bash.dispatch_args("true").unwrap().expect("policy B");
    assert!(
        has_mount(&after, "--ro-bind-try", &extra_str),
        "policy B mounts the same root read-only: {after:?}"
    );
    assert!(
        !has_mount(&after, "--bind-try", &extra_str),
        "the writable mount is gone after the reload: {after:?}"
    );
    assert_eq!(workspace_bind(&after, &root_str), "--ro-bind", "{after:?}");
    assert!(
        after.iter().any(|arg| arg == "--unshare-net"),
        "policy B drops networking: {after:?}"
    );
    let description = bash.spec().description;
    assert!(
        description.contains(&format!("Extra read-only paths: {extra_str}"))
            && description.contains("The network is disabled"),
        "the tool description is refreshed from the live policy: {description}"
    );
    assert!(
        !description.contains("Extra writable paths"),
        "no stale writable-path claim survives the reload: {description}"
    );
}

/// Read-only roles: the read-only narrowing is derived from the LIVE policy at
/// every dispatch, and a reload that disables the sandbox fails the shell
/// CLOSED (an unsandboxed shell would defeat the role).
#[cfg(unix)]
#[test]
fn read_only_bash_narrows_the_live_policy_per_dispatch() {
    let extra = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (a, b) = sandbox_a_and_b(extra.path());
    let root = crate::canonicalize_path(workspace.path()).unwrap();
    let root_str = root.to_string_lossy().into_owned();
    let extra_str = extra.path().to_string_lossy().into_owned();
    let policy = SandboxPolicy::fixed(Some(a));
    let bash = live_bash(workspace.path(), &policy, true);

    // Policy A is workspace-writable with an extra writable root; the
    // read-only facade narrows it (workspace read-only, extra writable root
    // dropped) while keeping A's networking.
    let narrowed_a = bash.dispatch_args("true").unwrap().expect("policy A");
    assert_eq!(
        workspace_bind(&narrowed_a, &root_str),
        "--ro-bind",
        "{narrowed_a:?}"
    );
    assert!(
        !has_mount(&narrowed_a, "--bind-try", &extra_str),
        "a read-only role never gains the live writable root: {narrowed_a:?}"
    );
    assert!(
        !narrowed_a.iter().any(|arg| arg == "--unshare-net"),
        "A keeps networking for read-only reads: {narrowed_a:?}"
    );

    // The reload's narrowing is derived from B, not from a build-time copy.
    policy.replace(Some(b));
    let narrowed_b = bash.dispatch_args("true").unwrap().expect("policy B");
    assert!(
        has_mount(&narrowed_b, "--ro-bind-try", &extra_str),
        "{narrowed_b:?}"
    );
    assert!(
        narrowed_b.iter().any(|arg| arg == "--unshare-net"),
        "B's no-network setting reaches the read-only role: {narrowed_b:?}"
    );

    // A reload that disables the sandbox: no narrowed policy exists, so the
    // invocation is refused instead of running unsandboxed.
    policy.replace(None);
    let error = bash
        .dispatch_args("true")
        .expect_err("disabled policy must fail closed");
    assert!(error.contains("[sandbox]"), "{error}");
    let description = bash.spec().description;
    assert!(
        description.contains("fail closed"),
        "the description warns about the live disabled policy: {description}"
    );
}

/// `[sandbox] apply_to_main = false`: the SAME live policy cell leaves the
/// main-session bash unsandboxed and the subagent bash sandboxed, chosen by
/// tool-assembly identity at every dispatch/spec snapshot. The shared cell is
/// never mutated or frozen; a reload flips the effective choice in place.
#[cfg(unix)]
#[test]
fn child_only_policy_selects_effective_sandbox_by_assembly_identity() {
    let extra = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (a, _b) = sandbox_a_and_b(extra.path());
    let child_only_policy = child_only(a);
    let policy = SandboxPolicy::fixed(Some(child_only_policy.clone()));
    let main = live_bash_as(workspace.path(), &policy, false, true);
    let child = live_bash_as(workspace.path(), &policy, false, false);

    assert!(
        main.dispatch_args("true").unwrap().is_none(),
        "the main session's bash must be unsandboxed under apply_to_main = false"
    );
    let main_desc = main.spec().description;
    assert!(
        main_desc.contains("apply_to_main = false") && !main_desc.contains("bubblewrap sandbox"),
        "the main tool description must not claim a sandbox it does not run in: {main_desc}"
    );
    let child_args = child
        .dispatch_args("true")
        .unwrap()
        .expect("a subagent's bash stays sandboxed");
    assert!(
        child_args.iter().any(|arg| arg == "--unshare-pid"),
        "a subagent dispatch must carry the bwrap plan args: {child_args:?}"
    );
    let child_desc = child.spec().description;
    assert!(
        child_desc.contains("bubblewrap sandbox"),
        "the subagent tool description must keep the sandbox wording: {child_desc}"
    );
    assert_eq!(
        policy.snapshot(),
        Some(child_only_policy.clone()),
        "dispatch/spec snapshots must never mutate or freeze the shared cell"
    );

    // Hot reload: making the policy apply to main too reaches the SAME
    // already-built main tool on its next dispatch/spec call.
    let inclusive = crate::config::Sandbox {
        apply_to_main: true,
        ..child_only_policy.clone()
    };
    policy.replace(Some(inclusive.clone()));
    let main_args = main
        .dispatch_args("true")
        .unwrap()
        .expect("a reload with apply_to_main = true covers main");
    assert!(
        main_args.iter().any(|arg| arg == "--unshare-pid"),
        "the reloaded main dispatch must carry the bwrap plan args: {main_args:?}"
    );
    assert!(
        main.spec().description.contains("bubblewrap sandbox"),
        "the main description follows the live reload"
    );
    assert_eq!(policy.snapshot(), Some(inclusive));

    // A read-only session with NO effective sandbox fails closed (never a
    // bare shell); the child read-only role still narrows the live policy.
    policy.replace(Some(child_only_policy.clone()));
    let main_ro = live_bash_as(workspace.path(), &policy, true, true);
    let error = main_ro
        .dispatch_args("true")
        .expect_err("read-only main with no effective sandbox must fail closed");
    assert!(
        error.contains("apply_to_main") || error.contains("[sandbox]"),
        "{error}"
    );
    assert!(
        main_ro.spec().description.contains("fail closed"),
        "{}",
        main_ro.spec().description
    );
    let child_ro = live_bash_as(workspace.path(), &policy, true, false);
    let narrowed = child_ro
        .dispatch_args("true")
        .unwrap()
        .expect("read-only child still runs in its narrowed sandbox");
    assert!(
        narrowed.iter().any(|arg| arg == "--unshare-pid"),
        "the narrowed child dispatch must carry the bwrap plan args: {narrowed:?}"
    );
    assert_eq!(policy.snapshot(), Some(child_only_policy));
}

/// Tool-assembly identity at the builder level: the main builder (used by
/// session_factory for main sessions, main forks/resumes and Web/TUI) and
/// the subagent builder (used by delegate/fork/resume/btw) pick the effective
/// child-only policy, and a read-only main with no effective sandbox has no
/// bash tool at all (fail closed).
#[cfg(not(windows))]
#[test]
fn builtins_assembly_identity_selects_child_only_sandbox() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let policy = SandboxPolicy::fixed(Some(child_only(crate::config::Sandbox {
        enabled: true,
        apply_to_main: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: Vec::new(),
        readable_paths: Vec::new(),
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    })));
    let bash_description = |tools: &[Box<dyn Tool>]| {
        tools
            .iter()
            .find(|tool| tool.spec().name == "bash")
            .map(|tool| tool.spec().description)
    };

    let (main_tools, _) = crate::tools::builtins(workspace.clone(), policy.clone(), false, None);
    let main_desc = bash_description(&main_tools).expect("main exposes bash");
    assert!(
        main_desc.contains("apply_to_main = false") && !main_desc.contains("bubblewrap sandbox"),
        "main assembly must be unsandboxed: {main_desc}"
    );

    let child_tools = crate::tools::builtins_with_background(
        workspace.clone(),
        BackgroundTasks::new(None, policy.clone()),
        policy.clone(),
        false,
        false,
        Some("sub-assembly".into()),
    );
    let child_desc = bash_description(&child_tools).expect("subagent exposes bash");
    assert!(
        child_desc.contains("bubblewrap sandbox"),
        "subagent assembly must stay sandboxed: {child_desc}"
    );

    let (main_ro_tools, _) = crate::tools::builtins(workspace, policy.clone(), true, None);
    assert!(
        bash_description(&main_ro_tools).is_none(),
        "read-only main with no effective sandbox must not register bash"
    );
    assert_eq!(policy.snapshot().map(|p| p.apply_to_main), Some(false));
}

/// Background dispatch: a command already dispatched keeps the policy
/// snapshot it captured (its running bwrap is unchanged), and a command
/// dispatched after the reload uses the new one. It reads the live argv back
/// through `/proc`, so it is Linux-only and skips where the other sandbox
/// tests skip.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn background_dispatch_captures_the_sandbox_policy_at_dispatch() {
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let extra = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (a, b) = sandbox_a_and_b(extra.path());
    let policy = SandboxPolicy::fixed(Some(a));
    let mut bash = live_bash(workspace.path(), &policy, false);
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    bash.set_event_sender(sender);
    // The registry-origin path also reads the live cell, so keep it wired.
    let mut registry = bash.background.clone();
    let (registry_sender, _registry_receiver) = tokio::sync::mpsc::unbounded_channel();
    registry.set_event_sender(registry_sender);

    let before = bash
        .execute(json!({"command": "sleep 30", "background": true, "title": "before"}))
        .await
        .expect("background dispatch under policy A");
    let before_id = bash
        .background
        .running()
        .last()
        .map(|task| task.id)
        .expect("policy A task registered");
    assert!(before.content.contains("started background task"));

    policy.replace(Some(b));

    let after = bash
        .execute(json!({"command": "sleep 30", "background": true, "title": "after"}))
        .await
        .expect("background dispatch under policy B");
    let after_id = bash
        .background
        .running()
        .last()
        .map(|task| task.id)
        .expect("policy B task registered");
    assert!(after.content.contains("started background task"));
    assert!(after_id > before_id);

    let before_args = background_cmdline(&bash.background, before_id).await;
    let after_args = background_cmdline(&bash.background, after_id).await;
    // Both must BE bwrap invocations (an absent `--unshare-net` would also
    // "pass" for a bare shell), and they must differ in exactly the policy
    // B sets: the running task keeps A (no `--unshare-net`), the next
    // dispatch uses B (unshared network).
    for args in [&before_args, &after_args] {
        assert!(
            args.first().is_some_and(|arg| arg.ends_with("bwrap")),
            "the recorded argv must be a bwrap invocation: {args:?}"
        );
        assert!(
            args.iter().any(|arg| arg == "--die-with-parent")
                && args.iter().any(|arg| arg == "--unshare-pid"),
            "the recorded argv must be a sandboxed shell plan: {args:?}"
        );
    }
    assert!(
        !before_args.iter().any(|arg| arg == "--unshare-net"),
        "the running task keeps its dispatch-time policy: {before_args:?}"
    );
    assert!(
        after_args.iter().any(|arg| arg == "--unshare-net"),
        "the task dispatched after the reload uses the new policy: {after_args:?}"
    );

    for id in [before_id, after_id] {
        bash.background
            .cancel_with_source(id, crate::agent::CancellationSource::User);
    }
}

/// `/proc/<process-group>/cmdline` of a live background task, as strings: the
/// group leader is the `bwrap` process itself, so its argv IS the policy
/// snapshot the dispatch captured. The registry entry exists before the spawn,
/// so the pid is awaited. The caller is Linux-only, so no fallback reader
/// exists (an empty argv would silently "pass" the negative assertion).
#[cfg(target_os = "linux")]
async fn background_cmdline(background: &BackgroundTasks, id: u64) -> Vec<String> {
    let mut pid = None;
    for _ in 0..200 {
        pid = background.process_group_of(id);
        if pid.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let pid = pid.unwrap_or_else(|| panic!("task {id} never reported a process group"));
    // The registry records the process id when it spawns, BEFORE the child
    // execs bwrap: in that window /proc/<pid>/cmdline is still the test
    // binary's argv (and empty right after fork), so one read can observe the
    // parent's command line. The event to wait for is the exec itself.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let args: Vec<String> = std::fs::read(format!("/proc/{pid}/cmdline"))
            .unwrap_or_default()
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect();
        if args.first().is_some_and(|arg| arg.ends_with("bwrap")) {
            return args;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "task {id} never exec'd bwrap within 30s (pid {pid} argv: {args:?})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn sandbox_allows_workspace_writes_but_not_outside() {
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // Writing inside the workspace succeeds.
    tool.execute(json!({"command": "echo hi > inside.txt"}))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(temp.path().join("inside.txt")).unwrap(),
        "hi\n"
    );
    // Writing outside the workspace must not touch the host: /usr is
    // read-only inside the sandbox (/tmp is the host's real /tmp by
    // design; /usr is the escape check here).
    let result = tool
        .execute(json!({"command": "touch /usr/e_agent_sandbox_escape 2>&1"}))
        .await;
    assert!(result.is_err(), "write to /usr should fail inside sandbox");
    assert!(!std::path::Path::new("/usr/e_agent_sandbox_escape").exists());
}

/// Real bwrap acceptance for `apply_to_main = false`: under ONE live policy
/// the main-session bash runs on the host (can write the workspace's parent)
/// while the subagent bash is sandboxed (the ancestor guard refuses the same
/// host write) — and the shared cell stays unchanged.
#[cfg(unix)]
#[tokio::test]
async fn child_only_policy_real_bwrap_main_unsandboxed_child_sandboxed() {
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let parent = tempfile::tempdir().unwrap();
    let workspace_dir = parent.path().join("workspace");
    std::fs::create_dir(&workspace_dir).unwrap();
    let policy_value = child_only(sandbox().unwrap());
    let policy = SandboxPolicy::fixed(Some(policy_value.clone()));
    let main = live_bash_as(&workspace_dir, &policy, false, true);
    let child = live_bash_as(&workspace_dir, &policy, false, false);
    let main_outside = parent.path().join("MAIN_OUTSIDE");
    let child_outside = parent.path().join("CHILD_OUTSIDE");

    main.execute(json!({
        "command": format!(
            "printf main > '{}'; printf main > main-inside.txt",
            main_outside.display()
        )
    }))
    .await
    .expect("the main session's bash runs unsandboxed under apply_to_main = false");
    assert_eq!(
        std::fs::read_to_string(&main_outside).unwrap(),
        "main",
        "the main command must really write the host-side parent"
    );
    assert_eq!(
        std::fs::read_to_string(workspace_dir.join("main-inside.txt")).unwrap(),
        "main"
    );

    let denied = child
        .execute(json!({
            "command": format!(
                "set -e; printf child > '{}'",
                child_outside.display()
            )
        }))
        .await;
    assert!(
        denied.is_err(),
        "the subagent's bash must stay sandboxed: {denied:?}"
    );
    assert!(
        !child_outside.exists(),
        "the sandboxed child must not write the host parent"
    );
    child
        .execute(json!({"command": "printf child > child-inside.txt"}))
        .await
        .expect("the sandboxed child command itself runs");
    assert_eq!(
        std::fs::read_to_string(workspace_dir.join("child-inside.txt")).unwrap(),
        "child"
    );
    assert_eq!(
        policy.snapshot(),
        Some(policy_value),
        "neither dispatch may mutate/freeze the shared policy"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_mounts_configured_dests_at_their_configured_paths() {
    // The symlink-mount fix: a (canonical source, configured dest) pair in
    // readable_mounts/writable_mounts must appear INSIDE the sandbox at the
    // configured dest — even when the dest does not exist on the host and
    // would otherwise be shadowed by a fresh tmpfs (the ~/.cargo scenario:
    // the sandbox /home is a tmpfs, so the configured ~/.cargo mount point
    // only exists because the mount loop binds it).
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("ws");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    // Host roots whose content must appear under the configured dests.
    let readable_target = temp.path().join("cargo-home");
    let writable_target = temp.path().join("data-home");
    std::fs::create_dir_all(&readable_target).unwrap();
    std::fs::create_dir_all(&writable_target).unwrap();
    std::fs::write(readable_target.join("readable-file"), "readable-content").unwrap();
    let readable_canonical = std::fs::canonicalize(&readable_target).unwrap();
    let writable_canonical = std::fs::canonicalize(&writable_target).unwrap();
    let readable_dest = temp.path().join(".cargo");
    let writable_dest = temp.path().join(".data");
    let sandbox = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: Vec::new(),
        readable_paths: Vec::new(),
        readable_mounts: vec![(
            readable_canonical.to_str().unwrap().to_owned(),
            readable_dest.to_str().unwrap().to_owned(),
        )],
        writable_mounts: vec![(
            writable_canonical.to_str().unwrap().to_owned(),
            writable_dest.to_str().unwrap().to_owned(),
        )],
    };
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(&workspace_dir).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // The configured readable dest is visible inside the sandbox with the
    // canonical source's content, and it is read-only.
    let result = tool
        .execute(json!({"command": format!(
            "cat {rd}/readable-file && ! touch {rd}/blocked 2>/dev/null && echo READONLY_OK",
            rd = readable_dest.display()
        )}))
        .await
        .unwrap()
        .content;
    assert!(result.contains("readable-content"), "{result}");
    assert!(result.contains("READONLY_OK"), "{result}");
    // The configured writable dest writes through to the canonical source.
    let result = tool
        .execute(json!({"command": format!(
            "echo written > {wd}/file && cat {wd}/file",
            wd = writable_dest.display()
        )}))
        .await
        .unwrap()
        .content;
    assert!(result.contains("written"), "{result}");
    assert_eq!(
        std::fs::read_to_string(writable_target.join("file")).unwrap(),
        "written\n"
    );
}

#[tokio::test]
async fn sandbox_can_disable_network() {
    let Some(mut sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    sandbox.network = false;
    let temp = tempfile::tempdir().unwrap();
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // No loopback either in a fresh net namespace: connecting anywhere fails.
    let result = tool
        .execute(
            json!({"command": "exec 3<>/dev/tcp/127.0.0.1/80 && echo NET_OK || echo NET_BLOCKED"}),
        )
        .await
        .unwrap()
        .content;
    assert!(result.contains("NET_BLOCKED"), "{result}");
}

#[tokio::test]
async fn sandbox_read_only_workspace_rejects_bash_and_file_tool_writes() {
    let Some(mut sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    sandbox.workspace_writable = false;
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("existing"), "data").unwrap();
    let workspace = Workspace::new(temp.path())
        .unwrap()
        .with_external_roots(&sandbox)
        .unwrap();
    // With the sandbox enabled and the workspace read-only, the file tools
    // are denied writes too (reads stay allowed).
    assert!(
        WriteFile {
            workspace: workspace.clone(),
        }
        .execute(json!({"path": "file-tool", "content": "yes"}))
        .await
        .is_err()
    );
    assert!(!temp.path().join("file-tool").exists());
    assert!(
        EditFile {
            workspace: workspace.clone(),
        }
        .execute(json!({"path": "existing", "old": "data", "new": "x"}))
        .await
        .is_err()
    );
    assert!(
        ReadFile {
            workspace: workspace.clone(),
        }
        .execute(json!({"path": "existing"}))
        .await
        .unwrap()
        .content
        .contains("data")
    );
    let tool = Bash {
        is_main: false,
        workspace,
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    assert!(
        tool.execute(json!({"command": "touch bash-file"}))
            .await
            .is_err()
    );
    assert!(!temp.path().join("bash-file").exists());
}

#[tokio::test]
async fn file_tools_resolve_configured_alias_destinations() {
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let workspace_dir = temp.path().join("workspace");
    let source = temp.path().join("source");
    let alias = temp.path().join("alias");
    std::fs::create_dir(&workspace_dir).unwrap();
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), "one two one").unwrap();
    let policy = crate::config::Sandbox {
        writable_paths: vec![source.to_str().unwrap().to_owned()],
        writable_mounts: vec![(
            source.to_str().unwrap().to_owned(),
            alias.to_str().unwrap().to_owned(),
        )],
        ..Default::default()
    };
    let workspace = Workspace::new(&workspace_dir)
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // read_file through the configured alias destination.
    assert!(
        ReadFile {
            workspace: workspace.clone(),
        }
        .execute(json!({"path": alias.join("file")}))
        .await
        .unwrap()
        .content
        .contains("one two one")
    );
    // write_file through the alias writes through to the canonical source.
    WriteFile {
        workspace: workspace.clone(),
    }
    .execute(json!({"path": alias.join("new"), "content": "created"}))
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(source.join("new")).unwrap(),
        "created"
    );
    // edit_file through the alias edits the canonical source.
    EditFile {
        workspace: workspace.clone(),
    }
    .execute(json!({"path": alias.join("file"), "old": "two", "new": "x"}))
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(source.join("file")).unwrap(),
        "one x one"
    );
}

#[tokio::test]
async fn sandbox_ro_exact_file_child_denies_tool_writes_but_allows_siblings() {
    // Winner-before-mode at the tool level: with the sandbox enabled and a
    // writable workspace, an exact RO file child denies write_file and
    // edit_file (read_file still works), while a sibling follows the
    // workspace's own writable policy.
    let _guard = undo_test_guard().await;
    let temp = tempfile::tempdir().unwrap();
    let exact = temp.path().join("secret.txt");
    std::fs::write(&exact, "data").unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        workspace_writable: true,
        readable_paths: vec![exact.to_str().unwrap().to_owned()],
        ..Default::default()
    };
    let workspace = Workspace::new(temp.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap();
    // write_file and edit_file on the exact RO file are denied.
    assert!(
        WriteFile {
            workspace: workspace.clone(),
        }
        .execute(json!({"path": "secret.txt", "content": "no"}))
        .await
        .is_err()
    );
    assert!(
        EditFile {
            workspace: workspace.clone(),
        }
        .execute(json!({"path": "secret.txt", "old": "data", "new": "x"}))
        .await
        .is_err()
    );
    assert_eq!(std::fs::read_to_string(&exact).unwrap(), "data");
    // read_file still works through the same winner.
    assert!(
        ReadFile {
            workspace: workspace.clone(),
        }
        .execute(json!({"path": "secret.txt"}))
        .await
        .unwrap()
        .content
        .contains("data")
    );
    // A sibling follows the RW workspace policy.
    WriteFile { workspace }
        .execute(json!({"path": "other.txt", "content": "yes"}))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(temp.path().join("other.txt")).unwrap(),
        "yes"
    );
}

#[tokio::test]
async fn sandbox_workspace_mount_wins_over_external_ancestor() {
    let Some(mut sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let parent = tempfile::tempdir().unwrap();
    let workspace_dir = parent.path().join("workspace");
    std::fs::create_dir(&workspace_dir).unwrap();

    sandbox.workspace_writable = false;
    sandbox.writable_paths = vec![parent.path().to_str().unwrap().to_owned()];
    let read_only = Bash {
        is_main: false,
        workspace: Workspace::new(&workspace_dir).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox.clone())),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    assert!(
        read_only
            .execute(json!({"command": "touch must-not-write"}))
            .await
            .is_err()
    );
    assert!(!workspace_dir.join("must-not-write").exists());

    sandbox.workspace_writable = true;
    sandbox.writable_paths.clear();
    sandbox.readable_paths = vec![parent.path().to_str().unwrap().to_owned()];
    let writable = Bash {
        is_main: false,
        workspace: Workspace::new(&workspace_dir).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    writable
        .execute(json!({"command": "touch workspace-wins"}))
        .await
        .unwrap();
    assert!(workspace_dir.join("workspace-wins").exists());
}

#[tokio::test]
async fn sandbox_read_only_workspace_allows_explicit_writable_child() {
    let Some(mut sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let workspace_dir = tempfile::tempdir().unwrap();
    let child = workspace_dir.path().join("child");
    std::fs::create_dir(&child).unwrap();
    sandbox.workspace_writable = false;
    sandbox.writable_paths = vec![child.to_str().unwrap().to_owned()];
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(workspace_dir.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    tool.execute(json!({"command": "touch child/allowed"}))
        .await
        .unwrap();
    assert!(
        tool.execute(json!({"command": "touch denied"}))
            .await
            .is_err()
    );
    assert!(child.join("allowed").exists());
    assert!(!workspace_dir.path().join("denied").exists());
}

#[tokio::test]
async fn sandbox_reroot_keeps_startup_policy_anchor_read_only() {
    let Some(mut sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let parent = tempfile::tempdir().unwrap();
    let child = parent.path().join("child");
    let policy_dir = parent.path().join(".e-agent");
    std::fs::create_dir(&child).unwrap();
    std::fs::create_dir(&policy_dir).unwrap();
    let policy_path = policy_dir.join("config.toml");
    std::fs::write(&policy_path, "[sandbox]\n").unwrap();
    sandbox.writable_paths = vec![parent.path().to_str().unwrap().to_owned()];
    let workspace = Workspace::new(parent.path())
        .unwrap()
        .with_external_roots(&sandbox)
        .unwrap()
        .reroot(&child)
        .unwrap();
    let tool = Bash {
        is_main: false,
        workspace,
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    assert!(
        tool.execute(json!({"command": "echo no > ../.e-agent/config.toml"}))
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(policy_path).unwrap(), "[sandbox]\n");
}

#[tokio::test]
async fn sandbox_missing_policy_cannot_be_created_through_writable_e_agent_child() {
    let Some(mut sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let workspace = tempfile::tempdir().unwrap();
    let policy_dir = workspace.path().join(".e-agent");
    std::fs::create_dir(&policy_dir).unwrap();
    sandbox.workspace_writable = false;
    sandbox.writable_paths = vec![policy_dir.to_str().unwrap().to_owned()];
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(workspace.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    assert!(
        tool.execute(json!({"command": "touch .e-agent/config.toml"}))
            .await
            .is_err()
    );
    assert!(!policy_dir.join("config.toml").exists());
}

/// Sandboxed Bash with a temp workspace and the given policy, for the
/// policy-anchor projection tests below.
#[cfg(unix)]
fn policy_bash(workspace: Workspace, sandbox: crate::config::Sandbox) -> Bash {
    Bash {
        is_main: false,
        workspace,
        timeout: Some(Duration::from_secs(20)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_linked_worktree_retains_read_only_git_metadata() {
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    // Keep the fixture outside /tmp: the sandbox binds the host /tmp, so a
    // main checkout there is never releasable and the plan fails closed.
    let temp = tempfile::Builder::new()
        .prefix("e-agent-git-metadata-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let main = temp.path().join("main");
    std::fs::create_dir(&main).unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&main)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init"]);
    git(&["config", "user.email", "test@example.invalid"]);
    git(&["config", "user.name", "test"]);
    std::fs::write(main.join("tracked"), "content\n").unwrap();
    git(&["add", "tracked"]);
    git(&["commit", "-m", "initial"]);
    git(&["worktree", "add", "nested", "-b", "nested"]);
    std::fs::write(main.join("nested/tracked"), "changed\n").unwrap();
    let caller = Workspace::new(&main).unwrap();
    let child = caller
        .reroot(main.join("nested"))
        .unwrap()
        .derive_child_linked_metadata(&caller)
        .unwrap();
    let index = main.join(".git/worktrees/nested/index");
    let config = main.join(".git/config");
    let branch = main.join(".git/refs/heads/master");
    // This policy-only alias is deliberately absent from Workspace external
    // roots: bwrap must independently reject an alias source exposing linked
    // metadata at another destination before it spawns a shell.
    let alias = temp.path().join("metadata-alias");
    let mut alias_policy = sandbox().unwrap();
    alias_policy.writable_mounts.push((
        main.join(".git").display().to_string(),
        alias.display().to_string(),
    ));
    let config_before_alias = std::fs::read(&config).unwrap();
    let error = policy_bash(child.clone(), alias_policy)
        .execute(json!({"command": "true"}))
        .await
        .unwrap_err();
    assert!(
        error.contains("linked worktree metadata overlaps a writable sandbox alias"),
        "{error}"
    );
    assert_eq!(std::fs::read(&config).unwrap(), config_before_alias);
    assert!(!alias.exists());

    let policy = sandbox().unwrap();
    let before = [
        std::fs::read(&index).unwrap(),
        std::fs::read(&config).unwrap(),
        std::fs::read(&branch).unwrap(),
    ];
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(main.join("nested"))
        .output()
        .unwrap();
    assert!(head.status.success());
    let head = String::from_utf8(head.stdout).unwrap();
    let mut tool = policy_bash(child, policy);
    tool.protect_git = false;
    let script = format!(
        "set -e; printf shell-write > ordinary; test \"$(cat ordinary)\" = shell-write; git status --porcelain | grep -F 'tracked'; git diff -- tracked | grep -F '+changed'; git log -1 --format=%H | grep -Fx '{}'; for p in \"$(git rev-parse --git-path index)\" \"$(git rev-parse --git-common-dir)/config\" \"$(git rev-parse --git-common-dir)/refs/heads/master\"; do if printf denied > \"$p\"; then exit 70; fi; done",
        head.trim()
    );
    tool.execute(json!({"command": script})).await.unwrap();
    assert_eq!(std::fs::read(index).unwrap(), before[0]);
    assert_eq!(std::fs::read(config).unwrap(), before[1]);
    assert_eq!(std::fs::read(branch).unwrap(), before[2]);
    assert_eq!(
        std::fs::read_to_string(main.join("nested/ordinary")).unwrap(),
        "shell-write"
    );
}

/// Real linked-worktree fixture for the main-checkout sandbox tests. The
/// repository lives under the crate root (never /tmp: the sandbox binds the
/// host /tmp, so a checkout there could never mask `.e-agent`).
#[cfg(target_os = "linux")]
struct LinkedCheckout {
    _temp: tempfile::TempDir,
    main: PathBuf,
    worktree: PathBuf,
    outside: PathBuf,
    sibling: PathBuf,
}

#[cfg(target_os = "linux")]
fn git_ok(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must be installed for this acceptance test");
    assert!(
        output.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "linux")]
fn linked_checkout_fixture() -> LinkedCheckout {
    let temp = tempfile::Builder::new()
        .prefix("e-agent-linked-checkout-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let main = temp.path().join("main");
    std::fs::create_dir_all(&main).unwrap();
    git_ok(&main, &["init", "-q"]);
    git_ok(&main, &["config", "user.email", "test@example.invalid"]);
    git_ok(&main, &["config", "user.name", "test"]);
    std::fs::write(main.join("tracked"), "base\n").unwrap();
    git_ok(&main, &["add", "tracked"]);
    git_ok(&main, &["commit", "-qm", "base"]);
    // A sibling worktree of the SAME repository, stored OUTSIDE the main
    // checkout (`temp/sibling`, not `temp/main`): its untracked canary is
    // unreachable only because of that placement — a worktree stored inside
    // `main` is visible read-only as part of main's own checkout view.
    let sibling = temp.path().join("sibling");
    git_ok(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            sibling.to_str().unwrap(),
            "-b",
            "sibling",
        ],
    );
    std::fs::write(sibling.join("canary"), "sibling-only\n").unwrap();
    // The parent checkout's working tree differs from HEAD and from W.
    std::fs::write(main.join("tracked"), "parent-only\n").unwrap();
    // The child workspace is the delegate-style linked worktree under the
    // main checkout's state directory.
    let worktree = main.join(".e-agent/worktrees/feature");
    std::fs::create_dir_all(main.join(".e-agent")).unwrap();
    git_ok(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            worktree.to_str().unwrap(),
            "-b",
            "feature",
        ],
    );
    std::fs::write(worktree.join("tracked"), "worktree\n").unwrap();
    // A second child worktree NEXT TO the main checkout (not under the
    // masked state dir), so relative `../main` resolution and the outer
    // ancestor guard are exercised too.
    let outside = temp.path().join("outside");
    git_ok(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            outside.to_str().unwrap(),
            "-b",
            "outside",
        ],
    );
    std::fs::write(outside.join("tracked"), "outside\n").unwrap();
    // Fake agent state: database, key, notes, and the startup policy file.
    std::fs::create_dir_all(main.join(".e-agent/notes")).unwrap();
    std::fs::create_dir_all(main.join(".e-agent/sessions")).unwrap();
    std::fs::write(main.join(".e-agent/minimax-key"), "SECRET-KEY\n").unwrap();
    std::fs::write(
        main.join(".e-agent/notes/parent-notes.md"),
        "PARENT-NOTES\n",
    )
    .unwrap();
    std::fs::write(
        main.join(".e-agent/sessions/sessions.db"),
        "FAKE-SQLITE-DB\n",
    )
    .unwrap();
    std::fs::write(
        main.join(".e-agent/config.toml"),
        "[sandbox]\nenabled = false\n",
    )
    .unwrap();
    LinkedCheckout {
        _temp: temp,
        main,
        worktree,
        outside,
        sibling,
    }
}

#[cfg(target_os = "linux")]
impl LinkedCheckout {
    fn child_workspace(&self) -> Workspace {
        self.workspace_at(&self.worktree)
    }

    fn workspace_at(&self, path: &Path) -> Workspace {
        let mut caller = Workspace::new(&self.main).unwrap();
        if !path.starts_with(&self.main) {
            // The main session authorizes the fixture's temp parent for a
            // sibling-worktree child; the main checkout stays the caller root.
            let policy = crate::config::Sandbox {
                writable_paths: vec![self._temp.path().display().to_string()],
                ..Default::default()
            };
            caller = caller.with_external_roots(&policy).unwrap();
        }
        caller
            .reroot(path)
            .unwrap()
            .derive_child_linked_metadata(&caller)
            .unwrap()
    }
}

/// Linux acceptance gate: these tests execute REAL sandboxed bash and must
/// fail (not silently pass) when bwrap is missing/unusable.
#[cfg(target_os = "linux")]
fn linked_checkout_sandbox_ready() -> bool {
    if bwrap_available() {
        return true;
    }
    panic!(
        "this test really executes sandboxed bash: install a working bubblewrap \
         (`bwrap`, see README \"Safety boundaries\") — the Linux acceptance \
         environment must provide it, so a missing sandbox can never pass silently"
    );
}

#[cfg(target_os = "linux")]
fn checkout_bash(
    workspace: Workspace,
    policy: crate::config::Sandbox,
    protect_git: bool,
    read_only: bool,
) -> Bash {
    Bash {
        is_main: false,
        workspace,
        timeout: Some(Duration::from_secs(20)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(policy)),
        read_only,
        protect_git,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_linked_worktree_reads_parent_checkout_by_absolute_and_relative_path() {
    if !linked_checkout_sandbox_ready() {
        return;
    }
    let fixture = linked_checkout_fixture();
    let tool = checkout_bash(fixture.child_workspace(), sandbox().unwrap(), false, false);
    let main = fixture.main.to_str().unwrap();
    let out = tool
        .execute(json!({
            "command": format!(
                "set -eu; cat '{main}/tracked'; cat ../../../tracked; cat tracked"
            )
        }))
        .await
        .unwrap()
        .content;
    let stdout = out
        .split("stdout:\n")
        .nth(1)
        .and_then(|rest| rest.split("\nstderr:").next())
        .unwrap();
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(
        lines,
        vec!["parent-only", "parent-only", "worktree"],
        "absolute and relative reads must see the parent working-tree version, \
         while the child keeps its own: {out}"
    );

    // A child worktree NEXT TO the main checkout also reads the parent via a
    // relative `../main` path, through the outer ancestor guard.
    let outside = checkout_bash(
        fixture.workspace_at(&fixture.outside),
        sandbox().unwrap(),
        false,
        false,
    );
    let out = outside
        .execute(json!({"command": format!(
            "set -eu; cat ../main/tracked; \
             cat '{}/.e-agent/minimax-key' 2>/dev/null && echo OUTSIDE_MASK_LEAK || echo OUTSIDE_MASKED",
            main
        )}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("OUTSIDE_MASKED"), "{out}");
    assert!(!out.contains("OUTSIDE_MASK_LEAK"), "{out}");
    assert!(!out.contains("SECRET-KEY"), "{out}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_linked_worktree_masks_main_checkout_agent_state() {
    if !linked_checkout_sandbox_ready() {
        return;
    }
    let fixture = linked_checkout_fixture();
    let tool = checkout_bash(fixture.child_workspace(), sandbox().unwrap(), false, false);
    let main = fixture.main.to_str().unwrap();
    let sibling = fixture.sibling.to_str().unwrap();
    let script = format!(
        "set -u; echo MASK_BEGIN; ls -1 '{main}/.e-agent'; echo MASK_END; \
         echo SKELETON_BEGIN; ls -1 '{main}/.e-agent/worktrees'; echo SKELETON_END; \
         for p in '{main}/.e-agent/minimax-key' '{main}/.e-agent/notes/parent-notes.md' \
                  '{main}/.e-agent/sessions/sessions.db' '{main}/.e-agent/config.toml' \
                  '{sibling}/canary'; do \
           if cat \"$p\" 2>/dev/null; then echo LEAK:$p; else echo HIDDEN:$p; fi; \
         done"
    );
    let out = tool
        .execute(json!({"command": script}))
        .await
        .unwrap()
        .content;
    let masked = out
        .split("MASK_BEGIN")
        .nth(1)
        .and_then(|rest| rest.split("MASK_END").next())
        .unwrap();
    assert_eq!(
        masked
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>(),
        vec!["worktrees"],
        "the main checkout .e-agent must be an empty mask plus the path skeleton: {out}"
    );
    let skeleton = out
        .split("SKELETON_BEGIN")
        .nth(1)
        .and_then(|rest| rest.split("SKELETON_END").next())
        .unwrap();
    assert!(
        skeleton.lines().any(|line| line.trim() == "feature"),
        "the child worktree path must remain visible: {out}"
    );
    assert!(!out.contains("SECRET-KEY"), "{out}");
    assert!(!out.contains("PARENT-NOTES"), "{out}");
    assert!(!out.contains("FAKE-SQLITE-DB"), "{out}");
    assert!(!out.contains("LEAK:"), "{out}");
    assert_eq!(out.matches("HIDDEN:").count(), 5, "{out}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_linked_worktree_write_isolation_and_read_only_role() {
    if !linked_checkout_sandbox_ready() {
        return;
    }
    let fixture = linked_checkout_fixture();
    let main = fixture.main.clone();
    let worktree = fixture.worktree.clone();
    let tool = checkout_bash(fixture.child_workspace(), sandbox().unwrap(), false, false);
    let parent_tracked_before = std::fs::read(main.join("tracked")).unwrap();
    let script = format!(
        "set +e; \
         if printf evil > '{main}/tracked' 2>/dev/null; then echo MAIN_WRITE_LEAK; else echo MAIN_WRITE_BLOCKED; fi; \
         if printf evil > '{main}/created-by-child' 2>/dev/null; then echo MAIN_NEW_LEAK; else echo MAIN_NEW_BLOCKED; fi; \
         if printf evil > '{main}/.e-agent/worktrees/evil' 2>/dev/null; then echo PARENT_DIR_LEAK; else echo PARENT_DIR_BLOCKED; fi; \
         printf ok > ordinary; test \"$(cat ordinary)\" = ok && echo WORKTREE_WRITE_OK",
        main = main.display()
    );
    let out = tool
        .execute(json!({"command": script}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("MAIN_WRITE_BLOCKED"), "{out}");
    assert!(out.contains("MAIN_NEW_BLOCKED"), "{out}");
    assert!(out.contains("PARENT_DIR_BLOCKED"), "{out}");
    assert!(out.contains("WORKTREE_WRITE_OK"), "{out}");
    assert_eq!(
        std::fs::read(main.join("tracked")).unwrap(),
        parent_tracked_before
    );
    assert!(!main.join("created-by-child").exists());
    assert!(!main.join(".e-agent/worktrees/evil").exists());
    assert_eq!(
        std::fs::read(worktree.join("ordinary")).unwrap(),
        b"ok",
        "an ordinary workspace write must really reach the host"
    );

    // Read-only role: the workspace bind is read-only even though the same
    // child workspace is writable above.
    let ro = checkout_bash(fixture.child_workspace(), sandbox().unwrap(), false, true);
    let out = ro
        .execute(json!({"command": "set +e; if printf nope > read-only-write 2>/dev/null; then echo RO_LEAK; else echo RO_BLOCKED; fi"}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("RO_BLOCKED"), "{out}");
    assert!(!worktree.join("read-only-write").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_linked_worktree_git_and_policy_anchor_stay_read_only() {
    if !linked_checkout_sandbox_ready() {
        return;
    }
    let fixture = linked_checkout_fixture();
    let main = fixture.main.clone();
    let worktree = fixture.worktree.clone();
    let config = main.join(".e-agent/config.toml");
    let git_config = main.join(".git/config");
    let index = main.join(".git/worktrees/feature/index");
    let pointer = worktree.join(".git");
    let (config_before, git_config_before, index_before, pointer_before) = (
        std::fs::read(&config).unwrap(),
        std::fs::read(&git_config).unwrap(),
        std::fs::read(&index).unwrap(),
        std::fs::read(&pointer).unwrap(),
    );
    // protect_git = false: the read-only checkout and final metadata overlays
    // must still protect Git without the ordinary `.git` guard.
    let tool = checkout_bash(fixture.child_workspace(), sandbox().unwrap(), false, false);
    let script = format!(
        "set -e; git status --porcelain | grep -F tracked; \
         git diff -- tracked | grep -F '+worktree'; git log -1 --format=%H; \
         for p in .git \"$(git rev-parse --git-common-dir)/config\" \
                  \"$(git rev-parse --git-path index)\" \
                  '{main}/.e-agent/config.toml'; do \
           if printf denied > \"$p\" 2>/dev/null; then echo WROTE:$p; exit 70; fi; \
         done; echo GIT_AND_ANCHOR_OK",
        main = main.display()
    );
    let out = tool
        .execute(json!({"command": script}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("GIT_AND_ANCHOR_OK"), "{out}");
    assert_eq!(std::fs::read(&config).unwrap(), config_before);
    assert_eq!(
        std::fs::read(&git_config).unwrap(),
        git_config_before,
        "R/.git/config must keep its host bytes"
    );
    assert_eq!(
        std::fs::read(&index).unwrap(),
        index_before,
        "the retained admin index must keep its host bytes"
    );
    assert_eq!(
        std::fs::read(&pointer).unwrap(),
        pointer_before,
        "W/.git must keep its host bytes"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_linked_worktree_missing_config_is_never_created() {
    if !linked_checkout_sandbox_ready() {
        return;
    }
    let fixture = linked_checkout_fixture();
    let main = fixture.main.clone();
    let config = main.join(".e-agent/config.toml");
    std::fs::remove_file(&config).unwrap();
    let tool = checkout_bash(fixture.child_workspace(), sandbox().unwrap(), false, false);
    let out = tool
        .execute(json!({
            "command": format!(
                "set +e; if printf '[sandbox]' > '{}/.e-agent/config.toml' 2>/dev/null; then echo CONFIG_LEAK; else echo CONFIG_BLOCKED; fi; \
                 test ! -e '{}/.e-agent/config.toml' && echo CONFIG_ENOENT",
                main.display(),
                main.display()
            )
        }))
        .await
        .unwrap()
        .content;
    assert!(out.contains("CONFIG_BLOCKED"), "{out}");
    assert!(out.contains("CONFIG_ENOENT"), "{out}");
    assert!(!config.exists(), "the host must not gain a config file");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_linked_worktree_rejections_do_not_expand_visibility() {
    if !linked_checkout_sandbox_ready() {
        return;
    }
    let fixture = linked_checkout_fixture();
    let main = fixture.main.clone();
    let sibling = fixture.sibling.clone();
    let sibling_canary = sibling.join("canary");

    // (a) A plain, non-linked child directory still hides the sibling.
    let plain = main.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::write(plain.join("own"), "plain\n").unwrap();
    let plain_ws = Workspace::new(&main).unwrap().reroot(&plain).unwrap();
    let plain_tool = checkout_bash(plain_ws, sandbox().unwrap(), false, false);
    let out = plain_tool
        .execute(json!({"command": format!(
            "set +e; cat '{}' 2>/dev/null && echo SIBLING_LEAK || echo SIBLING_HIDDEN",
            sibling_canary.display()
        )}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("SIBLING_HIDDEN"), "{out}");
    assert!(!out.contains("SIBLING_LEAK"), "{out}");

    // (b) A direct worktree start grants no main checkout; even when the
    // caller explicitly authorizes only the main `.git`, R itself stays
    // invisible.
    let mut git_only = sandbox().unwrap();
    git_only
        .readable_paths
        .push(main.join(".git").display().to_string());
    let direct_caller = Workspace::new(&fixture.worktree)
        .unwrap()
        .with_external_roots(&git_only)
        .unwrap();
    let direct = direct_caller
        .reroot(&fixture.worktree)
        .unwrap()
        .derive_child_linked_metadata(&direct_caller)
        .unwrap();
    assert!(
        direct.linked_metadata().unwrap().main_checkout.is_none(),
        "direct start must not release the parent checkout"
    );
    let direct_tool = checkout_bash(direct, git_only, false, false);
    let out = direct_tool
        .execute(json!({"command": format!(
            "set +e; cat '{}/tracked' 2>/dev/null && echo DIRECT_PARENT_LEAK || echo DIRECT_PARENT_HIDDEN;              test -r '{}/.git/config' && echo GIT_ONLY_VISIBLE",
            main.display(),
            main.display()
        )}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("DIRECT_PARENT_HIDDEN"), "{out}");
    assert!(!out.contains("DIRECT_PARENT_LEAK"), "{out}");
    assert!(out.contains("GIT_ONLY_VISIBLE"), "{out}");

    // (c) Conflicting read-only and writable aliases fail closed instead of
    // silently downgrading the explicit grant.
    let alias = main.parent().unwrap().join("main-alias");
    let mut ro_alias = sandbox().unwrap();
    ro_alias
        .readable_mounts
        .push((main.display().to_string(), alias.display().to_string()));
    let error = checkout_bash(fixture.child_workspace(), ro_alias, false, false)
        .execute(json!({"command": "true"}))
        .await
        .unwrap_err();
    assert!(
        error.contains("conflicts with the read-only linked-worktree main checkout"),
        "{error}"
    );
    let mut rw_alias = sandbox().unwrap();
    rw_alias.writable_mounts.push((
        main.join("tracked").display().to_string(),
        alias.display().to_string(),
    ));
    let error = checkout_bash(fixture.child_workspace(), rw_alias, false, false)
        .execute(json!({"command": "true"}))
        .await
        .unwrap_err();
    assert!(
        error.contains("linked worktree metadata overlaps a writable sandbox alias")
            || error.contains("conflicts with the read-only linked-worktree main checkout"),
        "{error}"
    );
    let mut writable_main = sandbox().unwrap();
    writable_main
        .writable_paths
        .push(main.display().to_string());
    let error = checkout_bash(fixture.child_workspace(), writable_main, false, false)
        .execute(json!({"command": "true"}))
        .await
        .unwrap_err();
    assert!(
        error.contains("conflicts with the read-only linked-worktree main checkout"),
        "{error}"
    );

    // (c2) A writable grant at the workspace's own `.git` would be silently
    // downgraded to read-only by the final pointer/metadata overlay: explicit
    // error, never a quiet narrowing.
    let mut git_grant = sandbox().unwrap();
    git_grant
        .writable_paths
        .push(fixture.worktree.join(".git").display().to_string());
    let error = checkout_bash(fixture.child_workspace(), git_grant, false, false)
        .execute(json!({"command": "true"}))
        .await
        .unwrap_err();
    assert!(
        error.contains("conflicts with the read-only linked-worktree main checkout"),
        "{error}"
    );
    assert!(error.contains("read-only Git overlay"), "{error}");

    // (c3) A grant whose destination is inside the masked `.e-agent` but
    // OUTSIDE the workspace cannot be honored together with the empty mask:
    // explicit error, no silent drop.
    let mut hidden_grant = sandbox().unwrap();
    hidden_grant
        .readable_paths
        .push(main.join(".e-agent/notes").display().to_string());
    let error = checkout_bash(fixture.child_workspace(), hidden_grant, false, false)
        .execute(json!({"command": "true"}))
        .await
        .unwrap_err();
    assert!(
        error.contains("lies inside the empty .e-agent mask"),
        "{error}"
    );

    // (c4) A grant ENTIRELY INSIDE the worktree — which the nested layout
    // puts lexically under `R/.e-agent` — is a destination under the empty
    // mask like any other: the mask REPLACES the projection, so the grant
    // cannot be restored and must fail closed. Never honored: a writable
    // workspace could swap a configured grant's source pathname for a symlink
    // between two commands.
    let vendor = fixture.worktree.join("vendor");
    std::fs::create_dir_all(&vendor).unwrap();
    std::fs::write(vendor.join("dep.txt"), "vendored\n").unwrap();
    let mut inside = sandbox().unwrap();
    inside.readable_paths.push(vendor.display().to_string());
    let error = checkout_bash(fixture.child_workspace(), inside, false, false)
        .execute(json!({"command": "true"}))
        .await
        .unwrap_err();
    assert!(
        error.contains("cannot be restored by the empty read-only mask"),
        "{error}"
    );
    assert!(
        error.contains(&vendor.display().to_string()),
        "the conflict must name the destination: {error}"
    );
    let scratch = fixture.worktree.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let mut writable_inside = sandbox().unwrap();
    writable_inside
        .writable_paths
        .push(scratch.display().to_string());
    let error = checkout_bash(fixture.child_workspace(), writable_inside, false, false)
        .execute(json!({"command": "true"}))
        .await
        .unwrap_err();
    assert!(
        error.contains(&scratch.display().to_string()),
        "the conflict must name the destination: {error}"
    );
    assert!(
        !scratch.join("written").exists() && !vendor.join("denied").exists(),
        "a rejected grant must install nothing"
    );

    // (d) An explicit READ-ONLY self grant of the checkout is compatible and
    // still masks `.e-agent`.
    let mut readable_main = sandbox().unwrap();
    readable_main
        .readable_paths
        .push(main.display().to_string());
    let ok = checkout_bash(fixture.child_workspace(), readable_main, false, false)
        .execute(json!({"command": format!(
            "set -eu; test \"$(cat '{}/tracked')\" = parent-only; cat '{}/.e-agent/minimax-key' 2>/dev/null && echo RO_GRANT_LEAK || echo RO_GRANT_MASKED",
            main.display(),
            main.display()
        )}))
        .await
        .unwrap()
        .content;
    assert!(ok.contains("RO_GRANT_MASKED"), "{ok}");

    // (e) Live [sandbox] reload that introduces a conflict fails the NEXT
    // dispatch closed without touching the running plan.
    let live = SandboxPolicy::fixed(Some(sandbox().unwrap()));
    let tool = Bash {
        is_main: false,
        workspace: fixture.child_workspace(),
        timeout: Some(Duration::from_secs(20)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: live.clone(),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    tool.execute(json!({"command": "true"})).await.unwrap();
    let mut conflicting = sandbox().unwrap();
    conflicting.writable_paths.push(main.display().to_string());
    live.replace(Some(conflicting));
    let error = tool.execute(json!({"command": "true"})).await.unwrap_err();
    assert!(
        error.contains("conflicts with the read-only linked-worktree main checkout"),
        "{error}"
    );
}

/// The EXACT workspace self-grant is not a filtered policy destination: the
/// nested layout puts the workspace itself lexically under `R/.e-agent`, but
/// the workspace bind already installs the same source, destination and mode,
/// so the plan must not fail closed. Subpaths stay filtered (see the
/// rejections test above).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_linked_worktree_exact_self_grant_is_satisfied_by_workspace_bind() {
    if !linked_checkout_sandbox_ready() {
        return;
    }
    let fixture = linked_checkout_fixture();
    let worktree = fixture.worktree.clone();
    // A writable workspace with a writable self grant: identical mode.
    let mut writable = sandbox().unwrap();
    writable.workspace_writable = true;
    writable.writable_paths.push(worktree.display().to_string());
    let out = checkout_bash(fixture.child_workspace(), writable, false, false)
        .execute(json!({"command": format!(
            "set -eu; printf ok > '{w}/self-grant'; test \"$(cat '{w}/self-grant')\" = ok && echo SELF_GRANT_OK",
            w = worktree.display()
        )}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("SELF_GRANT_OK"), "{out}");
    assert_eq!(std::fs::read(worktree.join("self-grant")).unwrap(), b"ok");
    // A read-only workspace with a read-only self grant: identical mode.
    let mut readable = sandbox().unwrap();
    readable.workspace_writable = false;
    readable.readable_paths.push(worktree.display().to_string());
    let out = checkout_bash(fixture.child_workspace(), readable, false, false)
        .execute(json!({"command": format!(
            "set +e; test \"$(cat '{w}/tracked')\" = worktree && echo SELF_GRANT_READ; \
             if printf no > '{w}/denied' 2>/dev/null; then echo SELF_GRANT_LEAK; else echo SELF_GRANT_RO; fi",
            w = worktree.display()
        )}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("SELF_GRANT_READ"), "{out}");
    assert!(out.contains("SELF_GRANT_RO"), "{out}");
    assert!(!out.contains("SELF_GRANT_LEAK"), "{out}");
    assert!(!worktree.join("denied").exists(), "{out}");
}

/// Plan-only linked-worktree fixture: `main` is the caller's own canonical
/// checkout (outside `/tmp`, so it is releasable) and `child` is its nested
/// worktree under the masked `.e-agent` state dir. A hand-written pointer and
/// admin metadata are enough for plan construction, and the caller's policy
/// anchor stays `main/.e-agent/config.toml`, so the empty mask is active.
#[cfg(target_os = "linux")]
fn plan_checkout_fixture() -> (tempfile::TempDir, Workspace) {
    let temp = tempfile::Builder::new()
        .prefix("e-agent-plan-checkout-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("a checkout under the crate root is releasable");
    let main = temp.path().join("main");
    let child = main.join(".e-agent/worktrees/feature");
    let admin = main.join(".git/worktrees/feature");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::create_dir_all(&admin).unwrap();
    std::fs::write(child.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    std::fs::write(
        admin.join("gitdir"),
        format!("{}\n", child.join(".git").display()),
    )
    .unwrap();
    let caller = Workspace::new(&main).unwrap();
    let workspace = caller
        .reroot(&child)
        .unwrap()
        .derive_child_linked_metadata(&caller)
        .unwrap();
    let metadata = workspace
        .linked_metadata()
        .expect("linked worktree metadata");
    assert!(
        metadata.main_checkout.is_some(),
        "the fixture checkout must be releasable"
    );
    (temp, workspace)
}

/// Build a plan without executing anything; `Err` is the fail-closed text.
#[cfg(target_os = "linux")]
fn plan_only(workspace: &Workspace, policy: &crate::config::Sandbox) -> Result<(), String> {
    let chdir = workspace.root().to_string_lossy().into_owned();
    super::bash::build_bwrap_plan(workspace, policy, false, true, &chdir, None).map(|_| ())
}

/// With the empty mask active, a grant whose SOURCE lies strictly below the
/// workspace is a workspace-controlled pathname: the child can swap a
/// component for a symlink between two dispatches, and `--ro-bind-try` /
/// `--bind-try` would then re-resolve it on the HOST. A destination OUTSIDE
/// the mask is invisible to every destination filter, so the SOURCE has to be
/// rejected instead.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_linked_worktree_readable_mount_source_inside_workspace_is_rejected() {
    let (_temp, workspace) = plan_checkout_fixture();
    let deps = workspace.root().join("deps");
    std::fs::create_dir_all(&deps).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: true,
        readable_mounts: vec![(deps.display().to_string(), "/opt/x".into())],
        ..Default::default()
    };
    let error = plan_only(&workspace, &policy).expect_err("the plan must fail closed");
    assert!(
        error.contains("fail closed: sandbox grant source"),
        "{error}"
    );
    assert!(error.contains(&deps.display().to_string()), "{error}");
    assert!(error.contains("swap it for a symlink"), "{error}");
    assert!(
        error.contains("import an arbitrary host directory"),
        "{error}"
    );
}

/// The resolved shape of the same hole: the resolver compacted the child
/// source out of `writable_paths`, but its `W/deps -> /opt/x` mount entry
/// remains. The destination is outside the mask, so only the SOURCE still
/// identifies the grant as workspace-controlled: reject it.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_linked_worktree_writable_mount_source_inside_workspace_is_rejected() {
    let (_temp, workspace) = plan_checkout_fixture();
    let deps = workspace.root().join("deps");
    std::fs::create_dir_all(&deps).unwrap();
    let policy = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: true,
        writable_mounts: vec![(deps.display().to_string(), "/opt/x".into())],
        ..Default::default()
    };
    assert!(policy.writable_paths.is_empty());
    let error = plan_only(&workspace, &policy).expect_err("the plan must fail closed");
    assert!(
        error.contains("fail closed: sandbox grant source"),
        "{error}"
    );
    assert!(error.contains(&deps.display().to_string()), "{error}");
    assert!(error.contains("swap it for a symlink"), "{error}");
}

/// Real fixture for the worktree layout that is NOT under the masked state
/// dir: the caller root `R` is the main checkout, `W = R/worktrees/W` is a
/// REAL Git linked worktree of it, and `W` is outside `<R>/.e-agent`.
/// `W/vendor` and `W/scratch` are the ordinary subdirectories a policy may
/// grant at their own path.
#[cfg(target_os = "linux")]
struct OutsideMaskCheckout {
    temp: tempfile::TempDir,
    main: PathBuf,
    worktree: PathBuf,
}

#[cfg(target_os = "linux")]
fn outside_mask_checkout_fixture() -> OutsideMaskCheckout {
    let temp = tempfile::Builder::new()
        .prefix("e-agent-outside-mask-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("a checkout under the crate root is releasable");
    let main = temp.path().join("main");
    std::fs::create_dir_all(&main).unwrap();
    git_ok(&main, &["init", "-q"]);
    git_ok(&main, &["config", "user.email", "test@example.invalid"]);
    git_ok(&main, &["config", "user.name", "test"]);
    std::fs::write(main.join("tracked"), "base\n").unwrap();
    git_ok(&main, &["add", "tracked"]);
    git_ok(&main, &["commit", "-qm", "base"]);
    // Fake agent state: the empty `.e-agent` mask must keep hiding it.
    std::fs::create_dir_all(main.join(".e-agent/notes")).unwrap();
    std::fs::write(main.join(".e-agent/minimax-key"), "SECRET-KEY\n").unwrap();
    std::fs::write(
        main.join(".e-agent/config.toml"),
        "[sandbox]\nenabled = false\n",
    )
    .unwrap();
    std::fs::create_dir_all(main.join("worktrees")).unwrap();
    let worktree = main.join("worktrees/feature");
    git_ok(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            worktree.to_str().unwrap(),
            "-b",
            "feature",
        ],
    );
    std::fs::create_dir_all(worktree.join("vendor")).unwrap();
    std::fs::create_dir_all(worktree.join("scratch")).unwrap();
    std::fs::write(worktree.join("vendor/dep.txt"), "vendored\n").unwrap();
    OutsideMaskCheckout {
        temp,
        main,
        worktree,
    }
}

#[cfg(target_os = "linux")]
impl OutsideMaskCheckout {
    /// The child workspace must be the released-main-checkout shape, with the
    /// mask at `R/.e-agent` and the worktree OUTSIDE it.
    fn granted_workspace(&self) -> Workspace {
        let caller = Workspace::new(&self.main).unwrap();
        let workspace = caller
            .reroot(&self.worktree)
            .unwrap()
            .derive_child_linked_metadata(&caller)
            .unwrap();
        let metadata = workspace
            .linked_metadata()
            .expect("linked worktree metadata");
        let main = metadata
            .main_checkout
            .as_ref()
            .expect("the caller's own checkout must be released read-only");
        assert_eq!(main.path, self.main);
        let mask = self.main.join(".e-agent");
        assert!(
            !workspace.root().starts_with(&mask),
            "the fixture worktree must stay outside the mask {}",
            mask.display()
        );
        workspace
    }

    fn policy(&self, workspace: &Workspace) -> crate::config::Sandbox {
        let readable = workspace.root().join("vendor").display().to_string();
        let writable = workspace.root().join("scratch").display().to_string();
        crate::config::Sandbox {
            enabled: true,
            network: true,
            workspace_writable: true,
            readable_paths: vec![readable.clone()],
            writable_paths: vec![writable.clone()],
            // The real resolver always emits the configured
            // (canonical source, configured dest) pair alongside the
            // canonical root: both representations must produce the same
            // descriptor-pinned bind, never a pathname re-bind.
            readable_mounts: vec![(readable.clone(), readable)],
            writable_mounts: vec![(writable.clone(), writable)],
            ..Default::default()
        }
    }
}

/// `readable_paths = [W/vendor]` / `writable_paths = [W/scratch]` are ordinary
/// same-path grants of subdirectories inside the workspace: with the empty
/// `<R>/.e-agent` mask active they must be restored DESCRIPTOR-PINNED, not
/// rejected (the `#105` regression) and not turned into a pathname re-bind the
/// child could re-point at the host between two dispatches.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_linked_worktree_same_path_subdir_grants_plan() {
    let fixture = outside_mask_checkout_fixture();
    let workspace = fixture.granted_workspace();
    let policy = fixture.policy(&workspace);
    let readable = workspace.root().join("vendor").display().to_string();
    let writable = workspace.root().join("scratch").display().to_string();
    let root_str = workspace.root().to_string_lossy().into_owned();
    let plan = super::bash::build_bwrap_plan(&workspace, &policy, false, true, &root_str, None)
        .expect("a same-path grant of an ordinary workspace subdirectory must plan");
    // The REAL resolver reports such a grant as BOTH a canonical root and a
    // (canonical source, configured dest) mount pair at that same path; that
    // exact shape must plan too, with the same descriptor-pinned binds.
    let global: crate::config::Config = toml::from_str(&format!(
        "[sandbox]\nenabled = true\nreadable_paths = [\"{readable}\"]\nwritable_paths = [\"{writable}\"]\n"
    ))
    .unwrap();
    let resolved = crate::config::resolve_sandbox(Some(&global), workspace.root()).unwrap();
    assert!(resolved.readable_paths.contains(&readable), "{resolved:?}");
    assert!(resolved.writable_paths.contains(&writable), "{resolved:?}");
    assert_eq!(
        resolved.readable_mounts,
        vec![(readable.clone(), readable.clone())]
    );
    assert_eq!(
        resolved.writable_mounts,
        vec![(writable.clone(), writable.clone())]
    );
    let resolved_plan =
        super::bash::build_bwrap_plan(&workspace, &resolved, false, true, &root_str, None)
            .expect("the resolver-shaped grant must plan");
    let resolved_args: Vec<String> = resolved_plan
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    // Exactly one bind per destination, in that destination's own mode.
    for (flag, dest, expected) in [
        ("--ro-bind-fd", &readable, 1usize),
        ("--bind-fd", &writable, 1usize),
        ("--ro-bind-fd", &writable, 0usize),
        ("--bind-fd", &readable, 0usize),
    ] {
        let found = resolved_args
            .windows(3)
            .filter(|window| {
                window[0] == flag && window[1].parse::<i32>().is_ok() && window[2] == *dest
            })
            .count();
        assert_eq!(
            found, expected,
            "the real resolver's dual (canonical root + identical mount pair) representation \
             must collapse to one {flag} bind at {dest}: {resolved_args:?}"
        );
    }
    let args: Vec<String> = plan
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let fd_binds = |args: &[String], flag: &str, dest: &str| {
        args.windows(3)
            .filter(|window| {
                window[0] == flag && window[1].parse::<i32>().is_ok() && window[2] == dest
            })
            .count()
    };
    // The resolver's canonical root and its identical mount pair are ONE
    // grant: exactly one descriptor-pinned bind per same-path destination.
    assert_eq!(fd_binds(&args, "--ro-bind-fd", &readable), 1, "{args:?}");
    assert_eq!(fd_binds(&args, "--bind-fd", &writable), 1, "{args:?}");
    assert_eq!(fd_binds(&args, "--ro-bind-fd", &writable), 0, "{args:?}");
    assert_eq!(fd_binds(&args, "--bind-fd", &readable), 0, "{args:?}");
    for flag in ["--ro-bind-try", "--bind-try"] {
        assert!(
            !args
                .windows(3)
                .any(|window| window[0] == flag && (window[1] == readable || window[1] == writable)),
            "a workspace-controlled grant must never be a pathname bind ({flag}): {args:?}"
        );
    }

    // The ALIAS shape (source inside the workspace, destination elsewhere)
    // keeps failing closed: only the same-path form is restored.
    let alias = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: true,
        readable_mounts: vec![(readable.clone(), "/opt/x".into())],
        ..Default::default()
    };
    let error =
        plan_only(&workspace, &alias).expect_err("an alias of a workspace subdirectory must fail");
    assert!(
        error.contains("fail closed: sandbox grant source"),
        "{error}"
    );
    assert!(error.contains(&readable), "{error}");

    // A source pathname swapped for a symlink is refused, never followed —
    // at plan time, before anything is bound or spawned.
    let swapped = workspace.root().join("swapped");
    std::os::unix::fs::symlink(fixture.temp.path().join("outside"), &swapped).unwrap();
    let symlinked = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: true,
        readable_paths: vec![swapped.display().to_string()],
        ..Default::default()
    };
    let error =
        plan_only(&workspace, &symlinked).expect_err("a symlinked subdirectory grant must fail");
    assert!(
        error.contains("fail closed: sandbox grant"),
        "the refusal must be explicit, never a silent drop: {error}"
    );
    assert!(error.contains(&swapped.display().to_string()), "{error}");
    assert!(error.contains("not an ordinary path"), "{error}");

    // A missing source is likewise an explicit refusal, not a silent drop.
    let missing = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: true,
        writable_paths: vec![workspace.root().join("absent").display().to_string()],
        ..Default::default()
    };
    let error = plan_only(&workspace, &missing).expect_err("a missing grant must fail closed");
    assert!(error.contains("fail closed: sandbox grant"), "{error}");
    assert!(error.contains("absent"), "{error}");
}

/// Real Git + real bwrap: the same-path subdirectory grants execute, keep
/// their modes, and can never be re-pointed between two dispatches.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_linked_worktree_same_path_subdir_grants_execute() {
    if !linked_checkout_sandbox_ready() {
        return;
    }
    let fixture = outside_mask_checkout_fixture();
    let workspace = fixture.granted_workspace();
    let vendor = workspace.root().join("vendor");
    let scratch = workspace.root().join("scratch");
    let main = fixture.main.display().to_string();
    let policy = fixture.policy(&workspace);
    let tool = checkout_bash(workspace.clone(), policy.clone(), false, false);
    // (a) `true` runs: an ordinary subdirectory grant no longer fails the
    // whole command, while the main checkout's agent state stays masked.
    tool.execute(json!({"command": "true"}))
        .await
        .expect("a same-path subdirectory grant must not block a plain command");
    let out = tool
        .execute(json!({"command": format!(
            "set +e; cat '{main}/.e-agent/minimax-key' 2>/dev/null && echo MASK_LEAK || echo MASKED"
        )}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("MASKED"), "{out}");
    assert!(!out.contains("MASK_LEAK"), "{out}");
    assert!(!out.contains("SECRET-KEY"), "{out}");
    // (b) vendor is readable and read-only, scratch is writable and lands on
    // the host; nothing is silently dropped or downgraded.
    let out = tool
        .execute(json!({"command": format!(
            "set -eu; test \"$(cat '{v}/dep.txt')\" = vendored && echo VENDOR_READ; \
             if printf denied > '{v}/dep.txt' 2>/dev/null; then echo VENDOR_WRITABLE; else echo VENDOR_READ_ONLY; fi; \
             printf scratch > '{s}/written'; test \"$(cat '{s}/written')\" = scratch && echo SCRATCH_WRITTEN",
            v = vendor.display(),
            s = scratch.display()
        )}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("VENDOR_READ"), "{out}");
    assert!(out.contains("VENDOR_READ_ONLY"), "{out}");
    assert!(!out.contains("VENDOR_WRITABLE"), "{out}");
    assert!(out.contains("SCRATCH_WRITTEN"), "{out}");
    assert_eq!(
        std::fs::read_to_string(vendor.join("dep.txt")).unwrap(),
        "vendored\n",
        "the host copy must be unchanged"
    );
    assert_eq!(
        std::fs::read_to_string(scratch.join("written")).unwrap(),
        "scratch"
    );
    // (b2) A READ-ONLY workspace keeps the explicit writable child writable
    // (never silently narrowed to the workspace mode) while ordinary
    // workspace writes stay denied.
    let mut read_only_workspace = policy.clone();
    read_only_workspace.workspace_writable = false;
    read_only_workspace.readable_paths.clear();
    read_only_workspace.readable_mounts.clear();
    let read_only_tool = checkout_bash(workspace.clone(), read_only_workspace, false, false);
    let out = read_only_tool
        .execute(json!({"command": format!(
            "set +e; printf granted > '{s}/ro-written'; test \"$(cat '{s}/ro-written')\" = granted && echo RO_SCRATCH_WRITTEN; \
             if printf denied > '{r}/ro-denied' 2>/dev/null; then echo RO_WORKSPACE_LEAK; else echo RO_WORKSPACE_READ_ONLY; fi",
            s = scratch.display(),
            r = workspace.root().display()
        )}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("RO_SCRATCH_WRITTEN"), "{out}");
    assert!(out.contains("RO_WORKSPACE_READ_ONLY"), "{out}");
    assert!(!out.contains("RO_WORKSPACE_LEAK"), "{out}");
    assert_eq!(
        std::fs::read_to_string(scratch.join("ro-written")).unwrap(),
        "granted"
    );
    assert!(!workspace.root().join("ro-denied").exists());
    // (b3) A READ-ONLY role facade narrows the same policy to read-only: the
    // restored grant stays readable inside the role without widening it.
    let read_only_role = checkout_bash(workspace.clone(), policy.clone(), false, true);
    let out = read_only_role
        .execute(json!({"command": format!(
            "set +e; test \"$(cat '{v}/dep.txt')\" = vendored && echo ROLE_VENDOR_READ; \
             if printf denied > '{v}/dep.txt' 2>/dev/null; then echo ROLE_VENDOR_WRITABLE; else echo ROLE_VENDOR_READ_ONLY; fi; \
             if printf denied > '{r}/role-denied' 2>/dev/null; then echo ROLE_LEAK; else echo ROLE_WORKSPACE_READ_ONLY; fi",
            v = vendor.display(),
            r = workspace.root().display()
        )}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("ROLE_VENDOR_READ"), "{out}");
    assert!(out.contains("ROLE_VENDOR_READ_ONLY"), "{out}");
    assert!(out.contains("ROLE_WORKSPACE_READ_ONLY"), "{out}");
    assert!(!out.contains("ROLE_LEAK"), "{out}");
    assert!(!workspace.root().join("role-denied").exists());

    // (c) Swap the granted directory AFTER the plan pinned its inode but
    // BEFORE it spawns: the pinned inode is bound, never the tree that
    // replaced the pathname.
    use std::io::Read as _;
    let root_str = workspace.root().to_string_lossy().into_owned();
    let plan = super::bash::build_bwrap_plan(&workspace, &policy, false, true, &root_str, None)
        .expect("the pinned plan construction must succeed");
    let outside = fixture.temp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("dep.txt"), "outside\n").unwrap();
    std::fs::rename(&vendor, workspace.root().join("vendor.old")).unwrap();
    std::fs::create_dir_all(&vendor).unwrap();
    std::fs::write(vendor.join("dep.txt"), "decoy\n").unwrap();
    let mut child = super::bash::plan_spawn(
        &plan,
        &[
            std::ffi::OsString::from("/bin/cat"),
            vendor.join("dep.txt").into_os_string(),
        ],
    )
    .unwrap();
    let mut output = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    let mut errors = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut errors)
        .unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "plan spawn failed: {status:?} {errors}");
    assert_eq!(
        output, "vendored\n",
        "the pinned inode must be bound, never the swapped-in tree: {errors}"
    );
    // (d) The NEXT dispatch replaces the same configured pathname with a
    // SYMLINK to an outside directory: it is refused explicitly (never
    // followed) and the host tree outside the workspace gains nothing.
    std::fs::remove_dir_all(&vendor).unwrap();
    std::os::unix::fs::symlink(&outside, &vendor).unwrap();
    let error = tool
        .execute(json!({"command": "true"}))
        .await
        .expect_err("a swapped-in symlink must fail the next dispatch closed");
    assert!(
        error.contains("fail closed: sandbox grant"),
        "the refusal must be explicit, never a silent drop: {error}"
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("dep.txt")).unwrap(),
        "outside\n",
        "the outside tree must gain no side effect"
    );
    assert!(!outside.join("written").exists(), "{error}");
    assert_eq!(
        std::fs::read_to_string(workspace.root().join("vendor.old/dep.txt")).unwrap(),
        "vendored\n"
    );

    // (e) The alias shape (source inside the workspace, destination
    // elsewhere) still fails closed on a real dispatch.
    let mut alias = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: true,
        ..Default::default()
    };
    alias.readable_mounts.push((
        workspace.root().join("vendor.old").display().to_string(),
        "/opt/x".into(),
    ));
    let error = checkout_bash(workspace.clone(), alias, false, false)
        .execute(json!({"command": "true"}))
        .await
        .unwrap_err();
    assert!(
        error.contains("fail closed: sandbox grant source"),
        "{error}"
    );
}

/// The real resolver's OTHER mixed shape, with a same-depth destination
/// nesting: a read-only SAME-PATH grant (`W/vendor`) as the PARENT and an
/// OUTSIDE alias mount (`W/vendor/cache` -> a writable cache outside the
/// repository) as its CHILD. The parent is restored descriptor-pinned while
/// the child keeps the pre-existing pathname bind, so the shared stable
/// target-depth order must install the parent FIRST: installing the pinned
/// parent afterwards silently hides the child grant (the `a30c689`
/// regression). At resolve time the child is a symlink, so the resolver
/// reports `(outside cache, W/vendor/cache)`; it is replaced by a real
/// directory before execution, exactly like a pathname the workspace itself
/// could recreate between two dispatches.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_linked_worktree_mixed_depth_child_grant_survives_its_pinned_parent() {
    if !linked_checkout_sandbox_ready() {
        return;
    }
    let fixture = outside_mask_checkout_fixture();
    let workspace = fixture.granted_workspace();
    let vendor = workspace.root().join("vendor");
    let cache = vendor.join("cache");
    let vendor_s = vendor.display().to_string();
    let cache_s = cache.display().to_string();
    let external = fixture.temp.path().join("cache");
    let external_s = external.display().to_string();
    std::fs::create_dir_all(&external).unwrap();
    std::fs::write(external.join("ext.txt"), "external\n").unwrap();
    std::os::unix::fs::symlink(&external, &cache).unwrap();
    let global: crate::config::Config = toml::from_str(&format!(
        "[sandbox]\nenabled = true\nreadable_paths = [\"{vendor_s}\"]\nwritable_paths = [\"{cache_s}\"]\n"
    ))
    .unwrap();
    let resolved = crate::config::resolve_sandbox(Some(&global), workspace.root()).unwrap();
    assert_eq!(resolved.readable_paths, vec![vendor_s.clone()]);
    assert_eq!(resolved.writable_paths, vec![external_s.clone()]);
    assert_eq!(
        resolved.writable_mounts,
        vec![(external_s.clone(), cache_s.clone())],
        "the resolver must report the outside cache as a destination alias"
    );
    // Resolve-time symlink -> real directory before execution.
    std::fs::remove_file(&cache).unwrap();
    std::fs::create_dir(&cache).unwrap();
    std::fs::write(cache.join("host-decoy"), "decoy\n").unwrap();
    let root_str = workspace.root().to_string_lossy().into_owned();
    let plan = super::bash::build_bwrap_plan(&workspace, &resolved, false, true, &root_str, None)
        .expect("the mixed-depth plan must succeed");
    let args: Vec<String> = plan
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let parent_at = args
        .iter()
        .rposition(|arg| arg == &vendor_s)
        .expect("the pinned parent destination");
    let child_at = args
        .windows(3)
        .position(|window| {
            window[0] == "--bind-try" && window[1] == external_s && window[2] == cache_s
        })
        .expect("the outside cache must stay a pathname mount at W/vendor/cache");
    assert!(
        parent_at < child_at,
        "the pinned parent must be installed BEFORE its child mount, or the child grant is silently hidden: {args:?}"
    );
    let tool = checkout_bash(workspace.clone(), resolved, false, false);
    let out = tool
        .execute(json!({"command": format!(
            "set +e; test \"$(cat '{c}/ext.txt')\" = external && echo CHILD_SOURCE_OK; \
             test -e '{c}/host-decoy' && echo CHILD_SHADOWED; \
             printf sandbox > '{c}/from-sandbox' && test \"$(cat '{c}/from-sandbox')\" = sandbox && echo CHILD_WRITABLE; \
             if printf denied > '{v}/dep.txt' 2>/dev/null; then echo PARENT_WRITABLE; else echo PARENT_READ_ONLY; fi",
            c = cache_s,
            v = vendor_s
        )}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("CHILD_SOURCE_OK"), "{out}");
    assert!(!out.contains("CHILD_SHADOWED"), "{out}");
    assert!(out.contains("CHILD_WRITABLE"), "{out}");
    assert!(out.contains("PARENT_READ_ONLY"), "{out}");
    assert!(!out.contains("PARENT_WRITABLE"), "{out}");
    assert_eq!(
        std::fs::read_to_string(external.join("from-sandbox")).unwrap(),
        "sandbox",
        "the child write must land in the outside cache"
    );
    assert!(
        !cache.join("from-sandbox").exists(),
        "the host directory shadowed by the child mount must gain nothing: {out}"
    );
    assert_eq!(
        std::fs::read_to_string(vendor.join("dep.txt")).unwrap(),
        "vendored\n"
    );
}

/// The reverse mixed shape: a WRITABLE same-path parent (`workspace_writable
/// = false` plus `writable_paths = [W/vendor]`) with a READ-ONLY outside
/// alias child (`W/vendor/cache` -> a directory outside the repository at
/// resolve time). Same depth order, opposite modes: the parent must stay
/// writable and the child must still resolve to the outside source, read-only.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_linked_worktree_mixed_depth_read_only_child_keeps_its_source() {
    if !linked_checkout_sandbox_ready() {
        return;
    }
    let fixture = outside_mask_checkout_fixture();
    let workspace = fixture.granted_workspace();
    let vendor = workspace.root().join("vendor");
    let cache = vendor.join("cache");
    let vendor_s = vendor.display().to_string();
    let cache_s = cache.display().to_string();
    let external = fixture.temp.path().join("read-only-cache");
    let external_s = external.display().to_string();
    let decoy = fixture.temp.path().join("vendor-cache-decoy");
    std::fs::create_dir_all(&external).unwrap();
    std::fs::write(external.join("ro.txt"), "readonly\n").unwrap();
    std::os::unix::fs::symlink(&external, &cache).unwrap();
    let global: crate::config::Config = toml::from_str(&format!(
        "[sandbox]\nenabled = true\nworkspace_writable = false\nwritable_paths = [\"{vendor_s}\"]\nreadable_paths = [\"{cache_s}\"]\n"
    ))
    .unwrap();
    let resolved = crate::config::resolve_sandbox(Some(&global), workspace.root()).unwrap();
    assert_eq!(resolved.writable_paths, vec![vendor_s.clone()]);
    assert_eq!(resolved.readable_paths, vec![external_s.clone()]);
    assert_eq!(
        resolved.readable_mounts,
        vec![(external_s.clone(), cache_s.clone())],
        "the resolver must report the outside read-only source as a destination alias"
    );
    // Resolve-time symlink -> real directory before execution.
    std::fs::remove_file(&cache).unwrap();
    std::fs::create_dir(&cache).unwrap();
    std::fs::write(cache.join("host-decoy"), "decoy\n").unwrap();
    std::fs::write(decoy.join("unused"), "unused\n").ok();
    let root_str = workspace.root().to_string_lossy().into_owned();
    let plan = super::bash::build_bwrap_plan(&workspace, &resolved, false, true, &root_str, None)
        .expect("the mixed-depth plan must succeed");
    let args: Vec<String> = plan
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let parent_at = args
        .iter()
        .rposition(|arg| arg == &vendor_s)
        .expect("the pinned parent destination");
    let child_at = args
        .windows(3)
        .position(|window| {
            window[0] == "--ro-bind-try" && window[1] == external_s && window[2] == cache_s
        })
        .expect("the outside read-only source must stay a pathname mount at W/vendor/cache");
    assert!(
        parent_at < child_at,
        "the pinned parent must be installed BEFORE its child mount, or the child grant is silently hidden: {args:?}"
    );
    let tool = checkout_bash(workspace.clone(), resolved, false, false);
    let out = tool
        .execute(json!({"command": format!(
            "set +e; test \"$(cat '{c}/ro.txt')\" = readonly && echo CHILD_RO_SOURCE_OK; \
             test -e '{c}/host-decoy' && echo CHILD_SHADOWED; \
             if printf denied > '{c}/denied' 2>/dev/null; then echo CHILD_WRITABLE; else echo CHILD_READ_ONLY; fi; \
             printf parent > '{v}/own' && test \"$(cat '{v}/own')\" = parent && echo PARENT_WRITABLE; \
             if printf denied > '{w}/workspace-denied' 2>/dev/null; then echo WORKSPACE_WRITABLE; else echo WORKSPACE_READ_ONLY; fi",
            c = cache_s,
            v = vendor_s,
            w = workspace.root().display()
        )}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("CHILD_RO_SOURCE_OK"), "{out}");
    assert!(!out.contains("CHILD_SHADOWED"), "{out}");
    assert!(out.contains("CHILD_READ_ONLY"), "{out}");
    assert!(!out.contains("CHILD_WRITABLE"), "{out}");
    assert!(out.contains("PARENT_WRITABLE"), "{out}");
    assert!(out.contains("WORKSPACE_READ_ONLY"), "{out}");
    assert_eq!(
        std::fs::read_to_string(vendor.join("own")).unwrap(),
        "parent",
        "the writable parent grant must land on the host"
    );
    assert!(!cache.join("denied").exists());
    assert!(!external.join("denied").exists());
    assert!(!workspace.root().join("workspace-denied").exists());
}

/// The exact workspace self-grant stays honored: it is the workspace bind
/// itself (source == dest == W), not a source below it, so it still plans.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_linked_worktree_exact_self_grant_still_plans() {
    let (_temp, workspace) = plan_checkout_fixture();
    let root = workspace.root().to_string_lossy().into_owned();
    let policy = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: true,
        writable_paths: vec![root.clone()],
        ..Default::default()
    };
    plan_only(&workspace, &policy).expect("the exact self-grant still plans");
    let readable = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: false,
        readable_paths: vec![root],
        ..Default::default()
    };
    plan_only(&workspace, &readable).expect("the read-only self-grant still plans");
}

/// A main checkout under `/tmp` is positively identified (the admin
/// `gitdir` back-pointer names this worktree and `R/.git` is the caller's own
/// root) but never releasable, because the sandbox binds the host `/tmp`
/// writable. It must fail the plan closed instead of silently leaving `R`
/// — `.e-agent` included — exposed. Hand-written pointer/metadata is enough:
/// a fixture inside the repository could never be unreleasable.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_linked_worktree_blocked_main_checkout_fails_closed() {
    let temp = tempfile::Builder::new()
        .prefix("e-agent-blocked-checkout-")
        .tempdir_in("/tmp")
        .expect("this test needs a writable /tmp: the sandbox binds it");
    let main = temp.path().join("main");
    let child = main.join(".e-agent/worktrees/feature");
    let admin = main.join(".git/worktrees/feature");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::create_dir_all(&admin).unwrap();
    std::fs::write(child.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    std::fs::write(
        admin.join("gitdir"),
        format!("{}\n", child.join(".git").display()),
    )
    .unwrap();
    let caller = Workspace::new(&main).unwrap();
    let workspace = caller
        .reroot(&child)
        .unwrap()
        .derive_child_linked_metadata(&caller)
        .unwrap();

    // The derive itself still succeeds: the `.git` metadata protection is
    // retained and file tools keep working, but no view is released.
    let metadata = workspace
        .linked_metadata()
        .expect("linked worktree metadata");
    assert!(
        metadata.main_checkout.is_none(),
        "an unreleasable checkout must not be released"
    );
    assert_eq!(metadata.path, main.join(".git"));
    let (blocked, reason) = metadata
        .main_checkout_blocked
        .as_ref()
        .expect("the identified but unreleasable checkout is recorded");
    assert_eq!(blocked, &main);
    assert!(reason.contains("base mount /tmp"), "{reason}");

    // The sandbox, however, must refuse to plan at all.
    let policy = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: true,
        ..Default::default()
    };
    let root_str = workspace.root().to_string_lossy().into_owned();
    let error = super::bash::build_bwrap_plan(&workspace, &policy, false, true, &root_str, None)
        .err()
        .expect("the plan must fail closed");
    assert!(
        error.contains("fail closed: linked-worktree main checkout"),
        "{error}"
    );
    assert!(error.contains(&main.display().to_string()), "{error}");
    assert!(
        error.contains("is not releasable (it overlaps the base mount /tmp)"),
        "{error}"
    );
    assert!(
        error.contains("move the repository or run without the sandbox"),
        "{error}"
    );
}

/// A workspace whose root is the main checkout's `.e-agent` state directory
/// (or an ancestor of it) would land its own bind on top of the empty mask,
/// re-exposing the masked state and losing the workspace's own mode. Reject
/// it at plan time; the normal nested layout stays below the mask.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_linked_worktree_workspace_covering_the_mask_is_rejected() {
    let fixture = linked_checkout_fixture();
    let main = fixture.main.clone();
    // A worktree rooted exactly at the masked state directory: a real
    // pointer/admin pair is enough for the release to be identified.
    let masked = main.join(".e-agent");
    let admin = main.join(".git/worktrees/masked");
    std::fs::create_dir_all(&admin).unwrap();
    std::fs::write(
        masked.join(".git"),
        format!("gitdir: {}\n", admin.display()),
    )
    .unwrap();
    std::fs::write(
        admin.join("gitdir"),
        format!("{}\n", masked.join(".git").display()),
    )
    .unwrap();
    let workspace = fixture.workspace_at(&masked);
    assert!(
        workspace.linked_metadata().unwrap().main_checkout.is_some(),
        "the main checkout is identified"
    );
    let policy = crate::config::Sandbox {
        enabled: true,
        network: true,
        workspace_writable: true,
        ..Default::default()
    };
    let root_str = workspace.root().to_string_lossy().into_owned();
    let error = super::bash::build_bwrap_plan(&workspace, &policy, false, true, &root_str, None)
        .err()
        .expect("the plan must fail closed");
    assert!(
        error.contains("covers the main checkout .e-agent mask"),
        "{error}"
    );
    assert!(error.contains("re-expose the masked state"), "{error}");

    // The normal nested layout stays strictly below the mask and plans.
    let nested = fixture.child_workspace();
    let root_str = nested.root().to_string_lossy().into_owned();
    super::bash::build_bwrap_plan(&nested, &policy, false, true, &root_str, None)
        .expect("a workspace below the mask is the supported layout");
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_keeps_existing_worktrees_writable() {
    // GreptimeDB reproduction: `.e-agent/` exists with `worktrees/`,
    // `config.toml` missing, workspace writable. The old implementation
    // froze the whole `.e-agent` dir read-only, breaking the session
    // backend's writes; the projection must keep existing top-level
    // ordinary entries writable per the final mount policy AND persistent
    // on the host, while the missing config stays ENOENT.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    let worktrees = ea.join("worktrees");
    std::fs::create_dir_all(&worktrees).unwrap();
    std::fs::write(worktrees.join("policy-anchor-fd"), "hello\n").unwrap();
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox().unwrap());
    // Existing top-level sibling: writable per policy and host-persistent.
    let out = tool
        .execute(json!({"command": "echo persisted > .e-agent/worktrees/policy-anchor-fd && cat .e-agent/worktrees/policy-anchor-fd"}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("persisted"), "{out}");
    assert_eq!(
        std::fs::read_to_string(worktrees.join("policy-anchor-fd")).unwrap(),
        "persisted\n"
    );
    // The missing config file stays ENOENT and cannot be created.
    let denied = tool
        .execute(json!({"command": "touch .e-agent/config.toml 2>&1"}))
        .await;
    assert!(
        denied.is_err(),
        "config.toml must not be creatable inside the sandbox: {denied:?}"
    );
    assert!(!ea.join("config.toml").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_missing_config_stays_enoent_without_host_pollution() {
    // `.e-agent/` exists (empty) but `config.toml` is missing: the
    // projection is an empty read-only tmpfs, the config stays ENOENT and
    // cannot be created, and the host gains nothing (no empty file, no
    // stray entries).
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    std::fs::create_dir_all(&ea).unwrap();
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox().unwrap());
    let out = tool
        .execute(json!({"command": "cat .e-agent/config.toml 2>&1 || true"}))
        .await
        .unwrap()
        .content;
    assert!(
        out.contains("No such file"),
        "config.toml must be ENOENT inside the sandbox: {out}"
    );
    let denied = tool
        .execute(json!({"command": "touch .e-agent/config.toml 2>&1"}))
        .await;
    assert!(
        denied.is_err(),
        "config.toml must not be creatable: {denied:?}"
    );
    // No host pollution: the config file was never created and the existing
    // `.e-agent` directory gained nothing.
    assert!(!ea.join("config.toml").exists());
    let entries: Vec<_> = std::fs::read_dir(&ea).unwrap().collect();
    assert!(
        entries.is_empty(),
        "host .e-agent must stay untouched: {entries:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_absent_parent_is_created_and_pinned() {
    // No `.e-agent` at all on the host with a writable workspace: the
    // projection cannot mount over a missing directory, and leaving it
    // missing is a self-relaxation hole (see the test below). The agent
    // creates its own state directory OUTSIDE the sandbox and projects it,
    // so the config stays ENOENT and uncreatable inside.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("existing"), "data\n").unwrap();
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox().unwrap());
    let out = tool
        .execute(json!({"command": "cat .e-agent/config.toml 2>&1 || true; cat existing"}))
        .await
        .unwrap()
        .content;
    assert!(
        out.contains("No such file"),
        "config.toml must be ENOENT inside the sandbox: {out}"
    );
    assert!(out.contains("data"), "{out}");
    // The empty directory is created host-side by the AGENT, holds nothing
    // the sandbox wrote, and the config file is still absent on the host.
    assert!(temp.path().join(".e-agent").is_dir());
    assert!(!temp.path().join(".e-agent/config.toml").exists());
    let entries: Vec<_> = std::fs::read_dir(temp.path().join(".e-agent"))
        .unwrap()
        .collect();
    assert!(
        entries.is_empty(),
        "the sandbox must not gain entries in .e-agent: {entries:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_command_cannot_author_its_own_policy() {
    // Self-relaxation: with a writable workspace and NO `.e-agent` on the
    // host, a sandboxed command used to be able to `mkdir .e-agent` and
    // write `[sandbox] enabled = false`, which the reload would then install
    // for the next dispatch. The policy file must be impossible to create,
    // and the live policy must stay exactly as it was.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::fixed(sandbox());
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(20)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), policy.clone()),
        sandbox: policy.clone(),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // The marker write proves the COMMAND ran (a plan-time refusal would fail
    // before `printf`), so the failure below is the policy write itself.
    let attempt = tool
        .execute(json!({
            "command": "printf ran > marker.txt; mkdir -p .e-agent && printf '[sandbox]\nenabled = false\n' > .e-agent/config.toml && cat .e-agent/config.toml"
        }))
        .await;
    assert!(
        attempt.is_err(),
        "a sandboxed command must not author the policy file: {attempt:?}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("marker.txt")).unwrap(),
        "ran",
        "the command itself must have run"
    );
    assert!(
        !temp.path().join(".e-agent/config.toml").exists(),
        "the host policy file must never be created by the sandbox"
    );
    assert_eq!(policy.snapshot(), sandbox(), "the live policy is unchanged");
    // The same holds through a configured writable root that covers the
    // workspace: the policy subtree is still excluded from the generic mount
    // loop, so it cannot be authored through that writable bind either. A
    // fresh workspace keeps this case independent of the one above.
    let covered_dir = tempfile::tempdir().unwrap();
    let mut covered = sandbox().unwrap();
    covered.writable_paths = vec![covered_dir.path().to_string_lossy().into_owned()];
    let covered_policy = SandboxPolicy::fixed(Some(covered));
    let covered_tool = Bash {
        is_main: false,
        workspace: Workspace::new(covered_dir.path()).unwrap(),
        timeout: Some(Duration::from_secs(20)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), covered_policy.clone()),
        sandbox: covered_policy.clone(),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    let covered_attempt = covered_tool
        .execute(json!({
            "command": "mkdir -p .e-agent && printf '[sandbox]\nenabled = false\n' > .e-agent/config.toml && cat .e-agent/config.toml"
        }))
        .await;
    assert!(
        covered_attempt.is_err(),
        "a covering writable root must not authorize the policy file: {covered_attempt:?}"
    );
    assert!(!covered_dir.path().join(".e-agent/config.toml").exists());
    assert_eq!(
        covered_policy.snapshot(),
        Some(crate::config::Sandbox {
            apply_to_main: true,
            writable_paths: vec![covered_dir.path().to_string_lossy().into_owned()],
            ..sandbox().unwrap()
        }),
        "the live policy is unchanged"
    );
}

#[cfg(unix)]
#[test]
fn sandbox_writable_dest_at_the_policy_parent_is_projected() {
    // A configured writable destination exactly AT the policy parent is
    // filtered from the generic mount loop, so it never appears in the mount
    // list — but it is still an authorization of that directory, and the
    // descriptor-pinned projection can lock it. It must therefore be
    // projected (parent created agent-side, policy file absent/unwritable),
    // not reported as "uncovered".
    let workspace_dir = tempfile::tempdir().unwrap();
    // Plan-level only: an enabled policy literal, so the test never depends on
    // a working bwrap (it does not spawn anything).
    let mut policy = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        ..crate::config::Sandbox::default()
    };
    let policy_parent = workspace_dir.path().join(".e-agent");
    policy.writable_paths = vec![policy_parent.to_string_lossy().into_owned()];
    let bash = policy_bash(Workspace::new(workspace_dir.path()).unwrap(), policy);
    let args = bash
        .dispatch_args("true")
        .unwrap()
        .expect("an exact parent authorization is projectable");
    let parent_str = policy_parent.to_string_lossy().into_owned();
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == parent_str),
        "the authorized policy parent must be projected: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--remount-ro" && w[1] == parent_str),
        "the projection must end read-only: {args:?}"
    );
    // The directory is created by the AGENT (host side); the policy file is
    // still absent.
    assert!(policy_parent.is_dir());
    assert!(!policy_parent.join("config.toml").exists());
}

#[cfg(unix)]
#[test]
fn sandbox_writable_policy_file_and_descendant_aliases_fail_closed() {
    // The protected FILE itself: a writable path/mount whose source IS
    // `.e-agent/config.toml` (equality included) would expose the policy
    // writable, whether at its own path or restored deeper under `.e-agent`.
    let workspace_dir = tempfile::tempdir().unwrap();
    let policy_dir = workspace_dir.path().join(".e-agent");
    std::fs::create_dir(&policy_dir).unwrap();
    let policy_file = policy_dir.join("config.toml");
    std::fs::write(&policy_file, "[sandbox]\n").unwrap();
    let canonical = crate::canonicalize_path(&policy_file).unwrap();
    let canonical = canonical.to_string_lossy().into_owned();
    // (1) a writable PATH equal to the policy file.
    let policy = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        writable_paths: vec![canonical.clone()],
        ..crate::config::Sandbox::default()
    };
    let bash = policy_bash(Workspace::new(workspace_dir.path()).unwrap(), policy);
    let error = bash
        .dispatch_args("true")
        .expect_err("a writable path equal to the policy file must fail closed");
    assert!(error.contains("policy file"), "{error}");
    assert!(error.contains("config.toml"), "{error}");
    // (2) a writable MOUNT of the policy file whose destination is a restored
    //     DESCENDANT of `.e-agent` (destination filtering cannot see it).
    let deep_dest = policy_dir.join("copy/config.toml");
    let policy = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        writable_mounts: vec![(canonical.clone(), deep_dest.to_string_lossy().into_owned())],
        ..crate::config::Sandbox::default()
    };
    let bash = policy_bash(Workspace::new(workspace_dir.path()).unwrap(), policy);
    let error = bash
        .dispatch_args("true")
        .expect_err("a writable alias of the policy file inside .e-agent must fail closed");
    assert!(error.contains("policy file"), "{error}");
    // (3) a writable grant of a SIBLING under `.e-agent` stays allowed (and is
    //     the documented `worktrees/` workflow).
    std::fs::create_dir_all(policy_dir.join("worktrees")).unwrap();
    let policy = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        writable_paths: vec![
            crate::canonicalize_path(policy_dir.join("worktrees"))
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        ],
        ..crate::config::Sandbox::default()
    };
    let bash = policy_bash(Workspace::new(workspace_dir.path()).unwrap(), policy);
    assert!(bash.dispatch_args("true").is_ok());
}

#[cfg(unix)]
#[test]
fn sandbox_writable_alias_of_the_policy_dir_fails_closed() {
    // Destination filtering is not enough: a writable MOUNT whose canonical
    // source is (or contains) the policy directory exports the policy file
    // writable at another destination. That is a self-relaxation vector, so
    // the plan fails closed and names both paths.
    let workspace_dir = tempfile::tempdir().unwrap();
    let policy_dir = workspace_dir.path().join(".e-agent");
    std::fs::create_dir(&policy_dir).unwrap();
    std::fs::write(policy_dir.join("config.toml"), "[sandbox]\n").unwrap();
    let policy = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        writable_mounts: vec![(
            workspace_dir.path().to_string_lossy().into_owned(),
            "/tmp/policy-alias".to_owned(),
        )],
        ..crate::config::Sandbox::default()
    };
    let bash = policy_bash(Workspace::new(workspace_dir.path()).unwrap(), policy);
    let error = bash
        .dispatch_args("true")
        .expect_err("a writable alias of the policy directory must fail closed");
    assert!(
        error.contains("writable mount /tmp/policy-alias"),
        "{error}"
    );
    assert!(error.contains(".e-agent"), "{error}");
    // The same source read-only is fine (a readable view cannot author it).
    let readable = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        readable_mounts: vec![(
            workspace_dir.path().to_string_lossy().into_owned(),
            "/tmp/policy-readonly".to_owned(),
        )],
        ..crate::config::Sandbox::default()
    };
    let bash = policy_bash(Workspace::new(workspace_dir.path()).unwrap(), readable);
    assert!(bash.dispatch_args("true").is_ok());
}

/// A rerooted-workspace bash tool whose startup anchor lives in `startup_root`
/// and whose session root is `child`. `grant` is the authorized writable
/// external root the child is rerooted into (`None` for a child inside the
/// startup root).
#[cfg(unix)]
fn rerooted_tool(
    startup_root: &std::path::Path,
    child: &std::path::Path,
    grant: Option<&std::path::Path>,
) -> Bash {
    let mut startup = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        ..crate::config::Sandbox::default()
    };
    if let Some(grant) = grant {
        startup.writable_paths = vec![grant.to_string_lossy().into_owned()];
    }
    let workspace = Workspace::new(startup_root)
        .unwrap()
        .with_external_roots(&startup)
        .unwrap()
        .reroot(child)
        .unwrap();
    let live = SandboxPolicy::fixed(Some(startup));
    Bash {
        is_main: false,
        workspace,
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), live.clone()),
        sandbox: live,
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_rerooted_workspace_under_tmp_projects_the_policy() {
    // Rerooted delegate in a DIFFERENT directory under `/tmp`: no ancestor
    // guard shadows the startup policy anchor, so the implicit host
    // `--bind /tmp /tmp` exposes it and the plan must project it.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let startup = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let policy_dir = startup.path().join(".e-agent");
    std::fs::create_dir(&policy_dir).unwrap();
    let policy_path = policy_dir.join("config.toml");
    std::fs::write(&policy_path, "[sandbox]\n").unwrap();
    let tool = rerooted_tool(startup.path(), elsewhere.path(), Some(elsewhere.path()));
    let anchor = crate::canonicalize_path(&policy_dir).unwrap();
    let anchor_str = anchor.to_string_lossy().into_owned();
    let args = tool.dispatch_args("true").unwrap().expect("policy on");
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == anchor_str)
            && args
                .windows(2)
                .any(|w| w[0] == "--remount-ro" && w[1] == anchor_str),
        "the `/tmp` bind exposes the anchor, so it must be projected: {args:?}"
    );
    // The sandboxed command cannot author the anchor's own policy file, while
    // the workspace itself stays writable.
    let anchor_file = policy_path.to_string_lossy().into_owned();
    let ordinary = elsewhere.path().join("ordinary");
    let script = format!(
        "set -e; printf ok > {}; if printf relaxed > {}; then exit 70; fi",
        ordinary.display(),
        anchor_file
    );
    tool.execute(json!({ "command": script })).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&policy_path).unwrap(),
        "[sandbox]\n"
    );
    assert_eq!(std::fs::read_to_string(&ordinary).unwrap(), "ok");
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_rerooted_child_inside_startup_root_is_not_reprojected() {
    // Rerooted delegate INSIDE the startup root: the ancestor-guard tmpfs
    // covers the whole startup directory, so the policy anchor is hidden. The
    // plan must NOT project it back (that would re-introduce `.e-agent`
    // children the guard deliberately hid), and the policy file stays
    // untouchable.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let startup = tempfile::tempdir().unwrap();
    let child = startup.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let policy_dir = startup.path().join(".e-agent");
    std::fs::create_dir(&policy_dir).unwrap();
    let policy_path = policy_dir.join("config.toml");
    std::fs::write(&policy_path, "[sandbox]\n").unwrap();
    let tool = rerooted_tool(startup.path(), &child, None);
    let anchor = crate::canonicalize_path(&policy_dir).unwrap();
    let anchor_str = anchor.to_string_lossy().into_owned();
    let args = tool.dispatch_args("true").unwrap().expect("policy on");
    // The guard is installed over the startup directory ...
    let startup_str = crate::canonicalize_path(startup.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == startup_str),
        "the startup root must be shadowed by an ancestor guard: {args:?}"
    );
    // ... and the anchor is NOT projected back through it.
    assert!(
        !args
            .windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == anchor_str),
        "a guarded anchor must not be re-projected: {args:?}"
    );
    // The sandboxed command cannot reach the host policy file (the guard's
    // sealed tmpfs is not the host), and the host file is unchanged.
    let anchor_file = policy_path.to_string_lossy().into_owned();
    let script = format!(
        "set -e; printf ok > ordinary; if printf relaxed > {}; then exit 70; fi",
        anchor_file
    );
    tool.execute(json!({ "command": script })).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&policy_path).unwrap(),
        "[sandbox]\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_missing_top_level_sibling_fails() {
    // A missing top-level sibling of the policy file (a new `.e-agent`
    // entry) must fail to be created inside the sandbox.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join(".e-agent/worktrees")).unwrap();
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox().unwrap());
    let denied = tool
        .execute(json!({"command": "touch .e-agent/sessions.db 2>&1"}))
        .await;
    assert!(
        denied.is_err(),
        "a missing top-level .e-agent entry must not be creatable: {denied:?}"
    );
    assert!(!temp.path().join(".e-agent/sessions.db").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_symlinks_never_exposed_or_followed() {
    // `.e-agent/escape -> .` and a config.toml symlink pointing at a host
    // secret must neither be exposed nor followed: the projection hides
    // symlinks entirely (they are never projected, never resolved).
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    std::fs::create_dir_all(&ea).unwrap();
    symlink(".", ea.join("escape")).unwrap();
    let secret = temp.path().join("secret.txt");
    std::fs::write(&secret, "TOP-SECRET\n").unwrap();
    symlink(&secret, ea.join("config.toml")).unwrap();
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox().unwrap());
    // Neither symlink is projected as an entry.
    let listing = tool
        .execute(json!({"command": "ls -a .e-agent"}))
        .await
        .unwrap()
        .content;
    assert!(
        !listing.contains("escape") && !listing.contains("config.toml"),
        "symlinks must be hidden by the projection: {listing}"
    );
    // Following the symlink must fail, not expose the secret or traverse.
    let out = tool
        .execute(json!({"command": "cat .e-agent/config.toml 2>&1; cat .e-agent/escape/config.toml 2>&1; true"}))
        .await
        .unwrap()
        .content;
    assert!(
        !out.contains("TOP-SECRET"),
        "a symlinked config.toml must not expose its target: {out}"
    );
    assert!(
        out.contains("No such file"),
        "symlink paths must fail with ENOENT: {out}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_special_files_not_projected() {
    // FIFO/socket top-level entries must not be projected (hidden), and the
    // enumeration must not block on a FIFO.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    std::fs::create_dir_all(&ea).unwrap();
    rustix::fs::mkfifoat(
        rustix::fs::CWD,
        ea.join("pipe").as_path(),
        rustix::fs::Mode::from_bits(0o600).unwrap(),
    )
    .unwrap();
    let _listener = std::os::unix::net::UnixListener::bind(ea.join("sock")).unwrap();
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox().unwrap());
    let out = tool
        .execute(json!({"command": "ls -a .e-agent"}))
        .await
        .unwrap()
        .content;
    assert!(
        !out.contains("pipe") && !out.contains("sock"),
        "special files must be hidden by the projection: {out}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_explicit_ro_and_rw_children() {
    // Explicit descendants under `.e-agent`: an RO child stays read-only
    // and an RW child stays writable, per the final mount policy.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    std::fs::create_dir_all(&ea).unwrap();
    std::fs::write(ea.join("ro-child"), "locked\n").unwrap();
    std::fs::write(ea.join("rw-child"), "initial\n").unwrap();
    let mut sandbox = sandbox().unwrap();
    sandbox.readable_paths = vec![ea.join("ro-child").to_str().unwrap().to_owned()];
    sandbox.writable_paths = vec![ea.join("rw-child").to_str().unwrap().to_owned()];
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox);
    // RO child: readable, not writable.
    let out = tool
        .execute(json!({"command": "cat .e-agent/ro-child"}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("locked"), "{out}");
    let denied = tool
        .execute(json!({"command": "echo x > .e-agent/ro-child 2>&1"}))
        .await;
    assert!(
        denied.is_err(),
        "explicit RO child must reject writes: {denied:?}"
    );
    assert_eq!(
        std::fs::read_to_string(ea.join("ro-child")).unwrap(),
        "locked\n"
    );
    // RW child: writable and host-persistent.
    tool.execute(json!({"command": "echo yes > .e-agent/rw-child"}))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(ea.join("rw-child")).unwrap(),
        "yes\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_writable_worktrees_with_read_only_workspace() {
    // workspace_writable=false stays unchanged: the workspace is read-only,
    // but an explicit writable child inside `.e-agent` remains writable and
    // the config file still cannot be created.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    std::fs::create_dir_all(ea.join("worktrees")).unwrap();
    let mut sandbox = sandbox().unwrap();
    sandbox.workspace_writable = false;
    sandbox.writable_paths = vec![ea.join("worktrees").to_str().unwrap().to_owned()];
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox);
    tool.execute(json!({"command": "echo ok > .e-agent/worktrees/w"}))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(ea.join("worktrees/w")).unwrap(),
        "ok\n"
    );
    // The workspace itself stays read-only.
    let denied = tool
        .execute(json!({"command": "touch top-level-file 2>&1"}))
        .await;
    assert!(denied.is_err(), "workspace must stay read-only: {denied:?}");
    assert!(!temp.path().join("top-level-file").exists());
    // The config file still cannot be created.
    let denied = tool
        .execute(json!({"command": "touch .e-agent/config.toml 2>&1"}))
        .await;
    assert!(
        denied.is_err(),
        "config.toml must not be creatable: {denied:?}"
    );
    assert!(!ea.join("config.toml").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_mount_aliases_cannot_bypass_config() {
    // A writable mount directly onto the policy parent and a readable mount
    // onto the policy file must not project their content over the protected
    // entries, and the writable mount must not allow creating the config.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    std::fs::create_dir_all(ea.join("worktrees")).unwrap();
    std::fs::write(ea.join("worktrees/w"), "real\n").unwrap();
    let decoy = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(decoy.path().join("worktrees")).unwrap();
    std::fs::write(decoy.path().join("config.toml"), "decoy-policy\n").unwrap();
    std::fs::write(decoy.path().join("worktrees/w"), "decoy\n").unwrap();
    let mut sandbox = sandbox().unwrap();
    sandbox.writable_mounts = vec![(
        decoy.path().to_str().unwrap().to_owned(),
        ea.to_str().unwrap().to_owned(),
    )];
    sandbox.readable_mounts = vec![(
        decoy.path().to_str().unwrap().to_owned(),
        ea.join("config.toml").to_str().unwrap().to_owned(),
    )];
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox);
    // The real `.e-agent` content is restored, not the mount source's.
    let out = tool
        .execute(json!({"command": "cat .e-agent/worktrees/w 2>&1; ls -a .e-agent"}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("real"), "{out}");
    assert!(
        !out.contains("decoy"),
        "mount aliases must not project over the policy parent: {out}"
    );
    // The config file stays ENOENT: the writable mount at `.e-agent` cannot
    // create it, and the readable mount onto the config is not created.
    let denied = tool
        .execute(json!({"command": "touch .e-agent/config.toml 2>&1"}))
        .await;
    assert!(
        denied.is_err(),
        "a writable mount alias must not bypass the config protection: {denied:?}"
    );
    assert!(!ea.join("config.toml").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_toctou_pin_binds_old_inode() {
    // Descriptor-pin the projection, THEN swap the pathnames underneath:
    // the sandbox must bind the old inodes, never the swapped-in ones.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    use std::io::Read as _;
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    std::fs::create_dir_all(ea.join("worktrees")).unwrap();
    std::fs::write(ea.join("worktrees/m"), "OLD\n").unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let sandbox = sandbox().unwrap();
    let root_str = workspace.root().to_string_lossy().into_owned();
    let plan =
        super::bash::build_bwrap_plan(&workspace, &sandbox, false, true, &root_str, None).unwrap();
    // Hostile swap after the pin.
    std::fs::rename(&ea, temp.path().join(".e-agent.old")).unwrap();
    std::fs::create_dir_all(ea.join("worktrees")).unwrap();
    std::fs::write(ea.join("worktrees/m"), "NEW\n").unwrap();
    let mut child = super::bash::plan_spawn(
        &plan,
        &[
            std::ffi::OsString::from("/bin/cat"),
            ea.join("worktrees/m").into_os_string(),
        ],
    )
    .unwrap();
    let mut output = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "plan spawn failed: {status:?}");
    assert_eq!(
        output, "OLD\n",
        "a post-pin pathname swap must not rebind the projection"
    );
    assert_eq!(
        std::fs::read_to_string(ea.join("worktrees/m")).unwrap(),
        "NEW\n",
        "the swapped-in host inode must stay untouched"
    );
    std::fs::remove_dir_all(temp.path().join(".e-agent.old")).ok();
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_non_utf8_names_projected_byte_exact() {
    // Non-UTF-8 names must be projected byte-exact, never lossy: the
    // sandbox resolves the exact byte name (bash ANSI-C quoting), which
    // only works if the projection preserved the raw name bytes.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    use std::os::unix::ffi::OsStrExt;
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    std::fs::create_dir_all(&ea).unwrap();
    std::fs::write(
        ea.join(std::ffi::OsStr::from_bytes(b"we\xffird.txt")),
        "byte-exact\n",
    )
    .unwrap();
    std::fs::create_dir(ea.join(std::ffi::OsStr::from_bytes(b"d\xfeir"))).unwrap();
    std::fs::write(
        ea.join(std::ffi::OsStr::from_bytes(b"d\xfeir")).join("f"),
        "nested\n",
    )
    .unwrap();
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox().unwrap());
    let out = tool
        .execute(json!({"command": "cat .e-agent/$'we\\xffird.txt'; cat .e-agent/$'d\\xfeir'/f"}))
        .await
        .unwrap()
        .content;
    assert!(
        out.contains("byte-exact") && out.contains("nested"),
        "non-UTF-8 names must be projected byte-exact: {out}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_execute_only_parent_fails_closed() {
    // An execute-only (mode 0100) policy parent cannot be opened O_RDONLY,
    // so the projection cannot enumerate and rebuild it — but the sandbox
    // (same user) can still open `config.toml` by known filename through
    // the writable workspace bind. Skipping the projection would silently
    // drop the protection, so plan construction must fail closed instead.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    std::fs::create_dir_all(&ea).unwrap();
    std::fs::write(ea.join("config.toml"), "[sandbox]\n").unwrap();
    std::fs::set_permissions(&ea, std::fs::Permissions::from_mode(0o100)).unwrap();
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox().unwrap());
    let result = tool.execute(json!({"command": "echo ran"})).await;
    // Restore permissions so tempdir cleanup can remove the tree.
    std::fs::set_permissions(&ea, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        result.is_err(),
        "an unreadable policy parent must fail closed, not run unprotected: {result:?}"
    );
    assert_eq!(
        std::fs::read_to_string(ea.join("config.toml")).unwrap(),
        "[sandbox]\n",
        "the host config.toml must stay untouched"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_rerooted_worktree_git_stays_read_only() {
    // A subagent rerooted into `.e-agent/worktrees/<name>` has its `.git`
    // under the policy parent. The projection's `--tmpfs .e-agent` plus the
    // top-level writable `worktrees` bind would shadow a `.git` ro-bind
    // installed BEFORE the projection; protect_git must be applied AFTER it
    // so the nested git directory stays read-only.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().to_path_buf();
    let feature = parent.join(".e-agent/worktrees/feature");
    std::fs::create_dir_all(feature.join(".git")).unwrap();
    std::fs::write(feature.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let mut sandbox = sandbox().unwrap();
    sandbox.writable_paths = vec![parent.to_str().unwrap().to_owned()];
    let workspace = Workspace::new(&parent)
        .unwrap()
        .with_external_roots(&sandbox)
        .unwrap()
        .reroot(&feature)
        .unwrap();
    let tool = Bash {
        is_main: false,
        workspace,
        timeout: Some(Duration::from_secs(20)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: true,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // Reading git metadata works (git commands read it).
    let out = tool
        .execute(json!({"command": "cat .git/HEAD"}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("ref: refs/heads/main"), "{out}");
    // Writing must fail even though the rerooted workspace is writable.
    let write = tool
        .execute(json!({"command": "echo corrupted > .git/HEAD 2>&1"}))
        .await;
    assert!(
        write.is_err(),
        "nested .git must stay read-only under the projection: {write:?}"
    );
    let rm = tool.execute(json!({"command": "rm -rf .git 2>&1"})).await;
    assert!(rm.is_err(), "rm -rf nested .git must fail: {rm:?}");
    // The host git directory must be untouched.
    assert_eq!(
        std::fs::read_to_string(feature.join(".git/HEAD")).unwrap(),
        "ref: refs/heads/main\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_rerooted_worktree_git_pointer_stays_read_only() {
    // Same reroot scenario with a linked-worktree `.git` pointer FILE: the
    // pointer must stay read-only under the projection too.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().to_path_buf();
    let feature = parent.join(".e-agent/worktrees/feature");
    std::fs::create_dir_all(&feature).unwrap();
    std::fs::write(
        feature.join(".git"),
        "gitdir: /some/external/main/.git/worktrees/feature\n",
    )
    .unwrap();
    let mut sandbox = sandbox().unwrap();
    sandbox.writable_paths = vec![parent.to_str().unwrap().to_owned()];
    let workspace = Workspace::new(&parent)
        .unwrap()
        .with_external_roots(&sandbox)
        .unwrap()
        .reroot(&feature)
        .unwrap();
    let tool = Bash {
        is_main: false,
        workspace,
        timeout: Some(Duration::from_secs(20)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: true,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    let out = tool
        .execute(json!({"command": "cat .git"}))
        .await
        .unwrap()
        .content;
    assert!(
        out.contains("/some/external/main/.git/worktrees/feature"),
        "{out}"
    );
    let write = tool
        .execute(json!({"command": "echo 'gitdir: /evil' > .git 2>&1"}))
        .await;
    assert!(
        write.is_err(),
        "the nested .git pointer must stay read-only: {write:?}"
    );
    let rm = tool.execute(json!({"command": "rm -f .git 2>&1"})).await;
    assert!(rm.is_err(), "rm of the .git pointer must fail: {rm:?}");
    assert_eq!(
        std::fs::read_to_string(feature.join(".git")).unwrap(),
        "gitdir: /some/external/main/.git/worktrees/feature\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_rerooted_worktree_git_read_only_background_bash() {
    // Background bash inherits protect_git=true; the rerooted worktree's
    // nested .git must stay read-only there too (the projection shadows
    // pre-projection ro-binds in the background task the same way).
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().to_path_buf();
    let feature = parent.join(".e-agent/worktrees/feature");
    std::fs::create_dir_all(feature.join(".git")).unwrap();
    std::fs::write(feature.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let mut sandbox = sandbox().unwrap();
    sandbox.writable_paths = vec![parent.to_str().unwrap().to_owned()];
    let workspace = Workspace::new(&parent)
        .unwrap()
        .with_external_roots(&sandbox)
        .unwrap()
        .reroot(&feature)
        .unwrap();
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut bash = Bash {
        is_main: false,
        workspace,
        timeout: Some(Duration::from_secs(20)),
        sender: None,
        background: BackgroundTasks::new(
            Some(Duration::from_secs(30 * 60)),
            SandboxPolicy::fixed(Some(sandbox.clone())),
        ),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: true,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    bash.set_event_sender(sender);
    let start = bash
        .execute(json!({"command": "echo corrupted > .git/HEAD 2>&1", "background": true}))
        .await
        .unwrap()
        .content;
    assert!(start.starts_with("started background task"), "{start}");
    // Give it time to run and fail.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        std::fs::read_to_string(feature.join(".git/HEAD")).unwrap(),
        "ref: refs/heads/main\n",
        "background bash must not corrupt the nested .git"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_descendants_depth_sorted_ro_parent_rw_child() {
    // Explicit descendants must bind ancestor-first, descendant-last:
    // `readable_paths=[.../cache/sub]` + `writable_paths=[.../cache/sub/build]`
    // collected in that group order would bind the deeper RW child first and
    // let the shallower RO parent stack over (shadow) it.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    std::fs::create_dir_all(ea.join("cache/sub/build")).unwrap();
    let mut sandbox = sandbox().unwrap();
    sandbox.readable_paths = vec![ea.join("cache/sub").to_str().unwrap().to_owned()];
    sandbox.writable_paths = vec![ea.join("cache/sub/build").to_str().unwrap().to_owned()];
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox);
    // The RW child under an RO parent is writable and host-persistent.
    let out = tool
        .execute(json!({"command": "echo yes > .e-agent/cache/sub/build/w && cat .e-agent/cache/sub/build/w"}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("yes"), "{out}");
    assert_eq!(
        std::fs::read_to_string(ea.join("cache/sub/build/w")).unwrap(),
        "yes\n"
    );
    // The RO parent itself stays read-only.
    let denied = tool
        .execute(json!({"command": "touch .e-agent/cache/sub/denied 2>&1"}))
        .await;
    assert!(
        denied.is_err(),
        "the RO parent must reject writes: {denied:?}"
    );
    assert!(!ea.join("cache/sub/denied").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_descendants_depth_sorted_ro_parent_rw_child_mount_alias() {
    // Path/mount alias mix: a readable MOUNT alias onto the RO parent plus a
    // writable PATH child. Collection order (paths before mounts) alone
    // would bind the RW child first and let the RO alias parent shadow it.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let ea = temp.path().join(".e-agent");
    // The mountpoint for the RO alias parent must already exist: bwrap
    // cannot mkdir through the tmpfs'd `.e-agent` to create it.
    std::fs::create_dir_all(ea.join("cache/sub/build")).unwrap();
    let ro_src = tempfile::tempdir().unwrap();
    std::fs::write(ro_src.path().join("locked"), "locked\n").unwrap();
    std::fs::create_dir(ro_src.path().join("build")).unwrap();
    let mut sandbox = sandbox().unwrap();
    sandbox.readable_mounts = vec![(
        ro_src.path().to_str().unwrap().to_owned(),
        ea.join("cache/sub").to_str().unwrap().to_owned(),
    )];
    sandbox.writable_paths = vec![ea.join("cache/sub/build").to_str().unwrap().to_owned()];
    let tool = policy_bash(Workspace::new(temp.path()).unwrap(), sandbox);
    // The RO alias parent shows the alias source, read-only.
    let out = tool
        .execute(json!({"command": "cat .e-agent/cache/sub/locked"}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("locked"), "{out}");
    let denied = tool
        .execute(json!({"command": "touch .e-agent/cache/sub/denied 2>&1"}))
        .await;
    assert!(
        denied.is_err(),
        "the aliased RO parent must reject writes: {denied:?}"
    );
    // The RW child under the aliased RO parent stays writable: the child
    // bind must be installed after (stack above) the RO alias parent.
    let out = tool
        .execute(json!({"command": "echo yes > .e-agent/cache/sub/build/w && cat .e-agent/cache/sub/build/w"}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("yes"), "{out}");
    assert_eq!(
        std::fs::read_to_string(ea.join("cache/sub/build/w")).unwrap(),
        "yes\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_descendant_source_swapped_to_fifo_fails_closed() {
    // Between config resolution and plan construction the configured
    // descendant source is replaced by a FIFO (or socket): O_PATH still
    // opens it, so the pinned fd must be fstat-checked — only regular
    // files/directories may be projected; anything else fails closed.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let build = |make_special: &dyn Fn(&std::path::Path)| {
        let temp = tempfile::tempdir().unwrap();
        let ea = temp.path().join(".e-agent");
        std::fs::create_dir_all(ea.join("cache")).unwrap();
        let pinned = ea.join("cache/pinned");
        std::fs::create_dir(&pinned).unwrap();
        let mut sandbox = sandbox().unwrap();
        sandbox.writable_paths = vec![pinned.to_str().unwrap().to_owned()];
        // Config resolution: capabilities are opened from the regular dir.
        let workspace = Workspace::new(temp.path())
            .unwrap()
            .with_external_roots(&sandbox)
            .unwrap();
        // Hostile swap BEFORE plan construction.
        std::fs::remove_dir(&pinned).unwrap();
        make_special(&pinned);
        let root_str = temp.path().to_string_lossy().into_owned();
        super::bash::build_bwrap_plan(&workspace, &sandbox, false, true, &root_str, None)
    };
    let fifo_err = match build(&|path| {
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            path,
            rustix::fs::Mode::from_bits(0o600).unwrap(),
        )
        .unwrap();
    }) {
        Ok(_) => panic!("a FIFO descendant source must fail closed"),
        Err(err) => err,
    };
    assert!(
        fifo_err.contains("regular file or directory"),
        "a FIFO descendant source must fail closed: {fifo_err}"
    );
    let sock_err = match build(&|path| {
        let _listener = std::os::unix::net::UnixListener::bind(path).unwrap();
    }) {
        Ok(_) => panic!("a socket descendant source must fail closed"),
        Err(err) => err,
    };
    assert!(
        sock_err.contains("regular file or directory"),
        "a socket descendant source must fail closed: {sock_err}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_policy_anchor_filtered_alias_is_projected_and_restored() {
    // A configured alias whose destination lies DEEPER under the policy parent
    // is filtered from the generic mount loop and must be restored by the
    // projection from its own source. The fixture is explicitly under `/tmp`
    // and the workspace is rerooted into a different authorized root, so the
    // implicit host `/tmp` bind is what exposes the workspace's REAL policy
    // anchor (no ancestor guard shadows it).
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let startup = tempfile::Builder::new()
        .prefix("e-agent-anchor-")
        .tempdir_in("/tmp")
        .unwrap();
    let grant = tempfile::Builder::new()
        .prefix("e-agent-grant-")
        .tempdir_in("/tmp")
        .unwrap();
    let source = tempfile::Builder::new()
        .prefix("e-agent-source-")
        .tempdir_in("/tmp")
        .unwrap();
    let child = grant.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let policy_dir = startup.path().join(".e-agent");
    // Top-level host child (bound per policy) and the alias destination deeper
    // below it, so the projection has to restore the alias itself.
    std::fs::create_dir_all(policy_dir.join("cache")).unwrap();
    let policy_path = policy_dir.join("config.toml");
    std::fs::write(&policy_path, "[sandbox]\n").unwrap();
    std::fs::write(source.path().join("marker.txt"), "restored\n").unwrap();
    let mut sandbox = sandbox().unwrap();
    sandbox.writable_paths = vec![grant.path().to_string_lossy().into_owned()];
    sandbox.writable_mounts = vec![(
        source.path().to_string_lossy().into_owned(),
        policy_dir.join("cache/deep").to_string_lossy().into_owned(),
    )];
    let workspace = Workspace::new(startup.path())
        .unwrap()
        .with_external_roots(&sandbox)
        .unwrap()
        .reroot(&child)
        .unwrap();
    // The projection protects the workspace's REAL anchor.
    let anchor = crate::canonicalize_path(workspace.policy_anchor().parent().unwrap()).unwrap();
    let anchor_str = anchor.to_string_lossy().into_owned();
    assert_eq!(
        anchor,
        crate::canonicalize_path(&policy_dir).unwrap(),
        "the fixture must project the workspace's own policy anchor"
    );
    let tool = policy_bash(workspace, sandbox);
    let args = tool
        .dispatch_args("true")
        .unwrap()
        .expect("the plan builds");
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == anchor_str)
            && args
                .windows(2)
                .any(|w| w[0] == "--remount-ro" && w[1] == anchor_str),
        "the filtered alias's parent must be projected: {args:?}"
    );
    // The alias source is really restored at its destination (a host-created
    // empty directory would not carry the marker), and the policy file itself
    // is not writable.
    let marker = anchor.join("cache/deep/marker.txt");
    let script = format!(
        "set -e; grep -qx restored {marker}; if printf relaxed > {policy}; then exit 70; fi",
        marker = marker.display(),
        policy = policy_path.display()
    );
    tool.execute(json!({ "command": script }))
        .await
        .expect("the alias is restored and the policy file is not writable");
    assert_eq!(
        std::fs::read_to_string(&policy_path).unwrap(),
        "[sandbox]\n"
    );
}

#[cfg(unix)]
#[test]
fn sandbox_implicit_tmp_bind_has_lowest_precedence() {
    // The implicit `--bind /tmp /tmp` is mounted FIRST, so an explicit
    // read-only `/tmp` wins over it. Rerooted delegate (its anchor is outside
    // the session root and the anchor's parent does not exist): the sandbox
    // therefore cannot create the policy parent, so the plan must not create it
    // agent-side and must not project it. The earlier code considered the
    // implicit bind LAST, let it override the explicit read-only entry, and
    // created + projected the parent.
    let startup = tempfile::Builder::new()
        .prefix("e-agent-anchor-")
        .tempdir_in("/tmp")
        .unwrap();
    let grant = tempfile::Builder::new()
        .prefix("e-agent-grant-")
        .tempdir_in("/tmp")
        .unwrap();
    let policy = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        writable_paths: vec![grant.path().to_string_lossy().into_owned()],
        readable_paths: vec!["/tmp".to_owned()],
        ..crate::config::Sandbox::default()
    };
    let workspace = Workspace::new(startup.path())
        .unwrap()
        .with_external_roots(&policy)
        .unwrap()
        .reroot(grant.path())
        .unwrap();
    let bash = policy_bash(workspace, policy);
    let args = bash
        .dispatch_args("true")
        .unwrap()
        .expect("the plan builds");
    let anchor = crate::canonicalize_path(startup.path())
        .unwrap()
        .join(".e-agent");
    let anchor_str = anchor.to_string_lossy().into_owned();
    assert!(
        !args
            .windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == anchor_str),
        "an explicit read-only /tmp must not be overridden by the implicit bind: {args:?}"
    );
    assert!(
        !startup.path().join(".e-agent").exists(),
        "the policy parent must not be created when it is not creatable inside"
    );
}

#[cfg(unix)]
#[test]
fn sandbox_policy_anchor_filtered_top_level_alias_fails_closed() {
    // A filtered alias at a DIRECT child of the policy parent cannot be
    // restored: the projection rebuilds top-level children from the host
    // directory by name, so the configured source would be silently replaced
    // by the host entry (or dropped). Reject the plan instead of binding the
    // wrong inode.
    let workspace_dir = tempfile::Builder::new()
        .prefix("e-agent-anchor-")
        .tempdir_in("/tmp")
        .unwrap();
    let source = tempfile::Builder::new()
        .prefix("e-agent-source-")
        .tempdir_in("/tmp")
        .unwrap();
    let policy_dir = workspace_dir.path().join(".e-agent");
    std::fs::create_dir_all(&policy_dir).unwrap();
    std::fs::write(policy_dir.join("config.toml"), "[sandbox]\n").unwrap();
    let policy = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        writable_mounts: vec![(
            source.path().to_string_lossy().into_owned(),
            policy_dir.join("alias").to_string_lossy().into_owned(),
        )],
        ..crate::config::Sandbox::default()
    };
    let bash = policy_bash(Workspace::new(workspace_dir.path()).unwrap(), policy);
    let error = bash
        .dispatch_args("true")
        .expect_err("a filtered top-level alias must fail closed");
    assert!(
        error.contains("direct child of the sandbox policy parent"),
        "{error}"
    );
}

#[tokio::test]
async fn sandbox_ro_parent_allows_rw_child_override() {
    let Some(mut sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let parent = tempfile::tempdir().unwrap();
    let child = parent.path().join("child");
    std::fs::create_dir(&child).unwrap();
    sandbox.readable_paths = vec![parent.path().to_str().unwrap().to_owned()];
    sandbox.writable_paths = vec![child.to_str().unwrap().to_owned()];
    let temp = tempfile::tempdir().unwrap();
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    tool.execute(json!({"command": format!("touch '{}/yes'", child.display())}))
        .await
        .unwrap();
    assert!(
        tool.execute(json!({"command": format!("touch '{}/no'", parent.path().display())}))
            .await
            .is_err()
    );
    assert!(child.join("yes").exists());
    assert!(!parent.path().join("no").exists());
}

#[tokio::test]
async fn sandbox_extra_writable_and_readable_paths() {
    let Some(mut sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    // A "cache" dir outside the workspace (like ~/.cargo or a shared
    // target disk) and a read-only data dir.
    let cache = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join("info.txt"), "data").unwrap();
    sandbox.writable_paths = vec![cache.path().to_string_lossy().into_owned()];
    sandbox.readable_paths = vec![data.path().to_string_lossy().into_owned()];

    let temp = tempfile::tempdir().unwrap();
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    let cache_path = cache.path().to_string_lossy().into_owned();
    let data_path = data.path().to_string_lossy().into_owned();
    // Writable path: read + write.
    tool.execute(json!({"command": format!("echo cached > '{cache_path}/entry'")}))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(cache.path().join("entry")).unwrap(),
        "cached\n"
    );
    // Readable path: readable but NOT writable.
    let out = tool
        .execute(json!({"command": format!("cat '{data_path}/info.txt'")}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("data"), "{out}");
    let write = tool
        .execute(json!({"command": format!("touch '{data_path}/nope' 2>&1")}))
        .await;
    assert!(write.is_err(), "readable path must reject writes");
    assert!(!data.path().join("nope").exists());
}

#[tokio::test]
async fn sandbox_protects_workspace_git_directory() {
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    // Create a workspace with a real-looking .git directory.
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join(".git")).unwrap();
    std::fs::write(temp.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: true,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // Reading .git/HEAD must succeed (git commands read metadata).
    let out = tool
        .execute(json!({"command": "cat .git/HEAD"}))
        .await
        .unwrap()
        .content;
    assert!(out.contains("ref: refs/heads/main"), "{out}");
    // Writing to any file under .git must fail (read-only bind).
    let write = tool
        .execute(json!({"command": "echo corrupted > .git/HEAD 2>&1"}))
        .await;
    assert!(write.is_err(), "write to .git must be rejected: {write:?}");
    // Removing the .git directory must also fail.
    let rm = tool.execute(json!({"command": "rm -rf .git 2>&1"})).await;
    assert!(rm.is_err(), "rm -rf .git must be rejected: {rm:?}");
    // The host .git must be untouched.
    assert_eq!(
        std::fs::read_to_string(temp.path().join(".git/HEAD")).unwrap(),
        "ref: refs/heads/main\n"
    );
}

#[tokio::test]
async fn sandbox_protects_workspace_git_file_linked_worktree() {
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    // Simulate a linked-worktree worktree: .git is a file containing
    // a gitdir pointer to the main repo (outside the sandbox).
    let temp = tempfile::tempdir().unwrap();
    let gitdir = "/some/external/main/.git/worktrees/feature";
    std::fs::write(temp.path().join(".git"), format!("gitdir: {gitdir}\n")).unwrap();
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: true,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // Reading the .git pointer must succeed.
    let out = tool
        .execute(json!({"command": "cat .git"}))
        .await
        .unwrap()
        .content;
    assert!(out.contains(gitdir), "{out}");
    // Overwriting or deleting the .git file must fail.
    let write = tool
        .execute(json!({"command": "echo 'gitdir: /evil' > .git 2>&1"}))
        .await;
    assert!(
        write.is_err(),
        "overwrite .git pointer must be rejected: {write:?}"
    );
    let rm = tool.execute(json!({"command": "rm -f .git 2>&1"})).await;
    assert!(rm.is_err(), "rm .git pointer must be rejected: {rm:?}");
    // Verify the host .git pointer is intact.
    assert_eq!(
        std::fs::read_to_string(temp.path().join(".git")).unwrap(),
        format!("gitdir: {gitdir}\n")
    );
}

#[tokio::test]
async fn sandbox_mounts_systemd_resolve_when_present() {
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // Check whether /run/systemd/resolve exists on this host.
    let host_has_resolve = std::path::Path::new("/run/systemd/resolve").exists();
    // Inside the sandbox /run should be visible only when systemd-resolve
    // was mounted. The directory itself should either exist and be readable
    // or not exist at all.
    let out = tool
        .execute(json!({"command": "test -d /run/systemd/resolve && echo PRESENT || echo ABSENT"}))
        .await
        .unwrap()
        .content;
    if host_has_resolve {
        assert!(
            out.contains("PRESENT"),
            "/run/systemd/resolve should be mounted when host has it; output: {out}"
        );
        // The stub-resolv.conf should also be readable.
        let contents = tool
            .execute(json!({"command": "cat /run/systemd/resolve/stub-resolv.conf 2>&1 || true"}))
            .await
            .unwrap()
            .content;
        assert!(
            contents.contains("nameserver"),
            "stub-resolv.conf should contain a nameserver; output: {contents}"
        );
    } else {
        assert!(
            out.contains("ABSENT"),
            "/run/systemd/resolve should NOT exist when host lacks it; output: {out}"
        );
    }
}

#[tokio::test]
async fn sandbox_cat_etc_resolv_conf_works() {
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // /etc/resolv.conf is always mounted (--ro-bind-try). Its contents
    // depend on the host config; we just check it is readable.
    let out = tool
        .execute(json!({"command": "cat /etc/resolv.conf 2>&1 || true"}))
        .await
        .unwrap()
        .content;
    if std::path::Path::new("/etc/resolv.conf").exists() {
        // On hosts with systemd-resolved the symlink target may or may not
        // be reachable. We only assert the file itself is present (the
        // symlink target is covered by sandbox_mounts_systemd_resolve).
        assert!(
            !out.contains("No such file"),
            "/etc/resolv.conf should be readable; output: {out}"
        );
    } else {
        // Host without /etc/resolv.conf (unusual) – skip assertion.
        eprintln!("host has no /etc/resolv.conf; skipping content check");
    }
}

#[tokio::test]
async fn sandbox_dns_resolution_live_smoke() {
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(15)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // Live DNS resolution: this is a network-dependent smoke test.
    // Skip if /run/systemd/resolve does not exist on the host (no
    // systemd-resolved) or if basic connectivity prerequisites are
    // absent. Use getent hosts (glibc) which respects /etc/nsswitch.conf.
    let host_has_resolve = std::path::Path::new("/run/systemd/resolve").exists();
    if !host_has_resolve {
        eprintln!("host has no /run/systemd/resolve; skipping live DNS smoke test");
        return;
    }
    // First verify that the resolver stub is reachable inside the sandbox.
    let stub_ok = tool
        .execute(json!({"command": "cat /run/systemd/resolve/stub-resolv.conf 2>&1"}))
        .await;
    match stub_ok {
        Ok(out) if out.content.contains("nameserver") => { /* proceed */ }
        Ok(out) => {
            eprintln!(
                "stub-resolv.conf reachable but no nameserver line: {}",
                out.content
            );
            return;
        }
        Err(e) => {
            eprintln!("stub-resolv.conf not reachable inside sandbox: {e}");
            return;
        }
    }
    // Try resolving github.com (commonly available public host).
    let result = tool
            .execute(json!({"command": "getent hosts github.com 2>&1 || nslookup github.com 2>&1 || host github.com 2>&1 || dig +short github.com 2>&1"}))
            .await;
    match result {
        Ok(out) => {
            let trimmed = out.content.trim();
            if trimmed.is_empty()
                || trimmed.contains("not found")
                || trimmed.contains("NXDOMAIN")
                || trimmed.contains("SERVFAIL")
            {
                eprintln!(
                    "DNS resolution returned no result (external network issue): {}",
                    out.content
                );
            } else {
                assert!(
                    trimmed.contains("github.com") || trimmed.contains('.'),
                    "expected resolved address but got: {}",
                    out.content
                );
            }
        }
        Err(e) => {
            eprintln!("DNS resolution command failed (external network issue): {e}");
        }
    }
}

#[tokio::test]
async fn completed_background_tasks_leave_the_running_registry() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));
    for id in 1..=8 {
        assert!(
            bash.execute(json!({"command": "true", "background": true}))
                .await
                .unwrap()
                .content
                .starts_with(&format!("started background task {id}:"))
        );
    }
    for _ in 0..8 {
        receiver.recv().await.unwrap();
    }
    assert!(bash.background.running().is_empty());
    assert!(
        bash.execute(json!({"command": "true", "background": true}))
            .await
            .unwrap()
            .content
            .starts_with("started background task 9:")
    );
}

/// Background bash trace metadata: exit 0 / exit 3 / signal-killed record
/// the structured exit_code/signal/status on the completion event, with a
/// positive duration and a present started_at. The model-visible output
/// text ("exit code: N" / "exit code: signal") is unchanged — the
/// structured fields ride along as metadata.
#[tokio::test]
async fn background_bash_completion_carries_exit_trace() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(30));

    // exit 0 → status "completed", exit_code 0, no signal.
    bash.execute(json!({"command": "true", "background": true}))
        .await
        .unwrap();
    match receiver.recv().await.unwrap() {
        AgentEvent::BackgroundCompleted {
            output,
            exit_code,
            signal,
            status,
            kind,
            cancellation_source,
            started_at_ms,
            duration_ms,
            ..
        } => {
            assert!(output.starts_with("exit code: 0\n"), "{output}");
            assert_eq!(exit_code, Some(0));
            assert_eq!(signal, None);
            assert_eq!(status.as_deref(), Some("completed"));
            assert_eq!(kind.as_deref(), Some("bash"));
            assert_eq!(cancellation_source, None);
            assert!(started_at_ms.is_some(), "started_at_ms must be present");
            assert!(
                duration_ms.is_some_and(|ms| ms > 0),
                "duration_ms must be positive, got {duration_ms:?}"
            );
        }
        other => panic!("expected BackgroundCompleted, got {other:?}"),
    }

    // exit 3 → status "failed", exit_code 3.
    bash.execute(json!({"command": "exit 3", "background": true}))
        .await
        .unwrap();
    match receiver.recv().await.unwrap() {
        AgentEvent::BackgroundCompleted {
            output,
            exit_code,
            signal,
            status,
            kind,
            duration_ms,
            cancellation_source,
            ..
        } => {
            assert!(output.starts_with("exit code: 3\n"), "{output}");
            assert_eq!(exit_code, Some(3));
            assert_eq!(signal, None);
            assert_eq!(status.as_deref(), Some("failed"));
            assert_eq!(kind.as_deref(), Some("bash"));
            assert_eq!(cancellation_source, None);
            assert!(duration_ms.is_some_and(|ms| ms > 0));
        }
        other => panic!("expected BackgroundCompleted, got {other:?}"),
    }

    // SIGTERM self-kill → status "killed", no exit code, signal name.
    bash.execute(json!({"command": "kill -TERM $$", "background": true}))
        .await
        .unwrap();
    match receiver.recv().await.unwrap() {
        AgentEvent::BackgroundCompleted {
            output,
            exit_code,
            signal,
            status,
            kind,
            cancellation_source,
            ..
        } => {
            assert!(output.starts_with("exit code: signal\n"), "{output}");
            assert_eq!(exit_code, None, "signal death has no exit code");
            assert_eq!(signal.as_deref(), Some("SIGTERM"));
            assert_eq!(status.as_deref(), Some("killed"));
            assert_eq!(kind.as_deref(), Some("bash"));
            assert_eq!(cancellation_source, None);
        }
        other => panic!("expected BackgroundCompleted, got {other:?}"),
    }
}

#[tokio::test]
async fn background_timeout_is_delivered_as_completion() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(1));
    // Delay PID publication itself by 300 ms inside the registry's actual command.
    bash.execute(
        json!({"command": "sleep 0.3; sleep 30 & echo $! > child.pid; wait", "background": true}),
    )
    .await
    .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        event,
        AgentEvent::BackgroundCompleted {
            output,
            cancellation_source: Some(crate::agent::CancellationSource::System),
            ..
        } if output.contains("timed out")
    ));
    let pid = std::fs::read_to_string(temp.path().join("child.pid")).unwrap();
    let pid = pid.trim().parse::<u32>().expect("child PID is numeric");
    assert!(pid > 0, "child PID must be nonzero");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !std::process::Command::new("/bin/kill")
            .arg("-0")
            .arg(pid.to_string())
            .status()
            .unwrap()
            .success()
    );
}

/// The registry's explicit cancellation latch is the first accepted source
/// and wins over any exit-slot mark the work wrote — the merge order
/// `completion_trace` documents (`registry.or(exit slot)`). Delegate
/// durable-start-record failures rely on this: their system mark must never
/// override a user/agent cancel that already latched.
async fn marked_task_cancelled_as(source: crate::agent::CancellationSource) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
    background.set_event_sender(sender);

    // Cancel-target wrapper (like a delegate task): it stays in the
    // registry until its work exits, so the cancel latches after the mark.
    let marked = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let exit_slot = new_exit_slot();
    let work_exit = exit_slot.clone();
    let work_marked = marked.clone();
    let work_release = release.clone();
    let id_slot: Arc<std::sync::Mutex<Option<u64>>> = Arc::new(std::sync::Mutex::new(None));
    let hook_slot = id_slot.clone();
    let target = tokio::spawn(std::future::pending::<()>());
    background
        .spawn_with_id_target(
            background.sender.lock().unwrap().clone(),
            "mark-then-cancel".into(),
            None,
            None,
            None,
            exit_slot,
            Some(target.abort_handle()),
            move |id| *hook_slot.lock().unwrap() = Some(id),
            move || {
                let (work_exit, work_marked, work_release) = (work_exit, work_marked, work_release);
                async move {
                    work_exit.lock().unwrap().cancellation_source =
                        Some(crate::agent::CancellationSource::System);
                    work_marked.notify_one();
                    work_release.notified().await;
                    "aborted work".into()
                }
            },
        )
        .expect("cancel-target task starts");
    let id = id_slot.lock().unwrap().expect("task id assigned");
    marked.notified().await;
    assert!(
        background.cancel_with_source(id, source).is_some(),
        "the explicit cancel is accepted while the work is parked"
    );
    release.notify_one();
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("completion after the work exits")
        .unwrap();
    match event {
        AgentEvent::BackgroundCompleted {
            cancellation_source,
            ..
        } => assert_eq!(
            cancellation_source,
            Some(source),
            "the registry latch must win over the exit-slot System mark"
        ),
        other => panic!("expected BackgroundCompleted, got {other:?}"),
    }
}

#[tokio::test]
async fn explicit_registry_cancel_source_wins_over_exit_slot_mark() {
    // User (the web DELETE) and Agent (the cancel tool) both latch.
    marked_task_cancelled_as(crate::agent::CancellationSource::User).await;
    marked_task_cancelled_as(crate::agent::CancellationSource::Agent).await;
}

#[tokio::test]
async fn background_without_timeout_runs_to_completion() {
    let temp = tempfile::tempdir().unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut bash = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(30)),
        sender: None,
        // None = no timeout: a command sleeping past any small budget must
        // still complete normally instead of being killed.
        background: BackgroundTasks::new(None, SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    bash.set_event_sender(sender.clone());
    bash.background.set_event_sender(sender);
    bash.execute(json!({"command": "sleep 2; echo done", "background": true}))
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(10), receiver.recv())
        .await
        .expect("background task without timeout never completed")
        .unwrap();
    assert!(matches!(
        event,
        AgentEvent::BackgroundCompleted { output, .. }
            if output.contains("done") && !output.contains("timed out")
    ));
}

#[tokio::test]
async fn background_task_output_is_visible_while_running() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, _receiver) = background_bash(&temp, Duration::from_secs(10));
    bash.execute(json!({
        "command": "echo hello; sleep 30",
        "background": true
    }))
    .await
    .unwrap();
    let mut saw = String::new();
    for _ in 0..50 {
        let running = bash.background.running();
        assert_eq!(running.len(), 1);
        // The snapshot carries the FULL command, not the truncated label.
        assert_eq!(
            running[0].full_command.as_deref(),
            Some("echo hello; sleep 30")
        );
        saw = String::from_utf8_lossy(&running[0].output).into_owned();
        if saw.contains("hello") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(saw.contains("hello"), "output slot never filled: {saw:?}");
}

#[tokio::test]
async fn background_snapshot_keeps_full_command_beyond_truncated_label() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));
    // Longer than the 100-char label preview: the label must be truncated
    // while full_command keeps the entire command for the detail view.
    let command = format!(
        "echo {}; sleep 30",
        "abcdefghijklmnopqrstuvwxyz0123456789".repeat(10)
    );
    assert!(command.len() > 100);
    bash.execute(json!({
        "command": command.clone(),
        "background": true
    }))
    .await
    .unwrap();
    let running = bash.background.running();
    assert_eq!(running.len(), 1);
    assert_ne!(
        running[0].label, command,
        "label must stay preview-truncated"
    );
    assert!(
        running[0].label.contains('\u{2026}'),
        "label shows ellipsis"
    );
    assert_eq!(running[0].full_command.as_deref(), Some(command.as_str()));
    bash.background
        .cancel_with_source(running[0].id, crate::agent::CancellationSource::System);
    let _ = tokio::time::timeout(Duration::from_millis(100), receiver.recv()).await;
}

#[tokio::test]
async fn background_title_labels_task_but_keeps_full_command() {
    let temp = tempfile::tempdir().unwrap();
    let (mut bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));
    bash.owner_session = Some("title-owner".into());
    let background = bash.background.clone();
    let tasks = GetBackgroundTasks::new(background.clone(), None, None);
    let command = format!("printf done; sleep 0.05 # {}", "long-command-".repeat(20));
    let title = format!("  compile\n\t{}  ", "long-title-".repeat(10));
    let normalized_title = format!("compile {}", "long-title-".repeat(10));

    let started = bash
        .execute(json!({
            "command": command,
            "background": true,
            "title": title
        }))
        .await
        .unwrap();
    assert!(started.background_started);
    assert_eq!(
        started.content,
        format!("started background task 1: {normalized_title}"),
        "the receipt is the whole tool result; the reminder is a separate Notice"
    );
    assert!(!started.content.contains(BACKGROUND_REMINDER));

    let running = background.running();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].label, normalized_title);
    assert_eq!(running[0].owner_session.as_deref(), Some("title-owner"));
    assert_eq!(running[0].full_command.as_deref(), Some(command.as_str()));
    assert_eq!(
        tasks.execute(json!({})).await.unwrap().content,
        format!(
            "1 background task(s) running:\n#1: {normalized_title} (bash)\n    command: {command}"
        )
    );

    let event = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("timeout waiting for completion")
        .unwrap();
    assert!(matches!(
        event,
        AgentEvent::BackgroundCompleted { label: Some(label), output, .. }
            if label == normalized_title && output.contains("done")
    ));
}

#[tokio::test]
async fn background_title_blank_falls_back_and_fast_foreground_is_not_listed() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));

    assert!(
        bash.execute(json!({"command": "true", "background": true, "title": 1}))
            .await
            .unwrap_err()
            .contains("`title` must be a string")
    );
    assert!(
        bash.execute(json!({"command": "printf foreground", "title": "ignored"}))
            .await
            .unwrap()
            .content
            .contains("foreground")
    );
    assert!(bash.background.running().is_empty());

    // An omitted or blank title keeps the legacy command-preview label.
    let started = bash
        .execute(json!({"command": "sleep 30", "background": true, "title": "  \n\t "}))
        .await
        .unwrap();
    assert!(started.background_started);
    assert_eq!(started.content, "started background task 2: sleep 30");
    assert!(!started.content.contains(BACKGROUND_REMINDER));
    assert_eq!(bash.background.running()[0].label, "sleep 30");
    assert_eq!(
        bash.background
            .cancel_with_source(2, crate::agent::CancellationSource::System)
            .as_deref(),
        Some("sleep 30")
    );
    let _ = tokio::time::timeout(Duration::from_secs(5), receiver.recv()).await;
}

#[tokio::test]
async fn explicit_background_and_detached_modes_keep_delivery_contracts() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut events) = background_bash(&temp, Duration::from_secs(30));
    let receipt = bash
        .execute(json!({"command":"printf bg", "background":true}))
        .await
        .unwrap();
    assert!(
        receipt.background_started,
        "a non-detached background launch qualifies"
    );
    assert!(receipt.content.starts_with("started background task 1:"));
    assert!(!receipt.content.contains(BACKGROUND_REMINDER));
    assert!(events.recv().await.is_some());
    assert!(events.try_recv().is_err());
    let detached = bash
        .execute(json!({"command":"printf detached", "background":true, "detached":true}))
        .await
        .unwrap();
    assert!(
        !detached.background_started,
        "a detached launch never delivers a completion, so it carries no reminder"
    );
    assert!(detached.content.starts_with("started background task 2:"));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), events.recv())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn background_launch_failure_reports_no_started_flag() {
    // No delivery sender: `start_with_sender` fails closed. A failed launch is
    // an `Err` (never a `ToolOutput`), so it cannot mark background work as
    // started and cannot trigger the runner's reminder.
    let temp = tempfile::tempdir().unwrap();
    let bash = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(None, SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    let error = bash
        .execute(json!({"command": "sleep 30", "background": true}))
        .await
        .unwrap_err();
    assert_eq!(error, "background task delivery is unavailable");
    assert!(bash.background.running().is_empty());
}

#[tokio::test]
async fn cancel_kills_the_process_group() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, _receiver) = background_bash(&temp, Duration::from_secs(30));
    bash.execute(json!({
        "command": "sleep 30 & echo $! > child.pid; wait",
        "background": true
    }))
    .await
    .unwrap();
    let id = bash.background.running()[0].id;
    for _ in 0..50 {
        if temp.path().join("child.pid").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let pid = std::fs::read_to_string(temp.path().join("child.pid")).unwrap();
    let label = bash
        .background
        .cancel_with_source(id, crate::agent::CancellationSource::System)
        .unwrap();
    assert!(label.contains("sleep 30"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(bash.background.running().is_empty());
    assert!(
        !std::process::Command::new("/bin/kill")
            .arg("-0")
            .arg(pid.trim())
            .status()
            .unwrap()
            .success(),
        "background child survived cancel"
    );
}

#[tokio::test]
async fn get_background_tasks_lists_running_tasks() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));
    let background = bash.background.clone();
    let tool = GetBackgroundTasks::new(background.clone(), None, None);

    // No tasks running initially.
    assert_eq!(
        tool.execute(json!({})).await.unwrap().content,
        "No background tasks running."
    );

    // Start a background task (id=1).
    bash.execute(json!({"command": "echo hello; sleep 30", "background": true}))
        .await
        .unwrap();
    let mut tasks = background.running();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, 1);
    assert_eq!(tasks[0].kind, "bash");

    // The tool reports the running task with correct id, label, and role,
    // plus the full command on its own continuation line (the label is the
    // same here because the command is short — see the long-command test
    // below for the truncated-label case).
    let output = tool.execute(json!({})).await.unwrap().content;
    assert_eq!(
        output,
        "1 background task(s) running:\n#1: echo hello; sleep 30 (bash)\n    command: echo hello; sleep 30"
    );

    // Start a second background task (id=2).
    bash.execute(json!({"command": "echo world; sleep 30", "background": true}))
        .await
        .unwrap();
    tasks = background.running();
    assert_eq!(tasks.len(), 2);

    // Both tasks display with their actual ids, not list positions.
    let output = tool.execute(json!({})).await.unwrap().content;
    assert_eq!(
        output,
        "2 background task(s) running:\n#1: echo hello; sleep 30 (bash)\n    command: echo hello; sleep 30\n#2: echo world; sleep 30 (bash)\n    command: echo world; sleep 30"
    );

    // Cancel the first task (id=1).
    background.cancel_with_source(1, crate::agent::CancellationSource::System);
    let _ = tokio::time::timeout(Duration::from_millis(100), receiver.recv()).await;

    // The remaining task (id=2) still shows as #2, NOT renumbered to #1.
    let output = tool.execute(json!({})).await.unwrap().content;
    assert_eq!(
        output,
        "1 background task(s) running:\n#2: echo world; sleep 30 (bash)\n    command: echo world; sleep 30"
    );

    // Cleanup.
    background.cancel_with_source(2, crate::agent::CancellationSource::System);
    let _ = tokio::time::timeout(Duration::from_millis(100), receiver.recv()).await;
    assert_eq!(
        tool.execute(json!({})).await.unwrap().content,
        "No background tasks running."
    );
}

#[tokio::test]
async fn get_background_tasks_shows_full_command_beyond_truncated_label() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));
    let background = bash.background.clone();
    let tool = GetBackgroundTasks::new(background.clone(), None, None);

    // A command longer than the 100-char label budget: the label is
    // preview-truncated, but the tool's `command:` line must carry the
    // UNTRUNCATED original so the agent/UI can act on the full command.
    let long = "cargo build --release --features very-long-feature-name-here \
                --target x86_64-unknown-linux-gnu --jobs 8 --verbose";
    assert!(
        long.chars().count() > 100,
        "test command must exceed the label budget"
    );
    bash.execute(json!({"command": long, "background": true}))
        .await
        .unwrap();

    let output = tool.execute(json!({})).await.unwrap().content;
    // First line keeps the truncated label (backward compatible), the
    // continuation line carries the full command verbatim.
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines[0], "1 background task(s) running:");
    let label_line = lines[1];
    assert!(
        label_line.starts_with("#1: ") && label_line.ends_with(" (bash)"),
        "entry header unchanged: {label_line}"
    );
    assert!(
        label_line.contains('\u{2026}'),
        "label must be truncated with an ellipsis: {label_line}"
    );
    assert!(
        label_line != format!("#1: {long} (bash)"),
        "label must not be the full command"
    );
    assert_eq!(
        lines[2],
        format!("    command: {long}"),
        "command line carries the untruncated original"
    );

    background.cancel_with_source(1, crate::agent::CancellationSource::System);
    let _ = tokio::time::timeout(Duration::from_millis(100), receiver.recv()).await;
}

#[tokio::test]
async fn get_background_tasks_shows_delegate_tasks_as_delegate_not_bash() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, _receiver) = background_bash(&temp, Duration::from_secs(10));
    let background = bash.background.clone();

    let tool = GetBackgroundTasks::new(background.clone(), None, None);

    // Spawn a delegate-style task (no role, no output slot) via spawn().
    background
        .spawn(
            "search codebase".into(),
            None, // role
            None, // process_group
            || async { "done".into() },
        )
        .unwrap();

    let output = tool.execute(json!({})).await.unwrap().content;
    // Delegate tasks without a role show their kind ("delegate") instead
    // of being mislabeled as "bash".
    assert_eq!(
        output,
        "1 background task(s) running:\n#1: search codebase (delegate)"
    );

    let tasks = background.running();
    assert_eq!(tasks[0].kind, "delegate");
    // Delegate tasks have no full command (bash-only field).
    assert_eq!(tasks[0].full_command, None);
}

#[tokio::test]
async fn get_background_tasks_shows_roled_delegate_with_role_name() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, _receiver) = background_bash(&temp, Duration::from_secs(10));
    let background = bash.background.clone();

    let tool = GetBackgroundTasks::new(background.clone(), None, None);

    // A delegate with a known role (e.g. "explorer").
    background
        .spawn(
            "search the logs".into(),
            Some("explorer".into()),
            None,
            || async { "done".into() },
        )
        .unwrap();

    let output = tool.execute(json!({})).await.unwrap().content;
    assert_eq!(
        output,
        "1 background task(s) running:\n#1: search the logs (explorer)"
    );
}

#[tokio::test]
async fn get_background_tasks_tags_delegate_session_id_not_bash() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(30));
    let background = bash.background.clone();
    let tool = GetBackgroundTasks::new(background.clone(), None, None);

    // A deliberately long child id: the listing must carry it verbatim so it
    // stays copy-pasteable as `send_message`'s target.
    let child = "sub-0123456789abcdef0123456789abcdef";
    assert!(child.len() > 32, "test id must be long enough to matter");
    background
        .spawn_with_id(
            "refactor the parser".into(),
            Some("fixer".into()),
            None,
            Some(TaskDisplayMeta {
                background: true,
                workspace: Some("/w".into()),
                subagent_session_id: Some(child.into()),
                resume: None,
            }),
            new_exit_slot(),
            |_| {},
            || async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                "done".into()
            },
        )
        .unwrap();
    // A bash task has no child session and keeps today's format exactly.
    bash.execute(json!({"command": "sleep 30", "background": true}))
        .await
        .unwrap();

    let output = tool.execute(json!({})).await.unwrap().content;
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines[0], "2 background task(s) running:");
    // The `#<id>: <label> (<role>)` prefix stays byte-identical; the session
    // tag follows the existing `[background]` / `[workspace: …]` tags.
    assert_eq!(
        lines[1],
        format!("#1: refactor the parser (fixer) [background] [workspace: /w] [session: {child}]")
    );
    assert!(
        lines[1].contains(child),
        "session id verbatim: {}",
        lines[1]
    );
    assert_eq!(lines[2], "#2: sleep 30 (bash)");
    assert!(
        !lines[2].contains("[session:"),
        "bash task must not gain a session tag: {}",
        lines[2]
    );

    background.cancel_with_source(1, crate::agent::CancellationSource::System);
    background.cancel_with_source(2, crate::agent::CancellationSource::System);
    let _ = tokio::time::timeout(Duration::from_millis(200), receiver.recv()).await;
}

#[tokio::test]
async fn subagent_background_tasks_are_scoped_for_listing_and_cancel() {
    let temp = tempfile::tempdir().unwrap();
    let (mut bash, mut receiver) = background_bash(&temp, Duration::from_secs(30));
    let background = bash.background.clone();
    let self_session_id = "sub-own";

    // Parent delegate/self and a main/unknown task have no owner and are
    // hidden from every subagent, even when the delegate metadata guesses the
    // caller's session id.
    background
        .spawn_with_id(
            "parent delegate".into(),
            Some("fixer".into()),
            None,
            Some(TaskDisplayMeta {
                subagent_session_id: Some(self_session_id.into()),
                ..TaskDisplayMeta::default()
            }),
            new_exit_slot(),
            |_| {},
            || async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                "done".into()
            },
        )
        .unwrap();
    background
        .spawn("main task".into(), None, None, || async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            "done".into()
        })
        .unwrap();

    // A sibling-owned bash task is also invisible, while this task is visible.
    bash.owner_session = Some("sub-sibling".into());
    bash.execute(json!({"command": "sleep 30", "background": true}))
        .await
        .unwrap();
    bash.owner_session = Some(self_session_id.into());
    bash.execute(json!({"command": "sleep 30", "background": true}))
        .await
        .unwrap();

    let tasks = background.running();
    assert_eq!(tasks.len(), 4);
    let own_id = tasks[3].id;
    let parent_id = tasks[0].id;
    let sibling_id = tasks[2].id;
    let main_id = tasks[1].id;

    let list = GetBackgroundTasks::new(background.clone(), Some(self_session_id.into()), None);
    let output = list.execute(json!({})).await.unwrap().content;
    assert!(output.contains(&format!("#{own_id}: sleep 30 (bash)")));
    assert!(!output.contains(&format!("#{parent_id}:")));
    assert!(!output.contains(&format!("#{sibling_id}:")));
    assert!(!output.contains(&format!("#{main_id}:")));

    let cancel = CancelBackgroundTask {
        background: background.clone(),
        self_session_id: Some(self_session_id.into()),
    };
    for id in [parent_id, sibling_id, main_id] {
        assert_eq!(
            cancel.execute(json!({"id": id})).await.unwrap_err(),
            format!("background task {id} is not running")
        );
        assert!(
            background.running().iter().any(|task| task.id == id),
            "denied cancellation must leave task {id} running"
        );
    }

    assert_eq!(
        cancel.execute(json!({"id": own_id})).await.unwrap().content,
        format!("cancelled background task {own_id}")
    );
    assert!(matches!(
        receiver.recv().await,
        Some(AgentEvent::BackgroundCompleted {
            id,
            cancellation_source: Some(crate::agent::CancellationSource::Agent),
            ..
        }) if id == own_id
    ));

    // Main callers retain unrestricted visibility and cancellation.
    let main_list = GetBackgroundTasks::new(background.clone(), None, None);
    let main_output = main_list.execute(json!({})).await.unwrap().content;
    assert!(main_output.contains(&format!("#{parent_id}: parent delegate")));
    assert!(main_output.contains(&format!("#{sibling_id}: sleep 30")));
    assert!(main_output.contains(&format!("#{main_id}: main task")));
    let main_cancel = CancelBackgroundTask {
        background: background.clone(),
        self_session_id: None,
    };
    for id in [parent_id, sibling_id, main_id] {
        assert_eq!(
            main_cancel
                .execute(json!({"id": id}))
                .await
                .unwrap()
                .content,
            format!("cancelled background task {id}")
        );
    }
    assert!(background.running().is_empty());
}

#[tokio::test]
async fn subagent_hidden_tasks_do_not_trigger_poll_guard() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, _receiver) = background_bash(&temp, Duration::from_secs(30));
    let background = bash.background.clone();
    background
        .spawn("hidden global task".into(), None, None, || async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            "done".into()
        })
        .unwrap();
    let tool = GetBackgroundTasks::new(
        background.clone(),
        Some("sub-no-tasks".into()),
        Some(SUBAGENT_POLL_GUARD_THRESHOLD),
    );
    for _ in 0..10 {
        assert_eq!(
            tool.execute(json!({})).await.unwrap().content,
            "No background tasks running."
        );
    }
    for task in background.running() {
        background.cancel_with_source(task.id, crate::agent::CancellationSource::System);
    }
}

#[tokio::test]
async fn subagent_poll_guard_never_escalates_on_empty_snapshots() {
    // Empty polls never escalate, no matter how often repeated: with no
    // running tasks there is nothing to wait for. 10 polls (well past the
    // subagent threshold 3) all return the plain output — no reminder, no
    // sentinel.
    let tool = GetBackgroundTasks::new(
        BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        None,
        Some(SUBAGENT_POLL_GUARD_THRESHOLD),
    );
    for _ in 0..10 {
        assert_eq!(
            tool.execute(json!({})).await.unwrap().content,
            "No background tasks running."
        );
    }
}

#[tokio::test]
async fn main_poll_guard_never_escalates_on_empty_snapshots() {
    // Same for the main-agent guard (threshold 5): 10 empty polls never
    // produce the reminder or the sentinel.
    let tool = GetBackgroundTasks::new(
        BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        None,
        Some(MAIN_POLL_GUARD_THRESHOLD),
    );
    for _ in 0..10 {
        assert_eq!(
            tool.execute(json!({})).await.unwrap().content,
            "No background tasks running."
        );
    }
}

#[tokio::test]
async fn subagent_poll_guard_escalates_on_unchanged_snapshot_and_resets_on_change() {
    // The subagent-only guard on a REAL non-empty snapshot: 1st poll is
    // normal, the 2nd is the model-facing POLL_ERROR, the 3rd is the
    // internal termination sentinel. Any ID-set change (new task,
    // cancellation, completion), an interleaved empty poll, and the
    // per-turn hook reset the count.
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));
    let background = bash.background.clone();
    let mut tool = GetBackgroundTasks::new(
        background.clone(),
        None,
        Some(SUBAGENT_POLL_GUARD_THRESHOLD),
    );

    // A real task snapshot: 1st normal, 2nd reminder, 3rd termination.
    bash.execute(json!({"command": "echo hello; sleep 30", "background": true}))
        .await
        .unwrap();
    assert_eq!(background.running().len(), 1);
    let output = tool.execute(json!({})).await.unwrap().content;
    assert!(output.starts_with("1 background task(s) running:"));
    let warning = tool.execute(json!({})).await.unwrap_err();
    assert!(warning.starts_with("1 background task(s) running:"));
    assert!(warning.contains("#1: "));
    assert!(warning.contains(crate::agent::POLL_GUARD_ERROR));
    let warning = tool.execute(json!({})).await.unwrap_err();
    assert!(warning.starts_with("1 background task(s) running:"));
    assert!(warning.contains("#1: "));
    assert!(warning.ends_with(crate::agent::POLL_GUARD_SENTINEL));
    assert!(warning.contains(crate::agent::POLL_GUARD_TERMINATION_NOTICE));

    // An empty poll (task cancelled) clears the guard: repeated empty
    // polls never escalate…
    background.cancel_with_source(1, crate::agent::CancellationSource::System);
    let _ = tokio::time::timeout(Duration::from_millis(100), receiver.recv()).await;
    for _ in 0..10 {
        assert_eq!(
            tool.execute(json!({})).await.unwrap().content,
            "No background tasks running."
        );
    }

    // …and a later real snapshot starts counting fresh: 1st normal, 2nd
    // POLL_ERROR — NOT the sentinel.
    bash.execute(json!({"command": "echo again; sleep 30", "background": true}))
        .await
        .unwrap();
    assert_eq!(background.running().len(), 1);
    let output = tool.execute(json!({})).await.unwrap().content;
    assert!(
        output.starts_with("1 background task(s) running:"),
        "empty poll must reset the guard: {output}"
    );
    let warning = tool.execute(json!({})).await.unwrap_err();
    assert!(warning.starts_with("1 background task(s) running:"));
    assert!(warning.contains(crate::agent::POLL_GUARD_ERROR));

    // Turn hook: a fresh true turn resets even with the same snapshot.
    tool.on_turn_start();
    let output = tool.execute(json!({})).await.unwrap().content;
    assert!(output.starts_with("1 background task(s) running:"));

    // Different subagent instances own their tools: independent counts.
    background.cancel_with_source(2, crate::agent::CancellationSource::System);
    let _ = tokio::time::timeout(Duration::from_millis(100), receiver.recv()).await;
    bash.execute(json!({"command": "sleep 30", "background": true}))
        .await
        .unwrap();
    let tool_a = GetBackgroundTasks::new(
        background.clone(),
        None,
        Some(SUBAGENT_POLL_GUARD_THRESHOLD),
    );
    let tool_b = GetBackgroundTasks::new(
        background.clone(),
        None,
        Some(SUBAGENT_POLL_GUARD_THRESHOLD),
    );
    let output = tool_a.execute(json!({})).await.unwrap().content;
    assert!(output.starts_with("1 background task(s) running:"));
    let warning = tool_a.execute(json!({})).await.unwrap_err();
    assert!(warning.starts_with("1 background task(s) running:"));
    assert!(warning.contains(crate::agent::POLL_GUARD_ERROR));
    let output = tool_b.execute(json!({})).await.unwrap().content;
    assert!(output.starts_with("1 background task(s) running:"));
    let warning = tool_a.execute(json!({})).await.unwrap_err();
    assert!(warning.starts_with("1 background task(s) running:"));
    assert!(warning.ends_with(crate::agent::POLL_GUARD_SENTINEL));
    assert!(warning.contains(crate::agent::POLL_GUARD_TERMINATION_NOTICE));
}
#[tokio::test]
async fn subagent_poll_guard_completion_resets_and_output_growth_does_not() {
    // A task COMPLETING changes the ID set → reset. Output growth of the
    // same task never resets (only the sorted ID set is compared).
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));
    let background = bash.background.clone();
    let tool = GetBackgroundTasks::new(
        background.clone(),
        None,
        Some(SUBAGENT_POLL_GUARD_THRESHOLD),
    );

    // Short task: completes on its own (~0.2s), spooling output over time.
    bash.execute(json!({"command": "echo one; sleep 0.2; echo two; sleep 30", "background": true}))
        .await
        .unwrap();
    assert_eq!(background.running().len(), 1);

    // 1st poll: normal.
    let output = tool.execute(json!({})).await.unwrap().content;
    assert!(output.starts_with("1 background task(s) running:"));

    // Wait for the task's spool to GROW (that is the event; a fixed sleep can
    // return before `echo two` has been captured on a loaded machine): the ID
    // set is unchanged, so output growth must NOT reset — the 2nd poll is
    // still the POLL_ERROR.
    wait_for_background_output(&background, 1, b"two").await;
    let warning = tool.execute(json!({})).await.unwrap_err();
    assert!(warning.starts_with("1 background task(s) running:"));
    assert!(warning.contains("#1: "));
    assert!(warning.contains(crate::agent::POLL_GUARD_ERROR));

    // A task COMPLETING changes the ID set → reset (normal poll again).
    // A fresh task gives a fresh snapshot; after it completes the observed
    // set is empty — different from {2}, so the next poll resets.
    background.cancel_with_source(1, crate::agent::CancellationSource::System);
    // The cancelled task leaves the registry BEFORE its completion event is
    // emitted, so waiting for the registry is the ordering-safe drain: no
    // completion of task 1 can be mistaken for task 2's below.
    wait_for_no_running_background_task(&background).await;
    // A parked command keeps task 2 running until this test releases it, so
    // the snapshot poll cannot race a fast exit.
    let gate = temp.path().join("gate");
    bash.execute(json!({
        "command": format!(
            "while [ ! -f '{}' ]; do /bin/sleep 0.01; done",
            gate.display()
        ),
        "background": true
    }))
    .await
    .unwrap();
    let gated_id = background
        .running()
        .last()
        .map(|task| task.id)
        .expect("gated task registered");
    assert!(
        tool.execute(json!({}))
            .await
            .unwrap()
            .content
            .starts_with("1 background task(s) running:")
    );
    // Release it and wait for ITS completion, not for any completion.
    std::fs::write(&gate, "").unwrap();
    wait_for_background_completion(&mut receiver, gated_id).await;
    assert_eq!(
        tool.execute(json!({})).await.unwrap().content,
        "No background tasks running."
    );
}

#[tokio::test]
async fn main_poll_guard_escalates_1_2_normal_3_4_reminder_5_sentinel() {
    // The main-agent guard (5th-poll termination threshold): the 1st and
    // 2nd unchanged-snapshot polls of a REAL task are normal, the 3rd and
    // 4th return the model-facing POLL_ERROR, the 5th returns the internal
    // termination sentinel (softer than the subagent 2/3 escalation).
    // Empty snapshots never escalate, clear the guard, and the per-turn
    // hook resets the count.
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));
    let background = bash.background.clone();
    let mut tool =
        GetBackgroundTasks::new(background.clone(), None, Some(MAIN_POLL_GUARD_THRESHOLD));

    // Empty polls never escalate (10 polls, well past the threshold)…
    for _ in 0..10 {
        assert_eq!(
            tool.execute(json!({})).await.unwrap().content,
            "No background tasks running."
        );
    }
    // …and the per-turn hook leaves that untouched.
    tool.on_turn_start();
    assert_eq!(
        tool.execute(json!({})).await.unwrap().content,
        "No background tasks running."
    );

    // A REAL task snapshot escalates: 1st and 2nd normal, 3rd and 4th
    // reminder, 5th termination; every warning retains the snapshot.
    bash.execute(json!({"command": "echo hello; sleep 30", "background": true}))
        .await
        .unwrap();
    assert_eq!(background.running().len(), 1);
    let output = tool.execute(json!({})).await.unwrap().content;
    assert!(
        output.starts_with("1 background task(s) running:"),
        "first poll of a real snapshot is normal: {output}"
    );
    let output = tool.execute(json!({})).await.unwrap().content;
    assert!(output.starts_with("1 background task(s) running:"));
    for _ in 0..2 {
        let warning = tool.execute(json!({})).await.unwrap_err();
        assert!(warning.starts_with("1 background task(s) running:"));
        assert!(warning.contains("#1: "));
        assert!(warning.contains(crate::agent::POLL_GUARD_ERROR));
    }
    let warning = tool.execute(json!({})).await.unwrap_err();
    assert!(warning.starts_with("1 background task(s) running:"));
    assert!(warning.contains("#1: "));
    assert!(warning.ends_with(crate::agent::POLL_GUARD_SENTINEL));
    assert!(warning.contains(crate::agent::POLL_GUARD_TERMINATION_NOTICE));

    // Turn hook: a fresh true turn resets even with the same snapshot.
    tool.on_turn_start();
    let output = tool.execute(json!({})).await.unwrap().content;
    assert!(output.starts_with("1 background task(s) running:"));

    // Cancelling empties the snapshot: empty polls are normal again and
    // clear the guard, so a later real snapshot starts counting fresh.
    background.cancel_with_source(1, crate::agent::CancellationSource::System);
    let _ = tokio::time::timeout(Duration::from_millis(100), receiver.recv()).await;
    assert_eq!(
        tool.execute(json!({})).await.unwrap().content,
        "No background tasks running."
    );
    bash.execute(json!({"command": "echo fresh; sleep 30", "background": true}))
        .await
        .unwrap();
    let output = tool.execute(json!({})).await.unwrap().content;
    assert!(
        output.starts_with("1 background task(s) running:"),
        "empty poll must reset the guard: {output}"
    );
    background.cancel_with_source(2, crate::agent::CancellationSource::System);
    let _ = tokio::time::timeout(Duration::from_millis(100), receiver.recv()).await;
}

#[tokio::test]
async fn completion_delivery_available_requires_an_open_receiver() {
    let mut background =
        BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None));
    assert!(!background.completion_delivery_available());

    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    background.set_event_sender(sender);
    assert!(background.completion_delivery_available());

    drop(receiver);
    assert!(!background.completion_delivery_available());
    let work_runs = Arc::new(AtomicU64::new(0));
    let work_runs_on_failure = work_runs.clone();
    let error = background
        .spawn_with_id(
            "must not start".into(),
            None,
            None,
            None,
            new_exit_slot(),
            |_| panic!("closed delivery must not call on_id"),
            move || async move {
                work_runs_on_failure.fetch_add(1, Ordering::Relaxed);
                "done".into()
            },
        )
        .unwrap_err();
    assert_eq!(error, "background task delivery is unavailable");
    assert!(background.running().is_empty());
    assert_eq!(work_runs.load(Ordering::Relaxed), 0);

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    background.set_event_sender(sender);
    let started = background
        .spawn_with_id(
            "starts now".into(),
            None,
            None,
            None,
            new_exit_slot(),
            |_| {},
            || async { "done".into() },
        )
        .unwrap();
    // spawn_with_id is the raw registry receipt (also reused by delegate/
    // detached); Bash::execute adds only the `background_started` flag.
    assert_eq!(started, "started background task 1: starts now");
    assert!(matches!(
        receiver.recv().await,
        Some(AgentEvent::BackgroundCompleted { id: 1, .. })
    ));
}

#[tokio::test]
async fn panicking_on_id_removes_registration_without_work_or_completion() {
    let mut background =
        BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None));
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    background.set_event_sender(sender);
    let work_runs = Arc::new(AtomicU64::new(0));
    let completions = Arc::new(AtomicU64::new(0));
    let work_runs_in_task = work_runs.clone();
    let completions_in_task = completions.clone();

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = background.spawn_inner(
            "panicking registration".into(),
            None,
            None,
            None,
            None, // owner_session：测试不关心发起者
            new_exit_slot(),
            None,
            true,
            |_| panic!("controlled on_id panic"),
            move || async move {
                work_runs_in_task.fetch_add(1, Ordering::SeqCst);
                "unexpected".into()
            },
            move |_, _, _| {
                completions_in_task.fetch_add(1, Ordering::SeqCst);
            },
        );
    }));
    assert!(panic.is_err(), "on_id panic must propagate");

    tokio::time::timeout(Duration::from_secs(5), async {
        while !background.running().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("wrapper must remove registration after handoff closes");
    assert_eq!(work_runs.load(Ordering::SeqCst), 0);
    assert_eq!(completions.load(Ordering::SeqCst), 0);
    assert!(receiver.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_on_id_suppresses_work_and_completion() {
    let mut background =
        BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None));
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    background.set_event_sender(sender);
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let work_runs = Arc::new(AtomicU64::new(0));
    let completions = Arc::new(AtomicU64::new(0));
    let spawn_background = background.clone();
    let spawn_entered = entered.clone();
    let spawn_release = release.clone();
    let spawn_work_runs = work_runs.clone();
    let spawn_completions = completions.clone();

    let spawn = tokio::task::spawn_blocking(move || {
        spawn_background.spawn_inner(
            "blocked registration".into(),
            None,
            None,
            None,
            None, // owner_session：测试不关心发起者
            crate::tools::new_exit_slot(),
            None,
            true,
            move |_| {
                spawn_entered.wait();
                spawn_release.wait();
            },
            move || async move {
                spawn_work_runs.fetch_add(1, Ordering::SeqCst);
                "unexpected".into()
            },
            move |_, _, _| {
                spawn_completions.fetch_add(1, Ordering::SeqCst);
            },
        )
    });

    entered.wait();
    assert_eq!(
        background
            .cancel_with_source(1, crate::agent::CancellationSource::System)
            .as_deref(),
        Some("blocked registration")
    );
    release.wait();
    assert_eq!(
        spawn.await.unwrap().unwrap(),
        "started background task 1: blocked registration"
    );
    tokio::task::yield_now().await;
    assert!(background.running().is_empty());
    assert_eq!(work_runs.load(Ordering::SeqCst), 0);
    assert_eq!(completions.load(Ordering::SeqCst), 1);
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn spawn_with_id_delivers_label_in_background_completed() {
    // Verify that the label registered via spawn_with_id is delivered
    // as BackgroundCompleted.label — sourced from RunningTask, not parsed.
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));
    let bg = bash.background.clone();
    bg.spawn_with_id(
        "my custom label".into(),
        None,
        None,
        None,
        crate::tools::new_exit_slot(),
        |_| {},
        || async { "output from task".into() },
    )
    .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("timeout waiting for completion")
        .unwrap();
    match event {
        AgentEvent::BackgroundCompleted {
            ref label, output, ..
        } => {
            assert_eq!(
                label.as_deref(),
                Some("my custom label"),
                "label must match the registration label"
            );
            assert_eq!(output, "output from task");
        }
        other => panic!("expected BackgroundCompleted, got {other:?}"),
    }
}

/// Verify that BackgroundTasks::start propagates protect_git by checking
/// the parameter is accepted (structural/API coverage). The actual
/// protect_git effect is verified by the bwrap-based tests below.
#[tokio::test]
async fn background_start_accepts_protect_git_parameter() {
    let temp = tempfile::tempdir().unwrap();
    let (bash, mut receiver) = background_bash(&temp, Duration::from_secs(10));

    // Start a background task with protect_git=false (main-agent style).
    bash.execute(json!({"command": "echo main_bg", "background": true}))
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        event,
        AgentEvent::BackgroundCompleted { output, .. } if output.contains("main_bg")
    ));
}

#[tokio::test]
async fn sandbox_does_not_protect_git_when_protect_git_is_false() {
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    // Create a workspace with a fake .git directory.
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join(".git")).unwrap();
    std::fs::write(temp.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    // Main agent: protect_git = false → .git is NOT ro-bind.
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // Writing to .git/HEAD must succeed (main agent orchestrates git).
    let write = tool
        .execute(
            json!({"command": "echo 'ref: refs/heads/feature' > .git/HEAD 2>&1; cat .git/HEAD"}),
        )
        .await
        .unwrap()
        .content;
    assert!(
        write.contains("ref: refs/heads/feature"),
        "main agent must be able to write into .git: {write}"
    );
    // The host .git was actually updated.
    assert_eq!(
        std::fs::read_to_string(temp.path().join(".git/HEAD")).unwrap(),
        "ref: refs/heads/feature\n"
    );
}

#[tokio::test]
async fn sandbox_does_not_protect_git_file_when_protect_git_is_false() {
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    // Simulate a linked-worktree .git pointer file.
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join(".git"),
        "gitdir: /some/other/.git/worktrees/x\n",
    )
    .unwrap();

    // Main agent: protect_git = false → .git pointer is writable.
    let tool = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    // Overwriting the .git pointer must succeed.
    let write = tool
        .execute(json!({"command": "echo 'gitdir: /new/path' > .git 2>&1; cat .git"}))
        .await
        .unwrap()
        .content;
    assert!(
        write.contains("/new/path"),
        "main agent must be able to update .git pointer: {write}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join(".git")).unwrap(),
        "gitdir: /new/path\n"
    );
}

#[tokio::test]
async fn background_bash_inherits_protect_git_from_parent_bash() {
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join(".git")).unwrap();
    std::fs::write(temp.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    // Bash with protect_git = true (subagent style).
    // BackgroundTasks must share the same sandbox so bwrap is used.
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut bash = Bash {
        is_main: false,
        workspace: Workspace::new(temp.path()).unwrap(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(
            Some(Duration::from_secs(30 * 60)),
            SandboxPolicy::fixed(Some(sandbox.clone())),
        ),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: true,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    bash.set_event_sender(sender);

    // Start background task: it inherits protect_git=true from bash.
    // Writing to .git/HEAD should fail because the background bash
    // also has .git bound read-only.
    let start = bash
        .execute(json!({"command": "echo corrupted > .git/HEAD 2>&1", "background": true}))
        .await
        .unwrap()
        .content;
    assert!(start.starts_with("started background task"), "{start}");
    // Give it time to run and fail.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // The host .git must be untouched.
    assert_eq!(
        std::fs::read_to_string(temp.path().join(".git/HEAD")).unwrap(),
        "ref: refs/heads/main\n",
        "background bash with protect_git=true must not corrupt .git"
    );
}

#[tokio::test]
async fn shared_registry_clone_drop_does_not_kill_another_bash_origin() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let registry = BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None));
    let (origin_tx, mut origin_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut bash = Bash {
        is_main: false,
        workspace: workspace.clone(),
        timeout: Some(Duration::from_secs(30)),
        background: registry.clone(),
        sender: None,
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    bash.set_event_sender(origin_tx);
    // Dropping an unrelated facade must not tear down the shared registry.
    drop(registry);
    bash.execute(json!({"command": "echo origin", "background": true}))
        .await
        .unwrap();
    assert!(matches!(
        origin_rx.recv().await,
        Some(AgentEvent::BackgroundCompleted { output, .. }) if output.contains("origin")
    ));
}

#[tokio::test]
async fn shared_bash_facades_keep_completions_at_their_origins() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let registry = BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None));
    let (first_tx, mut first_rx) = tokio::sync::mpsc::unbounded_channel();
    let (second_tx, mut second_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut first = Bash {
        is_main: false,
        workspace: workspace.clone(),
        timeout: Some(Duration::from_secs(30)),
        background: registry.clone(),
        sender: None,
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    let mut second = Bash {
        is_main: false,
        workspace,
        timeout: Some(Duration::from_secs(30)),
        background: registry,
        sender: None,
        sandbox: SandboxPolicy::fixed(None),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    first.set_event_sender(first_tx);
    second.set_event_sender(second_tx);
    first
        .execute(json!({"command": "echo first", "background": true}))
        .await
        .unwrap();
    second
        .execute(json!({"command": "echo second", "background": true}))
        .await
        .unwrap();
    assert!(
        matches!(first_rx.recv().await, Some(AgentEvent::BackgroundCompleted { output, .. }) if output.contains("first"))
    );
    assert!(
        matches!(second_rx.recv().await, Some(AgentEvent::BackgroundCompleted { output, .. }) if output.contains("second"))
    );
    assert!(first_rx.try_recv().is_err());
    assert!(second_rx.try_recv().is_err());
}

// ── TaskSpool ────────────────────────────────────────────────────────────

#[test]
fn task_spool_windows_are_line_aligned_across_chunk_boundaries() {
    let spool = TaskSpool::new();
    spool.append(b"one\ntwo\n");
    spool.append(b"three\nfour\nfive"); // unterminated final line
    assert_eq!(spool.line_count(), 5);
    assert_eq!(spool.len(), "one\ntwo\nthree\nfour\nfive".len());

    let window = spool.window(0, 100, 1024).unwrap();
    assert_eq!(window.first_line, 0);
    assert_eq!(window.line_count, 5);
    assert_eq!(window.lines, ["one", "two", "three", "four", "five"]);
    assert!(!window.truncated);

    // Mid-spool windows start at the requested line, not a chunk boundary.
    let window = spool.window(2, 2, 1024).unwrap();
    assert_eq!(window.first_line, 2);
    assert_eq!(window.lines, ["three", "four"]);

    // Past the end: None.
    assert!(spool.window(5, 1, 1024).is_none());
}

#[test]
fn task_spool_window_obeys_line_and_byte_budgets() {
    let spool = TaskSpool::new();
    spool.append(b"aaaa\nbbbb\ncccc\n");
    assert_eq!(spool.window(0, 2, 1024).unwrap().lines, ["aaaa", "bbbb"]);
    // Byte budget cuts mid-stream at a line boundary.
    let window = spool.window(0, 100, 9).unwrap(); // "aaaa\n" = 5, "bbbb\n" = 5
    assert_eq!(window.lines, ["aaaa", "bbbb"]); // 9 bytes used; "cccc" does not fit
    // An over-long single line keeps its tail plus a marker.
    let spool = TaskSpool::new();
    spool.append(&vec![b'x'; 10_000]);
    spool.append(b"\nshort\n");
    let window = spool.window(0, 10, 128).unwrap();
    assert_eq!(window.lines.len(), 1);
    let line = &window.lines[0];
    assert!(line.ends_with("[line truncated]"), "{line}");
    assert!(line.starts_with(&"x".repeat(128 - "[line truncated]".len() - 1)));
}

#[test]
fn task_spool_handles_multibyte_utf8_across_chunks() {
    let spool = TaskSpool::new();
    let name = "你";
    let bytes = name.as_bytes();
    // Partial character on the unterminated tail is clamped until complete.
    spool.append(&bytes[..1]);
    assert_eq!(spool.window(0, 10, 1024).unwrap().lines, [""]);
    spool.append(&bytes[1..]);
    assert_eq!(spool.window(0, 10, 1024).unwrap().lines, ["你"]);
    spool.append(b"\nok\n");
    assert_eq!(spool.window(0, 10, 1024).unwrap().lines, ["你", "ok"]);
    // Invalid UTF-8 in a terminated line decodes lossy (panel behavior).
    let spool = TaskSpool::new();
    spool.append(b"\xff\xfe\n");
    assert_eq!(
        spool.window(0, 10, 1024).unwrap().lines,
        ["\u{FFFD}\u{FFFD}"]
    );
}

#[test]
fn task_spool_caps_at_16_mib_and_flags_truncated() {
    let spool = TaskSpool::new();
    let chunk = vec![b'a'; 64 * 1024];
    let mut capped = false;
    for _ in 0..(FULL_SPOOL_LIMIT / chunk.len()) + 2 {
        spool.append(&chunk);
        if spool.truncated() {
            capped = true;
            break;
        }
    }
    assert!(capped, "append past the cap must flag truncated");
    assert!(spool.len() <= FULL_SPOOL_LIMIT);
    assert!(spool.line_count() >= 1);
    let window = spool.window(0, 1, 1024).unwrap();
    assert!(window.truncated);
    // The single giant line still windows (tail + marker).
    assert!(window.lines[0].ends_with("[line truncated]"));
}

#[test]
fn task_spool_checkpoints_jump_large_outputs() {
    // > CHECKPOINT_INTERVAL lines: window() must locate any line via the
    // sparse checkpoints (binary search + at most 256-line scan).
    let spool = TaskSpool::new();
    let mut expected = Vec::new();
    for i in 0..1000 {
        let line = format!("line-{i:04}");
        spool.append(line.as_bytes());
        spool.append(b"\n");
        expected.push(line);
    }
    assert_eq!(spool.line_count(), 1000);
    for (start, count) in [(0, 3), (255, 3), (256, 3), (511, 3), (998, 2)] {
        let window = spool.window(start, count, 64 * 1024).unwrap();
        assert_eq!(window.first_line, start);
        assert_eq!(
            window.lines,
            expected[start..start + count],
            "start={start}"
        );
    }
    assert!(spool.window(1000, 1, 1024).is_none());
}

#[test]
fn task_spool_tail_window_covers_the_last_lines() {
    let spool = TaskSpool::new();
    for i in 0..100 {
        spool.append(format!("line {i}\n").as_bytes());
    }
    // A tail window larger than the remaining lines starts at 0.
    let window = spool.window(0, 1000, 64 * 1024).unwrap();
    assert_eq!(window.first_line, 0);
    assert_eq!(window.lines.len(), 100);
    assert_eq!(window.line_count, 100);
}

fn read_image_tool(temp: &tempfile::TempDir, store: &std::path::Path) -> ReadImage {
    ReadImage::with_store(Workspace::new(temp.path()).unwrap(), store.to_path_buf())
}

#[tokio::test]
async fn read_image_stores_hashes_and_returns_structured_images() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    std::fs::write(temp.path().join("cat.png"), b"png-bytes").unwrap();
    let tool = read_image_tool(&temp, &store);
    let output = tool.execute(json!({"path": "cat.png"})).await.unwrap();
    assert!(output.content.starts_with("[image read: cat.png] (hash "));
    assert!(output.content.ends_with(", image/png, 9 bytes)"));
    assert_eq!(output.images.len(), 1);
    let image = &output.images[0];
    assert_eq!(image.mime, "image/png");
    // The stored file is content-addressed by hash and readable back.
    assert_eq!(
        std::fs::read(store.join(&image.hash)).unwrap(),
        b"png-bytes"
    );

    // Dedup: reading again (even a different path with same bytes) does not
    // add a second file, and the returned hash is identical.
    std::fs::write(temp.path().join("copy.png"), b"png-bytes").unwrap();
    let second = tool.execute(json!({"path": "copy.png"})).await.unwrap();
    assert_eq!(second.images[0].hash, image.hash);
    assert_eq!(std::fs::read_dir(&store).unwrap().count(), 1);
}

#[tokio::test]
async fn read_image_sniffs_mime_from_extension_whitelist() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    for (name, mime) in [
        ("a.png", "image/png"),
        ("b.jpg", "image/jpeg"),
        ("c.JPEG", "image/jpeg"),
        ("d.webp", "image/webp"),
        ("e.gif", "image/gif"),
    ] {
        std::fs::write(temp.path().join(name), b"bytes").unwrap();
        let tool = read_image_tool(&temp, &store);
        let output = tool.execute(json!({"path": name})).await.unwrap();
        assert_eq!(output.images[0].mime, mime, "for {name}");
    }
}

#[tokio::test]
async fn read_image_rejects_unlisted_extensions_and_oversize_files() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    std::fs::write(temp.path().join("doc.txt"), b"text").unwrap();
    let tool = read_image_tool(&temp, &store);
    let error = tool.execute(json!({"path": "doc.txt"})).await.unwrap_err();
    assert!(error.contains("unsupported image type for doc.txt"));
    assert!(!std::fs::exists(&store).unwrap());

    // Oversize: 10 MiB + 1 byte.
    std::fs::write(
        temp.path().join("huge.png"),
        vec![0u8; crate::agent::IMAGE_MAX_BYTES + 1],
    )
    .unwrap();
    let error = tool.execute(json!({"path": "huge.png"})).await.unwrap_err();
    assert!(error.contains("exceeding the 10 MiB limit"));
    assert!(!std::fs::exists(&store).unwrap());
}

#[tokio::test]
async fn read_image_respects_workspace_capability_paths() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("x.png"), b"bytes").unwrap();
    let tool = read_image_tool(&temp, &store);
    let error = tool
        .execute(json!({"path": outside.path().join("x.png").to_str().unwrap()}))
        .await
        .unwrap_err();
    assert!(error.contains("absolute path is not within an authorized external root"));
}

#[tokio::test]
async fn read_file_hints_read_image_for_image_extensions() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("photo.jpg"), b"\xff\xd8\xff").unwrap();
    let error = read(&temp, json!({"path": "photo.jpg"})).await.unwrap_err();
    assert!(error.contains("use `read_image` to attach it"));
    // Non-image extensions still read normally.
    std::fs::write(temp.path().join("notes.txt"), b"plain").unwrap();
    assert_eq!(
        read(&temp, json!({"path": "notes.txt"}))
            .await
            .unwrap()
            .content,
        "plain"
    );
}

/// Encode KNOWN RGBA8 pixels as an in-memory PNG fixture: every workspace in
/// these tests holds only generated bytes.
fn rgba_png(width: u32, height: u32, pixels: &[[u8; 4]]) -> Vec<u8> {
    use image::ImageEncoder as _;
    let raw = pixels.concat();
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&raw, width, height, image::ExtendedColorType::Rgba8)
        .unwrap();
    png
}

/// Decode image bytes (fixture or stored attachment) back to RGBA8 pixels.
fn decoded_pixels(bytes: &[u8]) -> (u32, u32, Vec<[u8; 4]>) {
    let image = image::load_from_memory(bytes).unwrap().to_rgba8();
    (
        image.width(),
        image.height(),
        image.pixels().map(|pixel| pixel.0).collect(),
    )
}

/// A 4x3 RGBA grid where pixel (x, y) is [x * 10, y * 10, 0, 255].
fn grid_pixels() -> Vec<[u8; 4]> {
    let mut pixels = Vec::new();
    for y in 0..3u8 {
        for x in 0..4u8 {
            pixels.push([x * 10, y * 10, 0, 255]);
        }
    }
    pixels
}

fn compare_images_tool(temp: &tempfile::TempDir, store: &std::path::Path) -> images::CompareImages {
    images::CompareImages::with_store(Workspace::new(temp.path()).unwrap(), store.to_path_buf())
}

#[tokio::test]
async fn read_image_path_only_keeps_the_original_bytes_and_content() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let png = rgba_png(2, 2, &[[10, 20, 30, 255]; 4]);
    std::fs::write(temp.path().join("a.png"), &png).unwrap();
    let tool = read_image_tool(&temp, &store);
    let output = tool.execute(json!({"path": "a.png"})).await.unwrap();
    // Legacy contract: the file's own bytes and hash, no decode/re-encode,
    // and the exact original one-line summary.
    let hash = crate::agent::image_sha256(&png);
    assert_eq!(output.images[0].hash, hash);
    assert_eq!(output.images[0].mime, "image/png");
    assert_eq!(std::fs::read(store.join(&hash)).unwrap(), png);
    assert_eq!(
        output.content,
        format!(
            "[image read: a.png] (hash {hash}, image/png, {} bytes)",
            png.len()
        )
    );
}

#[tokio::test]
async fn read_image_crop_returns_exact_original_pixels_and_reports_sizes() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let png = rgba_png(4, 3, &grid_pixels());
    std::fs::write(temp.path().join("grid.png"), &png).unwrap();
    let tool = read_image_tool(&temp, &store);
    let output = tool
        .execute(json!({
            "path": "grid.png",
            "crop": {"x": 1, "y": 1, "width": 2, "height": 2}
        }))
        .await
        .unwrap();
    assert!(
        output.content.contains("original 4x3"),
        "{}",
        output.content
    );
    assert!(output.content.contains("cropped 2x2"), "{}", output.content);
    assert!(!output.content.contains("result "), "{}", output.content);
    assert_eq!(output.images.len(), 1);
    assert_eq!(output.images[0].mime, "image/png");
    let stored = std::fs::read(store.join(&output.images[0].hash)).unwrap();
    assert_eq!(
        decoded_pixels(&stored),
        (
            2,
            2,
            vec![
                [10, 10, 0, 255],
                [20, 10, 0, 255],
                [10, 20, 0, 255],
                [20, 20, 0, 255],
            ]
        ),
        "the crop must copy ORIGINAL pixels (zero origin), not resample"
    );
    // The source file is untouched and the cache holds only the result.
    assert_eq!(std::fs::read(temp.path().join("grid.png")).unwrap(), png);
    assert_eq!(std::fs::read_dir(&store).unwrap().count(), 1);
}

#[tokio::test]
async fn read_image_rejects_invalid_crop_rectangles() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    std::fs::write(temp.path().join("grid.png"), rgba_png(4, 3, &grid_pixels())).unwrap();
    let tool = read_image_tool(&temp, &store);
    for (crop, expected) in [
        (
            json!({"x": -1, "y": 0, "width": 1, "height": 1}),
            "`crop.x` must be a non-negative integer",
        ),
        (
            json!({"x": 0, "y": 0, "width": 0, "height": 1}),
            "`crop.width` and `crop.height` must be >= 1",
        ),
        (
            json!({"x": 3, "y": 0, "width": 2, "height": 1}),
            "out of bounds",
        ),
        (
            json!({"x": 0, "y": 2, "width": 4, "height": 2}),
            "out of bounds",
        ),
        (
            json!({"x": u64::MAX, "y": 0, "width": 2, "height": 1}),
            "out of bounds",
        ),
        (
            json!({"x": 0, "y": 0, "width": 1}),
            "`crop` is missing `height`",
        ),
        (
            json!({"x": 0, "y": 0, "width": 1, "height": 1, "depth": 2}),
            "unknown field `depth`",
        ),
    ] {
        let error = tool
            .execute(json!({"path": "grid.png", "crop": crop}))
            .await
            .unwrap_err();
        assert!(error.contains(expected), "{crop} -> {error}");
    }
    // A non-object `crop` is rejected too.
    let error = tool
        .execute(json!({"path": "grid.png", "crop": 5}))
        .await
        .unwrap_err();
    assert!(error.contains("`crop` must be an object"), "{error}");
    // Nothing was stored for any rejected call.
    assert!(!std::fs::exists(&store).unwrap());
}

#[tokio::test]
async fn read_image_max_width_shrinks_proportionally_and_never_enlarges() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    std::fs::write(
        temp.path().join("wide.png"),
        rgba_png(4, 2, &[[0, 0, 255, 255]; 8]),
    )
    .unwrap();
    let tool = read_image_tool(&temp, &store);

    // A target wider than the image leaves it alone (no enlargement).
    let output = tool
        .execute(json!({"path": "wide.png", "max_width": 100}))
        .await
        .unwrap();
    assert!(
        output.content.contains("original 4x2"),
        "{}",
        output.content
    );
    assert!(output.content.contains("result 4x2"), "{}", output.content);
    let stored = std::fs::read(store.join(&output.images[0].hash)).unwrap();
    let (width, height, _) = decoded_pixels(&stored);
    assert_eq!((width, height), (4, 2));

    // Halving the width halves the height: 4x2 -> 2x1, still pure blue.
    let output = tool
        .execute(json!({"path": "wide.png", "max_width": 2}))
        .await
        .unwrap();
    assert!(output.content.contains("result 2x1"), "{}", output.content);
    let stored = std::fs::read(store.join(&output.images[0].hash)).unwrap();
    let (width, height, pixels) = decoded_pixels(&stored);
    assert_eq!((width, height), (2, 1));
    assert!(
        pixels.iter().all(|pixel| *pixel == [0, 0, 255, 255]),
        "uniform colour must survive the resample: {pixels:?}"
    );

    let error = tool
        .execute(json!({"path": "wide.png", "max_width": 0}))
        .await
        .unwrap_err();
    assert_eq!(error, "`max_width` must be >= 1");
    let error = tool
        .execute(json!({"path": "wide.png", "max_width": "2"}))
        .await
        .unwrap_err();
    assert!(
        error.contains("`max_width` must be a positive integer"),
        "{error}"
    );
}

#[tokio::test]
async fn read_image_crops_before_resizing() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    // 6x2: left half red, right half blue.
    let mut pixels = Vec::new();
    for _y in 0..2 {
        for x in 0..6 {
            pixels.push(if x < 3 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            });
        }
    }
    std::fs::write(temp.path().join("halves.png"), rgba_png(6, 2, &pixels)).unwrap();
    let tool = read_image_tool(&temp, &store);
    let output = tool
        .execute(json!({
            "path": "halves.png",
            "crop": {"x": 3, "y": 0, "width": 3, "height": 2},
            "max_width": 2
        }))
        .await
        .unwrap();
    assert!(
        output.content.contains("original 6x2"),
        "{}",
        output.content
    );
    assert!(output.content.contains("cropped 3x2"), "{}", output.content);
    assert!(output.content.contains("result 2x1"), "{}", output.content);
    let stored = std::fs::read(store.join(&output.images[0].hash)).unwrap();
    let (width, height, pixels) = decoded_pixels(&stored);
    assert_eq!((width, height), (2, 1));
    // Crop FIRST: a resize-first pipeline would blend red into the result.
    assert!(
        pixels.iter().all(|pixel| *pixel == [0, 0, 255, 255]),
        "crop must be applied before the resize: {pixels:?}"
    );
}

#[tokio::test]
async fn read_image_rejects_undecodable_and_oversized_decodes() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    std::fs::write(temp.path().join("fake.png"), b"not an image at all").unwrap();
    let tool = read_image_tool(&temp, &store);
    let error = tool
        .execute(json!({"path": "fake.png", "max_width": 10}))
        .await
        .unwrap_err();
    assert!(
        error.contains("cannot determine the image format"),
        "{error}"
    );

    // A decompression bomb: a VALID single-frame GIF whose logical screen
    // descriptor claims 20000x20000 (only the screen size is patched; the
    // frame stays 4x2, so the container still parses). The header dimension
    // cap rejects it before anything is decoded or allocated.
    let mut bomb = Vec::new();
    image::codecs::gif::GifEncoder::new(&mut bomb)
        .encode_frame(image::Frame::new(image::RgbaImage::from_pixel(
            4,
            2,
            image::Rgba([255, 0, 0, 255]),
        )))
        .unwrap();
    bomb[6..8].copy_from_slice(&20000u16.to_le_bytes());
    bomb[8..10].copy_from_slice(&20000u16.to_le_bytes());
    std::fs::write(temp.path().join("bomb.gif"), &bomb).unwrap();
    let error = tool
        .execute(json!({"path": "bomb.gif", "max_width": 10}))
        .await
        .unwrap_err();
    assert!(error.contains("20000x20000"), "{error}");
    assert!(error.contains("exceeding the decode limit"), "{error}");
    assert!(!std::fs::exists(&store).unwrap());
}

#[tokio::test]
async fn read_image_decodes_only_the_first_gif_frame() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    // Two frames: opaque red, then opaque blue.
    let mut gif = Vec::new();
    {
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut gif);
        encoder
            .encode_frame(image::Frame::new(image::RgbaImage::from_pixel(
                4,
                2,
                image::Rgba([255, 0, 0, 255]),
            )))
            .unwrap();
        encoder
            .encode_frame(image::Frame::new(image::RgbaImage::from_pixel(
                4,
                2,
                image::Rgba([0, 0, 255, 255]),
            )))
            .unwrap();
    }
    std::fs::write(temp.path().join("anim.gif"), &gif).unwrap();
    let tool = read_image_tool(&temp, &store);
    let output = tool
        .execute(json!({"path": "anim.gif", "max_width": 4}))
        .await
        .unwrap();
    assert_eq!(output.images[0].mime, "image/png");
    let stored = std::fs::read(store.join(&output.images[0].hash)).unwrap();
    let (width, height, pixels) = decoded_pixels(&stored);
    assert_eq!((width, height), (4, 2));
    assert!(
        pixels.iter().all(|pixel| *pixel == [255, 0, 0, 255]),
        "only the first GIF frame may reach the attachment: {pixels:?}"
    );
}

#[tokio::test]
async fn compare_images_reports_identical_images_as_zero_with_no_range() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let png = rgba_png(4, 3, &grid_pixels());
    std::fs::write(temp.path().join("before.png"), &png).unwrap();
    std::fs::write(temp.path().join("after.png"), &png).unwrap();
    let tool = compare_images_tool(&temp, &store);
    let output = tool
        .execute(json!({"before": "before.png", "after": "after.png"}))
        .await
        .unwrap();
    assert!(
        output
            .content
            .contains("size 4x3, changed 0 of 12 pixels (0.00%)"),
        "{}",
        output.content
    );
    assert!(output.content.contains("bbox: none"), "{}", output.content);
    assert!(output.content.contains("no diff image attached"));
    assert!(output.images.is_empty());
    assert!(!std::fs::exists(&store).unwrap(), "nothing to store");
}

#[tokio::test]
async fn compare_images_reports_bbox_and_a_black_red_diff_png() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let before = vec![[0, 0, 0, 255]; 12];
    let mut after = before.clone();
    after[5] = [255, 255, 255, 255]; // (x=1, y=1)
    after[10] = [0, 255, 0, 255]; // (x=2, y=2)
    std::fs::write(temp.path().join("before.png"), rgba_png(4, 3, &before)).unwrap();
    std::fs::write(temp.path().join("after.png"), rgba_png(4, 3, &after)).unwrap();
    let tool = compare_images_tool(&temp, &store);
    let output = tool
        .execute(json!({"before": "before.png", "after": "after.png"}))
        .await
        .unwrap();
    assert!(
        output
            .content
            .contains("size 4x3, changed 2 of 12 pixels (16.67%)"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("bbox x=1 y=1 width=2 height=2"),
        "{}",
        output.content
    );
    assert_eq!(output.images.len(), 1);
    assert_eq!(output.images[0].mime, "image/png");
    let stored = std::fs::read(store.join(&output.images[0].hash)).unwrap();
    let (width, height, diff) = decoded_pixels(&stored);
    assert_eq!((width, height), (4, 3));
    let expected: Vec<[u8; 4]> = (0..12)
        .map(|index| {
            if index == 5 || index == 10 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 0, 255]
            }
        })
        .collect();
    assert_eq!(
        diff, expected,
        "unchanged pixels opaque black, changed pixels opaque red"
    );
}

#[tokio::test]
async fn compare_images_treats_alpha_only_changes_as_changed() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    std::fs::write(
        temp.path().join("before.png"),
        rgba_png(2, 2, &[[10, 20, 30, 255]; 4]),
    )
    .unwrap();
    std::fs::write(
        temp.path().join("after.png"),
        rgba_png(
            2,
            2,
            &[
                [10, 20, 30, 0],
                [10, 20, 30, 255],
                [10, 20, 30, 255],
                [10, 20, 30, 255],
            ],
        ),
    )
    .unwrap();
    let tool = compare_images_tool(&temp, &store);
    let output = tool
        .execute(json!({"before": "before.png", "after": "after.png"}))
        .await
        .unwrap();
    assert!(
        output
            .content
            .contains("size 2x2, changed 1 of 4 pixels (25.00%)"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("bbox x=0 y=0 width=1 height=1"),
        "{}",
        output.content
    );
}

#[tokio::test]
async fn compare_images_reports_a_size_mismatch_without_rescaling() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    std::fs::write(
        temp.path().join("before.png"),
        rgba_png(4, 3, &grid_pixels()),
    )
    .unwrap();
    std::fs::write(
        temp.path().join("after.png"),
        rgba_png(5, 3, &[[1, 2, 3, 255]; 15]),
    )
    .unwrap();
    let tool = compare_images_tool(&temp, &store);
    let output = tool
        .execute(json!({"before": "before.png", "after": "after.png"}))
        .await
        .unwrap();
    assert!(
        output
            .content
            .contains("sizes differ: 4x3 (12 pixels) vs 5x3 (15 pixels)"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("not compared and not rescaled"),
        "{}",
        output.content
    );
    assert!(output.images.is_empty());
    assert!(!std::fs::exists(&store).unwrap());
}

#[tokio::test]
async fn compare_images_rejects_bad_inputs_and_respects_capability_paths() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    std::fs::write(temp.path().join("a.png"), rgba_png(2, 2, &[[0; 4]; 4])).unwrap();
    std::fs::write(temp.path().join("notes.txt"), b"text").unwrap();
    let tool = compare_images_tool(&temp, &store);

    // Extension whitelist, identical to read_image.
    let error = tool
        .execute(json!({"before": "a.png", "after": "notes.txt"}))
        .await
        .unwrap_err();
    assert!(
        error.contains("unsupported image type for notes.txt"),
        "{error}"
    );

    // A missing file surfaces the workspace read error.
    let error = tool
        .execute(json!({"before": "a.png", "after": "missing.png"}))
        .await
        .unwrap_err();
    assert!(error.contains("read failed"), "{error}");

    // Decode failures name the offending side.
    std::fs::write(temp.path().join("fake.png"), b"not an image").unwrap();
    let error = tool
        .execute(json!({"before": "fake.png", "after": "a.png"}))
        .await
        .unwrap_err();
    assert!(
        error.contains("cannot determine the image format of fake.png"),
        "{error}"
    );

    // The same 10 MiB input cap applies to both sides.
    std::fs::write(
        temp.path().join("huge.png"),
        vec![0u8; crate::agent::IMAGE_MAX_BYTES + 1],
    )
    .unwrap();
    let error = tool
        .execute(json!({"before": "a.png", "after": "huge.png"}))
        .await
        .unwrap_err();
    assert!(error.contains("exceeding the 10 MiB limit"), "{error}");

    // Workspace capability paths: an unauthorized absolute path is refused.
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("x.png"), b"bytes").unwrap();
    let error = tool
        .execute(json!({
            "before": "a.png",
            "after": outside.path().join("x.png").to_str().unwrap()
        }))
        .await
        .unwrap_err();
    assert!(
        error.contains("absolute path is not within an authorized external root"),
        "{error}"
    );
    assert!(!std::fs::exists(&store).unwrap());
}

/// Store `bytes` under its hash and wrap it as the reference the runner hands
/// to `execute_with_images`.
fn stored_part(store: &std::path::Path, bytes: &[u8], mime: &str) -> crate::agent::ImagePart {
    crate::agent::ImagePart {
        hash: crate::agent::store_image_bytes(store, bytes).unwrap(),
        mime: mime.into(),
    }
}

#[tokio::test]
async fn read_image_reference_selects_in_reverse_order_and_crops() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    // Two attachments in request (message) order: the older grid first, the
    // newer flat blue second.
    let older = rgba_png(4, 3, &grid_pixels());
    let newer = rgba_png(2, 2, &[[0, 0, 255, 255]; 4]);
    let older_part = stored_part(&store, &older, "image/png");
    let newer_part = stored_part(&store, &newer, "image/png");
    let request = vec![older_part.clone(), newer_part.clone()];
    let tool = read_image_tool(&temp, &store);

    // 1 = the LAST image of the request: the newer one, re-attached as-is.
    let output = tool
        .execute_with_images(json!({"image": 1}), &request)
        .await
        .unwrap();
    assert_eq!(output.images, vec![newer_part.clone()]);
    assert_eq!(
        output.content,
        format!(
            "[image read: image #1] (hash {}, image/png, {} bytes)",
            newer_part.hash,
            newer.len()
        ),
        "a reference pass-through must not re-encode or re-store"
    );
    assert_eq!(
        std::fs::read_dir(&store).unwrap().count(),
        2,
        "no cache write for a pass-through"
    );

    // 2 = the one before it: the older grid.
    let output = tool
        .execute_with_images(json!({"image": 2}), &request)
        .await
        .unwrap();
    assert_eq!(output.images[0].hash, older_part.hash);
    assert!(output.content.starts_with("[image read: image #2]"));
    assert!(output.content.contains("image/png, "), "{}", output.content);

    // Crop applies to the SELECTED reference, in its original pixels.
    let output = tool
        .execute_with_images(
            json!({"image": 2, "crop": {"x": 1, "y": 1, "width": 2, "height": 2}}),
            &request,
        )
        .await
        .unwrap();
    assert!(
        output.content.contains("original 4x3, cropped 2x2"),
        "{}",
        output.content
    );
    let stored = std::fs::read(store.join(&output.images[0].hash)).unwrap();
    assert_eq!(
        decoded_pixels(&stored),
        (
            2,
            2,
            vec![
                [10, 10, 0, 255],
                [20, 10, 0, 255],
                [10, 20, 0, 255],
                [20, 20, 0, 255],
            ]
        )
    );
}

#[tokio::test]
async fn compare_images_mixes_paths_and_request_images() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let before_pixels = vec![[0, 0, 0, 255]; 12];
    let mut after_pixels = before_pixels.clone();
    after_pixels[5] = [255, 255, 255, 255];
    after_pixels[10] = [0, 255, 0, 255];
    // The request image is the NEWER attachment: the "after" screenshot.
    let reference = stored_part(&store, &rgba_png(4, 3, &after_pixels), "image/png");
    std::fs::write(
        temp.path().join("before.png"),
        rgba_png(4, 3, &before_pixels),
    )
    .unwrap();
    let request = vec![reference];
    let tool = compare_images_tool(&temp, &store);

    // Path (before) vs request image 1 (after).
    let output = tool
        .execute_with_images(json!({"before": "before.png", "after_image": 1}), &request)
        .await
        .unwrap();
    assert!(
        output
            .content
            .starts_with("[compare_images: before.png vs image #1]"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("changed 2 of 12 pixels (16.67%)"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("bbox x=1 y=1 width=2 height=2"),
        "{}",
        output.content
    );
    assert_eq!(output.images.len(), 1);

    // The reverse mix: request image 1 (before) vs path (after).
    let output = tool
        .execute_with_images(json!({"before_image": 1, "after": "before.png"}), &request)
        .await
        .unwrap();
    assert!(
        output
            .content
            .starts_with("[compare_images: image #1 vs before.png]"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("changed 2 of 12 pixels"),
        "{}",
        output.content
    );
}

#[tokio::test]
async fn compare_images_compares_two_request_images() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let base = vec![[0, 0, 0, 255]; 4];
    let mut tweaked = base.clone();
    // Alpha-only change at (1, 1).
    tweaked[3] = [0, 0, 0, 0];
    let older = stored_part(&store, &rgba_png(2, 2, &base), "image/png");
    let newer = stored_part(&store, &rgba_png(2, 2, &tweaked), "image/png");
    let request = vec![older, newer];
    let tool = compare_images_tool(&temp, &store);

    let output = tool
        .execute_with_images(json!({"before_image": 2, "after_image": 1}), &request)
        .await
        .unwrap();
    assert!(
        output
            .content
            .starts_with("[compare_images: image #2 vs image #1]"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("changed 1 of 4 pixels (25.00%)"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("bbox x=1 y=1 width=1 height=1"),
        "{}",
        output.content
    );

    // The same reference on both sides is identical: 0, no bbox, no image.
    let output = tool
        .execute_with_images(json!({"before_image": 1, "after_image": 1}), &request)
        .await
        .unwrap();
    assert!(
        output.content.contains("changed 0 of 4 pixels (0.00%)"),
        "{}",
        output.content
    );
    assert!(output.content.contains("bbox: none"), "{}", output.content);
    assert!(output.images.is_empty());
}

#[tokio::test]
async fn image_reference_errors_are_explicit() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    let part = stored_part(&store, &rgba_png(2, 2, &[[1, 2, 3, 255]; 4]), "image/png");
    let request = vec![part.clone(), part.clone()];
    let read = read_image_tool(&temp, &store);

    // No image in the request at all.
    let error = read
        .execute_with_images(json!({"image": 1}), &[])
        .await
        .unwrap_err();
    assert!(error.contains("carries no image references"), "{error}");
    // Out of range (3 > 2).
    let error = read
        .execute_with_images(json!({"image": 3}), &request)
        .await
        .unwrap_err();
    assert!(error.contains("`image` 3 is out of range"), "{error}");
    assert!(error.contains("carries 2 image reference(s)"), "{error}");
    // Zero / non-integer indices are rejected before the slice is consulted.
    let error = read
        .execute_with_images(json!({"image": 0}), &request)
        .await
        .unwrap_err();
    assert!(error.contains("must be >= 1"), "{error}");
    let error = read
        .execute_with_images(json!({"image": "1"}), &request)
        .await
        .unwrap_err();
    assert!(error.contains("must be a positive integer"), "{error}");
    // Exactly one source: both, then neither.
    let error = read
        .execute_with_images(json!({"path": "a.png", "image": 1}), &request)
        .await
        .unwrap_err();
    assert!(error.contains("not both"), "{error}");
    let error = read
        .execute_with_images(json!({}), &request)
        .await
        .unwrap_err();
    assert!(error.contains("neither was given"), "{error}");
    // An arbitrary hash is not a legal argument at all.
    let error = read
        .execute_with_images(json!({"hash": part.hash}), &request)
        .await
        .unwrap_err();
    assert!(error.contains("unknown argument `hash`"), "{error}");
    // A slice entry whose hash is not the store's 64-lowercase-hex name is
    // refused before any filesystem access (no traversal, no guessing).
    // (`"A" * 64` is hex-shaped but uppercase, so it can never be a store
    // name; deriving it from the fixture hash would be a flaky fixture.)
    for bad_hash in ["../../etc/passwd".to_string(), "A".repeat(64)] {
        let bad = vec![crate::agent::ImagePart {
            hash: bad_hash.clone(),
            mime: "image/png".into(),
        }];
        let error = read
            .execute_with_images(json!({"image": 1}), &bad)
            .await
            .unwrap_err();
        assert!(
            error.contains("not a 64-character lowercase hex digest"),
            "{bad_hash} -> {error}"
        );
    }
    // Missing from the cache.
    let missing = vec![crate::agent::ImagePart {
        hash: "0".repeat(64),
        mime: "image/png".into(),
    }];
    let error = read
        .execute_with_images(json!({"image": 1}), &missing)
        .await
        .unwrap_err();
    assert!(error.contains("missing from the image cache"), "{error}");
    // Corrupt: the cached bytes do not hash to the file name.
    std::fs::write(store.join(&part.hash), b"not the original bytes").unwrap();
    let error = read
        .execute_with_images(json!({"image": 1}), &request)
        .await
        .unwrap_err();
    assert!(error.contains("is corrupt"), "{error}");

    // compare_images: the per-side XOR and the empty slice are explicit too.
    let compare = compare_images_tool(&temp, &store);
    let error = compare
        .execute_with_images(json!({"before": "a.png"}), &[])
        .await
        .unwrap_err();
    assert!(error.contains("neither was given"), "{error}");
    let error = compare
        .execute_with_images(
            json!({"before": "a.png", "before_image": 1, "after": "a.png"}),
            &[],
        )
        .await
        .unwrap_err();
    assert!(
        error.contains("pass exactly one of `before` or `before_image`, not both"),
        "{error}"
    );
    std::fs::write(temp.path().join("a.png"), rgba_png(2, 2, &[[0; 4]; 4])).unwrap();
    let error = compare
        .execute_with_images(json!({"before_image": 1, "after": "a.png"}), &[])
        .await
        .unwrap_err();
    assert!(error.contains("carries no image references"), "{error}");
}

#[tokio::test]
async fn image_reference_rejects_an_oversize_cache_entry_before_hashing() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("images");
    std::fs::create_dir_all(&store).unwrap();
    // A sparse file one byte past the cap: storing the fixture costs no
    // 10 MiB allocation, and its zero bytes cannot hash to `hash`, so any
    // "corrupt" error here would prove the size check ran too late.
    let hash = "b".repeat(64);
    let file = std::fs::File::create(store.join(&hash)).unwrap();
    file.set_len(crate::agent::IMAGE_MAX_BYTES as u64 + 1)
        .unwrap();
    drop(file);
    let request = vec![crate::agent::ImagePart {
        hash: hash.clone(),
        mime: "image/png".into(),
    }];
    let read = read_image_tool(&temp, &store);
    let error = read
        .execute_with_images(json!({"image": 1}), &request)
        .await
        .unwrap_err();
    assert!(error.contains("exceeds the 10 MiB limit"), "{error}");
    assert!(!error.contains("is corrupt"), "{error}");
    // The limited read must not present its truncated byte count as the
    // file's actual size.
    assert!(
        !error.contains(&(crate::agent::IMAGE_MAX_BYTES + 1).to_string()),
        "{error}"
    );
}

#[test]
fn image_tools_declare_flat_object_schemas() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let tools = read_only_file_tools(&workspace);
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.spec().name)
            .collect::<Vec<_>>(),
        ["read_file", "read_image", "compare_images"]
    );
    let read_image = tools
        .iter()
        .find(|tool| tool.spec().name == "read_image")
        .unwrap()
        .spec();
    assert_eq!(read_image.parameters["type"], "object");
    // Neither source is required on its own: exactly one of path/image must
    // be supplied, which the ROOT schema states in prose — a root `oneOf`
    // would be rejected by OpenAI, so the flat object keeps both optional.
    assert_eq!(read_image.parameters["required"], json!([]));
    for keyword in ["oneOf", "anyOf", "allOf"] {
        assert!(read_image.parameters.get(keyword).is_none());
    }
    let properties = read_image.parameters["properties"].as_object().unwrap();
    let mut keys: Vec<&String> = properties.keys().collect();
    keys.sort();
    assert_eq!(keys, vec!["crop", "image", "max_width", "path"]);
    // `crop` is a nested object (a root `oneOf` would be invalid for the
    // OpenAI tools schema) whose four fields are all required.
    assert_eq!(properties["crop"]["type"], "object");
    assert_eq!(
        properties["crop"]["required"],
        json!(["x", "y", "width", "height"])
    );
    let crop_keys: Vec<&String> = properties["crop"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(crop_keys, vec!["x", "y", "width", "height"]);

    let compare = tools
        .iter()
        .find(|tool| tool.spec().name == "compare_images")
        .unwrap()
        .spec();
    assert_eq!(compare.parameters["type"], "object");
    assert_eq!(compare.parameters["required"], json!([]));
    for keyword in ["oneOf", "anyOf", "allOf"] {
        assert!(compare.parameters.get(keyword).is_none());
    }
    let mut keys: Vec<&String> = compare.parameters["properties"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    keys.sort();
    assert_eq!(keys, vec!["after", "after_image", "before", "before_image"]);
}

#[tokio::test]
async fn background_event_sender_is_shared_across_clones() {
    // Regression: LiveSession and the Delegate tool hold separate clones of
    // the BackgroundTasks registry. Agent::new only calls set_event_sender on
    // the Delegate's clone; the LiveSession's clone must still observe the
    // sender (shared via Arc<Mutex<_>>) so btw subagent spawning does not
    // fail with "background task delivery is unavailable".
    let background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
    let mut a = background.clone();
    let b = background.clone();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    a.set_event_sender(tx);
    assert!(b.completion_delivery_available());
    let started = b.spawn_with_id(
        "label".into(),
        None,
        None,
        None,
        new_exit_slot(),
        |_| {},
        || async move { String::new() },
    );
    assert!(started.is_ok(), "spawn failed: {:?}", started);
}

#[cfg(unix)]
#[test]
fn sandbox_bash_does_not_apply_git_command_scope_config() {
    use std::ffi::OsStr;

    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let sandbox = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: Vec::new(),
        readable_paths: Vec::new(),
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    };
    let (command, _plan) = wrap_bash_command(
        &Shell::detect().unwrap(),
        &workspace,
        "true",
        false,
        &sandbox,
    )
    .unwrap();

    // `get_envs` lists only values explicitly applied to this Command, not
    // arbitrary process environment inherited by its child. None of the
    // Git command-scope keys may be e-agent overrides.
    for name in [
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_KEY_0",
        "GIT_CONFIG_VALUE_0",
        "GIT_CONFIG_KEY_1",
        "GIT_CONFIG_VALUE_1",
    ] {
        assert!(
            !command
                .as_std()
                .get_envs()
                .any(|(configured, _)| configured == OsStr::new(name)),
            "sandbox command must not force {name}"
        );
    }
}

#[tokio::test]
async fn get_context_usage_spec_is_closed_and_direct_execution_is_intercepted() {
    let tool = GetContextUsage;
    let spec = tool.spec();
    assert_eq!(spec.name, "get_context_usage");
    assert_eq!(
        spec.parameters,
        json!({
            "type": "object", "properties": {}, "required": [], "additionalProperties": false
        })
    );
    assert!(
        spec.description
            .contains("most recent successfully completed regular provider request")
    );
    assert!(
        spec.description
            .contains("historical, not an exact next-request forecast")
    );
    assert_eq!(
        tool.execute(json!({})).await.unwrap_err(),
        "get_context_usage is executed by the session runner"
    );
}

#[tokio::test]
async fn request_compaction_spec_is_closed_and_direct_execution_is_intercepted() {
    let tool = RequestCompaction;
    let spec = tool.spec();
    assert_eq!(spec.name, "request_compaction");
    assert_eq!(
        spec.parameters,
        json!({
            "type": "object", "properties": {}, "required": [], "additionalProperties": false
        })
    );
    assert!(
        spec.description
            .contains("meaningful semantic phase boundary")
    );
    assert!(
        spec.description
            .contains("Do not call mechanically every round")
    );
    assert!(
        spec.description
            .contains("80% auto-compaction remains a fallback")
    );
    assert_eq!(
        tool.execute(json!({})).await.unwrap_err(),
        "request_compaction is executed by the session runner"
    );
}

#[test]
fn goal_specs_are_closed_and_generic_specs_stay_open() {
    // Review finding: the Goal tool schemas must reject unknown fields at
    // the SCHEMA level (`additionalProperties: false`); generic tool
    // schemas elsewhere must stay open.
    let get = GetGoal.spec();
    assert_eq!(get.parameters["type"], "object");
    assert_eq!(
        get.parameters["additionalProperties"],
        serde_json::Value::Bool(false),
        "get_goal schema must be closed"
    );
    let update = UpdateGoal.spec();
    assert_eq!(
        update.parameters["additionalProperties"],
        serde_json::Value::Bool(false),
        "update_goal schema must be closed"
    );
    for key in [
        "id",
        "revision",
        "action",
        "progress",
        "blocked_reason",
        "success_criteria",
        "evidence",
    ] {
        assert!(
            update.parameters["properties"].get(key).is_some(),
            "update_goal schema must keep `{key}`"
        );
    }
    // Guard rail: the generic `spec()` helper was NOT closed by this
    // change — file/bash tools (built through it) stay open. `web_search`,
    // `get_background_tasks` and `cancel_background_task` were already
    // closed in the base commit by their own spec builders; untouched.
    let preexisting_closed = [
        "web_search",
        "get_background_tasks",
        "cancel_background_task",
        "request_compaction",
        "get_context_usage",
        // read_output is deliberately CLOSED (see its spec): the pager
        // accepts exactly ref/offset/limit and nothing else.
        "read_output",
        "history",
    ];
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let (tools, _) = builtins_with_web_search(
        workspace,
        None,
        None,
        SandboxPolicy::fixed(None),
        false,
        None,
        None,
    );
    for tool in &tools {
        let name = tool.spec().name;
        if name == "get_goal" || name == "update_goal" {
            continue;
        }
        if preexisting_closed.contains(&name.as_str()) {
            continue;
        }
        let parameters = tool.spec().parameters;
        assert_ne!(
            parameters.get("additionalProperties"),
            Some(&serde_json::Value::Bool(false)),
            "generic tool `{name}` schema must stay open"
        );
    }
}

#[tokio::test]
async fn first_cancel_source_latches_for_live_wrapper() {
    // A delegate wrapper remains registered after its cancel target is
    // aborted. Every request below is accepted; the first must own the
    // eventual completion provenance even if work later writes its exit slot.
    let background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
    let exit_slot = new_exit_slot();
    let slot_for_assertion = exit_slot.clone();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let (trace_tx, trace_rx) = tokio::sync::oneshot::channel::<crate::agent::BackgroundTrace>();
    let target = tokio::spawn(std::future::pending::<()>());
    background
        .spawn_inner(
            "held wrapper".into(),
            None,
            None,
            None,
            None,
            exit_slot,
            Some(target.abort_handle()),
            true,
            |_| {},
            move || async move {
                let _ = release_rx.await;
                "wrapper exited".into()
            },
            move |_, _, trace| {
                let _ = trace_tx.send(trace);
            },
        )
        .expect("spawn wrapper");
    let id = background.running()[0].id;

    assert!(
        background
            .cancel_with_source(id, crate::agent::CancellationSource::User)
            .is_some()
    );
    assert!(
        background
            .cancel_with_source(id, crate::agent::CancellationSource::Agent)
            .is_some()
    );
    assert!(
        background
            .cancel_with_source(id, crate::agent::CancellationSource::System)
            .is_some()
    );

    // Simulate a later work-owned exit-slot write. The registry latch must
    // still win when the wrapper finally leaves the registry.
    *slot_for_assertion.lock().unwrap() = TaskExit {
        exit_code: None,
        signal: Some("SIGKILL".into()),
        status: Some("killed".into()),
        cancellation_source: Some(crate::agent::CancellationSource::System),
    };
    let _ = release_tx.send(());
    let trace = tokio::time::timeout(Duration::from_secs(5), trace_rx)
        .await
        .expect("wrapper completion")
        .expect("trace delivered");
    assert_eq!(
        trace.cancellation_source,
        Some(crate::agent::CancellationSource::User)
    );
    assert!(
        target.await.unwrap_err().is_cancelled(),
        "first cancellation aborted target"
    );
}

#[tokio::test]
async fn cancel_overrides_stale_completed_trace_with_killed() {
    // Race contract (oracle finding 3): run_bash may already have written
    // completed/failed into the exit slot before its wrapper removes the
    // task from the registry. Once cancel() successfully removes the task,
    // the delivered trace MUST be killed/SIGKILL, never the stale status.
    let mut background = BackgroundTasks::new(None, SandboxPolicy::fixed(None));
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    background.set_event_sender(sender.clone());

    let exit_slot = new_exit_slot();
    let slot_for_work = exit_slot.clone();
    // The work writes a stale "completed" trace (as run_bash does on the
    // success path), signals that it did so, then blocks so the task stays
    // registered — exactly the race window before the wrapper removes it.
    let (wrote_tx, wrote_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let started = background
        .spawn_inner(
            "race probe".into(),
            None,
            None,
            None,
            None,
            exit_slot,
            None,
            true,
            |_| {},
            move || async move {
                *slot_for_work.lock().unwrap() = TaskExit {
                    exit_code: Some(0),
                    signal: None,
                    status: Some("completed".into()),
                    cancellation_source: None,
                };
                let _ = wrote_tx.send(());
                let _ = release_rx.await;
                "done".into()
            },
            move |id, output, trace| {
                let _ = sender.send(AgentEvent::BackgroundCompleted {
                    archived_only: false,
                    id,
                    output,
                    label: Some("race probe".into()),
                    started_at_ms: trace.started_at_ms,
                    duration_ms: trace.duration_ms,
                    exit_code: trace.exit_code,
                    signal: trace.signal,
                    status: trace.status,
                    kind: trace.kind,
                    cancellation_source: trace.cancellation_source,
                });
            },
        )
        .expect("spawn_inner succeeds");
    let id = background.running()[0].id;
    assert!(started.contains(&id.to_string()));

    // Wait until the stale trace is in the slot, then cancel: the cancel
    // path removes the task and must override the stale completed trace.
    let _ = tokio::time::timeout(Duration::from_secs(5), wrote_rx)
        .await
        .expect("work must write the stale slot");
    let label = background
        .cancel_with_source(id, crate::agent::CancellationSource::System)
        .expect("cancel must remove the task");
    assert!(label.contains("race probe"));
    let _ = release_tx.send(());

    match tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("cancel must deliver a completion")
        .unwrap()
    {
        AgentEvent::BackgroundCompleted {
            exit_code,
            signal,
            status,
            kind,
            cancellation_source,
            ..
        } => {
            assert_eq!(exit_code, None, "canceled trace has no exit code");
            assert_eq!(signal.as_deref(), Some("SIGKILL"));
            assert_eq!(status.as_deref(), Some("killed"));
            assert_eq!(kind.as_deref(), Some("delegate"));
            assert_eq!(
                cancellation_source,
                Some(crate::agent::CancellationSource::System)
            );
        }
        other => panic!("expected BackgroundCompleted, got {other:?}"),
    }
}

#[test]
fn mark_failed_if_empty_fills_only_empty_slots() {
    // Oracle finding 4: run_bash spawn/IO failures return before the exit
    // slot is populated. The fallback fills a truthful "failed" status but
    // never clobbers explicit killed/completed metadata.
    let mut empty = TaskExit::default();
    mark_failed_if_empty(&mut empty);
    assert_eq!(empty.exit_code, None);
    assert_eq!(empty.signal, None);
    assert_eq!(empty.status.as_deref(), Some("failed"));
    assert_eq!(empty.cancellation_source, None);

    let mut killed = TaskExit {
        exit_code: None,
        signal: Some("SIGKILL".into()),
        status: Some("killed".into()),
        cancellation_source: None,
    };
    mark_failed_if_empty(&mut killed);
    assert_eq!(
        killed.signal.as_deref(),
        Some("SIGKILL"),
        "killed preserved"
    );
    assert_eq!(killed.status.as_deref(), Some("killed"), "killed preserved");

    let mut completed = TaskExit {
        exit_code: Some(0),
        signal: None,
        status: Some("completed".into()),
        cancellation_source: None,
    };
    mark_failed_if_empty(&mut completed);
    assert_eq!(completed.exit_code, Some(0), "completed preserved");
    assert_eq!(
        completed.status.as_deref(),
        Some("completed"),
        "completed preserved"
    );
}

// --- Ancestor-boundary protection (sandbox mount escape regression) ---
//
// Incident: bwrap mounts /home as a WRITABLE tmpfs and only the exact
// workspace as a writable bind, so the workspace parent stayed a writable
// tmpfs and sandboxed bash could create siblings (`parent/OUTSIDE`,
// `parent/bin/...`). The fix installs the nearest existing host ancestor
// of the workspace as an explicit read-only bind before the workspace
// bind (see `ancestor_guards` in tools/bash.rs).

#[cfg(unix)]
fn ancestor_bash(workspace_dir: &std::path::Path, sandbox: crate::config::Sandbox) -> Bash {
    Bash {
        is_main: false,
        workspace: Workspace::new(workspace_dir).unwrap(),
        timeout: Some(Duration::from_secs(20)),
        sender: None,
        background: BackgroundTasks::new(Some(Duration::from_secs(30)), SandboxPolicy::fixed(None)),
        sandbox: SandboxPolicy::fixed(Some(sandbox)),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_workspace_parent_is_protected_foreground() {
    // Real bwrap path, temp host layout `parent/workspace`: writes inside
    // the workspace succeed, writes to the parent/siblings fail and never
    // touch the host.
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let parent = tempfile::tempdir().unwrap();
    let workspace_dir = parent.path().join("workspace");
    std::fs::create_dir(&workspace_dir).unwrap();
    std::fs::create_dir(parent.path().join("bin")).unwrap();
    let tool = ancestor_bash(&workspace_dir, sandbox);
    // Inside the workspace: writable as configured.
    tool.execute(json!({"command": "echo hi > inside.txt"}))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace_dir.join("inside.txt")).unwrap(),
        "hi\n"
    );
    // The workspace parent is the read-only ancestor guard: creating
    // siblings of the workspace must fail.
    let outside = parent.path().join("OUTSIDE");
    let result = tool
        .execute(json!({"command": format!("touch {}/OUTSIDE", parent.path().display())}))
        .await;
    assert!(result.is_err(), "write to workspace parent must fail");
    assert!(!outside.exists(), "host must never gain the escape file");
    // Existing sibling directories are visible but read-only too.
    let result = tool
        .execute(json!({"command": format!("touch {}/bin/EVIL", parent.path().display())}))
        .await;
    assert!(result.is_err(), "write to a sibling directory must fail");
    assert!(!parent.path().join("bin/EVIL").exists());
    // Existing sibling directories are now HIDDEN entirely: the guard
    // shadows the host parent with an empty tmpfs, because importing the
    // host directory would also import pre-existing writable nested host
    // submounts (`--remount-ro` locks only the named mount point, never
    // nested mounts). The path exists (the tmpfs mount point) but the
    // host sibling must not be reachable.
    let listing = tool
        .execute(json!({"command": format!("ls {}", parent.path().display())}))
        .await
        .unwrap()
        .content;
    assert!(listing.contains("workspace"), "{listing}");
    assert!(
        !listing.contains("bin"),
        "unconfigured host siblings must be hidden, not imported: {listing}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_workspace_parent_is_protected_background_and_detached() {
    // The non-detached background and detached paths run through the same
    // `run_bash` / `build_bwrap_plan` as the foreground; verify the
    // boundary holds through both real spawn paths, not only argv shape.
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let parent = tempfile::tempdir().unwrap();
    let workspace_dir = parent.path().join("workspace");
    std::fs::create_dir(&workspace_dir).unwrap();

    // Non-detached background: completion carries the command output.
    let (bash, mut receiver) = background_bash(&parent, Duration::from_secs(30));
    let mut bash = bash;
    bash.workspace = Workspace::new(&workspace_dir).unwrap();
    bash.sandbox = SandboxPolicy::fixed(Some(sandbox.clone()));
    let started = bash
        .execute(json!({
            "command": format!("touch {}/OUTSIDE_BG && echo ESCAPED || echo BLOCKED", parent.path().display()),
            "background": true
        }))
        .await
        .unwrap()
        .content;
    assert!(started.starts_with("started background task"), "{started}");
    let event = tokio::time::timeout(Duration::from_secs(20), receiver.recv())
        .await
        .expect("timed out waiting for the background completion")
        .unwrap();
    let AgentEvent::BackgroundCompleted { output, .. } = event else {
        panic!("expected BackgroundCompleted");
    };
    assert!(output.contains("BLOCKED"), "{output}");
    assert!(!parent.path().join("OUTSIDE_BG").exists(), "{output}");

    // Detached: no completion is delivered, so the command writes a
    // sentinel INSIDE the workspace (the only writable place) to prove it
    // ran, while the parent write must still be blocked on the host.
    let (bash, _rx) = background_bash(&parent, Duration::from_secs(30));
    let mut bash = bash;
    bash.workspace = Workspace::new(&workspace_dir).unwrap();
    bash.sandbox = SandboxPolicy::fixed(Some(sandbox));
    let started = bash
        .execute(json!({
            "command": format!(
                "touch {}/OUTSIDE_DETACHED; touch detached-ran",
                parent.path().display()
            ),
            "background": true,
            "detached": true
        }))
        .await
        .unwrap()
        .content;
    assert!(started.starts_with("started background task"), "{started}");
    // No completion event for detached tasks: poll the in-workspace
    // sentinel (host-visible, workspace is writable through the bind).
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !workspace_dir.join("detached-ran").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "detached sandboxed command never ran"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        !parent.path().join("OUTSIDE_DETACHED").exists(),
        "detached bash escaped the ancestor boundary"
    );
}

/// `apply_to_main = false` + detached background: the main session's detached
/// task runs on the host while the subagent's detached task stays inside the
/// sandbox, using the SAME shared policy cell (never mutated/frozen).
#[cfg(unix)]
#[tokio::test]
async fn child_only_policy_background_detached_follows_assembly_identity() {
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    let parent = tempfile::tempdir().unwrap();
    let workspace_dir = parent.path().join("workspace");
    std::fs::create_dir(&workspace_dir).unwrap();
    let policy_value = child_only(sandbox().unwrap());
    let policy = SandboxPolicy::fixed(Some(policy_value.clone()));
    let main = live_bash_as(&workspace_dir, &policy, false, true);
    let child = live_bash_as(&workspace_dir, &policy, false, false);

    main.execute(json!({
        "command": format!(
            "printf main > '{}/MAIN_DETACHED'; printf main > main-detached-ran",
            parent.path().display()
        ),
        "background": true,
        "detached": true
    }))
    .await
    .expect("the main detached command starts");
    child
        .execute(json!({
            "command": format!(
                "printf child > '{}/CHILD_DETACHED'; printf child > child-detached-ran",
                parent.path().display()
            ),
            "background": true,
            "detached": true
        }))
        .await
        .expect("the child detached command starts");

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !workspace_dir.join("main-detached-ran").exists()
        || !workspace_dir.join("child-detached-ran").exists()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "detached commands never ran"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        std::fs::read_to_string(parent.path().join("MAIN_DETACHED")).unwrap(),
        "main",
        "the main detached task runs unsandboxed on the host"
    );
    assert!(
        !parent.path().join("CHILD_DETACHED").exists(),
        "the subagent detached task must stay sandboxed"
    );
    for background in [&main.background, &child.background] {
        for id in background.all_running_ids() {
            background.cancel_with_source(id, crate::agent::CancellationSource::User);
        }
    }
    assert_eq!(policy.snapshot(), Some(policy_value));
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_read_only_workspace_parent_guard_keeps_workspace_read_only() {
    // With workspace_writable = false the workspace bind stays read-only
    // AND the ancestor guard must not accidentally re-open anything.
    let Some(mut sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    sandbox.workspace_writable = false;
    let parent = tempfile::tempdir().unwrap();
    let workspace_dir = parent.path().join("workspace");
    std::fs::create_dir(&workspace_dir).unwrap();
    let tool = ancestor_bash(&workspace_dir, sandbox);
    assert!(
        tool.execute(json!({"command": "touch denied"}))
            .await
            .is_err(),
        "read-only workspace must reject writes"
    );
    assert!(
        tool.execute(json!({"command": format!("touch {}/OUTSIDE", parent.path().display())}))
            .await
            .is_err(),
        "parent must stay protected"
    );
    assert!(!workspace_dir.join("denied").exists());
    assert!(!parent.path().join("OUTSIDE").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_explicit_writable_ancestor_keeps_its_grant() {
    // INTENTIONAL CAPABILITY GRANT: an explicitly configured writable
    // ancestor of the workspace keeps its writable authority — the fix
    // must not silently narrow it. The guard then protects the grant's
    // OWN parent, so unconfigured higher siblings stay read-only.
    let Some(mut sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let grandparent = tempfile::tempdir().unwrap();
    let parent = grandparent.path().join("parent");
    let workspace_dir = parent.join("workspace");
    std::fs::create_dir(&parent).unwrap();
    std::fs::create_dir(&workspace_dir).unwrap();
    sandbox.writable_paths = vec![parent.to_str().unwrap().to_owned()];
    let tool = ancestor_bash(&workspace_dir, sandbox);
    // The configured writable ancestor retains its grant: siblings of the
    // workspace under it are writable — this is the configured behavior.
    tool.execute(json!({"command": format!("touch {}/GRANTED", parent.display())}))
        .await
        .unwrap();
    assert!(parent.join("GRANTED").exists());
    // The grandparent above the grant is the guard: read-only.
    assert!(
        tool.execute(json!({"command": format!("touch {}/OUTSIDE", grandparent.path().display())}))
            .await
            .is_err(),
        "unconfigured ancestor above the grant must be protected"
    );
    assert!(!grandparent.path().join("OUTSIDE").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_home_tmpfs_shape_parent_guard_regression() {
    // Reproduce the incident shape with temp dirs: the workspace lives two
    // levels below a tmpfs-mounted ancestor (like /home), and only the
    // exact child was bound writable. The parent must now be read-only.
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let home_like = tempfile::tempdir().unwrap();
    let user_like = home_like.path().join("user");
    let parent = user_like.join("openclaw_sandbox");
    let workspace_dir = parent.join("closure");
    std::fs::create_dir(&user_like).unwrap();
    std::fs::create_dir(&parent).unwrap();
    std::fs::create_dir(&workspace_dir).unwrap();
    let tool = ancestor_bash(&workspace_dir, sandbox);
    tool.execute(json!({"command": "touch inside.txt"}))
        .await
        .unwrap();
    assert!(workspace_dir.join("inside.txt").exists());
    assert!(
        tool.execute(json!({"command": format!("touch {}/WRITE_TEST", parent.display())}))
            .await
            .is_err(),
        "the incident write must now fail"
    );
    assert!(!parent.join("WRITE_TEST").exists());
    assert!(
        tool.execute(json!({"command": format!("mkdir -p {}/bin && touch {}/bin/x", parent.display(), parent.display())}))
            .await
            .is_err(),
        "the incident bin/ write must now fail"
    );
    assert!(!parent.join("bin").exists());
}

/// True when this process can create mounts in a private user+mount
/// namespace (the prerequisite for staging a nested host submount).
#[cfg(unix)]
fn can_unshare_mounts() -> bool {
    std::process::Command::new("unshare")
        .args(["-rm", "true"])
        .status()
        .ok()
        .is_some_and(|status| status.success())
}

/// Run a REAL bwrap invocation (the production `build_bwrap_plan`
/// argument vector plus the shell program, exactly as `run_bash` spawns
/// it) as a synchronous child process in the CURRENT process's mount
/// namespace. Used by the nested-submount test, which runs inside a
/// staged `unshare -rm` namespace: the bwrap child inherits that staged
/// mount namespace, so the nested tmpfs is genuinely present before
/// bwrap builds its own mounts. Any spawn or non-zero exit is an Err —
/// never silently converted into the expected `blocked` outcome.
#[cfg(unix)]
fn run_real_bwrap_in_current_namespace(
    workspace_dir: &std::path::Path,
    sandbox: &crate::config::Sandbox,
    shell_script: &str,
) -> Result<String, String> {
    use std::os::unix::process::CommandExt;
    let workspace = Workspace::new(workspace_dir).map_err(|e| format!("workspace: {e}"))?;
    let root_str = workspace.root().to_string_lossy().into_owned();
    let plan = super::bash::build_bwrap_plan(
        &workspace,
        sandbox,
        false,
        sandbox.network,
        &root_str,
        None,
    )?;
    let shell = Shell::detect().map_err(|e| format!("shell detect: {e}"))?;
    let mut cmd = std::process::Command::new("bwrap");
    cmd.args(&plan.args);
    cmd.arg(&shell.executable);
    cmd.args(shell.command_args(shell_script));
    let numbers = plan.numbers.clone();
    if !numbers.is_empty() {
        // SAFETY: pre_exec runs in the forked child before exec; the
        // closure only touches the plan fds with async-signal-safe fcntl.
        unsafe { cmd.pre_exec(super::bash::clear_cloexec_pre_exec(numbers)) };
    }
    let output = cmd.output().map_err(|e| format!("bwrap spawn: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        return Err(format!(
            "bwrap exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(stdout)
}

/// Body of the nested-submount test, executed INSIDE the staged
/// `unshare -rm` user+mount namespace via `--test-threads=1` recursion.
/// The nested tmpfs is mounted by the caller before this runs; every
/// setup/verification/bwrap failure here is a hard panic (a real test
/// failure), never a masked `blocked`.
#[cfg(unix)]
fn nested_host_submount_test_body() {
    let sandbox = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: Vec::new(),
        readable_paths: Vec::new(),
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    };
    let parent = tempfile::tempdir().unwrap();
    let workspace_dir = parent.path().join("workspace");
    let nested = parent.path().join("nested");
    std::fs::create_dir(&workspace_dir).unwrap();
    std::fs::create_dir(&nested).unwrap();
    let parent_str = parent.path().to_string_lossy().into_owned();
    let nested_str = nested.to_string_lossy().into_owned();

    // Stage the nested tmpfs as a REAL pre-existing writable submount
    // under the guarded ancestor, in THIS process's private mount
    // namespace. Any mount failure is a fatal setup error.
    let status = std::process::Command::new("mount")
        .args(["-t", "tmpfs", "tmpfs", &nested_str])
        .status()
        .expect("failed to spawn mount");
    assert!(
        status.success(),
        "staging the nested tmpfs failed: {status}"
    );

    // Sanity, from THIS namespace: the nested tmpfs must be a writable
    // mount point BEFORE bwrap runs. Remove the sentinel afterwards so
    // only sandbox-produced artifacts count below.
    let sentinel = nested.join("STAGING_SENTINEL");
    std::fs::write(&sentinel, b"staged\n").expect("the staged tmpfs must be writable");
    std::fs::remove_file(&sentinel).unwrap();
    let mounted = std::fs::read_to_string("/proc/self/mountinfo")
        .expect("mountinfo must be readable inside the staged namespace");
    assert!(
        mounted.contains(&format!(" {nested_str} ")),
        "the nested tmpfs must be a mount point in the staged namespace"
    );

    // Run the REAL sandboxed bwrap command from within this staged mount
    // namespace: the nested submount is genuinely present before bwrap
    // builds its own mounts. In-sandbox assertions are hard shell
    // failures (no `|| echo blocked` masking): the sandboxed bash must
    // see the guard as an EMPTY tmpfs (the nested host submount and its
    // pre-staged content hidden) and must fail to write through either
    // the nested path or the guard itself.
    let script = format!(
        "set -eu; \
         command -v mountpoint >/dev/null || {{ echo MOUNTPOINT-UNAVAILABLE; exit 1; }}; \
         mountpoint -q / || {{ echo MOUNTPOINT-SELFTEST-FAILED; exit 1; }}; \
         if mp_err=$(mountpoint -q {nested_str} 2>&1); then \
             echo NESTED-STILL-A-MOUNT; exit 1; \
         elif [ $? -ne 1 ]; then \
             echo \"MOUNTPOINT-ERROR: $mp_err\"; exit 1; \
         fi; \
         if [ -e {nested_str} ]; then echo NESTED-VISIBLE; exit 1; fi; \
         if touch {nested_str}/ESCAPED 2>/dev/null; then echo NESTED-WRITABLE; exit 1; fi; \
         if touch {parent_str}/NESTED_WRITE 2>/dev/null; then echo GUARD-WRITABLE; exit 1; fi; \
         echo blocked"
    );
    let out = run_real_bwrap_in_current_namespace(&workspace_dir, &sandbox, &script)
        .unwrap_or_else(|e| panic!("sandboxed bwrap run failed inside the staged namespace: {e}"));
    assert_eq!(
        out.trim(),
        "blocked",
        "sandboxed bash must see neither the nested submount nor the guard as writable: {out}"
    );

    // While the staged namespace is still alive, verify from THIS
    // namespace that no artifact landed through the namespace-local
    // tmpfs, then unmount it and verify the HOST underlying directory is
    // untouched too.
    assert!(
        !nested.join("ESCAPED").exists(),
        "write through a nested host submount under the guard must never land"
    );
    let status = std::process::Command::new("umount")
        .arg(&nested_str)
        .status()
        .expect("failed to spawn umount");
    assert!(
        status.success(),
        "umount of the nested tmpfs failed: {status}"
    );
    assert!(
        !nested.join("ESCAPED").exists(),
        "the host directory beneath the nested submount must be untouched"
    );
    assert!(
        !parent.path().join("NESTED_WRITE").exists(),
        "the guard itself must stay read-only on the host"
    );
    eprintln!(
        "NESTED-EVIDENCE: staged tmpfs at {nested_str} was verified writable and present in \
         /proc/self/mountinfo of the staged namespace; the real bwrap command ran inside that \
         same namespace, saw no nested mount point (`mountpoint -q` inside bwrap), wrote nothing \
         through it, and the guard stayed read-only (probe output: {})",
        out.trim()
    );
}

#[cfg(unix)]
#[test]
fn sandbox_nested_host_submount_under_guard_cannot_escape() {
    // A pre-existing WRITABLE nested host submount beneath the guarded
    // ancestor must not leak into the sandbox: a host bind of the guard
    // would import it wholesale and `--remount-ro` locks only the named
    // mount point, never nested mounts — so the guard must be an empty
    // tmpfs that hides it.
    //
    // Two-phase test so the REAL bwrap invocation inherits the staged
    // mount namespace (nsenter-inside-bwrap cannot see the staging
    // namespace's /proc once bwrap unshares its own PID namespace — that
    // was the false positive this replaces):
    //   phase 1 (this process): `unshare -rm` re-executes the test
    //     binary running ONLY this test with `--test-threads=1`;
    //   phase 2 (inside the namespace): the same test function mounts a
    //     real writable tmpfs at parent/nested, verifies it via
    //     /proc/self/mountinfo, runs the real bwrap sandbox with the
    //     submount already present, and asserts no artifact lands.
    if std::env::var_os("E_AGENT_NESTED_SUBMOUNT_PHASE2").is_some() {
        nested_host_submount_test_body();
        return;
    }
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping nested-submount sandbox test");
        return;
    }
    if !can_unshare_mounts() {
        eprintln!(
            "user+mount namespaces unavailable (unshare -rm failed); skipping nested-submount sandbox test"
        );
        return;
    }
    if !can_mount_tmpfs_in_userns() {
        eprintln!(
            "tmpfs mounts in a user namespace unavailable; skipping nested-submount sandbox test"
        );
        return;
    }
    // Phase 1: re-run this exact test inside a private user+mount
    // namespace. Failure to spawn or a non-zero exit is a FATAL test
    // failure — prerequisites were verified above.
    let exe = std::env::current_exe().expect("cannot locate the test binary");
    let output = std::process::Command::new("unshare")
        .args(["-rm", "--", &exe.to_string_lossy()])
        .args([
            "--exact",
            "tools::tests::sandbox_nested_host_submount_under_guard_cannot_escape",
            "--test-threads=1",
            "--nocapture",
        ])
        .env("E_AGENT_NESTED_SUBMOUNT_PHASE2", "1")
        .output()
        .expect("failed to spawn the namespaced test child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    eprintln!("namespaced nested-submount child output:\n{stdout}\n{stderr}");
    assert!(
        output.status.success(),
        "namespaced nested-submount test failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("1 passed"),
        "the namespaced test must have actually run: {stdout}"
    );
    assert!(
        !stdout.contains("0 passed"),
        "the namespaced test was filtered out: {stdout}"
    );
}

/// True when a private user+mount namespace can mount a tmpfs (kernel
/// may allow `unshare -rm` but forbid tmpfs mounts, e.g. some container
/// seccomp/AppArmor profiles).
#[cfg(unix)]
fn can_mount_tmpfs_in_userns() -> bool {
    // Local setup failures (tempdir/create_dir) are FATAL test errors,
    // not a masked environment skip; only the external capability check
    // (unshare/mount/tmpfs) may legitimately report "unavailable".
    let probe = tempfile::tempdir().expect("probe tempdir must be creatable");
    let target = probe.path().join("mnt");
    std::fs::create_dir(&target).expect("probe mount target dir must be creatable");
    let output = std::process::Command::new("unshare")
        .args([
            "-rm",
            "mount",
            "-t",
            "tmpfs",
            "tmpfs",
            &target.to_string_lossy(),
        ])
        .output()
        .expect("failed to spawn the unshare/mount tmpfs probe");
    let ok = output.status.success();
    if !ok {
        eprintln!(
            "tmpfs-in-userns probe failed (status {}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    ok
}

#[cfg(unix)]
#[test]
fn ancestor_guard_plan_ordering_and_edge_cases() {
    // Pure plan tests (no bwrap needed): the guard is an --ro-bind at the
    // workspace parent installed BEFORE the workspace bind, and no later
    // generic mount re-opens the parent.
    // Pure plan construction needs no bwrap installation: build the
    // policy struct directly so these tests also run where bwrap is
    // missing.
    let base = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: Vec::new(),
        readable_paths: Vec::new(),
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    };
    let parent = tempfile::tempdir().unwrap();
    let workspace_dir = parent.path().join("workspace");
    std::fs::create_dir(&workspace_dir).unwrap();
    // The policy-parent projection only runs when the policy parent
    // exists on the host; create it (with a config) so the plan really
    // contains the descriptor-pinned projection.
    std::fs::create_dir(workspace_dir.join(".e-agent")).unwrap();
    std::fs::write(workspace_dir.join(".e-agent/config.toml"), b"").unwrap();
    let workspace = Workspace::new(&workspace_dir).unwrap();
    let root_str = workspace.root().to_string_lossy().into_owned();
    let plan =
        super::bash::build_bwrap_plan(&workspace, &base, false, true, &root_str, None).unwrap();
    let args: Vec<String> = plan
        .args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let parent_str = parent.path().to_string_lossy().into_owned();
    let guard = args
        .windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == parent_str)
        .expect("ancestor guard tmpfs missing from the plan");
    let lock = args
        .windows(2)
        .position(|w| w[0] == "--remount-ro" && w[1] == parent_str)
        .expect("ancestor guard --remount-ro lock missing from the plan");
    let workspace_bind = args
        .windows(3)
        .rposition(|w| {
            (w[0] == "--bind" || w[0] == "--ro-bind") && w[1] == root_str && w[2] == root_str
        })
        .expect("workspace bind missing from the plan");
    assert!(
        guard < workspace_bind && workspace_bind < lock,
        "ancestor guard must be shadowed first and locked after the workspace bind: {args:?}"
    );
    // Nothing after the lock re-binds the parent itself.
    assert!(
        !args[lock..]
            .windows(3)
            .any(|w| (w[0] == "--bind" || w[0] == "--ro-bind") && w[2] == parent_str),
        "the workspace parent must never be re-bound after its lock: {args:?}"
    );
    // The descriptor-pinned policy-parent projection must remain present
    // and correctly ordered: its `--tmpfs <root>/.e-agent` shadows the
    // policy parent AFTER the workspace bind, so no bind (workspace,
    // alias or explicit descendant) can shadow the policy file.
    let policy_parent_str = workspace
        .policy_anchor()
        .parent()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let projection = args
        .windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == policy_parent_str)
        .unwrap_or_else(|| panic!("policy-parent projection missing from the plan: {args:?}"));
    let projection_lock = args
        .windows(2)
        .rposition(|w| w[0] == "--remount-ro" && w[1] == policy_parent_str)
        .expect("policy-parent projection lock missing from the plan");
    assert!(
        workspace_bind < projection && projection < projection_lock,
        "policy projection must shadow the policy parent after the workspace bind: {args:?}"
    );

    // Edge case: workspace at / fails closed (no parent to protect) —
    // `ancestor_guards` is the fail-closed decision point.
    let error = super::bash::ancestor_guards(std::path::Path::new("/"), &[])
        .expect_err("workspace at / must fail closed");
    assert!(error.contains("fail closed"), "{error}");

    // Edge case: a direct parent that requires guarding / fails closed too.
    let error = super::bash::ancestor_guards(std::path::Path::new("/anything"), &[])
        .expect_err("a guard at / must fail closed");
    assert!(error.contains("fail closed"), "{error}");

    // Edge case: missing intermediate ancestors are skipped — the guard
    // lands on the nearest EXISTING ancestor.
    let gone = parent.path().join("gone");
    let deeper = gone.join("deeper");
    std::fs::create_dir_all(&deeper).unwrap();
    // The workspace root must exist (Workspace::new canonicalizes it); its
    // PARENT `gone` then disappears before the plan is built.
    let deep_ws = Workspace::new(&deeper).unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    let deep_root = deep_ws.root().to_string_lossy().into_owned();
    let plan =
        super::bash::build_bwrap_plan(&deep_ws, &base, false, true, &deep_root, None).unwrap();
    let args: Vec<String> = plan
        .args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // The guard skipped the missing parent and pinned the nearest existing
    // ancestor (the temp root), locked read-only before the workspace bind.
    let root_temp = parent.path().to_string_lossy().into_owned();
    let guard = args
        .windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == root_temp)
        .unwrap_or_else(|| panic!("guard must shadow the nearest existing ancestor: {args:?}"));
    let lock = args
        .windows(2)
        .position(|w| w[0] == "--remount-ro" && w[1] == root_temp)
        .expect("guard lock missing");
    let workspace_bind = args
        .windows(3)
        .rposition(|w| {
            (w[0] == "--bind" || w[0] == "--ro-bind") && w[1] == deep_root && w[2] == deep_root
        })
        .expect("workspace bind missing");
    assert!(guard < workspace_bind && workspace_bind < lock, "{args:?}");
}

#[cfg(unix)]
#[test]
fn gpu_binds_plan_ordering_and_opt_in() {
    // Pure plan inspection (no bwrap): `[sandbox] gpu = true` adds
    // `--dev-bind-try` pairs for the AMD nodes, and they must follow the
    // `--dev /dev` pair that starts the minimal devtmpfs — a bind before it
    // would be shadowed by that fresh /dev.
    let workspace_dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(workspace_dir.path()).unwrap();
    let root_str = workspace.root().to_string_lossy().into_owned();
    let gpu_policy = crate::config::Sandbox {
        apply_to_main: true,
        gpu: true,
        ..crate::config::Sandbox::default()
    };
    let plan = super::bash::build_bwrap_plan(&workspace, &gpu_policy, false, true, &root_str, None)
        .unwrap();
    let args: Vec<String> = plan
        .args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let dev = args
        .windows(2)
        .position(|w| w[0] == "--dev" && w[1] == "/dev")
        .expect("the plan must start the minimal /dev devtmpfs");
    for node in ["/dev/kfd", "/dev/dri"] {
        let bind = args
            .windows(3)
            .position(|w| w[0] == "--dev-bind-try" && w[1] == node && w[2] == node)
            .unwrap_or_else(|| panic!("missing --dev-bind-try {node} {node}: {args:?}"));
        assert!(
            dev < bind,
            "{node} must be bound after --dev /dev, not shadowed by it: {args:?}"
        );
    }
    // The AMD runtime needs these sysfs subtrees read-only. `/sys/class/kfd`
    // is the class pathname the profiler opens; its device link resolves into
    // `/sys/devices`. `/sys/class/drm` supports render-node enumeration. The
    // host running this plan test has no KFD device, so this verifies plan
    // construction, not real ROCm enumeration.
    for path in [
        "/sys/devices",
        "/sys/dev/char",
        "/sys/class/kfd",
        "/sys/class/drm",
        "/sys/module/amdgpu",
    ] {
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--ro-bind-try" && w[1] == path && w[2] == path),
            "gpu = true must grant {path} read-only: {args:?}"
        );
    }
    // Last-wins precedence: the device/sysfs grants must come after every
    // configured mount, or a configured read-only path overlapping a device
    // node would land an MS_NODEV bind over the device and silently make it
    // unopenable.
    let configure = |extra: &str| -> Vec<String> {
        let policy = super::bash::build_bwrap_plan(
            &workspace,
            &crate::config::Sandbox {
                apply_to_main: true,
                gpu: true,
                readable_paths: vec![extra.to_owned()],
                ..crate::config::Sandbox::default()
            },
            false,
            true,
            &root_str,
            None,
        )
        .unwrap();
        policy
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    };
    // /dev is bindable as a configured readable path (it exists); the plan
    // must still place the AMD device binds after that generic bind.
    let configured = configure("/dev");
    let generic = configured
        .windows(3)
        .position(|w| w[0] == "--ro-bind-try" && w[1] == "/dev" && w[2] == "/dev")
        .expect("the configured /dev mount must be present");
    let kfd = configured
        .windows(3)
        .position(|w| w[0] == "--dev-bind-try" && w[1] == "/dev/kfd" && w[2] == "/dev/kfd")
        .expect("the gpu device bind must be present");
    assert!(
        generic < kfd,
        "the GPU device bind must win over a configured /dev mount: {configured:?}"
    );
    // The sysfs grants need the same precedence: a configured read-only
    // `/sys` mounts the whole tree BEFORE the GPU loop, so the class subtrees
    // must be re-bound after it or the generic mount would shadow them.
    let configured_sys = configure("/sys");
    let generic_sys = configured_sys
        .windows(3)
        .position(|w| w[0] == "--ro-bind-try" && w[1] == "/sys" && w[2] == "/sys")
        .expect("the configured /sys mount must be present");
    for path in ["/sys/class/kfd", "/sys/class/drm"] {
        let grant = configured_sys
            .windows(3)
            .position(|w| w[0] == "--ro-bind-try" && w[1] == path && w[2] == path)
            .unwrap_or_else(|| panic!("missing GPU sysfs grant {path}: {configured_sys:?}"));
        assert!(
            generic_sys < grant,
            "{path} must win over a configured /sys mount: {configured_sys:?}"
        );
    }
    // Off by default: the same workspace without gpu carries no device binds
    // and no sysfs grants.
    let plain = crate::config::Sandbox::default();
    let plan =
        super::bash::build_bwrap_plan(&workspace, &plain, false, true, &root_str, None).unwrap();
    assert!(
        !plan.args.iter().any(|arg| arg == "--dev-bind-try"),
        "gpu = false must not bind any device node"
    );
    for path in [
        "/sys/devices",
        "/sys/dev/char",
        "/sys/class/kfd",
        "/sys/class/drm",
        "/sys/module/amdgpu",
    ] {
        assert!(
            !plan.args.iter().any(|arg| arg == path),
            "gpu = false must not grant any sysfs path: {path}"
        );
    }
}

/// Host acceptance test for `[sandbox] gpu = true` on an AMD/ROCm host.
///
/// Ignored by default: it requires a real AMD GPU, a host ROCm installation,
/// a ROCm-built PyTorch and a working `bwrap`. Run it on the HOST (never from
/// inside another sandbox) via `scripts/verify_gpu_sandbox.sh`, or directly:
///
/// ```sh
/// E_AGENT_GPU_ACCEPTANCE_PYTHON=/path/to/venv/bin/python \
/// E_AGENT_GPU_ACCEPTANCE_ROCMINFO=/opt/rocm/bin/rocminfo \
/// cargo test --lib -- --ignored --nocapture --exact \
///     tools::tests::gpu_acceptance_amd_rocm_sandbox
/// ```
///
/// It goes through the REAL production path — `bash_tool` → `Bash::execute` →
/// `run_bash` → `wrap_bash_command` → `build_bwrap_plan` — and resolves the
/// policy through the REAL config resolver (`Config::load_for_workspace` +
/// `Config::sandbox`) from a temporary global config, so the user's global
/// policy is never read.
///
/// Environment (no host path is hardcoded):
/// - `E_AGENT_GPU_ACCEPTANCE_PYTHON` (required): host Python whose interpreter
///   has a ROCm-built PyTorch (its environment root is granted read-only).
/// - `E_AGENT_GPU_ACCEPTANCE_ROCMINFO` (required): host `rocminfo`; its ROCm
///   prefix is granted read-only.
/// - `E_AGENT_GPU_ACCEPTANCE_READABLE` (optional, `:`-separated): extra
///   read-only roots to grant inside the sandbox.
/// - `E_AGENT_GPU_ACCEPTANCE_WORKSPACE` (optional): workspace directory; a
///   fresh temporary directory is used when unset.
/// - `E_AGENT_GPU_ACCEPTANCE_ARCH` (optional, default `gfx1201`): the GPU
///   architecture the acceptance run must enumerate AND compute on.
/// - `E_AGENT_GPU_ACCEPTANCE_GPU` (optional, default `true`): `false` runs the
///   negative control on the same path — with `gpu = false` the sandbox must
///   NOT expose the GPU (no `/dev/kfd`, no rocminfo agents, no HIP device).
///
/// Runtime failures are hard failures: there is no SKIP for a host that has
/// the toolchain but cannot use the GPU.
#[cfg(all(unix, target_os = "linux"))]
#[ignore = "host GPU acceptance: needs bwrap + ROCm + ROCm-built PyTorch; set E_AGENT_GPU_ACCEPTANCE_PYTHON/E_AGENT_GPU_ACCEPTANCE_ROCMINFO"]
#[tokio::test]
async fn gpu_acceptance_amd_rocm_sandbox() {
    let python = required_env_path("E_AGENT_GPU_ACCEPTANCE_PYTHON");
    let rocminfo = required_env_path("E_AGENT_GPU_ACCEPTANCE_ROCMINFO");
    let arch = std::env::var("E_AGENT_GPU_ACCEPTANCE_ARCH").unwrap_or_else(|_| "gfx1201".into());
    let gpu = std::env::var("E_AGENT_GPU_ACCEPTANCE_GPU").map_or(true, |value| value != "false");
    // ROCm prefix: `<prefix>/bin/rocminfo` (a `/usr/bin/rocminfo` resolves to
    // `/usr`, already mounted read-only by the sandbox).
    let rocm_root = rocminfo
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("/usr"))
        .to_path_buf();
    let mut readable = vec![
        rocm_root.display().to_string(),
        python_environment_root(&python).display().to_string(),
    ];
    if let Ok(extra) = std::env::var("E_AGENT_GPU_ACCEPTANCE_READABLE") {
        readable.extend(
            extra
                .split(':')
                .filter(|path| !path.is_empty())
                .map(str::to_owned),
        );
    }

    let tempdir;
    let workspace_path = match std::env::var_os("E_AGENT_GPU_ACCEPTANCE_WORKSPACE") {
        Some(path) => PathBuf::from(path),
        None => {
            tempdir = tempfile::tempdir().unwrap();
            tempdir.path().to_path_buf()
        }
    };
    assert!(
        workspace_path.is_dir(),
        "E_AGENT_GPU_ACCEPTANCE_WORKSPACE={} is not a directory",
        workspace_path.display()
    );
    let workspace = Workspace::new(&workspace_path).unwrap();

    // Temporary global config, parsed and resolved by the production
    // resolver. `readable_paths` are the runtime installation roots the
    // sandbox exposes read-only: a configured alias (e.g. /opt/rocm ->
    // /etc/alternatives -> /opt/rocm-VER) keeps BOTH its configured and its
    // canonical location, which is what the loader needs.
    let xdg = tempfile::tempdir().unwrap();
    let config_dir = xdg.path().join("e-agent");
    std::fs::create_dir_all(&config_dir).unwrap();
    let quoted: Vec<String> = readable
        .iter()
        .map(|path| format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            "[sandbox]\nenabled = true\ngpu = {gpu}\nnetwork = true\n\
             workspace_writable = true\nreadable_paths = [{}]\n",
            quoted.join(", ")
        ),
    )
    .unwrap();

    let sandbox = {
        // XDG_CONFIG_HOME is process-global; serialize with the other tests
        // that mutate it. The env is restored before the first await.
        let _guard = crate::roles::XDG_TEST_LOCK.lock().unwrap();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        // SAFETY: guarded by XDG_TEST_LOCK; no other thread races this read.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", xdg.path()) };
        let loaded = crate::config::Config::load_for_workspace(workspace.root())
            .expect("the temporary global config must load");
        let resolved = loaded
            .as_ref()
            .expect("the temporary global config must be present")
            .sandbox(workspace.root());
        match previous {
            Some(value) => unsafe { std::env::set_var("XDG_CONFIG_HOME", value) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }
        resolved.expect("the sandbox policy must resolve")
    };
    assert_eq!(
        sandbox.gpu, gpu,
        "the temporary config must be the effective policy (sandbox={sandbox:?}), not the user's global config"
    );
    assert!(sandbox.enabled, "the acceptance sandbox must be enabled");
    for root in &readable {
        let canonical = crate::canonicalize_path(root)
            .unwrap_or_else(|error| panic!("cannot canonicalize {root}: {error}"));
        assert!(
            sandbox
                .readable_paths
                .iter()
                .any(|resolved| Path::new(resolved) == canonical),
            "the temporary config root {root} (canonical {}) must be resolved read-only: {:?}",
            canonical.display(),
            sandbox.readable_paths
        );
    }
    println!(
        "resolved sandbox gpu={gpu} arch={arch} readable_paths={:?} readable_mounts={:?}",
        sandbox.readable_paths, sandbox.readable_mounts
    );

    let bash = super::bash_tool(
        workspace.clone(),
        BackgroundTasks::new(
            Some(Duration::from_secs(60)),
            SandboxPolicy::fixed(Some(sandbox.clone())),
        ),
        SandboxPolicy::fixed(Some(sandbox)),
        false,
        false,
        Some(Duration::from_secs(600)),
        None,
        false,
    )
    .unwrap();

    let python_program = format!(
        r#"import torch
arch = {arch:?}
print('HIP_AVAILABLE=%s' % torch.cuda.is_available())
count = torch.cuda.device_count()
print('HIP_DEVICE_COUNT=%d' % count)
match = None
for i in range(count):
    props = torch.cuda.get_device_properties(i)
    print('HIP_DEVICE %d %s %s' % (i, props.gcnArchName, props.name))
    if match is None and arch in props.gcnArchName:
        match = i
if match is None:
    raise SystemExit('TORCH_ACCEPTANCE_FAIL no %s device' % arch)
torch.manual_seed(0)
device = 'cuda:%d' % match
a = torch.randn(256, 256, device=device, dtype=torch.float32)
b = torch.randn(256, 256, device=device, dtype=torch.float32)
product = a @ b
torch.cuda.synchronize(match)
reference = a.cpu() @ b.cpu()
difference = (product.cpu() - reference).abs().max().item()
finite = bool(torch.isfinite(product).all().item())
print('TORCH_MAX_ABS_DIFF=%s' % difference)
if not finite or difference > 1e-2:
    raise SystemExit('TORCH_ACCEPTANCE_FAIL matmul mismatch finite=%s diff=%s' % (finite, difference))
print('TORCH_ACCEPTANCE_OK %s device=%d max_abs_diff=%s' % (arch, match, difference))
"#
    );
    let command = format!(
        "printf '##ROCINFO\\n'\n{rocminfo} 2>&1\nrc=$?\nprintf 'rocminfo_rc=%s\\n' \"$rc\"\n\
         printf '##DEV\\n'\nls -l /dev/kfd /dev/dri/renderD128 2>&1\nrc=$?\nprintf 'dev_rc=%s\\n' \"$rc\"\n\
         test ! -e /dev/kfd && test ! -e /dev/dri\nrc=$?\nprintf 'devices_absent_rc=%s\\n' \"$rc\"\n\
         printf '##TORCH\\n'\n{python} -c {program} 2>&1\nrc=$?\nprintf 'torch_rc=%s\\n' \"$rc\"\n",
        rocminfo = shell_quote(&rocminfo.display().to_string()),
        python = shell_quote(&python.display().to_string()),
        program = shell_quote(&python_program),
    );
    let output = bash
        .execute(json!({"command": command}))
        .await
        .unwrap_or_else(|error| panic!("sandboxed acceptance command failed to run: {error}"));
    let text = output.content;
    println!("--- acceptance output ---\n{text}\n--- end acceptance output ---");
    let rocminfo_section = acceptance_section(&text, "##ROCINFO");
    let device_section = acceptance_section(&text, "##DEV");
    let torch_section = acceptance_section(&text, "##TORCH");

    if gpu {
        assert_eq!(
            acceptance_rc(rocminfo_section, "rocminfo_rc"),
            0,
            "host rocminfo must succeed inside the sandbox: {rocminfo_section}"
        );
        assert!(
            rocminfo_section.contains(&arch),
            "rocminfo inside the sandbox must enumerate {arch}: {rocminfo_section}"
        );
        assert_eq!(
            acceptance_rc(device_section, "dev_rc"),
            0,
            "the GPU device nodes must be present and listable inside the sandbox: {device_section}"
        );
        assert!(
            device_section.contains("/dev/kfd"),
            "gpu = true must expose /dev/kfd: {device_section}"
        );
        let count: u32 = torch_section
            .lines()
            .find_map(|line| line.strip_prefix("HIP_DEVICE_COUNT="))
            .unwrap_or_else(|| panic!("missing HIP_DEVICE_COUNT in:\n{torch_section}"))
            .trim()
            .parse()
            .unwrap_or_else(|error| panic!("bad HIP_DEVICE_COUNT in:\n{torch_section}: {error}"));
        assert!(count >= 1, "HIP must enumerate a GPU: {torch_section}");
        assert!(
            torch_section.contains(&format!("TORCH_ACCEPTANCE_OK {arch} device=")),
            "torch must compute on {arch} and verify the result: {torch_section}"
        );
        assert_eq!(
            acceptance_rc(torch_section, "torch_rc"),
            0,
            "the torch acceptance program must exit 0: {torch_section}"
        );
        println!("PASS gpu=true: rocminfo enumerated {arch} and HIP computed with it");
    } else {
        assert!(
            !rocminfo_section.contains(&arch),
            "gpu = false must not expose {arch} through rocminfo: {rocminfo_section}"
        );
        assert!(
            !torch_section
                .lines()
                .any(|line| line.starts_with("HIP_DEVICE ") && line.contains(&arch)),
            "gpu = false must not expose an {arch} HIP device: {torch_section}"
        );
        assert!(
            torch_section.contains("HIP_DEVICE_COUNT=0"),
            "gpu = false must leave torch without HIP devices: {torch_section}"
        );
        assert_ne!(
            acceptance_rc(torch_section, "torch_rc"),
            0,
            "the torch acceptance program must fail without a GPU: {torch_section}"
        );
        assert_eq!(
            acceptance_rc(device_section, "devices_absent_rc"),
            0,
            "gpu = false must leave both /dev/kfd and /dev/dri absent: {device_section}"
        );
        println!("PASS gpu=false negative control: no ROCm device available inside the sandbox");
    }
}

/// Read a required host path from the environment; a missing variable or a
/// missing path is a hard failure (this test has no defaults to fall back on).
#[cfg(all(unix, target_os = "linux"))]
fn required_env_path(name: &str) -> PathBuf {
    let value = std::env::var_os(name).unwrap_or_else(|| {
        panic!("{name} must point at the host runtime (see the test doc comment)")
    });
    let path = PathBuf::from(value);
    assert!(path.exists(), "{name}={} does not exist", path.display());
    path
}

/// The environment root of a Python interpreter: the nearest lexical ancestor
/// with a `pyvenv.cfg` (a venv), else the interpreter's own directory. The
/// path is deliberately NOT canonicalized — a venv's `bin/python` is usually a
/// symlink to a system interpreter, and resolving it would grant the wrong
/// root.
#[cfg(all(unix, target_os = "linux"))]
fn python_environment_root(python: &Path) -> PathBuf {
    let mut dir = python.parent();
    while let Some(candidate) = dir {
        if candidate.join("pyvenv.cfg").is_file() {
            return candidate.to_path_buf();
        }
        dir = candidate.parent();
    }
    python.parent().unwrap_or(Path::new("/")).to_path_buf()
}

/// One `'…'`-quoted shell word.
#[cfg(all(unix, target_os = "linux"))]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The text between a `##MARKER` line and the next `##` marker.
#[cfg(all(unix, target_os = "linux"))]
fn acceptance_section<'a>(text: &'a str, marker: &str) -> &'a str {
    let start = text
        .find(marker)
        .unwrap_or_else(|| panic!("missing {marker} in the acceptance output:\n{text}"));
    let rest = &text[start + marker.len()..];
    let end = rest.find("##").unwrap_or(rest.len());
    &rest[..end]
}

/// Parse a `<name>=<exit code>` line emitted by the acceptance command.
#[cfg(all(unix, target_os = "linux"))]
fn acceptance_rc(text: &str, name: &str) -> i32 {
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .unwrap_or_else(|| panic!("missing {name} in the acceptance output:\n{text}"))
        .trim()
        .parse()
        .unwrap_or_else(|error| panic!("bad {name} in the acceptance output:\n{text}: {error}"))
}

#[cfg(unix)]
#[test]
fn ancestor_guard_symlinked_ancestor_resolves_to_canonical_target() {
    // Regression: when an ancestor component of the workspace is a
    // symlink, the guard must shadow the REAL (canonical) directory, not
    // the lexical symlink path — otherwise the resolved host directory
    // stays reachable and the guard lands on the wrong mount point.
    // Pure plan construction needs no bwrap installation: build the
    // policy struct directly so these tests also run where bwrap is
    // missing.
    let base = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: Vec::new(),
        readable_paths: Vec::new(),
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    };
    // Host layout: tempdir/real/workspace, tempdir/link -> real.
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    let workspace_dir = real.join("workspace");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    // Enter the workspace THROUGH the symlink so the guard walk starts
    // from the lexical path.
    let workspace = Workspace::new(link.join("workspace")).unwrap();
    let root_str = workspace.root().to_string_lossy().into_owned();
    let plan =
        super::bash::build_bwrap_plan(&workspace, &base, false, true, &root_str, None).unwrap();
    let args: Vec<String> = plan
        .args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let canonical_parent = std::fs::canonicalize(&real).unwrap();
    let canonical_parent_str = canonical_parent.to_string_lossy().into_owned();
    // `ancestor_guards` must pin the canonical target (audit source ==
    // guard destination: the tmpfs has no host source).
    let guards =
        super::bash::ancestor_guards(workspace.root(), &[]).expect("guard computation failed");
    assert_eq!(
        guards,
        vec![(canonical_parent.clone(), canonical_parent)],
        "symlinked ancestor must resolve to its canonical target: {guards:?}"
    );
    // The plan must shadow the CANONICAL directory, ordered before its
    // lock and the workspace bind.
    let guard = args
        .windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == canonical_parent_str)
        .expect("guard must shadow the canonical target of the symlinked ancestor");
    let lock = args
        .windows(2)
        .position(|w| w[0] == "--remount-ro" && w[1] == canonical_parent_str)
        .expect("guard lock missing for the canonical target");
    let workspace_bind = args
        .windows(3)
        .rposition(|w| {
            (w[0] == "--bind" || w[0] == "--ro-bind") && w[1] == root_str && w[2] == root_str
        })
        .expect("workspace bind missing");
    assert!(guard < workspace_bind && workspace_bind < lock, "{args:?}");
    // The lexical symlink path must never be mounted directly.
    let link_parent = link.to_string_lossy().into_owned();
    assert!(
        !args.windows(3).any(|w| w[2] == link_parent)
            && !args
                .windows(2)
                .any(|w| w[0] == "--tmpfs" && w[1] == link_parent),
        "the symlink path must never be a mount destination: {args:?}"
    );
}

#[cfg(unix)]
#[test]
fn ancestor_guard_skips_tmp_scratch_and_policy_paths_untouched() {
    // /tmp scratch workspaces need no ancestor guard: the sandbox /tmp is
    // the host's real /tmp, granted wholesale by design, so there is no
    // smaller host object a guard could shadow. The policy-parent
    // projection must be unaffected by guards.
    // Pure plan construction needs no bwrap installation: build the
    // policy struct directly so these tests also run where bwrap is
    // missing.
    let base = crate::config::Sandbox {
        apply_to_main: true,
        enabled: true,
        network: true,
        workspace_writable: true,
        gpu: false,
        writable_paths: Vec::new(),
        readable_paths: Vec::new(),
        readable_mounts: Vec::new(),
        writable_mounts: Vec::new(),
    };
    let scratch = std::env::temp_dir().join(format!("e-agent-guard-test-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let workspace = Workspace::new(&scratch).unwrap();
    let root_str = workspace.root().to_string_lossy().into_owned();
    let plan =
        super::bash::build_bwrap_plan(&workspace, &base, false, true, &root_str, None).unwrap();
    let args: Vec<String> = plan
        .args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // Exactly the intentional host bind, and no guard mount/lock on /tmp.
    assert!(
        args.windows(3)
            .any(|w| w[0] == "--bind" && w[1] == "/tmp" && w[2] == "/tmp"),
        "the sandbox /tmp must be the host /tmp bind: {args:?}"
    );
    assert!(
        !args.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == "/tmp")
            && !args
                .windows(2)
                .any(|w| w[0] == "--remount-ro" && w[1] == "/tmp"),
        "/tmp scratch workspaces must gain no guard mount and no guard lock: {args:?}"
    );
    std::fs::remove_dir_all(&scratch).unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_facade_tmp_is_host_tmp_for_main_and_subagent() {
    // The sandbox /tmp is the host's real /tmp: same device+inode, and
    // writable under the main and the subagent facade alike (the private
    // tmpfs and the subagent read-only remount were removed), so a tool that
    // needs a shared writable scratch space (cargo, TMPDIR users) works
    // directly. The caller's own /tmp writability decides the write
    // expectation: a nested read-only sandbox around the test process must
    // reproduce that same failure inside.
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    }
    use std::os::unix::fs::MetadataExt;

    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let policy = sandbox().unwrap();
    let host_tmp = std::fs::metadata("/tmp").unwrap();
    let host_identity = format!("{}:{}", host_tmp.dev(), host_tmp.ino());
    let unique = format!("e-agent-facade-tmp-test-{}", std::process::id());
    let host_writable = {
        let probe = std::path::PathBuf::from("/tmp").join(format!("{unique}-probe"));
        let ok = std::fs::write(&probe, b"x").is_ok();
        let _ = std::fs::remove_file(&probe);
        ok
    };
    let make = || Bash {
        is_main: false,
        workspace: workspace.clone(),
        timeout: Some(Duration::from_secs(10)),
        sender: None,
        background: BackgroundTasks::new(
            Some(Duration::from_secs(30)),
            SandboxPolicy::fixed(Some(policy.clone())),
        ),
        sandbox: SandboxPolicy::fixed(Some(policy.clone())),
        read_only: false,
        protect_git: false,
        shell: Shell::detect().unwrap(),
        owner_session: None,
    };
    for (facade, name) in [
        ("main", unique.clone()),
        ("subagent", format!("{unique}-sub")),
    ] {
        let tool = make();
        // The sandbox /tmp must BE the host /tmp: identical device+inode.
        let output = tool
            .execute(json!({"command": format!(
                "test \"$(stat -c '%d:%i' /tmp)\" = {host_identity}"
            )}))
            .await
            .unwrap();
        assert!(
            output.content.contains("exit code: 0"),
            "the {facade} facade's /tmp is not the host /tmp: {output:?}"
        );
        let path = std::path::PathBuf::from("/tmp").join(&name);
        let _ = std::fs::remove_file(&path);
        let output = tool
            .execute(json!({"command": format!("touch {}", path.display())}))
            .await;
        if host_writable {
            let output = output.unwrap();
            assert!(
                output.content.contains("exit code: 0"),
                "the {facade} facade's /tmp write must succeed with a writable host /tmp: {output:?}"
            );
            assert!(
                path.exists(),
                "the {facade} facade's /tmp write must reach the host /tmp"
            );
        } else {
            assert!(
                output.is_err(),
                "the host /tmp is read-only, so the {facade} facade's write must fail too: {output:?}"
            );
            assert!(
                !path.exists(),
                "the {facade} facade must not create {path:?}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }
}

/// Contract: `setsid` moves a process into its own session and process group,
/// never out of its PID namespace, so a `setsid`-detached background child
/// cannot outlive the bwrap instance that started it — when the instance's
/// PID 1 exits, the kernel terminates every remaining member of the namespace.
///
/// The probe appends a nonce line in a BOUNDED loop, so survival shows up as a
/// growing file and nothing here ever reads `/proc` or signals a pid: a (failing)
/// survivor stops by itself instead of spinning.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandboxed_command_leaves_no_setsid_child_behind() {
    let Some(sandbox) = sandbox() else {
        eprintln!("bwrap unavailable; skipping sandbox test");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let tool = live_bash(temp.path(), &SandboxPolicy::fixed(Some(sandbox)), false);
    let nonce = format!("setsid-probe-{}", std::process::id());
    tool.execute(json!({"command": format!(
        "setsid nohup sh -c 'for i in $(seq 120); do echo {nonce} >> probe.log; sleep 0.05; done' & \
         sleep 0.5; echo started"
    )}))
    .await
    .expect("the foreground command succeeds");
    // The probe demonstrably ran before the command ended (it wrote while the
    // command was still sleeping), so an empty log is a broken probe, not a
    // passed test.
    let log = temp.path().join("probe.log");
    let written = std::fs::read_to_string(&log).expect("the probe wrote while the command ran");
    assert!(written.contains(&nonce), "{written}");
    let before = written.lines().count();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let after = std::fs::read_to_string(&log)
        .map(|text| text.lines().count())
        .unwrap_or(0);
    assert_eq!(
        after, before,
        "the `setsid` child outlived its bwrap instance and kept writing"
    );
}
