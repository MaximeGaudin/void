//! Google Calendar connector: token refresh, incremental sync, event CRUD, and `Connector` trait.

mod attendees;
mod connector_trait;
mod events;
mod mapping;
mod push;
mod sync_ops;
mod types;

#[cfg(test)]
mod tests;

use void_core::permissions::{permission, Permission};

/// OAuth scopes Calendar asks for at setup.
pub const SCOPES: &str = "https://www.googleapis.com/auth/calendar.readonly \
                          https://www.googleapis.com/auth/calendar.events";

/// What each of [`SCOPES`] is for.
pub(crate) const PERMISSIONS: [Permission; 2] = [
    permission("calendar.readonly", "read your calendars"),
    permission(
        "calendar.events",
        "create, change, answer and delete events",
    ),
];

/// Whether a granted Calendar scope covers another.
pub(crate) fn includes(granted: &str, _needed: &str) -> bool {
    granted == "calendar"
}

pub use push::{push_channels_summary, PushChannelsSummary, PushConfig};
pub use types::{CalendarConnector, CreateEventParams, UpdateEventParams};

/// The OAuth token file of a Calendar connection. It used to be
/// `{id}-token.json`, the Gmail file name, so a Gmail and a Calendar
/// connection with the same id overwrote each other's token (CMD-15).
pub fn calendar_token_path(
    store_path: &std::path::Path,
    connection_id: &str,
) -> std::path::PathBuf {
    store_path.join(format!("{connection_id}-calendar-token.json"))
}

/// Before the first use of [`calendar_token_path`], copy the token from the
/// former shared file name. The former file is left in place: it may be a
/// Gmail connection's token.
///
/// Also called by `void setup` before renaming a Calendar connection: the
/// former file is keyed by the old id, so once the connection has a new id
/// the copy could no longer find it.
pub fn migrate_legacy_token(store_path: &std::path::Path, connection_id: &str) {
    let path = calendar_token_path(store_path, connection_id);
    let legacy = void_gmail::auth::token_cache_path(store_path, connection_id);
    if path.exists() || !legacy.exists() {
        return;
    }
    match void_gmail::auth::TokenCache::load(&legacy).and_then(|t| t.save(&path)) {
        Ok(()) => tracing::info!(connection_id, "calendar token copied to {}", path.display()),
        Err(e) => {
            tracing::warn!(connection_id, error = %e, "cannot migrate the calendar token file")
        }
    }
}
#[cfg(test)]
mod tests_push;
#[cfg(test)]
mod tests_regressions;
