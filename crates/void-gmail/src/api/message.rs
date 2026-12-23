use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

use super::types::{
    Embedding, FileAttachment, GmailMessage, MessageHeader, MessagePart, MessagePartBody,
    MessagePayload,
};
use crate::error::GmailError;

impl GmailMessage {
    pub fn get_header(&self, name: &str) -> Option<String> {
        self.payload
            .as_ref()?
            .headers
            .as_ref()?
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.clone())
    }

    /// Every value of the header `name`, in the order of the message.
    pub(crate) fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers()
            .iter()
            .filter(move |h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    pub(crate) fn headers(&self) -> &[MessageHeader] {
        let payload = self.payload.as_ref();
        payload
            .and_then(|p| p.headers.as_deref())
            .unwrap_or_default()
    }

    /// Whether the account wrote it: Gmail's `SENT` (or `DRAFT`) label. Gmail
    /// leaves `labelIds` out of a message that has none.
    pub fn is_from_me(&self) -> Option<bool> {
        self.stored_from_me.unwrap_or_else(|| {
            let labels = self.label_ids.as_deref().unwrap_or_default();
            Some(labels.iter().any(|l| l == "SENT" || l == "DRAFT"))
        })
    }

    /// When the message was received, as RFC 3339 UTC.
    ///
    /// Uses Gmail's `internalDate` (always present on API responses and on
    /// messages served from the local store), falling back to parsing the
    /// RFC 2822 `Date` header.
    pub fn timestamp_rfc3339(&self) -> Option<String> {
        let from_internal = self
            .internal_date
            .as_deref()
            .and_then(|d| d.parse::<i64>().ok())
            .and_then(chrono::DateTime::from_timestamp_millis);
        let dt = from_internal.or_else(|| {
            let header = self.get_header("Date")?;
            chrono::DateTime::parse_from_rfc2822(header.trim())
                .ok()
                .map(|d| d.with_timezone(&chrono::Utc))
        })?;
        Some(dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    }

    /// Extract the plain text body by walking the MIME tree.
    pub fn text_body(&self) -> Option<String> {
        self.body_part("text/plain")?.inline_text()
    }

    /// Extract the HTML body by walking the MIME tree.
    pub fn html_body(&self) -> Option<String> {
        self.body_part("text/html")?.inline_text()
    }

    /// The body to show: text, else HTML converted to Markdown, else the
    /// snippet (the rule sync uses for stored bodies). `text_body()` alone is
    /// `None` for HTML-only mail.
    pub fn display_body(&self) -> Option<String> {
        crate::connector::display_body(
            self.text_body(),
            self.html_body().as_deref(),
            self.snippet.as_deref(),
        )
    }

    /// Return the attachment_id for the text/plain part when data is absent (large body).
    pub fn text_body_attachment_id(&self) -> Option<String> {
        self.body_part("text/plain")?.external_attachment_id()
    }

    /// Return the attachment_id for the text/html part when data is absent (large body).
    pub fn html_body_attachment_id(&self) -> Option<String> {
        self.body_part("text/html")?.external_attachment_id()
    }

    /// `charset` of the first part of type `mime` (e.g. `iso-8859-1`), used
    /// to decode a body fetched separately as an attachment.
    pub fn body_charset(&self, mime: &str) -> Option<String> {
        self.body_part(mime)?.charset()
    }

    /// The first part of type `mime`, the root payload included.
    fn body_part(&self, mime: &str) -> Option<PartView<'_>> {
        let payload = self.payload.as_ref()?;
        let root = PartView::from(payload);
        if root.mime_type == Some(mime) {
            return Some(root);
        }
        payload
            .parts
            .as_deref()?
            .iter()
            .find_map(|p| find_part(p, mime))
    }

    /// Extract all file attachments (parts with a non-empty filename and an attachment_id).
    ///
    /// A single-part message can itself be the attachment (a bare PDF sent
    /// with no text): its root carries the filename.
    pub fn file_attachments(&self) -> Vec<FileAttachment> {
        let mut result = Vec::new();
        if let Some(payload) = &self.payload {
            collect_attachments(PartView::from(payload), &mut |_, file| {
                if !file.filename.is_empty() {
                    result.push(file);
                }
            });
        }
        result
    }

    /// The file attachments, plus the embedded files that have no name (an
    /// image known only by its `Content-ID`), each with what a client needs to
    /// resolve the `cid:` links of the HTML body.
    pub fn attachments_with_embedding(&self) -> Vec<(FileAttachment, Embedding)> {
        let mut result = Vec::new();
        if let Some(payload) = &self.payload {
            collect_attachments(PartView::from(payload), &mut |part, file| {
                let embedding = part.embedding();
                if !file.filename.is_empty() || (embedding.content_id.is_some() && !part.is_text())
                {
                    result.push((file, embedding));
                }
            });
        }
        result
    }

    /// Where the HTML body is, `None` when the message has none.
    ///
    /// Unlike [`Self::html_body`], an attached `.html` file or the HTML of an
    /// attached message is not taken for the body, and an unreadable part is
    /// an error rather than an absent one.
    pub(crate) fn html_source(&self) -> Result<Option<HtmlSource>, GmailError> {
        let Some(part) = self
            .payload
            .as_ref()
            .and_then(|p| find_html_body(PartView::from(p)))
        else {
            return Ok(None);
        };
        if let Some(data) = part.body.and_then(|b| b.data.as_deref()) {
            let bytes = decode_base64url(data)
                .map_err(|e| GmailError::Parse(format!("invalid HTML body data: {e}")))?;
            return Ok(Some(HtmlSource::Inline(decode_text(
                &bytes,
                part.charset().as_deref(),
            ))));
        }
        if let Some(attachment_id) = part.external_attachment_id() {
            return Ok(Some(HtmlSource::External {
                attachment_id,
                charset: part.charset(),
            }));
        }
        match part.body.and_then(|b| b.size) {
            Some(size) if size > 0 => Err(GmailError::Parse("HTML body has no data".into())),
            _ => Ok(Some(HtmlSource::Inline(String::new()))),
        }
    }
}

/// The HTML body of a message, as found in its MIME tree.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HtmlSource {
    /// In the message, already decoded.
    Inline(String),
    /// Too large for the message: to read with `messages.attachments.get`.
    External {
        attachment_id: String,
        charset: Option<String>,
    },
}

/// The fields of a MIME node that body decoding needs. `MessagePayload` (the
/// root) and `MessagePart` carry the same ones.
#[derive(Clone, Copy)]
struct PartView<'a> {
    mime_type: Option<&'a str>,
    filename: Option<&'a str>,
    headers: Option<&'a [MessageHeader]>,
    body: Option<&'a MessagePartBody>,
    parts: &'a [MessagePart],
}

impl<'a> From<&'a MessagePayload> for PartView<'a> {
    fn from(p: &'a MessagePayload) -> Self {
        Self {
            mime_type: p.mime_type.as_deref(),
            filename: p.filename.as_deref(),
            headers: p.headers.as_deref(),
            body: p.body.as_ref(),
            parts: p.parts.as_deref().unwrap_or_default(),
        }
    }
}

impl<'a> From<&'a MessagePart> for PartView<'a> {
    fn from(p: &'a MessagePart) -> Self {
        Self {
            mime_type: p.mime_type.as_deref(),
            filename: p.filename.as_deref(),
            headers: p.headers.as_deref(),
            body: p.body.as_ref(),
            parts: p.parts.as_deref().unwrap_or_default(),
        }
    }
}

impl PartView<'_> {
    fn inline_text(&self) -> Option<String> {
        let data = self.body?.data.as_deref()?;
        let bytes = decode_base64url(data).ok()?;
        Some(decode_text(&bytes, self.charset().as_deref()))
    }

    fn external_attachment_id(&self) -> Option<String> {
        let body = self.body?;
        if body.data.is_some() {
            return None;
        }
        body.attachment_id.clone()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers?
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    fn charset(&self) -> Option<String> {
        charset_param(self.header("Content-Type")?)
    }

    fn is_text(&self) -> bool {
        self.mime_type.is_some_and(|m| m.starts_with("text/"))
    }

    /// `inline` or `attachment`, without the parameters.
    fn disposition(&self) -> Option<&str> {
        self.header("Content-Disposition")?
            .split(';')
            .next()
            .map(str::trim)
    }

    /// A file sent with the message, not a part of what it says.
    fn is_file(&self) -> bool {
        self.filename.is_some_and(|f| !f.is_empty())
            || self.mime_type == Some("message/rfc822")
            || self
                .disposition()
                .is_some_and(|d| d.eq_ignore_ascii_case("attachment"))
    }

    fn embedding(&self) -> Embedding {
        let content_id = self
            .header("Content-ID")
            .map(|v| {
                v.trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .trim()
            })
            .filter(|v| !v.is_empty())
            .map(String::from);
        let inline = match self.disposition() {
            Some(d) => d.eq_ignore_ascii_case("inline"),
            None => content_id.is_some(),
        };
        Embedding { content_id, inline }
    }
}

/// The `text/html` part that is the body, attached files left out.
fn find_html_body(part: PartView<'_>) -> Option<PartView<'_>> {
    if part.is_file() {
        return None;
    }
    if part.mime_type == Some("text/html") {
        return Some(part);
    }
    part.parts.iter().find_map(|p| find_html_body(p.into()))
}

fn find_part<'a>(part: &'a MessagePart, mime: &str) -> Option<PartView<'a>> {
    if part.mime_type.as_deref() == Some(mime) {
        return Some(part.into());
    }
    part.parts
        .as_deref()?
        .iter()
        .find_map(|p| find_part(p, mime))
}

/// The `charset` parameter of a `Content-Type` value, unquoted.
fn charset_param(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|param| {
        let (key, value) = param.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches('"').to_string())
            .filter(|v| !v.is_empty())
    })
}

/// Decode body bytes in `charset` (the part's declared charset).
///
/// Gmail undoes the transfer encoding (base64 / quoted-printable) but keeps
/// the sender's charset, so an ISO-8859-1 or Shift-JIS part is not UTF-8.
/// Unknown or missing charsets fall back to UTF-8, lossily: a body with a
/// few bad bytes is still a body, never `None`.
pub(crate) fn decode_text(bytes: &[u8], charset: Option<&str>) -> String {
    if let Some(encoding) = charset.and_then(|c| encoding_rs::Encoding::for_label(c.as_bytes())) {
        let (text, _, _) = encoding.decode(bytes);
        return text.into_owned();
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Decode Gmail's base64url (with or without `=` padding): the one decoder
/// for bodies and attachments.
pub(crate) fn decode_base64url(data: &str) -> Result<Vec<u8>, base64::DecodeError> {
    URL_SAFE_NO_PAD.decode(data.trim_end_matches('='))
}

/// Decode a body fetched with `messages.attachments.get` (base64url), in the
/// charset of the part it belongs to.
pub fn decode_attachment_data(data: &str, charset: Option<&str>) -> Option<String> {
    let bytes = decode_base64url(data).ok()?;
    Some(decode_text(&bytes, charset))
}

/// Every part Gmail keeps as a separate attachment, in message order. A part
/// without a filename gets an empty one.
fn collect_attachments(part: PartView<'_>, out: &mut dyn FnMut(&PartView<'_>, FileAttachment)) {
    if let Some(attachment_id) = part.body.and_then(|b| b.attachment_id.clone()) {
        let file = FileAttachment {
            filename: part.filename.unwrap_or_default().to_string(),
            mime_type: part.mime_type.map(String::from),
            size: part.body.and_then(|b| b.size),
            attachment_id,
        };
        out(&part, file);
    }
    for sub in part.parts {
        collect_attachments(sub.into(), out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_part(content_type: Option<&str>, bytes: &[u8]) -> GmailMessage {
        let headers = content_type
            .map(|ct| serde_json::json!([{"name": "Content-Type", "value": ct}]))
            .unwrap_or(serde_json::json!([]));
        serde_json::from_value(serde_json::json!({
            "id": "m1",
            "payload": {"mimeType": "text/plain", "headers": headers,
                        "body": {"data": URL_SAFE_NO_PAD.encode(bytes)}}
        }))
        .unwrap()
    }

    #[test]
    fn latin1_body_is_decoded_with_its_charset() {
        let bytes = [b'c', b'a', b'f', 0xE9, b' ', b'c', b'r', 0xE8, b'm', b'e'];
        let msg = single_part(Some("text/plain; charset=ISO-8859-1"), &bytes);
        assert_eq!(msg.text_body().as_deref(), Some("café crème"));
    }

    #[test]
    fn shift_jis_body_is_decoded_with_its_quoted_charset() {
        // "日本" in Shift_JIS.
        let bytes = [0x93, 0xFA, 0x96, 0x7B];
        let msg = single_part(Some("text/plain; charset=\"Shift_JIS\""), &bytes);
        assert_eq!(msg.text_body().as_deref(), Some("日本"));
    }

    #[test]
    fn invalid_bytes_without_charset_are_decoded_lossily() {
        let msg = single_part(None, &[b'o', b'k', 0xFF]);
        assert_eq!(msg.text_body().as_deref(), Some("ok\u{FFFD}"));
    }

    #[test]
    fn nested_multipart_body_is_found() {
        let msg: GmailMessage = serde_json::from_value(serde_json::json!({
            "payload": {"mimeType": "multipart/mixed", "parts": [
                {"mimeType": "multipart/alternative", "parts": [
                    {"mimeType": "text/plain", "body": {"data": URL_SAFE_NO_PAD.encode("plain")}},
                    {"mimeType": "text/html", "body": {"data": URL_SAFE_NO_PAD.encode("<p>html</p>")}}
                ]},
                {"mimeType": "application/pdf", "filename": "a.pdf",
                 "body": {"attachmentId": "A1", "size": 3}}
            ]}
        }))
        .unwrap();
        assert_eq!(msg.text_body().as_deref(), Some("plain"));
        assert_eq!(msg.html_body().as_deref(), Some("<p>html</p>"));
        assert_eq!(msg.file_attachments().len(), 1);
    }

    #[test]
    fn display_body_falls_back_to_html_then_snippet() {
        let html_only: GmailMessage = serde_json::from_value(serde_json::json!({
            "id": "m1", "snippet": "snip",
            "payload": {"mimeType": "text/html",
                        "body": {"data": URL_SAFE_NO_PAD.encode("<p>Your invoice is ready</p>")}}
        }))
        .unwrap();
        assert_eq!(html_only.text_body(), None);
        assert_eq!(
            html_only.display_body().as_deref().map(str::trim),
            Some("Your invoice is ready")
        );
        let empty: GmailMessage =
            serde_json::from_value(serde_json::json!({"id": "m2", "snippet": "snip"})).unwrap();
        assert_eq!(empty.display_body().as_deref(), Some("snip"));
    }

    #[test]
    fn single_part_attachment_is_listed() {
        let msg: GmailMessage = serde_json::from_value(serde_json::json!({
            "payload": {"mimeType": "application/pdf", "filename": "scan.pdf",
                        "body": {"attachmentId": "A1", "size": 42}}
        }))
        .unwrap();
        let atts = msg.file_attachments();
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].filename, "scan.pdf");
        assert_eq!(atts[0].attachment_id, "A1");
    }

    #[test]
    fn charset_param_reads_the_parameter_only() {
        assert_eq!(
            charset_param("text/html; charset=\"windows-1252\"").as_deref(),
            Some("windows-1252")
        );
        assert_eq!(charset_param("text/html; format=flowed"), None);
        assert_eq!(charset_param("text/html"), None);
    }

    fn message(payload: serde_json::Value) -> GmailMessage {
        serde_json::from_value(serde_json::json!({"id": "m1", "payload": payload})).unwrap()
    }

    /// GH-216: an attached page or message is not the body of the email.
    #[test]
    fn html_source_ignores_attached_html() {
        let html = serde_json::json!({"data": URL_SAFE_NO_PAD.encode("<p>x</p>")});
        let text = serde_json::json!({"mimeType": "text/plain", "body": {"data": "aGk"}});
        for attached in [
            serde_json::json!({"mimeType": "text/html", "filename": "report.html",
                               "body": {"attachmentId": "A1", "size": 9}}),
            serde_json::json!({"mimeType": "text/html", "filename": "", "body": html,
                "headers": [{"name": "Content-Disposition", "value": "attachment"}]}),
            serde_json::json!({"mimeType": "message/rfc822", "filename": "",
                "parts": [{"mimeType": "text/html", "body": html}]}),
        ] {
            let msg = message(serde_json::json!({
                "mimeType": "multipart/mixed", "parts": [text, attached]}));
            assert_eq!(msg.html_source().unwrap(), None, "{attached}");
        }
    }

    #[test]
    fn html_source_tells_empty_from_unreadable() {
        let source = |body| {
            message(serde_json::json!({"mimeType": "text/html", "body": body})).html_source()
        };
        assert_eq!(
            source(serde_json::json!({"size": 0})).unwrap(),
            Some(HtmlSource::Inline(String::new()))
        );
        assert!(source(serde_json::json!({"size": 12})).is_err());
        assert!(source(serde_json::json!({"data": "!!!"})).is_err());
    }

    #[test]
    fn embedding_reads_content_id_and_disposition() {
        let part = |headers: serde_json::Value| {
            message(
                serde_json::json!({"mimeType": "image/png", "filename": "", "headers": headers,
                "body": {"attachmentId": "A1", "size": 3}}),
            )
        };
        let cid = serde_json::json!({"name": "Content-Id", "value": " <logo@x> "});
        let disposition = |v: &str| serde_json::json!({"name": "Content-Disposition", "value": v});
        let read = |headers| {
            part(headers)
                .attachments_with_embedding()
                .into_iter()
                .map(|(_, e)| (e.content_id, e.inline))
                .collect::<Vec<_>>()
        };
        let logo = Some("logo@x".to_string());
        assert_eq!(read(serde_json::json!([cid])), [(logo.clone(), true)]);
        assert_eq!(
            read(serde_json::json!([cid, disposition("INLINE; filename=a")])),
            [(logo.clone(), true)]
        );
        assert_eq!(
            read(serde_json::json!([cid, disposition("attachment")])),
            [(logo, false)]
        );
        // Neither a name nor a Content-ID: nothing to show, nothing to match.
        assert_eq!(read(serde_json::json!([])), []);
        // The plain list never had nameless parts.
        assert!(part(serde_json::json!([cid])).file_attachments().is_empty());
    }
}
