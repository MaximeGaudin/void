mod client;
mod message;
pub mod quota;
mod rate_limit;
pub mod retry;
mod types;
mod view;

#[cfg(test)]
mod tests;

pub use client::{build_http_client, open_limiter_store, GmailApiClient};
pub use message::decode_attachment_data;
pub use rate_limit::StoreRateLimiter;
pub use retry::{Idempotency, RetryPolicy, SendRetrying, SendRetryingNonIdempotent};
pub use types::*;
pub use view::MessageView;
