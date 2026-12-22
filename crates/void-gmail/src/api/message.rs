use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

use super::types::{FileAttachment, GmailMessage, MessageHeader, MessagePart, MessagePartBody};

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
        let root = PartView {
            mime_type: payload.mime_type.as_deref(),
            headers: payload.headers.as_deref(),
            body: payload.body.as_ref(),
        };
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
    pub fn file_attachments(&self) -> Vec<FileAttachment> {
        let mut result = Vec::new();
        if let Some(payload) = &self.payload {
            // A single-part message can itself be the attachment (a bare
            // PDF sent with no text): its root carries the filename.
            if let (Some(filename), Some(aid)) = (
                payload.filename.as_ref().filter(|f| !f.is_empty()),
                payload.body.as_ref().and_then(|b| b.attachment_id.as_ref()),
            ) {
                result.push(FileAttachment {
                    filename: filename.clone(),
                    mime_type: payload.mime_type.clone(),
                    size: payload.body.as_ref().and_then(|b| b.size),
                    attachment_id: aid.clone(),
                });
            }
            if let Some(parts) = &payload.parts {
                for part in parts {
                    collect_file_attachments(part, &mut result);
                }
            }
        }
        result
    }
}

/// The fields of a MIME node that body decoding needs. `MessagePayload` (the
/// root) and `MessagePart` carry the same ones.
struct PartView<'a> {
    mime_type: Option<&'a str>,
    headers: Option<&'a [MessageHeader]>,
    body: Option<&'a MessagePartBody>,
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

    fn charset(&self) -> Option<String> {
        let content_type = self
            .headers?
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("Content-Type"))?;
        charset_param(&content_type.value)
    }
}

fn find_part<'a>(part: &'a MessagePart, mime: &str) -> Option<PartView<'a>> {
    if part.mime_type.as_deref() == Some(mime) {
        return Some(PartView {
            mime_type: part.mime_type.as_deref(),
            headers: part.headers.as_deref(),
            body: part.body.as_ref(),
        });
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
fn decode_text(bytes: &[u8], charset: Option<&str>) -> String {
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

fn collect_file_attachments(part: &MessagePart, out: &mut Vec<FileAttachment>) {
    if let Some(filename) = &part.filename {
        if !filename.is_empty() {
            if let Some(aid) = part.body.as_ref().and_then(|b| b.attachment_id.as_ref()) {
                out.push(FileAttachment {
                    filename: filename.clone(),
                    mime_type: part.mime_type.clone(),
                    size: part.body.as_ref().and_then(|b| b.size),
                    attachment_id: aid.clone(),
                });
            }
        }
    }
    if let Some(sub_parts) = &part.parts {
        for sub in sub_parts {
            collect_file_attachments(sub, out);
        }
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
}
