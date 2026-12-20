//! Read-only Codex Responses transport for `scripts/probe-astra-video.py`.
//!
//! Reads the probe's JSON request body from stdin, reuses the existing e-agent
//! ChatGPT login read-only (`CodexAuth::load` +
//! `current_access_token_and_account`, never refreshed), and POSTs the body to
//! the fixed official Codex Responses endpoint with redirects disabled. stdout
//! carries only the SSE response bytes; stderr carries only fixed, body-free
//! classifications. A bounded 4xx error JSON prefix is reduced to fixed static
//! field/kind enums (never raw response text).

use std::io::{Read, Write};
use std::process::ExitCode;
use std::time::Duration;

use e_agent::codex_auth::CodexAuth;
use futures_util::{Stream, StreamExt};
use reqwest::redirect::Policy;

const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
/// Mirrors `LIVE_TIMEOUT` in `scripts/probe-astra-video.py`.
const TIMEOUT: Duration = Duration::from_secs(120);
const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
const ERROR_READ_TIMEOUT: Duration = Duration::from_secs(2);
const KNOWN_ERROR_FIELDS: [&str; 6] = [
    "instructions",
    "input_video_reference",
    "video_read",
    "parallel_tool_calls",
    "model",
    "include",
];

const EXIT_CONFIG: u8 = 2;
const EXIT_TRANSPORT: u8 = 3;
const EXIT_HTTP: u8 = 4;
const EXIT_PROTOCOL: u8 = 5;

#[derive(Debug, PartialEq, Eq)]
enum Failure {
    LoginUnavailable,
    LoginUnusable,
    Transport,
    Timeout,
    Protocol,
    ResponseLimit,
    Http(u16),
}

fn report(failure: Failure) -> ExitCode {
    match failure {
        Failure::LoginUnavailable => {
            eprintln!("codex_probe_error=login_unavailable");
            ExitCode::from(EXIT_CONFIG)
        }
        Failure::LoginUnusable => {
            eprintln!("codex_probe_error=login_unusable");
            ExitCode::from(EXIT_CONFIG)
        }
        Failure::Transport => {
            eprintln!("codex_probe_error=transport");
            ExitCode::from(EXIT_TRANSPORT)
        }
        Failure::Timeout => {
            eprintln!("codex_probe_error=timeout");
            ExitCode::from(EXIT_TRANSPORT)
        }
        Failure::Protocol => {
            eprintln!("codex_probe_error=protocol");
            ExitCode::from(EXIT_PROTOCOL)
        }
        Failure::ResponseLimit => {
            eprintln!("codex_probe_error=response_limit");
            ExitCode::from(EXIT_PROTOCOL)
        }
        Failure::Http(status) => {
            eprintln!("codex_probe_http_status={status}");
            ExitCode::from(EXIT_HTTP)
        }
    }
}

fn read_request_body() -> Result<Vec<u8>, Failure> {
    let stdin = std::io::stdin();
    let mut body = Vec::new();
    stdin
        .lock()
        .take((MAX_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| Failure::Transport)?;
    if body.is_empty() || body.len() > MAX_REQUEST_BYTES {
        return Err(Failure::Protocol);
    }
    Ok(body)
}

/// Read-only lookup: `CodexAuth::load` alone reads the existing login file.
fn load_login() -> Result<CodexAuth, Failure> {
    CodexAuth::load().map_err(|_| Failure::LoginUnavailable)
}

/// Read-only credentials: no refresh exchange, no file write-back.
async fn credentials_for(auth: &CodexAuth) -> Result<(String, String), Failure> {
    auth.current_access_token_and_account()
        .await
        .map_err(|_| Failure::LoginUnusable)
}

fn new_client() -> Result<reqwest::Client, Failure> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .connect_timeout(TIMEOUT)
        .build()
        .map_err(|_| Failure::Transport)
}

async fn send_to(
    client: &reqwest::Client,
    endpoint: &str,
    body: &[u8],
    token: &str,
    account: &str,
) -> Result<reqwest::Response, Failure> {
    client
        .post(endpoint)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .header("originator", "codex_cli_rs")
        .header(
            reqwest::header::USER_AGENT,
            "codex_cli_rs/0.0.0 (e-agent-astra-video-probe)",
        )
        .header("ChatGPT-Account-ID", account)
        .bearer_auth(token)
        .body(body.to_vec())
        .send()
        .await
        .map_err(|_| Failure::Transport)
}

/// Forward response bytes with the probe's total response-byte cap and total
/// deadline. Line/event caps remain Python's job (no SSE parser here).
async fn forward_stream<S, T, E>(
    stream: S,
    mut write: impl FnMut(&[u8]) -> Result<(), ()>,
    max_bytes: usize,
    deadline: tokio::time::Instant,
) -> Result<(), Failure>
where
    S: Stream<Item = Result<T, E>> + Unpin,
    T: AsRef<[u8]>,
{
    tokio::time::timeout_at(deadline, async move {
        let mut stream = stream;
        let mut total = 0usize;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| Failure::Transport)?;
            let bytes = chunk.as_ref();
            let remaining = max_bytes.saturating_sub(total);
            if bytes.len() > remaining {
                // Keep the usable prefix within the cap, then stop.
                if remaining > 0 {
                    write(&bytes[..remaining]).map_err(|_| Failure::Transport)?;
                }
                return Err(Failure::ResponseLimit);
            }
            total += bytes.len();
            write(bytes).map_err(|_| Failure::Transport)?;
        }
        Ok(())
    })
    .await
    .map_err(|_| Failure::Timeout)?
}

fn text_has_field(text: &str, field: &str) -> bool {
    text.match_indices(field).any(|(index, _)| {
        let end = index + field.len();
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        !text[..index].chars().next_back().is_some_and(word)
            && !text[end..].chars().next().is_some_and(word)
    })
}

fn field_from_text(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    KNOWN_ERROR_FIELDS
        .iter()
        .copied()
        .find(|field| text_has_field(&lower, field))
}

fn kind_from_text(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase().replace('_', " ");
    if [
        "unsupported",
        "not supported",
        "does not support",
        "doesn't support",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        Some("unsupported")
    } else if ["missing", "required"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        Some("missing")
    } else if [
        "invalid",
        "unrecognized",
        "unknown parameter",
        "unexpected",
        "not permitted",
        "not allowed",
        "extra inputs",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        Some("invalid")
    } else {
        None
    }
}

/// Reduce a bounded Codex error JSON prefix to static field/kind tokens.
fn classify_error_body(body: &[u8]) -> (&'static str, &'static str) {
    let value: serde_json::Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return ("unknown", "unknown"),
    };
    let Some(object) = value.as_object() else {
        return ("unknown", "unknown");
    };
    let detail = object.get("detail").and_then(|value| value.as_str());
    let error = object.get("error").and_then(|value| value.as_object());
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(|value| value.as_str());
    let param = error
        .and_then(|error| error.get("param"))
        .and_then(|value| value.as_str());
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(|value| value.as_str());
    let field = [param, detail, message, code]
        .into_iter()
        .flatten()
        .find_map(field_from_text)
        .unwrap_or("unknown");
    let kind = [detail, message, code]
        .into_iter()
        .flatten()
        .find_map(kind_from_text)
        .unwrap_or("unknown");
    (field, kind)
}

fn error_read_deadline(deadline: tokio::time::Instant) -> tokio::time::Instant {
    deadline.min(tokio::time::Instant::now() + ERROR_READ_TIMEOUT)
}

/// Read a small bounded 4xx error body; incomplete/over-limit/error reads are None.
async fn read_error_prefix<S, T, E>(stream: S, deadline: tokio::time::Instant) -> Option<Vec<u8>>
where
    S: Stream<Item = Result<T, E>> + Unpin,
    T: AsRef<[u8]>,
{
    let mut prefix = Vec::new();
    forward_stream(
        stream,
        |chunk| {
            prefix.extend_from_slice(chunk);
            Ok(())
        },
        MAX_ERROR_BODY_BYTES,
        deadline,
    )
    .await
    .ok()?;
    Some(prefix)
}

fn http_rejection_report(status: u16, field: &str, kind: &str) -> String {
    format!(
        "codex_probe_http_status={status}\ncodex_probe_http_field={field}\ncodex_probe_http_kind={kind}\n"
    )
}

fn report_http_rejection(status: u16, field: &'static str, kind: &'static str) -> ExitCode {
    eprint!("{}", http_rejection_report(status, field, kind));
    ExitCode::from(EXIT_HTTP)
}

#[tokio::main]
async fn main() -> ExitCode {
    let auth = match load_login() {
        Ok(auth) => auth,
        Err(failure) => return report(failure),
    };
    let (token, account) = match credentials_for(&auth).await {
        Ok(pair) => pair,
        Err(failure) => return report(failure),
    };
    let body = match read_request_body() {
        Ok(body) => body,
        Err(failure) => return report(failure),
    };
    let client = match new_client() {
        Ok(client) => client,
        Err(failure) => return report(failure),
    };
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let response = match tokio::time::timeout_at(
        deadline,
        send_to(&client, ENDPOINT, &body, &token, &account),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(failure)) => return report(failure),
        Err(_) => return report(Failure::Timeout),
    };
    let status = response.status();
    let code = status.as_u16();
    // 401/403 are ordinary non-2xx responses here: no refresh and no retry.
    // Python classifies both as inconclusive/auth_or_permission.
    if !status.is_success() {
        if (400..500).contains(&code) {
            let (field, kind) =
                match read_error_prefix(response.bytes_stream(), error_read_deadline(deadline))
                    .await
                {
                    Some(prefix) => classify_error_body(&prefix),
                    None => ("unknown", "unknown"),
                };
            return report_http_rejection(code, field, kind);
        }
        return report(Failure::Http(code));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !content_type
        .to_ascii_lowercase()
        .starts_with("text/event-stream")
    {
        return report(Failure::Protocol);
    }
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    match forward_stream(
        response.bytes_stream(),
        |chunk| {
            out.write_all(chunk)
                .and_then(|()| out.flush())
                .map_err(|_| ())
        },
        MAX_RESPONSE_BYTES,
        deadline,
    )
    .await
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => report(failure),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn endpoint_is_the_fixed_official_codex_responses_url() {
        assert_eq!(ENDPOINT, "https://chatgpt.com/backend-api/codex/responses");
    }

    #[test]
    fn missing_login_is_reported_as_login_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = ENV_LOCK.lock().unwrap();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        // SAFETY: this test holds ENV_LOCK; no other test reads or writes
        // auth-related environment variables.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", temp.path()) };
        let result = load_login();
        match previous {
            Some(value) => unsafe { std::env::set_var("XDG_CONFIG_HOME", value) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }
        assert!(matches!(result, Err(Failure::LoginUnavailable)));
    }

    #[tokio::test]
    async fn local_redirect_is_not_followed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).await;
            let target = format!("http://{address}/target");
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            tokio::time::timeout(Duration::from_millis(250), listener.accept())
                .await
                .is_err()
        });
        let client = new_client().unwrap();
        let endpoint = format!("http://{address}/redirect");
        let response = send_to(&client, &endpoint, b"{}", "test-token", "test-account")
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 302);
        assert!(server.await.unwrap(), "redirect target was contacted");
    }

    #[tokio::test]
    async fn stream_enforces_response_byte_limit_and_total_timeout() {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut written = Vec::new();
        let chunks = stream::iter(vec![
            Ok::<Vec<u8>, ()>(b"abc".to_vec()),
            Ok(b"def".to_vec()),
        ]);
        let result = forward_stream(
            chunks,
            |chunk| {
                written.extend_from_slice(chunk);
                Ok(())
            },
            5,
            deadline,
        )
        .await;
        assert_eq!(result, Err(Failure::ResponseLimit));
        assert_eq!(written, b"abcde");

        let mut written = Vec::new();
        let chunks = stream::iter(vec![
            Ok::<Vec<u8>, ()>(b"abc".to_vec()),
            Ok(b"def".to_vec()),
        ]);
        let result = forward_stream(
            chunks,
            |chunk| {
                written.extend_from_slice(chunk);
                Ok(())
            },
            6,
            deadline,
        )
        .await;
        assert_eq!(result, Ok(()));
        assert_eq!(written, b"abcdef");

        let failed = stream::iter(vec![Err::<Vec<u8>, ()>(())]);
        let result = forward_stream(failed, |_| Ok(()), 6, deadline).await;
        assert_eq!(result, Err(Failure::Transport));

        let pending = stream::pending::<Result<Vec<u8>, ()>>();
        let result = forward_stream(
            pending,
            |_| Ok(()),
            6,
            tokio::time::Instant::now() + Duration::from_millis(20),
        )
        .await;
        assert_eq!(result, Err(Failure::Timeout));
    }

    #[test]
    fn error_samples_map_to_static_enums_without_echoing() {
        let samples = [
            (
                r#"{"detail":"Unsupported parameter: 'parallel_tool_calls' is not supported with this model."}"#,
                "parallel_tool_calls",
                "unsupported",
            ),
            (
                r#"{"detail":"Missing required parameter: 'instructions'."}"#,
                "instructions",
                "missing",
            ),
            (
                r#"{"detail":"Invalid value for 'input_video_reference'."}"#,
                "input_video_reference",
                "invalid",
            ),
            (
                r#"{"detail":"Unknown parameter: 'video_read' SECRET_SENTINEL"}"#,
                "video_read",
                "invalid",
            ),
            (
                r#"{"error":{"message":"Invalid value for 'include'.","param":"include","code":"invalid_value"}}"#,
                "include",
                "invalid",
            ),
            (
                r#"{"error":{"message":"SECRET_SENTINEL","param":"model","code":"unsupported_parameter"}}"#,
                "model",
                "unsupported",
            ),
            (
                r#"{"error":{"message":"SECRET_SENTINEL","param":"tools[0]","code":"missing_required_parameter"}}"#,
                "unknown",
                "missing",
            ),
            (r#"{"detail":"SECRET_TRUNCATED"#, "unknown", "unknown"),
            ("SECRET_RAW_BODY", "unknown", "unknown"),
        ];
        for (body, expected_field, expected_kind) in samples {
            let (field, kind) = classify_error_body(body.as_bytes());
            assert_eq!((field, kind), (expected_field, expected_kind), "{body}");
            let report = http_rejection_report(400, field, kind);
            assert!(report.contains("codex_probe_http_status=400"));
            assert!(!report.contains("SECRET"), "{report}");
        }
    }

    #[test]
    fn error_deadline_caps_at_two_seconds_or_existing_deadline() {
        let now = tokio::time::Instant::now();
        let near = now + Duration::from_millis(20);
        assert_eq!(error_read_deadline(near), near);
        let capped = error_read_deadline(now + Duration::from_secs(120));
        assert!(capped <= now + ERROR_READ_TIMEOUT + Duration::from_millis(50));
        assert!(capped >= now + Duration::from_millis(1500));
    }

    #[tokio::test]
    async fn error_prefix_read_pending_and_over_limit_fall_back_to_unknown() {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let valid = br#"{"detail":"Unsupported parameter: 'model'"}"#.to_vec();

        let started = tokio::time::Instant::now();
        let pending = stream::pending::<Result<Vec<u8>, ()>>();
        assert!(
            read_error_prefix(pending, started + Duration::from_millis(20))
                .await
                .is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(1));

        let partial_then_pending = stream::iter(vec![Ok::<Vec<u8>, ()>(valid.clone())])
            .chain(stream::pending::<Result<Vec<u8>, ()>>());
        assert!(
            read_error_prefix(
                partial_then_pending,
                tokio::time::Instant::now() + Duration::from_millis(20)
            )
            .await
            .is_none()
        );

        let failed = stream::iter(vec![
            Ok::<Vec<u8>, ()>(valid.clone()),
            Err::<Vec<u8>, ()>(()),
        ]);
        assert!(read_error_prefix(failed, deadline).await.is_none());

        let mut over_limit = valid.clone();
        over_limit.resize(MAX_ERROR_BODY_BYTES + 1, b' ');
        assert!(
            read_error_prefix(stream::iter(vec![Ok::<Vec<u8>, ()>(over_limit)]), deadline)
                .await
                .is_none()
        );

        let prefix = read_error_prefix(stream::iter(vec![Ok::<Vec<u8>, ()>(valid)]), deadline)
            .await
            .unwrap();
        assert_eq!(classify_error_body(&prefix), ("model", "unsupported"));
    }

    #[tokio::test]
    async fn local_error_response_is_classified_without_echoing_sentinels() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).await;
            let body = r#"{"detail":"Unsupported parameter: 'parallel_tool_calls'","secret":"SECRET_SENTINEL"}"#;
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let client = new_client().unwrap();
        let endpoint = format!("http://{address}/error");
        let response = send_to(&client, &endpoint, b"{}", "test-token", "test-account")
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 400);
        let prefix = read_error_prefix(
            response.bytes_stream(),
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        let (field, kind) = classify_error_body(&prefix);
        assert_eq!((field, kind), ("parallel_tool_calls", "unsupported"));
        let report = http_rejection_report(400, field, kind);
        assert!(!report.contains("SECRET_SENTINEL"));
        server.await.unwrap();
    }
}
