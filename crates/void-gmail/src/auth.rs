use std::io::{BufRead, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};

use crate::error::GmailError;
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

/// Scopes required for sync, send, reply, forward, and drafts.
const GMAIL_BASE_SCOPES: &str = "https://www.googleapis.com/auth/gmail.readonly \
                            https://www.googleapis.com/auth/gmail.send \
                            https://www.googleapis.com/auth/gmail.modify";

/// Extra scope for reading send-as HTML signatures (`--signature`).
const GMAIL_SETTINGS_BASIC: &str = "https://www.googleapis.com/auth/gmail.settings.basic";

/// Google OAuth2 token state, cached to disk.
#[derive(Clone, Serialize, Deserialize)]
pub struct TokenCache {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>,
}

// Manual `Debug` so the access/refresh tokens are never dumped by `{:?}`.
impl std::fmt::Debug for TokenCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenCache")
            .field(
                "access_token",
                &void_core::config::redact_token(&self.access_token),
            )
            .field(
                "refresh_token",
                &self
                    .refresh_token
                    .as_deref()
                    .map(void_core::config::redact_token),
            )
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Google OAuth2 client credentials (from downloaded JSON).
#[derive(Debug, Clone, Deserialize)]
pub struct ClientCredentials {
    pub installed: Option<InstalledCredentials>,
}

#[derive(Clone, Deserialize)]
pub struct InstalledCredentials {
    pub client_id: String,
    pub client_secret: String,
    pub auth_uri: String,
    pub token_uri: String,
}

// Manual `Debug` so the OAuth `client_secret` is never dumped by `{:?}`.
impl std::fmt::Debug for InstalledCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstalledCredentials")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &void_core::config::redact_token(&self.client_secret),
            )
            .field("auth_uri", &self.auth_uri)
            .field("token_uri", &self.token_uri)
            .finish()
    }
}

impl TokenCache {
    pub fn load(path: &Path) -> Result<Self, GmailError> {
        debug!(path = %path.display(), "loading token cache");
        let content = std::fs::read_to_string(path).map_err(|e| {
            GmailError::Auth(format!(
                "failed to read token cache at {}: {e}",
                path.display()
            ))
        })?;
        serde_json::from_str(&content).map_err(|e| GmailError::Parse(e.to_string()))
    }

    pub fn save(&self, path: &Path) -> Result<(), GmailError> {
        debug!(path = %path.display(), "saving token cache");
        let content = serde_json::to_string_pretty(self).map_err(GmailError::from)?;
        // Holds OAuth access/refresh tokens — keep it owner-only.
        void_core::config::write_secure(path, content)?;
        Ok(())
    }

    /// Whether the access token expires within `margin_secs` (or has no
    /// known expiry).
    pub fn expires_within(&self, margin_secs: i64) -> bool {
        self.expires_at
            .map(|exp| chrono::Utc::now().timestamp() >= exp - margin_secs)
            .unwrap_or(true)
    }

    /// Keep `prior` when an incremental code exchange omitted `refresh_token`.
    pub fn preserve_refresh_token(&mut self, prior: Option<String>) {
        if self.refresh_token.is_none() {
            self.refresh_token = prior;
        }
    }
}

pub fn token_cache_path(store_path: &Path, connection_id: &str) -> PathBuf {
    store_path.join(format!("{connection_id}-token.json"))
}

const EMBEDDED_CREDENTIALS: &str = include_str!("../google-credentials.json");

/// Load credentials from a file, or use the embedded default if no path is given.
pub fn load_client_credentials(
    credentials_file: Option<&str>,
) -> Result<InstalledCredentials, GmailError> {
    let content = match credentials_file {
        Some(path) if !path.is_empty() => {
            let expanded = void_core::config::expand_tilde(path);
            debug!(path = %expanded.display(), "loading client credentials from file");
            std::fs::read_to_string(&expanded).map_err(|e| {
                GmailError::Auth(format!(
                    "failed to read credentials file at {}: {e}",
                    expanded.display()
                ))
            })?
        }
        _ => {
            debug!("using embedded default Google credentials");
            EMBEDDED_CREDENTIALS.to_string()
        }
    };
    let creds: ClientCredentials =
        serde_json::from_str(&content).map_err(|e| GmailError::Parse(e.to_string()))?;
    creds
        .installed
        .ok_or_else(|| GmailError::Auth("credentials missing 'installed' key".into()))
}

/// Base Gmail scopes (no settings). Used for setup / normal re-auth.
pub fn scopes() -> &'static str {
    GMAIL_BASE_SCOPES
}

/// Base scopes plus `gmail.settings.basic` for `--signature` send-as lookups.
pub fn scopes_with_settings() -> String {
    format!("{GMAIL_BASE_SCOPES} {GMAIL_SETTINGS_BASIC}")
}

/// Run the full OAuth2 installed-app flow: open browser, listen on localhost
/// for the redirect, exchange code for tokens, and return the token cache.
pub async fn authorize_interactive(
    creds: &InstalledCredentials,
    custom_scopes: Option<&str>,
) -> Result<TokenCache, GmailError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| GmailError::Auth(format!("failed to bind loopback port: {e}")))?;
    let port = listener.local_addr()?.port();
    info!(port, "starting OAuth flow");
    let redirect_uri = format!("http://127.0.0.1:{port}");
    let scopes = custom_scopes.unwrap_or(GMAIL_BASE_SCOPES);

    let auth_url = format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&include_granted_scopes=true",
        creds.auth_uri,
        urlencoding::encode(&creds.client_id),
        urlencoding::encode(&redirect_uri),
        urlencoding::encode(scopes),
    );

    eprintln!("\nOpening browser for Google authorization...");
    eprintln!("If it doesn't open, visit this URL manually:\n{auth_url}\n");
    open::that(&auth_url).ok();

    let code = wait_for_auth_code(&listener)?;
    debug!(code_len = code.len(), "authorization code received");

    let tokens = exchange_code_for_tokens(creds, &code, &redirect_uri).await?;
    info!("token exchange successful");
    Ok(tokens)
}

/// Block until the OAuth redirect hits our local server, extract the `code` param.
fn wait_for_auth_code(listener: &TcpListener) -> Result<String, GmailError> {
    let (mut stream, _) = listener
        .accept()
        .map_err(|e| GmailError::Auth(format!("failed to accept connection: {e}")))?;
    let mut reader = std::io::BufReader::new(&stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;

    let path = request_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| GmailError::Auth("malformed HTTP request from redirect".into()))?;

    let code = url::Url::parse(&format!("http://localhost{path}"))
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "code")
                .map(|(_, v)| v.to_string())
        })
        .ok_or_else(|| {
            GmailError::Auth(
                "no authorization code found in redirect (did you deny access?)".into(),
            )
        })?;
    debug!(code_len = code.len(), "authorization code extracted");

    let body = "<!DOCTYPE html><html><body><h2>Authorization successful!</h2>\
                <p>You can close this tab and return to your terminal.</p></body></html>";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).ok();

    Ok(code)
}

/// Exchange the authorization code for access + refresh tokens.
async fn exchange_code_for_tokens(
    creds: &InstalledCredentials,
    code: &str,
    redirect_uri: &str,
) -> Result<TokenCache, GmailError> {
    let http = crate::api::build_http_client();
    let resp = http
        .post(&creds.token_uri)
        .form(&[
            ("code", code),
            ("client_id", &creds.client_id),
            ("client_secret", &creds.client_secret),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .await?;

    let status = resp.status();
    let body: serde_json::Value = resp.json().await?;

    if !status.is_success() {
        return Err(GmailError::Auth(format!(
            "token exchange failed ({}): {}",
            status,
            body.get("error_description")
                .or(body.get("error"))
                .map(|v| v.to_string())
                .unwrap_or_else(|| body.to_string())
        )));
    }

    let access_token = body["access_token"]
        .as_str()
        .ok_or_else(|| GmailError::Auth("no access_token in token response".into()))?
        .to_string();
    let refresh_token = body["refresh_token"].as_str().map(|s| s.to_string());
    let expires_in = body["expires_in"].as_i64().unwrap_or(3600);
    let expires_at = chrono::Utc::now().timestamp() + expires_in;

    Ok(TokenCache {
        access_token,
        refresh_token,
        expires_at: Some(expires_at),
    })
}

/// A usable access token for `connection_id`: the cached one, or a refreshed
/// one (written back to the cache) when it expires within a minute.
///
/// The one place Gmail and Calendar refresh Google tokens.
pub async fn fresh_access_token(
    store_path: &Path,
    connection_id: &str,
    credentials_file: Option<&str>,
) -> Result<String, GmailError> {
    let http = crate::api::build_http_client();
    Ok(fresh_token(&http, store_path, connection_id, credentials_file)
        .await?
        .access_token)
}

/// [`fresh_access_token`], returning the whole cache entry (with its
/// expiry) and reusing the caller's HTTP client for a refresh.
pub async fn fresh_token(
    http: &reqwest::Client,
    store_path: &Path,
    connection_id: &str,
    credentials_file: Option<&str>,
) -> Result<TokenCache, GmailError> {
    let token_path = token_cache_path(store_path, connection_id);
    let cache = TokenCache::load(&token_path)?;
    if !cache.expires_within(60) {
        debug!(connection_id, "token fresh, reusing");
        return Ok(cache);
    }
    debug!(connection_id, "refreshing access token");
    let Some(refresh_token) = cache.refresh_token.clone() else {
        return Err(GmailError::Auth(
            "token expired and no refresh token available. Run `void setup`".into(),
        ));
    };
    let creds = load_client_credentials(credentials_file)?;
    let cache = refresh_access_token(http, &creds, &refresh_token).await?;
    cache.save(&token_path)?;
    Ok(cache)
}

/// Refresh the access token using the refresh token.
pub async fn refresh_access_token(
    http: &reqwest::Client,
    creds: &InstalledCredentials,
    refresh_token: &str,
) -> Result<TokenCache, GmailError> {
    let resp = http
        .post(&creds.token_uri)
        .form(&[
            ("client_id", creds.client_id.as_str()),
            ("client_secret", creds.client_secret.as_str()),
            ("refresh_token", refresh_token),
            ("grant_type", "refresh_token"),
        ])
        .send()
        .await?;

    let body: serde_json::Value = resp.json().await?;
    let access_token = body["access_token"]
        .as_str()
        .ok_or_else(|| GmailError::Auth("no access_token in refresh response".into()))?
        .to_string();

    let expires_in = body["expires_in"].as_i64().unwrap_or(3600);
    let expires_at = chrono::Utc::now().timestamp() + expires_in;

    Ok(TokenCache {
        access_token,
        refresh_token: Some(refresh_token.to_string()),
        expires_at: Some(expires_at),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_exclude_settings_basic() {
        assert!(!scopes().contains("gmail.settings.basic"));
        assert!(scopes().contains("gmail.readonly"));
        assert!(scopes().contains("gmail.send"));
        assert!(scopes().contains("gmail.modify"));
    }

    #[test]
    fn scopes_with_settings_includes_basic() {
        let s = scopes_with_settings();
        assert!(s.contains("gmail.settings.basic"));
        assert!(s.contains("gmail.readonly"));
    }

    #[test]
    fn preserve_refresh_token_keeps_prior_when_absent() {
        let mut cache = TokenCache {
            access_token: "ya29.new".into(),
            refresh_token: None,
            expires_at: Some(1),
        };
        cache.preserve_refresh_token(Some("1//old".into()));
        assert_eq!(cache.refresh_token.as_deref(), Some("1//old"));
    }

    #[test]
    fn preserve_refresh_token_keeps_new_when_present() {
        let mut cache = TokenCache {
            access_token: "ya29.new".into(),
            refresh_token: Some("1//new".into()),
            expires_at: Some(1),
        };
        cache.preserve_refresh_token(Some("1//old".into()));
        assert_eq!(cache.refresh_token.as_deref(), Some("1//new"));
    }

    #[test]
    fn token_cache_save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("void-gmail-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token.json");

        let cache = TokenCache {
            access_token: "ya29.test".into(),
            refresh_token: Some("1//refresh".into()),
            expires_at: Some(1_700_000_000),
        };
        cache.save(&path).unwrap();

        let loaded = TokenCache::load(&path).unwrap();
        assert_eq!(loaded.access_token, "ya29.test");
        assert_eq!(loaded.refresh_token.as_deref(), Some("1//refresh"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn token_cache_path_joins_connection_id() {
        let store_dir = std::env::temp_dir().join("void-store");
        let store = store_dir.as_path();
        let path = token_cache_path(store, "gmail-1");
        assert!(path.ends_with("gmail-1-token.json"));
        assert!(path.to_str().unwrap().contains("gmail-1"));
    }

    #[test]
    fn token_cache_load_missing_file_err() {
        let path =
            std::env::temp_dir().join(format!("void-gmail-no-token-{}", uuid::Uuid::new_v4()));
        let err = TokenCache::load(&path).unwrap_err();
        match err {
            GmailError::Auth(msg) => {
                assert!(
                    msg.contains("failed to read token cache"),
                    "unexpected message: {msg}"
                );
            }
            other => panic!("expected Auth error, got {other:?}"),
        }
    }

    #[test]
    fn token_cache_load_invalid_json_err() {
        let dir =
            std::env::temp_dir().join(format!("void-gmail-bad-json-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token.json");
        std::fs::write(&path, "not json").unwrap();

        let err = TokenCache::load(&path).unwrap_err();
        match err {
            GmailError::Parse(msg) => assert!(!msg.is_empty(), "expected parse detail"),
            other => panic!("expected Parse error, got {other:?}"),
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_client_credentials_missing_installed_err() {
        let dir = std::env::temp_dir().join(format!("void-gmail-creds-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.json");
        std::fs::write(&path, r#"{"web": {}}"#).unwrap();

        let err = load_client_credentials(Some(path.to_str().unwrap())).unwrap_err();
        match err {
            GmailError::Auth(msg) => assert_eq!(msg, "credentials missing 'installed' key"),
            other => panic!("expected Auth error, got {other:?}"),
        }

        std::fs::remove_dir_all(&dir).ok();
    }
}
