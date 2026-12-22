use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use void_reddit::api::{RedditClient, OAUTH_REDIRECT_URI};

pub(crate) const REDIRECT_URI: &str = OAUTH_REDIRECT_URI;
const OAUTH_PORT: u16 = 8765;
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(120);

const SUCCESS_HTML: &str = "<html><body><h1>Reddit authorization complete</h1><p>You can close this window and return to the terminal.</p></body></html>";
const ERROR_HTML: &str = "<html><body><h1>Reddit authorization failed</h1><p>Return to the terminal for next steps.</p></body></html>";

pub(crate) async fn obtain_refresh_token(
    client_id: &str,
    client_secret: &str,
) -> anyhow::Result<String> {
    let client = RedditClient::new(client_id, client_secret);
    let state = uuid::Uuid::new_v4().to_string();
    let auth_url = client.authorize_url(&state, REDIRECT_URI);

    let code = match try_loopback_callback(&auth_url, &state).await {
        Ok(code) => code,
        Err(loopback_err) => {
            eprintln!("Could not complete browser callback: {loopback_err}");
            eprintln!();
            eprintln!("Open this URL in your browser and approve access:");
            eprintln!("{auth_url}");
            eprintln!();
            let pasted = crate::commands::setup::prompt::prompt(
                "Paste the authorization code or full redirect URL here: ",
            )?;
            extract_code_from_input(&pasted, &state)?
        }
    };

    let tokens = client
        .exchange_authorization_code(&code, REDIRECT_URI)
        .await?;
    tokens
        .refresh_token
        .ok_or_else(|| anyhow::anyhow!("Reddit did not return a refresh token"))
}

async fn try_loopback_callback(auth_url: &str, state: &str) -> anyhow::Result<String> {
    let listener = match TcpListener::bind(format!("127.0.0.1:{OAUTH_PORT}")).await {
        Ok(listener) => listener,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            anyhow::bail!("port {OAUTH_PORT} is already in use");
        }
        Err(e) => return Err(e.into()),
    };

    eprintln!("Opening browser for Reddit authorization...");
    if let Err(e) = open::that(auth_url) {
        eprintln!("Could not open browser automatically: {e}");
        eprintln!("Open this URL manually: {auth_url}");
    }

    let result = tokio::time::timeout(CALLBACK_TIMEOUT, accept_oauth_callback(listener, state))
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for Reddit authorization callback"))??;

    Ok(result)
}

/// Wait for the browser's redirect. Anything that is not a callback for
/// this flow (a pre-connect that sends nothing, `/favicon.ico`, a stale tab
/// with another `state`, a port scanner) is answered and ignored; the caller's
/// timeout bounds the wait.
async fn accept_oauth_callback(
    listener: TcpListener,
    expected_state: &str,
) -> anyhow::Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let Ok(request) = read_request_head(&mut stream).await else {
            continue;
        };
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("");
        let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params = parse_query(query);
        if params.get("state").map(String::as_str) != Some(expected_state) {
            let _ = respond(&mut stream, "404 Not Found", ERROR_HTML).await;
            continue;
        }
        return match parse_callback_path(path, expected_state) {
            Ok(code) => {
                respond(&mut stream, "200 OK", SUCCESS_HTML).await?;
                Ok(code)
            }
            Err(err) => {
                let _ = respond(&mut stream, "400 Bad Request", ERROR_HTML).await;
                Err(err)
            }
        };
    }
}

/// Read an HTTP request up to the end of its headers (or 8 KiB).
async fn read_request_head(stream: &mut tokio::net::TcpStream) -> anyhow::Result<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    while !buffer.windows(4).any(|w| w == b"\r\n\r\n") && buffer.len() < 8192 {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
    if buffer.is_empty() {
        anyhow::bail!("empty request");
    }
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

async fn respond(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    body: &str,
) -> std::io::Result<()> {
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
}

pub(crate) fn parse_callback_path(path: &str, expected_state: &str) -> anyhow::Result<String> {
    let query = path.split_once('?').map(|(_, q)| q).unwrap_or(path);

    let params = parse_query(query);
    if let Some(error) = params.get("error") {
        anyhow::bail!("Reddit authorization error: {error}");
    }

    let state = params
        .get("state")
        .ok_or_else(|| anyhow::anyhow!("OAuth callback missing state"))?;
    if state != expected_state {
        anyhow::bail!("OAuth state mismatch");
    }

    params
        .get("code")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("OAuth callback missing code"))
}

pub(crate) fn extract_code_from_input(input: &str, expected_state: &str) -> anyhow::Result<String> {
    // Reddit appends a `#_` fragment to its redirect URL; it is not part of
    // the code or the state.
    let trimmed = input.trim();
    let trimmed = trimmed
        .split_once('#')
        .map_or(trimmed, |(before, _)| before);
    if trimmed.is_empty() {
        anyhow::bail!("authorization code is empty");
    }

    if trimmed.contains("code=") {
        let path = trimmed.split_once('?').map(|(_, q)| q).unwrap_or(trimmed);
        return parse_callback_path(&format!("/?{path}"), expected_state);
    }

    Ok(trimmed.to_string())
}

fn parse_query(query: &str) -> std::collections::HashMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            Some((
                key.to_string(),
                urlencoding::decode(value).unwrap_or_default().into_owned(),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_callback_path_extracts_code_and_validates_state() {
        let code = parse_callback_path("/?code=abc123&state=xyz", "xyz").unwrap();
        assert_eq!(code, "abc123");
    }

    #[test]
    fn parse_callback_path_rejects_state_mismatch() {
        let err = parse_callback_path("/?code=abc123&state=bad", "expected")
            .unwrap_err()
            .to_string();
        assert!(err.contains("state mismatch"));
    }

    #[test]
    fn extract_code_from_input_accepts_full_redirect_url() {
        let code =
            extract_code_from_input("http://localhost:8765/?code=manual-code&state=xyz", "xyz")
                .unwrap();
        assert_eq!(code, "manual-code");
    }

    #[test]
    fn extract_code_from_input_strips_reddit_fragment() {
        let code =
            extract_code_from_input("http://localhost:8765/?state=xyz&code=manual-code#_", "xyz")
                .unwrap();
        assert_eq!(code, "manual-code");
        let code =
            extract_code_from_input("http://localhost:8765/?code=manual-code&state=xyz#_", "xyz")
                .unwrap();
        assert_eq!(code, "manual-code");
        assert_eq!(extract_code_from_input("raw#_", "x").unwrap(), "raw");
    }

    #[tokio::test]
    async fn listener_ignores_stray_connections_until_the_callback() {
        use tokio::net::TcpStream;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let wait = tokio::spawn(async move { accept_oauth_callback(listener, "xyz").await });

        // A pre-connect that sends nothing.
        drop(TcpStream::connect(addr).await.unwrap());
        // A favicon request and a stale tab with another state.
        for path in ["/favicon.ico", "/?code=old&state=stale"] {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).await.unwrap();
            assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");
        }
        // The real redirect, split across two writes.
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /?state=xyz&code=good HTTP/1.1\r\n")
            .await
            .unwrap();
        s.write_all(b"Host: x\r\n\r\n").await.unwrap();

        let code = tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(code, "good");
    }

    #[test]
    fn extract_code_from_input_accepts_raw_code() {
        let code = extract_code_from_input("manual-code", "ignored").unwrap();
        assert_eq!(code, "manual-code");
    }
}
