use anyhow::Context;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;

/// Bytes of UTF-8 per encoded-word: 39 bytes are 52 base64 characters, so a
/// word is 64 characters and `Subject: ` plus the first word stays within the
/// 76-character line limit of RFC 2047.
const ENCODED_WORD_BYTES: usize = 39;

/// RFC 2047 encode a header value if it contains non-ASCII characters.
///
/// Long values are split into several encoded-words, cut on character
/// boundaries and folded onto continuation lines (RFC 2047 §2 caps a word at
/// 75 characters); decoders join adjacent encoded-words back without spaces.
pub fn encode_rfc2047(value: &str) -> String {
    if value.is_ascii() {
        return value.to_string();
    }
    let mut words = Vec::new();
    let mut start = 0;
    let mut end = 0;
    for (i, c) in value.char_indices() {
        let next = i + c.len_utf8();
        if next - start > ENCODED_WORD_BYTES && end > start {
            words.push(&value[start..end]);
            start = end;
        }
        end = next;
    }
    words.push(&value[start..]);
    words
        .into_iter()
        .map(|w| format!("=?UTF-8?B?{}?=", STANDARD.encode(w.as_bytes())))
        .collect::<Vec<_>>()
        .join("\r\n ")
}

/// RFC 5322 "specials" that force a display name into a quoted string.
fn needs_quoting(name: &str) -> bool {
    name.chars().any(|c| {
        matches!(
            c,
            '(' | ')' | '<' | '>' | '[' | ']' | ':' | ';' | '@' | '\\' | ',' | '.' | '"'
        )
    })
}

/// Addressing headers for an outgoing RFC 2822 message.
///
/// `cc` / `bcc` are optional comma-separated address lists. They are emitted
/// immediately after `To` and before `Subject` / MIME headers so Gmail honors them.
#[derive(Debug, Clone, Copy, Default)]
pub struct ComposeRecipients<'a> {
    pub to: &'a str,
    pub cc: Option<&'a str>,
    pub bcc: Option<&'a str>,
}

impl<'a> ComposeRecipients<'a> {
    pub fn to_only(to: &'a str) -> Self {
        Self {
            to,
            cc: None,
            bcc: None,
        }
    }
}

/// Addressing for draft create: `to` may be omitted when `--reply-to` derives recipients.
#[derive(Debug, Clone, Copy, Default)]
pub struct DraftRecipients<'a> {
    pub to: Option<&'a str>,
    pub cc: Option<&'a str>,
    pub bcc: Option<&'a str>,
}

/// Reject CR/LF and other ASCII controls so address fields cannot inject headers.
fn reject_header_injection(field: &str, value: &str) -> anyhow::Result<()> {
    if value.bytes().any(|b| b.is_ascii_control()) {
        anyhow::bail!(
            "invalid {field}: address fields must not contain control characters (e.g. CR/LF)"
        );
    }
    Ok(())
}

/// Validate a free-text header value (Subject, In-Reply-To, References, an
/// attachment's MIME type) and return it ready to be written.
///
/// A CR or LF would end the header and start a new one: a subject such as
/// `"Hello\r\nBcc: x@evil"` (typically produced by an agent summarising
/// untrusted mail) would add a hidden recipient. Every control character is
/// rejected except tab, then non-ASCII text is RFC 2047-encoded.
fn header_value(field: &str, value: &str) -> anyhow::Result<String> {
    // A tab is ordinary header whitespace (and survives unfolding); it cannot
    // end the header line.
    if value.chars().any(|c| c.is_control() && c != '\t') {
        anyhow::bail!(
            "invalid {field}: header values must not contain control characters (e.g. CR/LF)"
        );
    }
    Ok(encode_rfc2047(value))
}

/// Append the threading headers after validating them.
fn push_threading_headers(
    headers: &mut String,
    in_reply_to: Option<&str>,
    references: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(irt) = in_reply_to {
        headers.push_str(&format!(
            "In-Reply-To: {}\r\n",
            header_value("In-Reply-To", irt)?
        ));
    }
    if let Some(refs) = references {
        headers.push_str(&format!(
            "References: {}\r\n",
            header_value("References", refs)?
        ));
    }
    Ok(())
}

/// Splits a comma-separated RFC 5322 address list at top-level commas,
/// treating commas inside a double-quoted display name as part of that name
/// (e.g. `"Le Fèvre, Zoé" <j@x.com>, Bob <b@x.com>`). A `\"` inside quotes
/// does not end them.
pub(super) fn split_address_list(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0;
    for (i, c) in value.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                let part = value[start..i].trim();
                if !part.is_empty() {
                    parts.push(part);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = value[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

/// The display name and the address of one `Name <address>` entry: the
/// address is between the last `<` and the `>` that ends the entry, and all
/// that precedes it is the name. `None` for a bare address.
///
/// Both the headers void writes and the recipients the agent allow-lists
/// check come from here: whatever a name looks like
/// (`"É <victim@z.com>" <x@y.com>`), mail goes to the address checked.
fn split_mailbox(entry: &str) -> Option<(&str, &str)> {
    let (name, address) = entry.trim().strip_suffix('>')?.rsplit_once('<')?;
    Some((name.trim(), address.trim()))
}

/// The address of an entry given to a compose function: what is between the
/// brackets, or the whole entry.
pub fn mailbox_address(entry: &str) -> &str {
    split_mailbox(entry).map_or(entry.trim(), |(_, address)| address)
}

/// The text of a quoted string, `None` when `name` is not exactly one.
fn unquote(name: &str) -> Option<String> {
    let inner = name.strip_prefix('"')?.strip_suffix('"')?;
    let mut text = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return None,
            '\\' => text.push(chars.next()?),
            c => text.push(c),
        }
    }
    Some(text)
}

/// One address entry as written in a header. The display name is RFC
/// 2047-encoded when it is not ASCII, and quoted when it needs to be, so it
/// can never be read as another address. A bare address passes through
/// unchanged. Header values are otherwise limited to US-ASCII (RFC 2822), so a
/// raw non-ASCII display name written straight into a header is only valid
/// UTF-8 by convention: a strict receiver may reinterpret those bytes as
/// Latin-1, mangling accented names (e.g. "Maître" -> "MaÃ®tre").
fn encode_address_entry(entry: &str) -> String {
    let entry = entry.trim();
    match split_mailbox(entry) {
        Some(("", address)) => format!("<{address}>"),
        Some((name, address)) => {
            let quoted = unquote(name);
            let text = quoted.as_deref().unwrap_or(name);
            let name = if !text.is_ascii() {
                // An encoded-word cannot sit inside quotes; it stands alone.
                encode_rfc2047(text)
            } else if quoted.is_none() && needs_quoting(name) {
                // `J. Doe <j@x>` would not parse as one mailbox unquoted.
                let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\"")
            } else {
                name.to_string()
            };
            format!("{name} <{address}>")
        }
        // A bare internationalised address (EAI): encoding it as a display
        // name would leave the header without any address. Gmail accepts
        // UTF-8 addresses as they are.
        None if entry.contains('@') => entry.to_string(),
        None if !entry.is_ascii() => encode_rfc2047(entry),
        None => entry.to_string(),
    }
}

/// RFC 2047-encodes every display name in a comma-separated address list.
fn encode_address_list(value: &str) -> String {
    split_address_list(value)
        .into_iter()
        .map(encode_address_entry)
        .collect::<Vec<_>>()
        .join(", ")
}

fn push_address_headers(
    headers: &mut String,
    recipients: ComposeRecipients<'_>,
) -> anyhow::Result<()> {
    reject_header_injection("To", recipients.to)?;
    headers.push_str(&format!("To: {}\r\n", encode_address_list(recipients.to)));
    if let Some(cc) = recipients.cc.map(str::trim).filter(|s| !s.is_empty()) {
        reject_header_injection("Cc", cc)?;
        headers.push_str(&format!("Cc: {}\r\n", encode_address_list(cc)));
    }
    if let Some(bcc) = recipients.bcc.map(str::trim).filter(|s| !s.is_empty()) {
        reject_header_injection("Bcc", bcc)?;
        headers.push_str(&format!("Bcc: {}\r\n", encode_address_list(bcc)));
    }
    Ok(())
}

pub fn compose_rfc2822(
    to: &str,
    subject: &str,
    body: &str,
    in_reply_to: Option<&str>,
    references: Option<&str>,
) -> anyhow::Result<String> {
    compose_rfc2822_ex(
        ComposeRecipients::to_only(to),
        subject,
        body,
        in_reply_to,
        references,
        None,
    )
}

/// Like [`compose_rfc2822`], but accepts Cc/Bcc and optional forced HTML handling.
pub fn compose_rfc2822_ex(
    recipients: ComposeRecipients<'_>,
    subject: &str,
    body: &str,
    in_reply_to: Option<&str>,
    references: Option<&str>,
    body_is_html: Option<bool>,
) -> anyhow::Result<String> {
    let subject = header_value("Subject", subject)?;

    let is_html = body_is_html.unwrap_or_else(|| looks_like_html_for_compose(body));

    let mut headers = String::new();
    push_address_headers(&mut headers, recipients)?;
    headers.push_str(&format!("Subject: {subject}\r\nMIME-Version: 1.0\r\n"));
    push_threading_headers(&mut headers, in_reply_to, references)?;
    headers.push_str(&body_entity(body, is_html));
    Ok(headers)
}

/// The MIME entity (its headers, a blank line, its content) for a message
/// body. HTML goes out as `text/html`. Plain text goes out as
/// `multipart/alternative`: the text itself as `text/plain`, plus an
/// HTML-escaped copy, so `<jean@example.com>` or `a < b && c > d` read the
/// same in every client instead of being parsed as markup.
fn body_entity(body: &str, is_html: bool) -> String {
    const ALT_BOUNDARY: &str = "void_alt_001";
    if is_html {
        return format!(
            "Content-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
            wrap_base64(body.as_bytes())
        );
    }
    let text = body.replace("\r\n", "\n").replace('\n', "\r\n");
    format!(
        "Content-Type: multipart/alternative; boundary=\"{ALT_BOUNDARY}\"\r\n\r\n\
         --{ALT_BOUNDARY}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n\
         --{ALT_BOUNDARY}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n\
         --{ALT_BOUNDARY}--",
        wrap_base64(text.as_bytes()),
        wrap_base64(plain_text_to_html(body).as_bytes())
    )
}

pub fn compose_rfc2822_with_attachment(
    recipients: ComposeRecipients<'_>,
    subject: &str,
    body: &str,
    file_path: &std::path::Path,
    mime_type: Option<&str>,
    in_reply_to: Option<&str>,
    references: Option<&str>,
) -> anyhow::Result<String> {
    let attachment = OutgoingAttachment::from_path(file_path, mime_type)?;
    compose_rfc2822_with_attachments(
        recipients,
        subject,
        body,
        std::slice::from_ref(&attachment),
        in_reply_to,
        references,
    )
}

/// Largest total of the attachments of one email: Gmail's limit is 25 MB.
pub const MAX_ATTACHMENTS_BYTES: u64 = 25_000_000;

/// Read the files of a message to send.
pub(super) fn attachments_of(
    content: &void_core::models::MessageContent,
) -> anyhow::Result<Vec<OutgoingAttachment>> {
    content
        .files()
        .iter()
        .map(|f| OutgoingAttachment::from_path(&f.path, f.mime_type.as_deref()))
        .collect()
}

/// An attachment held in memory, ready to be embedded in an outgoing message.
#[derive(Debug, Clone)]
pub struct OutgoingAttachment {
    pub filename: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

impl OutgoingAttachment {
    pub fn from_path(file_path: &std::path::Path, mime_type: Option<&str>) -> anyhow::Result<Self> {
        let data = std::fs::read(file_path)
            .with_context(|| format!("failed to read file {}", file_path.display()))?;
        let filename = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment")
            .to_string();
        Ok(Self {
            filename,
            mime_type: match mime_type {
                Some(given) => given.to_string(),
                None => mime_guess::from_path(file_path)
                    .first_or_octet_stream()
                    .to_string(),
            },
            data,
        })
    }
}

/// Compose a `multipart/mixed` message with an HTML body and any number of
/// attachments. With no attachments this is [`compose_rfc2822_ex`].
pub fn compose_rfc2822_with_attachments(
    recipients: ComposeRecipients<'_>,
    subject: &str,
    body: &str,
    attachments: &[OutgoingAttachment],
    in_reply_to: Option<&str>,
    references: Option<&str>,
) -> anyhow::Result<String> {
    compose_with_attachments_ex(
        recipients,
        subject,
        body,
        attachments,
        in_reply_to,
        references,
        None,
    )
}

/// [`compose_rfc2822_with_attachments`] with forced HTML handling, as
/// [`compose_rfc2822_ex`] has.
pub(super) fn compose_with_attachments_ex(
    recipients: ComposeRecipients<'_>,
    subject: &str,
    body: &str,
    attachments: &[OutgoingAttachment],
    in_reply_to: Option<&str>,
    references: Option<&str>,
    body_is_html: Option<bool>,
) -> anyhow::Result<String> {
    if attachments.is_empty() {
        return compose_rfc2822_ex(
            recipients,
            subject,
            body,
            in_reply_to,
            references,
            body_is_html,
        );
    }

    const BOUNDARY: &str = "void_boundary_001";

    let subject = header_value("Subject", subject)?;
    let mut headers = String::new();
    push_address_headers(&mut headers, recipients)?;
    headers.push_str(&format!(
        "Subject: {subject}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"{BOUNDARY}\"\r\n"
    ));
    push_threading_headers(&mut headers, in_reply_to, references)?;
    headers.push_str("\r\n");

    let is_html = body_is_html.unwrap_or_else(|| looks_like_html_for_compose(body));
    let mut raw = format!(
        "{headers}--{BOUNDARY}\r\n{}\r\n",
        body_entity(body, is_html)
    );
    for att in attachments {
        // Filenames can come from an existing Gmail draft: keep them out of
        // the header syntax.
        let filename: String = att
            .filename
            .chars()
            .map(|c| if c == '"' || c.is_control() { '_' } else { c })
            .collect();
        let mime = attachment_mime_type(&att.mime_type)?;
        let (name_param, filename_param) = filename_params(&filename);
        raw.push_str(&format!(
            "--{BOUNDARY}\r\nContent-Type: {mime}; {name_param}\r\nContent-Disposition: attachment; {filename_param}\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n",
            wrap_base64(&att.data)
        ));
    }
    raw.push_str(&format!("--{BOUNDARY}--"));
    Ok(raw)
}

/// `name=` / `filename=` parameters for an attachment. A non-ASCII name gets
/// an ASCII fallback plus the RFC 2231 form (`filename*=UTF-8''caf%C3%A9.pdf`)
/// instead of raw UTF-8 bytes in the header.
fn filename_params(filename: &str) -> (String, String) {
    if filename.is_ascii() {
        return (
            format!("name=\"{filename}\""),
            format!("filename=\"{filename}\""),
        );
    }
    let fallback: String = filename
        .chars()
        .map(|c| if c.is_ascii() { c } else { '_' })
        .collect();
    let encoded: String = filename
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    (
        format!("name=\"{fallback}\"; name*=UTF-8''{encoded}"),
        format!("filename=\"{fallback}\"; filename*=UTF-8''{encoded}"),
    )
}

/// An attachment's MIME type, which comes from `--mime-type` or from Gmail:
/// it must be a bare `type/subtype`, nothing that could extend the header.
fn attachment_mime_type(mime: &str) -> anyhow::Result<&str> {
    let valid = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
    };
    match mime.split_once('/') {
        Some((top, sub)) if valid(top) && valid(sub) => Ok(mime),
        _ => anyhow::bail!("invalid attachment MIME type {mime:?}: expected type/subtype"),
    }
}

/// Standard base64 wrapped at 76 columns with CRLF, as MIME requires.
fn wrap_base64(bytes: &[u8]) -> String {
    STANDARD
        .encode(bytes)
        .as_bytes()
        .chunks(76)
        // STANDARD base64 alphabet is ASCII, so each chunk is valid UTF-8.
        .map(|c| std::str::from_utf8(c).expect("base64 output is ASCII"))
        .collect::<Vec<_>>()
        .join("\r\n")
}

pub fn parse_email_address(from: &str) -> String {
    // The last `<`: a quoted display name may hold one too, and must not be
    // taken for the address.
    if let Some(start) = from.rfind('<') {
        from[start + 1..].trim_end_matches('>').trim().to_string()
    } else {
        from.trim().to_string()
    }
}

pub fn parse_email_name(from: &str) -> String {
    if let Some(start) = from.rfind('<') {
        from[..start].trim().trim_matches('"').to_string()
    } else {
        from.to_string()
    }
}

fn escape_html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn plain_text_to_html(text: &str) -> String {
    escape_html_text(text)
        .replace("\r\n", "<br>\n")
        .replace('\n', "<br>\n")
}

/// Build a forwarded-message body. Returns `(body, is_html)` for [`compose_rfc2822_ex`].
pub fn build_forward_body(
    comment: Option<&str>,
    orig_from: &str,
    orig_date: &str,
    orig_subject: &str,
    orig_to: &str,
    html_body: Option<&str>,
    text_body: Option<&str>,
) -> (String, bool) {
    if let Some(html) = html_body.filter(|s| !s.is_empty()) {
        let mut body = String::new();
        if let Some(c) = comment {
            if looks_like_html_for_compose(c) {
                body.push_str(c);
            } else {
                body.push_str(&format!("<div dir=\"ltr\">{}</div>", plain_text_to_html(c)));
            }
            body.push_str("<br><br>");
        }
        body.push_str("<div class=\"gmail_quote\">");
        body.push_str("<div dir=\"ltr\" class=\"gmail_attr\">");
        body.push_str("---------- Forwarded message ---------<br>");
        body.push_str(&format!("From: {}<br>", escape_html_text(orig_from)));
        body.push_str(&format!("Date: {}<br>", escape_html_text(orig_date)));
        body.push_str(&format!("Subject: {}<br>", escape_html_text(orig_subject)));
        body.push_str(&format!("To: {}<br>", escape_html_text(orig_to)));
        body.push_str("</div><br>");
        body.push_str(html);
        body.push_str("</div>");
        (body, true)
    } else {
        let mut body = String::new();
        if let Some(c) = comment {
            body.push_str(c);
            body.push_str("\r\n\r\n");
        }
        body.push_str("---------- Forwarded message ---------\r\n");
        body.push_str(&format!("From: {orig_from}\r\n"));
        body.push_str(&format!("Date: {orig_date}\r\n"));
        body.push_str(&format!("Subject: {orig_subject}\r\n"));
        body.push_str(&format!("To: {orig_to}\r\n"));
        body.push_str("\r\n");
        body.push_str(text_body.unwrap_or(""));
        (body, false)
    }
}

/// Heuristic for whether a synced message body should be treated as HTML.
///
/// Used on the sync/display path (`html_to_markdown` vs store verbatim). Keeps a
/// stricter check than compose so bare `<br>` / `<a>` in plain-text MIME parts
/// are not re-parsed as HTML.
pub fn looks_like_html(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<!DOCTYPE")
        || trimmed.starts_with("<!doctype")
        || trimmed.starts_with("<html")
        || trimmed.starts_with("<HTML")
        || (trimmed.contains("<div") && trimmed.contains("</div>"))
        || (trimmed.contains("<table") && trimmed.contains("</table>"))
        || (trimmed.contains("<body") && trimmed.contains("</body>"))
}

/// Heuristic for whether an outgoing body should be treated as HTML when composing.
///
/// Extends [`looks_like_html`] with bare `<br>` / `<a>` detection so draft bodies
/// and signature append skip newline→`<br>` conversion on already-HTML fragments.
pub fn looks_like_html_for_compose(text: &str) -> bool {
    if looks_like_html(text) {
        return true;
    }
    let trimmed = text.trim_start();
    // Draft bodies often use <br> / anchors without a wrapping <div>/<html>.
    trimmed.contains("<br")
        || trimmed.contains("<BR")
        || (trimmed.contains("<a ") && trimmed.contains("</a>"))
}

/// Whether to append a Gmail HTML signature when composing an outgoing message
/// (draft create/update, send, reply, or forward).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ComposeSignature<'a> {
    /// Do not append a signature.
    #[default]
    None,
    /// Append the account default/primary send-as signature.
    Default,
    /// Append the signature for a specific send-as alias.
    From(&'a str),
}

impl<'a> ComposeSignature<'a> {
    /// Build from CLI `--signature` / `--signature-from` flags.
    pub fn from_flags(enabled: bool, from: Option<&'a str>) -> Self {
        if !enabled {
            Self::None
        } else if let Some(email) = from {
            Self::From(email)
        } else {
            Self::Default
        }
    }

    /// Send-as email for [`GmailApiClient::resolve_signature`](crate::api::GmailApiClient::resolve_signature),
    /// or `None` for the account default/primary. Only meaningful when this is not [`Self::None`].
    pub fn send_as_email(self) -> Option<&'a str> {
        match self {
            Self::None | Self::Default => None,
            Self::From(email) => Some(email),
        }
    }
}

/// Append a Gmail HTML signature to a message body.
///
/// Plain-text bodies are converted to HTML first so the signature renders correctly
/// (Gmail API compose paths do not auto-inject account signatures).
///
/// Not idempotent: if `body` already ends with a `gmail_signature` block, calling
/// again duplicates it. Callers should pass the message body without a signature.
pub fn append_gmail_signature(body: &str, signature_html: &str) -> String {
    let signature_html = signature_html.trim();
    if signature_html.is_empty() {
        return body.to_string();
    }

    let body_html = if looks_like_html_for_compose(body) {
        body.to_string()
    } else {
        plain_text_to_html(body)
    };

    format!(
        "{body_html}<br><br><div class=\"gmail_signature\" data-smartmail=\"gmail_signature\">{signature_html}</div>"
    )
}

/// Insert a Gmail signature into a forward body.
///
/// When the body already contains a `gmail_quote` block, the signature is placed
/// between the optional comment and the quote (matching Gmail UI). Otherwise the
/// signature is appended at the end. Plain-text forwards are converted to HTML.
pub fn apply_signature_to_forward(
    body: &str,
    is_html: bool,
    signature_html: &str,
) -> (String, bool) {
    let signature_html = signature_html.trim();
    if signature_html.is_empty() {
        return (body.to_string(), is_html);
    }

    let marker = "<div class=\"gmail_quote\">";
    if is_html {
        if let Some(idx) = body.find(marker) {
            let sig_block = format!(
                "<br><br><div class=\"gmail_signature\" data-smartmail=\"gmail_signature\">{signature_html}</div><br>"
            );
            let mut out = String::with_capacity(body.len() + sig_block.len());
            out.push_str(&body[..idx]);
            out.push_str(&sig_block);
            out.push_str(&body[idx..]);
            return (out, true);
        }
    }

    (append_gmail_signature(body, signature_html), true)
}

pub fn html_to_markdown(html: &str) -> String {
    // html-to-markdown-rs 3.x returns a ConversionResult whose `content` holds
    // the rendered text (None only in extraction-only mode, which we don't use).
    html_to_markdown_rs::convert(html, None)
        .ok()
        .and_then(|result| result.content)
        .unwrap_or_else(|| html.to_string())
}
