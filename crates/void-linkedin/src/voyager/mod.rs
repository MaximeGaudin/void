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
//! Listing posts comes from open-linkedin-api (MIT, Copyright (c) 2025 Jose
//! Antonio Barba Rodríguez), commenting from lugh (MIT, Copyright (c) 2026
//! Jovan Frandika).
//!
//! Invitations come from open-linkedin-api too, and from LinkedinMechaWarrior
//! (MIT, <https://github.com/MarcZX10/LinkedinMechaWarrior>), which read them
//! from LinkedIn in November 2026. void has not: neither the list nor the
//! answers were tried on a real account.
//!
//! Reactions and quoted messages come from `linkedingo` too. void has not tried
//! them on a real account: captured messages all had an empty
//! `reactionSummaries` and no quote.
//!
//! The API is undocumented and LinkedIn does not allow automated access to
//! it. It never marks as read or acknowledges, and only sends what the user asks,
//! and [`limiter`] bounds every request it makes.

mod client;
mod contract;
#[cfg(test)]
mod contract_tests;
mod limiter;
mod media;
mod report;
mod session;
mod shape;
mod types;

pub use client::{Category, Quote, Recipient, VoyagerClient, BASE_URL};
pub(crate) use client::{COMMENTS_PER_PAGE, INVITATIONS_PER_PAGE, POSTS_PER_PAGE};
pub(crate) use limiter::random_up_to;
pub use limiter::{Limits, LIMITED};
pub(crate) use media::mime_type_of;
pub use media::{OutgoingFile, MAX_UPLOAD_BYTES};
pub use report::{sidecar_files, ApiReport};
pub use session::{is_complete_request, Session};
pub use types::{
    Attachment, Collection, Comment, Conversation, InvitationView, LastMessage, Me, Message,
    MutualConnections, Participant, Post, ReactionSummary, ReceivedInvitation, RenderContent,
};
