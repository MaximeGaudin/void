//! Slack connector: struct, Connector trait impl, action methods.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use anyhow::Context;
use tracing::debug;

use void_core::config::{default_config_path, VoidConfig};
use void_core::scheduled::not_sent;

use crate::api::SlackApiClient;
use crate::error::SlackError;

mod connector_trait;
mod deletions;
mod emoji;
mod files;
pub mod ids;
mod mapping;
mod mentions;
mod own_messages;
mod read_state;
mod socket_mode;
mod sync;
pub mod threads;
mod users;

#[cfg(test)]
mod coverage_tests;
#[cfg(test)]
mod download_tests;
#[cfg(test)]
mod emoji_tests;
#[cfg(test)]
mod mapping_tests;
#[cfg(test)]
mod mentions_tests;
#[cfg(test)]
mod model_tests;
#[cfg(test)]
mod own_message_tests;
#[cfg(test)]
mod reaction_tests;
#[cfg(test)]
mod saved_tests;
mod scheduled;
#[cfg(test)]
mod scheduled_tests;
#[cfg(test)]
mod socket_tests;
#[cfg(test)]
mod sync_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod thread_tests;
#[cfg(test)]
mod users_tests;

pub use emoji::{
    custom_emoji, emoji_status, resolve_emoji, EmojiStatus, ResolvedEmoji, EMOJI_KEY,
    EMOJI_STATUS_KEY,
};
pub use files::safe_file_name;
pub use mentions::{
    groups_status, parse_mention_id, render_mentions, without_mentions, RenderedText,
    GROUPS_STATUS_KEY,
};

#[allow(unused_imports)] // used by tests
pub(crate) use mapping::{build_metadata, map_conversation, parse_ts};

pub struct SlackConnector {
    pub(crate) connection_id: String,
    pub(crate) api: SlackApiClient,
    pub(crate) app_token: String,
    pub(crate) app_id: Option<String>,
    pub(crate) config_refresh_token: Mutex<Option<String>>,
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) store_path: PathBuf,
    /// Days that messages are kept (`retention_days`); `0` = for ever.
    history_days: u64,
    /// Base URL of the App Manifest / tooling API (overridden in tests).
    pub(crate) manifest_base_url: String,
    /// A rotated config refresh token that could not be written to
    /// `config.toml` yet: memory holds the only valid copy, so it must not be
    /// replaced by the (consumed) token on disk.
    pub(crate) config_token_unsaved: AtomicBool,
    /// Last error that makes event-subscription auto-repair impossible
    /// (rejected refresh token), reported by `health_check`.
    pub(crate) config_token_error: Mutex<Option<String>>,
    /// The authorizing user's id (from `auth.test`), to flag own messages.
    pub(crate) self_user_id: std::sync::OnceLock<String>,
    /// Workspace users, shared by every sync path.
    pub(crate) users: users::UserDirectory,
    pub(crate) socket_timing: socket_mode::SocketTiming,
    /// Wakes the emoji worker: the workspace's emoji changed.
    pub(crate) emoji_changed: tokio::sync::Notify,
    /// Wakes the mentions worker: a message names a user group void does not
    /// know.
    pub(crate) groups_wanted: tokio::sync::Notify,
    /// Wakes the background file downloader.
    pub(crate) downloads_wanted: tokio::sync::Notify,
    /// One download pass at a time (catch-up and the live downloader).
    pub(crate) download_lock: tokio::sync::Mutex<()>,
    /// The missing permission to read files was reported once.
    pub(crate) no_file_access_reported: AtomicBool,
    /// Replaces `https://files.slack.com` in tests.
    pub(crate) files_host_override: Option<String>,
    /// Which conversations a pass over the history reads.
    pub(crate) pass_scope: Mutex<sync::PassScope>,
    /// Replaces the clock of the passes over the history in tests.
    #[cfg(test)]
    pub(crate) simulated_now: Option<std::sync::Arc<std::sync::atomic::AtomicI64>>,
    pub(crate) caught_up: scheduled::CaughtUp,
}

fn is_invalid_refresh_token_err(result: &anyhow::Result<()>) -> bool {
    result
        .as_ref()
        .err()
        .is_some_and(|e| e.to_string().contains("invalid_refresh_token"))
}

/// Largest file the daemon caches locally (Slack's own per-file cap).
pub(crate) const MAX_DOWNLOAD_BYTES: u64 = 1024 * 1024 * 1024;

/// Failed downloads of one file before it is marked `failed` and skipped.
pub(crate) const MAX_DOWNLOAD_ATTEMPTS: u64 = 5;

/// Slack's documented per-file upload cap is 1 GB.
/// <https://slack.com/help/articles/201330736-Add-files-to-Slack>
pub const MAX_UPLOAD_BYTES: u64 = 1024 * 1024 * 1024;

/// Most files Slack takes in one message.
pub const MAX_FILES_PER_MESSAGE: usize = 10;

fn name_of(path: &Path) -> &str {
    path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
}

/// Reject a file locally when Slack is guaranteed to refuse it, so no bytes
/// leave the machine and no upload ticket is left dangling server-side.
pub(crate) fn check_upload_size(filename: &str, len: u64) -> anyhow::Result<()> {
    if len == 0 {
        anyhow::bail!("refusing to upload an empty file: {filename} is 0 bytes");
    }
    if len > MAX_UPLOAD_BYTES {
        anyhow::bail!(
            "file too large for Slack: {filename} is {len} bytes, limit is {MAX_UPLOAD_BYTES} bytes (1 GB)"
        );
    }
    Ok(())
}

impl SlackConnector {
    pub fn new(
        connection_id: &str,
        user_token: &str,
        app_token: &str,
        app_id: Option<&str>,
        config_refresh_token: Option<&str>,
        store_path: &Path,
        config_path: Option<&Path>,
    ) -> Result<Self, SlackError> {
        Ok(Self {
            connection_id: connection_id.to_string(),
            api: SlackApiClient::new(user_token)?,
            app_token: app_token.to_string(),
            app_id: app_id.map(|s| s.to_string()),
            config_refresh_token: Mutex::new(config_refresh_token.map(|token| token.to_string())),
            config_path: config_path.map(Path::to_path_buf),
            store_path: store_path.to_path_buf(),
            history_days: 0,
            manifest_base_url: crate::manifest::SLACK_API_BASE.to_string(),
            config_token_unsaved: AtomicBool::new(false),
            config_token_error: Mutex::new(None),
            users: users::UserDirectory::default(),
            socket_timing: socket_mode::SocketTiming::default(),
            emoji_changed: tokio::sync::Notify::new(),
            groups_wanted: tokio::sync::Notify::new(),
            self_user_id: std::sync::OnceLock::new(),
            downloads_wanted: tokio::sync::Notify::new(),
            download_lock: tokio::sync::Mutex::new(()),
            no_file_access_reported: AtomicBool::new(false),
            files_host_override: None,
            pass_scope: Mutex::default(),
            #[cfg(test)]
            simulated_now: None,
            caught_up: Default::default(),
        })
    }

    /// Do not bring back messages older than `days` days (the store's
    /// `retention_days`; `0` = no bound).
    pub fn with_history_days(mut self, days: u64) -> Self {
        self.history_days = days;
        self
    }

    /// Oldest timestamp a pass over the history adds.
    pub(crate) fn history_cutoff(&self) -> Option<i64> {
        (self.history_days > 0).then(|| {
            let secs = i64::try_from(self.history_days.saturating_mul(86_400)).unwrap_or(i64::MAX);
            self.now().saturating_sub(secs)
        })
    }

    /// Unix time for the passes over the history.
    pub(crate) fn now(&self) -> i64 {
        #[cfg(test)]
        if let Some(now) = &self.simulated_now {
            return now.load(Ordering::SeqCst);
        }
        chrono::Utc::now().timestamp()
    }

    /// Point the Web API client at a mock server.
    #[cfg(test)]
    pub(crate) fn with_api_base_url(mut self, base_url: &str) -> Self {
        self.api = SlackApiClient::with_base_url(&self.api.user_token, base_url).unwrap();
        self
    }

    pub(crate) async fn run_event_subscription_check(&self) -> anyhow::Result<()> {
        let Some(app_id) = &self.app_id else {
            return Ok(());
        };

        self.reload_config_refresh_token_from_disk();
        let mut result = self.try_event_subscription_check(app_id).await;
        if result.is_err() && is_invalid_refresh_token_err(&result) {
            self.reload_config_refresh_token_from_disk();
            result = self.try_event_subscription_check(app_id).await;
        }
        if let Ok(mut err) = self.config_token_error.lock() {
            *err = match &result {
                Err(e) if is_invalid_refresh_token_err(&result) => Some(e.to_string()),
                _ => None,
            };
        }
        result
    }

    async fn try_event_subscription_check(&self, app_id: &str) -> anyhow::Result<()> {
        let mut token = self
            .config_refresh_token
            .lock()
            .map_err(|_| anyhow::anyhow!("Slack config refresh token lock poisoned"))?
            .clone();
        if token.is_none() {
            return Ok(());
        }

        let mut rotated = false;
        let result = crate::manifest::ensure_event_subscriptions_with_url(
            &mut token,
            app_id,
            &self.connection_id,
            &self.manifest_base_url,
            &mut |new_token: &str| {
                rotated = true;
                self.store_rotated_config_token(new_token);
            },
        )
        .await;

        // Slack consumed the old token only if rotation succeeded. When it did
        // not, another process may have rotated it: pick up its copy.
        if result.is_err() && !rotated {
            self.reload_config_refresh_token_from_disk();
        }

        result
    }

    /// Keep a freshly rotated refresh token in memory and write it to
    /// `config.toml` right away. The old token is already invalid, so a lost
    /// write would break auto-repair until `void setup` is run again.
    fn store_rotated_config_token(&self, token: &str) {
        if let Ok(mut guard) = self.config_refresh_token.lock() {
            *guard = Some(token.to_string());
        }
        match self.persist_config_refresh_token(token) {
            Ok(()) => self.config_token_unsaved.store(false, Ordering::SeqCst),
            Err(e) => {
                self.config_token_unsaved.store(true, Ordering::SeqCst);
                tracing::warn!(
                    connection_id = %self.connection_id,
                    error = %e,
                    "could not save rotated Slack config token"
                );
                void_core::status!(
                    "[slack:{}] Warning: could not save the rotated config token to config.toml: {e}. \
                     Keeping it in memory; event-subscription auto-repair stops after a restart until it is saved.",
                    self.connection_id
                );
            }
        }
    }

    fn reload_config_refresh_token_from_disk(&self) {
        if self.config_token_unsaved.load(Ordering::SeqCst) {
            // Memory holds the only valid token: retry the write instead of
            // replacing it with the consumed one from disk.
            let pending = self
                .config_refresh_token
                .lock()
                .ok()
                .and_then(|t| t.clone());
            if let Some(token) = pending {
                if self.persist_config_refresh_token(&token).is_ok() {
                    self.config_token_unsaved.store(false, Ordering::SeqCst);
                }
            }
            return;
        }
        let path = self.config_path.clone().unwrap_or_else(default_config_path);
        let Some(token) = Self::read_config_refresh_token(&path, &self.connection_id) else {
            return;
        };
        if let Ok(mut guard) = self.config_refresh_token.lock() {
            *guard = token;
        }
    }

    fn read_config_refresh_token(
        config_path: &Path,
        connection_id: &str,
    ) -> Option<Option<String>> {
        let cfg = VoidConfig::load(config_path).ok()?;
        let conn = cfg.connections.iter().find(|c| c.id == connection_id)?;
        let token = void_core::config::settings_string(&conn.settings, "config_refresh_token");
        Some(token)
    }

    fn persist_config_refresh_token(&self, token: &str) -> anyhow::Result<()> {
        let path = self.config_path.clone().unwrap_or_else(default_config_path);
        let mut cfg = VoidConfig::load(&path)
            .with_context(|| format!("failed to load {}", path.display()))?;
        if !cfg.set_slack_config_refresh_token(&self.connection_id, Some(token.to_string())) {
            anyhow::bail!(
                "connection '{}' not found in {}",
                self.connection_id,
                path.display()
            );
        }
        cfg.save(&path)
            .with_context(|| format!("failed to save {}", path.display()))?;
        Ok(())
    }

    /// Why event-subscription auto-repair cannot run, if Slack rejected the
    /// stored config refresh token on the last attempt.
    pub(crate) fn config_token_error(&self) -> Option<String> {
        self.config_token_error.lock().ok().and_then(|e| e.clone())
    }

    pub(crate) fn has_config_refresh_token(&self) -> bool {
        self.reload_config_refresh_token_from_disk();
        self.config_refresh_token
            .lock()
            .map(|token| token.is_some())
            .unwrap_or(false)
    }

    pub async fn schedule_message(
        &self,
        channel: &str,
        text: &str,
        post_at: i64,
        thread_ts: Option<&str>,
    ) -> anyhow::Result<crate::api::ChatScheduleMessageResponse> {
        // A request made twice would leave two messages.
        let scheduling = self
            .api
            .chat_schedule_message(channel, text, post_at, thread_ts);
        crate::api::at_most_once(scheduling).await
    }

    pub async fn open_conversation(&self, users: &[&str]) -> anyhow::Result<String> {
        let resp = self.api.conversations_open(users).await?;
        Ok(resp.channel.id)
    }

    /// Resolve a target to a proper channel ID for file uploads.
    /// `files.completeUploadExternal` requires a channel/DM ID, not a user ID.
    pub(crate) async fn resolve_channel_for_file(&self, to: &str) -> anyhow::Result<String> {
        if to.contains(',') {
            let users: Vec<&str> = to.split(',').map(|s| s.trim()).collect();
            self.open_conversation(&users).await
        } else if to.starts_with('U') || to.starts_with('W') {
            self.open_conversation(&[to]).await
        } else if let Some(channel_name) = to.strip_prefix('#') {
            self.api.resolve_channel_id_by_name(channel_name).await
        } else {
            Ok(to.to_string())
        }
    }

    pub(crate) fn files_dir(&self) -> PathBuf {
        self.store_path
            .join(format!("files/slack-{}", self.connection_id))
    }

    /// Download all Slack files referenced in `metadata.files` for each message
    /// and add a `local_path` field pointing to the cached copy on disk.
    ///
    /// Files are streamed to disk. A file larger than [`MAX_DOWNLOAD_BYTES`]
    /// is marked `too_large` without a request, and a file that failed
    /// [`MAX_DOWNLOAD_ATTEMPTS`] times is marked `failed`, so neither is
    /// retried after every catch-up.
    pub(crate) async fn download_message_files(&self, messages: &mut [void_core::models::Message]) {
        let dir = self.files_dir();
        for msg in messages.iter_mut() {
            let files = match msg
                .metadata
                .as_mut()
                .and_then(|m| m.get_mut("files"))
                .and_then(|f| f.as_array_mut())
            {
                Some(f) => f,
                None => continue,
            };
            for file in files.iter_mut() {
                let file_id = file
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();

                if let Some(reason) = files::skip_download_reason(file) {
                    tracing::debug!(
                        file_id,
                        reason,
                        "skipping Slack file download (not cacheable locally)"
                    );
                    files::mark_download_skipped(file, reason);
                    continue;
                }

                let url = match files::resolve_download_url(file) {
                    Some(u) => self.file_url(u),
                    None => continue,
                };
                let file_name = file.get("name").and_then(|v| v.as_str()).unwrap_or("file");
                let Some(dest) = files::cache_destination(&dir, &file_id, file_name) else {
                    files::mark_download_skipped(file, "unsafe_name");
                    continue;
                };

                if tokio::fs::try_exists(&dest).await.unwrap_or(false) {
                    file["local_path"] =
                        serde_json::Value::String(dest.to_string_lossy().into_owned());
                    continue;
                }

                let size = file.get("size").and_then(|v| v.as_u64());
                if size.is_some_and(|s| s > MAX_DOWNLOAD_BYTES) {
                    files::mark_download_skipped(file, "too_large");
                    continue;
                }

                if let Err(e) = tokio::fs::create_dir_all(&dir).await {
                    tracing::warn!(error = %e, "failed to create files cache dir");
                    continue;
                }
                match self
                    .api
                    .download_file_to(&url, &dest, size, MAX_DOWNLOAD_BYTES, files::is_html(file))
                    .await
                {
                    Ok(_) => {
                        file["local_path"] =
                            serde_json::Value::String(dest.to_string_lossy().into_owned());
                    }
                    // Not the fault of this file: the same for all of them,
                    // until the user changes the app.
                    Err(e) if matches!(e.downcast_ref(), Some(SlackError::NoFileAccess)) => {
                        if !self.no_file_access_reported.swap(true, Ordering::SeqCst) {
                            void_core::status!("[slack:{}] Warning: {e}", self.connection_id);
                        }
                        return;
                    }
                    Err(e) => {
                        let err_str = e.to_string();
                        if err_str.contains("HTTP 404") {
                            tracing::debug!(
                                file_id,
                                error = %e,
                                "Slack file no longer available for download"
                            );
                            files::mark_download_skipped(file, "not_found");
                        } else if err_str.contains("file larger than") {
                            files::mark_download_skipped(file, "too_large");
                        } else {
                            let attempts = file
                                .get("download_attempts")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0)
                                + 1;
                            file["download_attempts"] = serde_json::Value::from(attempts);
                            if attempts >= MAX_DOWNLOAD_ATTEMPTS {
                                files::mark_download_skipped(file, "failed");
                            }
                            tracing::warn!(file_id, attempts, error = %e, "failed to download Slack file");
                        }
                    }
                }
            }
        }
    }

    /// The URL actually requested for a Slack-hosted file (tests point the
    /// Slack file host at a mock server).
    fn file_url(&self, url: &str) -> String {
        match &self.files_host_override {
            Some(base) => url.replacen("https://files.slack.com", base, 1),
            None => url.to_string(),
        }
    }

    /// Download a single file referenced in a message's `metadata.files[]` entry.
    ///
    /// Returns the raw bytes on success. Fails with a descriptive error when the
    /// file has no Slack-hosted download URL (external file, thumbnail-only, etc.).
    pub async fn download_file(&self, file: &serde_json::Value) -> anyhow::Result<Vec<u8>> {
        if let Some(reason) = files::skip_download_reason(file) {
            anyhow::bail!("file is not downloadable ({reason})");
        }
        let url = files::resolve_download_url(file)
            .ok_or_else(|| anyhow::anyhow!("file has no downloadable URL"))?;
        self.api
            .download_file(&self.file_url(url), files::is_html(file))
            .await
    }

    /// Upload one file and share it in `channel`; see [`Self::upload_files`].
    pub async fn upload_file(
        &self,
        channel: &str,
        file_path: &str,
        caption: Option<&str>,
        thread_ts: Option<&str>,
    ) -> anyhow::Result<String> {
        self.upload_files(channel, &[Path::new(file_path)], caption, thread_ts)
            .await
    }

    /// Upload files and share them in `channel`, all in one message. Nothing
    /// is shared before every one of them is uploaded.
    ///
    /// Returns the id of the first file **Slack confirms it shared**. An
    /// `ok: true` with files missing from the `files` array means they were not
    /// acknowledged, so it fails rather than reporting a false success. If
    /// Slack includes the message `ts` in `shares` on the immediate reply, it
    /// is logged at debug level.
    pub async fn upload_files(
        &self,
        channel: &str,
        paths: &[&Path],
        caption: Option<&str>,
        thread_ts: Option<&str>,
    ) -> anyhow::Result<String> {
        // Check the sizes from metadata first: an oversized file is rejected
        // without reading a gigabyte into memory, and without calling Slack.
        for path in paths {
            let len = tokio::fs::metadata(path)
                .await
                .with_context(|| format!("failed to stat file {}", path.display()))
                .map_err(not_sent)?
                .len();
            check_upload_size(name_of(path), len).map_err(not_sent)?;
        }
        let mut uploaded = Vec::with_capacity(paths.len());
        for path in paths {
            let id = self.upload_unshared(path).await.map_err(not_sent)?;
            uploaded.push((id, name_of(path)));
        }
        let files: Vec<(&str, &str)> = uploaded.iter().map(|(id, n)| (id.as_str(), *n)).collect();
        let completed = self
            .api
            .files_complete_upload_external(&files, Some(channel), caption, thread_ts)
            .await
            .context("files.completeUploadExternal failed")?;

        // Slack must acknowledge the files. An `ok: true` with an empty `files`
        // array means it acknowledged nothing, so it is not a send.
        //
        // Deliberately NOT checked here: whether `files[0].shares` names
        // `channel`. Slack applies the share asynchronously, so the immediate
        // reply carries `shares: {}` even for a send that lands correctly
        // (measured on a live workspace); requiring it would fail every send.
        let (count, asked) = (completed.files.len(), files.len());
        let Some(shared) = completed.files.first().filter(|_| count >= asked) else {
            let names: Vec<&str> = files.iter().map(|(_, name)| *name).collect();
            anyhow::bail!(
                "Slack did not confirm sharing {} in {channel}: \
                 files.completeUploadExternal returned {count} file(s) out of {asked}",
                names.join(", ")
            );
        };
        if let Some(ts) = shared.share_ts_in(channel) {
            debug!(file_id = %shared.id, ts, channel, "slack: file share confirmed");
        }
        Ok(shared.id.clone())
    }

    /// Upload a file that nobody sees yet, and return its id.
    async fn upload_unshared(&self, path: &Path) -> anyhow::Result<String> {
        let filename = name_of(path);
        // Open once and size the upload from the open handle; the body is
        // streamed from it, so a 1 GB file is never read into memory.
        let file = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("failed to open file {}", path.display()))?;
        let len = file
            .metadata()
            .await
            .with_context(|| format!("failed to stat file {}", path.display()))?
            .len();
        // Re-check: the file may have changed since the first stat, and
        // `length` must match the bytes actually posted.
        check_upload_size(filename, len)?;

        let upload_info = self
            .api
            .files_get_upload_url_external(filename, len)
            .await
            .context("files.getUploadURLExternal failed")?;
        self.api
            .post_file_to_url(&upload_info.upload_url, file, len, filename)
            .await
            .context("file upload to URL failed")?;
        Ok(upload_info.file_id)
    }
}
