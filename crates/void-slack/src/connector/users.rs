//! One user directory per connector, shared by the socket, catch-up and
//! saved-items paths.
//!
//! Filled by one `users.list` crawl (repeated at most once a day), kept
//! current by `user_change` / `team_join` events when Slack sends them, and
//! completed lazily with `users.info` on a cache miss, so a failed first
//! crawl no longer leaves live messages with raw user ids for the life of
//! the daemon.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use tracing::{debug, warn};

use crate::api::SlackUser;
use crate::connector::mapping::CachedUser;
use crate::connector::SlackConnector;

/// A full `users.list` crawl older than this is refreshed.
const FULL_REFRESH: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Default)]
pub(crate) struct UserDirectory {
    users: RwLock<Arc<HashMap<String, CachedUser>>>,
    loaded_at: RwLock<Option<SystemTime>>,
    /// Ids `users.info` could not resolve, so they are not asked again.
    unknown: RwLock<HashSet<String>>,
    /// Serialises full crawls: concurrent callers wait for the one running.
    refresh: tokio::sync::Mutex<()>,
}

pub(crate) fn cached_user_from(user: &SlackUser) -> CachedUser {
    let profile = user.profile.as_ref();
    let name = profile
        .and_then(|p| p.display_name.clone().filter(|n| !n.is_empty()))
        .or_else(|| user.real_name.clone())
        .unwrap_or_else(|| user.name.clone());
    let avatar_url = profile.and_then(|p| p.image_72.clone());
    CachedUser { name, avatar_url }
}

impl UserDirectory {
    pub(crate) fn snapshot(&self) -> Arc<HashMap<String, CachedUser>> {
        self.users.read().map(|u| u.clone()).unwrap_or_default()
    }

    fn get(&self, id: &str) -> Option<CachedUser> {
        self.users.read().ok().and_then(|u| u.get(id).cloned())
    }

    pub(crate) fn insert(&self, id: &str, user: CachedUser) {
        if let Ok(mut users) = self.users.write() {
            Arc::make_mut(&mut users).insert(id.to_string(), user);
        }
        if let Ok(mut unknown) = self.unknown.write() {
            unknown.remove(id);
        }
    }

    fn needs_full_refresh(&self) -> bool {
        match self.loaded_at.read().ok().and_then(|t| *t) {
            None => true,
            Some(at) => at.elapsed().map(|e| e > FULL_REFRESH).unwrap_or(true),
        }
    }
}

impl SlackConnector {
    /// The user directory, crawled first if it was never loaded (or is a
    /// day old). A failed crawl keeps what is already known.
    pub(crate) async fn users(&self) -> Arc<HashMap<String, CachedUser>> {
        if self.users.needs_full_refresh() {
            let _guard = self.users.refresh.lock().await;
            if self.users.needs_full_refresh() {
                match self.prefetch_users().await {
                    Ok(map) => {
                        if let Ok(mut users) = self.users.users.write() {
                            // Keep entries learned from events or users.info.
                            let mut merged = (**users).clone();
                            merged.extend(map);
                            *users = Arc::new(merged);
                        }
                        if let Ok(mut at) = self.users.loaded_at.write() {
                            *at = Some(SystemTime::now());
                        }
                    }
                    Err(e) => {
                        warn!(connection_id = %self.connection_id, error = %e, "Slack user list fetch failed, using cached users");
                    }
                }
            }
        }
        self.users.snapshot()
    }

    /// One user, from the directory or, on a miss, from `users.info`.
    pub(crate) async fn lookup_user(&self, user_id: &str) -> Option<CachedUser> {
        if let Some(u) = self.users.get(user_id) {
            return Some(u);
        }
        let known_unknown = self
            .users
            .unknown
            .read()
            .map(|u| u.contains(user_id))
            .unwrap_or(false);
        if known_unknown || user_id.is_empty() || user_id == "unknown" {
            return None;
        }
        debug!(user_id, "Slack user not cached, calling users.info");
        match self.api.users_info(user_id).await {
            Ok(resp) => match resp.user {
                Some(user) => {
                    let cached = cached_user_from(&user);
                    self.users.insert(&user.id, cached.clone());
                    Some(cached)
                }
                None => {
                    self.remember_unknown(user_id);
                    None
                }
            },
            Err(e) => {
                warn!(user_id, error = %e, "users.info failed");
                self.remember_unknown(user_id);
                None
            }
        }
    }

    fn remember_unknown(&self, user_id: &str) {
        if let Ok(mut unknown) = self.users.unknown.write() {
            unknown.insert(user_id.to_string());
        }
    }

    /// Apply a `user_change` / `team_join` event (`event.user`).
    pub(crate) fn apply_user_event(&self, event: &serde_json::Value) {
        let Some(user) = event
            .get("user")
            .and_then(|u| serde_json::from_value::<SlackUser>(u.clone()).ok())
        else {
            return;
        };
        self.users.insert(&user.id, cached_user_from(&user));
    }
}
