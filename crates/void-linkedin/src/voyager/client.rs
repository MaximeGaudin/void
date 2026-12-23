use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header::SET_COOKIE;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use super::contract::{self, Issue, Page, PageSpec, Severity};
use super::limiter::{Limiter, Limits, Use};
use super::report::{sidecar, ApiReport, Recorder};
use super::session::Session;
use super::types::{Collection, Conversation, Me, Message, Sent};
use crate::error::LinkedInError;

pub const BASE_URL: &str = "https://www.linkedin.com";

const SEND_MESSAGE: &str =
    "/voyager/api/voyagerMessagingDashMessengerMessages?action=createMessage";
const MESSAGING_GRAPHQL: &str = "/voyager/api/voyagerMessagingGraphQL/graphql";

// Ids of the queries built into LinkedIn's own web client; they change when
// LinkedIn changes the query. Same values as `linkedingo/constants.go`.
const QUERY_CONVERSATIONS: &str = "messengerConversations.9501074288a12f3ae9e3c7ea243bccbf";
const QUERY_MESSAGES_BEFORE: &str = "messengerMessages.d8ea76885a52fd5dc5c317078ab7c977";
const QUERY_MESSAGES_PREVIOUS: &str = "messengerMessages.34c9888be71c8010fecfb575cb38308f";

/// Responses without data in a row that are no longer put down to a limit.
const NO_DATA_STRIKES: u32 = 3;

const CONVERSATIONS_PER_PAGE: u32 = 20;
const MESSAGES_PER_PAGE: u32 = 20;

/// Whom a message is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recipient<'a> {
    /// An existing conversation, by [`Conversation::id`].
    Conversation(&'a str),
    /// A member, by [`super::Participant::id`].
    Member(&'a str),
}

/// Client for LinkedIn messaging.
pub struct VoyagerClient {
    http: reqwest::Client,
    base_url: String,
    cookies_file: Option<PathBuf>,
    state: Mutex<State>,
}

struct State {
    session: Session,
    limiter: Limiter,
    recorder: Recorder,
}

impl VoyagerClient {
    pub fn from_file(cookies_file: &Path) -> Result<Self, LinkedInError> {
        let session = Session::load(cookies_file)?;
        Self::new(BASE_URL, session, Limits::default(), Some(cookies_file))
    }

    /// Try cookies the user just copied and, once LinkedIn accepts them,
    /// write them to `cookies_file`. Returns the member's name. A refused
    /// session leaves the file as it was.
    pub async fn sign_in(session: Session, cookies_file: &Path) -> Result<String, LinkedInError> {
        Self::sign_in_at(BASE_URL, session, Limits::default(), cookies_file).await
    }

    async fn sign_in_at(
        base_url: &str,
        session: Session,
        limits: Limits,
        cookies_file: &Path,
    ) -> Result<String, LinkedInError> {
        let mut client = Self::new(base_url, session, limits, Some(cookies_file))?;
        // Renewed cookies must not be saved over a session still in use.
        client.cookies_file = None;
        client.state.get_mut().limiter.new_session();
        let me = client.me().await?;
        let state = client.state.into_inner();
        // With the member id `me` just set.
        state.session.save(cookies_file).map_err(|e| {
            LinkedInError::Connection(format!("cannot write {}: {e}", cookies_file.display()))
        })?;
        Ok(me.name())
    }

    pub(crate) fn new(
        base_url: &str,
        session: Session,
        limits: Limits,
        cookies_file: Option<&Path>,
    ) -> Result<Self, LinkedInError> {
        let http = reqwest::Client::builder()
            // A redirect means "log in again"; following it would hide that.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| LinkedInError::Connection(e.to_string()))?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            cookies_file: cookies_file.map(Path::to_path_buf),
            state: Mutex::new(State {
                session,
                limiter: Limiter::new(limits, cookies_file),
                recorder: Recorder::new(cookies_file),
            }),
        })
    }

    /// Whether a request could be made now. Makes none itself.
    pub async fn check_limits(&self) -> Result<(), LinkedInError> {
        let now = chrono::Utc::now().timestamp_millis();
        self.state.lock().await.limiter.check(now, Use::Read)
    }

    /// What the checks of LinkedIn's responses found so far.
    pub async fn api_report(&self) -> ApiReport {
        self.state.lock().await.recorder.report.clone()
    }

    /// Save the shape of every response, without its content, in `dir`: the
    /// fixtures of `tests/fixtures/voyager`.
    pub async fn capture_shapes(&self, dir: &Path) {
        self.state.lock().await.recorder.capture_dir = Some(dir.to_path_buf());
    }

    /// The logged-in member.
    pub async fn me(&self) -> Result<Me, LinkedInError> {
        self.me_locked(&mut *self.state.lock().await).await
    }

    async fn me_locked(&self, state: &mut State) -> Result<Me, LinkedInError> {
        let root = self.get(state, "me", "/voyager/api/me", None).await?;
        let (me, issues) = contract::read_object::<Me>(root.clone(), contract::ME);
        state.recorder.record("me", &issues, true, Some(&root));
        let me = me.ok_or_else(|| state.changed(&issues))?;
        if state.session.member_id.as_deref() != Some(me.id()) {
            state.session.member_id = Some(me.id().to_string());
            self.save_session(&state.session);
        }
        Ok(me)
    }

    /// Send a text the user wrote. Returns the id of the message.
    ///
    /// Never retried: a message whose sending is uncertain
    /// ([`LinkedInError::Unconfirmed`]) must not reach its recipient twice.
    pub async fn send_text(
        &self,
        recipient: Recipient<'_>,
        text: &str,
    ) -> Result<String, LinkedInError> {
        let mut state = self.state.lock().await;
        let own_id = match state.session.member_id.clone() {
            Some(id) => id,
            None => self.me_locked(&mut state).await?.id().to_string(),
        };
        let mailbox = format!("urn:li:fsd_profile:{own_id}");
        let token = uuid::Uuid::new_v4().to_string();
        let mut payload = serde_json::json!({
            "message": {"body": {"text": text}, "originToken": token},
            "mailboxUrn": mailbox,
            "trackingId": uuid::Uuid::new_v4().simple().to_string()[..16],
            "dedupeByClientGeneratedToken": false,
        });
        match recipient {
            Recipient::Conversation(id) => {
                payload["message"]["conversationUrn"] =
                    format!("urn:li:msg_conversation:({mailbox},{id})").into();
                if self.pending().contains(id) {
                    payload["conversationState"] = "ACCEPTED".into();
                }
            }
            Recipient::Member(id) => {
                payload["hostRecipientUrns"] =
                    serde_json::json!([format!("urn:li:fsd_profile:{id}")]);
            }
        }
        let request = self
            .http
            .post(format!("{}{SEND_MESSAGE}", self.base_url))
            .header("content-type", "text/plain;charset=UTF-8")
            .body(payload.to_string());
        let response = self
            .exchange(&mut state, Use::Send, request)
            .await
            .map_err(|e| match e {
                Failure::Before(e) => e,
                Failure::During(e) => LinkedInError::Unconfirmed(e),
            })?;
        let status = response.status().as_u16();
        match status {
            200..=299 => {}
            500.. if status != 999 => {
                return Err(LinkedInError::Unconfirmed(format!("HTTP {status}")))
            }
            // Unlike for a read, 403 is about this recipient.
            400 | 402..=428 | 430..=499 => {
                let code = response.bytes().await.ok().and_then(|b| error_code(&b));
                let code = code.map(|c| format!(", {c}")).unwrap_or_default();
                return Err(LinkedInError::Rejected(format!("HTTP {status}{code}")));
            }
            _ => return Err(state.refusal(status)),
        }
        // From here on the message is sent, whatever the response holds.
        let root = response
            .bytes()
            .await
            .ok()
            .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
            .unwrap_or_default();
        state.recorder.capture("sent", &root);
        let (sent, mut issues) = contract::read_object::<Sent>(root, contract::SENT);
        for issue in &mut issues {
            issue.severity = Severity::Notice;
        }
        state.recorder.record("sent", &issues, true, None);
        Ok(sent.map_or(token, |sent| sent.value.id().to_string()))
    }

    /// Conversations that are message requests, as last seen by a read.
    fn pending(&self) -> BTreeSet<String> {
        self.pending_file()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|json| serde_json::from_slice(&json).ok())
            .unwrap_or_default()
    }

    fn pending_file(&self) -> Option<PathBuf> {
        Some(sidecar(self.cookies_file.as_ref()?, "pending.json"))
    }

    fn remember_pending(&self, conversations: &[Conversation]) {
        let Some(file) = self.pending_file() else {
            return;
        };
        let before = self.pending();
        let mut pending = before.clone();
        for conversation in conversations {
            if conversation.state.as_deref() == Some("PENDING") {
                pending.insert(conversation.id().to_string());
            } else {
                pending.remove(conversation.id());
            }
        }
        if pending == before {
            return;
        }
        let written = serde_json::to_vec(&pending)
            .map_err(std::io::Error::from)
            .and_then(|json| std::fs::write(file, json));
        if let Err(e) = written {
            warn!(error = %e, "cannot save the LinkedIn message requests");
        }
    }

    fn save_session(&self, session: &Session) {
        if let Some(file) = &self.cookies_file {
            if let Err(e) = session.save_renewed(file) {
                warn!(error = %e, "cannot save the cookies LinkedIn renewed");
            }
        }
    }

    /// One page of the primary inbox, most recently active first.
    pub async fn conversations(
        &self,
        own_id: &str,
        cursor: Option<&str>,
    ) -> Result<Collection<Conversation>, LinkedInError> {
        let mut variables = format!(
            "mailboxUrn:{},count:{CONVERSATIONS_PER_PAGE},query:(predicateUnions:List(\
             (conversationCategoryPredicate:(category:PRIMARY_INBOX))))",
            encode(&format!("urn:li:fsd_profile:{own_id}")),
        );
        if let Some(cursor) = cursor {
            variables.push_str(&format!(",nextCursor:{}", encode(cursor)));
        }
        let page = self
            .page(QUERY_CONVERSATIONS, &variables, &contract::CONVERSATIONS)
            .await?;
        self.remember_pending(&page.elements);
        Ok(page)
    }

    /// The last messages delivered before `before_ms`.
    pub async fn messages_before(
        &self,
        conversation_urn: &str,
        before_ms: i64,
    ) -> Result<Collection<Message>, LinkedInError> {
        let variables = format!(
            "deliveredAt:{before_ms},conversationUrn:{},countBefore:{MESSAGES_PER_PAGE},countAfter:0",
            encode(conversation_urn),
        );
        self.page(
            QUERY_MESSAGES_BEFORE,
            &variables,
            &contract::MESSAGES_BEFORE,
        )
        .await
    }

    /// The page of messages before the one that returned `prev_cursor`.
    pub async fn messages_previous(
        &self,
        conversation_urn: &str,
        prev_cursor: &str,
    ) -> Result<Collection<Message>, LinkedInError> {
        let variables = format!(
            "conversationUrn:{},count:{MESSAGES_PER_PAGE},prevCursor:{}",
            encode(conversation_urn),
            encode(prev_cursor),
        );
        self.page(
            QUERY_MESSAGES_PREVIOUS,
            &variables,
            &contract::MESSAGES_PREVIOUS,
        )
        .await
    }

    async fn page<T: DeserializeOwned>(
        &self,
        query_id: &str,
        variables: &str,
        spec: &PageSpec,
    ) -> Result<Collection<T>, LinkedInError> {
        let path = format!("{MESSAGING_GRAPHQL}?queryId={query_id}&variables=({variables})");
        let mut state = self.state.lock().await;
        let root = self
            .get(&mut state, spec.name, &path, Some("application/graphql"))
            .await?;
        match contract::read_page(root.clone(), spec) {
            Page::Read(page, issues) => {
                let conclusive = !page.elements.is_empty();
                state
                    .recorder
                    .record(spec.name, &issues, conclusive, Some(&root));
                if page.elements.is_empty() && page.skipped > 0 {
                    return Err(state.changed(&issues));
                }
                state.limiter.succeeded();
                Ok(page)
            }
            // Over its per-minute limit, LinkedIn answers 200 without data.
            Page::NoData => {
                if state.limiter.limited() >= NO_DATA_STRIKES {
                    let problem = "empty several times in a row, its query may be retired";
                    let issue = Issue::new(Severity::Breaking, "data", problem);
                    state
                        .recorder
                        .record(spec.name, &[issue], false, Some(&root));
                }
                Err(LinkedInError::Throttled)
            }
            Page::Changed(issues) => {
                state.recorder.record(spec.name, &issues, true, Some(&root));
                Err(state.changed(&issues))
            }
        }
    }

    /// `state` stays locked by the caller: one request at a time, like one
    /// browser tab, and cookies renewed by a response serve the next request.
    async fn get(
        &self,
        state: &mut State,
        name: &str,
        path: &str,
        accept: Option<&str>,
    ) -> Result<Value, LinkedInError> {
        let mut request = self.http.get(format!("{}{path}", self.base_url));
        if let Some(accept) = accept {
            request = request.header("accept", accept);
        }
        let response = self
            .exchange(state, Use::Read, request)
            .await
            .map_err(|e| match e {
                Failure::Before(e) => e,
                Failure::During(e) => LinkedInError::Connection(e),
            })?;
        let status = response.status().as_u16();
        let endpoint = path.split('?').next().unwrap_or(path);
        match status {
            200..=299 => {}
            300..=399 | 401 | 403 | 429 | 999 => return Err(state.refusal(status)),
            // How a query id or an address that no longer exists is answered.
            400 | 404 | 405 | 410 => {
                let problem = format!("HTTP {status}: retired query or address");
                let issues = [Issue::new(Severity::Breaking, "request", problem)];
                state.recorder.record(name, &issues, true, None);
                return Err(state.changed(&issues));
            }
            _ => {
                return Err(LinkedInError::Connection(format!(
                    "HTTP {status} from {endpoint}"
                )))
            }
        }
        let body = response
            .bytes()
            .await
            .map_err(|e| LinkedInError::Connection(e.without_url().to_string()))?;
        let Ok(root) = serde_json::from_slice(&body) else {
            let issues = [Issue::new(Severity::Breaking, "response", "is not JSON")];
            state.recorder.record(name, &issues, true, None);
            return Err(state.changed(&issues));
        };
        state.recorder.capture(name, &root);
        Ok(root)
    }
}

impl VoyagerClient {
    /// Make a request with the session, within the limits, and keep the
    /// cookies of its response.
    async fn exchange(
        &self,
        state: &mut State,
        usage: Use,
        mut request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, Failure> {
        let State {
            session, limiter, ..
        } = state;
        limiter.acquire(usage).await.map_err(Failure::Before)?;
        request = request
            .header("cookie", session.cookie_header())
            .header("csrf-token", session.csrf_token())
            .header("referer", format!("{BASE_URL}/messaging/"))
            .header("x-restli-protocol-version", "2.0.0");
        for (name, value) in session.headers() {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(|e| {
            let never_sent = e.is_connect() || e.is_builder();
            let e = e.without_url().to_string();
            if never_sent {
                Failure::Before(LinkedInError::Connection(e))
            } else {
                Failure::During(e)
            }
        })?;
        let status = response.status().as_u16();
        debug!(endpoint = response.url().path(), status, "LinkedIn request");
        let set_cookies = response.headers().get_all(SET_COOKIE).iter();
        match session.apply_set_cookies(set_cookies.filter_map(|v| v.to_str().ok())) {
            Ok(true) => self.save_session(session),
            Ok(false) => {}
            Err(e) => {
                limiter.refused();
                return Err(Failure::Before(e));
            }
        }
        Ok(response)
    }
}

/// The error constant of a refusal, never its free text.
fn error_code(body: &[u8]) -> Option<String> {
    let root: Value = serde_json::from_slice(body).ok()?;
    let code = [&root["code"], &root["data"]["code"]]
        .into_iter()
        .find_map(Value::as_str)?;
    let constant = code.len() <= 80 && code.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_');
    constant.then(|| code.to_string())
}

/// Why a request got no response.
enum Failure {
    /// It never reached LinkedIn, or LinkedIn ended the session.
    Before(LinkedInError),
    /// LinkedIn may have received it.
    During(String),
}

impl State {
    /// LinkedIn refused the session or limits requests.
    fn refusal(&mut self, status: u16) -> LinkedInError {
        if matches!(status, 429 | 999) {
            self.limiter.limited();
            return LinkedInError::Throttled;
        }
        self.limiter.refused();
        LinkedInError::Auth(format!(
            "LinkedIn refused the session (HTTP {status}): log in to linkedin.com, \
             check for a security notice, then run `void setup` > Re-authenticate \
             a connection"
        ))
    }

    /// Asking again would not help and would be noticed: pause.
    fn changed(&mut self, issues: &[Issue]) -> LinkedInError {
        self.limiter.limited();
        let breaking = issues.iter().find(|i| i.severity == Severity::Breaking);
        LinkedInError::ApiChanged(breaking.map_or_else(
            || "unknown response".to_string(),
            |i| format!("{} {}", i.path, i.problem),
        ))
    }
}

fn encode(value: &str) -> String {
    urlencoding::encode(value).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> VoyagerClient {
        let session = Session::parse("li_at=a; JSESSIONID=\"ajax:1\"")
            .ok()
            .unwrap();
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            ..Limits::default()
        };
        VoyagerClient::new(&server.uri(), session, limits, None).unwrap()
    }

    async fn respond(status: u16, body: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            // Whatever went wrong, the client must not insist.
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn conversations_send_the_session_and_the_query() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(MESSAGING_GRAPHQL))
            .and(header("cookie", "JSESSIONID=\"ajax:1\"; li_at=a"))
            .and(header("csrf-token", "ajax:1"))
            .and(header("accept", "application/graphql"))
            .and(query_param("queryId", QUERY_CONVERSATIONS))
            .and(query_param(
                "variables",
                "(mailboxUrn:urn:li:fsd_profile:ME,count:20,query:(predicateUnions:List(\
                 (conversationCategoryPredicate:(category:PRIMARY_INBOX)))),nextCursor:a=b)",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {"messengerConversationsByCategoryQuery": {
                    "metadata": {"nextCursor": "c2"},
                    "elements": [{"entityUrn": "urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-c)",
                                  "lastActivityAt": 1_750_000_000_000_i64}]}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let page = client(&server)
            .conversations("ME", Some("a=b"))
            .await
            .unwrap();
        assert_eq!(page.elements[0].id(), "2-c");
        assert_eq!(page.metadata.next_cursor.as_deref(), Some("c2"));
    }

    #[tokio::test]
    async fn a_refused_session_is_not_used_again() {
        for status in [302, 401, 403] {
            let server = respond(status, serde_json::json!({})).await;
            let c = client(&server);
            for _ in 0..2 {
                assert!(matches!(c.me().await, Err(LinkedInError::Auth(_))));
            }
        }
    }

    #[tokio::test]
    async fn a_limited_request_pauses_the_client() {
        for (status, body) in [
            (429, serde_json::json!({})),
            (999, serde_json::json!({})),
            (200, serde_json::json!({"data": {}})),
        ] {
            let server = respond(status, body).await;
            let c = client(&server);
            let first = c.conversations("ME", None).await;
            assert!(matches!(first, Err(LinkedInError::Throttled)), "{status}");
            let second = c.conversations("ME", None).await;
            assert!(matches!(second, Err(LinkedInError::Paused { .. })));
        }
    }

    #[tokio::test]
    async fn signing_in_replaces_the_cookies_only_when_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cookies");
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            ..Limits::default()
        };
        let session = |li_at: &str| {
            Session::parse(&format!("li_at={li_at}; JSESSIONID=b"))
                .ok()
                .unwrap()
        };
        let signed_in = |li_at: &str| {
            let mut s = session(li_at);
            s.member_id = Some("ME".into());
            s
        };
        let me = serde_json::json!({"miniProfile": {
            "entityUrn": "urn:li:fs_miniProfile:ME", "firstName": "Ada", "lastName": "L"}});

        let ok = respond(200, me.clone()).await;
        let name = VoyagerClient::sign_in_at(&ok.uri(), session("first"), limits, &file).await;
        assert_eq!(name.unwrap(), "Ada L");

        let refused = respond(401, serde_json::json!({})).await;
        let bad = VoyagerClient::sign_in_at(&refused.uri(), session("bad"), limits, &file).await;
        assert!(matches!(bad, Err(LinkedInError::Auth(_))));
        assert!(Session::load(&file).ok().unwrap() == signed_in("first"));

        // The refusal of those cookies does not stop others from being tried.
        let ok = respond(200, me).await;
        let name = VoyagerClient::sign_in_at(&ok.uri(), session("second"), limits, &file).await;
        assert!(name.is_ok());
        assert!(Session::load(&file).ok().unwrap() == signed_in("second"));
        let client = VoyagerClient::from_file(&file).unwrap();
        assert!(client.check_limits().await.is_ok());
    }

    /// Every HTTP status is either retried later, a pause, a refusal or a
    /// change of the API; none is ignored.
    #[tokio::test]
    async fn every_status_is_classified() {
        for status in [
            301, 302, 303, 307, 400, 401, 403, 404, 405, 410, 429, 500, 502, 503, 504, 999,
        ] {
            let server = respond(status, serde_json::json!({})).await;
            let c = client(&server);
            let err = c.conversations("ME", None).await.unwrap_err();
            let expected = match status {
                301..=307 | 401 | 403 => matches!(err, LinkedInError::Auth(_)),
                400 | 404 | 405 | 410 => matches!(err, LinkedInError::ApiChanged(_)),
                429 | 999 => matches!(err, LinkedInError::Throttled),
                _ => matches!(err, LinkedInError::Connection(_)),
            };
            assert!(expected, "{status}: {err:?}");
            let reported = c.api_report().await.is_breaking();
            assert_eq!(
                reported,
                matches!(status, 400 | 404 | 405 | 410),
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn a_page_that_is_not_json_is_a_change() {
        for body in ["<!DOCTYPE html><html></html>", "", "{\"data\": {"] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(2)
                .mount(&server)
                .await;
            let c = client(&server);
            assert!(matches!(c.me().await, Err(LinkedInError::ApiChanged(_))));
            // One change pauses every request, whatever the endpoint.
            assert!(matches!(c.me().await, Err(LinkedInError::Paused { .. })));
            let other = client(&server);
            let page = other.messages_before("urn:x", 1).await;
            assert!(matches!(page, Err(LinkedInError::ApiChanged(_))));
        }
    }

    /// A limit and a retired query look the same; only repetition tells.
    #[tokio::test]
    async fn repeated_empty_answers_are_reported() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": {}})))
            .mount(&server)
            .await;
        let mut c = client(&server);
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            pause: Duration::ZERO,
            ..Limits::default()
        };
        c.state.get_mut().limiter = Limiter::new(limits, None);
        for attempt in 1..=NO_DATA_STRIKES {
            assert!(matches!(
                c.conversations("ME", None).await,
                Err(LinkedInError::Throttled)
            ));
            let reported = c.api_report().await.is_breaking();
            assert_eq!(reported, attempt == NO_DATA_STRIKES);
        }
    }

    /// Against LinkedIn itself, within the limits:
    /// `VOID_LINKEDIN_COOKIES=<file> cargo test -p void-linkedin live_ -- --ignored`
    #[tokio::test]
    #[ignore = "makes requests to LinkedIn with a real session"]
    async fn live_responses_match_the_contract() {
        let file = std::env::var("VOID_LINKEDIN_COOKIES").expect("VOID_LINKEDIN_COOKIES");
        let c = VoyagerClient::from_file(Path::new(&file)).unwrap();
        let me = c.me().await.unwrap();
        let inbox = c.conversations(me.id(), None).await.unwrap();
        assert_eq!(inbox.skipped, 0);
        if let Some(conversation) = inbox.elements.first() {
            let now = chrono::Utc::now().timestamp_millis();
            let urn = &conversation.entity_urn;
            let page = c.messages_before(urn, now).await.unwrap();
            assert_eq!(page.skipped, 0);
            if let Some(cursor) = page.metadata.prev_cursor {
                let page = c.messages_previous(urn, &cursor).await.unwrap();
                assert_eq!(page.skipped, 0);
            }
        }
        assert_eq!(c.api_report().await.warning(), None);
    }

    /// A client with a cookies file and a known member id.
    fn sender(server: &MockServer, dir: &tempfile::TempDir) -> VoyagerClient {
        let mut session = Session::parse("li_at=a; JSESSIONID=b").ok().unwrap();
        session.member_id = Some("ME".into());
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            ..Limits::default()
        };
        let file = dir.path().join("cookies");
        VoyagerClient::new(&server.uri(), session, limits, Some(&file)).unwrap()
    }

    async fn sent_payloads(server: &MockServer) -> Vec<Value> {
        let requests = server.received_requests().await.unwrap();
        let posts = requests.iter().filter(|r| r.method.as_str() == "POST");
        posts.map(|r| r.body_json().unwrap()).collect()
    }

    fn accepted() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"value": {
            "entityUrn": "urn:li:msg_message:(urn:li:fsd_profile:ME,2-new)"}}))
    }

    #[tokio::test]
    async fn sending_to_a_conversation_and_to_a_member() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/voyager/api/voyagerMessagingDashMessengerMessages"))
            .and(query_param("action", "createMessage"))
            .and(header("csrf-token", "b"))
            .and(header("content-type", "text/plain;charset=UTF-8"))
            .respond_with(accepted())
            .expect(2)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let c = sender(&server, &dir);
        let text = "Salut « Bob » 👋\n\"ok\"";
        let id = c.send_text(Recipient::Conversation("2-c=="), text).await;
        assert_eq!(id.unwrap(), "2-new");
        c.send_text(Recipient::Member("ACoBOB"), "hi")
            .await
            .unwrap();

        let sent = sent_payloads(&server).await;
        assert_eq!(sent[0]["message"]["body"]["text"], text);
        assert_eq!(sent[0]["mailboxUrn"], "urn:li:fsd_profile:ME");
        assert_eq!(
            sent[0]["message"]["conversationUrn"],
            "urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-c==)"
        );
        assert!(sent[0].get("hostRecipientUrns").is_none());
        assert!(sent[0].get("conversationState").is_none());
        assert_eq!(sent[1]["hostRecipientUrns"][0], "urn:li:fsd_profile:ACoBOB");
        assert!(sent[1]["message"].get("conversationUrn").is_none());
        assert_ne!(
            sent[0]["message"]["originToken"],
            sent[1]["message"]["originToken"]
        );
    }

    /// Replying to a message request accepts it, until it is one no more.
    #[tokio::test]
    async fn a_reply_accepts_a_message_request() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(accepted())
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let c = sender(&server, &dir);
        let conversation = |state: Option<&str>| Conversation {
            entity_urn: "urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-c)".into(),
            state: state.map(str::to_string),
            ..Default::default()
        };
        for state in [Some("PENDING"), None] {
            c.remember_pending(&[conversation(state)]);
            // Another process sends.
            let c = sender(&server, &dir);
            c.send_text(Recipient::Conversation("2-c"), "x")
                .await
                .unwrap();
        }
        let sent = sent_payloads(&server).await;
        assert_eq!(sent[0]["conversationState"], "ACCEPTED");
        assert!(sent[1].get("conversationState").is_none());
    }

    /// The user must know whether the message left, and it is never sent
    /// twice by itself.
    #[tokio::test]
    async fn every_answer_to_a_message_is_classified() {
        for status in [302, 400, 401, 403, 404, 422, 429, 500, 503, 999] {
            let server = MockServer::start().await;
            let body = serde_json::json!({"code": "NOT_ALLOWED", "message": "Jane Doe"});
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let c = sender(&server, &dir);
            let to = Recipient::Conversation("2-c");
            let err = c.send_text(to, "x").await.unwrap_err();
            let expected = match status {
                302 | 401 => matches!(err, LinkedInError::Auth(_)),
                429 | 999 => matches!(err, LinkedInError::Throttled),
                500 | 503 => matches!(err, LinkedInError::Unconfirmed(_)),
                _ => matches!(&err, LinkedInError::Rejected(e) if e.contains("NOT_ALLOWED")),
            };
            assert!(expected, "{status}: {err:?}");
            assert!(!err.to_string().contains("Jane"));
            // Only these say something about the session or the limits.
            let blocked = c.check_limits().await.is_err();
            assert_eq!(blocked, matches!(status, 302 | 401 | 429 | 999), "{status}");
        }
    }

    #[tokio::test]
    async fn a_lost_answer_is_unconfirmed_and_no_connection_is_not_sent() {
        // Accepts the request, then hangs up without an answer.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let hang_up = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut [0; 1024]).await;
        });
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let mut c = sender(&server, &dir);
        c.base_url = address;
        let to = Recipient::Conversation("2-c");
        let lost = c.send_text(to, "x").await;
        assert!(
            matches!(lost, Err(LinkedInError::Unconfirmed(_))),
            "{lost:?}"
        );
        hang_up.await.unwrap();
        // Nobody listens any more.
        let refused = c.send_text(to, "x").await;
        assert!(
            matches!(refused, Err(LinkedInError::Connection(_))),
            "{refused:?}"
        );
    }

    /// Once LinkedIn accepted it, a message is reported as sent even when
    /// the answer is not understood; otherwise the user would send it again.
    #[tokio::test]
    async fn an_unknown_answer_still_means_sent() {
        for body in ["{}", "not json", "{\"value\": {\"id\": 1}}"] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(201).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let c = sender(&server, &dir);
            let id = c.send_text(Recipient::Conversation("2-c"), "x").await;
            assert!(!id.unwrap().is_empty());
            let report = c.api_report().await;
            assert!(report.warning().is_some() && !report.is_breaking());
        }
    }

    /// A session set up before void could send has no member id yet.
    #[tokio::test]
    async fn the_member_id_is_asked_once() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/voyager/api/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"miniProfile": {"entityUrn": "urn:li:fs_miniProfile:ME"}}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(accepted())
            .expect(2)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let c = sender(&server, &dir);
        c.state.lock().await.session.member_id = None;
        for _ in 0..2 {
            c.send_text(Recipient::Conversation("2-c"), "x")
                .await
                .unwrap();
        }
        let sent = sent_payloads(&server).await;
        assert_eq!(sent[1]["mailboxUrn"], "urn:li:fsd_profile:ME");
    }
}
