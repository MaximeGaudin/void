//! Files of messages: downloading the ones received, uploading one to send.

use reqwest::header::{CONTENT_TYPE, LOCATION};
use reqwest::Url;

use super::client::{Failure, State, VoyagerClient};
use super::contract::{self, Severity};
use super::limiter::Use;
use super::types::UploadSlot;
use crate::error::LinkedInError;

const UPLOAD: &str = "/voyager/api/voyagerVideoDashMediaUploadMetadata?action=upload";

/// LinkedIn's own limit for a message.
pub const MAX_UPLOAD_BYTES: usize = 20 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: usize = 200 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;

/// A file to send with a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingFile {
    pub name: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// How a link may be followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    /// LinkedIn itself: with the session.
    Session,
    /// A signed link of a media server, which must not get the cookies.
    Public,
}

impl VoyagerClient {
    /// The content of an attachment, or `None` when its link has expired.
    pub async fn download(&self, url: &str) -> Result<Option<Vec<u8>>, LinkedInError> {
        let mut url = parse(url)?;
        let mut usage = Use::Send;
        for _ in 0..=MAX_REDIRECTS {
            let response = match self.access(&url) {
                Some(Access::Session) => {
                    let mut state = self.state.lock().await;
                    if is_login(&url) {
                        return Err(state.refusal(302));
                    }
                    let request = self.http.get(url.clone());
                    let response = self.exchange(&mut state, usage, request).await;
                    usage = Use::FollowUp;
                    let response = response.map_err(|e| match e {
                        Failure::Before(e) => e,
                        Failure::During(e) => LinkedInError::Connection(e),
                    })?;
                    if matches!(response.status().as_u16(), 429 | 999) {
                        return Err(state.refusal(response.status().as_u16()));
                    }
                    response
                }
                Some(Access::Public) => self
                    .http
                    .get(url.clone())
                    .send()
                    .await
                    .map_err(|e| LinkedInError::Connection(e.without_url().to_string()))?,
                None => {
                    return Err(LinkedInError::Media(
                        "the file is not on a server of LinkedIn".into(),
                    ))
                }
            };
            match response.status().as_u16() {
                200..=299 => {
                    // A page instead of the file: "log in", or "not found".
                    let html = response
                        .headers()
                        .get(CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|t| t.starts_with("text/html"));
                    return if html {
                        Ok(None)
                    } else {
                        read_body(response).await.map(Some)
                    };
                }
                300..=399 => {
                    let location = response.headers().get(LOCATION);
                    let next = location.and_then(|l| l.to_str().ok());
                    let next = next.and_then(|l| url.join(l).ok());
                    url = next.ok_or_else(|| LinkedInError::Media("broken link".into()))?;
                }
                // How a signed link that expired is answered.
                400..=428 | 430..=499 => return Ok(None),
                status => return Err(LinkedInError::Media(format!("HTTP {status}"))),
            }
        }
        Err(LinkedInError::Media("too many redirects".into()))
    }

    /// Whether [`Self::download`] asks LinkedIn itself for this link, within
    /// the limits, and not a media server.
    pub fn asks_linkedin(&self, url: &str) -> bool {
        parse(url).is_ok_and(|url| self.access(&url) == Some(Access::Session))
    }

    /// Cookies only ever go to linkedin.com, over https.
    fn access(&self, url: &Url) -> Option<Access> {
        if parse(&self.base_url).is_ok_and(|base| base.origin() == url.origin()) {
            return Some(Access::Session);
        }
        let host = url.host_str()?;
        let within = |domain: &str| {
            host == domain
                || host
                    .strip_suffix(domain)
                    .is_some_and(|sub| sub.ends_with('.'))
        };
        if url.scheme() != "https" {
            None
        } else if within("linkedin.com") {
            Some(Access::Session)
        } else if within("licdn.com") || within("tenor.com") {
            Some(Access::Public)
        } else {
            None
        }
    }

    /// Upload `file` for the message being sent. Returns its description for
    /// that message. Whatever fails here, no message was sent.
    pub(super) async fn upload(
        &self,
        state: &mut State,
        file: OutgoingFile,
    ) -> Result<serde_json::Value, LinkedInError> {
        let size = file.bytes.len();
        let kind = if file.mime_type.starts_with("image/") {
            "MESSAGING_PHOTO_ATTACHMENT"
        } else {
            "MESSAGING_FILE_ATTACHMENT"
        };
        let payload = serde_json::json!({
            "mediaUploadType": kind,
            "fileSize": size,
            "filename": file.name,
        });
        let request = self
            .http
            .post(format!("{}{UPLOAD}", self.base_url))
            .header("accept", "application/vnd.linkedin.normalized+json+2.1")
            .header("content-type", "application/json; charset=UTF-8")
            .body(payload.to_string());
        let response = self.upload_step(state, Use::Send, request).await?;
        let root = response
            .bytes()
            .await
            .ok()
            .and_then(|body| serde_json::from_slice(&body).ok())
            .unwrap_or_default();
        state.recorder.capture("upload", &root);
        let (slot, mut issues) = contract::read_object::<UploadSlot>(root, contract::UPLOAD);
        for issue in &mut issues {
            issue.severity = Severity::Notice;
        }
        state.recorder.record("upload", &issues, true, None);
        let Some(target) = slot.map(|slot| slot.data.value) else {
            return Err(LinkedInError::ApiChanged("sending files".into()));
        };
        let url = parse(&target.single_upload_url)?;
        if self.access(&url) != Some(Access::Session) {
            return Err(LinkedInError::ApiChanged("address of sent files".into()));
        }
        let request = self
            .http
            .put(url)
            .header("content-type", &file.mime_type)
            .body(file.bytes);
        self.upload_step(state, Use::FollowUp, request).await?;
        Ok(serde_json::json!({
            "assetUrn": target.urn,
            "byteSize": size,
            "mediaType": file.mime_type,
            "name": file.name,
        }))
    }

    async fn upload_step(
        &self,
        state: &mut State,
        usage: Use,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, LinkedInError> {
        let failed = |e: String| {
            LinkedInError::Media(format!("the file was not uploaded, nothing was sent: {e}"))
        };
        let response = self
            .exchange(state, usage, request)
            .await
            .map_err(|e| match e {
                Failure::Before(e) => e,
                Failure::During(e) => failed(e),
            })?;
        match response.status().as_u16() {
            200..=299 => Ok(response),
            status @ (429 | 999) => Err(state.refusal(status)),
            status => Err(failed(format!("HTTP {status}"))),
        }
    }
}

async fn read_body(mut response: reqwest::Response) -> Result<Vec<u8>, LinkedInError> {
    let mut bytes = Vec::new();
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|e| LinkedInError::Connection(e.without_url().to_string()))?;
        let Some(chunk) = chunk else {
            return Ok(bytes);
        };
        if bytes.len() + chunk.len() > MAX_DOWNLOAD_BYTES {
            return Err(LinkedInError::Media("the file is too large".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
}

fn parse(url: &str) -> Result<Url, LinkedInError> {
    Url::parse(url).map_err(|_| LinkedInError::Media("invalid link".into()))
}

/// Where LinkedIn sends a browser whose session ended.
fn is_login(url: &Url) -> bool {
    ["/login", "/uas/", "/checkpoint/", "/authwall"]
        .iter()
        .any(|p| url.path().starts_with(p))
}

/// The type of a file from its extension, for the common ones.
pub(crate) fn mime_type_of(name: &str) -> &'static str {
    let extension = name.rsplit_once('.').map_or("", |(_, e)| e);
    match extension.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "txt" | "md" => "text/plain",
        "csv" => "text/csv",
        "zip" => "application/zip",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::voyager::{Limits, Recipient, Session};
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> VoyagerClient {
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            ..Limits::default()
        };
        let session = Session::parse("li_at=secret; JSESSIONID=b").ok().unwrap();
        VoyagerClient::new(&server.uri(), session, limits, None).unwrap()
    }

    #[tokio::test]
    async fn cookies_only_go_to_linkedin() {
        let c = client(&MockServer::start().await);
        for (url, expected) in [
            ("https://www.linkedin.com/dms/prv/x", Some(Access::Session)),
            ("https://linkedin.com/x", Some(Access::Session)),
            ("https://media.licdn.com/dms/image/x", Some(Access::Public)),
            ("https://media.tenor.com/x.gif", Some(Access::Public)),
            ("http://www.linkedin.com/x", None),
            ("https://evil-linkedin.com/x", None),
            ("https://linkedin.com.evil.com/x", None),
            ("https://evil.com/linkedin.com", None),
            ("https://linkedin.com@evil.com/x", None),
            ("file:///etc/passwd", None),
            ("http://127.0.0.1/x", None),
        ] {
            assert_eq!(c.access(&parse(url).unwrap()), expected, "{url}");
        }
    }

    #[tokio::test]
    async fn downloads_follow_redirects_and_tell_expired_links() {
        let server = MockServer::start().await;
        let mount = |p: &'static str, r: ResponseTemplate| {
            Mock::given(method("GET"))
                .and(path(p))
                .respond_with(r)
                .mount(&server)
        };
        let to = |l: &str| ResponseTemplate::new(302).insert_header("location", l);
        mount("/file", ResponseTemplate::new(200).set_body_bytes(b"%PDF")).await;
        mount("/moved", to("/file")).await;
        mount("/loop", to("/loop")).await;
        mount("/outside", to("https://evil.com/x")).await;
        mount("/ended", to("/uas/login")).await;
        for (p, status) in [("/400", 400), ("/401", 401), ("/403", 403), ("/404", 404)] {
            mount(p, ResponseTemplate::new(status)).await;
        }
        let page = ResponseTemplate::new(200).set_body_raw("<html>", "text/html; charset=utf-8");
        mount("/page", page).await;

        let get = |p: &str| {
            let url = format!("{}{p}", server.uri());
            let c = client(&server);
            async move { c.download(&url).await }
        };
        for p in ["/file", "/moved"] {
            assert_eq!(get(p).await.unwrap().unwrap(), b"%PDF", "{p}");
        }
        for p in ["/400", "/401", "/403", "/404", "/page"] {
            assert_eq!(get(p).await.unwrap(), None, "{p}");
        }
        for p in ["/loop", "/outside"] {
            assert!(matches!(get(p).await, Err(LinkedInError::Media(_))), "{p}");
        }
        assert!(matches!(get("/ended").await, Err(LinkedInError::Auth(_))));
    }

    /// The link of a picture is on a media server: asking LinkedIn for a new
    /// one is then the first request that counts.
    #[tokio::test]
    async fn a_message_read_again_is_counted_once() {
        let server = MockServer::start().await;
        let messages = json!({"data": {"messengerMessagesByAnchorTimestamp": {"elements": []}}});
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(messages))
            .mount(&server)
            .await;
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            sends_per_hour: 1,
            ..Limits::default()
        };
        let session = Session::parse("li_at=a; JSESSIONID=b").ok().unwrap();
        let c = VoyagerClient::new(&server.uri(), session, limits, None).unwrap();
        assert!(!c.asks_linkedin("https://media.licdn.com/dms/image/x"));
        assert!(c.asks_linkedin("https://www.linkedin.com/dms/prv/x"));
        c.message("urn:c", "m", 1, false).await.unwrap();
        let second = c.message("urn:c", "m", 1, false).await;
        assert!(matches!(second, Err(LinkedInError::Paused { .. })));
        c.message("urn:c", "m", 1, true).await.unwrap();
    }

    fn pdf() -> OutgoingFile {
        OutgoingFile {
            name: "cv.pdf".into(),
            mime_type: "application/pdf".into(),
            bytes: b"%PDF".to_vec(),
        }
    }

    /// `/me`, the place for the file, the file, then the message.
    async fn server_for_a_file(upload_url: &str, put_status: u16) -> MockServer {
        let server = MockServer::start().await;
        let url = upload_url.replace("BASE", &server.uri());
        let me = json!({"miniProfile": {"entityUrn": "urn:li:fs_miniProfile:ME"}});
        let slot = json!({"data": {"value": {
            "urn": "urn:li:digitalmediaAsset:A1", "singleUploadUrl": url}}});
        let sent = json!({"value": {
            "entityUrn": "urn:li:msg_message:(urn:li:fsd_profile:ME,2-m)"}});
        for (verb, p, r) in [
            (
                "GET",
                "/voyager/api/me",
                ResponseTemplate::new(200).set_body_json(me),
            ),
            (
                "POST",
                "/voyager/api/voyagerVideoDashMediaUploadMetadata",
                ResponseTemplate::new(200).set_body_json(slot),
            ),
            ("PUT", "/dms-uploads/1", ResponseTemplate::new(put_status)),
            (
                "POST",
                "/voyager/api/voyagerMessagingDashMessengerMessages",
                ResponseTemplate::new(200).set_body_json(sent),
            ),
        ] {
            Mock::given(method(verb))
                .and(path(p))
                .respond_with(r)
                .mount(&server)
                .await;
        }
        server
    }

    #[tokio::test]
    async fn a_file_is_uploaded_then_sent() {
        let server = server_for_a_file("BASE/dms-uploads/1", 201).await;
        let c = client(&server);
        let to = Recipient::Conversation("2-c");
        let id = c.send(to, "Mon CV", Some(pdf())).await.unwrap();
        assert_eq!(id, "2-m");
        let requests = server.received_requests().await.unwrap();
        let slot: Value = requests[1].body_json().unwrap();
        assert_eq!(slot["mediaUploadType"], "MESSAGING_FILE_ATTACHMENT");
        assert_eq!(slot["fileSize"], 4);
        assert_eq!(requests[2].body, b"%PDF");
        let message: Value = requests[3].body_json().unwrap();
        assert_eq!(message["message"]["body"]["text"], "Mon CV");
        let file = &message["message"]["renderContentUnions"][0]["file"];
        assert_eq!(file["assetUrn"], "urn:li:digitalmediaAsset:A1");
        assert_eq!(file["name"], "cv.pdf");
    }

    /// The message must not leave without its file, nor the file (with the
    /// cookies) go anywhere else.
    #[tokio::test]
    async fn nothing_is_sent_when_the_upload_fails() {
        for (url, status) in [
            ("BASE/dms-uploads/1", 500),
            ("https://evil.com/upload", 201),
            ("not a link", 201),
        ] {
            let server = server_for_a_file(url, status).await;
            let to = Recipient::Conversation("2-c");
            assert!(client(&server).send(to, "x", Some(pdf())).await.is_err());
            let requests = server.received_requests().await.unwrap();
            let sent = |p: &str| requests.iter().any(|r| r.url.path().contains(p));
            assert!(!sent("MessengerMessages"), "{url}");
        }
    }

    #[test]
    fn types_come_from_the_extension() {
        assert_eq!(mime_type_of("a.b.PDF"), "application/pdf");
        assert_eq!(mime_type_of("photo.jpeg"), "image/jpeg");
        assert_eq!(mime_type_of("README"), "application/octet-stream");
    }
}
