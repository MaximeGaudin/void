use crate::api::UnipileMessage;

pub(crate) fn extract_text(msg: &UnipileMessage) -> Option<String> {
    msg.text
        .as_ref()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
}

pub(crate) fn extract_media_type(msg: &UnipileMessage) -> Option<String> {
    let att = msg.attachments.as_ref()?.first()?;
    Some(match att.r#type.as_deref() {
        Some("img") => "image".to_string(),
        Some("video") => "video".to_string(),
        Some("audio") => "audio".to_string(),
        Some("file") | Some("document") => "document".to_string(),
        _ => att
            .mimetype
            .as_deref()
            .map(|m| {
                if m.starts_with("image/") {
                    "image".to_string()
                } else if m.starts_with("video/") {
                    "video".to_string()
                } else if m.starts_with("audio/") {
                    "audio".to_string()
                } else {
                    "document".to_string()
                }
            })
            .unwrap_or_else(|| "document".to_string()),
    })
}

pub(crate) fn extract_media_metadata(msg: &UnipileMessage) -> Option<serde_json::Value> {
    let att = msg.attachments.as_ref()?.first()?;
    Some(serde_json::json!({
        "message_id": msg.id,
        "provider_id": msg.provider_id,
        "attachment_id": att.id,
        "mimetype": att.mimetype,
        "type": att.r#type,
        "url": att.url,
    }))
}

/// The reactions as void stores them, one entry per emoji. Unipile lists one
/// `{value, sender_id, is_sender}` per person
/// (<https://developer.unipile.com/docs/message-payload>). `None` when the
/// list is missing or not that: they are then left as they are.
pub(crate) fn reactions(msg: &UnipileMessage) -> Option<Vec<serde_json::Value>> {
    let list = match &msg.reactions {
        serde_json::Value::Null => return None,
        other => other.as_array().and_then(|list| group(list)),
    };
    if list.is_none() {
        tracing::warn!(
            message_id = %msg.id,
            "reactions left out: Unipile does not list them as documented"
        );
    }
    list
}

fn group(list: &[serde_json::Value]) -> Option<Vec<serde_json::Value>> {
    let mut found: Vec<(&str, u64, bool)> = Vec::new();
    for reaction in list {
        let emoji = reaction["value"].as_str().filter(|e| !e.is_empty())?;
        // Unipile often has 0 and 1 for its documented booleans.
        let mine = match &reaction["is_sender"] {
            serde_json::Value::Bool(mine) => *mine,
            other => other.as_i64()? != 0,
        };
        match found.iter_mut().find(|(e, ..)| *e == emoji) {
            Some((_, count, known)) => {
                *count += 1;
                *known |= mine;
            }
            None => found.push((emoji, 1, mine)),
        }
    }
    let entry = |(emoji, count, mine)| serde_json::json!({"emoji": emoji, "count": count, "is_from_me": mine});
    Some(found.into_iter().map(entry).collect())
}

/// Unipile's id of the message this one quotes.
pub(crate) fn quoted_id(msg: &UnipileMessage) -> Option<&str> {
    msg.quoted["message_id"]
        .as_str()
        .filter(|id| !id.is_empty())
}

pub(crate) fn parse_timestamp(ts: Option<&str>) -> i64 {
    ts.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp())
        .unwrap_or_else(|| chrono::Utc::now().timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{UnipileAttachment, UnipileMessage};

    #[test]
    fn extract_text_trims_and_skips_empty() {
        let with_text = UnipileMessage {
            text: Some("  hello  \n".into()),
            ..Default::default()
        };
        assert_eq!(extract_text(&with_text).as_deref(), Some("hello"));

        let empty = UnipileMessage {
            text: Some("   ".into()),
            ..Default::default()
        };
        assert!(extract_text(&empty).is_none());
    }

    #[test]
    fn extract_media_type_from_type_and_mimetype() {
        let img = UnipileMessage {
            attachments: Some(vec![UnipileAttachment {
                id: "a1".into(),
                r#type: Some("img".into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert_eq!(extract_media_type(&img).as_deref(), Some("image"));

        let mime = UnipileMessage {
            attachments: Some(vec![UnipileAttachment {
                id: "a2".into(),
                mimetype: Some("video/mp4".into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert_eq!(extract_media_type(&mime).as_deref(), Some("video"));
    }

    #[test]
    fn extract_media_metadata_includes_ids() {
        let msg = UnipileMessage {
            id: "m1".into(),
            provider_id: Some("prov-1".into()),
            attachments: Some(vec![UnipileAttachment {
                id: "att-1".into(),
                mimetype: Some("application/pdf".into()),
                r#type: Some("file".into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let meta = extract_media_metadata(&msg).unwrap();
        assert_eq!(meta["message_id"], "m1");
        assert_eq!(meta["attachment_id"], "att-1");
    }

    #[test]
    fn unipile_reactions_are_counted_by_emoji() {
        let read = |fields: serde_json::Value| {
            let mut json = serde_json::json!({"id": "m"});
            json.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            serde_json::from_value::<UnipileMessage>(json).unwrap()
        };
        let msg = read(serde_json::json!({
            "reactions": [
                {"value": "👍", "sender_id": "A", "is_sender": 0},
                {"value": "🎉", "sender_id": "A", "is_sender": false},
                {"value": "👍", "sender_id": "ME", "is_sender": true}],
            "quoted": {"message_id": "m0", "provider_id": "p", "text": "x"},
        }));
        assert_eq!(
            serde_json::Value::from(reactions(&msg).unwrap()),
            serde_json::json!([
                {"emoji": "👍", "count": 2, "is_from_me": true},
                {"emoji": "🎉", "count": 1, "is_from_me": false}])
        );
        assert_eq!(quoted_id(&msg), Some("m0"));
        // Another shape loses neither the message nor what is stored.
        for other in ["{}", "[7]", "[{\"value\": \"👍\"}]", "null"] {
            let other: serde_json::Value = serde_json::from_str(other).unwrap();
            let msg = read(serde_json::json!({"reactions": other, "quoted": other}));
            assert!(reactions(&msg).is_none(), "{other}");
            assert!(quoted_id(&msg).is_none());
        }
    }

    #[test]
    fn parse_timestamp_from_rfc3339() {
        let ts = parse_timestamp(Some("2026-05-19T11:41:45.871Z"));
        assert_eq!(ts, 1_779_190_905);
    }
}
