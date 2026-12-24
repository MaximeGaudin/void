//! What void relies on in LinkedIn's responses, checked on every one of them.
//!
//! The API is private and changes without notice. [`Field`] tables list every
//! field [`super::types`] reads; they drive both the check made at runtime
//! and the mutation tests of `contract_tests`. To follow a change of the API:
//! update the table, the type, and the fixtures in `tests/fixtures/voyager`.
//!
//! Issues never hold content from LinkedIn, only field names, JSON types and
//! enum-like constants: they are logged and shown by `void doctor`.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::types::{Collection, Cursors};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// Everything needed was read, but something is new or missing.
    Notice,
    /// Messages or conversations cannot be read.
    Breaking,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Issue {
    pub severity: Severity,
    pub path: String,
    pub problem: String,
}

impl Issue {
    pub(super) fn new(
        severity: Severity,
        path: impl Into<String>,
        problem: impl Into<String>,
    ) -> Self {
        Self {
            severity,
            path: path.into(),
            problem: problem.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Str,
    /// A string starting with this.
    Urn(&'static str),
    Bool,
    Number,
    /// Epoch milliseconds.
    Millis,
    Array,
    Object,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Need {
    /// An element without it is unusable.
    Required,
    /// Some elements may lack it; when none has it, it was moved or removed.
    Common,
    /// May be missing everywhere.
    Optional,
}

/// `path` is relative to the element; `[]` steps into every array item.
#[derive(Debug, Clone, Copy)]
pub(super) struct Field {
    pub path: &'static str,
    pub kind: Kind,
    pub need: Need,
}

const fn field(path: &'static str, kind: Kind, need: Need) -> Field {
    Field { path, kind, need }
}

use Kind::{Array, Bool, Millis, Number, Object, Str, Urn};
use Need::{Common, Optional, Required};

const PARTICIPANT_URN: Kind = Urn("urn:li:msg_messagingParticipant:");
const MESSAGE_URN: Kind = Urn("urn:li:msg_message:(");

/// Lists that say nothing once a part of them cannot be read: without one
/// reaction, it would pass for removed.
const ALL_OR_NOTHING: &[&str] = &["reactionSummaries", "messages.elements[].reactionSummaries"];

/// Parents come before their children, so that a parent of the wrong type is
/// reported once.
#[rustfmt::skip]
pub(super) const CONVERSATION: &[Field] = &[
    field("entityUrn", Urn("urn:li:msg_conversation:("), Required),
    field("lastActivityAt", Millis, Required),
    field("title", Str, Optional),
    field("state", Str, Optional),
    field("groupChat", Bool, Common),
    field("read", Bool, Common),
    field("unreadCount", Number, Common),
    field("conversationParticipants", Array, Common),
    field("conversationParticipants[]", Object, Common),
    field("conversationParticipants[].entityUrn", PARTICIPANT_URN, Common),
    field("conversationParticipants[].participantType", Object, Common),
    field("conversationParticipants[].participantType.member", Object, Common),
    field("conversationParticipants[].participantType.member.profileUrl", Str, Common),
    field("conversationParticipants[].participantType.member.firstName", Object, Common),
    field("conversationParticipants[].participantType.member.firstName.text", Str, Common),
    field("conversationParticipants[].participantType.member.lastName", Object, Common),
    field("conversationParticipants[].participantType.member.lastName.text", Str, Common),
    field("conversationParticipants[].participantType.member.profilePicture", Object, Optional),
    field("conversationParticipants[].participantType.member.profilePicture.rootUrl", Str, Optional),
    field("conversationParticipants[].participantType.member.profilePicture.artifacts", Array, Optional),
    field("conversationParticipants[].participantType.member.profilePicture.artifacts[]", Object, Optional),
    field("conversationParticipants[].participantType.member.profilePicture.artifacts[].width", Number, Optional),
    field("conversationParticipants[].participantType.member.profilePicture.artifacts[].fileIdentifyingUrlPathSegment", Str, Optional),
    field("conversationParticipants[].participantType.organization", Object, Optional),
    field("conversationParticipants[].participantType.organization.name", Object, Optional),
    field("conversationParticipants[].participantType.organization.name.text", Str, Optional),
    field("conversationParticipants[].participantType.organization.logo", Object, Optional),
    field("conversationParticipants[].participantType.organization.logo.rootUrl", Str, Optional),
    field("conversationParticipants[].participantType.organization.logo.artifacts", Array, Optional),
    field("conversationParticipants[].participantType.organization.logo.artifacts[]", Object, Optional),
    field("conversationParticipants[].participantType.organization.logo.artifacts[].width", Number, Optional),
    field("conversationParticipants[].participantType.organization.logo.artifacts[].fileIdentifyingUrlPathSegment", Str, Optional),
    field("conversationParticipants[].participantType.custom", Object, Optional),
    field("conversationParticipants[].participantType.custom.name", Object, Optional),
    field("conversationParticipants[].participantType.custom.name.text", Str, Optional),
    field("conversationParticipants[].participantType.agent", Object, Optional),
    field("conversationParticipants[].participantType.agent.name", Object, Optional),
    field("conversationParticipants[].participantType.agent.name.text", Str, Optional),
    field("messages", Object, Optional),
    field("messages.elements", Array, Optional),
    field("messages.elements[]", Object, Optional),
    field("messages.elements[].entityUrn", MESSAGE_URN, Common),
    field("messages.elements[].reactionSummaries", Array, Common),
    field("messages.elements[].reactionSummaries[]", Object, Optional),
    field("messages.elements[].reactionSummaries[].emoji", Str, Common),
    field("messages.elements[].reactionSummaries[].count", Number, Common),
    field("messages.elements[].reactionSummaries[].viewerReacted", Bool, Common),
];

#[rustfmt::skip]
pub(super) const MESSAGE: &[Field] = &[
    field("entityUrn", MESSAGE_URN, Required),
    field("deliveredAt", Millis, Required),
    field("body", Object, Common),
    field("body.text", Str, Common),
    field("subject", Str, Optional),
    field("messageBodyRenderFormat", Str, Common),
    field("renderContentFallbackText", Str, Optional),
    field("renderContent", Array, Optional),
    field("renderContent[]", Object, Optional),
    field("renderContent[].file", Object, Optional),
    field("renderContent[].file.name", Str, Optional),
    field("renderContent[].file.mediaType", Str, Optional),
    field("renderContent[].file.url", Str, Optional),
    field("renderContent[].audio", Object, Optional),
    field("renderContent[].audio.url", Str, Optional),
    field("renderContent[].externalMedia", Object, Optional),
    field("renderContent[].externalMedia.media", Object, Optional),
    field("renderContent[].externalMedia.media.url", Str, Optional),
    field("renderContent[].vectorImage", Object, Optional),
    field("renderContent[].vectorImage.rootUrl", Str, Optional),
    field("renderContent[].vectorImage.artifacts", Array, Optional),
    field("renderContent[].vectorImage.artifacts[]", Object, Optional),
    field("renderContent[].vectorImage.artifacts[].width", Number, Optional),
    field("renderContent[].vectorImage.artifacts[].fileIdentifyingUrlPathSegment", Str, Optional),
    field("renderContent[].video", Object, Optional),
    field("renderContent[].video.progressiveStreams", Array, Optional),
    field("renderContent[].video.progressiveStreams[]", Object, Optional),
    field("renderContent[].video.progressiveStreams[].width", Number, Optional),
    field("renderContent[].video.progressiveStreams[].mediaType", Str, Optional),
    field("renderContent[].video.progressiveStreams[].streamingLocations", Array, Optional),
    field("renderContent[].video.progressiveStreams[].streamingLocations[]", Object, Optional),
    field("renderContent[].video.progressiveStreams[].streamingLocations[].url", Str, Optional),
    field("renderContent[].repliedMessageContent", Object, Optional),
    field("renderContent[].repliedMessageContent.originalMessage", Object, Optional),
    field("renderContent[].repliedMessageContent.originalMessage.entityUrn", MESSAGE_URN, Optional),
    field("reactionSummaries", Array, Common),
    field("reactionSummaries[]", Object, Optional),
    field("reactionSummaries[].emoji", Str, Common),
    field("reactionSummaries[].count", Number, Common),
    field("reactionSummaries[].viewerReacted", Bool, Common),
    field("sender", Object, Common),
    field("sender.entityUrn", PARTICIPANT_URN, Common),
    field("sender.participantType", Object, Optional),
    field("sender.participantType.member", Object, Optional),
    field("sender.participantType.member.profileUrl", Str, Optional),
    field("sender.participantType.member.firstName", Object, Optional),
    field("sender.participantType.member.firstName.text", Str, Optional),
    field("sender.participantType.member.lastName", Object, Optional),
    field("sender.participantType.member.lastName.text", Str, Optional),
    field("sender.participantType.member.profilePicture", Object, Optional),
    field("sender.participantType.member.profilePicture.rootUrl", Str, Optional),
    field("sender.participantType.member.profilePicture.artifacts", Array, Optional),
    field("sender.participantType.member.profilePicture.artifacts[]", Object, Optional),
    field("sender.participantType.member.profilePicture.artifacts[].width", Number, Optional),
    field("sender.participantType.member.profilePicture.artifacts[].fileIdentifyingUrlPathSegment", Str, Optional),
    field("sender.participantType.organization", Object, Optional),
    field("sender.participantType.organization.name", Object, Optional),
    field("sender.participantType.organization.name.text", Str, Optional),
    field("sender.participantType.organization.logo", Object, Optional),
    field("sender.participantType.organization.logo.rootUrl", Str, Optional),
    field("sender.participantType.organization.logo.artifacts", Array, Optional),
    field("sender.participantType.organization.logo.artifacts[]", Object, Optional),
    field("sender.participantType.organization.logo.artifacts[].width", Number, Optional),
    field("sender.participantType.organization.logo.artifacts[].fileIdentifyingUrlPathSegment", Str, Optional),
    field("sender.participantType.custom", Object, Optional),
    field("sender.participantType.custom.name", Object, Optional),
    field("sender.participantType.custom.name.text", Str, Optional),
    field("sender.participantType.agent", Object, Optional),
    field("sender.participantType.agent.name", Object, Optional),
    field("sender.participantType.agent.name.text", Str, Optional),
];

#[rustfmt::skip]
pub(super) const POST: &[Field] = &[
    field("updateMetadata", Object, Required),
    field("updateMetadata.urn", Urn("urn:li:activity:"), Required),
    field("actor", Object, Common),
    field("actor.urn", Str, Common),
    field("commentary", Object, Optional),
    field("commentary.text", Object, Optional),
    field("commentary.text.text", Str, Optional),
    field("socialDetail", Object, Required),
    field("socialDetail.urn", Urn("urn:li:"), Required),
    field("socialDetail.dashEntityUrn", Urn("urn:li:fsd_socialDetail:("), Required),
    field("socialDetail.totalSocialActivityCounts", Object, Required),
    field("socialDetail.totalSocialActivityCounts.numComments", Number, Required),
];

#[rustfmt::skip]
pub(super) const COMMENT: &[Field] = &[
    field("entityUrn", Urn("urn:li:fsd_comment:("), Required),
    field("createdAt", Millis, Required),
    field("commentary", Object, Common),
    field("commentary.text", Str, Common),
    field("commenter", Object, Common),
    field("commenter.title", Object, Common),
    field("commenter.title.text", Str, Common),
    field("commenter.urn", Str, Common),
    field("commenter.navigationUrl", Str, Optional),
    field("commenter.actor", Object, Common),
    field("commenter.actor.profileUrn", Object, Optional),
    field("commenter.actor.profileUrn.entityUrn", Str, Optional),
    field("commenter.image", Object, Optional),
    field("commenter.image.attributes", Array, Optional),
    field("commenter.image.attributes[]", Object, Optional),
    field("commenter.image.attributes[].detailData", Object, Optional),
    field("commenter.image.attributes[].detailData.nonEntityProfilePicture", Object, Optional),
    field("commenter.image.attributes[].detailData.nonEntityProfilePicture.vectorImage", Object, Optional),
    field("commenter.image.attributes[].detailData.nonEntityProfilePicture.vectorImage.rootUrl", Str, Optional),
    field("commenter.image.attributes[].detailData.nonEntityProfilePicture.vectorImage.artifacts", Array, Optional),
    field("commenter.image.attributes[].detailData.nonEntityProfilePicture.vectorImage.artifacts[]", Object, Optional),
    field("commenter.image.attributes[].detailData.nonEntityProfilePicture.vectorImage.artifacts[].width", Number, Optional),
    field("commenter.image.attributes[].detailData.nonEntityProfilePicture.vectorImage.artifacts[].fileIdentifyingUrlPathSegment", Str, Optional),
    field("socialDetail", Object, Common),
    field("socialDetail.entityUrn", Urn("urn:li:fsd_socialDetail:("), Common),
    field("socialDetail.totalSocialActivityCounts", Object, Common),
    field("socialDetail.totalSocialActivityCounts.numComments", Number, Common),
];

/// `picture.vectorImage` has a longer name in the response; see
/// `VoyagerClient::invitations`.
#[rustfmt::skip]
pub(super) const INVITATION: &[Field] = &[
    field("genericInvitationType", Str, Optional),
    field("invitation", Object, Required),
    field("invitation.entityUrn", Urn("urn:li:"), Required),
    field("invitation.sharedSecret", Str, Common),
    field("invitation.sentTime", Millis, Common),
    field("invitation.message", Str, Optional),
    field("invitation.genericInvitationType", Str, Optional),
    field("invitation.fromMember", Object, Common),
    field("invitation.fromMember.entityUrn", Urn("urn:li:"), Common),
    field("invitation.fromMember.firstName", Str, Common),
    field("invitation.fromMember.lastName", Str, Common),
    field("invitation.fromMember.occupation", Str, Common),
    field("invitation.fromMember.publicIdentifier", Str, Common),
    field("invitation.fromMember.picture", Object, Optional),
    field("invitation.fromMember.picture.vectorImage", Object, Optional),
    field("invitation.fromMember.picture.vectorImage.rootUrl", Str, Optional),
    field("invitation.fromMember.picture.vectorImage.artifacts", Array, Optional),
    field("invitation.fromMember.picture.vectorImage.artifacts[]", Object, Optional),
    field("invitation.fromMember.picture.vectorImage.artifacts[].width", Number, Optional),
    field("invitation.fromMember.picture.vectorImage.artifacts[].fileIdentifyingUrlPathSegment", Str, Optional),
];

pub(super) const UPLOAD: &[Field] = &[
    field("data", Object, Required),
    field("data.value", Object, Required),
    field("data.value.urn", Urn("urn:li:"), Required),
    field("data.value.singleUploadUrl", Str, Required),
];

pub(super) const ME: &[Field] = &[
    field("miniProfile", Object, Required),
    field(
        "miniProfile.entityUrn",
        Urn("urn:li:fs_miniProfile:"),
        Required,
    ),
    field("miniProfile.objectUrn", Str, Optional),
    field("miniProfile.firstName", Str, Common),
    field("miniProfile.lastName", Str, Common),
];

pub(super) const SENT: &[Field] = &[
    field("value", Object, Required),
    field("value.entityUrn", Urn("urn:li:msg_message:("), Required),
];

/// Values void gives a meaning to; another one may need handling.
const KNOWN_VALUES: &[(&str, &[&str])] = &[(
    "messageBodyRenderFormat",
    &["DEFAULT", "EDITED", "RECALLED", "SYSTEM"],
)];

/// Unions: one key is set, the others are null. A new key is a new kind of
/// content or participant.
const KNOWN_KEYS: &[(&str, &[&str])] = &[
    (
        "renderContent[]",
        &[
            "audio",
            "awayMessage",
            "callMessageContent",
            "conversationAdsMessageContent",
            "externalMedia",
            "file",
            "forwardedMessageContent",
            "hostUrnData",
            "repliedMessageContent",
            "unavailableContent",
            "vectorImage",
            "video",
            "videoMeeting",
        ],
    ),
    (
        "conversationParticipants[].participantType",
        PARTICIPANT_TYPES,
    ),
    ("sender.participantType", PARTICIPANT_TYPES),
];
const PARTICIPANT_TYPES: &[&str] = &["member", "organization", "custom", "agent"];

/// A `Common` field is reported missing from this many elements on.
const ENOUGH_ELEMENTS: usize = 3;

pub(super) struct PageSpec {
    /// Short name, used in reports and fixture file names.
    pub name: &'static str,
    /// Key of the collection in `data`.
    pub collection: &'static str,
    pub cursor: &'static str,
    pub fields: &'static [Field],
    /// Elements come most recent first by this field.
    pub ordered_by: Option<&'static str>,
    /// Whether a change of it must pause every request: without the inbox or
    /// its messages nothing works, while comments can be missing alone.
    pub essential: bool,
    /// Whether the cursor of the request was kept for long: a refusal is then
    /// about it, and not reported as a change of the API.
    pub old_cursor: bool,
    /// Whether a page of which nothing can be read may be about its content.
    pub may_be_odd: bool,
}

pub(super) const CONVERSATIONS: PageSpec = PageSpec {
    name: "conversations",
    collection: "messengerConversationsByCategoryQuery",
    cursor: "nextCursor",
    fields: CONVERSATION,
    ordered_by: Some("lastActivityAt"),
    essential: true,
    old_cursor: false,
    may_be_odd: false,
};
/// The same list, read past the recent conversations.
pub(super) const OLDER_CONVERSATIONS: PageSpec = PageSpec {
    name: "older_conversations",
    essential: false,
    ..CONVERSATIONS
};
/// The same, from where an earlier poll stopped.
pub(super) const RESUMED_CONVERSATIONS: PageSpec = PageSpec {
    old_cursor: true,
    ..OLDER_CONVERSATIONS
};
pub(super) const OTHER_CONVERSATIONS: PageSpec = PageSpec {
    name: "other_conversations",
    essential: false,
    ..CONVERSATIONS
};
pub(super) const ARCHIVED_CONVERSATIONS: PageSpec = PageSpec {
    name: "archived_conversations",
    essential: false,
    ..CONVERSATIONS
};
/// Not GraphQL: its response is put under `data.posts` before it is read.
pub(super) const POSTS: PageSpec = PageSpec {
    name: "posts",
    collection: "posts",
    cursor: "paginationToken",
    fields: POST,
    ordered_by: None,
    essential: false,
    old_cursor: false,
    may_be_odd: false,
};
/// Same.
pub(super) const INVITATIONS: PageSpec = PageSpec {
    name: "invitations",
    collection: "invitations",
    cursor: "paginationToken",
    fields: INVITATION,
    ordered_by: None,
    essential: false,
    old_cursor: false,
    may_be_odd: false,
};
pub(super) const COMMENTS: PageSpec = PageSpec {
    name: "comments",
    collection: "socialDashCommentsBySocialDetail",
    cursor: "paginationToken",
    fields: COMMENT,
    ordered_by: None,
    essential: false,
    old_cursor: false,
    may_be_odd: false,
};
pub(super) const MESSAGES_BEFORE: PageSpec = PageSpec {
    name: "messages",
    collection: "messengerMessagesByAnchorTimestamp",
    cursor: "prevCursor",
    fields: MESSAGE,
    ordered_by: None,
    essential: true,
    old_cursor: false,
    may_be_odd: true,
};
pub(super) const MESSAGES_PREVIOUS: PageSpec = PageSpec {
    name: "previous_messages",
    collection: "messengerMessagesByConversation",
    cursor: "prevCursor",
    fields: MESSAGE,
    ordered_by: None,
    essential: true,
    old_cursor: false,
    may_be_odd: true,
};

pub(super) enum Page<T> {
    Read(Collection<T>, Vec<Issue>),
    /// The expected collection is null: LinkedIn is limiting requests.
    NoData,
    /// Not the response void knows.
    Changed(Vec<Issue>),
}

/// Check and decode one page. An unusable element is left out and counted in
/// [`Collection::skipped`]; an optional field of the wrong type is ignored.
pub(super) fn read_page<T: DeserializeOwned>(mut root: Value, spec: &PageSpec) -> Page<T> {
    let changed = |path: String, problem: String| {
        Page::Changed(vec![Issue::new(Severity::Breaking, path, problem)])
    };
    let Some(data) = root.get_mut("data") else {
        return changed("data".into(), "missing".into());
    };
    let Some(object) = data.as_object_mut() else {
        return match data {
            Value::Null => Page::NoData,
            other => changed("data".into(), format!("is {}", type_name(other))),
        };
    };
    let mut collection = match object.remove(spec.collection) {
        Some(value) if !value.is_null() => value,
        _ => {
            // Data under another name is a renamed collection, not a limit.
            return match object.iter().find(|(k, v)| is_field(k) && !v.is_null()) {
                Some((key, _)) => changed(
                    format!("data.{}", spec.collection),
                    format!("missing, found `{}`", printable(key)),
                ),
                None => Page::NoData,
            };
        }
    };

    let mut issues = Vec::new();
    let mut skipped = 0;
    let metadata = collection.get_mut("metadata").map(Value::take);
    let cursor_path = format!("metadata.{}", spec.cursor);
    let cursor = match metadata {
        None | Some(Value::Null) => None,
        Some(Value::Object(mut m)) => match m.remove(spec.cursor) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s),
            Some(other) => {
                // The pages after this one cannot be reached.
                skipped += 1;
                issues.push(wrong_type(
                    Severity::Breaking,
                    &cursor_path,
                    "string",
                    &other,
                ));
                None
            }
        },
        Some(other) => {
            skipped += 1;
            issues.push(wrong_type(Severity::Breaking, "metadata", "object", &other));
            None
        }
    };
    let total = collection.pointer("/paging/total").and_then(Value::as_i64);
    let elements = match collection.get_mut("elements").map(Value::take) {
        Some(Value::Array(elements)) => elements,
        other => {
            let problem = match &other {
                None | Some(Value::Null) => "missing".to_string(),
                Some(v) => format!("is {} instead of array", type_name(v)),
            };
            return changed(format!("data.{}.elements", spec.collection), problem);
        }
    };

    let (values, mut found) = check(elements, spec.fields);
    issues.append(&mut found);
    if let Some(key) = spec.ordered_by {
        let times: Vec<_> = values
            .iter()
            .flatten()
            .filter_map(|v| v[key].as_i64())
            .collect();
        if times.windows(2).any(|w| w[0] < w[1]) {
            issues.push(Issue::new(
                Severity::Notice,
                key,
                "elements are no longer sorted by it, most recent first",
            ));
        }
    }
    let mut decoded = Vec::with_capacity(values.len());
    for value in values {
        match value.map(serde_json::from_value::<T>) {
            Some(Ok(element)) => decoded.push(element),
            Some(Err(_)) => {
                skipped += 1;
                issues.push(Issue::new(
                    Severity::Breaking,
                    "element",
                    "cannot be decoded",
                ));
            }
            None => skipped += 1,
        }
    }
    issues.sort();
    issues.dedup();
    let mut metadata = Cursors {
        total,
        ..Cursors::default()
    };
    match spec.cursor {
        "prevCursor" => metadata.prev_cursor = cursor,
        _ => metadata.next_cursor = cursor,
    }
    Page::Read(
        Collection {
            metadata,
            elements: decoded,
            skipped,
        },
        issues,
    )
}

/// Check and decode a response that is a single object.
pub(super) fn read_object<T: DeserializeOwned>(
    root: Value,
    fields: &[Field],
) -> (Option<T>, Vec<Issue>) {
    let (mut values, mut issues) = check(vec![root], fields);
    let decoded = values
        .pop()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok());
    if decoded.is_none() && issues.is_empty() {
        issues.push(Issue::new(
            Severity::Breaking,
            "response",
            "cannot be decoded",
        ));
    }
    (decoded, issues)
}

/// Check `elements`: unusable ones become `None`, and optional fields of the
/// wrong type are nulled so that the rest of the element is still read.
fn check(elements: Vec<Value>, fields: &[Field]) -> (Vec<Option<Value>>, Vec<Issue>) {
    let mut issues = Vec::new();
    let mut elements: Vec<_> = elements.into_iter().map(Some).collect();
    // Presence is looked up first: checking may null a field's parent.
    let absent: Vec<_> = fields
        .iter()
        .filter(|f| f.need == Common)
        .filter(|f| is_absent_everywhere(&elements, f.path))
        .collect();
    for element in &mut elements {
        let Some(value) = element else { continue };
        let mut usable = value.is_object();
        if !usable {
            issues.push(wrong_type(Severity::Breaking, "element", "object", value));
        }
        let mut unreadable = Vec::new();
        for field in fields {
            let mut present = false;
            visit(value, field.path, &mut |found| {
                if found.is_null() {
                    return;
                }
                present = true;
                if let Some(problem) = mismatch(found, field.kind) {
                    let severity = match field.need {
                        Required => Severity::Breaking,
                        _ => Severity::Notice,
                    };
                    issues.push(Issue::new(severity, field.path, problem));
                    let list = ALL_OR_NOTHING.iter().find(|p| field.path.starts_with(**p));
                    unreadable.extend(list);
                    if field.need == Required {
                        usable = false;
                    } else if !(matches!(field.kind, Urn(_)) && found.is_string()) {
                        // The end of an unknown URN is still its id.
                        *found = Value::Null;
                    }
                }
            });
            if let Some(array) = field.path.strip_suffix("[]") {
                // One unreadable item must not cost the whole element.
                visit(value, array, &mut |items| {
                    if let Some(items) = items.as_array_mut() {
                        items.retain(|item| !item.is_null());
                    }
                });
            }
            if field.need == Required && !present {
                usable = false;
                issues.push(Issue::new(Severity::Breaking, field.path, "missing"));
            }
        }
        for list in unreadable {
            visit(value, list, &mut |list| *list = Value::Null);
        }
        check_vocabulary(value, &mut issues);
        if !usable {
            *element = None;
        }
    }
    issues.extend(
        absent
            .into_iter()
            .map(|f| Issue::new(Severity::Notice, f.path, "missing from every element")),
    );
    issues.sort();
    issues.dedup();
    (elements, issues)
}

fn is_absent_everywhere(elements: &[Option<Value>], path: &str) -> bool {
    let mut elements = elements.iter().flatten().filter(|e| e.is_object());
    let mut parents = 0;
    let all_absent = elements.all(|element| {
        let (seen_parents, present) = presence(element, path);
        parents += seen_parents;
        !present
    });
    all_absent && parents >= ENOUGH_ELEMENTS
}

/// How many objects could hold `path` in `element`, and whether one does.
fn presence(element: &Value, path: &str) -> (usize, bool) {
    let (parent, key) = match path.strip_suffix("[]") {
        Some(array) => {
            let mut arrays = Vec::new();
            collect(element, array, &mut arrays);
            let any = arrays
                .iter()
                .filter_map(|a| a.as_array())
                .any(|a| !a.is_empty());
            return (arrays.len(), any);
        }
        None => path.rsplit_once('.').unwrap_or(("", path)),
    };
    let mut parents = Vec::new();
    if parent.is_empty() {
        parents.push(element);
    } else {
        collect(element, parent, &mut parents);
    }
    parents.retain(|p| p.is_object());
    let present = parents
        .iter()
        .any(|p| p.get(key).is_some_and(|v| !v.is_null()));
    (parents.len(), present)
}

fn collect<'a>(value: &'a Value, path: &str, out: &mut Vec<&'a Value>) {
    let (step, rest) = next_step(path);
    match step {
        "" => out.push(value),
        "[]" => {
            for item in value.as_array().into_iter().flatten() {
                collect(item, rest, out);
            }
        }
        key => {
            if let Some(child) = value.get(key) {
                collect(child, rest, out);
            }
        }
    }
}

pub(super) fn visit(value: &mut Value, path: &str, f: &mut dyn FnMut(&mut Value)) {
    let (step, rest) = next_step(path);
    match step {
        "" => f(value),
        "[]" => {
            for item in value.as_array_mut().into_iter().flatten() {
                visit(item, rest, f);
            }
        }
        key => {
            if let Some(child) = value.get_mut(key) {
                visit(child, rest, f);
            }
        }
    }
}

/// `a[].b` is the steps `a`, `[]`, `b`.
fn next_step(path: &str) -> (&str, &str) {
    let path = path.strip_prefix('.').unwrap_or(path);
    if let Some(rest) = path.strip_prefix("[]") {
        return ("[]", rest);
    }
    let end = path.find(['.', '[']).unwrap_or(path.len());
    path.split_at(end)
}

fn check_vocabulary(element: &mut Value, issues: &mut Vec<Issue>) {
    for (path, known) in KNOWN_VALUES {
        visit(element, path, &mut |v| {
            if let Some(s) = v.as_str().filter(|s| !known.contains(s)) {
                let problem = format!("new value `{}`", printable(s));
                issues.push(Issue::new(Severity::Notice, *path, problem));
            }
        });
    }
    for (path, known) in KNOWN_KEYS {
        visit(element, path, &mut |v| {
            for (key, value) in v.as_object().into_iter().flatten() {
                if is_field(key) && !value.is_null() && !known.contains(&key.as_str()) {
                    let problem = format!("new kind `{}`", printable(key));
                    issues.push(Issue::new(Severity::Notice, *path, problem));
                }
            }
        });
    }
}

/// Not one of the type markers LinkedIn adds (`_type`, `$recipeTypes`).
fn is_field(key: &str) -> bool {
    !key.starts_with(['_', '$'])
}

/// `s` if it looks like a constant or a field name, never free text.
fn printable(s: &str) -> &str {
    let constant = (1..=60).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'.');
    if constant {
        s
    } else {
        "?"
    }
}

fn mismatch(value: &Value, kind: Kind) -> Option<String> {
    let expected = match kind {
        Str if value.is_string() => return None,
        Str => "string",
        Urn(prefix) => match value.as_str() {
            Some(s) if s.starts_with(prefix) => return None,
            Some(_) => return Some(format!("does not start with `{prefix}`")),
            None => "string",
        },
        Bool if value.is_boolean() => return None,
        Bool => "boolean",
        Number if value.is_i64() => return None,
        Number => "integer",
        Millis => match value.as_i64() {
            // 2001 to 2286: neither seconds nor microseconds.
            Some(1_000_000_000_000..=9_999_999_999_999) => return None,
            Some(_) => return Some("is not a time in milliseconds".into()),
            None => "integer",
        },
        Array if value.is_array() => return None,
        Array => "array",
        Object if value.is_object() => return None,
        Object => "object",
    };
    Some(format!("is {} instead of {expected}", type_name(value)))
}

fn wrong_type(severity: Severity, path: &str, expected: &str, value: &Value) -> Issue {
    let problem = format!("is {} instead of {expected}", type_name(value));
    Issue::new(severity, path, problem)
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
