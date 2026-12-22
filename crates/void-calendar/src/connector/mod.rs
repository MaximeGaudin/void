//! Google Calendar connector: token refresh, incremental sync, event CRUD, and `Connector` trait.

mod attendees;
mod connector_trait;
mod events;
mod mapping;
mod sync_ops;
mod types;

#[cfg(test)]
mod tests;

/// OAuth scopes Calendar asks for at setup.
pub const SCOPES: &str = "https://www.googleapis.com/auth/calendar.readonly \
                          https://www.googleapis.com/auth/calendar.events";

pub use types::{CalendarConnector, CreateEventParams, UpdateEventParams};
#[cfg(test)]
mod tests_regressions;
