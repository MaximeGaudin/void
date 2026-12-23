//! Client for the private "Voyager" API that linkedin.com itself uses.
//!
//! Rust port of the messaging part of `pkg/linkedingo` from mautrix-linkedin
//! (<https://github.com/mautrix/linkedin>, commit 095f5815), Copyright (C)
//! 2025 Sumner Evans and contributors, licensed under the GNU AGPL v3 or
//! later. When LinkedIn changes something, look at how `linkedingo` followed:
//! the GraphQL query ids in [`client`] are the part that changes most, and
//! `scripts/check-linkedin-upstream.sh` compares them. [`contract`] checks
//! every response and says what no longer matches.
//!
//! The API is undocumented and LinkedIn does not allow automated access to
//! it. It never marks as read or acknowledges, and only sends what the user asks,
//! and [`limiter`] bounds every request it makes.

mod client;
mod contract;
#[cfg(test)]
mod contract_tests;
mod limiter;
mod report;
mod session;
mod shape;
mod types;

pub use client::{Recipient, VoyagerClient, BASE_URL};
pub(crate) use limiter::random_up_to;
pub use limiter::Limits;
pub use report::{sidecar_files, ApiReport};
pub use session::{is_complete_request, Session};
pub use types::{Collection, Conversation, Me, Message, Participant, RenderContent};
