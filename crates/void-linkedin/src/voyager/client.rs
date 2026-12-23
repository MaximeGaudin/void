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
use super::media::OutgoingFile;
use super::report::{replace_file, sidecar, ApiReport, Recorder};
use super::session::{Session, Stamp};
use super::types::{
    comment_id, Collection, Comment, Conversation, InvitationView, Me, Message, Post, Sent,
};
use crate::clock::now_ms;
use crate::error::LinkedInError;

pub const BASE_URL: &str = "https://www.linkedin.com";

const SEND_MESSAGE: &str =
    "/voyager/api/voyagerMessagingDashMessengerMessages?action=createMessage";
/// With an action per direction: `doReactAction` of `linkedingo/reactions.go`.
const REACT: &str = "/voyager/api/voyagerMessagingDashMessengerMessages?action=";
const CONVERSATIONS: &str = "/voyager/api/voyagerMessagingDashMessengerConversations";
const MESSAGING_GRAPHQL: &str = "/voyager/api/voyagerMessagingGraphQL/graphql";

// Ids of the queries built into LinkedIn's own web client; they change when
// LinkedIn changes the query. Same values as `linkedingo/constants.go`.
const QUERY_CONVERSATIONS: &str = "messengerConversations.9501074288a12f3ae9e3c7ea243bccbf";
const QUERY_MESSAGES_BEFORE: &str = "messengerMessages.d8ea76885a52fd5dc5c317078ab7c977";
const QUERY_MESSAGES_PREVIOUS: &str = "messengerMessages.34c9888be71c8010fecfb575cb38308f";

/// Responses without data in a row that are no longer put down to a limit.
const NO_DATA_STRIKES: u32 = 3;

/// Pages of messages in a row that void cannot read at all, which are no
/// longer put down to one conversation.
const UNREADABLE_STRIKES: u32 = 3;

/// Not in `linkedingo`, which has no posts. Same for the paths below.
const QUERY_COMMENTS: &str = "voyagerSocialDashComments.59bca422f480a4cc0ce56ccd81181488";
const ADD_COMMENT: &str = "/voyager/api/voyagerSocialDashNormComments\
     ?decorationId=com.linkedin.voyager.dash.deco.social.NormComment-43";
const POSTS: &str = "/voyager/api/identity/profileUpdatesV2";
/// The list, and `<path>/<id>?action=…` for an answer.
const INVITATIONS: &str = "/voyager/api/relationships/invitationViews";
const ANSWER_INVITATION: &str = "/voyager/api/relationships/invitations";
const GRAPHQL: &str = "/voyager/api/graphql";

pub(crate) const POSTS_PER_PAGE: usize = 10;
pub(crate) const COMMENTS_PER_PAGE: usize = 10;
pub(crate) const INVITATIONS_PER_PAGE: usize = 50;
const CONVERSATIONS_PER_PAGE: u32 = 20;
const MESSAGES_PER_PAGE: u32 = 20;

/// A list of conversations, as LinkedIn sorts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// "Focused".
    Primary,
    /// "Other".
    Secondary,
    Archived,
}

/// Whom a message is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recipient<'a> {
    /// An existing conversation, by [`Conversation::id`].
    Conversation(&'a str),
    /// A member, by [`super::Participant::id`].
    Member(&'a str),
}

/// How to make a request, and what its refusal means.
struct Ask {
    usage: Use,
    /// See [`PageSpec`].
    essential: bool,
    old_cursor: bool,
}

const ME: Ask = Ask {
    usage: Use::Read,
    essential: true,
    old_cursor: false,
};

/// A message quoted by the one being sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    /// By [`Message::id`].
    pub message_id: String,
    /// The member who wrote it, by [`super::Participant::id`].
    pub sender_id: String,
    /// Epoch milliseconds.
    pub sent_at: i64,
    pub text: String,
}

/// Client for LinkedIn messaging.
pub struct VoyagerClient {
    pub(super) http: reqwest::Client,
    pub(super) base_url: String,
    cookies_file: Option<PathBuf>,
    pub(super) state: Mutex<State>,
}

pub(super) struct State {
    session: Session,
    /// Where the session is kept, but for one that is only tried.
    source: Option<Source>,
    limiter: Limiter,
    pub(super) recorder: Recorder,
    /// Pages in a row of which nothing could be read.
    unreadable: u32,
}

struct Source {
    file: PathBuf,
    /// As the files were when the session was read.
    stamp: Stamp,
}

impl VoyagerClient {
    pub fn from_file(cookies_file: &Path) -> Result<Self, LinkedInError> {
        Self::from_file_at(BASE_URL, Limits::default(), cookies_file)
    }

    fn from_file_at(
        base_url: &str,
        limits: Limits,
        cookies_file: &Path,
    ) -> Result<Self, LinkedInError> {
        // Before: a file changed in between is then read again.
        let stamp = Stamp::of(cookies_file);
        let session = Session::load(cookies_file)?;
        let mut client = Self::new(base_url, session, limits, Some(cookies_file))?;
        if let Some(source) = &mut client.state.get_mut().source {
            source.stamp = stamp;
        }
        Ok(client)
    }

    /// Try cookies the user just copied and, once LinkedIn accepts them,
    /// write them to `cookies_file`. Returns the member's name. A refused
    /// session leaves the file as it was, and so does one of another member:
    /// what is stored for the connection is of the first.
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
        client.state.get_mut().source = None;
        let refused_at = client.state.get_mut().limiter.new_session();
        let me = client.me().await;
        let mut state = client.state.into_inner();
        // Cookies that do not work say nothing about the session in use.
        let me = me.and_then(|me| match Session::known_member(cookies_file) {
            Some(known) if known != me.id() => Err(LinkedInError::OtherAccount(me.name())),
            _ => Ok(me),
        });
        let me = me.inspect_err(|_| state.limiter.restore_refusal(refused_at))?;
        // A sync under way must not save the former cookies over these.
        let lock = state.limiter.lock();
        if let Err(e) = &lock {
            warn!(error = %e, "LinkedIn session not locked");
        }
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
                source: cookies_file.map(|file| Source {
                    file: file.to_path_buf(),
                    stamp: Stamp::of(file),
                }),
                limiter: Limiter::new(limits, cookies_file),
                recorder: Recorder::new(cookies_file),
                unreadable: 0,
            }),
        })
    }

    /// Whether a request could be made now. Makes none itself.
    pub async fn check_limits(&self) -> Result<(), LinkedInError> {
        let now = now_ms();
        self.state.lock().await.limiter.check(now, Use::Read)
    }

    /// Whether a request that can wait may be made now.
    pub async fn has_spare_reads(&self) -> bool {
        let now = now_ms();
        self.state.lock().await.limiter.has_spare_reads(now)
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
        let root = self.get(state, "me", "/voyager/api/me", None, ME).await?;
        state.recorder.capture("me", &root);
        let (me, issues) = contract::read_object::<Me>(root.clone(), contract::ME);
        state.recorder.record("me", &issues, true, Some(&root));
        let me = me.ok_or_else(|| state.changed(&issues, true))?;
        if state.session.member_id.as_deref() != Some(me.id()) {
            state.session.member_id = Some(me.id().to_string());
            state.save_session();
        }
        Ok(me)
    }

    /// Ask any address of the private API, to find out how it answers.
    /// Within the limits, but a refused address is not taken for a change of
    /// the API. For `examples/linkedin_probe.rs` only.
    pub async fn explore(&self, path: &str) -> Result<(u16, Value), LinkedInError> {
        let mut state = self.state.lock().await;
        let mut request = self.http.get(format!("{}{path}", self.base_url));
        if path.contains("/graphql?") {
            request = request.header("accept", "application/graphql");
        }
        let response = self
            .exchange(&mut state, Use::Read, request)
            .await
            .map_err(|e| match e {
                Failure::Before(e) => e,
                Failure::During(e) => LinkedInError::Connection(e),
            })?;
        let status = response.status().as_u16();
        if matches!(status, 300..=399 | 401 | 429 | 999) {
            return Err(state.refusal(status));
        }
        let body = response.bytes().await.unwrap_or_default();
        Ok((status, serde_json::from_slice(&body).unwrap_or_default()))
    }

    /// The structure of a response, without its content.
    pub fn shape_of(response: &Value) -> Value {
        super::shape::shape(response)
    }

    /// Send what the user wrote, with a file or not. Returns the message id.
    ///
    /// Never retried: a message whose sending is uncertain
    /// ([`LinkedInError::Unconfirmed`]) must not reach its recipient twice.
    pub async fn send(
        &self,
        recipient: Recipient<'_>,
        text: &str,
        file: Option<OutgoingFile>,
    ) -> Result<String, LinkedInError> {
        self.send_quoting(recipient, text, file, None).await
    }

    /// [`VoyagerClient::send`], with the message it answers shown above it.
    pub async fn send_quoting(
        &self,
        recipient: Recipient<'_>,
        text: &str,
        file: Option<OutgoingFile>,
        quote: Option<Quote>,
    ) -> Result<String, LinkedInError> {
        let mut state = self.state.lock().await;
        state.refresh_session();
        let own_id = match state.session.member_id.clone() {
            Some(id) => id,
            None => self.me_locked(&mut state).await?.id().to_string(),
        };
        let mailbox = format!("urn:li:fsd_profile:{own_id}");
        // One action for the limits, whatever its number of requests.
        let (attachment, usage) = match file {
            Some(file) => (Some(self.upload(&mut state, file).await?), Use::FollowUp),
            None => (None, Use::Send),
        };
        let token = uuid::Uuid::new_v4().to_string();
        let mut payload = serde_json::json!({
            "message": {"body": {"text": text}, "originToken": token},
            "mailboxUrn": mailbox,
            "trackingId": uuid::Uuid::new_v4().simple().to_string()[..16],
            "dedupeByClientGeneratedToken": false,
        });
        let mut content = Vec::new();
        if let Some(attachment) = attachment {
            content.push(serde_json::json!({"file": attachment}));
        }
        if let Some(quote) = quote {
            // `SendRepliedMessage` of `linkedingo/messages.go`, filled as in
            // `connector/handlematrix.go`.
            content.push(serde_json::json!({"repliedMessageContent": {
                "originalSenderUrn": format!(
                    "urn:li:msg_messagingParticipant:urn:li:fsd_profile:{}", quote.sender_id
                ),
                "originalSendAt": quote.sent_at,
                "originalMessageUrn": message_urn(&own_id, &quote.message_id),
                "messageBody": {"text": quote.text},
            }}));
        }
        if !content.is_empty() {
            payload["message"]["renderContentUnions"] = content.into();
        }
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
        let root = self.deliver(&mut state, usage, request).await?;
        state.recorder.capture("sent", &root);
        let (sent, mut issues) = contract::read_object::<Sent>(root, contract::SENT);
        for issue in &mut issues {
            issue.severity = Severity::Notice;
        }
        state.recorder.record("sent", &issues, true, None);
        Ok(sent.map_or(token, |sent| sent.value.id().to_string()))
    }

    /// Move a conversation to the archived list, or back to the inbox.
    /// `linkedingo` stars conversations with the same request.
    ///
    /// Doing it twice changes nothing: unlike a message, one that is
    /// [`LinkedInError::Unconfirmed`] can be asked for again.
    pub async fn set_archived(&self, id: &str, archived: bool) -> Result<(), LinkedInError> {
        let action = if archived {
            "addCategory"
        } else {
            "removeCategory"
        };
        let path = format!("{CONVERSATIONS}?action={action}");
        self.change(|own_id| {
            let payload = serde_json::json!({
                "conversationUrns": [conversation_urn(own_id, id)],
                "category": "ARCHIVE",
            });
            (path, payload)
        })
        .await?;
        Ok(())
    }

    /// Mark a conversation as read, all of it: LinkedIn has no place in one.
    /// As `linkedingo` does. Doing it twice changes nothing.
    pub async fn mark_read(&self, id: &str) -> Result<(), LinkedInError> {
        let answer = self
            .change(|own_id| {
                let urn = conversation_urn(own_id, id);
                let path = format!("{CONVERSATIONS}?ids=List({})", encode(&urn));
                let patch = serde_json::json!({"patch": {"$set": {"read": true}}});
                (path, serde_json::json!({"entities": {urn: patch}}))
            })
            .await?;
        // One status per conversation, in an answer that is itself a success.
        let refused = answer["errors"].as_object().and_then(|e| e.values().next());
        match refused {
            Some(error) => {
                let status = &error["status"];
                Err(LinkedInError::Rejected(format!("status {status}")))
            }
            None => Ok(()),
        }
    }

    /// Add the user's reaction to a message, or take it back. `id` is
    /// [`Message::id`]. A person can have several, one per emoji.
    pub async fn set_reaction(
        &self,
        id: &str,
        emoji: &str,
        added: bool,
    ) -> Result<(), LinkedInError> {
        let action = if added {
            "reactWithEmoji"
        } else {
            "unreactWithEmoji"
        };
        self.change(|own_id| {
            let payload =
                serde_json::json!({"messageUrn": message_urn(own_id, id), "emoji": emoji});
            (format!("{REACT}{action}"), payload)
        })
        .await?;
        Ok(())
    }

    /// Make a change that can wait. `request` gets the user's member id, and
    /// gives the path and the payload. Returns the answer.
    async fn change(
        &self,
        request: impl FnOnce(&str) -> (String, Value),
    ) -> Result<Value, LinkedInError> {
        let mut state = self.state.lock().await;
        // Before the request for `me`, which has its own limits.
        let now = now_ms();
        state.limiter.check(now, Use::Change)?;
        state.refresh_session();
        let own_id = match state.session.member_id.clone() {
            Some(id) => id,
            None => self.me_locked(&mut state).await?.id().to_string(),
        };
        let (path, payload) = request(&own_id);
        let request = self
            .http
            .post(format!("{}{path}", self.base_url))
            .header("content-type", "text/plain;charset=UTF-8")
            .body(payload.to_string());
        self.deliver(&mut state, Use::Change, request).await
    }

    /// Reply publicly to a comment of a post. `thread` is [`Post::thread`],
    /// `comment` the id of a comment that is not itself a reply. Returns the
    /// id of the reply, when LinkedIn gives it.
    pub async fn reply_to_comment(
        &self,
        thread: &str,
        comment: &str,
        text: &str,
    ) -> Result<Option<String>, LinkedInError> {
        let post = thread.replacen('-', ":", 1);
        let payload = serde_json::json!({
            "commentary": {
                "text": text,
                "attributesV2": [],
                "$type": "com.linkedin.voyager.dash.common.text.TextViewModel",
            },
            "threadUrn": format!("urn:li:comment:({post},{comment})"),
        });
        let request = self
            .http
            .post(format!("{}{ADD_COMMENT}", self.base_url))
            .header("content-type", "application/json; charset=UTF-8")
            .header("accept", "application/vnd.linkedin.normalized+json+2.1")
            .body(payload.to_string());
        let mut state = self.state.lock().await;
        let root = self.deliver(&mut state, Use::Send, request).await?;
        state.recorder.capture("sent_comment", &root);
        Ok(find_comment_id(&root).filter(|id| id != comment))
    }

    /// Send a request that others will see the effect of, once. The response
    /// is null when it cannot be read: from there on it did take effect.
    async fn deliver(
        &self,
        state: &mut State,
        usage: Use,
        request: reqwest::RequestBuilder,
    ) -> Result<Value, LinkedInError> {
        let response = self
            .exchange(state, usage, request)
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
        Ok(response
            .bytes()
            .await
            .ok()
            .and_then(|body| serde_json::from_slice(&body).ok())
            .unwrap_or_default())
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
            if conversation.is_request() {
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
            .and_then(|json| replace_file(&file, &json));
        if let Err(e) = written {
            warn!(error = %e, "cannot save the LinkedIn message requests");
        }
    }

    /// One page of conversations, most recently active first.
    pub async fn conversations(
        &self,
        own_id: &str,
        category: Category,
        cursor: Option<&str>,
    ) -> Result<Collection<Conversation>, LinkedInError> {
        let spec = match category {
            Category::Primary => &contract::CONVERSATIONS,
            Category::Secondary => &contract::OTHER_CONVERSATIONS,
            Category::Archived => &contract::ARCHIVED_CONVERSATIONS,
        };
        self.list_conversations(own_id, category, cursor, spec)
            .await
    }

    /// The same, for older conversations: a cursor LinkedIn no longer accepts
    /// must not pause the reading of new messages. With `old_cursor` it is not
    /// even taken for a change of the API.
    pub async fn older_conversations(
        &self,
        own_id: &str,
        category: Category,
        cursor: Option<&str>,
        old_cursor: bool,
    ) -> Result<Collection<Conversation>, LinkedInError> {
        let spec = if old_cursor {
            &contract::RESUMED_CONVERSATIONS
        } else {
            &contract::OLDER_CONVERSATIONS
        };
        self.list_conversations(own_id, category, cursor, spec)
            .await
    }

    async fn list_conversations(
        &self,
        own_id: &str,
        category: Category,
        cursor: Option<&str>,
        spec: &PageSpec,
    ) -> Result<Collection<Conversation>, LinkedInError> {
        let name = match category {
            Category::Primary => "PRIMARY_INBOX",
            Category::Secondary => "SECONDARY_INBOX",
            Category::Archived => "ARCHIVE",
        };
        let mut variables = format!(
            "mailboxUrn:{},count:{CONVERSATIONS_PER_PAGE},query:(predicateUnions:List(\
             (conversationCategoryPredicate:(category:{name}))))",
            encode(&format!("urn:li:fsd_profile:{own_id}")),
        );
        if let Some(cursor) = cursor {
            variables.push_str(&format!(",nextCursor:{}", encode(cursor)));
        }
        let page = self
            .graphql(
                MESSAGING_GRAPHQL,
                QUERY_CONVERSATIONS,
                &variables,
                spec,
                Use::Read,
            )
            .await?;
        self.remember_pending(&page.elements);
        Ok(page)
    }

    /// Posts and reposts of the member, most recent first, from the
    /// `start`-th on. `cursor` is the one of the page before.
    pub async fn posts(
        &self,
        own_id: &str,
        start: usize,
        cursor: Option<&str>,
    ) -> Result<Collection<Post>, LinkedInError> {
        let mut path = format!(
            "{POSTS}?q=memberShareFeed&profileUrn={}&moduleKey=member-shares%3Aphone\
             &start={start}&count={POSTS_PER_PAGE}&includeLongTermHistory=true",
            encode(&format!("urn:li:fsd_profile:{own_id}")),
        );
        if let Some(cursor) = cursor {
            path.push_str(&format!("&paginationToken={}", encode(cursor)));
        }
        self.page(&path, None, &contract::POSTS, Use::Read).await
    }

    /// Received invitations waiting for an answer, from the `start`-th on.
    pub async fn invitations(
        &self,
        start: usize,
    ) -> Result<Collection<InvitationView>, LinkedInError> {
        let path = format!(
            "{INVITATIONS}?q=receivedInvitation&includeInsights=true\
             &start={start}&count={INVITATIONS_PER_PAGE}"
        );
        self.page(&path, None, &contract::INVITATIONS, Use::Read)
            .await
    }

    /// `action`: `accept` or `ignore`.
    pub async fn answer_invitation(
        &self,
        id: &str,
        secret: &str,
        action: &str,
    ) -> Result<(), LinkedInError> {
        let payload = serde_json::json!({
            "invitationId": id,
            "invitationSharedSecret": secret,
            "isGenericInvitation": false,
        });
        let url = format!(
            "{}{ANSWER_INVITATION}/{}?action={action}",
            self.base_url,
            encode(id)
        );
        let request = self
            .http
            .post(url)
            .header("content-type", "application/json; charset=UTF-8")
            .body(payload.to_string());
        let mut state = self.state.lock().await;
        self.deliver(&mut state, Use::Change, request).await?;
        Ok(())
    }

    /// Comments of a post, or replies to a comment, from the `start`-th on.
    /// `social_detail` is the reference the post or the comment gives.
    pub async fn comments(
        &self,
        social_detail: &str,
        start: usize,
    ) -> Result<Collection<Comment>, LinkedInError> {
        let variables = format!(
            "count:{COMMENTS_PER_PAGE},numReplies:1,socialDetailUrn:{},\
             sortOrder:REVERSE_CHRONOLOGICAL,start:{start}",
            encode(social_detail),
        );
        self.graphql(
            GRAPHQL,
            QUERY_COMMENTS,
            &variables,
            &contract::COMMENTS,
            Use::Read,
        )
        .await
    }

    /// The last messages delivered before `before_ms`.
    pub async fn messages_before(
        &self,
        conversation_urn: &str,
        before_ms: i64,
    ) -> Result<Collection<Message>, LinkedInError> {
        self.messages_until(conversation_urn, before_ms, Use::Read)
            .await
    }

    /// A message the user asks for again, for fresh links to its files.
    /// `counted`: whether this action already made a request to LinkedIn.
    pub async fn message(
        &self,
        conversation_urn: &str,
        id: &str,
        delivered_at: i64,
        counted: bool,
    ) -> Result<Option<Message>, LinkedInError> {
        let usage = if counted { Use::FollowUp } else { Use::Send };
        let page = self
            .messages_until(conversation_urn, delivered_at + 1, usage)
            .await?;
        Ok(page.elements.into_iter().find(|m| m.id() == id))
    }

    async fn messages_until(
        &self,
        conversation_urn: &str,
        before_ms: i64,
        usage: Use,
    ) -> Result<Collection<Message>, LinkedInError> {
        let variables = format!(
            "deliveredAt:{before_ms},conversationUrn:{},countBefore:{MESSAGES_PER_PAGE},countAfter:0",
            encode(conversation_urn),
        );
        self.graphql(
            MESSAGING_GRAPHQL,
            QUERY_MESSAGES_BEFORE,
            &variables,
            &contract::MESSAGES_BEFORE,
            usage,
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
        self.graphql(
            MESSAGING_GRAPHQL,
            QUERY_MESSAGES_PREVIOUS,
            &variables,
            &contract::MESSAGES_PREVIOUS,
            Use::Read,
        )
        .await
    }

    async fn graphql<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        query_id: &str,
        variables: &str,
        spec: &PageSpec,
        usage: Use,
    ) -> Result<Collection<T>, LinkedInError> {
        let path = format!("{endpoint}?queryId={query_id}&variables=({variables})");
        self.page(&path, Some("application/graphql"), spec, usage)
            .await
    }

    async fn page<T: DeserializeOwned>(
        &self,
        path: &str,
        accept: Option<&str>,
        spec: &PageSpec,
        usage: Use,
    ) -> Result<Collection<T>, LinkedInError> {
        let ask = Ask {
            usage,
            essential: spec.essential,
            old_cursor: spec.old_cursor,
        };
        let mut state = self.state.lock().await;
        let mut root = self.get(&mut state, spec.name, path, accept, ask).await?;
        if accept.is_none() {
            root = serde_json::json!({"data": {spec.collection: root}});
            name_pictures(&mut root);
        }
        state.recorder.capture(spec.name, &root);
        match contract::read_page(root.clone(), spec) {
            Page::Read(page, issues) => {
                let conclusive = !page.elements.is_empty();
                state
                    .recorder
                    .record(spec.name, &issues, conclusive, Some(&root));
                if page.elements.is_empty() && page.skipped > 0 {
                    // A conversation may hold nothing but one odd message.
                    state.unreadable += 1;
                    if !spec.may_be_odd || state.unreadable >= UNREADABLE_STRIKES {
                        return Err(state.changed(&issues, spec.essential));
                    }
                    return Ok(page);
                }
                if conclusive {
                    state.unreadable = 0;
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
                Err(state.changed(&issues, spec.essential))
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
        ask: Ask,
    ) -> Result<Value, LinkedInError> {
        let essential = ask.essential;
        let mut request = self.http.get(format!("{}{path}", self.base_url));
        if let Some(accept) = accept {
            request = request.header("accept", accept);
        }
        let response = self
            .exchange(state, ask.usage, request)
            .await
            .map_err(|e| match e {
                Failure::Before(e) => e,
                Failure::During(e) => LinkedInError::Connection(e),
            })?;
        let status = response.status().as_u16();
        let endpoint = path.split('?').next().unwrap_or(path);
        match status {
            200..=299 => {}
            300..=399 | 401 | 429 | 999 => return Err(state.refusal(status)),
            // Right after the inbox was read, it is about this address.
            403 if name != contract::INVITATIONS.name => return Err(state.refusal(status)),
            // How a query id or an address that no longer exists is answered.
            400 | 403 | 404 | 405 | 410 => {
                let problem = format!("HTTP {status}: retired query or address");
                let issues = [Issue::new(Severity::Breaking, "request", problem)];
                if !ask.old_cursor {
                    state.recorder.record(name, &issues, true, None);
                }
                return Err(state.changed(&issues, essential));
            }
            _ => {
                // The sync goes on without them: `void doctor` has to say it.
                if name == contract::INVITATIONS.name {
                    let problem = format!("HTTP {status}");
                    let issues = [Issue::new(Severity::Notice, "request", problem)];
                    state.recorder.record(name, &issues, false, None);
                }
                return Err(LinkedInError::Connection(format!(
                    "HTTP {status} from {endpoint}"
                )));
            }
        }
        let body = response
            .bytes()
            .await
            .map_err(|e| LinkedInError::Connection(e.without_url().to_string()))?;
        let Ok(root) = serde_json::from_slice(&body) else {
            let issues = [Issue::new(Severity::Breaking, "response", "is not JSON")];
            state.recorder.record(name, &issues, true, None);
            return Err(state.changed(&issues, essential));
        };
        Ok(root)
    }
}

impl VoyagerClient {
    /// Make a request with the session, within the limits, and keep the
    /// cookies of its response.
    pub(super) async fn exchange(
        &self,
        state: &mut State,
        usage: Use,
        mut request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, Failure> {
        state
            .limiter
            .acquire(usage)
            .await
            .map_err(Failure::Before)?;
        // `void setup`, or another process, may have written it meanwhile.
        state.refresh_session();
        let session = &mut state.session;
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
            Ok(true) => state.save_session(),
            Ok(false) => {}
            Err(e) => return Err(Failure::Before(state.ended(e))),
        }
        Ok(response)
    }
}

/// The picture of an inviter is under the name of its type, which has dots:
/// give it the name it has elsewhere.
fn name_pictures(root: &mut Value) {
    let path = "data.invitations.elements[].invitation.fromMember.picture";
    contract::visit(root, path, &mut |picture| {
        let Some(picture) = picture.as_object_mut() else {
            return;
        };
        if let Some(image) = picture.remove("com.linkedin.common.VectorImage") {
            picture.insert("vectorImage".into(), image);
        }
    });
}

/// The first comment a response names.
fn find_comment_id(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => comment_id(s).map(str::to_string),
        Value::Array(items) => items.iter().find_map(find_comment_id),
        Value::Object(map) => map.values().find_map(find_comment_id),
        _ => None,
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
pub(super) enum Failure {
    /// It never reached LinkedIn, or LinkedIn ended the session.
    Before(LinkedInError),
    /// LinkedIn may have received it.
    During(String),
}

impl State {
    /// Read the session again when its files changed since.
    fn refresh_session(&mut self) {
        let Some(source) = &mut self.source else {
            return;
        };
        let stamp = Stamp::of(&source.file);
        if stamp == source.stamp {
            return;
        }
        match Session::load(&source.file) {
            Ok(session) => {
                self.session = session;
                source.stamp = stamp;
            }
            Err(e) => warn!(error = %e, "cannot read the new LinkedIn session"),
        }
    }

    /// Whether the user logged in again since the session was read.
    fn is_replaced(source: Option<&Source>) -> bool {
        source.is_some_and(|s| !Stamp::of(&s.file).is_same_login(&s.stamp))
    }

    /// Keep the cookies LinkedIn renewed, unless there is a newer session.
    fn save_session(&mut self) {
        if self.source.is_none() {
            return;
        }
        // From the check to the end, `void setup` must not write another one.
        let lock = self.limiter.lock();
        if let Err(e) = &lock {
            warn!(error = %e, "LinkedIn session not locked");
        }
        if Self::is_replaced(self.source.as_ref()) {
            return;
        }
        if let Some(source) = &mut self.source {
            match self.session.save_renewed(&source.file) {
                Ok(()) => source.stamp = Stamp::of(&source.file),
                Err(e) => warn!(error = %e, "cannot save the cookies LinkedIn renewed"),
            }
        }
    }

    /// LinkedIn ended the session (`error`): make no request until another
    /// one is there. A former session says nothing about the one that replaced it.
    fn ended(&mut self, error: LinkedInError) -> LinkedInError {
        let source = self.source.as_ref();
        if self.limiter.refused(|| Self::is_replaced(source)) {
            return LinkedInError::Connection(
                "the LinkedIn session was replaced during the request, try again".into(),
            );
        }
        error
    }

    /// LinkedIn refused the session or limits requests.
    pub(super) fn refusal(&mut self, status: u16) -> LinkedInError {
        if matches!(status, 429 | 999) {
            self.limiter.limited();
            return LinkedInError::Throttled;
        }
        self.ended(LinkedInError::Auth(format!(
            "LinkedIn refused the session (HTTP {status}): log in to linkedin.com, \
             check for a security notice, then run `void setup` > Re-authenticate \
             a connection"
        )))
    }

    /// Asking again would not help and would be noticed: pause, unless the
    /// rest works without it.
    fn changed(&mut self, issues: &[Issue], essential: bool) -> LinkedInError {
        if essential {
            self.limiter.limited();
        }
        let breaking = issues.iter().find(|i| i.severity == Severity::Breaking);
        LinkedInError::ApiChanged(breaking.map_or_else(
            || "unknown response".to_string(),
            |i| format!("{} {}", i.path, i.problem),
        ))
    }
}

/// A message, as the user's mailbox names it.
fn conversation_urn(own_id: &str, id: &str) -> String {
    format!("urn:li:msg_conversation:(urn:li:fsd_profile:{own_id},{id})")
}

fn message_urn(own_id: &str, id: &str) -> String {
    format!("urn:li:msg_message:(urn:li:fsd_profile:{own_id},{id})")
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
            .conversations("ME", Category::Primary, Some("a=b"))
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
            let first = c.conversations("ME", Category::Primary, None).await;
            assert!(matches!(first, Err(LinkedInError::Throttled)), "{status}");
            let second = c.conversations("ME", Category::Primary, None).await;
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
        // Nor does it stop the session in use.
        let in_use = VoyagerClient::from_file(&file).unwrap();
        assert!(in_use.check_limits().await.is_ok());
        in_use.state.lock().await.limiter.refused(|| false);
        let refused = respond(401, serde_json::json!({})).await;
        let bad = VoyagerClient::sign_in_at(&refused.uri(), session("bad"), limits, &file).await;
        assert!(bad.is_err());
        assert!(matches!(
            in_use.check_limits().await,
            Err(LinkedInError::Auth(_))
        ));

        // The refusal of those cookies does not stop others from being tried.
        let ok = respond(200, me).await;
        let name = VoyagerClient::sign_in_at(&ok.uri(), session("second"), limits, &file).await;
        assert!(name.is_ok());
        assert!(Session::load(&file).ok().unwrap() == signed_in("second"));
        let client = VoyagerClient::from_file(&file).unwrap();
        assert!(client.check_limits().await.is_ok());
    }

    /// The store would mix the messages of two accounts.
    #[tokio::test]
    async fn signing_in_with_another_account_is_refused() {
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            ..Limits::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cookies");
        let sign_in = async |id: &str| {
            let me = serde_json::json!({"miniProfile": {
                "entityUrn": format!("urn:li:fs_miniProfile:{id}"), "firstName": id}});
            // One request, as without this check.
            let server = respond(200, me).await;
            let session = Session::parse(&format!("li_at={id}; JSESSIONID=b"));
            let session = session.ok().unwrap();
            VoyagerClient::sign_in_at(&server.uri(), session, limits, &file).await
        };
        sign_in("ADA").await.unwrap();
        let before = std::fs::read(&file).unwrap();
        let other = sign_in("BOB").await;
        assert!(matches!(other, Err(LinkedInError::OtherAccount(name)) if name.contains("BOB")));
        assert!(std::fs::read(&file).unwrap() == before);
        sign_in("ADA").await.unwrap();

        // Cookies written by hand: the renewed ones tell whose they were.
        let session = Session::load(&file).ok().unwrap();
        session.save_renewed(&file).unwrap();
        std::fs::write(&file, "li_at=c; JSESSIONID=b").unwrap();
        assert!(sign_in("BOB").await.is_err());
    }

    /// `void setup` writes other cookies while the sync daemon runs.
    fn log_in_again(file: &Path, seconds: u64) {
        Session::parse("li_at=new; JSESSIONID=b")
            .ok()
            .unwrap()
            .save(file)
            .unwrap();
        let at = std::time::SystemTime::now() + Duration::from_secs(seconds);
        let file = std::fs::File::options().write(true).open(file).unwrap();
        file.set_modified(at).unwrap();
    }

    #[tokio::test]
    async fn a_new_session_replaces_the_one_in_use() {
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            ..Limits::default()
        };
        let me = serde_json::json!({"miniProfile": {"entityUrn": "urn:li:fs_miniProfile:ME"}});
        // Replaced before the request, then while it is made.
        for during in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("cookies");
            std::fs::write(&file, "li_at=old; JSESSIONID=b").unwrap();
            let server = MockServer::start().await;
            Mock::given(header("cookie", "JSESSIONID=b; li_at=new"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&me))
                .mount(&server)
                .await;
            let cookies = file.clone();
            Mock::given(header("cookie", "JSESSIONID=b; li_at=old"))
                .respond_with(move |_: &wiremock::Request| {
                    log_in_again(&cookies, 60);
                    ResponseTemplate::new(401).insert_header("set-cookie", "lidc=x; Path=/")
                })
                .expect(u64::from(during))
                .mount(&server)
                .await;
            let c = VoyagerClient::from_file_at(&server.uri(), limits, &file).unwrap();
            if during {
                let refused = c.me().await;
                assert!(matches!(refused, Err(LinkedInError::Connection(_))));
            } else {
                log_in_again(&file, 60);
            }
            // Neither refused, nor hidden by the former cookies.
            assert!(c.check_limits().await.is_ok());
            assert!(!Session::load(&file)
                .ok()
                .unwrap()
                .cookie_header()
                .contains("old"));
            assert!(c.me().await.is_ok());
        }
    }

    /// `void setup` and the sync daemon write the session one after the other:
    /// neither does while the other one checks, then writes.
    #[tokio::test]
    async fn the_session_is_written_by_one_process_at_a_time() {
        let me = serde_json::json!({"miniProfile": {"entityUrn": "urn:li:fs_miniProfile:ME"}});
        for daemon in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("cookies");
            std::fs::write(&file, "li_at=old; JSESSIONID=b").unwrap();
            let read = |file: &Path| {
                let renewed = std::fs::read(sidecar(file, "renewed.json")).ok();
                (std::fs::read(file).unwrap(), renewed)
            };
            let before = read(&file);
            let server = MockServer::start().await;
            let (cookies, body) = (file.clone(), me.clone());
            let (tx, unchanged) = std::sync::mpsc::channel();
            Mock::given(method("GET"))
                .respond_with(move |_: &wiremock::Request| {
                    // The other process holds the lock when the response comes.
                    let lock = std::fs::File::create(sidecar(&cookies, "limits.lock")).unwrap();
                    lock.lock().unwrap();
                    let (cookies, tx, before) = (cookies.clone(), tx.clone(), before.clone());
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(200));
                        tx.send(read(&cookies) == before).unwrap();
                        if daemon {
                            log_in_again(&cookies, 60);
                        }
                        drop(lock);
                    });
                    ResponseTemplate::new(200)
                        .set_body_json(&body)
                        .insert_header("set-cookie", "lidc=x; Path=/")
                })
                .mount(&server)
                .await;
            if daemon {
                let c = VoyagerClient::from_file_at(&server.uri(), Limits::default(), &file);
                c.unwrap().me().await.unwrap();
            } else {
                let new = Session::parse("li_at=new; JSESSIONID=b").ok().unwrap();
                let (uri, limits) = (server.uri(), Limits::default());
                let signed_in = VoyagerClient::sign_in_at(&uri, new, limits, &file).await;
                signed_in.unwrap();
            }
            assert!(unchanged.recv().unwrap(), "daemon: {daemon}");
            let session = Session::load(&file).ok().unwrap();
            assert!(session.cookie_header().contains("li_at=new"));
        }
    }

    /// The cookies a command had renewed are not put back by the daemon.
    #[tokio::test]
    async fn cookies_renewed_by_another_process_are_used() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cookies");
        std::fs::write(&file, "li_at=old; JSESSIONID=b").unwrap();
        let server = MockServer::start().await;
        Mock::given(header("cookie", "JSESSIONID=b; li_at=renewed"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!(
                {"miniProfile": {"entityUrn": "urn:li:fs_miniProfile:ME"}})))
            .expect(1)
            .mount(&server)
            .await;
        let c = VoyagerClient::from_file_at(&server.uri(), Limits::default(), &file).unwrap();
        let renewed = Session::parse("li_at=renewed; JSESSIONID=b").ok().unwrap();
        renewed.save_renewed(&file).unwrap();
        assert!(c.me().await.is_ok());
    }

    /// A conversation with nothing but a message void does not know says little
    /// about the others; several in a row do.
    #[tokio::test]
    async fn one_unreadable_conversation_pauses_nothing() {
        let odd = serde_json::json!({"entityUrn": "urn:li:msg_message:(a,b)", "sentAt": 1});
        let body = serde_json::json!({"data": {
            "messengerMessagesByAnchorTimestamp": {"elements": [odd]}}});
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(u64::from(UNREADABLE_STRIKES))
            .mount(&server)
            .await;
        let c = client(&server);
        for _ in 1..UNREADABLE_STRIKES {
            let page = c.messages_before("urn:c", 1).await.unwrap();
            assert_eq!((page.elements.len(), page.skipped), (0, 1));
            assert!(c.check_limits().await.is_ok());
        }
        assert!(c.api_report().await.is_breaking());
        let refused = c.messages_before("urn:c", 1).await;
        assert!(matches!(refused, Err(LinkedInError::ApiChanged(_))));
        assert!(c.check_limits().await.is_err());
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
            let err = c
                .conversations("ME", Category::Primary, None)
                .await
                .unwrap_err();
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
                c.conversations("ME", Category::Primary, None).await,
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
        let inbox = c
            .conversations(me.id(), Category::Primary, None)
            .await
            .unwrap();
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
        let id = c.send(Recipient::Conversation("2-c=="), text, None).await;
        assert_eq!(id.unwrap(), "2-new");
        c.send(Recipient::Member("ACoBOB"), "hi", None)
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

    #[tokio::test]
    async fn a_reply_shows_what_it_answers() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(accepted())
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let quote = Quote {
            message_id: "2-m==".into(),
            sender_id: "ACoBOB".into(),
            sent_at: 1_750_000_000_123,
            text: "Lunch?".into(),
        };
        sender(&server, &dir)
            .send_quoting(Recipient::Conversation("2-c"), "yes", None, Some(quote))
            .await
            .unwrap();
        let sent = sent_payloads(&server).await;
        assert_eq!(sent[0]["message"]["body"]["text"], "yes");
        assert_eq!(
            sent[0]["message"]["renderContentUnions"],
            serde_json::json!([{"repliedMessageContent": {
                "originalSenderUrn":
                    "urn:li:msg_messagingParticipant:urn:li:fsd_profile:ACoBOB",
                "originalSendAt": 1_750_000_000_123_i64,
                "originalMessageUrn": "urn:li:msg_message:(urn:li:fsd_profile:ME,2-m==)",
                "messageBody": {"text": "Lunch?"},
            }}])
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
            c.send(Recipient::Conversation("2-c"), "x", None)
                .await
                .unwrap();
        }
        let sent = sent_payloads(&server).await;
        assert_eq!(sent[0]["conversationState"], "ACCEPTED");
        assert!(sent[1].get("conversationState").is_none());
    }

    #[tokio::test]
    async fn archiving_moves_the_conversation_and_back() {
        let server = MockServer::start().await;
        for action in ["addCategory", "removeCategory"] {
            Mock::given(method("POST"))
                .and(path(CONVERSATIONS))
                .and(query_param("action", action))
                .and(header("csrf-token", "b"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
        }
        let dir = tempfile::tempdir().unwrap();
        let c = sender(&server, &dir);
        c.set_archived("2-c==", true).await.unwrap();
        c.set_archived("2-c==", false).await.unwrap();
        for sent in sent_payloads(&server).await {
            assert_eq!(
                sent,
                serde_json::json!({"category": "ARCHIVE", "conversationUrns":
                    ["urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-c==)"]})
            );
        }
    }

    #[tokio::test]
    async fn marking_as_read_names_the_conversation() {
        let server = MockServer::start().await;
        let urn = "urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-c==)";
        let answer = serde_json::json!({"results": {urn: {"status": 204}}, "errors": {}});
        let refused = serde_json::json!({"errors": {urn: {"status": 404}}});
        for answer in [answer, refused] {
            Mock::given(method("POST"))
                .and(path(CONVERSATIONS))
                .and(query_param("ids", format!("List({urn})")))
                .and(header("csrf-token", "b"))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        let dir = tempfile::tempdir().unwrap();
        let c = sender(&server, &dir);
        c.mark_read("2-c==").await.unwrap();
        let err = c.mark_read("2-c==").await.unwrap_err();
        assert!(matches!(&err, LinkedInError::Rejected(e) if e.contains("404")));
        for sent in sent_payloads(&server).await {
            assert_eq!(
                sent,
                serde_json::json!({"entities": {urn: {"patch": {"$set": {"read": true}}}}})
            );
        }
        // The colons and brackets of the id are escaped, those of the list not.
        let requests = server.received_requests().await.unwrap();
        let query = requests[0].url.query().unwrap();
        assert!(query.starts_with("ids=List(urn%3Ali%3A"), "{query}");
    }

    #[tokio::test]
    async fn every_answer_to_an_archive_is_classified() {
        for status in [400, 403, 429, 500] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let c = sender(&server, &dir);
            let err = c.set_archived("2-c", true).await.unwrap_err();
            let expected = match status {
                429 => matches!(err, LinkedInError::Throttled),
                500 => matches!(err, LinkedInError::Unconfirmed(_)),
                _ => matches!(err, LinkedInError::Rejected(_)),
            };
            assert!(expected, "{status}: {err:?}");
            assert_eq!(c.check_limits().await.is_err(), status == 429, "{status}");
        }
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
            let err = c.send(to, "x", None).await.unwrap_err();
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
        let lost = c.send(to, "x", None).await;
        assert!(
            matches!(lost, Err(LinkedInError::Unconfirmed(_))),
            "{lost:?}"
        );
        hang_up.await.unwrap();
        // Nobody listens any more.
        let refused = c.send(to, "x", None).await;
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
            let id = c.send(Recipient::Conversation("2-c"), "x", None).await;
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
            c.send(Recipient::Conversation("2-c"), "x", None)
                .await
                .unwrap();
        }
        let sent = sent_payloads(&server).await;
        assert_eq!(sent[1]["mailboxUrn"], "urn:li:fsd_profile:ME");
    }

    #[tokio::test]
    async fn invitations_are_read_with_their_picture_and_mutual_connections() {
        let picture = serde_json::json!({"com.linkedin.common.VectorImage": {
            "rootUrl": "https://m/", "artifacts": [
                {"width": 100, "fileIdentifyingUrlPathSegment": "s"},
                {"width": 400, "fileIdentifyingUrlPathSegment": "l"}]}});
        let server = respond(
            200,
            serde_json::json!({"paging": {"total": 1}, "elements": [{"invitation": {
                "entityUrn": "urn:li:fs_relInvitation:7001", "sharedSecret": "s",
                "sentTime": 1_750_000_000_000_i64,
                "fromMember": {"entityUrn": "urn:li:fs_miniProfile:ACoBOB", "picture": picture}},
                "insights": [{"sharedInsight": {
                    "com.linkedin.voyager.relationships.shared.SharedConnectionsInsight": {
                        "totalCount": 4,
                        "connections": [{"firstName": "Ada", "lastName": "Roe"}]}}}]}]}),
        )
        .await;
        let page = client(&server).invitations(0).await.unwrap();
        let mutual = page.elements[0].mutual_connections().unwrap();
        assert_eq!((mutual.count, mutual.names), (4, vec!["Ada Roe".into()]));
        assert_eq!(page.metadata.total, Some(1));
        let invitation = &page.elements[0].invitation;
        assert_eq!(
            (invitation.id(), invitation.from_member.id()),
            ("7001", "ACoBOB")
        );
        let avatar = invitation.from_member.avatar_url();
        assert_eq!(avatar.as_deref(), Some("https://m/l"));
    }

    /// Whatever is wrong with the invitations, void says so and the messages
    /// go on, unless it is about the whole session.
    #[tokio::test]
    async fn trouble_with_the_invitations_does_not_stop_the_messages() {
        for status in [400, 403, 404, 500, 401, 429] {
            let server = respond(status, serde_json::json!({})).await;
            let c = client(&server);
            assert!(c.invitations(0).await.is_err());
            let session = matches!(status, 401 | 429);
            assert_eq!(c.check_limits().await.is_err(), session, "{status}");
            let report = c.api_report().await;
            assert_eq!(report.warning().is_none(), session, "{status}");
            assert_eq!(report.is_breaking(), status < 500 && !session, "{status}");
        }
    }

    #[tokio::test]
    async fn an_invitation_is_answered_once_within_the_send_limits() {
        for (status, action) in [
            (200, "accept"),
            (200, "ignore"),
            (400, "accept"),
            (500, "accept"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/voyager/api/relationships/invitations/7001"))
                .and(query_param("action", action))
                .and(header("csrf-token", "b"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let mut c = sender(&server, &dir);
            let limits = Limits {
                min_gap: Duration::ZERO,
                jitter: Duration::ZERO,
                sends_per_hour: 1,
                ..Limits::default()
            };
            c.state.get_mut().limiter = Limiter::new(limits, None);
            let answer = c.answer_invitation("7001", "s3cret", action).await;
            let expected = match status {
                200 => answer.is_ok(),
                400 => matches!(answer, Err(LinkedInError::Rejected(_))),
                _ => matches!(answer, Err(LinkedInError::Unconfirmed(_))),
            };
            assert!(expected, "{status}: {answer:?}");
            let sent = &sent_payloads(&server).await[0];
            assert_eq!(sent["invitationSharedSecret"], "s3cret");
            assert_eq!(sent["invitationId"], "7001");
            let more = c.answer_invitation("7002", "s", action).await;
            assert!(matches!(more, Err(LinkedInError::Paused { .. })));
        }
    }

    /// Comments missing alone must not stop the messages.
    #[tokio::test]
    async fn a_change_of_the_comments_does_not_pause_the_messages() {
        let server = respond(400, serde_json::json!({"status": 400})).await;
        let c = client(&server);
        let comments = c.comments("urn:li:fsd_socialDetail:(x)", 0).await;
        assert!(matches!(comments, Err(LinkedInError::ApiChanged(_))));
        assert!(c.api_report().await.is_breaking());
        assert!(c.check_limits().await.is_ok());
    }

    #[tokio::test]
    async fn posts_are_read_page_by_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(POSTS))
            .and(query_param("profileUrn", "urn:li:fsd_profile:ME"))
            .and(query_param("start", "10"))
            .and(query_param("paginationToken", "a=b"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {"paginationToken": "next"},
                "elements": [{
                    "updateMetadata": {"urn": "urn:li:activity:7340000000000000000"},
                    "socialDetail": {"urn": "urn:li:ugcPost:12",
                        "dashEntityUrn": "urn:li:fsd_socialDetail:(x)",
                        "totalSocialActivityCounts": {"numComments": 3}}}]})))
            .expect(1)
            .mount(&server)
            .await;
        let page = client(&server).posts("ME", 10, Some("a=b")).await.unwrap();
        assert_eq!(page.metadata.next_cursor.as_deref(), Some("next"));
        let post = &page.elements[0];
        assert_eq!(post.thread().as_deref(), Some("ugcPost-12"));
        assert_eq!(post.comment_count(), 3);
        // June 2025.
        assert_eq!(post.posted_at() / 1_000_000_000, 1749);
    }

    #[tokio::test]
    async fn a_reply_to_a_comment_names_its_thread() {
        let server = MockServer::start().await;
        let answer = serde_json::json!({"included": [
            {"entityUrn": "urn:li:fsd_comment:(99,urn:li:ugcPost:12)"}]});
        Mock::given(method("POST"))
            .and(path("/voyager/api/voyagerSocialDashNormComments"))
            .and(header("content-type", "application/json; charset=UTF-8"))
            .respond_with(ResponseTemplate::new(201).set_body_json(answer))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let c = sender(&server, &dir);
        let id = c.reply_to_comment("ugcPost-12", "7", "Merci !").await;
        assert_eq!(id.unwrap().as_deref(), Some("99"));
        let sent = &sent_payloads(&server).await[0];
        assert_eq!(sent["threadUrn"], "urn:li:comment:(ugcPost:12,7)");
        assert_eq!(sent["commentary"]["text"], "Merci !");
    }
}
