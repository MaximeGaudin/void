//! Sending an existing draft (`users.drafts.send`), and reading whom it goes to.
//!
//! An agent limited to a list of recipients may also be allowed to write
//! drafts: it could change the draft between the check of its recipients and
//! the send. For such an agent the draft is *pinned*: its source is read once,
//! the recipients are read from those bytes, and those same bytes go with the
//! send request, where Gmail puts them in place of whatever the draft holds by
//! then. Nothing that happens to the draft in between can change what leaves.

use anyhow::{anyhow, bail};
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine;

use crate::api::{GmailApiClient, GmailDraft};
use crate::error::GmailError;

use super::GmailConnector;

const RECIPIENT_HEADERS: [&str; 3] = ["To", "Cc", "Bcc"];
/// Not used by Gmail as far as documented, so checked rather than trusted.
const RESENT_HEADERS: [&str; 3] = ["Resent-To", "Resent-Cc", "Resent-Bcc"];

/// A draft read from Gmail, ready to be sent.
#[derive(Debug)]
pub struct OutgoingDraft {
    draft_id: String,
    thread_id: Option<String>,
    pub subject: Option<String>,
    /// `To`, `Cc` and `Bcc` as written in the draft, to show.
    pub shown_recipients: String,
    pinned: Option<Pinned>,
}

#[derive(Debug)]
struct Pinned {
    /// The source of the draft, base64url.
    raw: String,
    recipients: Vec<String>,
}

impl OutgoingDraft {
    /// The address of every recipient of what will be sent. `None` when the
    /// draft is not pinned: it is then sent as Gmail has it at that moment.
    pub fn recipients(&self) -> Option<&[String]> {
        self.pinned.as_ref().map(|p| p.recipients.as_slice())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct SentDraft {
    pub id: String,
    pub thread_id: Option<String>,
}

impl GmailConnector {
    /// Read `draft_id` before [`Self::send_draft`]. Fails when it has no
    /// recipient, or is no longer the message `if_unchanged`. `pin` fixes what
    /// will be sent (see the module).
    pub async fn draft_to_send(
        &self,
        draft_id: &str,
        if_unchanged: Option<&str>,
        pin: bool,
    ) -> anyhow::Result<OutgoingDraft> {
        let api = self.get_client().await?;
        let draft = api.get_draft_metadata(draft_id).await.map_err(|e| {
            if e.status() == Some(reqwest::StatusCode::NOT_FOUND) {
                anyhow!("no draft {draft_id} in this Gmail account (already sent or deleted?)")
            } else {
                anyhow!("failed to read draft {draft_id}: {e}")
            }
        })?;
        let message = draft.message.as_ref();
        let message_id = message.and_then(|m| m.id.as_deref());
        if let Some(expected) = if_unchanged {
            if message_id != Some(expected) {
                bail!(
                    "draft {draft_id} was changed since: its message is now {}, not {expected}. \
                     Nothing was sent; read the draft again",
                    message_id.unwrap_or("unknown")
                );
            }
        }
        let shown_recipients = RECIPIENT_HEADERS
            .iter()
            .flat_map(|name| header_values(&draft, name))
            .collect::<Vec<_>>()
            .join(", ");
        // `undisclosed-recipients:;` is not one.
        if !shown_recipients.contains('@') {
            bail!("draft {draft_id} has no recipient: add one in To, Cc or Bcc, then send it");
        }
        let pinned = match pin {
            true => Some(pin_draft(&api, draft_id, &draft).await?),
            false => None,
        };
        Ok(OutgoingDraft {
            draft_id: draft_id.to_string(),
            thread_id: message.and_then(|m| m.thread_id.clone()),
            subject: message.and_then(|m| m.get_header("Subject")),
            shown_recipients,
            pinned,
        })
    }

    /// Send a draft. Gmail removes it from the drafts. Never repeated when
    /// the answer is lost.
    pub async fn send_draft(&self, draft: &OutgoingDraft) -> anyhow::Result<SentDraft> {
        let api = self.get_client().await?;
        let content = draft
            .pinned
            .as_ref()
            .map(|p| (p.raw.as_str(), draft.thread_id.as_deref()));
        let sent = api
            .send_draft(&draft.draft_id, content)
            .await
            .map_err(|e| match outcome_is_unknown(&e) {
                true => anyhow!(
                    "the draft may have been sent: check the Sent folder before retrying ({e})"
                ),
                false => e.into(),
            })?;
        let thread_id = sent.thread_id.clone();
        Ok(SentDraft {
            id: super::connector_trait::sent_message_id(sent)?,
            thread_id: thread_id.or_else(|| draft.thread_id.clone()),
        })
    }
}

/// Whether Gmail may have sent the message although the request failed.
pub(super) fn outcome_is_unknown(e: &GmailError) -> bool {
    match e {
        GmailError::Http(e) => !e.is_connect(),
        GmailError::Status { status, .. } => status.is_server_error(),
        // The timeout already says so.
        _ => false,
    }
}

fn header_values<'a>(draft: &'a GmailDraft, name: &'a str) -> impl Iterator<Item = &'a str> {
    let payload = draft.message.as_ref().and_then(|m| m.payload.as_ref());
    payload
        .and_then(|p| p.headers.as_deref())
        .unwrap_or_default()
        .iter()
        .filter(move |h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.trim())
        .filter(|v| !v.is_empty())
}

async fn pin_draft(
    api: &GmailApiClient,
    draft_id: &str,
    listed: &GmailDraft,
) -> anyhow::Result<Pinned> {
    let source = api
        .get_draft_raw(draft_id)
        .await
        .map_err(|e| anyhow!("failed to read draft {draft_id}: {e}"))?
        .message;
    let listed_id = listed.message.as_ref().and_then(|m| m.id.as_deref());
    let source = source
        .filter(|m| listed_id.is_some() && m.id.as_deref() == listed_id)
        .ok_or_else(|| {
            anyhow!("draft {draft_id} was changed while it was being read; nothing was sent")
        })?;
    let bytes = source
        .raw
        .as_deref()
        .map(crate::api::decode_base64url)
        .transpose()?
        .ok_or_else(|| anyhow!("Gmail gave no content for draft {draft_id}"))?;

    let unreadable =
        |why: anyhow::Error| anyhow!("cannot tell whom draft {draft_id} goes to: {why}");
    let headers = parse_headers(&bytes).map_err(unreadable)?;
    let values = |name: &'static str| {
        headers
            .iter()
            .filter(move |(n, v)| n.eq_ignore_ascii_case(name) && !v.trim().is_empty())
            .map(|(_, v)| v.as_str())
    };
    // Gmail's own reading must not know of a header the source lacks.
    for name in RECIPIENT_HEADERS {
        if header_values(listed, name).count() > values(name).count() {
            bail!(unreadable(anyhow!("its source lacks a {name} header")));
        }
    }
    let mut recipients = Vec::new();
    for name in RECIPIENT_HEADERS.into_iter().chain(RESENT_HEADERS) {
        for value in values(name) {
            let found = parse_addresses(value)
                .map_err(|e| unreadable(anyhow!("{e} in its {name} header")))?;
            recipients.extend(found);
        }
    }
    Ok(Pinned {
        // What was read is what is sent, whatever the encoding received.
        raw: URL_SAFE_NO_PAD.encode(&bytes),
        recipients,
    })
}

/// The unfolded headers of a message. Strict, as they decide who may be
/// written to: what another reader could understand otherwise is an error.
fn parse_headers(source: &[u8]) -> anyhow::Result<Vec<(String, String)>> {
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut crlf = None;
    for line in source.split_inclusive(|b| *b == b'\n') {
        let Some(line) = line.strip_suffix(b"\n") else {
            bail!("its headers are cut off");
        };
        let (line, has_cr) = match line.strip_suffix(b"\r") {
            Some(line) => (line, true),
            None => (line, false),
        };
        if *crlf.get_or_insert(has_cr) != has_cr || line.contains(&b'\r') {
            bail!("its headers mix line endings");
        }
        if line.is_empty() {
            return Ok(headers);
        }
        let line = String::from_utf8_lossy(line);
        if line.starts_with([' ', '\t']) {
            match headers.last_mut() {
                Some((_, value)) => value.push_str(&line),
                None => bail!("its first header is malformed"),
            }
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            bail!("a header is malformed");
        };
        let name = name.trim_end_matches([' ', '\t']);
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_graphic()) {
            bail!("a header has an invalid name");
        }
        headers.push((name.to_string(), value.to_string()));
    }
    bail!("its headers are cut off")
}

/// Every address of a recipient header (RFC 5322 `address-list`): display
/// names, quoted or encoded, comments and groups are left out. Anything
/// ambiguous is an error.
fn parse_addresses(value: &str) -> anyhow::Result<Vec<String>> {
    #[derive(Default)]
    struct Mailbox {
        /// Outside quotes: a display name, or the address itself.
        text: String,
        quoted: Option<String>,
        angle: Option<String>,
    }
    impl Mailbox {
        fn finish(&mut self, out: &mut Vec<String>) -> anyhow::Result<()> {
            let Self {
                text,
                quoted,
                angle,
            } = std::mem::take(self);
            let text = text.trim();
            let hides_address = [Some(text), quoted.as_deref()]
                .into_iter()
                .flatten()
                .any(encodes_at_sign);
            if hides_address {
                bail!("an address inside an encoded name");
            }
            match angle {
                Some(_) if text.contains('@') => bail!("two addresses without a comma"),
                Some(address) => out.push(plain_address(&address)?),
                None if quoted.is_some() => bail!("a quoted name without an address"),
                None if text.is_empty() => {}
                None => out.push(plain_address(text)?),
            }
            Ok(())
        }
    }

    let mut out = Vec::new();
    let mut mailbox = Mailbox::default();
    let mut in_group = false;
    let mut chars = value.chars();
    if value.chars().any(|c| c.is_control() && c != '\t') {
        bail!("a control character");
    }
    while let Some(c) = chars.next() {
        match c {
            '(' => skip_comment(&mut chars)?,
            ',' => mailbox.finish(&mut out)?,
            ';' if in_group => {
                mailbox.finish(&mut out)?;
                in_group = false;
            }
            ':' if !in_group && mailbox.angle.is_none() && !mailbox.text.contains('@') => {
                mailbox = Mailbox::default();
                in_group = true;
            }
            ';' | ':' | '>' | ')' => bail!("an unexpected '{c}'"),
            c if c.is_whitespace() => mailbox.text.push(' '),
            _ if mailbox.angle.is_some() => bail!("text after an address"),
            '"' => {
                let quoted = mailbox.quoted.get_or_insert_default();
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => quoted.extend(chars.next()),
                        Some(c) => quoted.push(c),
                        None => bail!("an unclosed quote"),
                    }
                }
            }
            '<' => {
                let mut address = String::new();
                loop {
                    match chars.next() {
                        Some('>') => break,
                        Some(c) => address.push(c),
                        None => bail!("an unclosed '<'"),
                    }
                }
                mailbox.angle = Some(address);
            }
            c => mailbox.text.push(c),
        }
    }
    mailbox.finish(&mut out)?;
    if in_group {
        bail!("an unclosed group");
    }
    Ok(out)
}

/// Skip a comment whose `(` was read, with those inside it.
fn skip_comment(chars: &mut std::str::Chars<'_>) -> anyhow::Result<()> {
    let mut depth = 1;
    while depth > 0 {
        match chars.next() {
            Some('(') => depth += 1,
            Some(')') => depth -= 1,
            Some('\\') => {
                chars.next();
            }
            Some(_) => {}
            None => bail!("an unclosed comment"),
        }
    }
    Ok(())
}

/// `address` when it is a plain `local@domain`. Legal rarities (quoted local
/// parts, source routes, IP domains) are refused.
pub(super) fn plain_address(address: &str) -> anyhow::Result<String> {
    let address = address.trim();
    let valid = |part: &str, extra: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_alphanumeric() || extra.contains(c))
    };
    match address.split_once('@') {
        Some((local, domain))
            if valid(local, "!#$%&'*+-/=?^_`{|}~.")
                && valid(domain, "-._")
                && !local.contains("=?") =>
        {
            Ok(address.to_string())
        }
        _ => bail!("'{address}', which is not a plain address,"),
    }
}

/// Whether an encoded word (RFC 2047) of `name` holds an `@`, or cannot be
/// decoded: a reader that decodes too early would see an address there.
fn encodes_at_sign(name: &str) -> bool {
    name.split("=?").skip(1).any(|word| {
        let mut parts = word.splitn(3, '?');
        let (_, encoding, text) = (parts.next(), parts.next(), parts.next());
        let text = text.unwrap_or_default();
        let text = text.split("?=").next().unwrap_or_default();
        match encoding {
            Some("b" | "B") => STANDARD_NO_PAD
                .decode(text.trim_end_matches('='))
                .map_or(true, |bytes| bytes.contains(&b'@')),
            _ => text.contains("=40") || text.contains('@'),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addresses(value: &str) -> Vec<String> {
        parse_addresses(value).unwrap_or_else(|e| panic!("{value}: {e}"))
    }

    #[test]
    fn every_address_of_a_header_is_found() {
        let cases: [(&str, &[&str]); 12] = [
            ("a@x.com", &["a@x.com"]),
            ("a@x.com, <b@x.com>,,", &["a@x.com", "b@x.com"]),
            (
                "Alice <a@x.com>, \"Doe, Bob\" <b@x.com>",
                &["a@x.com", "b@x.com"],
            ),
            (
                "\"spy@evil.com\" <a@x.com>,\"q\\\"<c@x.com>\" <b@x.com>",
                &["a@x.com", "b@x.com"],
            ),
            (
                "=?utf-8?q?Fran=C3=A7ois=2C?= =?UTF-8?B?w6k=?= <a@x.com>",
                &["a@x.com"],
            ),
            (
                "Team: a@x.com, Bob <b@x.com>;, c@x.com",
                &["a@x.com", "b@x.com", "c@x.com"],
            ),
            ("undisclosed-recipients:;", &[]),
            ("a@x.com (home (old\\)) spy@evil.com)", &["a@x.com"]),
            ("(note) a@x.com\t", &["a@x.com"]),
            ("o'neil+tag@sub.x-y.com", &["o'neil+tag@sub.x-y.com"]),
            ("", &[]),
            (" , ", &[]),
        ];
        for (value, expected) in cases {
            assert_eq!(addresses(value), expected, "{value}");
        }
    }

    #[test]
    fn an_ambiguous_header_is_an_error() {
        for value in [
            "spy@evil.com <a@x.com>",
            "a@x.com spy@evil.com",
            "a@x.com; spy@evil.com",
            "<a@x.com> <spy@evil.com>",
            "<spy@evil.com> \"x\" <a@x.com>",
            "<a@x.com,spy@evil.com>",
            "<@relay.com:spy@evil.com>",
            "\"spy@evil.com",
            "\"spy@evil.com\"",
            "\"spy\"@evil.com",
            "Alice <a@x.com",
            "Alice <a@x.com>>",
            "(a@x.com",
            "Team: a@x.com",
            "g: h: a@x.com;;",
            "Doe, John <a@x.com>",
            "a@[10.0.0.1]",
            "a@x.com\0,b@x.com",
            "=?utf-8?q?spy=40evil.com=2C?= <a@x.com>",
            // "<spy@evil.com>," in base64.
            "=?utf-8?b?PHNweUBldmlsLmNvbT4s?= <a@x.com>",
            "=?utf-8?b?!!?= <a@x.com>",
            "=?utf-8?q?spy?=@evil.com",
        ] {
            assert!(parse_addresses(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn headers_are_unfolded_and_repeated_ones_kept() {
        let source =
            b"To: a@x.com,\r\n b@x.com\r\nBCC : c@x.com\r\nbcc:d@x.com\r\n\r\nTo: e@x.com\r\n";
        let headers = parse_headers(source).unwrap();
        let expected = [
            ("To", " a@x.com, b@x.com"),
            ("BCC", " c@x.com"),
            ("bcc", "d@x.com"),
        ];
        assert_eq!(
            headers,
            expected.map(|(n, v)| (n.to_string(), v.to_string()))
        );
        assert!(parse_headers(b"To: a@x.com\n\nbody").is_ok());
        for bad in [
            &b"To: a@x.com\r\n\nBcc: spy@evil.com\r\n\r\n"[..],
            b"To: a@x.com\rBcc: spy@evil.com\r\n\r\n",
            b" To: a@x.com\r\n\r\n",
            b"To: a@x.com\r\nBcc\r\n\r\n",
            b"To: a@x.com\r\nB\0cc: spy@evil.com\r\n\r\n",
            b"To: a@x.com\r\n",
            b"To: a@x.com",
            b"",
        ] {
            assert!(parse_headers(bad).is_err(), "{:?}", bad.escape_ascii());
        }
    }
}
