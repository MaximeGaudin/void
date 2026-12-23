//! Gmail API quota costs, from Google's published usage limits:
//! <https://developers.google.com/workspace/gmail/api/reference/quota>
//! (6,000 quota units per user per project per minute; 1,200,000 per project
//! per minute; each method has a fixed cost in units).

/// Units per minute Google allows per user and per OAuth project.
pub const PER_USER_UNITS_PER_MINUTE: u32 = 6_000;

pub const GET_PROFILE: u32 = 1;
pub const LABELS_LIST: u32 = 1;
pub const SETTINGS: u32 = 1;
pub const HISTORY_LIST: u32 = 2;
pub const MESSAGES_LIST: u32 = 5;
pub const MESSAGES_MODIFY: u32 = 5;
pub const DRAFTS_LIST: u32 = 5;
pub const THREADS_MODIFY: u32 = 10;
pub const DRAFTS_CREATE: u32 = 10;
pub const DRAFTS_DELETE: u32 = 10;
pub const DRAFTS_UPDATE: u32 = 15;
pub const ATTACHMENTS_GET: u32 = 20;
/// `messages.get` with `format=metadata`.
pub const MESSAGES_GET_METADATA: u32 = 20;
/// `drafts.get` with `format=metadata`.
pub const DRAFTS_GET_METADATA: u32 = 20;
/// `threads.get` with `format=minimal` (or metadata).
pub const THREADS_GET_MINIMAL: u32 = 40;
pub const BATCH_MODIFY: u32 = 50;
/// `messages.get` with `format=full`.
pub const MESSAGES_GET_FULL: u32 = 60;
/// `drafts.get` with `format=full` or `raw`.
pub const DRAFTS_GET_FULL: u32 = 60;
pub const MESSAGES_SEND: u32 = 100;
pub const DRAFTS_SEND: u32 = 100;
/// `threads.get` with `format=full`.
pub const THREADS_GET_FULL: u32 = 120;
