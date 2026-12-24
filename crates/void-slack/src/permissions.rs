//! The user scopes void asks for, and the check that the token has them.

use void_core::permissions::{missing_warning, permission, Permission};

/// What `void setup` asks to add to the Slack app, under "User Token Scopes".
pub const USER_SCOPES: [Permission; 21] = [
    permission("channels:history", "read messages in public channels"),
    permission("channels:read", "list public channels"),
    permission("channels:write", "mark public channels as read or unread"),
    permission("chat:write", "send messages as you"),
    permission("emoji:read", "list the workspace's own emoji"),
    permission("files:read", "download shared files"),
    permission("files:write", "upload and share files"),
    permission("groups:history", "read messages in private channels"),
    permission("groups:read", "list private channels"),
    permission("groups:write", "mark private channels as read or unread"),
    permission("im:history", "read messages in DMs"),
    permission("im:read", "list DMs"),
    permission("im:write", "open DMs and mark them as read or unread"),
    permission("mpim:history", "read messages in group DMs"),
    permission("mpim:read", "list group DMs"),
    permission(
        "mpim:write",
        "open group DMs and mark them as read or unread",
    ),
    permission("reactions:read", "read emoji reactions"),
    permission("reactions:write", "add and remove emoji reactions"),
    permission("search:read", "read Saved for Later"),
    permission("usergroups:read", "read the names of user groups"),
    permission("users:read", "read the names of people"),
];

const FIX: &str = "Add what is missing to your Slack app at https://api.slack.com/apps (OAuth & \
                   Permissions > User Token Scopes), reinstall the app, put the token in void \
                   with `void setup` if it changed, then run `void sync restart`";

pub(crate) fn warning(granted: &[String]) -> Option<String> {
    missing_warning(&USER_SCOPES, |s| granted.iter().any(|g| g == s), FIX)
}
