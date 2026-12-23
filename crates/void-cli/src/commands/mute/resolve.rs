use void_core::db::Database;
use void_core::models::Conversation;

/// Conversations named by `target`, in this order:
/// 1. a conversation id;
/// 2. conversations whose name is `target` (case-insensitive);
/// 3. the conversation whose name contains `target`, when it is the only one.
///
/// Several matches at step 2 or 3 are an error listing them, unless
/// `all_matches` is set. No match is an empty list.
pub(crate) fn resolve_targets_with(
    db: &Database,
    target: &str,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    all_matches: bool,
) -> anyhow::Result<Vec<Conversation>> {
    if let Some(conv) = db.get_conversation(target)? {
        if connection_filter.is_some_and(|filter| !conv.connection_id.contains(filter)) {
            return Ok(vec![]);
        }
        if connector_filter.is_some_and(|filter| conv.connector != filter) {
            return Ok(vec![]);
        }
        return Ok(vec![conv]);
    }

    let lower = target.to_lowercase();
    let contains: Vec<Conversation> =
        find_conversations_by_name(db, &lower, connection_filter, connector_filter)?;
    let exact: Vec<Conversation> = contains
        .iter()
        .filter(|c| c.name.as_deref().is_some_and(|n| n.to_lowercase() == lower))
        .cloned()
        .collect();
    let matches = if exact.is_empty() { contains } else { exact };
    if matches.len() > 1 && !all_matches {
        let list: Vec<String> = matches
            .iter()
            .take(10)
            .map(|c| format!("{} ({})", c.name.as_deref().unwrap_or("?"), c.id))
            .collect();
        anyhow::bail!(
            "\"{target}\" matches {} conversations: {}{}. Use a conversation id or the exact name, or pass --all-matches",
            matches.len(),
            list.join(", "),
            if matches.len() > 10 { ", ..." } else { "" }
        );
    }
    Ok(matches)
}

/// [`resolve_targets_with`] refusing ambiguous names (MCP and scripts).
pub(crate) fn resolve_targets(
    db: &Database,
    target: &str,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
) -> anyhow::Result<Vec<Conversation>> {
    resolve_targets_with(db, target, connection_filter, connector_filter, false)
}

/// The ids of all conversations named by `targets`. A target that is unknown
/// or ambiguous is an error, so that nothing is changed for the others.
pub(crate) fn resolve_all(
    db: &Database,
    targets: &[String],
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    all_matches: bool,
) -> anyhow::Result<Vec<String>> {
    let mut ids = Vec::new();
    let mut missing = Vec::new();
    for target in targets {
        let matches =
            resolve_targets_with(db, target, connection_filter, connector_filter, all_matches)?;
        if matches.is_empty() {
            missing.push(format!("\"{target}\""));
        }
        ids.extend(matches.into_iter().map(|c| c.id));
    }
    if !missing.is_empty() {
        anyhow::bail!(
            "no conversation matching {}: nothing was changed",
            missing.join(", ")
        );
    }
    Ok(ids)
}

/// Every conversation (channels, groups and DMs, muted or not) whose name
/// contains `lower` (already lower-case).
fn find_conversations_by_name(
    db: &Database,
    lower: &str,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
) -> anyhow::Result<Vec<Conversation>> {
    let all = db.list_conversations(connection_filter, connector_filter, i64::MAX, true)?;
    Ok(all
        .into_iter()
        .filter(|c| {
            c.name
                .as_ref()
                .is_some_and(|n| n.to_lowercase().contains(lower))
        })
        .collect())
}
