//! ntfy (<https://ntfy.sh>): push notifications. Send only: nothing is synced.

mod config;
mod connector;

pub use config::{validate_server, validate_topic, Priority, DEFAULT_SERVER};
pub use connector::{Notification, NtfyConnector};

pub const CONNECTOR_ID: &str = "ntfy";
