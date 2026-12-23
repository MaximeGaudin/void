//! The notification reasons a connection syncs (its `reasons` setting).

/// Reasons `reasons` accepts: those of GitHub's REST documentation for a
/// thread the user takes part in, the only ones void asks for
/// (`participating=true`).
pub const REASONS: [&str; 7] = [
    "mention",
    "team_mention",
    "assign",
    "author",
    "comment",
    "state_change",
    "manual",
];

/// Reasons synced when the connection sets none.
pub const DEFAULT_REASONS: &[&str] = &["mention", "team_mention", "assign", "author", "comment"];

/// Check and normalise the `reasons` setting.
pub fn parse_reasons<'a>(
    values: impl IntoIterator<Item = &'a str>,
) -> anyhow::Result<Vec<&'static str>> {
    values
        .into_iter()
        .map(|value| {
            let value = value.trim().to_lowercase();
            if value == "review_requested" {
                anyhow::bail!(
                    "reasons: remove \"review_requested\", review requests are always synced"
                );
            }
            REASONS
                .into_iter()
                .find(|reason| *reason == value)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "reasons: unknown notification reason \"{value}\" (known: {})",
                        REASONS.join(", ")
                    )
                })
        })
        .collect()
}

/// What a message shows for a notification.
pub(crate) fn label(reason: &str, subject_type: &str) -> &'static str {
    match (reason, subject_type) {
        ("mention", _) => "Mention",
        ("team_mention", _) => "Team mention",
        ("assign", _) => "Assigned to you",
        ("author", "PullRequest") => "PR comment",
        ("author", "Issue") => "Update on your issue",
        ("author", _) => "Update on your thread",
        ("comment", _) => "Update on a thread you commented on",
        ("state_change", _) => "State change",
        ("manual", _) => "Update on a thread you follow",
        _ => "Notification",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_normalised_and_unknown_ones_refused() {
        assert_eq!(
            parse_reasons(["Assign ", "state_change"]).unwrap(),
            ["assign", "state_change"]
        );
        let unknown = parse_reasons(["asign"]).unwrap_err().to_string();
        assert!(unknown.contains("\"asign\"") && unknown.contains("assign, author"));
        let review = parse_reasons(["review_requested"]).unwrap_err().to_string();
        assert!(review.contains("always synced"), "{review}");
    }

    #[test]
    fn every_reason_has_its_label() {
        for reason in REASONS {
            assert_ne!(label(reason, "Issue"), "Notification", "{reason}");
        }
        assert_ne!(label("author", "Issue"), label("author", "PullRequest"));
    }
}
