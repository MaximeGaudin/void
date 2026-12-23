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
}

impl Conversation {
    /// The thread id, without the mailbox it is seen from.
    pub fn id(&self) -> &str {
        urn_tail(&self.entity_urn)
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

    pub fn media_type(&self) -> Option<&'static str> {
        self.render_content.iter().find_map(RenderContent::kind)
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
    pub audio: Option<serde::de::IgnoredAny>,
    pub video: Option<serde::de::IgnoredAny>,
    pub vector_image: Option<serde::de::IgnoredAny>,
    pub file: Option<FileContent>,
}

impl RenderContent {
    fn kind(&self) -> Option<&'static str> {
        if self.vector_image.is_some() {
            Some("image")
        } else if self.video.is_some() {
            Some("video")
        } else if self.audio.is_some() {
            Some("audio")
        } else {
            self.file.as_ref().map(|_| "document")
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FileContent {
    pub name: Option<String>,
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
