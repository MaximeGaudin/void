use std::sync::Arc;

use async_trait::async_trait;
use reqwest::{redirect, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use url::Url;
use void_core::connector::{Connector, ForwardOptions};
use void_core::db::Database;
use void_core::http;
use void_core::models::{ConnectorType, HealthStatus, MessageContent};

use crate::config::{validate_server, validate_topic, Priority};

/// ntfy's default message limit. A server turns a longer message into an
/// attached file, which is no longer a readable notification.
const MAX_MESSAGE_BYTES: usize = 4096;

/// Longest server error text repeated to the user, in characters.
const MAX_ERROR_CHARS: usize = 300;

const MAY_HAVE_BEEN_SENT: &str = "the notification may have been sent: check before sending again";

/// A notification to publish.
#[derive(Debug, Clone, Copy, Default)]
pub struct Notification<'a> {
    pub message: &'a str,
    pub title: Option<&'a str>,
    /// `None`: the connection's `default_priority`.
    pub priority: Option<Priority>,
    pub tags: &'a [String],
    /// Address opened by a tap on the notification.
    pub click: Option<&'a str>,
    /// Delivery time (Unix seconds); `None` delivers now.
    pub deliver_at: Option<i64>,
}

pub struct NtfyConnector {
    connection_id: String,
    server: Url,
    topic: String,
    token: Option<String>,
    default_priority: Priority,
    client: reqwest::Client,
}

#[derive(Deserialize)]
struct Published {
    id: String,
}

/// Error body of ntfy: `{"code":40301,"http":403,"error":"forbidden"}`.
#[derive(Deserialize)]
struct ApiError {
    error: String,
}

impl NtfyConnector {
    /// Checks the settings; no network call.
    pub fn new(
        connection_id: &str,
        server: &str,
        allow_http: bool,
        topic: &str,
        token: Option<&str>,
        default_priority: Priority,
    ) -> anyhow::Result<Self> {
        let token = token.map(str::trim).filter(|t| !t.is_empty());
        if token.is_some_and(|t| !t.bytes().all(|b| b.is_ascii_graphic())) {
            anyhow::bail!("invalid ntfy token: it holds a space or a special character");
        }
        Ok(Self {
            connection_id: connection_id.to_string(),
            server: validate_server(server, allow_http)?,
            topic: validate_topic(topic)?.to_string(),
            token: token.map(String::from),
            default_priority,
            // A redirect could take the topic and the token to another host.
            client: http::client_builder()
                .redirect(redirect::Policy::none())
                .build()?,
        })
    }

    /// The connection's own topic.
    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// Publish to `topic` and return the notification's id. Sent once: a lost
    /// answer does not say whether the server delivered it.
    pub async fn publish(&self, topic: &str, n: &Notification<'_>) -> anyhow::Result<String> {
        validate_topic(topic)?;
        if n.message.len() > MAX_MESSAGE_BYTES {
            anyhow::bail!(
                "the message is {} bytes long: an ntfy notification holds at most {MAX_MESSAGE_BYTES}",
                n.message.len()
            );
        }
        let mut body = json!({
            "topic": topic,
            "message": n.message,
            "priority": n.priority.unwrap_or(self.default_priority) as u8,
        });
        if let Some(title) = n.title {
            body["title"] = json!(title);
        }
        if !n.tags.is_empty() {
            body["tags"] = json!(n.tags);
        }
        if let Some(click) = n.click {
            // A relative address does nothing when tapped.
            Url::parse(click).map_err(|e| anyhow::anyhow!("invalid --click address: {e}"))?;
            body["click"] = json!(click);
        }
        if let Some(at) = n.deliver_at {
            body["delay"] = json!(at.to_string());
        }

        let request = self.client.post(self.server.clone()).json(&body);
        let resp = match self.authorized(request).send().await {
            Ok(resp) => resp,
            Err(e) => {
                let ambiguous = !e.is_connect() && !e.is_builder();
                let mut text = self.transport_error(e, topic);
                if ambiguous {
                    text = format!("{text}; {MAY_HAVE_BEEN_SENT}");
                }
                anyhow::bail!(text);
            }
        };
        let status = resp.status();
        if !status.is_success() {
            let mut text = self.status_error(resp, topic).await;
            // A gateway error or a failure half-way through publishing.
            if status.is_server_error() {
                text = format!("{text}; {MAY_HAVE_BEEN_SENT}");
            }
            anyhow::bail!(text);
        }
        match resp.json::<Published>().await {
            Ok(published) => Ok(published.id),
            Err(_) => {
                anyhow::bail!("the ntfy server gave an unexpected answer; {MAY_HAVE_BEEN_SENT}")
            }
        }
    }

    fn authorized(&self, request: RequestBuilder) -> RequestBuilder {
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    async fn get(&self, path: &str) -> anyhow::Result<Response> {
        let mut url = self.server.clone();
        url.set_path(path);
        self.authorized(self.client.get(url))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!(self.transport_error(e, &self.topic)))
    }

    /// Check the server, then the token, without publishing. A valid token
    /// may still lack write access to the topic: only publishing tells.
    async fn check(&self) -> anyhow::Result<&'static str> {
        let resp = self.get("/v1/health").await?;
        if !resp.status().is_success() {
            anyhow::bail!(self.status_error(resp, &self.topic).await);
        }
        let health: Value = resp.json().await.unwrap_or_default();
        match health["healthy"].as_bool() {
            Some(true) => {}
            Some(false) => anyhow::bail!("the ntfy server reports that it is unhealthy"),
            None => anyhow::bail!("this address does not answer like an ntfy server"),
        }
        if self.token.is_none() {
            return Ok("server reachable, no token");
        }
        let resp = self.get("/v1/account").await?;
        if !resp.status().is_success() {
            anyhow::bail!(self.status_error(resp, &self.topic).await);
        }
        let account: Value = resp.json().await.unwrap_or_default();
        // `*` is the anonymous user: a server without accounts ignores tokens.
        Ok(match account["username"].as_str() {
            None | Some("*") => "server reachable, token not checked (the server ignored it)",
            Some(_) => "server reachable, token valid",
        })
    }

    fn transport_error(&self, e: reqwest::Error, topic: &str) -> String {
        let what = if e.is_timeout() {
            "the ntfy server did not answer in time"
        } else if e.is_connect() {
            "cannot connect to the ntfy server"
        } else {
            "the connection to the ntfy server failed"
        };
        let cause = anyhow::Error::from(e.without_url());
        self.redact(format!("{what} ({cause:#})"), topic)
    }

    async fn status_error(&self, resp: Response, topic: &str) -> String {
        let status = resp.status();
        if status.is_redirection() {
            return format!(
                "the ntfy server answered with a redirect (HTTP {}), which void does not follow: \
                 set `server` to its final address",
                status.as_u16()
            );
        }
        let retry_after = http::retry_after(&resp);
        let reason = match resp.json::<ApiError>().await {
            Ok(e) => http::truncate_chars(&e.error, MAX_ERROR_CHARS),
            Err(_) => status.canonical_reason().unwrap_or("error").to_string(),
        };
        let mut text = format!("ntfy error: {reason} (HTTP {})", status.as_u16());
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                text.push_str(": check the token and its access to the topic")
            }
            StatusCode::TOO_MANY_REQUESTS => match retry_after {
                Some(wait) => text.push_str(&format!(": try again in {}s", wait.as_secs())),
                None => text.push_str(": try again later"),
            },
            _ => {}
        }
        self.redact(text, topic)
    }

    /// Hide the topics and the token wherever a server or a library repeats
    /// them. Short topics are left alone: they protect nothing, and replacing
    /// a common word would garble the text.
    fn redact(&self, text: String, topic: &str) -> String {
        [Some(topic), Some(&self.topic), self.token.as_deref()]
            .into_iter()
            .flatten()
            .filter(|secret| secret.len() >= 8)
            .fold(text, |text, secret| text.replace(secret, "***"))
    }
}

#[async_trait]
impl Connector for NtfyConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(crate::CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.connection_id
    }

    /// ntfy knows no person, and no notification is stored.
    fn own_identity(&self) -> Option<void_core::models::Identity> {
        Some(void_core::models::Identity::default())
    }

    /// Nothing to log in to: check the settings, so that a new token is
    /// refused before it is saved.
    async fn authenticate(&mut self) -> anyhow::Result<()> {
        self.check().await.map(drop)
    }

    /// Send only: wait until the daemon stops.
    async fn start_sync(&self, _: Arc<Database>, cancel: CancellationToken) -> anyhow::Result<()> {
        cancel.cancelled().await;
        Ok(())
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        let (ok, message) = match self.check().await {
            Ok(message) => (true, message.to_string()),
            Err(e) => (false, e.to_string()),
        };
        Ok(HealthStatus {
            connection_id: self.connection_id.clone(),
            connector_type: self.connector_type(),
            ok,
            message,
            last_sync: None,
            message_count: None,
            warning: None,
        })
    }

    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        let MessageContent::Text { body, subject, .. } = content else {
            anyhow::bail!("ntfy sends text only");
        };
        let notification = Notification {
            message: &body,
            title: subject.as_deref(),
            ..Default::default()
        };
        self.publish(to, &notification).await
    }

    async fn reply(&self, _: &str, _: MessageContent, _: bool) -> anyhow::Result<String> {
        anyhow::bail!("ntfy only sends notifications: use `void send --via ntfy`, not `void reply`")
    }

    async fn forward(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: ForwardOptions<'_>,
    ) -> anyhow::Result<String> {
        anyhow::bail!(
            "ntfy only sends notifications: use `void send --via ntfy`, not `void forward`"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TOPIC: &str = "secret-topic-1234";
    const TOKEN: &str = "tk_secrettoken1234";

    fn connector(server: &str, token: Option<&str>) -> NtfyConnector {
        NtfyConnector::new("alerts", server, false, TOPIC, token, Priority::Low).unwrap()
    }

    fn text(message: &str) -> Notification<'_> {
        Notification {
            message,
            ..Default::default()
        }
    }

    async fn answering(template: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(template)
            .expect(1) // never retried
            .mount(&server)
            .await;
        server
    }

    /// The error of one publish, checked not to hold the topic or the token.
    async fn publish_error(template: ResponseTemplate) -> String {
        let server = answering(template).await;
        let err = connector(&server.uri(), Some(TOKEN))
            .publish(TOPIC, &text("hi"))
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(!err.contains(TOPIC) && !err.contains(TOKEN), "{err}");
        err
    }

    #[tokio::test]
    async fn publishes_every_field_as_json() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("authorization", format!("Bearer {TOKEN}")))
            .and(body_json(json!({
                "topic": "other",
                "message": "Serveur arrêté",
                "title": "Événement",
                "priority": 5,
                "tags": ["rotating_light", "db"],
                "click": "https://example.com/incident/1",
                "delay": "1900000000",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "n1"})))
            .expect(1)
            .mount(&server)
            .await;
        let id = connector(&server.uri(), Some(TOKEN))
            .publish(
                "other",
                &Notification {
                    message: "Serveur arrêté",
                    title: Some("Événement"),
                    priority: Some(Priority::Urgent),
                    tags: &["rotating_light".into(), "db".into()],
                    click: Some("https://example.com/incident/1"),
                    deliver_at: Some(1_900_000_000),
                },
            )
            .await
            .unwrap();
        assert_eq!(id, "n1");
    }

    #[tokio::test]
    async fn plain_message_uses_the_default_priority_and_no_authorization() {
        let server = MockServer::start().await;
        Mock::given(body_json(
            json!({"topic": TOPIC, "message": "hi", "priority": 2}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "n2"})))
        .mount(&server)
        .await;
        let id = connector(&server.uri(), None)
            .send_message(TOPIC, MessageContent::from_text("hi"))
            .await
            .unwrap();
        assert_eq!(id, "n2");
        let requests = server.received_requests().await.unwrap();
        assert!(!requests[0].headers.contains_key("authorization"));
    }

    #[tokio::test]
    async fn refusals_carry_the_server_reason() {
        let refusal = |status: u16, error: &str| {
            ResponseTemplate::new(status)
                .set_body_json(json!({"code": status, "http": status, "error": error}))
        };
        let err = publish_error(refusal(403, &format!("forbidden {TOPIC} {TOKEN}"))).await;
        assert!(err.contains("forbidden") && err.contains("403"), "{err}");
        assert!(err.contains("token"), "{err}");

        let limited = refusal(429, "limit reached").insert_header("Retry-After", "7");
        let err = publish_error(limited).await;
        assert!(err.contains("limit reached") && err.contains("7s"), "{err}");

        let err = publish_error(refusal(413, "JSON body too large")).await;
        assert!(err.contains("JSON body too large"), "{err}");
        assert!(!err.contains("may have been sent"), "{err}");
    }

    #[tokio::test]
    async fn unclear_outcomes_say_it_may_have_been_sent() {
        let server_error = ResponseTemplate::new(502).set_body_string("<html>bad gateway</html>");
        let not_ntfy = ResponseTemplate::new(200).set_body_string("welcome");
        for template in [server_error, not_ntfy] {
            let err = publish_error(template).await;
            assert!(err.contains("may have been sent"), "{err}");
        }
    }

    #[tokio::test]
    async fn lost_answer_is_not_retried_and_says_so() {
        let slow = ResponseTemplate::new(200).set_delay(Duration::from_secs(30));
        let server = answering(slow).await;
        let mut ntfy = connector(&server.uri(), Some(TOKEN));
        ntfy.client = http::client_builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let err = ntfy.publish(TOPIC, &text("hi")).await.unwrap_err();
        assert!(err.to_string().contains("may have been sent"), "{err}");
    }

    #[tokio::test]
    async fn refused_connection_was_not_sent() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = connector(&format!("http://127.0.0.1:{port}"), None)
            .publish(TOPIC, &text("hi"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot connect"), "{err}");
        assert!(!err.contains("may have been sent"), "{err}");
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let other = MockServer::start().await;
        let err = publish_error(
            ResponseTemplate::new(307).insert_header("Location", other.uri().as_str()),
        )
        .await;
        assert!(err.contains("redirect"), "{err}");
        assert!(other.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn bad_input_never_reaches_the_server() {
        let server = MockServer::start().await;
        let ntfy = connector(&server.uri(), None);
        let long = "é".repeat(MAX_MESSAGE_BYTES / 2 + 1);
        assert!(ntfy.publish(TOPIC, &text(&long)).await.is_err());
        assert!(ntfy.publish("a,b", &text("hi")).await.is_err());
        let bad_click = Notification {
            click: Some("incident/1"),
            ..text("hi")
        };
        assert!(ntfy.publish(TOPIC, &bad_click).await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    async fn health(account: Option<ResponseTemplate>, token: Option<&str>) -> (bool, String) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"healthy": true})))
            .mount(&server)
            .await;
        if let Some(account) = account {
            Mock::given(method("GET"))
                .and(path("/v1/account"))
                .and(header("authorization", format!("Bearer {TOKEN}")))
                .respond_with(account)
                .mount(&server)
                .await;
        }
        let status = connector(&server.uri(), token)
            .health_check()
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method == "GET"), "published");
        assert!(!status.message.contains(TOPIC), "{}", status.message);
        (status.ok, status.message)
    }

    #[tokio::test]
    async fn health_check_covers_server_and_token_without_publishing() {
        assert!(health(None, None).await.0);

        let user = ResponseTemplate::new(200).set_body_json(json!({"username": "phil"}));
        let (ok, message) = health(Some(user), Some(TOKEN)).await;
        assert!(ok && message.contains("token valid"), "{message}");

        let anonymous = ResponseTemplate::new(200).set_body_json(json!({"username": "*"}));
        let (ok, message) = health(Some(anonymous), Some(TOKEN)).await;
        assert!(ok && message.contains("not checked"), "{message}");

        let refused = ResponseTemplate::new(401)
            .set_body_json(json!({"code": 40101, "http": 401, "error": "unauthorized"}));
        let (ok, message) = health(Some(refused), Some(TOKEN)).await;
        assert!(!ok && message.contains("unauthorized"), "{message}");
    }

    #[tokio::test]
    async fn health_check_fails_when_the_server_is_not_ntfy() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
            .mount(&server)
            .await;
        let status = connector(&server.uri(), None).health_check().await.unwrap();
        assert!(!status.ok);
    }

    #[tokio::test]
    async fn sync_waits_for_the_daemon_to_stop() {
        let ntfy = connector("https://ntfy.sh", None);
        let db = Arc::new(Database::open_in_memory().unwrap());
        let cancel = CancellationToken::new();
        let sync = ntfy.start_sync(db, cancel.clone());
        tokio::pin!(sync);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut sync)
            .await
            .is_err());
        cancel.cancel();
        sync.await.unwrap();
    }

    #[tokio::test]
    async fn reply_and_forward_point_to_send() {
        let ntfy = connector("https://ntfy.sh", None);
        let reply = ntfy.reply("m", MessageContent::from_text("hi"), false);
        assert!(reply.await.unwrap_err().to_string().contains("void send"));
        let forward = ntfy.forward("m", "c", "t", ForwardOptions::default());
        assert!(forward.await.unwrap_err().to_string().contains("void send"));
    }
}
