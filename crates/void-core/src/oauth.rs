//! OAuth pieces shared by every connector that runs a browser flow (Gmail,
//! Calendar, Withings, Reddit setup) and caches tokens on disk.
//!
//! - [`wait_for_redirect`]: the loopback listener that catches the provider's
//!   redirect. Browsers open more than one connection to a page (a speculative
//!   preconnect, `/favicon.ico`, sometimes an HTTPS probe), so every request is
//!   read and anything that is not the redirect gets a 404 while the wait goes
//!   on, until a real deadline.
//! - [`random_state`] and [`Pkce`]: the anti-CSRF `state` and the PKCE (S256)
//!   pair, so a redirect forged by another local page is rejected.
//! - [`load_json`] / [`save_json`]: token files, written owner-only and
//!   atomically.

use std::io::{BufRead, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use tracing::debug;

/// What can go wrong in a shared OAuth step. Connectors map it into their own
/// error type; the message is written for the user.
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("{0}")]
    Auth(String),
    #[error("{0}")]
    Decode(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// How long the browser flow waits for the redirect by default.
pub const DEFAULT_REDIRECT_TIMEOUT: Duration = Duration::from_secs(180);

/// How the loopback listener presents itself and what it accepts.
#[derive(Debug, Clone, Copy)]
pub struct RedirectWait<'a> {
    /// Shown in the browser page and in errors ("Withings", "Google").
    pub provider: &'a str,
    /// The `state` sent in the authorization URL; the redirect must echo it.
    pub expected_state: &'a str,
    /// Give up after this long, whatever the browser does.
    pub timeout: Duration,
}

/// Serve `listener` until the OAuth redirect arrives, then return its `code`.
///
/// Requests without `code` or `error` in the query are answered 404 and the
/// wait continues; empty connections are dropped. The redirect itself is
/// answered 200 (or 400 when it carries an error or a wrong `state`). The wait
/// ends at `timeout` even if nothing ever connects.
///
/// Blocking: call it from `tokio::task::spawn_blocking` in async code.
pub fn wait_for_redirect(
    listener: &TcpListener,
    wait: RedirectWait<'_>,
) -> Result<String, OAuthError> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + wait.timeout;
    let timed_out = || {
        OAuthError::Auth(format!(
            "timed out waiting for the {} redirect — re-run `void setup` to try again",
            wait.provider
        ))
    };

    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(timed_out());
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(e) => {
                return Err(OAuthError::Auth(format!(
                    "failed to accept the {} redirect: {e}",
                    wait.provider
                )))
            }
        };
        stream.set_nonblocking(false).ok();
        let remaining = deadline.saturating_duration_since(Instant::now());
        stream
            .set_read_timeout(Some(
                remaining.clamp(Duration::from_millis(100), Duration::from_secs(10)),
            ))
            .ok();

        let mut request_line = String::new();
        // A preconnect socket carries no bytes: drop it and keep waiting.
        if std::io::BufReader::new(&stream)
            .read_line(&mut request_line)
            .unwrap_or(0)
            == 0
        {
            debug!("oauth: ignoring an empty connection on the callback port");
            continue;
        }

        let Some(path) = request_line.split_whitespace().nth(1).map(str::to_string) else {
            debug!(request = %request_line.trim(), "oauth: ignoring a malformed request");
            continue;
        };

        if !is_callback_request(&path) {
            debug!(path = %path, "oauth: ignoring a request that is not the redirect");
            respond(
                &mut stream,
                "HTTP/1.1 404 Not Found",
                &page(wait.provider, Page::Waiting),
            );
            continue;
        }

        let outcome = parse_callback_path(&path, wait.expected_state, wait.provider);
        match &outcome {
            Ok(_) => respond(
                &mut stream,
                "HTTP/1.1 200 OK",
                &page(wait.provider, Page::Done),
            ),
            Err(_) => respond(
                &mut stream,
                "HTTP/1.1 400 Bad Request",
                &page(wait.provider, Page::Failed),
            ),
        }
        return outcome;
    }
}

/// Only the OAuth redirect carries `code` or `error`; everything else the
/// browser asks for on this port is noise.
pub fn is_callback_request(path: &str) -> bool {
    let Some((_, query)) = path.split_once('?') else {
        return false;
    };
    query
        .split('&')
        .filter_map(|pair| pair.split('=').next())
        .any(|key| key == "code" || key == "error")
}

/// Validate the redirect query and return the authorization code.
pub fn parse_callback_path(
    path: &str,
    expected_state: &str,
    provider: &str,
) -> Result<String, OAuthError> {
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for (key, value) in url_query_pairs(path) {
        match key.as_str() {
            "code" => code = Some(value),
            "state" => state = Some(value),
            "error" => error = Some(value),
            _ => {}
        }
    }

    if let Some(error) = error {
        return Err(OAuthError::Auth(format!(
            "{provider} authorization error: {error}"
        )));
    }
    match state {
        Some(state) if state == expected_state => {}
        Some(_) => return Err(OAuthError::Auth("OAuth state mismatch".into())),
        None => return Err(OAuthError::Auth("redirect is missing state".into())),
    }
    code.filter(|c| !c.is_empty()).ok_or_else(|| {
        OAuthError::Auth("no authorization code in redirect (did you deny access?)".into())
    })
}

/// Decoded `key=value` pairs of a request path's query.
fn url_query_pairs(path: &str) -> Vec<(String, String)> {
    let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

/// `application/x-www-form-urlencoded` decoding (`+` is a space). A `%` not
/// followed by two hex digits is kept as is.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                let decoded = bytes
                    .get(i + 1..i + 3)
                    .and_then(|h| std::str::from_utf8(h).ok())
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                match decoded {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

enum Page {
    Waiting,
    Done,
    Failed,
}

fn page(provider: &str, which: Page) -> String {
    let body = match which {
        Page::Waiting => format!("<p>Waiting for the {provider} redirect.</p>"),
        Page::Done => format!(
            "<h2>{provider} authorization complete</h2>\
             <p>You can close this tab and return to your terminal.</p>"
        ),
        Page::Failed => format!(
            "<h2>{provider} authorization failed</h2>\
             <p>Return to your terminal for next steps.</p>"
        ),
    };
    format!("<!DOCTYPE html><html><body>{body}</body></html>")
}

fn respond(stream: &mut TcpStream, status_line: &str, body: &str) {
    let response = format!(
        "{status_line}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).ok();
}

/// A fresh, unguessable `state` value for one authorization request.
pub fn random_state() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// A PKCE (RFC 7636) verifier and its S256 challenge.
#[derive(Clone)]
pub struct Pkce {
    /// Sent with the code exchange; never in the authorization URL.
    pub verifier: String,
    /// `BASE64URL(SHA256(verifier))`, sent in the authorization URL.
    pub challenge: String,
}

// Manual `Debug`: the verifier is a secret until the exchange is done.
impl std::fmt::Debug for Pkce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pkce")
            .field("verifier", &"***")
            .field("challenge", &self.challenge)
            .finish()
    }
}

impl Pkce {
    /// A new pair: a 64-character verifier from 256 random bits.
    pub fn new() -> Self {
        let verifier = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let challenge = Self::challenge_for(&verifier);
        Self {
            verifier,
            challenge,
        }
    }

    /// The S256 challenge of `verifier`.
    pub fn challenge_for(verifier: &str) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        use sha2::Digest;
        URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()))
    }
}

impl Default for Pkce {
    fn default() -> Self {
        Self::new()
    }
}

/// Read a JSON token file. `what` names it in errors ("Withings token").
pub fn load_json<T: serde::de::DeserializeOwned>(path: &Path, what: &str) -> Result<T, OAuthError> {
    debug!(path = %path.display(), "oauth: loading {what}");
    let content = std::fs::read_to_string(path).map_err(|e| {
        OAuthError::Auth(format!(
            "no {what} at {} ({e}) — run `void setup` to authorize",
            path.display()
        ))
    })?;
    serde_json::from_str(&content).map_err(|e| OAuthError::Decode(e.to_string()))
}

/// Write a JSON token file owner-only (`0600`), atomically.
pub fn save_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), OAuthError> {
    debug!(path = %path.display(), "oauth: saving token file");
    let content =
        serde_json::to_string_pretty(value).map_err(|e| OAuthError::Decode(e.to_string()))?;
    crate::config::write_secure(path, content)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn wait(state: &str) -> RedirectWait<'_> {
        RedirectWait {
            provider: "Test",
            expected_state: state,
            timeout: Duration::from_secs(10),
        }
    }

    fn get(port: u16, path: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).ok();
        out
    }

    #[test]
    fn browser_noise_before_the_redirect_is_skipped() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser = std::thread::spawn(move || {
            drop(TcpStream::connect(("127.0.0.1", port)).unwrap()); // preconnect
            let favicon = get(port, "/favicon.ico");
            let redirect = get(port, "/callback?code=the-code&state=st");
            (favicon, redirect)
        });
        assert_eq!(
            wait_for_redirect(&listener, wait("st")).unwrap(),
            "the-code"
        );
        let (favicon, redirect) = browser.join().unwrap();
        assert!(favicon.contains("404 Not Found"));
        assert!(redirect.contains("200 OK"));
        assert!(redirect.contains("Test authorization complete"));
    }

    #[test]
    fn a_redirect_with_a_bad_state_answers_400_and_fails() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser = std::thread::spawn(move || get(port, "/?code=ATTACKER&state=wrong"));
        let err = wait_for_redirect(&listener, wait("expected")).unwrap_err();
        assert!(err.to_string().contains("state mismatch"));
        assert!(browser.join().unwrap().contains("400 Bad Request"));
    }

    #[test]
    fn a_redirect_without_state_is_rejected() {
        let err = parse_callback_path("/?code=c", "st", "Test").unwrap_err();
        assert!(err.to_string().contains("missing state"));
    }

    #[test]
    fn the_wait_ends_at_the_deadline_when_nothing_connects() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let started = Instant::now();
        let err = wait_for_redirect(
            &listener,
            RedirectWait {
                provider: "Test",
                expected_state: "st",
                timeout: Duration::from_millis(200),
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn callback_path_yields_the_code_and_surfaces_denials() {
        assert_eq!(
            parse_callback_path("/callback?code=a%2Fb&state=st", "st", "Test").unwrap(),
            "a/b"
        );
        let err = parse_callback_path("/callback?error=access_denied&state=st", "st", "Test")
            .unwrap_err();
        assert!(err.to_string().contains("access_denied"));
    }

    #[test]
    fn only_requests_carrying_code_or_error_count_as_the_redirect() {
        assert!(is_callback_request("/callback?code=abc&state=st"));
        assert!(is_callback_request("/?error=access_denied"));
        assert!(!is_callback_request("/favicon.ico"));
        assert!(!is_callback_request("/callback?decoded=1"));
    }

    #[test]
    fn pkce_challenge_matches_the_rfc_example() {
        // RFC 7636 appendix B.
        assert_eq!(
            Pkce::challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let pair = Pkce::new();
        assert_eq!(pair.verifier.len(), 64);
        assert_eq!(pair.challenge, Pkce::challenge_for(&pair.verifier));
        assert!(!format!("{pair:?}").contains(&pair.verifier));
    }

    #[test]
    fn percent_decoding_handles_plus_and_bad_escapes() {
        assert_eq!(percent_decode("a+b%20c%2"), "a b c%2");
        assert_eq!(percent_decode("%E2%9C%93"), "✓");
    }

    #[test]
    fn states_are_unique() {
        assert_ne!(random_state(), random_state());
    }

    #[test]
    fn token_files_round_trip_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.json");
        save_json(&path, &serde_json::json!({"a": 1})).unwrap();
        let back: serde_json::Value = load_json(&path, "test token").unwrap();
        assert_eq!(back["a"], 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let err =
            load_json::<serde_json::Value>(&dir.path().join("none"), "test token").unwrap_err();
        assert!(err.to_string().contains("void setup"));
    }
}
