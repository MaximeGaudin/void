use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header::SET_COOKIE;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use super::contract::{self, Issue, Page, PageSpec, Severity};
use super::limiter::{Limiter, Limits};
use super::report::{ApiReport, Recorder};
use super::session::Session;
use super::types::{Collection, Conversation, Me, Message};
use crate::error::LinkedInError;

pub const BASE_URL: &str = "https://www.linkedin.com";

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

/// Read-only client for LinkedIn messaging.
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
        self.state.lock().await.limiter.check(now)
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
        let mut state = self.state.lock().await;
        let root = self.get(&mut state, "me", "/voyager/api/me", None).await?;
        let (me, issues) = contract::read_object::<Me>(root.clone(), contract::ME);
        state.recorder.record("me", &issues, true, Some(&root));
        me.ok_or_else(|| state.changed(&issues))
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
        self.page(QUERY_CONVERSATIONS, &variables, &contract::CONVERSATIONS)
            .await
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
        let State {
            session,
            limiter,
            recorder,
        } = state;
        limiter.acquire().await?;
        let mut request = self
            .http
            .get(format!("{}{path}", self.base_url))
            .header("cookie", session.cookie_header())
            .header("csrf-token", session.csrf_token())
            .header("referer", format!("{BASE_URL}/messaging/"))
            .header("x-restli-protocol-version", "2.0.0");
        for (name, value) in session.headers() {
            request = request.header(name, value);
        }
        if let Some(accept) = accept {
            request = request.header("accept", accept);
        }
        let response = request
            .send()
            .await
            .map_err(|e| LinkedInError::Connection(e.without_url().to_string()))?;
        let status = response.status().as_u16();
        let endpoint = path.split('?').next().unwrap_or(path);
        debug!(endpoint, status, "LinkedIn request");

        let set_cookies = response.headers().get_all(SET_COOKIE).iter();
        let changed = session
            .apply_set_cookies(set_cookies.filter_map(|v| v.to_str().ok()))
            .inspect_err(|_| limiter.refused())?;
        if changed {
            if let Some(file) = &self.cookies_file {
                if let Err(e) = session.save_renewed(file) {
                    warn!(error = %e, "cannot save the cookies LinkedIn renewed");
                }
            }
        }

        match status {
            200..=299 => {}
            300..=399 | 401 | 403 => {
                limiter.refused();
                return Err(LinkedInError::Auth(format!(
                    "LinkedIn refused the session (HTTP {status}): log in to linkedin.com, \
                     check for a security notice, then run `void setup` > Re-authenticate \
                     a connection"
                )));
            }
            429 | 999 => {
                limiter.limited();
                return Err(LinkedInError::Throttled);
            }
            // How a query id or an address that no longer exists is answered.
            400 | 404 | 405 | 410 => {
                let problem = format!("HTTP {status}: retired query or address");
                let issues = [Issue::new(Severity::Breaking, "request", problem)];
                recorder.record(name, &issues, true, None);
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
            recorder.record(name, &issues, true, None);
            return Err(state.changed(&issues));
        };
        recorder.capture(name, &root);
        Ok(root)
    }
}

impl State {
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
        let me = serde_json::json!({"miniProfile": {
            "entityUrn": "urn:li:fs_miniProfile:ME", "firstName": "Ada", "lastName": "L"}});

        let ok = respond(200, me.clone()).await;
        let name = VoyagerClient::sign_in_at(&ok.uri(), session("first"), limits, &file).await;
        assert_eq!(name.unwrap(), "Ada L");

        let refused = respond(401, serde_json::json!({})).await;
        let bad = VoyagerClient::sign_in_at(&refused.uri(), session("bad"), limits, &file).await;
        assert!(matches!(bad, Err(LinkedInError::Auth(_))));
        assert!(Session::load(&file).ok().unwrap() == session("first"));

        // The refusal of those cookies does not stop others from being tried.
        let ok = respond(200, me).await;
        let name = VoyagerClient::sign_in_at(&ok.uri(), session("second"), limits, &file).await;
        assert!(name.is_ok());
        assert!(Session::load(&file).ok().unwrap() == session("second"));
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
}
