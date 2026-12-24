use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use reqwest::{Client, Response};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use void_core::http::{self, HttpError, RetryPolicy};
use void_core::permissions::{missing_warning, permission, split_scopes, Permission};

pub const OAUTH_REDIRECT_URI: &str = "http://localhost:8765";
pub const OAUTH_SCOPES: &str = "read submit identity";

/// What each of [`OAUTH_SCOPES`] is for.
const PERMISSIONS: [Permission; 3] = [
    permission("read", "read posts and comments"),
    permission("submit", "comment"),
    permission("identity", "know which account it is"),
];

const DEFAULT_OAUTH_BASE: &str = "https://www.reddit.com";
const DEFAULT_API_BASE: &str = "https://oauth.reddit.com";
const USER_AGENT: &str = "void-cli/1.0 (by /u/void-cli)";
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Deserialize)]
pub struct RedditListing {
    pub data: RedditListingData,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RedditListingData {
    #[serde(default)]
    pub(crate) children: Vec<RedditListingItem>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", content = "data")]
pub enum RedditListingItem {
    #[serde(rename = "t3")]
    Post(RedditPost),
    #[serde(rename = "t1")]
    Comment(RedditComment),
    #[serde(rename = "more")]
    More(MoreStub),
}

#[derive(Debug, Clone, Deserialize)]
pub struct MoreStub {}

#[derive(Debug, Clone, Deserialize)]
pub struct RedditPost {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub score: Option<i32>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub permalink: Option<String>,
    #[serde(default)]
    pub num_comments: Option<u32>,
    #[serde(default)]
    pub upvote_ratio: Option<f64>,
    #[serde(default)]
    pub created_utc: Option<f64>,
    #[serde(default)]
    pub subreddit: Option<String>,
    #[serde(default)]
    pub selftext: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RedditComment {
    pub id: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub score: Option<i32>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub link_id: Option<String>,
    #[serde(default)]
    pub created_utc: Option<f64>,
    #[serde(default)]
    pub depth: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_replies")]
    pub(crate) replies: RedditReplies,
}

#[derive(Debug, Clone, Default)]
pub(crate) enum RedditReplies {
    #[default]
    Empty,
    Listing(RedditListing),
}

fn deserialize_replies<'de, D>(deserializer: D) -> Result<RedditReplies, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.as_str().is_some_and(str::is_empty) {
        return Ok(RedditReplies::Empty);
    }
    if let Ok(listing) = serde_json::from_value::<RedditListing>(value) {
        return Ok(RedditReplies::Listing(listing));
    }
    Ok(RedditReplies::Empty)
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OAuthTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: u64,
    /// What the user granted, when Reddit says it.
    pub scope: Option<String>,
}

struct CachedToken {
    access_token: String,
    /// Unix seconds (wall clock). A monotonic `Instant` pauses while a Mac
    /// sleeps, so a token Reddit had expired looked valid for hours.
    expires_at: i64,
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

pub struct RedditClient {
    http: Client,
    client_id: String,
    client_secret: String,
    refresh_token: Option<String>,
    oauth_base: String,
    api_base: String,
    token: Mutex<Option<CachedToken>>,
    /// Scopes of the last token Reddit gave.
    scopes: Mutex<Option<Vec<String>>>,
    retry: RetryPolicy,
    cancel: CancellationToken,
}

/// Longest wait for Reddit's rate-limit window to reset.
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(120);

/// When Reddit says the request budget is used up (`X-Ratelimit-Remaining`
/// below 1), how long until it resets (`X-Ratelimit-Reset`, capped).
fn rate_limit_wait(resp: &Response) -> Option<Duration> {
    let header = |name: &str| -> Option<f64> {
        resp.headers().get(name)?.to_str().ok()?.trim().parse().ok()
    };
    ratelimit_wait_for(header("x-ratelimit-remaining"), header("x-ratelimit-reset"))
}

fn ratelimit_wait_for(remaining: Option<f64>, reset_secs: Option<f64>) -> Option<Duration> {
    let remaining = remaining?;
    if remaining >= 1.0 {
        return None;
    }
    let reset = reset_secs?.max(0.0);
    Some(Duration::from_secs_f64(reset).min(MAX_RATE_LIMIT_WAIT))
}

/// Turn a non-2xx response into an error carrying the status and a truncated body.
async fn checked(resp: Response, what: &str) -> anyhow::Result<Response> {
    match http::ensure_success(resp).await {
        Ok(resp) => Ok(resp),
        Err(HttpError::Status { status, body }) => anyhow::bail!("{what} {status}: {body}"),
        Err(e) => Err(e.into()),
    }
}

impl RedditClient {
    pub fn new(client_id: &str, client_secret: &str) -> Self {
        Self::with_refresh_token(client_id, client_secret, None)
    }

    pub fn with_refresh_token(
        client_id: &str,
        client_secret: &str,
        refresh_token: Option<String>,
    ) -> Self {
        Self::with_bases(
            client_id,
            client_secret,
            refresh_token,
            DEFAULT_OAUTH_BASE,
            DEFAULT_API_BASE,
        )
    }

    pub(crate) fn with_bases(
        client_id: &str,
        client_secret: &str,
        refresh_token: Option<String>,
        oauth_base: &str,
        api_base: &str,
    ) -> Self {
        Self {
            // Timeouts from `void_core::http`; Reddit asks for a descriptive
            // agent of its own, so the historical one is kept.
            http: http::client_builder()
                .user_agent(USER_AGENT)
                .build()
                .expect("HTTP client (TLS backend) initialises"),
            client_id: client_id.to_string(),
            client_secret: client_secret.to_string(),
            refresh_token,
            oauth_base: oauth_base.trim_end_matches('/').to_string(),
            api_base: api_base.trim_end_matches('/').to_string(),
            token: Mutex::new(None),
            scopes: Mutex::new(None),
            retry: RetryPolicy::default(),
            cancel: CancellationToken::new(),
        }
    }

    /// Replace the retry policy (tests use a fast one).
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Send with `void_core::http` retries (GETs only: a comment is posted once).
    async fn send(&self, req: reqwest::RequestBuilder) -> anyhow::Result<Response> {
        Ok(http::send_with_retry(req, &self.retry, &self.cancel).await?)
    }

    /// Send the request built by `build` with the cached bearer token. A `401`
    /// means the token died early (revoked, or expired while we were not
    /// looking): drop it, fetch a fresh one and send once more. Reddit
    /// rejected the first attempt, so even a `POST` is safe to repeat.
    async fn send_authed(
        &self,
        build: impl Fn(&str) -> reqwest::RequestBuilder,
    ) -> anyhow::Result<Response> {
        let token = self.access_token().await?;
        let resp = self.send(build(&token)).await?;
        let resp = if resp.status() != reqwest::StatusCode::UNAUTHORIZED {
            resp
        } else {
            if let Ok(mut guard) = self.token.lock() {
                *guard = None;
            }
            let token = self.fetch_token().await?;
            self.send(build(&token)).await?
        };
        if let Some(wait) = rate_limit_wait(&resp) {
            tracing::warn!(
                wait_secs = wait.as_secs(),
                "Reddit rate limit used up, waiting for the reset"
            );
            tokio::time::sleep(wait).await;
        }
        Ok(resp)
    }

    pub fn has_user_token(&self) -> bool {
        self.refresh_token.is_some()
    }

    pub fn authorize_url(&self, state: &str, redirect_uri: &str) -> String {
        format!(
            "{}/api/v1/authorize?client_id={}&response_type=code&state={}&redirect_uri={}&duration=permanent&scope={}",
            self.oauth_base,
            urlencoding::encode(&self.client_id),
            urlencoding::encode(state),
            urlencoding::encode(redirect_uri),
            urlencoding::encode(OAUTH_SCOPES),
        )
    }

    pub async fn exchange_authorization_code(
        &self,
        code: &str,
        redirect_uri: &str,
    ) -> anyhow::Result<OAuthTokens> {
        let body = format!(
            "grant_type=authorization_code&code={}&redirect_uri={}",
            urlencoding::encode(code),
            urlencoding::encode(redirect_uri),
        );
        self.request_tokens(&body).await
    }

    /// Address of a user's avatar; `None` for a deleted or suspended account.
    pub async fn user_icon(&self, name: &str) -> anyhow::Result<Option<String>> {
        let url = format!("{}/user/{}/about", self.api_base, urlencoding::encode(name));
        let response = self
            .send_authed(|token| {
                self.http
                    .get(&url)
                    .header("Authorization", format!("Bearer {token}"))
            })
            .await?;
        if matches!(response.status().as_u16(), 403 | 404) {
            return Ok(None);
        }
        let body: serde_json::Value = checked(response, "Reddit user").await?.json().await?;
        // Reddit escapes the URL as HTML.
        Ok(body["data"]["icon_img"]
            .as_str()
            .filter(|u| u.starts_with("https://"))
            .map(|u| u.replace("&amp;", "&")))
    }

    pub async fn subreddit_hot(
        &self,
        subreddit: &str,
        limit: u32,
    ) -> anyhow::Result<Vec<RedditPost>> {
        let url = format!("{}/r/{}/hot", self.api_base, sanitize_subreddit(subreddit));

        let response = self
            .send_authed(|token| {
                self.http
                    .get(&url)
                    .query(&[("limit", limit.to_string())])
                    .header("Authorization", format!("Bearer {token}"))
            })
            .await?;
        let response = checked(response, "Reddit API error").await?;

        let listing: RedditListing = response.json().await?;
        Ok(listing
            .data
            .children
            .into_iter()
            .filter_map(|item| match item {
                RedditListingItem::Post(post) => Some(post),
                _ => None,
            })
            .collect())
    }

    pub async fn get_post_comments(
        &self,
        post_id: &str,
        sort: &str,
        limit: u32,
        depth: u32,
    ) -> anyhow::Result<(RedditPost, Vec<RedditComment>)> {
        let url = format!("{}/comments/{}", self.api_base, post_id);

        let response = self
            .send_authed(|token| {
                self.http
                    .get(&url)
                    .query(&[
                        ("sort", sort.to_string()),
                        ("limit", limit.to_string()),
                        ("depth", depth.to_string()),
                    ])
                    .header("Authorization", format!("Bearer {token}"))
            })
            .await?;
        let response = checked(response, "Reddit API error").await?;

        let listings: Vec<RedditListing> = response.json().await?;
        let post = listings
            .first()
            .and_then(|listing| {
                listing.data.children.first().and_then(|item| match item {
                    RedditListingItem::Post(post) => Some(post.clone()),
                    _ => None,
                })
            })
            .ok_or_else(|| anyhow::anyhow!("Reddit comments response missing post listing"))?;

        let mut comments = Vec::new();
        if let Some(comment_listing) = listings.get(1) {
            flatten_comments(&comment_listing.data.children, &mut comments);
        }

        Ok((post, comments))
    }

    pub async fn post_comment(&self, thing_id: &str, text: &str) -> anyhow::Result<String> {
        if !self.has_user_token() {
            anyhow::bail!(
                "Reddit commenting requires OAuth authorization. Run `void setup` and enable commenting."
            );
        }

        let url = format!("{}/api/comment", self.api_base);
        let body = format!(
            "thing_id={}&text={}&api_type=json",
            urlencoding::encode(thing_id),
            urlencoding::encode(text),
        );

        let response = self
            .send_authed(|token| {
                self.http
                    .post(&url)
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(body.clone())
            })
            .await?;
        let raw = checked(response, "Reddit API error")
            .await?
            .text()
            .await
            .unwrap_or_default();

        let parsed: CommentResponse = serde_json::from_str(&raw).map_err(|e| {
            anyhow::anyhow!(
                "Failed to parse Reddit comment response: {e}: {}",
                http::truncate_chars(&raw, http::MAX_ERROR_BODY_CHARS)
            )
        })?;

        if let Some(errors) = parsed.json.errors {
            if !errors.is_empty() {
                anyhow::bail!("Reddit comment error: {errors:?}");
            }
        }

        let comment_id = parsed
            .json
            .data
            .and_then(|data| data.things.into_iter().next())
            .and_then(|thing| thing.data.id)
            .ok_or_else(|| anyhow::anyhow!("Reddit comment response missing comment id"))?;

        Ok(format!("t1_{comment_id}"))
    }

    pub(crate) async fn access_token(&self) -> anyhow::Result<String> {
        if let Some(token) = self.cached_token()? {
            return Ok(token);
        }
        self.fetch_token().await
    }

    fn cached_token(&self) -> anyhow::Result<Option<String>> {
        let guard = self
            .token
            .lock()
            .map_err(|_| anyhow::anyhow!("token lock poisoned"))?;
        Ok(guard.as_ref().and_then(|cached| {
            if cached.expires_at > now_secs() {
                Some(cached.access_token.clone())
            } else {
                None
            }
        }))
    }

    async fn fetch_token(&self) -> anyhow::Result<String> {
        let body = if let Some(ref refresh_token) = self.refresh_token {
            format!(
                "grant_type=refresh_token&refresh_token={}",
                urlencoding::encode(refresh_token)
            )
        } else {
            "grant_type=client_credentials".to_string()
        };

        let tokens = self.request_tokens(&body).await?;
        self.store_access_token(&tokens.access_token, tokens.expires_in);
        if let Ok(mut scopes) = self.scopes.lock() {
            *scopes = tokens.scope.as_deref().map(split_scopes);
        }
        Ok(tokens.access_token)
    }

    async fn request_tokens(&self, body: &str) -> anyhow::Result<OAuthTokens> {
        let url = format!("{}/api/v1/access_token", self.oauth_base);
        let auth = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", self.client_id, self.client_secret));

        let response = self
            .send(
                self.http
                    .post(&url)
                    .header("Authorization", format!("Basic {auth}"))
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(body.to_string()),
            )
            .await?;
        let response = checked(response, "Reddit OAuth error").await?;

        let token_response: TokenResponse = response.json().await?;
        Ok(OAuthTokens {
            access_token: token_response.access_token,
            refresh_token: token_response.refresh_token,
            expires_in: token_response.expires_in,
            scope: token_response.scope,
        })
    }

    /// Warns about what the user did not grant. Known once a request was made,
    /// and only of a token that acts for the user.
    pub(crate) fn permission_warning(&self) -> Option<String> {
        self.refresh_token.as_ref()?;
        let scopes = self.scopes.lock().ok()?;
        let granted = scopes.as_ref()?;
        missing_warning(
            &PERMISSIONS,
            |scope| granted.iter().any(|g| g == scope || g == "*"),
            "Run `void setup` and re-authenticate this connection",
        )
    }

    fn store_access_token(&self, access_token: &str, expires_in: u64) {
        let lifetime = Duration::from_secs(expires_in).saturating_sub(TOKEN_REFRESH_MARGIN);
        let expires_at = now_secs() + i64::try_from(lifetime.as_secs()).unwrap_or(i64::MAX / 2);
        if let Ok(mut guard) = self.token.lock() {
            *guard = Some(CachedToken {
                access_token: access_token.to_string(),
                expires_at,
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn expired_token_for_test(&self, token: &str) {
        let mut guard = self.token.lock().unwrap();
        *guard = Some(CachedToken {
            access_token: token.to_string(),
            expires_at: now_secs() - 1,
        });
    }
}

fn flatten_comments(children: &[RedditListingItem], out: &mut Vec<RedditComment>) {
    for item in children {
        match item {
            RedditListingItem::Comment(comment) => {
                if let RedditReplies::Listing(listing) = &comment.replies {
                    flatten_comments(&listing.data.children, out);
                }
                out.push(RedditComment {
                    replies: RedditReplies::Empty,
                    ..comment.clone()
                });
            }
            RedditListingItem::More(_) => {}
            RedditListingItem::Post(_) => {}
        }
    }
}

#[derive(Debug, Deserialize)]
struct CommentResponse {
    json: CommentResponseJson,
}

#[derive(Debug, Deserialize)]
struct CommentResponseJson {
    #[serde(default)]
    errors: Option<Vec<serde_json::Value>>,
    data: Option<CommentResponseData>,
}

#[derive(Debug, Deserialize)]
struct CommentResponseData {
    things: Vec<CommentThing>,
}

#[derive(Debug, Deserialize)]
struct CommentThing {
    data: CommentThingData,
}

#[derive(Debug, Deserialize)]
struct CommentThingData {
    id: Option<String>,
}

/// Normalize subreddit names for API paths and stable IDs.
pub fn sanitize_subreddit(name: &str) -> String {
    name.trim()
        .trim_start_matches("r/")
        .trim_start_matches('/')
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

/// Extract a Reddit post ID from an external ID, URL, or raw ID.
pub fn extract_post_id(input: &str) -> anyhow::Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        anyhow::bail!("post id is empty");
    }

    if let Some(id) = trimmed.strip_prefix("t3_") {
        return Ok(id.to_string());
    }

    if trimmed.contains("_post_") {
        if let Some(rest) = trimmed.rsplit("_post_").next() {
            return Ok(rest.to_string());
        }
    }

    if trimmed.starts_with("reddit_") {
        if let Some(rest) = trimmed.rsplit('_').next() {
            return Ok(rest.to_string());
        }
    }

    if trimmed.contains("/comments/") {
        let parts: Vec<&str> = trimmed.split('/').collect();
        if let Some(idx) = parts.iter().position(|p| *p == "comments") {
            if let Some(id) = parts.get(idx + 1) {
                return Ok(id.to_string());
            }
        }
    }

    if trimmed.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Ok(trimmed.to_string());
    }

    anyhow::bail!("unable to parse Reddit post id from '{trimmed}'")
}

/// Extract a Reddit comment ID from a void message external ID.
pub fn extract_comment_id_from_external(
    msg_external_id: &str,
    connection_id: &str,
) -> anyhow::Result<String> {
    let prefix = format!("reddit_{connection_id}_comment_");
    msg_external_id
        .strip_prefix(&prefix)
        .map(str::to_string)
        .ok_or_else(|| {
            anyhow::anyhow!("unable to parse Reddit comment id from '{msg_external_id}'")
        })
}

/// Extract a Reddit post ID from a void post-body message external ID.
pub fn extract_post_id_from_postbody_external(
    msg_external_id: &str,
    connection_id: &str,
) -> anyhow::Result<String> {
    let prefix = format!("reddit_{connection_id}_postbody_");
    msg_external_id
        .strip_prefix(&prefix)
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("unable to parse Reddit post id from '{msg_external_id}'"))
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{body_string, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[test]
    fn sanitize_subreddit_strips_prefix_and_invalid_chars() {
        assert_eq!(sanitize_subreddit("r/Rust"), "rust");
        assert_eq!(sanitize_subreddit("/programming"), "programming");
        assert_eq!(sanitize_subreddit("start-ups!"), "startups");
    }

    #[test]
    fn extract_post_id_from_various_inputs() {
        assert_eq!(extract_post_id("abc123").unwrap(), "abc123");
        assert_eq!(extract_post_id("t3_abc123").unwrap(), "abc123");
        assert_eq!(
            extract_post_id("reddit_reddit_post_abc123").unwrap(),
            "abc123"
        );
        assert_eq!(
            extract_post_id("https://www.reddit.com/r/rust/comments/abc123/title/").unwrap(),
            "abc123"
        );
    }

    #[test]
    fn extract_comment_id_from_external_id() {
        assert_eq!(
            super::extract_comment_id_from_external("reddit_reddit_comment_xyz", "reddit").unwrap(),
            "xyz"
        );
    }

    #[test]
    fn deserialize_listing_response() {
        let json = r#"{
            "kind": "Listing",
            "data": {
                "children": [{
                    "kind": "t3",
                    "data": {
                        "id": "abc123",
                        "title": "Hello Rust",
                        "author": "dev",
                        "score": 150,
                        "url": "https://example.com",
                        "permalink": "/r/rust/comments/abc123/hello/",
                        "num_comments": 42,
                        "upvote_ratio": 0.91,
                        "created_utc": 1700000000.0,
                        "subreddit": "rust",
                        "selftext": "body"
                    }
                }]
            }
        }"#;
        let listing: RedditListing = serde_json::from_str(json).unwrap();
        assert_eq!(listing.data.children.len(), 1);
        let post = match &listing.data.children[0] {
            RedditListingItem::Post(post) => post,
            _ => panic!("expected post"),
        };
        assert_eq!(post.id, "abc123");
        assert_eq!(post.title.as_deref(), Some("Hello Rust"));
        assert_eq!(post.score, Some(150));
    }

    #[test]
    fn deserialize_missing_optional_fields() {
        let json = r#"{
            "data": {
                "children": [{
                    "kind": "t3",
                    "data": {
                        "id": "x1",
                        "title": null,
                        "author": null,
                        "score": null,
                        "url": null,
                        "permalink": null,
                        "num_comments": null,
                        "upvote_ratio": null,
                        "created_utc": null,
                        "subreddit": null,
                        "selftext": null
                    }
                }]
            }
        }"#;
        let listing: RedditListing = serde_json::from_str(json).unwrap();
        let post = match &listing.data.children[0] {
            RedditListingItem::Post(post) => post,
            _ => panic!("expected post"),
        };
        assert_eq!(post.id, "x1");
        assert!(post.title.is_none());
        assert!(post.score.is_none());
    }

    #[tokio::test]
    async fn token_request_uses_client_credentials_and_user_agent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/access_token"))
            .and(header("User-Agent", USER_AGENT))
            .and(header("Authorization", "Basic Y2xpZW50OmFwcC1zZWNyZXQ="))
            .and(body_string("grant_type=client_credentials"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok123",
                "token_type": "bearer",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        let client =
            RedditClient::with_bases("client", "app-secret", None, &server.uri(), &server.uri());
        let token = client.access_token().await.unwrap();
        assert_eq!(token, "tok123");
    }

    #[tokio::test]
    async fn a_token_that_may_not_comment_is_a_warning() {
        for (scope, missing) in [
            ("read identity", true),
            ("read submit identity", false),
            ("*", false),
        ] {
            let server = MockServer::start().await;
            Mock::given(path("/api/v1/access_token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "tok", "expires_in": 3600, "scope": scope
                })))
                .mount(&server)
                .await;
            let refresh = Some("refresh".to_string());
            let client =
                RedditClient::with_bases("client", "s", refresh, &server.uri(), &server.uri());
            assert_eq!(client.permission_warning(), None, "nothing known yet");
            client.access_token().await.unwrap();
            let warning = client.permission_warning();
            assert_eq!(warning.is_some_and(|w| w.contains("`submit`")), missing);
        }
    }

    #[tokio::test]
    async fn token_request_uses_refresh_token_grant() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/access_token"))
            .and(body_string(
                "grant_type=refresh_token&refresh_token=refresh-abc",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "user-tok",
                "token_type": "bearer",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        let client = RedditClient::with_bases(
            "client",
            "secret",
            Some("refresh-abc".into()),
            &server.uri(),
            &server.uri(),
        );
        let token = client.access_token().await.unwrap();
        assert_eq!(token, "user-tok");
    }

    #[tokio::test]
    async fn subreddit_request_uses_bearer_and_limit() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/api/v1/access_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok123",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/r/rust/hot"))
            .and(query_param("limit", "100"))
            .and(header("Authorization", "Bearer tok123"))
            .and(header("User-Agent", USER_AGENT))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "children": [] }
            })))
            .mount(&server)
            .await;

        let client =
            RedditClient::with_bases("client", "secret", None, &server.uri(), &server.uri());
        let posts = client.subreddit_hot("rust", 100).await.unwrap();
        assert!(posts.is_empty());
    }

    #[tokio::test]
    async fn listing_retries_transient_errors_but_posting_a_comment_does_not() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/access_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok", "expires_in": 3600
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/r/rust/hot"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/r/rust/hot"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "children": [] }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/comment"))
            .respond_with(ResponseTemplate::new(503).set_body_string("x".repeat(5_000)))
            .expect(1)
            .mount(&server)
            .await;

        let client = RedditClient::with_bases(
            "client",
            "secret",
            Some("refresh".into()),
            &server.uri(),
            &server.uri(),
        )
        .with_retry_policy(RetryPolicy {
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(2),
            ..RetryPolicy::default()
        });
        assert!(client.subreddit_hot("rust", 10).await.unwrap().is_empty());
        let err = client
            .post_comment("t3_x", "hi")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("503"), "{err}");
        assert!(err.len() < 1_000, "not truncated: {} chars", err.len());
    }

    /// POLL-11: a token Reddit rejects with 401 before its recorded expiry
    /// is dropped, a fresh one is fetched and the call succeeds.
    #[tokio::test]
    async fn a_rejected_token_is_refreshed_and_the_call_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/access_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "fresh", "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/r/rust/hot"))
            .and(header("Authorization", "Bearer stale"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/r/rust/hot"))
            .and(header("Authorization", "Bearer fresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "children": [] }
            })))
            .mount(&server)
            .await;

        let client = RedditClient::with_bases("c", "s", None, &server.uri(), &server.uri());
        client.store_access_token("stale", 3600);
        assert!(client.subreddit_hot("rust", 10).await.unwrap().is_empty());
        assert_eq!(client.access_token().await.unwrap(), "fresh");
    }

    #[test]
    fn rate_limit_headers_pace_only_when_the_budget_is_spent() {
        assert_eq!(ratelimit_wait_for(Some(50.0), Some(300.0)), None);
        assert_eq!(
            ratelimit_wait_for(Some(0.0), Some(12.0)),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            ratelimit_wait_for(Some(0.0), Some(9_999.0)),
            Some(MAX_RATE_LIMIT_WAIT)
        );
        assert_eq!(ratelimit_wait_for(None, Some(12.0)), None);
    }

    #[test]
    fn token_expiry_is_wall_clock() {
        let client = RedditClient::new("c", "s");
        client.store_access_token("t", 3600);
        let expires_at = client.token.lock().unwrap().as_ref().unwrap().expires_at;
        let expected = chrono::Utc::now().timestamp() + 3600 - 60;
        assert!((expires_at - expected).abs() <= 2);
    }

    #[tokio::test]
    async fn refreshes_expired_token() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/api/v1/access_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "fresh-token",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/r/rust/hot"))
            .and(header("Authorization", "Bearer fresh-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "children": [] }
            })))
            .mount(&server)
            .await;

        let client =
            RedditClient::with_bases("client", "secret", None, &server.uri(), &server.uri());
        client.expired_token_for_test("stale-token");
        let posts = client.subreddit_hot("rust", 100).await.unwrap();
        assert!(posts.is_empty());
    }

    #[tokio::test]
    async fn get_post_comments_parses_nested_tree_and_skips_more() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/api/v1/access_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok123",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/comments/abc123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "data": {
                        "children": [{
                            "kind": "t3",
                            "data": {
                                "id": "abc123",
                                "title": "Post title",
                                "author": "author",
                                "selftext": "body"
                            }
                        }]
                    }
                },
                {
                    "data": {
                        "children": [
                            {
                                "kind": "t1",
                                "data": {
                                    "id": "c1",
                                    "author": "u1",
                                    "body": "top",
                                    "parent_id": "t3_abc123",
                                    "link_id": "t3_abc123",
                                    "created_utc": 1700000000.0,
                                    "depth": 0,
                                    "replies": {
                                        "data": {
                                            "children": [{
                                                "kind": "t1",
                                                "data": {
                                                    "id": "c2",
                                                    "author": "u2",
                                                    "body": "reply",
                                                    "parent_id": "t1_c1",
                                                    "link_id": "t3_abc123",
                                                    "created_utc": 1700000001.0,
                                                    "depth": 1,
                                                    "replies": ""
                                                }
                                            }]
                                        }
                                    }
                                }
                            },
                            {
                                "kind": "more",
                                "data": { "count": 5 }
                            }
                        ]
                    }
                }
            ])))
            .mount(&server)
            .await;

        let client = RedditClient::with_bases(
            "client",
            "secret",
            Some("refresh".into()),
            &server.uri(),
            &server.uri(),
        );
        let (post, comments) = client
            .get_post_comments("abc123", "new", 200, 3)
            .await
            .unwrap();
        assert_eq!(post.id, "abc123");
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].id, "c2");
        assert_eq!(comments[1].id, "c1");
    }

    #[tokio::test]
    async fn post_comment_sends_form_body_and_parses_response() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/api/v1/access_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok123",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/api/comment"))
            .and(body_string("thing_id=t1_parent&text=hello&api_type=json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "json": {
                    "errors": [],
                    "data": {
                        "things": [{
                            "data": { "id": "newcomment" }
                        }]
                    }
                }
            })))
            .mount(&server)
            .await;

        let client = RedditClient::with_bases(
            "client",
            "secret",
            Some("refresh".into()),
            &server.uri(),
            &server.uri(),
        );
        let id = client.post_comment("t1_parent", "hello").await.unwrap();
        assert_eq!(id, "t1_newcomment");
    }

    #[tokio::test]
    async fn post_comment_without_user_token_fails() {
        let client = RedditClient::new("client", "secret");
        let err = client.post_comment("t3_abc", "hello").await.unwrap_err();
        assert!(err.to_string().contains("OAuth authorization"));
    }
}
