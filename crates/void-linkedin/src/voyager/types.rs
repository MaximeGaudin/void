//! The parts of LinkedIn's messaging responses void reads.
//!
//! LinkedIn sends `null` for most absent fields, so every field accepts it.

use serde::{Deserialize, Deserializer};

fn nullable<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// One page of results.
#[derive(Debug)]
pub struct Collection<T> {
    pub metadata: Cursors,
    pub elements: Vec<T>,
    /// Elements, or following pages, that could not be read: this page must
    /// not count as fully read.
    pub skipped: usize,
}

#[derive(Debug, Default)]
pub struct Cursors {
    pub next_cursor: Option<String>,
    pub prev_cursor: Option<String>,
    /// Number of elements of all pages, when LinkedIn gives it.
    pub total: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Conversation {
    #[serde(deserialize_with = "nullable")]
    pub entity_urn: String,
    pub title: Option<String>,
    /// Epoch milliseconds.
    #[serde(deserialize_with = "nullable")]
    pub last_activity_at: i64,
    #[serde(deserialize_with = "nullable")]
    pub group_chat: bool,
    pub read: Option<bool>,
    pub unread_count: Option<i64>,
    /// `PENDING`: a message request, which a reply has to accept.
    pub state: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub conversation_participants: Vec<Participant>,
    /// The last one, when LinkedIn gives it.
    #[serde(deserialize_with = "nullable")]
    pub messages: LastMessages,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LastMessages {
    #[serde(deserialize_with = "nullable")]
    pub elements: Vec<LastMessage>,
}

/// What void reads of a message in the list of conversations.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LastMessage {
    #[serde(deserialize_with = "nullable")]
    pub entity_urn: String,
    pub reaction_summaries: Option<Vec<ReactionSummary>>,
}

impl LastMessage {
    pub fn id(&self) -> &str {
        urn_tail(&self.entity_urn)
    }

    /// See [`Message::reactions`].
    pub fn reactions(&self) -> Option<Vec<serde_json::Value>> {
        stored_reactions(self.reaction_summaries.as_deref())
    }
}

/// `ReactionSummary` of `linkedingo/reactions.go`: one per emoji. Who reacted
/// takes another request, which void does not make.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReactionSummary {
    pub emoji: Option<String>,
    pub count: Option<i64>,
    /// The user is one of them.
    pub viewer_reacted: Option<bool>,
}

/// `None` when the list is missing or one entry is not understood: a part of
/// it would pass for the removal of the rest.
fn stored_reactions(summaries: Option<&[ReactionSummary]>) -> Option<Vec<serde_json::Value>> {
    let entry = |s: &ReactionSummary| {
        let emoji = s.emoji.as_ref().filter(|e| !e.is_empty())?;
        let count = s.count.filter(|c| *c > 0)?;
        let mine = s.viewer_reacted?;
        Some(serde_json::json!({"emoji": emoji, "count": count, "is_from_me": mine}))
    };
    summaries?.iter().map(entry).collect()
}

impl Conversation {
    /// The thread id, without the mailbox it is seen from.
    pub fn id(&self) -> &str {
        urn_tail(&self.entity_urn)
    }

    pub fn is_request(&self) -> bool {
        self.state.as_deref() == Some("PENDING")
    }

    pub fn unread(&self) -> i64 {
        self.unread_count
            .unwrap_or(i64::from(self.read == Some(false)))
            .max(0)
    }

    /// The title, or the names of the other participants.
    pub fn display_name(&self, own_id: &str) -> Option<String> {
        if let Some(title) = self.title.as_ref().filter(|t| !t.trim().is_empty()) {
            return Some(title.clone());
        }
        let names: Vec<_> = self
            .conversation_participants
            .iter()
            .filter(|p| p.id() != own_id)
            .filter_map(Participant::name)
            .collect();
        (!names.is_empty()).then(|| names.join(", "))
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Message {
    #[serde(deserialize_with = "nullable")]
    pub entity_urn: String,
    #[serde(deserialize_with = "nullable")]
    pub body: Text,
    /// Set on InMails.
    pub subject: Option<String>,
    /// Epoch milliseconds.
    #[serde(deserialize_with = "nullable")]
    pub delivered_at: i64,
    #[serde(deserialize_with = "nullable")]
    pub sender: Participant,
    /// `DEFAULT`, `EDITED`, `RECALLED` or `SYSTEM`.
    pub message_body_render_format: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub render_content: Vec<RenderContent>,
    pub render_content_fallback_text: Option<String>,
    pub reaction_summaries: Option<Vec<ReactionSummary>>,
}

impl Message {
    pub fn id(&self) -> &str {
        urn_tail(&self.entity_urn)
    }

    pub fn is_recalled(&self) -> bool {
        self.message_body_render_format.as_deref() == Some("RECALLED")
    }

    /// Subject and body; for a message without text, what LinkedIn shows
    /// instead or the attached file's name.
    pub fn text(&self) -> Option<String> {
        let non_empty = |s: &str| {
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_string())
        };
        let parts: Vec<_> = [self.subject.as_deref(), Some(self.body.text.as_str())]
            .into_iter()
            .flatten()
            .filter_map(non_empty)
            .collect();
        if !parts.is_empty() {
            return Some(parts.join("\n\n"));
        }
        self.render_content_fallback_text
            .as_deref()
            .and_then(non_empty)
            .or_else(|| {
                self.render_content
                    .iter()
                    .filter_map(|c| c.file.as_ref()?.name.as_deref())
                    .find_map(non_empty)
            })
    }

    /// The reactions as void stores them, `None` when they are not known.
    pub fn reactions(&self) -> Option<Vec<serde_json::Value>> {
        stored_reactions(self.reaction_summaries.as_deref())
    }

    /// The id of the message this one quotes.
    pub fn quoted_id(&self) -> Option<&str> {
        let quoted = self
            .render_content
            .iter()
            .find_map(|c| c.replied_message_content.as_ref())?;
        let id = urn_tail(&quoted.original_message.entity_urn);
        (!id.is_empty()).then_some(id)
    }

    pub fn media_type(&self) -> Option<&'static str> {
        self.render_content.iter().find_map(RenderContent::kind)
    }

    /// The files `void download` can save.
    pub fn attachments(&self) -> Vec<Attachment> {
        self.render_content
            .iter()
            .filter_map(RenderContent::attachment)
            .collect()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Text {
    #[serde(deserialize_with = "nullable")]
    pub text: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RenderContent {
    pub audio: Option<Link>,
    pub video: Option<Video>,
    pub vector_image: Option<VectorImage>,
    pub file: Option<FileContent>,
    /// A GIF.
    pub external_media: Option<ExternalMedia>,
    pub replied_message_content: Option<RepliedMessage>,
}

/// `RepliedMessage` of `linkedingo/messages.go`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RepliedMessage {
    #[serde(deserialize_with = "nullable")]
    pub original_message: Entity,
}

/// A file of a message. Its link expires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub kind: &'static str,
    pub name: Option<String>,
    pub mime_type: Option<String>,
    pub url: String,
}

impl RenderContent {
    fn kind(&self) -> Option<&'static str> {
        if self.vector_image.is_some() || self.external_media.is_some() {
            Some("image")
        } else if self.video.is_some() {
            Some("video")
        } else if self.audio.is_some() {
            Some("audio")
        } else {
            self.file.as_ref().map(|_| "document")
        }
    }

    fn attachment(&self) -> Option<Attachment> {
        let kind = self.kind()?;
        let (name, mime_type, url) = if let Some(image) = &self.vector_image {
            (None, None, image.largest_url())
        } else if let Some(media) = &self.external_media {
            (None, Some("image/gif".into()), media.media.url.clone())
        } else if let Some(video) = &self.video {
            let stream = video.progressive_streams.iter().max_by_key(|s| s.width)?;
            let url = stream
                .streaming_locations
                .iter()
                .find_map(|l| l.url.clone());
            (None, stream.media_type.clone(), url)
        } else if let Some(audio) = &self.audio {
            (None, None, audio.url.clone())
        } else {
            let file = self.file.as_ref()?;
            (file.name.clone(), file.media_type.clone(), file.url.clone())
        };
        Some(Attachment {
            kind,
            name,
            mime_type,
            url: url?,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FileContent {
    pub name: Option<String>,
    pub media_type: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Link {
    pub url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ExternalMedia {
    #[serde(deserialize_with = "nullable")]
    pub media: Link,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Video {
    #[serde(deserialize_with = "nullable")]
    pub progressive_streams: Vec<VideoStream>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VideoStream {
    #[serde(deserialize_with = "nullable")]
    pub width: i64,
    pub media_type: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub streaming_locations: Vec<Link>,
}

/// A post of the member, as their activity page lists it.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Post {
    #[serde(deserialize_with = "nullable")]
    pub update_metadata: UpdateMetadata,
    #[serde(deserialize_with = "nullable")]
    pub actor: PostActor,
    #[serde(deserialize_with = "nullable")]
    pub commentary: PostCommentary,
    #[serde(deserialize_with = "nullable")]
    pub social_detail: SocialDetail,
}

impl Post {
    /// Its place in void ids: `ugcPost-123` for `urn:li:ugcPost:123`.
    pub fn thread(&self) -> Option<String> {
        let (kind, id) = self
            .social_detail
            .urn
            .strip_prefix("urn:li:")?
            .split_once(':')?;
        let valid = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
        valid.then(|| format!("{kind}-{id}"))
    }

    /// Epoch milliseconds: the high bits of an activity id are its date.
    pub fn posted_at(&self) -> i64 {
        urn_tail(&self.update_metadata.urn)
            .parse::<i64>()
            .map_or(0, |id| id >> 22)
    }

    pub fn url(&self) -> String {
        format!(
            "https://www.linkedin.com/feed/update/{}/",
            self.update_metadata.urn
        )
    }

    pub fn text(&self) -> &str {
        self.commentary.text.text.trim()
    }

    pub fn comment_count(&self) -> i64 {
        self.social_detail.total_social_activity_counts.num_comments
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct UpdateMetadata {
    #[serde(deserialize_with = "nullable")]
    pub urn: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PostActor {
    pub urn: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PostCommentary {
    #[serde(deserialize_with = "nullable")]
    pub text: Text,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SocialDetail {
    #[serde(deserialize_with = "nullable")]
    pub urn: String,
    /// On a post.
    #[serde(deserialize_with = "nullable")]
    pub dash_entity_urn: String,
    /// On a comment.
    #[serde(deserialize_with = "nullable")]
    pub entity_urn: String,
    #[serde(deserialize_with = "nullable")]
    pub total_social_activity_counts: ActivityCounts,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ActivityCounts {
    #[serde(deserialize_with = "nullable")]
    pub num_comments: i64,
}

/// A comment, or a reply to one.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Comment {
    #[serde(deserialize_with = "nullable")]
    pub entity_urn: String,
    /// Epoch milliseconds.
    #[serde(deserialize_with = "nullable")]
    pub created_at: i64,
    #[serde(deserialize_with = "nullable")]
    pub commentary: Text,
    #[serde(deserialize_with = "nullable")]
    pub commenter: Commenter,
    #[serde(deserialize_with = "nullable")]
    pub social_detail: SocialDetail,
}

impl Comment {
    /// `7` in `urn:li:fsd_comment:(7,urn:li:ugcPost:123)`.
    pub fn id(&self) -> &str {
        comment_id(&self.entity_urn).unwrap_or_default()
    }

    pub fn reply_count(&self) -> i64 {
        self.social_detail.total_social_activity_counts.num_comments
    }
}

pub(super) fn comment_id(entity_urn: &str) -> Option<&str> {
    let (id, _) = entity_urn
        .strip_prefix("urn:li:fsd_comment:(")?
        .split_once(',')?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Commenter {
    #[serde(deserialize_with = "nullable")]
    pub title: Text,
    #[serde(deserialize_with = "nullable")]
    pub urn: String,
    pub navigation_url: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub actor: CommentActor,
    #[serde(deserialize_with = "nullable")]
    pub image: CommenterImage,
}

impl Commenter {
    /// Member id (`ACoAA…`) as in messages, else a member or company number.
    pub fn id(&self) -> &str {
        let profile = self.actor.profile_urn.as_ref().map(|p| &p.entity_urn);
        urn_tail(profile.filter(|u| !u.is_empty()).unwrap_or(&self.urn))
    }

    pub fn avatar_url(&self) -> Option<String> {
        self.image.attributes.iter().find_map(|a| {
            let data = a.detail_data.as_ref()?;
            let picture = data.non_entity_profile_picture.as_ref()?;
            picture.vector_image.as_ref()?.largest_url()
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CommentActor {
    pub profile_urn: Option<Entity>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Entity {
    #[serde(deserialize_with = "nullable")]
    pub entity_urn: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct CommenterImage {
    #[serde(deserialize_with = "nullable")]
    pub attributes: Vec<ImageAttribute>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ImageAttribute {
    pub detail_data: Option<ImageDetail>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ImageDetail {
    pub non_entity_profile_picture: Option<ProfilePicture>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProfilePicture {
    pub vector_image: Option<VectorImage>,
}

/// A received invitation, as LinkedIn lists it.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct InvitationView {
    #[serde(deserialize_with = "nullable")]
    pub invitation: ReceivedInvitation,
    pub generic_invitation_type: Option<String>,
    /// Read by [`InvitationView::mutual_connections`]. Kept as it comes: a
    /// change there must not lose the invitation.
    pub insights: serde_json::Value,
}

/// Connections the user and an inviter have in common.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MutualConnections {
    pub count: i64,
    /// Those LinkedIn names, usually one.
    pub names: Vec<String>,
}

impl InvitationView {
    pub fn mutual_connections(&self) -> Option<MutualConnections> {
        const KEY: &str = "com.linkedin.voyager.relationships.shared.SharedConnectionsInsight";
        let insights = self.insights.as_array()?.iter();
        let shared = insights
            .map(|i| &i["sharedInsight"][KEY])
            .find(|s| s.is_object())?;
        let people = shared["connections"].as_array();
        let names: Vec<String> = people
            .into_iter()
            .flatten()
            .map(|p| {
                let name = |key: &str| p[key].as_str().unwrap_or_default().trim().to_string();
                format!("{} {}", name("firstName"), name("lastName"))
                    .trim()
                    .to_string()
            })
            .filter(|name| !name.is_empty())
            .collect();
        let count = shared["totalCount"].as_i64().unwrap_or(0);
        let count = count.max(names.len() as i64);
        (count > 0).then_some(MutualConnections { count, names })
    }
}

impl InvitationView {
    /// Not one to follow a page, or to attend an event.
    pub fn is_connection(&self) -> bool {
        [
            &self.generic_invitation_type,
            &self.invitation.generic_invitation_type,
        ]
        .into_iter()
        .flatten()
        .all(|t| t == "CONNECTION")
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReceivedInvitation {
    #[serde(deserialize_with = "nullable")]
    pub entity_urn: String,
    /// Sent back with the answer.
    pub shared_secret: Option<String>,
    /// Epoch milliseconds.
    pub sent_time: Option<i64>,
    /// The note of the inviter.
    pub message: Option<String>,
    pub generic_invitation_type: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub from_member: Inviter,
}

impl ReceivedInvitation {
    pub fn id(&self) -> &str {
        urn_tail(&self.entity_urn)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Inviter {
    #[serde(deserialize_with = "nullable")]
    pub entity_urn: String,
    #[serde(deserialize_with = "nullable")]
    pub first_name: String,
    #[serde(deserialize_with = "nullable")]
    pub last_name: String,
    /// The headline.
    pub occupation: Option<String>,
    pub public_identifier: Option<String>,
    pub picture: Option<ProfilePicture>,
}

impl Inviter {
    pub fn id(&self) -> &str {
        urn_tail(&self.entity_urn)
    }

    pub fn profile_url(&self) -> Option<String> {
        let id = self.public_identifier.as_ref().filter(|id| !id.is_empty());
        id.map(|id| format!("https://www.linkedin.com/in/{id}/"))
    }

    pub fn avatar_url(&self) -> Option<String> {
        self.picture.as_ref()?.vector_image.as_ref()?.largest_url()
    }
}

/// Where to put a file before sending it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct UploadSlot {
    #[serde(deserialize_with = "nullable")]
    pub data: UploadData,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct UploadData {
    #[serde(deserialize_with = "nullable")]
    pub value: UploadTarget,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct UploadTarget {
    #[serde(deserialize_with = "nullable")]
    pub urn: String,
    #[serde(deserialize_with = "nullable")]
    pub single_upload_url: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Participant {
    #[serde(deserialize_with = "nullable")]
    pub entity_urn: String,
    #[serde(deserialize_with = "nullable")]
    pub participant_type: ParticipantType,
}

impl Participant {
    /// Member id (`ACoAA…`) or organization id.
    pub fn id(&self) -> &str {
        urn_tail(&self.entity_urn)
    }

    pub fn name(&self) -> Option<String> {
        let kind = &self.participant_type;
        let name = match &kind.member {
            Some(m) => format!("{} {}", m.first_name.text.trim(), m.last_name.text.trim()),
            None => [&kind.organization, &kind.custom, &kind.agent]
                .into_iter()
                .flatten()
                .map(|n| n.name.text.clone())
                .next()?,
        };
        let name = name.trim();
        (!name.is_empty()).then(|| name.to_string())
    }

    pub fn profile_url(&self) -> Option<&str> {
        self.participant_type
            .member
            .as_ref()?
            .profile_url
            .as_deref()
    }

    pub fn avatar_url(&self) -> Option<String> {
        let kind = &self.participant_type;
        kind.member
            .as_ref()
            .and_then(|m| m.profile_picture.as_ref())
            .or_else(|| kind.organization.as_ref()?.logo.as_ref())?
            .largest_url()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ParticipantType {
    pub member: Option<Member>,
    pub organization: Option<Named>,
    pub custom: Option<Named>,
    pub agent: Option<Named>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Member {
    pub profile_url: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub first_name: Text,
    #[serde(deserialize_with = "nullable")]
    pub last_name: Text,
    pub profile_picture: Option<VectorImage>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Named {
    #[serde(deserialize_with = "nullable")]
    pub name: Text,
    pub logo: Option<VectorImage>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VectorImage {
    #[serde(deserialize_with = "nullable")]
    pub root_url: String,
    #[serde(deserialize_with = "nullable")]
    pub artifacts: Vec<Artifact>,
}

impl VectorImage {
    fn largest_url(&self) -> Option<String> {
        let artifact = self.artifacts.iter().max_by_key(|a| a.width)?;
        let url = format!(
            "{}{}",
            self.root_url, artifact.file_identifying_url_path_segment
        );
        url.starts_with("https://").then_some(url)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Artifact {
    #[serde(deserialize_with = "nullable")]
    pub width: i64,
    #[serde(deserialize_with = "nullable")]
    pub file_identifying_url_path_segment: String,
}

/// Response to a sent message.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct Sent {
    #[serde(deserialize_with = "nullable")]
    pub value: Message,
}

/// Response of `/voyager/api/me`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Me {
    #[serde(deserialize_with = "nullable")]
    pub mini_profile: MiniProfile,
}

impl Me {
    /// Own member id (`ACoAA…`).
    pub fn id(&self) -> &str {
        urn_tail(&self.mini_profile.entity_urn)
    }

    pub fn name(&self) -> String {
        let p = &self.mini_profile;
        format!("{} {}", p.first_name, p.last_name)
            .trim()
            .to_string()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MiniProfile {
    #[serde(deserialize_with = "nullable")]
    pub entity_urn: String,
    /// `urn:li:member:<number>`, how posts name their author.
    pub object_urn: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub first_name: String,
    #[serde(deserialize_with = "nullable")]
    pub last_name: String,
}

/// Last id of a URN: `ACo1` in `urn:li:fsd_profile:ACo1`, `2-abc` in
/// `urn:li:msg_message:(urn:li:fsd_profile:ACo1,2-abc)`.
fn urn_tail(urn: &str) -> &str {
    let urn = urn.strip_suffix(')').unwrap_or(urn);
    urn.rsplit([':', ',']).next().unwrap_or(urn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urn_tails() {
        assert_eq!(urn_tail("urn:li:fsd_profile:ACo1"), "ACo1");
        assert_eq!(
            urn_tail("urn:li:msg_message:(urn:li:fsd_profile:ACo1,2-ab==)"),
            "2-ab=="
        );
        assert_eq!(
            urn_tail("urn:li:msg_messagingParticipant:urn:li:fsd_profile:ACo1"),
            "ACo1"
        );
        assert_eq!(urn_tail(""), "");
    }

    #[test]
    fn null_fields_are_accepted() {
        let m: Message = serde_json::from_value(serde_json::json!({
            "entityUrn": "urn:li:msg_message:(urn:li:fsd_profile:A,2-m)",
            "body": null, "subject": null, "deliveredAt": 5, "sender": null,
            "renderContent": [{"file": {"name": "cv.pdf"}, "audio": null}],
        }))
        .unwrap();
        assert_eq!(m.text().as_deref(), Some("cv.pdf"));
        assert_eq!(m.media_type(), Some("document"));
    }

    #[test]
    fn a_dm_is_named_after_the_other_participant() {
        let c: Conversation = serde_json::from_value(serde_json::json!({
            "entityUrn": "urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-c)",
            "title": null,
            "conversationParticipants": [
                {"entityUrn": "urn:li:msg_messagingParticipant:urn:li:fsd_profile:ME",
                 "participantType": {"member": {"firstName": {"text": "Me"}, "lastName": null}}},
                {"entityUrn": "urn:li:msg_messagingParticipant:urn:li:fsd_profile:BOB",
                 "participantType": {"member": {
                    "firstName": {"text": "Bob"}, "lastName": {"text": "Lee"},
                    "profilePicture": {"rootUrl": "https://m/", "artifacts": [
                        {"width": 100, "fileIdentifyingUrlPathSegment": "s"},
                        {"width": 400, "fileIdentifyingUrlPathSegment": "l"}]}}}},
            ],
        }))
        .unwrap();
        assert_eq!(c.id(), "2-c");
        assert_eq!(c.display_name("ME").as_deref(), Some("Bob Lee"));
        let bob = &c.conversation_participants[1];
        assert_eq!(bob.avatar_url().as_deref(), Some("https://m/l"));
    }
}
