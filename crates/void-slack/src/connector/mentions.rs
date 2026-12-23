//! Names of the people, user groups and channels messages mention, and the
//! mentions of a message to send.
//!
//! Slack notifies whoever a text names with `<@U…>`, `<!subteam^S…>` or
//! `<!channel>`, whether its author meant it or copied it.
//! [`render_mentions`] keeps only those asked for by name: void sends no
//! other.

use std::collections::HashSet;
use std::time::Duration;

use futures_util::FutureExt;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use void_core::db::{Database, KnownName};
use void_core::mentions::{
    clean_name, placeholder, slack_mentions, Member, MentionKind, Mentioned,
};
use void_core::models::Message;

use super::emoji::EmojiStatus;
use super::mapping::CachedUser;
use super::SlackConnector;
use crate::api::MISSING_SCOPE;
use crate::error::SlackError;

/// `sync_state` key: how the last reading of the user groups went.
pub const GROUPS_STATUS_KEY: &str = "user_groups_status";

/// Unknown ids asked to Slack for one message, or one batch of history.
const MAX_LOOKUPS: usize = 10;
/// Same, for the messages already stored when void starts.
const MAX_LOOKUPS_AT_START: usize = 50;
/// A live message waits no longer for the names it mentions.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the wall clock is read (a timer stops while the machine sleeps).
const CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Pause before the groups are read again for one that is not known: many can
/// come at once.
const SETTLE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 10_000 });

/// More members than this without a name: the whole directory costs less.
const MAX_MEMBER_LOOKUPS: usize = 20;
/// Pages of 1000 members read at most.
const MAX_MEMBER_PAGES: usize = 20;

/// How the last reading of the user groups went; the same record as for the
/// emoji.
pub fn groups_status(db: &Database, connection_id: &str) -> Option<EmojiStatus> {
    let status = db.get_sync_state(connection_id, GROUPS_STATUS_KEY).ok()??;
    serde_json::from_str(&status).ok()
}

/// What the `bodies` mention, each once.
fn distinct<'a>(bodies: impl IntoIterator<Item = &'a str>) -> Vec<Mentioned> {
    let mut seen = HashSet::new();
    bodies
        .into_iter()
        .flat_map(slack_mentions)
        .filter(|m| seen.insert((m.kind, m.id.clone())))
        .collect()
}

fn known_user(user: &CachedUser) -> KnownName {
    KnownName {
        name: Some(user.name.clone()),
        handle: user.handle.clone(),
        ..Default::default()
    }
}

impl SlackConnector {
    /// Learn the names of `mentions` that void does not know yet, asking
    /// Slack about each id at most once, and about few at a time.
    async fn learn_mentions(&self, db: &Database, mentions: Vec<Mentioned>, mut lookups: usize) {
        for mention in mentions {
            if let Err(e) = self.learn_mention(db, &mention, &mut lookups).await {
                warn!(connection_id = %self.connection_id, id = %mention.id, error = %e, "could not learn who a message mentions");
            }
        }
    }

    /// [`learn_mentions`](Self::learn_mentions) of a live message.
    pub(crate) async fn learn_live_mentions(&self, db: &Database, body: Option<&str>) {
        let learning = self.learn_mentions(db, distinct(body), MAX_LOOKUPS);
        if tokio::time::timeout(LOOKUP_TIMEOUT, learning)
            .await
            .is_err()
        {
            debug!(connection_id = %self.connection_id, "Slack was slow to name who a message mentions");
        }
    }

    /// [`learn_mentions`](Self::learn_mentions) of a batch of history.
    pub(crate) async fn learn_history_mentions(&self, db: &Database, batch: &[Message]) {
        let bodies = batch.iter().filter_map(|m| m.body.as_deref());
        self.learn_mentions(db, distinct(bodies), MAX_LOOKUPS).await;
    }

    async fn learn_mention(
        &self,
        db: &Database,
        mention: &Mentioned,
        lookups: &mut usize,
    ) -> anyhow::Result<()> {
        let (kind, id) = (mention.kind, mention.id.as_str());
        if db.known_name(&self.connection_id, kind, id)?.is_some() {
            return Ok(());
        }
        let name = match kind {
            MentionKind::Everyone => return Ok(()),
            MentionKind::Group => {
                self.groups_wanted.notify_one();
                return Ok(());
            }
            MentionKind::User => match self.users.snapshot().get(id) {
                Some(user) => known_user(user),
                None if *lookups == 0 => return Ok(()),
                None => {
                    *lookups -= 1;
                    match self.ask_user(id).await {
                        Ok(Some(user)) => known_user(&user),
                        Ok(None) => KnownName::default(),
                        // Not an answer: asked again after a restart.
                        Err(_) => return Ok(()),
                    }
                }
            },
            MentionKind::Channel => {
                let stored = db.get_conversation(&format!("{}-{id}", self.connection_id))?;
                if stored.is_some() || mention.label.is_some() || *lookups == 0 {
                    return Ok(());
                }
                *lookups -= 1;
                match self.api.conversations_info(id).await {
                    Ok(channel) => KnownName {
                        name: channel.name,
                        ..Default::default()
                    },
                    Err(SlackError::Api(e)) if e.ends_with("channel_not_found") => {
                        KnownName::default()
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        };
        db.remember_name(&self.connection_id, kind, id, &name)?;
        Ok(())
    }

    /// Keep the stored names and user groups current until `stop`.
    pub(crate) async fn mentions_worker(&self, db: &Database, stop: &CancellationToken) {
        let start = async {
            self.users().await;
            self.refresh_known_users(db);
            for text in ["<@", "<#", "<!subteam^"] {
                match db.recent_bodies_with(&self.connection_id, crate::CONNECTOR_ID, text) {
                    Ok(bodies) => {
                        let mentions = distinct(bodies.iter().map(String::as_str));
                        self.learn_mentions(db, mentions, MAX_LOOKUPS_AT_START)
                            .await;
                    }
                    Err(e) => {
                        warn!(connection_id = %self.connection_id, error = %e, "could not read the stored mentions")
                    }
                }
            }
        };
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = start => {}
        }
        // The scope may have been added before this start.
        let failed = |s: &EmojiStatus| s.error.is_some();
        let mut refresh =
            groups_status(db, &self.connection_id).is_none_or(|status| failed(&status));
        loop {
            let now = chrono::Utc::now().timestamp();
            let status = groups_status(db, &self.connection_id);
            if refresh || status.is_none_or(|s| s.is_due(now)) {
                // This reading answers what was asked until now.
                let _ = self.groups_wanted.notified().now_or_never();
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = self.refresh_groups(db) => {}
                }
                self.refresh_known_users(db);
            }
            refresh = tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(CHECK_INTERVAL) => false,
                _ = self.groups_wanted.notified() => {
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = tokio::time::sleep(SETTLE) => {}
                    }
                    // What failed is tried again in its own time.
                    !groups_status(db, &self.connection_id).is_some_and(|status| failed(&status))
                }
            };
        }
    }

    /// Give the people messages mention the name they have in the directory.
    fn refresh_known_users(&self, db: &Database) {
        let users = self.users.snapshot();
        let ids = db.known_ids(&self.connection_id, MentionKind::User);
        for id in ids.unwrap_or_default() {
            if let Some(user) = users.get(&id) {
                self.store_user(db, &id, user);
            }
        }
    }

    /// Someone changed their profile.
    pub(crate) fn refresh_known_user(&self, db: &Database, id: &str) {
        let known = db.known_name(&self.connection_id, MentionKind::User, id);
        if let (Ok(Some(_)), Some(user)) = (known, self.users.snapshot().get(id)) {
            self.store_user(db, id, user);
        }
    }

    fn store_user(&self, db: &Database, id: &str, user: &CachedUser) {
        let name = known_user(user);
        if let Err(e) = db.remember_name(&self.connection_id, MentionKind::User, id, &name) {
            warn!(connection_id = %self.connection_id, id, error = %e, "could not store a name");
        }
    }

    /// Read the user groups and store them. Without the scope, a message that
    /// mentions one still shows its id.
    pub(crate) async fn refresh_groups(&self, db: &Database) {
        let connection_id = &self.connection_id;
        let before = groups_status(db, connection_id).unwrap_or_default();
        let mut status = EmojiStatus {
            checked_at: chrono::Utc::now().timestamp(),
            refreshed_at: before.refreshed_at,
            error: None,
        };
        let stored = match self.api.usergroups_list().await {
            Ok(resp) => {
                status.refreshed_at = Some(status.checked_at);
                info!(%connection_id, count = resp.usergroups.len(), "read the user groups");
                self.store_groups(db, &resp.usergroups)
            }
            Err(e) => {
                status.error = Some(match e {
                    SlackError::Api(text) if text.ends_with(MISSING_SCOPE) => MISSING_SCOPE.into(),
                    e => e.to_string(),
                });
                Ok(())
            }
        };
        let stored = stored.and_then(|()| {
            let status = serde_json::to_string(&status)?;
            Ok(db.set_sync_state(connection_id, GROUPS_STATUS_KEY, &status)?)
        });
        if let Err(e) = stored {
            warn!(%connection_id, error = %e, "could not store the user groups");
        }
        if status.error == before.error {
            return;
        }
        if status.missing_scope() {
            info!(%connection_id, "no names of user groups: the Slack app lacks the scope usergroups:read");
        } else if let Some(error) = &status.error {
            warn!(%connection_id, error, "could not read the user groups");
        }
    }

    fn store_groups(
        &self,
        db: &Database,
        groups: &[crate::api::SlackUserGroup],
    ) -> anyhow::Result<()> {
        let remember = |id: &str, group: &KnownName| {
            db.remember_name(&self.connection_id, MentionKind::Group, id, group)
        };
        for group in groups {
            let me = self.self_user_id.get();
            let name = KnownName {
                name: group.name.clone().filter(|n| !n.is_empty()),
                handle: group.handle.clone().filter(|h| !h.is_empty()),
                id: None,
                // A disabled group has no list.
                is_me: me
                    .zip(group.users.as_ref())
                    .map(|(me, users)| users.contains(me)),
            };
            remember(&group.id, &name)?;
        }
        // Mentioned, and not a group of this workspace: it is not asked again.
        let bodies =
            db.recent_bodies_with(&self.connection_id, crate::CONNECTOR_ID, "<!subteam^")?;
        for mention in bodies.iter().flat_map(|body| slack_mentions(body)) {
            if mention.kind == MentionKind::Group
                && db
                    .known_name(&self.connection_id, MentionKind::Group, &mention.id)?
                    .is_none()
            {
                remember(&mention.id, &KnownName::default())?;
            }
        }
        Ok(())
    }

    /// Who is in `channel`.
    pub(crate) async fn list_members(&self, channel: &str) -> anyhow::Result<Vec<Member>> {
        let mut ids: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        for page in 1.. {
            let resp = self
                .api
                .conversations_members(channel, cursor.as_deref())
                .await?;
            ids.extend(resp.members);
            cursor = resp
                .response_metadata
                .and_then(|m| m.next_cursor)
                .filter(|c| !c.is_empty());
            if cursor.is_none() {
                break;
            }
            anyhow::ensure!(
                page < MAX_MEMBER_PAGES,
                "this channel has more than {} members: void does not list them",
                ids.len()
            );
        }

        let known = self.users.snapshot();
        let unknown = ids.iter().filter(|id| !known.contains_key(*id)).count();
        if unknown > MAX_MEMBER_LOOKUPS {
            self.users().await;
        }
        let mut lookups = MAX_MEMBER_LOOKUPS;
        let mut members = Vec::with_capacity(ids.len());
        for id in ids {
            let user = match self.users.snapshot().get(&id) {
                Some(user) => Some(user.clone()),
                None if lookups > 0 => {
                    lookups -= 1;
                    self.lookup_user(&id).await
                }
                None => None,
            };
            let (name, handle, avatar_url) = match user {
                Some(user) => (Some(user.name), user.handle, user.avatar_url),
                None => (None, None, None),
            };
            members.push(Member {
                is_me: self.self_user_id.get().map(|me| *me == id),
                id,
                name,
                handle,
                avatar_url,
            });
        }
        Ok(members)
    }

    /// The text of a forwarded message without its mentions: people read their
    /// names, and are not notified a second time.
    pub(crate) async fn text_to_quote(&self, text: &str) -> String {
        let mut quoted = text.to_string();
        let mut lookups = MAX_LOOKUPS;
        for mention in slack_mentions(text) {
            let Some(raw) = &mention.raw else { continue };
            let name = match mention.kind {
                MentionKind::Channel => continue,
                MentionKind::Everyone => Some(mention.id.clone()),
                MentionKind::Group => mention.label.clone(),
                MentionKind::User => match self.users.snapshot().get(&mention.id) {
                    Some(user) => Some(user.name.clone()),
                    None if lookups > 0 => {
                        lookups -= 1;
                        self.lookup_user(&mention.id).await.map(|user| user.name)
                    }
                    None => None,
                },
            };
            if let Some(name) = name.as_deref().and_then(clean_name) {
                quoted = quoted.replace(raw, &format!("@{}", escape(&name)));
            }
        }
        without_mentions(&quoted)
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A text ready to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedText {
    pub text: String,
    /// Mentions the text had without being asked for: they are shown as they
    /// were typed, and notify nobody.
    pub neutralized: Vec<String>,
}

/// The id of a person (`U…`, `W…`) or of a user group (`S…`), as given to
/// `--mention`: with or without `@`, or in Slack's own markup.
pub fn parse_mention_id(input: &str) -> anyhow::Result<(MentionKind, String)> {
    let input = input.trim();
    let (kind, id) = match slack_mentions(input).pop() {
        Some(m) if m.raw.as_deref() == Some(input) => (Some(m.kind), m.id),
        _ => (None, input.trim_start_matches('@').to_string()),
    };
    let form = |first: &[char]| {
        id.len() > 2
            && id.starts_with(first)
            && id
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    };
    if form(&['U', 'W']) && kind != Some(MentionKind::Group) {
        return Ok((MentionKind::User, id));
    }
    if form(&['S']) && kind != Some(MentionKind::User) {
        return Ok((MentionKind::Group, id));
    }
    anyhow::bail!(
        "'{input}' is not a Slack ID to mention: give the ID of a person (U012AB3CD, see \
         `void members`) or of a user group (S045EF)"
    )
}

/// `text` with the mentions asked for, and only those: `@{<id>}`, or Slack's
/// markup of the same id, marks the place of each; one without a place goes
/// first. `everyone` is `channel`, `here` or `everyone`. Mentions in `kept`
/// are those the message already had.
pub fn render_mentions(
    text: &str,
    mentions: &[(MentionKind, String)],
    everyone: Option<&str>,
    kept: &[Mentioned],
) -> RenderedText {
    let mut wanted: Vec<(MentionKind, String, bool)> = Vec::new();
    let everyone = everyone.map(|word| (MentionKind::Everyone, word.to_string()));
    for (kind, id) in everyone.iter().chain(mentions) {
        if !wanted.iter().any(|(k, i, _)| k == kind && i == id) {
            wanted.push((*kind, id.clone(), false));
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut neutralized = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(['@', '<']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some((kind, id, used)) = wanted
            .iter_mut()
            .find(|(_, id, _)| rest.starts_with(&placeholder(id)))
        {
            *used = true;
            out.push_str(&markup(*kind, id));
            rest = &rest[placeholder(id).len()..];
            continue;
        }
        if !rest.starts_with("<@") && !rest.starts_with("<!") || rest.starts_with("<!date^") {
            out.push_str(&rest[..1]);
            rest = &rest[1..];
            continue;
        }
        let token = rest.find('>').map_or(rest, |end| &rest[..=end]);
        let mention = slack_mentions(token)
            .pop()
            .filter(|m| m.raw.as_deref() == Some(token));
        let asked = mention.as_ref().is_some_and(|m| {
            let asked = wanted
                .iter_mut()
                .find(|(kind, id, _)| *kind == m.kind && *id == m.id)
                .map(|(.., used)| *used = true);
            asked.is_some() || kept.iter().any(|k| k.kind == m.kind && k.id == m.id)
        });
        if asked {
            out.push_str(token);
            rest = &rest[token.len()..];
        } else {
            if !neutralized.iter().any(|n| n == token) {
                neutralized.push(token.to_string());
            }
            // Slack shows it as it was typed.
            out.push_str("&lt;");
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    let first: String = wanted
        .iter()
        .filter(|(.., used)| !used)
        .map(|(kind, id, _)| format!("{} ", markup(*kind, id)))
        .collect();
    RenderedText {
        text: if out.trim().is_empty() {
            first.trim_end().to_string() + &out
        } else {
            first + &out
        },
        neutralized,
    }
}

/// `text` in which nothing notifies anyone.
pub fn without_mentions(text: &str) -> String {
    render_mentions(text, &[], None, &[]).text
}

fn markup(kind: MentionKind, id: &str) -> String {
    match kind {
        MentionKind::User => format!("<@{id}>"),
        MentionKind::Group => format!("<!subteam^{id}>"),
        MentionKind::Channel => format!("<#{id}>"),
        MentionKind::Everyone => format!("<!{id}>"),
    }
}
