//! `chat.*`, `reactions.*`, `connections.*`, and `files.*` endpoint wrappers.

use tracing::debug;

use super::types::*;
use super::SlackApiClient;

/// A transfer that receives nothing for this long is abandoned.
const DOWNLOAD_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Deadline for a file transfer: 2 minutes plus one second per 256 KiB
/// (about 2 Mbit/s), 30 minutes when the size is unknown.
pub(crate) fn transfer_timeout(size: Option<u64>) -> std::time::Duration {
    match size {
        Some(bytes) => std::time::Duration::from_secs(120 + bytes / (256 * 1024)),
        None => std::time::Duration::from_secs(30 * 60),
    }
}
use crate::error::SlackError;

/// Without the scope `files:read`, Slack redirects a file to its sign-in page
/// and answers 200: that page must not be taken for the file.
fn refuse_sign_in_page(
    resp: &reqwest::Response,
    requested: &str,
    is_html: bool,
) -> Result<(), SlackError> {
    let got_html = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().to_ascii_lowercase().starts_with("text/html"));
    let moved =
        reqwest::Url::parse(requested).is_ok_and(|asked| asked.host_str() != resp.url().host_str());
    if got_html && (!is_html || moved) {
        return Err(SlackError::NoFileAccess);
    }
    Ok(())
}

impl SlackApiClient {
    pub async fn chat_post_message(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<ChatPostMessageResponse, SlackError> {
        debug!(channel, thread_ts, "slack: chat.postMessage");
        let mut body = serde_json::json!({
            "channel": channel,
            "text": text,
        });
        if let Some(ts) = thread_ts {
            body["thread_ts"] = serde_json::Value::String(ts.to_string());
        }
        let result: ChatPostMessageResponse = self
            .post_with_retry(
                &format!("{}/chat.postMessage", self.base_url),
                &body,
                "chat.postMessage",
            )
            .await?;
        debug!(ts = ?result.ts, "slack: chat.postMessage success");
        Ok(result)
    }

    pub async fn chat_update(
        &self,
        channel: &str,
        ts: &str,
        text: &str,
    ) -> Result<ChatUpdateResponse, SlackError> {
        debug!(channel, ts, "slack: chat.update");
        let body = serde_json::json!({
            "channel": channel,
            "ts": ts,
            "text": text,
        });
        let result: ChatUpdateResponse = self
            .post_with_retry(
                &format!("{}/chat.update", self.base_url),
                &body,
                "chat.update",
            )
            .await?;
        debug!(ts = ?result.ts, "slack: chat.update success");
        Ok(result)
    }

    /// Delete a message for everyone. One that Slack no longer has counts as
    /// deleted: a retried request finds what the first one did.
    pub async fn chat_delete(&self, channel: &str, ts: &str) -> Result<(), SlackError> {
        debug!(channel, ts, "slack: chat.delete");
        let body = serde_json::json!({ "channel": channel, "ts": ts });
        let url = format!("{}/chat.delete", self.base_url);
        match self
            .post_with_retry::<serde_json::Value>(&url, &body, "chat.delete")
            .await
        {
            Err(SlackError::Api(error)) if error.ends_with("message_not_found") => Ok(()),
            other => other.map(drop),
        }
    }

    /// Call apps.connections.open with an app-level token to get a WebSocket URL for Socket Mode.
    ///
    /// Goes through the retry helper (429, 5xx, transport errors): opening a
    /// connection twice is harmless.
    pub async fn connections_open(
        &self,
        app_token: &str,
    ) -> Result<ConnectionsOpenResponse, SlackError> {
        let url = format!("{}/apps.connections.open", self.base_url);
        self.request_with_retry("apps.connections.open", true, || {
            self.http
                .post(&url)
                .bearer_auth(app_token)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .send()
        })
        .await
    }

    pub async fn chat_schedule_message(
        &self,
        channel: &str,
        text: &str,
        post_at: i64,
        thread_ts: Option<&str>,
    ) -> anyhow::Result<ChatScheduleMessageResponse> {
        debug!(channel, post_at, "slack: chat.scheduleMessage");
        let mut body = serde_json::json!({
            "channel": channel,
            "text": text,
            "post_at": post_at,
        });
        if let Some(ts) = thread_ts {
            body["thread_ts"] = serde_json::Value::String(ts.to_string());
        }
        let result: ChatScheduleMessageResponse = self
            .post_with_retry(
                &format!("{}/chat.scheduleMessage", self.base_url),
                &body,
                "chat.scheduleMessage",
            )
            .await?;
        debug!(scheduled_message_id = ?result.scheduled_message_id, "slack: chat.scheduleMessage success");
        Ok(result)
    }

    /// The messages scheduled with this token. Slack leaves out those written
    /// in its own apps ("This method will not return messages scheduled via
    /// the UI").
    pub async fn chat_scheduled_messages(&self) -> Result<Vec<ScheduledMessage>, SlackError> {
        let url = format!("{}/chat.scheduledMessages.list", self.base_url);
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut params = vec![("limit", "100".to_string())];
            params.extend(cursor.take().map(|c| ("cursor", c)));
            let page: ScheduledMessagesResponse = self
                .get_with_retry(&url, &params, "chat.scheduledMessages.list")
                .await?;
            all.extend(page.scheduled_messages);
            cursor = page
                .response_metadata
                .and_then(|m| m.next_cursor)
                .filter(|c| !c.is_empty());
            if cursor.is_none() {
                return Ok(all);
            }
        }
    }

    /// Slack refuses it within a minute of the time of the message.
    pub async fn chat_delete_scheduled_message(
        &self,
        channel: &str,
        id: &str,
    ) -> Result<(), SlackError> {
        debug!(channel, id, "slack: chat.deleteScheduledMessage");
        let body = serde_json::json!({ "channel": channel, "scheduled_message_id": id });
        let url = format!("{}/chat.deleteScheduledMessage", self.base_url);
        self.post_with_retry::<serde_json::Value>(&url, &body, "chat.deleteScheduledMessage")
            .await
            .map(drop)
    }

    /// Returns whether something changed: `false` when Slack answers that the
    /// user had already reacted with this emoji.
    pub async fn reactions_add(
        &self,
        channel: &str,
        ts: &str,
        emoji: &str,
    ) -> anyhow::Result<bool> {
        self.change_reaction("reactions.add", "already_reacted", channel, ts, emoji)
            .await
    }

    /// Returns whether something changed: `false` when Slack answers that
    /// there is no such reaction.
    pub async fn reactions_remove(
        &self,
        channel: &str,
        ts: &str,
        emoji: &str,
    ) -> anyhow::Result<bool> {
        self.change_reaction("reactions.remove", "no_reaction", channel, ts, emoji)
            .await
    }

    async fn change_reaction(
        &self,
        api_method: &str,
        unchanged: &str,
        channel: &str,
        ts: &str,
        emoji: &str,
    ) -> anyhow::Result<bool> {
        debug!(channel, ts, emoji, "slack: {api_method}");
        let body = serde_json::json!({
            "channel": channel,
            "timestamp": ts,
            "name": emoji,
        });
        let url = format!("{}/{api_method}", self.base_url);
        match self
            .post_with_retry::<serde_json::Value>(&url, &body, api_method)
            .await
        {
            Ok(_) => Ok(true),
            Err(SlackError::Api(error)) if error.ends_with(unchanged) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn files_get_upload_url_external(
        &self,
        filename: &str,
        length: u64,
    ) -> anyhow::Result<FilesUploadUrlResponse> {
        debug!(filename, length, "slack: files.getUploadURLExternal");
        let params = [
            ("filename", filename.to_string()),
            ("length", length.to_string()),
        ];
        let result: FilesUploadUrlResponse = self
            .get_with_retry(
                &format!("{}/files.getUploadURLExternal", self.base_url),
                &params,
                "files.getUploadURLExternal",
            )
            .await?;
        debug!(file_id = %result.file_id, "slack: files.getUploadURLExternal success");
        Ok(result)
    }

    /// Upload a file to a pre-signed URL (from files.getUploadURLExternal).
    /// Slack requires multipart/form-data with the file in a field named "file".
    ///
    /// The file is streamed from disk (exactly `len` bytes), never held in
    /// memory, and the request gets a deadline scaled to the size instead of
    /// the client's 60 s.
    pub async fn post_file_to_url(
        &self,
        url: &str,
        file: tokio::fs::File,
        len: u64,
        filename: &str,
    ) -> anyhow::Result<()> {
        use tokio::io::AsyncReadExt;

        let reader = file.take(len);
        let chunks = futures_util::stream::try_unfold(reader, |mut r| async move {
            let mut buf = vec![0u8; 64 * 1024];
            let n = r.read(&mut buf).await?;
            if n == 0 {
                return Ok::<_, std::io::Error>(None);
            }
            buf.truncate(n);
            Ok(Some((buf, r)))
        });
        let part =
            reqwest::multipart::Part::stream_with_length(reqwest::Body::wrap_stream(chunks), len)
                .file_name(filename.to_string())
                .mime_str("application/octet-stream")?;
        let form = reqwest::multipart::Form::new().part("file", part);
        let resp = self
            .http
            .post(url)
            .timeout(transfer_timeout(Some(len)))
            .multipart(form)
            .send()
            .await?;
        resp.error_for_status()?;
        Ok(())
    }

    /// Download a file from a Slack `url_private` URL using bearer-token auth.
    /// `is_html` tells whether the file itself is a web page.
    pub async fn download_file(&self, url: &str, is_html: bool) -> anyhow::Result<Vec<u8>> {
        let resp = self
            .http
            .get(url)
            .timeout(transfer_timeout(None))
            .bearer_auth(&self.user_token)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            anyhow::bail!("Slack file download failed (HTTP {status}): {url}");
        }
        refuse_sign_in_page(&resp, url, is_html)?;
        Ok(resp.bytes().await?.into())
    }

    /// Stream a Slack file to `dest` (through a temporary file renamed on
    /// success), without holding it in memory. Fails if more than
    /// `max_bytes` arrive or the server stops sending for a minute.
    pub(crate) async fn download_file_to(
        &self,
        url: &str,
        dest: &std::path::Path,
        expected_size: Option<u64>,
        max_bytes: u64,
        is_html: bool,
    ) -> anyhow::Result<u64> {
        use tokio::io::AsyncWriteExt;

        let mut resp = self
            .http
            .get(url)
            .timeout(transfer_timeout(expected_size))
            .bearer_auth(&self.user_token)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            anyhow::bail!("Slack file download failed (HTTP {status}): {url}");
        }
        refuse_sign_in_page(&resp, url, is_html)?;
        let tmp = dest.with_extension("part");
        let mut out = tokio::fs::File::create(&tmp).await?;
        let mut written = 0u64;
        let result: anyhow::Result<()> = async {
            loop {
                let chunk = tokio::time::timeout(DOWNLOAD_IDLE_TIMEOUT, resp.chunk())
                    .await
                    .map_err(|_| anyhow::anyhow!("download stalled: {url}"))??;
                let Some(chunk) = chunk else { break };
                written += chunk.len() as u64;
                if written > max_bytes {
                    anyhow::bail!("file larger than {max_bytes} bytes: {url}");
                }
                out.write_all(&chunk).await?;
            }
            out.flush().await?;
            Ok(())
        }
        .await;
        drop(out);
        if let Err(e) = result {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
        tokio::fs::rename(&tmp, dest).await?;
        Ok(written)
    }

    /// Finish the upload of `files`, each an id and a title, and share them in
    /// one message. Returns the files Slack confirms it
    /// shared: an `ok: true` with an empty array means nothing reached the channel.
    pub async fn files_complete_upload_external(
        &self,
        files: &[(&str, &str)],
        channel_id: Option<&str>,
        initial_comment: Option<&str>,
        thread_ts: Option<&str>,
    ) -> anyhow::Result<FilesCompleteUploadResponse> {
        debug!(?files, channel_id, "slack: files.completeUploadExternal");
        let entries = files
            .iter()
            .map(|(id, title)| serde_json::json!({"id": id, "title": title}));
        let mut body = serde_json::json!({ "files": entries.collect::<Vec<_>>() });
        if let Some(c) = channel_id {
            body["channel_id"] = serde_json::Value::String(c.to_string());
        }
        if let Some(comment) = initial_comment {
            body["initial_comment"] = serde_json::Value::String(comment.to_string());
        }
        if let Some(ts) = thread_ts {
            body["thread_ts"] = serde_json::Value::String(ts.to_string());
        }
        let result: FilesCompleteUploadResponse = self
            .post_with_retry(
                &format!("{}/files.completeUploadExternal", self.base_url),
                &body,
                "files.completeUploadExternal",
            )
            .await?;
        debug!(
            shared = result.files.len(),
            "slack: files.completeUploadExternal success"
        );
        Ok(result)
    }
}
