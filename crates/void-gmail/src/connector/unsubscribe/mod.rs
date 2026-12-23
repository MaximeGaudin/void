//! Unsubscribing from a mailing list, with the `List-Unsubscribe` header
//! (RFC 2369, one-click in RFC 8058).
//!
//! The header is written by whoever sent the message, and following it makes
//! this machine send a request or an email. It is only followed when Gmail
//! verified a signature that covers it ([`dkim`]), and only to a public web
//! server ([`one_click`]) or to one address ([`parse_mailto`]). Otherwise the
//! user gets the link, and decides.

mod dkim;
mod one_click;

use std::collections::HashSet;

use anyhow::{anyhow, bail};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use tracing::{info, warn};
use url::Url;
use void_core::db::Database;
use void_core::models::Message;

use crate::api::{GmailApiClient, GmailMessage};
use crate::CONNECTOR_ID;

use super::compose::{
    compose_rfc2822_ex, parse_email_address, split_address_list, ComposeRecipients,
};
use super::draft_send::{outcome_is_unknown, plain_address};
use super::store::META_LIST_ID;
use super::GmailConnector;

#[cfg(test)]
pub(crate) use one_click::FakeNetwork;
pub use one_click::OneClickOutcome;

const HEADER: &str = "List-Unsubscribe";
const POST_HEADER: &str = "List-Unsubscribe-Post";
/// Longer URIs are ignored.
const MAX_URI_CHARS: usize = 4096;
/// What a stranger can have the user write.
const MAX_SUBJECT_CHARS: usize = 250;
const MAX_BODY_CHARS: usize = 1000;
/// For a `mailto:` without a subject.
const DEFAULT_SUBJECT: &str = "unsubscribe";
/// Headers read at once to find the messages of a list.
const FETCH_CONCURRENCY: usize = 5;

/// What the header offers. Nothing in it is verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Offer {
    /// The first HTTPS link, else the first HTTP one.
    url: Option<String>,
    mailto: Option<String>,
    /// The HTTPS link accepts the one-click request.
    one_click: bool,
}

impl Offer {
    pub(super) fn of(msg: &GmailMessage) -> Option<Self> {
        let uris: Vec<String> = msg.header_values(HEADER).flat_map(bracketed).collect();
        let first = |scheme: &str| {
            let has_scheme = |uri: &&String| {
                uri.get(..scheme.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
            };
            uris.iter().find(has_scheme).cloned()
        };
        let https = first("https://");
        let one_click = https.is_some()
            && msg.header_values(POST_HEADER).any(|v| {
                let v: String = v.split_whitespace().collect();
                v.eq_ignore_ascii_case("List-Unsubscribe=One-Click")
            });
        let offer = Self {
            url: https.or_else(|| first("http://")),
            mailto: first("mailto:"),
            one_click,
        };
        (offer.url.is_some() || offer.mailto.is_some()).then_some(offer)
    }

    pub(super) fn metadata(&self) -> Value {
        json!({"one_click": self.one_click, "url": self.url, "mailto": self.mailto})
    }
}

/// The URIs between `<` and `>`, without the white space of a folded header.
fn bracketed(value: &str) -> Vec<String> {
    value
        .split('<')
        .skip(1)
        .filter_map(|rest| rest.split_once('>'))
        .map(|(uri, _)| uri.split_whitespace().collect::<String>())
        .filter(|uri| uri.len() <= MAX_URI_CHARS && !uri.chars().any(char::is_control))
        .collect()
}

/// The identifier of the list, in lower case: `News <news.example.com>` is
/// `news.example.com`.
pub(super) fn list_id(msg: &GmailMessage) -> Option<String> {
    let value = msg.header_values("List-Id").next()?;
    let id = match value.rsplit_once('<') {
        Some((_, rest)) => rest.split_once('>')?.0,
        None => value,
    };
    let id = id.trim();
    let valid = !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || c.is_control());
    valid.then(|| id.to_ascii_lowercase())
}

/// An email that unsubscribes: what the `mailto:` link asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsubscribeMail {
    pub from: String,
    pub to: String,
    pub subject: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsubscribeMethod {
    OneClick(Url),
    Mailto(UnsubscribeMail),
    /// Only the user can do it: why.
    Manual(String),
}

/// How to leave the list that sent a message.
#[derive(Debug, Clone)]
pub struct UnsubscribePlan {
    pub method: UnsubscribeMethod,
    pub url: Option<String>,
    pub mailto: Option<String>,
    pub sender: String,
    pub list_id: Option<String>,
    /// Domain of the signature that covers the header.
    pub signed_by: Option<String>,
}

/// Messages of a list that are in the inbox.
#[derive(Debug, PartialEq, Eq)]
pub struct ListMessages {
    /// `list_id` or `sender`.
    pub matched_by: &'static str,
    /// Void ids, one per thread: archiving takes the whole thread.
    pub message_ids: Vec<String>,
}

impl GmailConnector {
    /// Read `message_id` from Gmail and decide how to leave its list. Sends
    /// nothing, and contacts nobody but Gmail.
    pub async fn unsubscribe_plan(&self, message_id: &str) -> anyhow::Result<UnsubscribePlan> {
        let api = self.get_client().await?;
        let msg = api.get_message(message_id).await.map_err(|e| {
            if e.status() == Some(reqwest::StatusCode::NOT_FOUND) {
                anyhow!("no message {message_id} in this Gmail account")
            } else {
                anyhow!("failed to read message {message_id}: {e}")
            }
        })?;
        if msg.label_ids.iter().flatten().any(|l| l == "SPAM") {
            bail!(
                "Gmail marked message {message_id} as spam: unsubscribing would only confirm that \
                 the address is read"
            );
        }
        let offer = Offer::of(&msg)
            .ok_or_else(|| anyhow!("message {message_id} has no usable List-Unsubscribe header"))?;

        let (method, signed_by) = match vouched(&msg) {
            Err(why) => (UnsubscribeMethod::Manual(why.to_string()), None),
            Ok(vouched) => {
                let method = self.choose(&api, &msg, &offer, vouched.post).await?;
                (method, Some(vouched.domain))
            }
        };
        Ok(UnsubscribePlan {
            method,
            sender: parse_email_address(&msg.get_header("From").unwrap_or_default()),
            list_id: list_id(&msg),
            url: offer.url,
            mailto: offer.mailto,
            signed_by,
        })
    }

    /// The method for a header that is vouched for. `post`: so is the one
    /// that allows one-click.
    async fn choose(
        &self,
        api: &GmailApiClient,
        msg: &GmailMessage,
        offer: &Offer,
        post: bool,
    ) -> anyhow::Result<UnsubscribeMethod> {
        if let (true, true, Some(url)) = (offer.one_click, post, &offer.url) {
            return Ok(UnsubscribeMethod::OneClick(one_click::check_url(url)?));
        }
        let why = match offer.one_click {
            true => "its signature does not cover List-Unsubscribe-Post",
            false => "it does not support one-click",
        };
        let Some(mailto) = &offer.mailto else {
            return Ok(UnsubscribeMethod::Manual(format!("{why}: open the link")));
        };
        Ok(match parse_mailto(mailto) {
            Ok(mail) => UnsubscribeMethod::Mailto(UnsubscribeMail {
                from: self.receiving_address(api, msg).await?,
                ..mail
            }),
            Err(e) => UnsubscribeMethod::Manual(format!("its mailto link was not followed: {e}")),
        })
    }

    /// The address of the account that received `msg`: an alias it was sent
    /// to, else the account's own.
    async fn receiving_address(
        &self,
        api: &GmailApiClient,
        msg: &GmailMessage,
    ) -> anyhow::Result<String> {
        let account = plain_address(&self.account_email(api).await)
            .map_err(|_| anyhow!("cannot read the address of this Gmail account"))?;
        let recipients: Vec<String> = ["To", "Cc"]
            .into_iter()
            .flat_map(|name| msg.header_values(name))
            .flat_map(split_address_list)
            .map(parse_email_address)
            .collect();
        let received = |address: &str| recipients.iter().any(|r| r.eq_ignore_ascii_case(address));
        if received(&account) {
            return Ok(account);
        }
        let aliases = match api.list_send_as().await {
            Ok(list) => list.send_as.unwrap_or_default(),
            Err(e) => {
                warn!("gmail: aliases not read, unsubscribing from the account address: {e}");
                Vec::new()
            }
        };
        let alias = aliases
            .into_iter()
            .filter(|a| a.verification_status.as_deref() != Some("pending"))
            .filter_map(|a| a.send_as_email)
            .find(|a| received(a));
        match alias {
            Some(alias) => plain_address(&alias),
            None => Ok(account),
        }
    }

    /// Make the one-click request. An error is a refusal: nothing was sent.
    pub async fn unsubscribe_one_click(&self, url: &Url) -> anyhow::Result<OneClickOutcome> {
        info!(
            host = url.host_str(),
            "gmail: one-click unsubscribe request"
        );
        one_click::post(
            url,
            #[cfg(test)]
            self.fake_network.as_ref(),
        )
        .await
    }

    /// Send the email that unsubscribes; returns its id. Never repeated when
    /// the answer is lost.
    pub async fn send_unsubscribe_mail(&self, mail: &UnsubscribeMail) -> anyhow::Result<String> {
        info!(to = %mail.to, "gmail: unsubscribing by email");
        let message = compose_rfc2822_ex(
            ComposeRecipients::to_only(&mail.to),
            &mail.subject,
            &mail.body,
            None,
            None,
            Some(false),
        )?;
        let source = format!("From: {}\r\n{message}", plain_address(&mail.from)?);
        let api = self.get_client().await?;
        let sent = api
            .send_message(&URL_SAFE_NO_PAD.encode(source))
            .await
            .map_err(|e| match outcome_is_unknown(&e) {
                true => anyhow!(
                    "the email may have been sent: check the Sent folder before retrying ({e})"
                ),
                false => e.into(),
            })?;
        super::connector_trait::sent_message_id(sent)
    }

    /// The messages of the list of `plan` in the inbox: same `List-Id`, or
    /// same sender when the message has none.
    ///
    /// Messages stored by an older version do not tell their list: those of
    /// the same sender are looked up in Gmail.
    pub async fn inbox_messages_of_list(
        &self,
        db: &Database,
        plan: &UnsubscribePlan,
    ) -> anyhow::Result<ListMessages> {
        use futures_util::stream::{self, StreamExt, TryStreamExt};

        let api = &self.get_client().await?;
        let accounts = [self.account_email(api).await, self.config_id.clone()];
        let inbox = db.recent_messages(None, Some(CONNECTOR_ID), i64::MAX, false, true)?;
        let inbox = inbox
            .into_iter()
            .filter(|m| accounts.contains(&m.connection_id));
        let same_sender = |m: &Message| m.sender.eq_ignore_ascii_case(&plan.sender);
        let Some(list) = plan.list_id.as_deref() else {
            return Ok(ListMessages {
                matched_by: "sender",
                message_ids: one_per_thread(inbox.filter(same_sender)),
            });
        };

        let candidates = inbox.filter_map(|m| match stored_list_id(&m) {
            Some(id) => (id == list).then_some((m, true)),
            None => same_sender(&m).then_some((m, false)),
        });
        let checked: Vec<Option<Message>> = stream::iter(candidates)
            .map(|(m, known)| async move {
                if known {
                    return Ok(Some(m));
                }
                let header = match api.get_message_header(&m.external_id, "List-Id").await {
                    Ok(header) => header,
                    // Deleted since the last sync.
                    Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
                        return Ok(None)
                    }
                    Err(e) => return Err(anyhow!("failed to read message {}: {e}", m.id)),
                };
                Ok((list_id(&header).as_deref() == Some(list)).then_some(m))
            })
            .buffered(FETCH_CONCURRENCY)
            .try_collect()
            .await?;
        Ok(ListMessages {
            matched_by: "list_id",
            message_ids: one_per_thread(checked.into_iter().flatten()),
        })
    }
}

fn stored_list_id(msg: &Message) -> Option<&str> {
    msg.metadata.as_ref()?.get(META_LIST_ID)?.as_str()
}

fn one_per_thread(messages: impl Iterator<Item = Message>) -> Vec<String> {
    let mut threads = HashSet::new();
    messages
        .filter(|m| threads.insert(m.conversation_id.clone()))
        .map(|m| m.id)
        .collect()
}

struct Vouched {
    domain: String,
    /// The signature also covers `List-Unsubscribe-Post`.
    post: bool,
}

/// Who signed the `List-Unsubscribe` header, according to Gmail; an error
/// says why nobody is known to have.
fn vouched(msg: &GmailMessage) -> anyhow::Result<Vouched> {
    // A signature covers one instance: a second one may have been added.
    let count = |name| msg.header_values(name).count();
    if count(HEADER) != 1 || count(POST_HEADER) > 1 {
        bail!("its List-Unsubscribe header is repeated: check the link before opening it");
    }
    let signatures = dkim::verified_signatures(msg.headers())
        .map_err(|e| anyhow!("{e}: check the link before opening it"))?;
    let mut covering: Vec<_> = signatures
        .into_iter()
        .filter(|s| s.covers(HEADER))
        .map(|s| Vouched {
            post: s.covers(POST_HEADER),
            domain: s.domain,
        })
        .collect();
    covering.sort_by_key(|v| !v.post);
    covering.into_iter().next().ok_or_else(|| {
        anyhow!(
            "no valid signature covers its List-Unsubscribe header: check the link before \
             opening it"
        )
    })
}

/// The email a `mailto:` link (RFC 6068) asks for, without its `from`. Only
/// one address, the subject and the body are taken from it: a copy to someone
/// else, an attachment or any other header is left out.
fn parse_mailto(uri: &str) -> anyhow::Result<UnsubscribeMail> {
    let (scheme, rest) = uri.split_once(':').unwrap_or_default();
    if !scheme.eq_ignore_ascii_case("mailto") {
        bail!("it is not a mailto link");
    }
    let rest = rest.split('#').next().unwrap_or_default();
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    let decode = |text: &str| {
        urlencoding::decode(text)
            .map(String::from)
            .map_err(|_| anyhow!("it is not valid text"))
    };
    let to = decode(address)?;
    let to = plain_address(&to)?;
    if !to.is_ascii() {
        bail!("its address is not in plain characters");
    }

    let (mut subject, mut body) = (None, None);
    for (name, value) in query.split('&').filter_map(|field| field.split_once('=')) {
        let field = match name.to_ascii_lowercase().as_str() {
            "subject" => &mut subject,
            "body" => &mut body,
            _ => continue,
        };
        // `+` is not a space here.
        if field.replace(decode(value)?).is_some() {
            bail!("it repeats its {name}");
        }
    }
    let subject = subject
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_SUBJECT.to_string());
    let body = body.unwrap_or_default();
    if subject.chars().any(char::is_control) {
        bail!("its subject has control characters");
    }
    if body
        .chars()
        .any(|c| c.is_control() && !"\r\n\t".contains(c))
    {
        bail!("its body has control characters");
    }
    if subject.chars().count() > MAX_SUBJECT_CHARS || body.chars().count() > MAX_BODY_CHARS {
        bail!("it asks for a long message");
    }
    Ok(UnsubscribeMail {
        from: String::new(),
        to,
        subject,
        body,
    })
}
