//! Opt-in push trigger over IMAP IDLE (`push = "imap_idle"`).
//!
//! Gmail offers no push channel a local daemon can use without a public
//! endpoint or a Cloud Pub/Sub project, but its IMAP server supports IDLE.
//! This module keeps one IMAP connection to `imap.gmail.com:993` open,
//! authenticated with XOAUTH2 using the connection's OAuth token, IDLEs on
//! INBOX and wakes the sync loop on every untagged `EXISTS` / `EXPUNGE` /
//! `FETCH`. IMAP is only a trigger: what changed is still read through the
//! Gmail API history (the source of truth), and the API poll keeps running,
//! slower, as a safety net.
//!
//! IMAP needs the full-access [`auth::MAIL_SCOPE`]. A token without it (the
//! connection was set up before push was enabled) is detected through
//! Google's `tokeninfo` endpoint before any IMAP connection is opened; the
//! connector then logs that `void setup` must be re-run and keeps polling.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use serde::{Deserialize, Serialize};
use void_core::db::Database;

use crate::auth;

use super::GmailConnector;

/// `sync_state` key (per connection id) of the last [`PushStatus`], written
/// by the daemon's push task so `void doctor` (another process) can show it.
pub const PUSH_STATUS_KEY: &str = "push_status";

/// Where the push task stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushPhase {
    /// The first sync has not told us the account address yet.
    WaitingForSync,
    /// IMAP IDLE is accepted by Gmail: new mail is pushed.
    Connected,
    /// The connection failed or dropped; reconnecting with backoff.
    Disconnected,
    /// The OAuth token lacks the mail scope: `void setup` must be re-run.
    MissingScope,
    /// The daemon stopped the push task.
    Stopped,
}

/// The push task's state, as persisted under [`PUSH_STATUS_KEY`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushStatus {
    pub phase: PushPhase,
    /// When the task entered this phase, Unix seconds.
    pub since: i64,
    /// Last connection error, for [`PushPhase::Disconnected`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Saves the push task's [`PushStatus`] on each change of phase (or of
/// error): one row write per reconnect at most.
struct StatusWriter<'a> {
    db: &'a Database,
    connection_id: &'a str,
    last: Option<(PushPhase, Option<String>)>,
}

impl StatusWriter<'_> {
    fn save(&mut self, phase: PushPhase, error: Option<String>) {
        let key = (phase, error);
        if self.last.as_ref() == Some(&key) {
            return;
        }
        let status = PushStatus {
            phase,
            since: chrono::Utc::now().timestamp(),
            error: key.1.clone(),
        };
        self.last = Some(key);
        let saved = serde_json::to_string(&status)
            .map_err(anyhow::Error::from)
            .and_then(|json| {
                self.db
                    .set_sync_state(self.connection_id, PUSH_STATUS_KEY, &json)
                    .map_err(anyhow::Error::from)
            });
        if let Err(e) = saved {
            warn!(connection_id = %self.connection_id, "could not save Gmail push status: {e:#}");
        }
    }
}

/// The last push status the daemon saved for `connection_id`, if any.
pub fn load_push_status(db: &Database, connection_id: &str) -> Option<PushStatus> {
    let json = db.get_sync_state(connection_id, PUSH_STATUS_KEY).ok()??;
    serde_json::from_str(&json).ok()
}

/// Value of the `push` connection setting that enables IMAP IDLE.
pub const PUSH_IMAP_IDLE: &str = "imap_idle";

/// API poll period while IDLE is connected, unless configured.
pub const DEFAULT_PUSH_POLL_SECS: u64 = 300;

const IMAP_HOST: &str = "imap.gmail.com";
const IMAP_PORT: u16 = 993;
const TOKENINFO_URL: &str = "https://oauth2.googleapis.com/tokeninfo";

/// RFC 2177 asks clients to re-issue IDLE before 29 minutes; Gmail drops
/// idle connections around 30.
const IDLE_REISSUE: Duration = Duration::from_secs(25 * 60);
/// Limit for every IMAP round trip outside the IDLE wait.
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the IDLE wait wakes (no network traffic) to notice a machine
/// sleep: a wall clock that jumped further than the monotonic one.
const SLEEP_CHECK: Duration = Duration::from_secs(60);
/// Wall-clock gap beyond the monotonic one that means the machine slept and
/// the connection is probably dead.
const SLEEP_SLACK: Duration = Duration::from_secs(60);
/// Recheck of a token that lacks the mail scope (the user may re-run setup).
const NO_SCOPE_RECHECK: Duration = Duration::from_secs(30 * 60);
/// Wait while the account address is not known yet (first sync pending).
const NOT_READY_WAIT: Duration = Duration::from_secs(5);
/// Longest IMAP response line or literal accepted.
const MAX_LINE: usize = 1 << 20;

/// Where the IMAP server is. Plain TCP only in tests (fake server).
#[derive(Clone, Debug)]
pub(crate) struct ImapEndpoint {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) tls: bool,
}

/// Settings of the IMAP IDLE push trigger of one connection.
#[derive(Clone, Debug)]
pub struct PushSettings {
    /// API poll period while IDLE is connected (the safety net).
    pub fallback_poll: Duration,
    pub(crate) endpoint: ImapEndpoint,
    pub(crate) tokeninfo_url: String,
    pub(crate) backoff_min: Duration,
    pub(crate) backoff_max: Duration,
    pub(crate) idle_reissue: Duration,
}

impl PushSettings {
    /// IMAP IDLE on `imap.gmail.com:993`, polling the API every
    /// `fallback_poll_secs` (default [`DEFAULT_PUSH_POLL_SECS`]) while
    /// the IDLE connection is healthy.
    pub fn imap_idle(fallback_poll_secs: Option<u64>) -> Self {
        Self {
            fallback_poll: Duration::from_secs(
                fallback_poll_secs.unwrap_or(DEFAULT_PUSH_POLL_SECS).max(1),
            ),
            endpoint: ImapEndpoint {
                host: IMAP_HOST.into(),
                port: IMAP_PORT,
                tls: true,
            },
            tokeninfo_url: TOKENINFO_URL.into(),
            backoff_min: Duration::from_secs(2),
            backoff_max: Duration::from_secs(5 * 60),
            idle_reissue: IDLE_REISSUE,
        }
    }

    /// Settings for the `push` connection setting: `None` when push is off
    /// (absent, empty, `"off"` or `"none"`), an error for an unknown value.
    pub fn from_setting(
        value: Option<&str>,
        fallback_poll_secs: Option<u64>,
    ) -> Result<Option<Self>, String> {
        match value.map(str::trim) {
            None | Some("") | Some("off") | Some("none") => Ok(None),
            Some(PUSH_IMAP_IDLE) => Ok(Some(Self::imap_idle(fallback_poll_secs))),
            Some(other) => Err(format!(
                "unknown Gmail push mode \"{other}\" (expected \"{PUSH_IMAP_IDLE}\" or \"off\")"
            )),
        }
    }
}

/// What the push task shares with the sync loop.
#[derive(Default)]
pub(crate) struct PushState {
    /// Woken on every change notification and once after a reconnect.
    pub(crate) wake: Notify,
    /// An IDLE command is currently accepted by the server.
    pub(crate) healthy: AtomicBool,
    /// The token lacks [`auth::MAIL_SCOPE`]; push is waiting for `void setup`.
    pub(crate) missing_scope: AtomicBool,
}

impl PushState {
    pub(crate) fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Relaxed)
    }
}

/// How one IMAP session ended.
enum SessionEnd {
    Cancelled,
    /// The account address is not known yet (the first sync has not run).
    NotReady,
    MissingScope,
    Failed(anyhow::Error),
}

trait ImapStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ImapStream for T {}

impl GmailConnector {
    /// The push task: runs IMAP sessions until `cancel`, reconnecting with
    /// exponential backoff. Every reconnect that reaches IDLE wakes the sync
    /// loop once (catch-up of what happened while disconnected).
    pub(crate) async fn run_push(
        &self,
        settings: &PushSettings,
        db: &Database,
        cancel: &CancellationToken,
    ) {
        let state = &self.push_state;
        let mut status = StatusWriter {
            db,
            connection_id: &self.config_id,
            last: None,
        };
        let mut backoff = settings.backoff_min;
        let mut connected_before = false;
        let mut scope_warned = false;
        loop {
            let mut reached_idle = false;
            // Dropping the session on shutdown closes the socket; Gmail
            // needs no LOGOUT.
            let end = tokio::select! {
                _ = cancel.cancelled() => SessionEnd::Cancelled,
                end = self.push_session(settings, &mut status, &mut connected_before, &mut reached_idle) => end,
            };
            state.healthy.store(false, Ordering::Relaxed);
            if reached_idle {
                backoff = settings.backoff_min;
            }
            let wait = match end {
                SessionEnd::Cancelled => {
                    status.save(PushPhase::Stopped, None);
                    return;
                }
                SessionEnd::NotReady => {
                    status.save(PushPhase::WaitingForSync, None);
                    NOT_READY_WAIT.min(settings.backoff_max)
                }
                SessionEnd::MissingScope => {
                    status.save(PushPhase::MissingScope, None);
                    state.missing_scope.store(true, Ordering::Relaxed);
                    if !scope_warned {
                        scope_warned = true;
                        warn!(
                            connection_id = %self.config_id,
                            "Gmail push is enabled but the OAuth token lacks the {} scope; \
                             re-run `void setup` for this connection to enable push. \
                             Polling continues.",
                            auth::MAIL_SCOPE
                        );
                        void_core::status!(
                            "[gmail:{}] push (IMAP IDLE) needs a new permission: re-run `void setup` to enable push; polling meanwhile",
                            self.config_id
                        );
                    }
                    NO_SCOPE_RECHECK
                }
                SessionEnd::Failed(e) => {
                    status.save(PushPhase::Disconnected, Some(format!("{e:#}")));
                    warn!(
                        connection_id = %self.config_id,
                        retry_in_secs = backoff.as_secs_f32(),
                        "Gmail IMAP IDLE connection lost: {e:#}"
                    );
                    let wait = backoff;
                    backoff = (backoff * 2).min(settings.backoff_max);
                    wait
                }
            };
            tokio::select! {
                _ = cancel.cancelled() => {
                    status.save(PushPhase::Stopped, None);
                    return;
                }
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    async fn push_session(
        &self,
        settings: &PushSettings,
        status: &mut StatusWriter<'_>,
        connected_before: &mut bool,
        reached_idle: &mut bool,
    ) -> SessionEnd {
        let Some(email) = self.account.lock().expect("mutex").clone() else {
            return SessionEnd::NotReady;
        };
        let token = match self.push_access_token().await {
            Ok(token) => token,
            Err(e) => return SessionEnd::Failed(e.context("no usable OAuth token")),
        };
        match self.token_has_mail_scope(settings, &token).await {
            Ok(true) => self
                .push_state
                .missing_scope
                .store(false, Ordering::Relaxed),
            Ok(false) => return SessionEnd::MissingScope,
            Err(e) => return SessionEnd::Failed(e.context("cannot check the token's scopes")),
        }
        let stream = match tokio::time::timeout(IO_TIMEOUT, connect(&settings.endpoint)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => return SessionEnd::Failed(e),
            Err(_) => return SessionEnd::Failed(anyhow::anyhow!("IMAP connect timed out")),
        };
        let mut imap = ImapConn::new(stream);
        if let Err(e) = imap.open(&email, &token).await {
            return SessionEnd::Failed(e);
        }
        debug!(connection_id = %self.config_id, "Gmail IMAP session open, INBOX selected");
        loop {
            if let Err(e) = imap.start_idle(&self.push_state.wake).await {
                return SessionEnd::Failed(e);
            }
            if !*reached_idle {
                *reached_idle = true;
                self.push_state.healthy.store(true, Ordering::Relaxed);
                status.save(PushPhase::Connected, None);
                if *connected_before {
                    info!(connection_id = %self.config_id, "Gmail IMAP IDLE reconnected, catching up");
                    self.push_state.wake.notify_one();
                } else {
                    info!(connection_id = %self.config_id, "Gmail IMAP IDLE push active");
                }
                *connected_before = true;
            }
            if let Err(e) = imap
                .wait_idle(&self.push_state.wake, settings.idle_reissue)
                .await
            {
                return SessionEnd::Failed(e);
            }
            if let Err(e) = imap.end_idle(&self.push_state.wake).await {
                return SessionEnd::Failed(e);
            }
        }
    }

    /// The access token for IMAP, read (and refreshed) from the token file
    /// on each connect, so a token granted by a new `void setup` is used.
    async fn push_access_token(&self) -> anyhow::Result<String> {
        #[cfg(test)]
        if self.api_base_url.is_some() {
            return Ok("test-token".into());
        }
        Ok(auth::fresh_token(
            &self.http,
            &self.store_path,
            &self.config_id,
            self.credentials_file.as_deref(),
        )
        .await?
        .access_token)
    }

    /// Whether Google granted `token` the mail scope (`tokeninfo` lists the
    /// scopes of a live access token).
    async fn token_has_mail_scope(
        &self,
        settings: &PushSettings,
        token: &str,
    ) -> anyhow::Result<bool> {
        let answer = async {
            self.http
                .get(&settings.tokeninfo_url)
                .query(&[("access_token", token)])
                .send()
                .await?
                .error_for_status()?
                .json::<serde_json::Value>()
                .await
        };
        // The URL holds the token, and this error is logged and shown by
        // `void doctor`.
        let body = answer
            .await
            .map_err(|e| anyhow::Error::from(e.without_url()).context("Google tokeninfo failed"))?;
        Ok(has_mail_scope(body["scope"].as_str().unwrap_or_default()))
    }
}

fn has_mail_scope(scopes: &str) -> bool {
    scopes.split_whitespace().any(|s| s == auth::MAIL_SCOPE)
}

async fn connect(endpoint: &ImapEndpoint) -> anyhow::Result<Box<dyn ImapStream>> {
    let tcp = tokio::net::TcpStream::connect((endpoint.host.as_str(), endpoint.port)).await?;
    if !endpoint.tls {
        return Ok(Box::new(tcp));
    }
    let tls = tokio_native_tls::native_tls::TlsConnector::new()?;
    let tls = tokio_native_tls::TlsConnector::from(tls)
        .connect(&endpoint.host, tcp)
        .await?;
    Ok(Box::new(tls))
}

/// The SASL XOAUTH2 initial response for `user` with bearer `token`.
fn xoauth2(user: &str, token: &str) -> String {
    STANDARD.encode(format!("user={user}\x01auth=Bearer {token}\x01\x01"))
}

/// An untagged response that means the mailbox changed.
fn is_change(line: &str) -> bool {
    let mut words = line.strip_prefix("* ").unwrap_or("").split_whitespace();
    let numbered = words
        .next()
        .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty());
    numbered
        && words.next().is_some_and(|w| {
            ["EXISTS", "EXPUNGE", "FETCH"]
                .iter()
                .any(|k| w.eq_ignore_ascii_case(k))
        })
}

fn is_bye(line: &str) -> bool {
    line.get(..6)
        .is_some_and(|h| h.eq_ignore_ascii_case("* BYE "))
}

/// A literal announcement `{N}` (or `{N+}`) at the end of a line.
fn literal_len(line: &str) -> Option<usize> {
    let open = line.strip_suffix('}')?.rfind('{')?;
    line[open + 1..line.len() - 1]
        .trim_end_matches('+')
        .parse()
        .ok()
}

/// A minimal IMAP4rev1 client: just enough for AUTHENTICATE, SELECT and IDLE.
struct ImapConn {
    io: BufReader<Box<dyn ImapStream>>,
    /// Bytes of a line being read; kept across cancelled reads.
    partial: Vec<u8>,
    next_tag: u32,
    /// Tag of the IDLE command in progress.
    idle_tag: Option<String>,
}

impl ImapConn {
    fn new(stream: Box<dyn ImapStream>) -> Self {
        Self {
            io: BufReader::new(stream),
            partial: Vec::new(),
            next_tag: 0,
            idle_tag: None,
        }
    }

    fn tag(&mut self) -> String {
        self.next_tag += 1;
        format!("v{}", self.next_tag)
    }

    async fn send(&mut self, line: &str) -> anyhow::Result<()> {
        self.io.write_all(line.as_bytes()).await?;
        self.io.write_all(b"\r\n").await?;
        self.io.flush().await?;
        Ok(())
    }

    /// One raw line without its CRLF. Cancel-safe: the bytes of a line cut
    /// by a timeout stay in `partial` and the next call completes it.
    async fn read_raw_line(&mut self) -> anyhow::Result<String> {
        loop {
            let n = self.io.read_until(b'\n', &mut self.partial).await?;
            if self.partial.ends_with(b"\n") {
                break;
            }
            if n == 0 {
                anyhow::bail!("IMAP server closed the connection");
            }
            if self.partial.len() > MAX_LINE {
                anyhow::bail!("IMAP response line too long");
            }
        }
        let line = std::mem::take(&mut self.partial);
        let line = String::from_utf8_lossy(&line);
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }

    /// One response, literals (`{N}` + N bytes) inlined. Not cancel-safe;
    /// used outside the IDLE wait only.
    async fn read_response(&mut self) -> anyhow::Result<String> {
        let mut line = self.read_raw_line().await?;
        while let Some(len) = literal_len(&line) {
            if len > MAX_LINE {
                anyhow::bail!("IMAP literal too long");
            }
            let mut literal = vec![0; len];
            self.io.read_exact(&mut literal).await?;
            line.push_str(&String::from_utf8_lossy(&literal));
            line.push_str(&self.read_raw_line().await?);
        }
        Ok(line)
    }

    async fn read_response_timed(&mut self) -> anyhow::Result<String> {
        tokio::time::timeout(IO_TIMEOUT, self.read_response())
            .await
            .map_err(|_| anyhow::anyhow!("IMAP server did not answer in time"))?
    }

    /// Run `command` and read up to its tagged completion. A continuation
    /// request (`+ ...`, XOAUTH2's error challenge) is answered with an
    /// empty line, as SASL requires, and its decoded text kept for the error.
    async fn command(&mut self, command: &str, wake: Option<&Notify>) -> anyhow::Result<()> {
        let tag = self.tag();
        self.send(&format!("{tag} {command}")).await?;
        let verb = command.split_whitespace().next().unwrap_or(command);
        let mut challenge = None;
        loop {
            let line = self.read_response_timed().await?;
            if let Some(rest) = line.strip_prefix('+') {
                challenge = STANDARD
                    .decode(rest.trim())
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b).into_owned());
                self.send("").await?;
                continue;
            }
            if is_bye(&line) {
                anyhow::bail!("IMAP server closed the session: {line}");
            }
            if let Some(status) = line.strip_prefix(&format!("{tag} ")) {
                if status
                    .get(..2)
                    .is_some_and(|s| s.eq_ignore_ascii_case("OK"))
                {
                    return Ok(());
                }
                let detail = challenge.map(|c| format!(" ({c})")).unwrap_or_default();
                anyhow::bail!("IMAP {verb} refused: {status}{detail}");
            }
            if let Some(wake) = wake.filter(|_| is_change(&line)) {
                wake.notify_one();
            }
        }
    }

    /// Greeting, XOAUTH2 login, `SELECT INBOX`.
    async fn open(&mut self, user: &str, token: &str) -> anyhow::Result<()> {
        let greeting = self.read_response_timed().await?;
        if !greeting.starts_with("* OK") && !greeting.starts_with("* PREAUTH") {
            anyhow::bail!("unexpected IMAP greeting: {greeting}");
        }
        self.command(
            &format!("AUTHENTICATE XOAUTH2 {}", xoauth2(user, token)),
            None,
        )
        .await?;
        self.command("SELECT INBOX", None).await
    }

    /// Send `IDLE` and wait for the server's continuation.
    async fn start_idle(&mut self, wake: &Notify) -> anyhow::Result<()> {
        let tag = self.tag();
        self.send(&format!("{tag} IDLE")).await?;
        loop {
            let line = self.read_response_timed().await?;
            if line.starts_with('+') {
                self.idle_tag = Some(tag);
                return Ok(());
            }
            if line.starts_with(&format!("{tag} ")) {
                anyhow::bail!("IMAP IDLE refused: {line}");
            }
            if is_bye(&line) {
                anyhow::bail!("IMAP server closed the session: {line}");
            }
            if is_change(&line) {
                wake.notify_one();
            }
        }
    }

    /// Wait in IDLE, waking the sync on every change, until `reissue` has
    /// passed. A dropped connection, a `BYE` or a machine sleep is an error
    /// (reconnect).
    async fn wait_idle(&mut self, wake: &Notify, reissue: Duration) -> anyhow::Result<()> {
        let deadline = Instant::now() + reissue;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(());
            }
            let slice = (deadline - now).min(SLEEP_CHECK);
            let wall = SystemTime::now();
            match tokio::time::timeout(slice, self.read_raw_line()).await {
                Err(_) => {
                    let wall_gap = wall.elapsed().unwrap_or_default();
                    if wall_gap > slice + SLEEP_SLACK {
                        anyhow::bail!(
                            "the machine slept for {}s, reconnecting",
                            wall_gap.as_secs()
                        );
                    }
                }
                Ok(Err(e)) => return Err(e),
                Ok(Ok(line)) => {
                    if is_bye(&line) {
                        anyhow::bail!("IMAP server closed the session: {line}");
                    }
                    if is_change(&line) {
                        debug!(%line, "Gmail IMAP change notification");
                        wake.notify_one();
                    }
                }
            }
        }
    }

    /// Send `DONE` and read up to the IDLE command's completion. A server
    /// that does not answer means a dead connection.
    async fn end_idle(&mut self, wake: &Notify) -> anyhow::Result<()> {
        let Some(tag) = self.idle_tag.take() else {
            return Ok(());
        };
        self.send("DONE").await?;
        loop {
            let line = self.read_response_timed().await?;
            if let Some(status) = line.strip_prefix(&format!("{tag} ")) {
                if status
                    .get(..2)
                    .is_some_and(|s| s.eq_ignore_ascii_case("OK"))
                {
                    return Ok(());
                }
                anyhow::bail!("IMAP IDLE ended with: {status}");
            }
            if is_bye(&line) {
                anyhow::bail!("IMAP server closed the session: {line}");
            }
            if is_change(&line) {
                wake.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn change_notifications_are_recognised() {
        assert!(is_change("* 5 EXISTS"));
        assert!(is_change("* 3 EXPUNGE"));
        assert!(is_change("* 7 FETCH (FLAGS (\\Seen))"));
        assert!(is_change("* 5 exists"));
        assert!(!is_change("* 1 RECENT"));
        assert!(!is_change("* OK Still here"));
        assert!(!is_change("v1 OK EXISTS"));
        assert!(!is_change("* FLAGS (\\Seen)"));
    }

    #[test]
    fn xoauth2_matches_the_documented_format() {
        let decoded = STANDARD.decode(xoauth2("me@x.example", "ya29.t")).unwrap();
        assert_eq!(decoded, b"user=me@x.example\x01auth=Bearer ya29.t\x01\x01");
    }

    #[test]
    fn literal_announcements_are_parsed() {
        assert_eq!(literal_len("* LIST () \"/\" {5}"), Some(5));
        assert_eq!(literal_len("* X {12+}"), Some(12));
        assert_eq!(literal_len("* OK done"), None);
    }

    #[test]
    fn mail_scope_must_be_listed_exactly() {
        assert!(has_mail_scope(
            "https://www.googleapis.com/auth/gmail.modify https://mail.google.com/"
        ));
        assert!(!has_mail_scope(
            "https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.readonly"
        ));
    }

    #[test]
    fn push_setting_values() {
        assert!(PushSettings::from_setting(None, None).unwrap().is_none());
        assert!(PushSettings::from_setting(Some("off"), None)
            .unwrap()
            .is_none());
        let s = PushSettings::from_setting(Some("imap_idle"), None)
            .unwrap()
            .unwrap();
        assert_eq!(s.fallback_poll, Duration::from_secs(DEFAULT_PUSH_POLL_SECS));
        assert_eq!(s.endpoint.port, 993);
        assert!(s.endpoint.tls);
        let s = PushSettings::from_setting(Some("imap_idle"), Some(600))
            .unwrap()
            .unwrap();
        assert_eq!(s.fallback_poll, Duration::from_secs(600));
        let err = PushSettings::from_setting(Some("pubsub"), None).unwrap_err();
        assert!(err.contains("imap_idle"), "{err}");
    }
}
