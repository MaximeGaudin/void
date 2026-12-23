//! Extraction of text, media type, and metadata from WhatsApp messages.

use wa_rs::proto_helpers::MessageExt;
use wa_rs_proto::whatsapp::{ContextInfo, Message as WaMessage};

pub(crate) fn extract_text(msg: &WaMessage) -> Option<String> {
    let base = msg.get_base_message();

    if let Some(text) = base.text_content() {
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }

    if let Some(caption) = base.get_caption() {
        if !caption.is_empty() {
            return Some(caption.to_string());
        }
    }

    if let Some(ref loc) = base.location_message {
        return Some(
            loc.name
                .clone()
                .unwrap_or_else(|| "📍 Location".to_string()),
        );
    }
    if let Some(ref contact) = base.contact_message {
        return Some(format!(
            "👤 {}",
            contact.display_name.as_deref().unwrap_or("Contact")
        ));
    }
    if let Some(ref contacts) = base.contacts_array_message {
        let count = contacts.contacts.len();
        return Some(format!("👥 {count} contacts"));
    }
    if base.sticker_message.is_some() || base.lottie_sticker_message.is_some() {
        return Some("🖼️ Sticker".to_string());
    }
    if base.audio_message.is_some() {
        return Some("🎵 Audio".to_string());
    }
    if base.ptv_message.is_some() {
        return Some("🎥 Video note".to_string());
    }

    if let Some(ref poll) = base.poll_creation_message {
        return Some(format!("📊 {}", poll.name.as_deref().unwrap_or("Poll")));
    }
    if let Some(ref poll) = base.poll_creation_message_v2 {
        return Some(format!("📊 {}", poll.name.as_deref().unwrap_or("Poll")));
    }
    if let Some(ref poll) = base.poll_creation_message_v3 {
        return Some(format!("📊 {}", poll.name.as_deref().unwrap_or("Poll")));
    }
    if let Some(ref poll) = base.poll_creation_message_v5 {
        return Some(format!("📊 {}", poll.name.as_deref().unwrap_or("Poll")));
    }
    if base.poll_update_message.is_some() {
        return Some("📊 Poll vote".to_string());
    }

    if let Some(ref invite) = base.group_invite_message {
        return Some(format!(
            "👥 Group invite: {}",
            invite.group_name.as_deref().unwrap_or("group")
        ));
    }

    if let Some(ref live_loc) = base.live_location_message {
        return Some(
            live_loc
                .caption
                .clone()
                .unwrap_or_else(|| "📍 Live location".to_string()),
        );
    }

    if base.call.is_some() || base.bcall_message.is_some() {
        return Some("📞 Call".to_string());
    }
    if base.call_log_messsage.is_some() {
        return Some("📞 Call".to_string());
    }

    if let Some(ref event) = base.event_message {
        return Some(format!("📅 {}", event.name.as_deref().unwrap_or("Event")));
    }

    if base.image_message.is_some() {
        return Some("📷 Image".to_string());
    }
    if base.video_message.is_some() {
        return Some("🎬 Video".to_string());
    }
    if let Some(ref doc) = base.document_message {
        let name = doc
            .file_name
            .as_deref()
            .or(doc.title.as_deref())
            .unwrap_or("Document");
        return Some(format!("📄 {name}"));
    }

    None
}

pub(crate) fn extract_media_type(msg: &WaMessage) -> Option<String> {
    let base = msg.get_base_message();
    if base.image_message.is_some() {
        return Some("image".into());
    }
    if base.video_message.is_some() || base.ptv_message.is_some() {
        return Some("video".into());
    }
    if base.audio_message.is_some() {
        return Some("audio".into());
    }
    if base.document_message.is_some() {
        return Some("document".into());
    }
    if base.sticker_message.is_some() || base.lottie_sticker_message.is_some() {
        return Some("sticker".into());
    }
    if base.location_message.is_some() || base.live_location_message.is_some() {
        return Some("location".into());
    }
    if base.contact_message.is_some() || base.contacts_array_message.is_some() {
        return Some("contact".into());
    }
    if base.poll_creation_message.is_some()
        || base.poll_creation_message_v2.is_some()
        || base.poll_creation_message_v3.is_some()
        || base.poll_creation_message_v5.is_some()
        || base.poll_update_message.is_some()
    {
        return Some("poll".into());
    }
    if base.group_invite_message.is_some() {
        return Some("invite".into());
    }
    if base.call.is_some() || base.call_log_messsage.is_some() || base.bcall_message.is_some() {
        return Some("call".into());
    }
    if base.event_message.is_some() {
        return Some("event".into());
    }
    None
}

pub(crate) fn insert_download_fields(
    meta: &mut serde_json::Map<String, serde_json::Value>,
    media_key: &Option<Vec<u8>>,
    file_sha256: &Option<Vec<u8>>,
    file_enc_sha256: &Option<Vec<u8>>,
) {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    if let Some(ref key) = media_key {
        meta.insert("media_key".into(), serde_json::json!(STANDARD.encode(key)));
    }
    if let Some(ref sha) = file_sha256 {
        meta.insert(
            "file_sha256".into(),
            serde_json::json!(STANDARD.encode(sha)),
        );
    }
    if let Some(ref sha) = file_enc_sha256 {
        meta.insert(
            "file_enc_sha256".into(),
            serde_json::json!(STANDARD.encode(sha)),
        );
    }
}

/// Fields every downloadable media message carries.
struct MediaFields<'a> {
    media_type: &'static str,
    mimetype: &'a Option<String>,
    file_length: Option<u64>,
    direct_path: &'a Option<String>,
    media_key: &'a Option<Vec<u8>>,
    file_sha256: &'a Option<Vec<u8>>,
    file_enc_sha256: &'a Option<Vec<u8>>,
}

/// Metadata for a media message: the common download fields, then the
/// type-specific ones `extra` adds.
fn media_metadata(
    fields: MediaFields<'_>,
    extra: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> serde_json::Value {
    let mut meta = serde_json::Map::new();
    if let Some(mime) = fields.mimetype {
        meta.insert("mimetype".into(), serde_json::json!(mime));
    }
    if let Some(size) = fields.file_length {
        meta.insert("file_size".into(), serde_json::json!(size));
    }
    if let Some(path) = fields.direct_path {
        meta.insert("direct_path".into(), serde_json::json!(path));
    }
    meta.insert("media_type".into(), serde_json::json!(fields.media_type));
    insert_download_fields(
        &mut meta,
        fields.media_key,
        fields.file_sha256,
        fields.file_enc_sha256,
    );
    extra(&mut meta);
    serde_json::Value::Object(meta)
}

fn insert_opt<T: serde::Serialize>(
    meta: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &Option<T>,
) {
    if let Some(v) = value {
        meta.insert(key.into(), serde_json::json!(v));
    }
}

/// Metadata of a media message, including what `void whatsapp download`
/// needs. Covers documents, images, videos, video notes, audio and stickers.
pub(crate) fn extract_media_metadata(msg: &WaMessage) -> Option<serde_json::Value> {
    let base = msg.get_base_message();

    if let Some(ref doc) = base.document_message {
        return Some(media_metadata(
            MediaFields {
                media_type: "document",
                mimetype: &doc.mimetype,
                file_length: doc.file_length,
                direct_path: &doc.direct_path,
                media_key: &doc.media_key,
                file_sha256: &doc.file_sha256,
                file_enc_sha256: &doc.file_enc_sha256,
            },
            |meta| {
                insert_opt(meta, "file_name", &doc.file_name);
                insert_opt(meta, "title", &doc.title);
                insert_opt(meta, "page_count", &doc.page_count);
            },
        ));
    }

    if let Some(ref img) = base.image_message {
        return Some(media_metadata(
            MediaFields {
                media_type: "image",
                mimetype: &img.mimetype,
                file_length: img.file_length,
                direct_path: &img.direct_path,
                media_key: &img.media_key,
                file_sha256: &img.file_sha256,
                file_enc_sha256: &img.file_enc_sha256,
            },
            |meta| {
                insert_opt(meta, "width", &img.width);
                insert_opt(meta, "height", &img.height);
            },
        ));
    }

    // A video note (`ptv_message`) is a video for download purposes.
    if let Some(vid) = base.video_message.as_ref().or(base.ptv_message.as_ref()) {
        return Some(media_metadata(
            MediaFields {
                media_type: "video",
                mimetype: &vid.mimetype,
                file_length: vid.file_length,
                direct_path: &vid.direct_path,
                media_key: &vid.media_key,
                file_sha256: &vid.file_sha256,
                file_enc_sha256: &vid.file_enc_sha256,
            },
            |meta| {
                insert_opt(meta, "duration_secs", &vid.seconds);
                insert_opt(meta, "width", &vid.width);
                insert_opt(meta, "height", &vid.height);
                if base.ptv_message.is_some() && base.video_message.is_none() {
                    meta.insert("video_note".into(), serde_json::json!(true));
                }
            },
        ));
    }

    if let Some(ref aud) = base.audio_message {
        return Some(media_metadata(
            MediaFields {
                media_type: "audio",
                mimetype: &aud.mimetype,
                file_length: aud.file_length,
                direct_path: &aud.direct_path,
                media_key: &aud.media_key,
                file_sha256: &aud.file_sha256,
                file_enc_sha256: &aud.file_enc_sha256,
            },
            |meta| {
                insert_opt(meta, "duration_secs", &aud.seconds);
                insert_opt(meta, "voice_note", &aud.ptt);
            },
        ));
    }

    if let Some(ref sticker) = base.sticker_message {
        return Some(media_metadata(
            MediaFields {
                media_type: "sticker",
                mimetype: &sticker.mimetype,
                file_length: sticker.file_length,
                direct_path: &sticker.direct_path,
                media_key: &sticker.media_key,
                file_sha256: &sticker.file_sha256,
                file_enc_sha256: &sticker.file_enc_sha256,
            },
            |meta| {
                insert_opt(meta, "width", &sticker.width);
                insert_opt(meta, "height", &sticker.height);
                insert_opt(meta, "animated", &sticker.is_animated);
            },
        ));
    }

    None
}

/// Id of the message `msg` quotes, if it is a reply.
pub(crate) fn extract_quoted_id(msg: &WaMessage) -> Option<String> {
    context_info(msg)
        .and_then(|c| c.stanza_id.clone())
        .filter(|id| !id.is_empty())
}

/// What `msg` says about its context: the quoted message, the mentions.
///
/// Looks through ephemeral / view-once / device-sent wrappers and at every
/// message kind that carries a `context_info`, not only extended text: a
/// photo sent as a reply carries it on its `image_message`.
pub(crate) fn context_info(msg: &WaMessage) -> Option<&ContextInfo> {
    let base = msg.get_base_message();
    macro_rules! context_of {
        ($($field:ident),+ $(,)?) => {
            None$(.or_else(|| base.$field.as_ref().and_then(|m| m.context_info.as_deref())))+
        };
    }
    context_of!(
        extended_text_message,
        image_message,
        video_message,
        ptv_message,
        audio_message,
        document_message,
        sticker_message,
        location_message,
        live_location_message,
        contact_message,
        contacts_array_message,
        poll_creation_message,
        group_invite_message,
    )
}
