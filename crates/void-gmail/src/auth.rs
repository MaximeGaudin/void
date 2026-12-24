use std::net::TcpListener;
use std::path::{Path, PathBuf};

use crate::error::GmailError;
use serde::{Deserialize, Serialize};
use tracing::{debug, info};
use void_core::permissions::{permission, Permission};

/// Scopes required for sync, send, reply, forward, and drafts.
const GMAIL_BASE_SCOPES: &str = "https://www.googleapis.com/auth/gmail.readonly \
                            https://www.googleapis.com/auth/gmail.send \
                            https://www.googleapis.com/auth/gmail.modify";

/// Extra scope for reading send-as HTML signatures (`--signature`).
const GMAIL_SETTINGS_BASIC: &str = "https://www.googleapis.com/auth/gmail.settings.basic";

/// Full mail access, the only scope Gmail's IMAP server accepts. Requested
/// only for connections with `push = "imap_idle"` (see `connector::push`).
pub const MAIL_SCOPE: &str = "https://mail.google.com/";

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
        void_core::oauth::load_json(path, "Google token").map_err(oauth_error)
    }

    pub fn save(&self, path: &Path) -> Result<(), GmailError> {
        // Holds OAuth access/refresh tokens — owner-only, written atomically.
        void_core::oauth::save_json(path, self).map_err(oauth_error)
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

/// Map a shared OAuth error into this crate's error type.
pub(crate) fn oauth_error(e: void_core::oauth::OAuthError) -> GmailError {
    match e {
        void_core::oauth::OAuthError::Decode(msg) => GmailError::Parse(msg),
        void_core::oauth::OAuthError::Io(e) => GmailError::Io(e),
        void_core::oauth::OAuthError::Auth(msg) => GmailError::Auth(msg),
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

const TOKENINFO_URL: &str = "https://oauth2.googleapis.com/tokeninfo";

/// The scopes Google granted to a live access token. `base_url` replaces the
/// address of Google in tests.
pub async fn granted_scopes(
    http: &reqwest::Client,
    base_url: Option<&str>,
    token: &str,
) -> anyhow::Result<Vec<String>> {
    let url = base_url.map_or(TOKENINFO_URL.into(), |base| format!("{base}/tokeninfo"));
    let answer = async {
        http.get(url)
            .query(&[("access_token", token)])
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?
            .json::<serde_json::Value>()
            .await
    };
    // The URL holds the token, and this error is logged and shown by
    // `void doctor`.
    let body = answer
        .await
        .map_err(|e| anyhow::Error::from(e.without_url()).context("Google tokeninfo failed"))?;
    let scopes = body["scope"].as_str().unwrap_or_default();
    Ok(void_core::permissions::split_scopes(scopes))
}

/// The warning for what Google did not grant: its consent page lets the user
/// untick each permission. `None` also when Google cannot be asked.
pub async fn permission_warning(
    http: &reqwest::Client,
    base_url: Option<&str>,
    token: &str,
    needed: &[Permission],
    includes: impl Fn(&str, &str) -> bool,
) -> Option<String> {
    let granted = match granted_scopes(http, base_url, token).await {
        Ok(granted) => granted,
        Err(e) => {
            debug!(error = %e, "cannot check the permissions of the Google token");
            return None;
        }
    };
    let is_granted = |scope: &str| {
        let short = |s: &str| s.trim_start_matches(SCOPE_PREFIX).to_string();
        let mut granted = granted.iter().map(|g| short(g));
        granted.any(|g| g == scope || includes(&g, scope))
    };
    void_core::permissions::missing_warning(
        needed,
        is_granted,
        "Run `void setup`, re-authenticate this connection and accept every permission",
    )
}

const SCOPE_PREFIX: &str = "https://www.googleapis.com/auth/";

/// What sync, send, reply, forward and drafts need: [`GMAIL_BASE_SCOPES`].
pub(crate) const PERMISSIONS: [Permission; 3] = [
    permission("gmail.readonly", "read your mail"),
    permission("gmail.send", "send mail"),
    permission(
        "gmail.modify",
        "archive, label, mark as read and write drafts",
    ),
];

/// Whether a granted Gmail scope covers another.
pub(crate) fn includes(granted: &str, needed: &str) -> bool {
    granted == MAIL_SCOPE || granted == "gmail.modify" && needed != "gmail.modify"
}

/// Base Gmail scopes (no settings). Used for setup / normal re-auth.
pub fn scopes() -> &'static str {
    GMAIL_BASE_SCOPES
}

/// Base scopes plus `gmail.settings.basic` for `--signature` send-as lookups.
pub fn scopes_with_settings() -> String {
    format!("{GMAIL_BASE_SCOPES} {GMAIL_SETTINGS_BASIC}")
}

/// Base scopes plus [`MAIL_SCOPE`], for a connection with IMAP IDLE push.
pub fn scopes_with_push() -> String {
    format!("{GMAIL_BASE_SCOPES} {MAIL_SCOPE}")
}

/// Run the full OAuth2 installed-app flow: open browser, listen on localhost
/// for the redirect, exchange code for tokens, and return the token cache.
///
/// The request carries a random `state` and a PKCE (S256) challenge, so a
/// redirect forged by another local page (login CSRF) is rejected; the
/// listener skips browser noise and gives up after three minutes.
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
    let state = void_core::oauth::random_state();
    let pkce = void_core::oauth::Pkce::new();

    let auth_url = authorization_url(creds, &redirect_uri, scopes, &state, &pkce.challenge);

    eprintln!("\nOpening browser for Google authorization...");
    eprintln!("If it doesn't open, visit this URL manually:\n{auth_url}\n");
    open::that(&auth_url).ok();

    // The wait blocks on the socket: keep it off the async workers.
    let code = tokio::task::spawn_blocking(move || wait_for_auth_code(&listener, &state))
        .await
        .map_err(|e| GmailError::Auth(format!("redirect listener failed: {e}")))??;
    debug!(code_len = code.len(), "authorization code received");

    let tokens = exchange_code_for_tokens(creds, &code, &redirect_uri, &pkce.verifier).await?;
    info!("token exchange successful");
    Ok(tokens)
}

fn authorization_url(
    creds: &InstalledCredentials,
    redirect_uri: &str,
    scopes: &str,
    state: &str,
    code_challenge: &str,
) -> String {
    format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&include_granted_scopes=true&state={}&code_challenge={}&code_challenge_method=S256",
        creds.auth_uri,
        urlencoding::encode(&creds.client_id),
        urlencoding::encode(redirect_uri),
        urlencoding::encode(scopes),
        urlencoding::encode(state),
        urlencoding::encode(code_challenge),
    )
}

/// Serve the loopback port until the redirect carrying `expected_state`
/// arrives and return its `code` (shared implementation in `void_core`).
fn wait_for_auth_code(listener: &TcpListener, expected_state: &str) -> Result<String, GmailError> {
    void_core::oauth::wait_for_redirect(
        listener,
        void_core::oauth::RedirectWait {
            provider: "Google",
            expected_state,
            timeout: void_core::oauth::DEFAULT_REDIRECT_TIMEOUT,
        },
    )
    .map_err(oauth_error)
}

/// Exchange the authorization code for access + refresh tokens.
async fn exchange_code_for_tokens(
    creds: &InstalledCredentials,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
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
            ("code_verifier", code_verifier),
        ])
        .send()
        .await?;
    let body = token_endpoint_body(resp, "token exchange failed").await?;
    let mut tokens = token_cache_from(&body, "token response")?;
    tokens.refresh_token = body["refresh_token"].as_str().map(str::to_string);
    Ok(tokens)
}

/// The JSON body of a token-endpoint answer, or an error carrying Google's
/// `error: error_description` for a non-2xx answer.
async fn token_endpoint_body(
    resp: reqwest::Response,
    context: &str,
) -> Result<serde_json::Value, GmailError> {
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(GmailError::Auth(format!(
            "{context} ({status}): {}",
            crate::error::google_error_message(&text)
        )));
    }
    serde_json::from_str(&text).map_err(|e| GmailError::Parse(e.to_string()))
}

fn token_cache_from(body: &serde_json::Value, what: &str) -> Result<TokenCache, GmailError> {
    let access_token = body["access_token"]
        .as_str()
        .ok_or_else(|| GmailError::Auth(format!("no access_token in {what}")))?
        .to_string();
    let expires_in = body["expires_in"].as_i64().unwrap_or(3600);
    Ok(TokenCache {
        access_token,
        refresh_token: None,
        expires_at: Some(chrono::Utc::now().timestamp() + expires_in),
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
    Ok(
        fresh_token(&http, store_path, connection_id, credentials_file)
            .await?
            .access_token,
    )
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
    fresh_token_at(http, &token_path, connection_id, credentials_file, None).await
}

/// The access token a connector keeps in memory, so that a poll does not read
/// the token file until it is about to expire.
#[derive(Default)]
pub struct AccessToken(std::sync::Mutex<Known>);

#[derive(Default)]
struct Known {
    current: Option<TokenCache>,
    /// The last one Google refused, whatever its expiry says: revoked, or the
    /// clock of this machine is late. The token file may still hold it.
    refused: Option<String>,
}

impl AccessToken {
    fn known(&self) -> std::sync::MutexGuard<'_, Known> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A usable access token: the one in memory, that of the token cache at
    /// `token_path`, or a refreshed one, written back there.
    pub async fn get(
        &self,
        http: &reqwest::Client,
        token_path: &Path,
        connection_id: &str,
        credentials_file: Option<&str>,
    ) -> Result<String, GmailError> {
        let refused = {
            let known = self.known();
            match &known.current {
                Some(token) if !token.expires_within(60) => return Ok(token.access_token.clone()),
                _ => known.refused.clone(),
            }
        };
        let token = fresh_token_at(
            http,
            token_path,
            connection_id,
            credentials_file,
            refused.as_deref(),
        )
        .await?;
        let access_token = token.access_token.clone();
        self.known().current = Some(token);
        Ok(access_token)
    }

    /// Read the token file again next time: it has a new token.
    pub fn forget(&self) {
        self.known().current = None;
    }

    /// Google answered 401: do not use this token again, not even from the
    /// token file.
    pub fn refused(&self) {
        let mut known = self.known();
        if let Some(token) = known.current.take() {
            known.refused = Some(token.access_token);
        }
    }
}

/// [`fresh_token`] for the token cache at `token_path` (Calendar keeps its
/// own file, see `void_calendar::connector::calendar_token_path`), unless it
/// is the `refused` one.
async fn fresh_token_at(
    http: &reqwest::Client,
    token_path: &Path,
    connection_id: &str,
    credentials_file: Option<&str>,
    refused: Option<&str>,
) -> Result<TokenCache, GmailError> {
    let token_path = token_path.to_path_buf();
    let cache = TokenCache::load(&token_path)?;
    if !cache.expires_within(60) && refused != Some(cache.access_token.as_str()) {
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
///
/// A rejected refresh (revoked or expired grant) says so and points at
/// `void setup`, instead of a bare "no access_token". Google does not rotate
/// refresh tokens today, but a returned one replaces the old.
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
    let body = token_endpoint_body(resp, "Google token refresh failed")
        .await
        .map_err(|e| match e {
            GmailError::Auth(msg) => {
                GmailError::Auth(format!("{msg} — run `void setup` to re-authenticate"))
            }
            other => other,
        })?;
    let mut tokens = token_cache_from(&body, "refresh response")?;
    tokens.refresh_token = Some(
        body["refresh_token"]
            .as_str()
            .unwrap_or(refresh_token)
            .to_string(),
    );
    Ok(tokens)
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
    fn mail_scope_is_requested_only_with_push() {
        assert!(!scopes().contains(MAIL_SCOPE));
        assert!(!scopes_with_settings().contains(MAIL_SCOPE));
        let push = scopes_with_push();
        assert!(push.contains(MAIL_SCOPE));
        assert!(push.contains("gmail.modify"));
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

    fn creds(token_uri: &str) -> InstalledCredentials {
        InstalledCredentials {
            client_id: "cid".into(),
            client_secret: "secret".into(),
            auth_uri: "https://accounts.example/auth".into(),
            token_uri: token_uri.into(),
        }
    }

    #[tokio::test]
    async fn refresh_rejection_keeps_googles_reason_and_points_at_setup() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant",
                "error_description": "Token has been expired or revoked."
            })))
            .mount(&server)
            .await;
        let err = refresh_access_token(
            &crate::api::build_http_client(),
            &creds(&server.uri()),
            "1//rt",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("invalid_grant: Token has been expired or revoked."),
            "{err}"
        );
        assert!(err.contains("void setup"), "{err}");
    }

    #[tokio::test]
    async fn refresh_keeps_a_rotated_refresh_token() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.new", "expires_in": 3599, "refresh_token": "1//rotated"
            })))
            .mount(&server)
            .await;
        let http = crate::api::build_http_client();
        let tokens = refresh_access_token(&http, &creds(&server.uri()), "1//old")
            .await
            .unwrap();
        assert_eq!(tokens.access_token, "ya29.new");
        assert_eq!(tokens.refresh_token.as_deref(), Some("1//rotated"));
    }

    fn write_creds(dir: &std::path::Path, token_uri: &str) -> String {
        let path = dir.join("creds.json");
        std::fs::write(
            &path,
            serde_json::json!({"installed": {
                "client_id": "cid", "client_secret": "s",
                "auth_uri": "https://accounts.example/auth", "token_uri": token_uri}})
            .to_string(),
        )
        .unwrap();
        path.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn fresh_token_refreshes_an_expired_token_and_rewrites_the_file() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.new", "expires_in": 3600})))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let creds = write_creds(dir.path(), &server.uri());
        let token_path = token_cache_path(dir.path(), "g");
        TokenCache {
            access_token: "ya29.old".into(),
            refresh_token: Some("1//r".into()),
            expires_at: Some(0),
        }
        .save(&token_path)
        .unwrap();
        let http = crate::api::build_http_client();
        let fresh = fresh_token(&http, dir.path(), "g", Some(&creds))
            .await
            .unwrap();
        assert_eq!(fresh.access_token, "ya29.new");
        let on_disk = TokenCache::load(&token_path).unwrap();
        assert_eq!(on_disk.access_token, "ya29.new");
        assert_eq!(on_disk.refresh_token.as_deref(), Some("1//r"));
        // Now fresh: served from the file, no second request (expect(1)).
        fresh_token(&http, dir.path(), "g", Some(&creds))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn fresh_token_without_refresh_token_points_at_setup() {
        let dir = tempfile::tempdir().unwrap();
        TokenCache {
            access_token: "ya29.old".into(),
            refresh_token: None,
            expires_at: Some(0),
        }
        .save(&token_cache_path(dir.path(), "g"))
        .unwrap();
        let err = fresh_access_token(dir.path(), "g", None).await.unwrap_err();
        assert!(err.to_string().contains("void setup"), "{err}");
    }

    #[test]
    fn authorization_url_carries_state_and_pkce() {
        let url = authorization_url(&creds("x"), "http://127.0.0.1:1", "s", "st-1", "chal");
        assert!(url.contains("&state=st-1"));
        assert!(url.contains("&code_challenge=chal&code_challenge_method=S256"));
    }

    #[test]
    fn stray_requests_are_skipped_and_a_forged_redirect_is_rejected() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser = std::thread::spawn(move || {
            let send = |path: &str| {
                let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                s.write_all(format!("GET {path} HTTP/1.1\r\n\r\n").as_bytes())
                    .unwrap();
                let mut out = String::new();
                s.read_to_string(&mut out).ok();
                out
            };
            send("/favicon.ico");
            send("/?code=ATTACKER_CODE&state=guess")
        });
        let err = wait_for_auth_code(&listener, "real-state").unwrap_err();
        assert!(err.to_string().contains("state mismatch"), "{err}");
        assert!(browser.join().unwrap().contains("400"));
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
                assert!(msg.contains("void setup"), "unexpected message: {msg}");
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
