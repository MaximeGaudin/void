//! Gmail CLI subcommands (search, thread, labels, drafts, attachments).

mod args;
mod handlers;

pub use args::*;

pub async fn run(args: &GmailArgs) -> anyhow::Result<()> {
    handlers::dispatch(args).await
}

/// Turn an id printed by void (`{connection}-{gmail_id}`, where the prefix is
/// the connection id or the account's e-mail address) into the bare Gmail id
/// the API expects. A bare Gmail id is returned unchanged.
///
/// The known connection id is stripped first. Otherwise the part after the
/// last `-` is used when it is hexadecimal: Gmail message and thread ids are
/// hex and never contain `-`, while the prefix may (`gmail-...`,
/// `me@my-company.com-...`).
pub(super) fn to_gmail_id<'a>(id: &'a str, connection_id: &str) -> &'a str {
    if !connection_id.is_empty() {
        if let Some(rest) = id
            .strip_prefix(connection_id)
            .and_then(|r| r.strip_prefix('-'))
        {
            if !rest.is_empty() {
                return rest;
            }
        }
    }
    match id.rsplit_once('-') {
        Some((_, tail)) if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_hexdigit()) => {
            tail
        }
        _ => id,
    }
}

#[cfg(test)]
mod tests {
    use super::to_gmail_id;

    #[test]
    fn strips_email_prefix() {
        assert_eq!(
            to_gmail_id("owner@example.com-19c9ae5982d4b217", "work"),
            "19c9ae5982d4b217"
        );
        assert_eq!(
            to_gmail_id("me@maxime.ly-abcdef1234567890", ""),
            "abcdef1234567890"
        );
    }

    #[test]
    fn strips_hyphenated_domain_prefix() {
        assert_eq!(
            to_gmail_id("me@my-company.com-19c9ae5982d4b217", "work"),
            "19c9ae5982d4b217"
        );
    }

    #[test]
    fn strips_non_email_connection_id() {
        assert_eq!(
            to_gmail_id("gmail-19c9ae5982d4b217", "gmail"),
            "19c9ae5982d4b217"
        );
        assert_eq!(
            to_gmail_id("my-work-19c9ae5982d4b217", "my-work"),
            "19c9ae5982d4b217"
        );
    }

    #[test]
    fn bare_and_malformed_ids_pass_through() {
        assert_eq!(to_gmail_id("19c9ae5982d4b217", "gmail"), "19c9ae5982d4b217");
        assert_eq!(to_gmail_id("weird@nodash", "gmail"), "weird@nodash");
        assert_eq!(to_gmail_id("not-a-hex-id", ""), "not-a-hex-id");
        assert_eq!(to_gmail_id("", "gmail"), "");
    }
}
