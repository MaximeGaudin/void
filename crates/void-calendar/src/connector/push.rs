//! Opt-in push notifications for Calendar (`events.watch`, audit CAL-09).
//!
//! Google can POST to an HTTPS URL whenever an event of a calendar changes.
//! This only works when the daemon is reachable from the internet (a
//! remote-store server behind a reverse proxy with a public certificate), so
//! it is off unless a connection sets both `push_url` (the public URL Google
//! calls) and `push_listen` (the local address the proxy forwards to).
//!
//! When it is on, the connector:
//! - opens one channel per calendar, with a random id and a random token,
//!   kept in `sync_state` (`push_channel:<calendar>`) with its expiry;
//! - renews a channel some hours before it expires (or when `push_url`
//!   changed), opening the new one before stopping the old one;
//! - serves HTTP on `push_listen`, answers 200 at once to a POST whose
//!   `X-Goog-Channel-ID` / `X-Goog-Channel-Token` match a live channel (403
//!   otherwise) and then runs the usual `syncToken` sync of that calendar,
//!   folding a burst of notifications into one sync;
//! - keeps polling as a fallback, every 15 minutes (or the configured period
//!   if longer) once every calendar's channel has delivered a notification,
//!   which proves Google can reach the daemon.
//!
//! The notification body carries no event data: it only says "something
//! changed", the data still comes from the authenticated API.

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::Empty;
use hyper::body::Bytes;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use void_core::db::Database;

use super::types::CalendarConnector;
use crate::api::CalendarApiClient;

/// Renew a channel once it expires within this margin.
pub(crate) const RENEW_MARGIN_SECS: i64 = 6 * 3600;
/// How often channels are checked for renewal. No network call is made
/// unless a channel is missing, due or points at an old URL.
pub(crate) const RENEW_CHECK: Duration = Duration::from_secs(10 * 60);
/// Notifications arriving within this delay are folded into one sync.
pub(crate) const DEBOUNCE: Duration = Duration::from_secs(2);
/// Poll period while push is healthy; the poll stays as a fallback.
pub(crate) const HEALTHY_POLL_SECS: u64 = 15 * 60;
/// Channel lifetime assumed when Google returns no expiration.
const DEFAULT_TTL_SECS: i64 = 24 * 3600;
/// Upper bound on the request head the listener reads.
const MAX_HEAD_BYTES: usize = 16 * 1024;

/// Push settings of one Calendar connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushConfig {
    /// Public HTTPS URL Google POSTs notifications to.
    pub url: String,
    /// Local address the listener binds (the reverse proxy's upstream).
    pub listen: SocketAddr,
}

impl PushConfig {
    /// Build from the `push_url` / `push_listen` settings: `None` when
    /// `push_url` is unset (a `push_listen` alone is kept for later and
    /// unused, so the two can be set one after the other), an error when
    /// `push_url` has no `push_listen` or a value is invalid.
    pub fn from_settings(url: Option<&str>, listen: Option<&str>) -> anyhow::Result<Option<Self>> {
        let url = url.map(str::trim).filter(|s| !s.is_empty());
        let listen = listen
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|l| {
                l.parse::<SocketAddr>().map_err(|e| {
                    anyhow::anyhow!("push_listen '{l}' is not an address like 127.0.0.1:8787: {e}")
                })
            })
            .transpose()?;
        let (url, listen) = match (url, listen) {
            (None, _) => return Ok(None),
            (Some(u), Some(l)) => (u, l),
            (Some(_), None) => anyhow::bail!(
                "calendar push needs both push_url (public HTTPS URL) and push_listen \
                 (local address, e.g. 127.0.0.1:8787): set push_listen first"
            ),
        };
        let parsed = reqwest::Url::parse(url)
            .map_err(|e| anyhow::anyhow!("push_url '{url}' is not a URL: {e}"))?;
        if parsed.scheme() != "https" || parsed.host_str().is_none_or(str::is_empty) {
            anyhow::bail!("push_url '{url}' must be an https:// URL (Google refuses plain HTTP)");
        }
        Ok(Some(Self {
            url: url.to_string(),
            listen,
        }))
    }
}

/// The push channels a connection has stored, for `void doctor` (which
/// runs outside the daemon and reads them from the store).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushChannelsSummary {
    /// Stored channels (one per calendar).
    pub total: usize,
    /// Channels Google has reached at least once.
    pub verified: usize,
    /// Channels past their expiry (Google no longer sends on them).
    pub expired: usize,
    /// Live channels the daemon is due to renew (within the renewal margin).
    pub expiring: usize,
    /// Earliest expiry of a live channel, Unix milliseconds.
    pub next_expiry_ms: Option<i64>,
}

/// Summarise the channels stored for `connection_id` at `now_ms`.
pub fn push_channels_summary(
    db: &Database,
    connection_id: &str,
    now_ms: i64,
) -> anyhow::Result<PushChannelsSummary> {
    let mut out = PushChannelsSummary::default();
    for (conn, key, value) in db.list_sync_states()? {
        if conn != connection_id || !key.starts_with("push_channel:") {
            continue;
        }
        let Ok(channel) = serde_json::from_str::<StoredChannel>(&value) else {
            continue; // empty = none
        };
        out.total += 1;
        out.verified += usize::from(channel.verified);
        if channel.expiration <= now_ms {
            out.expired += 1;
            continue;
        }
        if channel.expiration - now_ms < RENEW_MARGIN_SECS * 1000 {
            out.expiring += 1;
        }
        out.next_expiry_ms = Some(
            out.next_expiry_ms
                .map_or(channel.expiration, |e| e.min(channel.expiration)),
        );
    }
    Ok(out)
}

/// One notification channel, as stored in `sync_state`.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct StoredChannel {
    pub id: String,
    pub token: String,
    pub resource_id: String,
    /// Expiry, Unix milliseconds.
    pub expiration: i64,
    /// The `push_url` the channel was opened for.
    pub address: String,
    /// A notification arrived on this channel: Google can reach us.
    #[serde(default)]
    pub verified: bool,
}

// Manual `Debug` so the token is never dumped by `{:?}`.
impl std::fmt::Debug for StoredChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredChannel")
            .field("id", &self.id)
            .field("token", &void_core::config::redact_token(&self.token))
            .field("resource_id", &self.resource_id)
            .field("expiration", &self.expiration)
            .field("address", &self.address)
            .field("verified", &self.verified)
            .finish()
    }
}

/// A channel the listener accepts.
#[derive(Clone)]
pub(crate) struct LiveChannel {
    pub cal_id: String,
    pub token: String,
}

// Manual `Debug` so the token is never dumped by `{:?}`.
impl std::fmt::Debug for LiveChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveChannel")
            .field("cal_id", &self.cal_id)
            .field("token", &void_core::config::redact_token(&self.token))
            .finish()
    }
}

/// Channels the listener accepts, by channel id. Shared between the
/// listener and the sync loop; an old channel stays until it is stopped.
pub(crate) type Registry = Arc<Mutex<HashMap<String, LiveChannel>>>;

/// An accepted notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Notice {
    pub channel_id: String,
    pub cal_id: String,
    /// `X-Goog-Resource-State: sync`, sent once when a channel opens; it
    /// reports no change.
    pub sync_message: bool,
}

/// Compare two secrets without stopping at the first difference.
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Accept a request only when it is a POST naming a live channel with its
/// token.
pub(crate) fn check_request(
    method: &Method,
    headers: &HeaderMap,
    registry: &Registry,
) -> Result<Notice, StatusCode> {
    if method != Method::POST {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let (Some(channel_id), Some(token)) =
        (header("x-goog-channel-id"), header("x-goog-channel-token"))
    else {
        return Err(StatusCode::FORBIDDEN);
    };
    let live = registry
        .lock()
        .expect("push registry mutex")
        .get(channel_id)
        .cloned();
    match live {
        Some(live) if same_secret(live.token.as_bytes(), token.as_bytes()) => Ok(Notice {
            channel_id: channel_id.to_string(),
            cal_id: live.cal_id,
            sync_message: header("x-goog-resource-state") == Some("sync"),
        }),
        _ => Err(StatusCode::FORBIDDEN),
    }
}

fn respond(
    method: &Method,
    headers: &HeaderMap,
    registry: &Registry,
    tx: &mpsc::UnboundedSender<Notice>,
) -> Response<Empty<Bytes>> {
    let status = match check_request(method, headers, registry) {
        Ok(notice) => {
            debug!(channel = %notice.channel_id, calendar = %notice.cal_id, "calendar push notification");
            let _ = tx.send(notice);
            StatusCode::OK
        }
        Err(status) => {
            debug!(%status, "calendar push request rejected");
            status
        }
    };
    let mut resp = Response::new(Empty::new());
    *resp.status_mut() = status;
    resp
}

/// Serve notifications on `listener` until `cancel` fires. Each accepted
/// notification is answered at once and handed to the sync loop via `tx`.
pub(crate) async fn serve(
    listener: TcpListener,
    registry: Registry,
    tx: mpsc::UnboundedSender<Notice>,
    cancel: CancellationToken,
) {
    loop {
        let (stream, peer) = tokio::select! {
            _ = cancel.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(e) => {
                    warn!("calendar push listener: accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
        };
        let registry = registry.clone();
        let tx = tx.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                let resp = respond(req.method(), req.headers(), &registry, &tx);
                async move { Ok::<_, std::convert::Infallible>(resp) }
            });
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10))
                .max_buf_size(MAX_HEAD_BYTES)
                .serve_connection(hyper_util::rt::TokioIo::new(stream), svc);
            tokio::select! {
                res = conn => if let Err(e) = res {
                    debug!(%peer, "calendar push connection ended: {e}");
                },
                _ = cancel.cancelled() => {}
            }
        });
    }
}

fn random_secret() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

impl CalendarConnector {
    fn channel_key(cal_id: &str) -> String {
        format!("push_channel:{cal_id}")
    }

    /// The stored channel of `cal_id`; an empty or unreadable value is none.
    pub(crate) fn stored_channel(&self, db: &Database, cal_id: &str) -> Option<StoredChannel> {
        db.get_sync_state(&self.connection_id, &Self::channel_key(cal_id))
            .ok()
            .flatten()
            .filter(|v| !v.is_empty())
            .and_then(|v| serde_json::from_str(&v).ok())
    }

    fn store_channel(
        &self,
        db: &Database,
        cal_id: &str,
        channel: Option<&StoredChannel>,
    ) -> anyhow::Result<()> {
        // The store has no delete for sync state: an empty value is none.
        let value = match channel {
            Some(c) => serde_json::to_string(c)?,
            None => String::new(),
        };
        db.set_sync_state(&self.connection_id, &Self::channel_key(cal_id), &value)?;
        Ok(())
    }

    fn accept_channel(&self, cal_id: &str, id: &str, token: &str) {
        self.push_channels
            .lock()
            .expect("push registry mutex")
            .insert(
                id.to_string(),
                LiveChannel {
                    cal_id: cal_id.to_string(),
                    token: token.to_string(),
                },
            );
    }

    fn forget_channel(&self, id: &str) {
        self.push_channels
            .lock()
            .expect("push registry mutex")
            .remove(id);
    }

    /// Open a channel for `cal_id`, store it and accept its notifications.
    async fn open_channel(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
        push: &PushConfig,
    ) -> anyhow::Result<StoredChannel> {
        let id = uuid::Uuid::new_v4().to_string();
        let token = random_secret();
        // Accepted before the call: Google sends its `sync` message as soon
        // as the channel exists, possibly before its answer reaches us.
        self.accept_channel(cal_id, &id, &token);
        let resp = match api.watch_events(cal_id, &id, &token, &push.url).await {
            Ok(resp) => resp,
            Err(e) => {
                self.forget_channel(&id);
                return Err(e.into());
            }
        };
        let channel = StoredChannel {
            resource_id: resp.resource_id.unwrap_or_default(),
            expiration: resp.expiration.unwrap_or_else(|| {
                (chrono::Utc::now() + chrono::Duration::seconds(DEFAULT_TTL_SECS))
                    .timestamp_millis()
            }),
            address: push.url.clone(),
            verified: false,
            id,
            token,
        };
        if let Err(e) = self.store_channel(db, cal_id, Some(&channel)) {
            self.close_channel(api, &channel).await;
            return Err(e);
        }
        info!(connection_id = %self.connection_id, calendar = %cal_id, channel = %channel.id,
              expires = channel.expiration / 1000, "Calendar push channel opened");
        Ok(channel)
    }

    /// Stop `channel` at Google and stop accepting it.
    async fn close_channel(&self, api: &CalendarApiClient, channel: &StoredChannel) {
        self.forget_channel(&channel.id);
        if let Err(e) = api.stop_channel(&channel.id, &channel.resource_id).await {
            // It expires on its own; its notifications are now refused.
            warn!(connection_id = %self.connection_id, channel = %channel.id, "cannot stop Calendar push channel: {e}");
        }
    }

    /// Make sure every calendar has a live channel for `push.url`: open the
    /// missing ones, renew those expiring within [`RENEW_MARGIN_SECS`] or
    /// opened for another URL (new channel first, then the old one is
    /// stopped). Failures are logged; polling covers for them and the next
    /// check retries.
    pub(crate) async fn ensure_channels(&self, db: &Database, push: &PushConfig) {
        let renew_before =
            (chrono::Utc::now() + chrono::Duration::seconds(RENEW_MARGIN_SECS)).timestamp_millis();
        let mut api = None;
        for cal_id in &self.calendar_ids {
            let stored = self.stored_channel(db, cal_id);
            if let Some(c) = &stored {
                self.accept_channel(cal_id, &c.id, &c.token);
                if c.address == push.url && c.expiration > renew_before {
                    continue;
                }
            }
            if api.is_none() {
                match self.get_client().await {
                    Ok(client) => api = Some(client),
                    Err(e) => {
                        warn!(connection_id = %self.connection_id, "Calendar push: cannot open channels: {e}");
                        return;
                    }
                }
            }
            let api = api.as_ref().expect("client set above");
            match self.open_channel(api, db, cal_id, push).await {
                Ok(_) => {
                    if let Some(old) = &stored {
                        self.close_channel(api, old).await;
                    }
                }
                Err(e) => {
                    warn!(connection_id = %self.connection_id, calendar = %cal_id, "Calendar push: watch failed: {e}")
                }
            }
        }
    }

    /// Push is off: stop the channels a previous run left open, if any.
    pub(crate) async fn stop_stored_channels(&self, db: &Database) {
        let stored: Vec<(&String, StoredChannel)> = self
            .calendar_ids
            .iter()
            .filter_map(|cal_id| Some((cal_id, self.stored_channel(db, cal_id)?)))
            .collect();
        if stored.is_empty() {
            return;
        }
        let api = match self.get_client().await {
            Ok(api) => api,
            Err(e) => {
                warn!(connection_id = %self.connection_id, "Calendar push: cannot stop old channels: {e}");
                return;
            }
        };
        for (cal_id, channel) in stored {
            self.close_channel(&api, &channel).await;
            if let Err(e) = self.store_channel(db, cal_id, None) {
                warn!(connection_id = %self.connection_id, "Calendar push: {e}");
            }
        }
        info!(connection_id = %self.connection_id, "Calendar push off: old channels stopped");
    }

    /// Record that Google reached us on the channel of `notice`.
    fn mark_verified(&self, db: &Database, notice: &Notice) {
        if let Some(mut channel) = self.stored_channel(db, &notice.cal_id) {
            if channel.id == notice.channel_id && !channel.verified {
                channel.verified = true;
                if let Err(e) = self.store_channel(db, &notice.cal_id, Some(&channel)) {
                    warn!(connection_id = %self.connection_id, "Calendar push: {e}");
                }
            }
        }
    }

    /// Push is healthy when every calendar has an unexpired channel on which
    /// a notification already arrived.
    pub(crate) fn push_healthy(&self, db: &Database) -> bool {
        let now = chrono::Utc::now().timestamp_millis();
        self.calendar_ids.iter().all(|cal_id| {
            self.stored_channel(db, cal_id)
                .is_some_and(|c| c.verified && c.expiration > now)
        })
    }

    /// Poll period: slower while push is healthy, never faster than the
    /// configured one.
    pub(crate) fn poll_period(&self, push_healthy: bool) -> Duration {
        let secs = if push_healthy {
            self.poll_interval_secs.max(HEALTHY_POLL_SECS)
        } else {
            self.poll_interval_secs
        };
        Duration::from_secs(secs)
    }

    fn take_notice(&self, db: &Database, notice: Notice, pending: &mut BTreeSet<String>) {
        self.mark_verified(db, &notice);
        if !notice.sync_message {
            pending.insert(notice.cal_id);
        }
    }

    /// The sync loop with push on. Falls back to polling only when the
    /// listener cannot bind.
    pub(crate) async fn run_with_push(
        &self,
        db: &Database,
        cancel: CancellationToken,
        push: &PushConfig,
    ) {
        let listener = match TcpListener::bind(push.listen).await {
            Ok(l) => l,
            Err(e) => {
                error!(connection_id = %self.connection_id, listen = %push.listen,
                       "Calendar push: cannot listen ({e}); polling only");
                return self.run_polling(db, cancel).await;
            }
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let server_cancel = cancel.child_token();
        // Also frees the port if this function panics and is started again.
        let _stop_server = server_cancel.clone().drop_guard();
        tokio::spawn(serve(
            listener,
            self.push_channels.clone(),
            tx,
            server_cancel.clone(),
        ));
        info!(connection_id = %self.connection_id, listen = %push.listen, url = %push.url,
              "Calendar push listener started");
        self.ensure_channels(db, push).await;

        let mut renew =
            tokio::time::interval_at(tokio::time::Instant::now() + RENEW_CHECK, RENEW_CHECK);
        renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // First poll right away, as without push: it catches up on changes
        // made while the daemon was down.
        let mut next_poll = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep_until(next_poll) => {
                    if let Err(e) = self.incremental_sync(db).await {
                        error!(connection_id = %self.connection_id, "incremental sync error: {e}");
                    }
                    next_poll = tokio::time::Instant::now() + self.poll_period(self.push_healthy(db));
                }
                _ = renew.tick() => self.ensure_channels(db, push).await,
                Some(notice) = rx.recv() => {
                    let mut pending = BTreeSet::new();
                    self.take_notice(db, notice, &mut pending);
                    if pending.is_empty() {
                        continue;
                    }
                    let debounce = tokio::time::sleep(DEBOUNCE);
                    tokio::pin!(debounce);
                    loop {
                        tokio::select! {
                            _ = &mut debounce => break,
                            _ = cancel.cancelled() => break,
                            Some(n) = rx.recv() => self.take_notice(db, n, &mut pending),
                        }
                    }
                    if cancel.is_cancelled() {
                        break;
                    }
                    let ids: Vec<&str> = pending.iter().map(String::as_str).collect();
                    info!(connection_id = %self.connection_id, calendars = ?ids, "Calendar push: syncing");
                    if let Err(e) = self.sync_calendars(db, &ids).await {
                        error!(connection_id = %self.connection_id, "push-triggered sync error: {e}");
                    }
                }
            }
        }
        server_cancel.cancel();
        info!(connection_id = %self.connection_id, "Calendar sync cancelled");
    }
}
