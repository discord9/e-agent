//! Read-only Codex Responses transport for `scripts/probe-astra-video.py`.
//!
//! Reads the probe's JSON request body from stdin, reuses the existing e-agent
//! ChatGPT login read-only (`CodexAuth::load` +
//! `current_access_token_and_account`, never refreshed), and POSTs the body to
//! the fixed official Codex Responses endpoint with redirects disabled. stdout
//! carries only the SSE response bytes; stderr carries only fixed, body-free
//! classifications.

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
    // 401/403 are ordinary non-2xx responses here: no refresh and no retry.
    // Python classifies both as inconclusive/auth_or_permission.
    if !status.is_success() {
        return report(Failure::Http(status.as_u16()));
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
}
