use void_core::connector::Connector;
use void_core::models::{ConnectorType, MessageContent};

use super::send::build_wa_message;
use super::*;
use crate::CONNECTOR_ID;
use wa_rs::download::MediaType as WaMediaType;
use wa_rs_proto::whatsapp::message::ExtendedTextMessage;
use wa_rs_proto::whatsapp::{ContextInfo, Message as WaMessage};

#[tokio::test]
async fn health_check_missing_session_db_suggests_setup() {
    let session_path =
        std::env::temp_dir().join(format!("void-wa-missing-{}.db", uuid::Uuid::new_v4()));
    let connector = WhatsAppConnector::new("test-conn", &session_path.to_string_lossy());

    let status = connector.health_check().await.unwrap();

    assert!(!status.ok);
    assert!(status.message.contains("setup"));
    assert_eq!(status.connection_id, "test-conn");
    assert_eq!(
        status.connector_type,
        ConnectorType::from_static(CONNECTOR_ID)
    );
}

#[tokio::test]
async fn health_check_empty_session_db_file_is_ok() {
    let session_path =
        std::env::temp_dir().join(format!("void-wa-empty-{}.db", uuid::Uuid::new_v4()));
    std::fs::File::create(&session_path).unwrap();
    let connector = WhatsAppConnector::new("test-conn", &session_path.to_string_lossy());

    let status = connector.health_check().await.unwrap();

    assert!(status.ok);
    assert!(status.message.contains("session"));
    assert_eq!(status.connection_id, "test-conn");
    assert_eq!(
        status.connector_type,
        ConnectorType::from_static(CONNECTOR_ID)
    );

    let _ = std::fs::remove_file(&session_path);
}

/// After a logout the session file is still on disk, but the connection is
/// gone for good: health must say so and point at `void setup` (WA-01).
#[tokio::test]
async fn health_check_reports_a_logged_out_session_as_broken() {
    let session_path =
        std::env::temp_dir().join(format!("void-wa-loggedout-{}.db", uuid::Uuid::new_v4()));
    std::fs::File::create(&session_path).unwrap();
    let connector = WhatsAppConnector::new("test-conn", &session_path.to_string_lossy());
    *connector.terminal.lock().unwrap() =
        Some(lifecycle::TerminalReason::LoggedOut("code 401".into()));

    let status = connector.health_check().await.unwrap();

    assert!(!status.ok);
    assert!(status.message.contains("void setup"), "{}", status.message);
    let _ = std::fs::remove_file(&session_path);
}

/// A CLI-side connection (send without the daemon, download, setup) must
/// store what WhatsApp delivers to it: wa-rs acks every message, so a dropped
/// one is never delivered again (WA-02).
#[tokio::test]
async fn cli_side_connection_stores_incoming_messages() {
    let dir = tempfile_dir("void-wa-cli-store");
    let session = dir.join("whatsapp-c.db");
    let connector = WhatsAppConnector::new("c", &session.to_string_lossy());

    let db = connector
        .store_for_connection()
        .expect("store next to the session file");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let sink = connector.event_sink(Some(Arc::clone(&db)), Some(tx));

    let info = wa_rs::types::message::MessageInfo {
        id: "MSG1".into(),
        push_name: "Alice".into(),
        timestamp: chrono::Utc::now(),
        source: wa_rs::types::message::MessageSource {
            chat: parse_jid("33611111111@s.whatsapp.net").unwrap(),
            sender: parse_jid("33611111111@s.whatsapp.net").unwrap(),
            ..Default::default()
        },
        ..Default::default()
    };
    let msg = WaMessage {
        conversation: Some("hello while the daemon was down".into()),
        ..Default::default()
    };
    sink.store(&wa_rs::types::events::Event::Message(Box::new(msg), info))
        .await;

    let stored = db
        .find_message_by_external_id("c", "MSG1")
        .unwrap()
        .expect("message stored by the CLI-side connection");
    assert_eq!(
        stored.body.as_deref(),
        Some("hello while the daemon was down")
    );
    // The on-disk store next to the session file holds it, not a scratch DB.
    assert!(dir.join("void.db").exists());
    std::fs::remove_dir_all(&dir).ok();
}

fn tempfile_dir(prefix: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn parse_jid_phone_number() {
    let jid = parse_jid("33612345678").unwrap();
    assert_eq!(jid.to_string(), "33612345678@s.whatsapp.net");
}

#[test]
fn parse_jid_full_dm() {
    let jid = parse_jid("33612345678@s.whatsapp.net").unwrap();
    assert_eq!(jid.to_string(), "33612345678@s.whatsapp.net");
}

#[test]
fn parse_jid_group() {
    let jid = parse_jid("120363123456789@g.us").unwrap();
    assert_eq!(jid.to_string(), "120363123456789@g.us");
}

#[test]
fn normalize_phone_strips_prefix() {
    assert_eq!(normalize_phone("+33 6 12 34 56 78"), "33612345678");
}

#[test]
fn determine_media_type_from_extension() {
    assert_eq!(
        media::determine_media_type("photo.jpg").0,
        WaMediaType::Image
    );
    assert_eq!(
        media::determine_media_type("clip.mp4").0,
        WaMediaType::Video
    );
    assert_eq!(
        media::determine_media_type("voice.ogg").0,
        WaMediaType::Audio
    );
    assert_eq!(
        media::determine_media_type("doc.pdf").0,
        WaMediaType::Document
    );
    assert_eq!(
        media::determine_media_type("file.unknown").0,
        WaMediaType::Document
    );
}

#[test]
fn extract_text_conversation() {
    let msg = WaMessage {
        conversation: Some("hello".into()),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("hello".into()));
}

#[test]
fn extract_text_extended() {
    let msg = WaMessage {
        extended_text_message: Some(Box::new(ExtendedTextMessage {
            text: Some("extended hello".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("extended hello".into()));
}

#[test]
fn extract_text_ephemeral_wrapper() {
    use wa_rs_proto::whatsapp::message::FutureProofMessage;
    let msg = WaMessage {
        ephemeral_message: Some(Box::new(FutureProofMessage {
            message: Some(Box::new(WaMessage {
                conversation: Some("ephemeral text".into()),
                ..Default::default()
            })),
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("ephemeral text".into()));
}

#[test]
fn extract_text_device_sent_wrapper() {
    use wa_rs_proto::whatsapp::message::DeviceSentMessage;
    let msg = WaMessage {
        device_sent_message: Some(Box::new(DeviceSentMessage {
            message: Some(Box::new(WaMessage {
                extended_text_message: Some(Box::new(ExtendedTextMessage {
                    text: Some("from other device".into()),
                    ..Default::default()
                })),
                ..Default::default()
            })),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(
        extract::extract_text(&msg),
        Some("from other device".into())
    );
}

#[test]
fn extract_text_view_once_wrapper() {
    use wa_rs_proto::whatsapp::message::{FutureProofMessage, ImageMessage};
    let msg = WaMessage {
        view_once_message: Some(Box::new(FutureProofMessage {
            message: Some(Box::new(WaMessage {
                image_message: Some(Box::new(ImageMessage {
                    caption: Some("view once caption".into()),
                    ..Default::default()
                })),
                ..Default::default()
            })),
        })),
        ..Default::default()
    };
    assert_eq!(
        extract::extract_text(&msg),
        Some("view once caption".into())
    );
}

#[test]
fn extract_text_edited_message_wrapper() {
    use wa_rs_proto::whatsapp::message::FutureProofMessage;
    let msg = WaMessage {
        edited_message: Some(Box::new(FutureProofMessage {
            message: Some(Box::new(WaMessage {
                conversation: Some("edited text".into()),
                ..Default::default()
            })),
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("edited text".into()));
}

#[test]
fn extract_text_protocol_message_returns_none() {
    use wa_rs_proto::whatsapp::message::ProtocolMessage;
    let msg = WaMessage {
        protocol_message: Some(Box::new(ProtocolMessage::default())),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), None);
}

#[test]
fn extract_text_image_caption() {
    use wa_rs_proto::whatsapp::message::ImageMessage;
    let msg = WaMessage {
        image_message: Some(Box::new(ImageMessage {
            caption: Some("photo caption".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("photo caption".into()));
}

#[test]
fn extract_text_sticker_fallback() {
    use wa_rs_proto::whatsapp::message::StickerMessage;
    let msg = WaMessage {
        sticker_message: Some(Box::new(StickerMessage::default())),
        ..Default::default()
    };
    assert_eq!(
        extract::extract_text(&msg),
        Some("\u{1f5bc}\u{fe0f} Sticker".into())
    );
}

#[test]
fn extract_text_audio_fallback() {
    use wa_rs_proto::whatsapp::message::AudioMessage;
    let msg = WaMessage {
        audio_message: Some(Box::new(AudioMessage::default())),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("\u{1f3b5} Audio".into()));
}

#[test]
fn extract_media_type_image() {
    use wa_rs_proto::whatsapp::message::ImageMessage;
    let msg = WaMessage {
        image_message: Some(Box::new(ImageMessage::default())),
        ..Default::default()
    };
    assert_eq!(extract::extract_media_type(&msg), Some("image".into()));
}

#[test]
fn extract_media_type_through_ephemeral() {
    use wa_rs_proto::whatsapp::message::{FutureProofMessage, VideoMessage};
    let msg = WaMessage {
        ephemeral_message: Some(Box::new(FutureProofMessage {
            message: Some(Box::new(WaMessage {
                video_message: Some(Box::new(VideoMessage::default())),
                ..Default::default()
            })),
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_media_type(&msg), Some("video".into()));
}

#[test]
fn extract_media_type_none_for_text() {
    let msg = WaMessage {
        conversation: Some("just text".into()),
        ..Default::default()
    };
    assert_eq!(extract::extract_media_type(&msg), None);
}

#[test]
fn build_text_message_simple() {
    let content = MessageContent::from_text("test");
    let msg = build_wa_message(&content, None).unwrap();
    assert_eq!(msg.conversation, Some("test".into()));
    assert!(msg.extended_text_message.is_none());
}

#[test]
fn build_quoted_message() {
    let content = MessageContent::from_text("reply text");
    let ctx = ContextInfo {
        stanza_id: Some("orig_msg_123".into()),
        ..Default::default()
    };
    let msg = build_wa_message(&content, Some(ctx)).unwrap();
    assert!(msg.conversation.is_none());
    let ext = msg.extended_text_message.as_ref().unwrap();
    assert_eq!(ext.text, Some("reply text".into()));
    assert_eq!(
        ext.context_info.as_ref().unwrap().stanza_id,
        Some("orig_msg_123".into())
    );
}

#[test]
fn extract_text_reaction_returns_none() {
    use wa_rs_proto::whatsapp::message::ReactionMessage;
    let msg = WaMessage {
        reaction_message: Some(ReactionMessage {
            text: Some("❤️".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    // Reactions are handled via metadata on the target message, not as separate messages
    assert_eq!(extract::extract_text(&msg), None);
    assert_eq!(extract::extract_media_type(&msg), None);
}

#[test]
fn extract_text_poll() {
    use wa_rs_proto::whatsapp::message::PollCreationMessage;
    let msg = WaMessage {
        poll_creation_message: Some(Box::new(PollCreationMessage {
            name: Some("Favorite color?".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(
        extract::extract_text(&msg),
        Some("📊 Favorite color?".into())
    );
    assert_eq!(extract::extract_media_type(&msg), Some("poll".into()));
}

#[test]
fn extract_text_group_invite() {
    use wa_rs_proto::whatsapp::message::GroupInviteMessage;
    let msg = WaMessage {
        group_invite_message: Some(Box::new(GroupInviteMessage {
            group_name: Some("My Group".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(
        extract::extract_text(&msg),
        Some("👥 Group invite: My Group".into())
    );
    assert_eq!(extract::extract_media_type(&msg), Some("invite".into()));
}

#[test]
fn extract_text_call() {
    use wa_rs_proto::whatsapp::message::Call;
    let msg = WaMessage {
        call: Some(Box::new(Call::default())),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("📞 Call".into()));
    assert_eq!(extract::extract_media_type(&msg), Some("call".into()));
}

#[test]
fn extract_text_video_note() {
    use wa_rs_proto::whatsapp::message::VideoMessage;
    let msg = WaMessage {
        ptv_message: Some(Box::new(VideoMessage::default())),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("🎥 Video note".into()));
    assert_eq!(extract::extract_media_type(&msg), Some("video".into()));
}

#[test]
fn extract_text_event() {
    use wa_rs_proto::whatsapp::message::EventMessage;
    let msg = WaMessage {
        event_message: Some(Box::new(EventMessage {
            name: Some("Team meeting".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("📅 Team meeting".into()));
    assert_eq!(extract::extract_media_type(&msg), Some("event".into()));
}

#[test]
fn is_system_message_sender_key_distribution() {
    use wa_rs_proto::whatsapp::message::SenderKeyDistributionMessage;
    let msg = WaMessage {
        sender_key_distribution_message: Some(SenderKeyDistributionMessage::default()),
        ..Default::default()
    };
    assert!(sync::is_system_message(&msg));
}

#[test]
fn is_system_message_protocol() {
    use wa_rs_proto::whatsapp::message::ProtocolMessage;
    let msg = WaMessage {
        protocol_message: Some(Box::new(ProtocolMessage::default())),
        ..Default::default()
    };
    assert!(sync::is_system_message(&msg));
}

#[test]
fn is_system_message_false_for_text() {
    let msg = WaMessage {
        conversation: Some("hello".into()),
        ..Default::default()
    };
    assert!(!sync::is_system_message(&msg));
}

#[test]
fn extract_text_image_no_caption_fallback() {
    use wa_rs_proto::whatsapp::message::ImageMessage;
    let msg = WaMessage {
        image_message: Some(Box::new(ImageMessage::default())),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("📷 Image".into()));
}

#[test]
fn extract_text_document_fallback() {
    use wa_rs_proto::whatsapp::message::DocumentMessage;
    let msg = WaMessage {
        document_message: Some(Box::new(DocumentMessage::default())),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("📄 Document".into()));
}

#[test]
fn extract_text_document_with_filename() {
    use wa_rs_proto::whatsapp::message::DocumentMessage;
    let msg = WaMessage {
        document_message: Some(Box::new(DocumentMessage {
            file_name: Some("report.pdf".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("📄 report.pdf".into()));
}

#[test]
fn extract_media_metadata_document() {
    use wa_rs_proto::whatsapp::message::DocumentMessage;
    let msg = WaMessage {
        document_message: Some(Box::new(DocumentMessage {
            file_name: Some("report.pdf".into()),
            mimetype: Some("application/pdf".into()),
            file_length: Some(102400),
            page_count: Some(5),
            ..Default::default()
        })),
        ..Default::default()
    };
    let meta = extract::extract_media_metadata(&msg).unwrap();
    assert_eq!(meta["file_name"], "report.pdf");
    assert_eq!(meta["mimetype"], "application/pdf");
    assert_eq!(meta["file_size"], 102400);
    assert_eq!(meta["page_count"], 5);
}

#[test]
fn extract_media_metadata_image() {
    use wa_rs_proto::whatsapp::message::ImageMessage;
    let msg = WaMessage {
        image_message: Some(Box::new(ImageMessage {
            mimetype: Some("image/jpeg".into()),
            file_length: Some(50000),
            width: Some(1920),
            height: Some(1080),
            ..Default::default()
        })),
        ..Default::default()
    };
    let meta = extract::extract_media_metadata(&msg).unwrap();
    assert_eq!(meta["mimetype"], "image/jpeg");
    assert_eq!(meta["file_size"], 50000);
    assert_eq!(meta["width"], 1920);
    assert_eq!(meta["height"], 1080);
}

#[test]
fn extract_media_metadata_none_for_text() {
    let msg = WaMessage {
        conversation: Some("just text".into()),
        ..Default::default()
    };
    assert!(extract::extract_media_metadata(&msg).is_none());
}

#[test]
fn parse_jid_preserves_group_server() {
    let jid = parse_jid("120363@g.us").unwrap();
    assert_eq!(jid.to_string(), "120363@g.us");
}

#[test]
fn parse_jid_custom_server_passthrough() {
    let jid = parse_jid("12345@lid").unwrap();
    assert_eq!(jid.to_string(), "12345@lid");
}

#[test]
fn parse_jid_bare_number_defaults_to_whatsapp_net() {
    let jid = parse_jid("123").unwrap();
    assert_eq!(jid.to_string(), "123@s.whatsapp.net");
}

#[test]
fn parse_jid_with_at_does_not_append_default_server() {
    // Anything containing '@' is split rather than treated as a bare number.
    let jid = parse_jid("user@example.server").unwrap();
    assert_eq!(jid.to_string(), "user@example.server");
}

#[test]
fn normalize_phone_already_clean() {
    assert_eq!(normalize_phone("33612345678"), "33612345678");
}

#[test]
fn normalize_phone_strips_non_digits() {
    assert_eq!(normalize_phone("+1 (650) 555-0100"), "16505550100");
}

#[test]
fn normalize_phone_drops_letters() {
    assert_eq!(normalize_phone("33-ABC-612"), "33612");
}

#[test]
fn normalize_phone_empty() {
    assert_eq!(normalize_phone(""), "");
}

#[test]
fn determine_media_type_default_mime_strings() {
    // PNG announces image/png: claiming image/jpeg on PNG bytes broke rendering
    // on receiving clients. See determine_media_type_does_not_lie_about_png_gif_webp.
    assert_eq!(media::determine_media_type("a.png").1, "image/png");
    assert_eq!(media::determine_media_type("a.mp4").1, "video/mp4");
    assert_eq!(
        media::determine_media_type("a.ogg").1,
        "audio/ogg; codecs=opus"
    );
    // Each audio/video format announces its own MIME, not Ogg/Opus or MP4.
    assert_eq!(
        media::determine_media_type("a.mp3"),
        (WaMediaType::Audio, "audio/mpeg")
    );
    assert_eq!(
        media::determine_media_type("a.m4a"),
        (WaMediaType::Audio, "audio/mp4")
    );
    assert_eq!(
        media::determine_media_type("a.wav"),
        (WaMediaType::Document, "audio/wav")
    );
    assert_eq!(
        media::determine_media_type("a.mov"),
        (WaMediaType::Document, "video/quicktime")
    );
    assert_eq!(
        media::determine_media_type("a.avi"),
        (WaMediaType::Document, "video/x-msvideo")
    );
    assert_eq!(
        media::determine_media_type("a.bin").1,
        "application/octet-stream"
    );
}

#[test]
fn determine_media_type_uppercase_extension() {
    // Extension is lowercased before matching.
    assert_eq!(
        media::determine_media_type("PHOTO.JPG").0,
        WaMediaType::Image
    );
}

#[test]
fn extract_quoted_id_present() {
    let msg = WaMessage {
        extended_text_message: Some(Box::new(ExtendedTextMessage {
            text: Some("reply".into()),
            context_info: Some(Box::new(ContextInfo {
                stanza_id: Some("ORIGINAL_ID".into()),
                ..Default::default()
            })),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_quoted_id(&msg), Some("ORIGINAL_ID".into()));
}

#[test]
fn extract_quoted_id_absent_for_plain_text() {
    let msg = WaMessage {
        conversation: Some("hi".into()),
        ..Default::default()
    };
    assert_eq!(extract::extract_quoted_id(&msg), None);
}

#[test]
fn extract_quoted_id_none_when_no_context_info() {
    let msg = WaMessage {
        extended_text_message: Some(Box::new(ExtendedTextMessage {
            text: Some("no quote".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_quoted_id(&msg), None);
}

#[test]
fn extract_text_location_with_name() {
    use wa_rs_proto::whatsapp::message::LocationMessage;
    let msg = WaMessage {
        location_message: Some(Box::new(LocationMessage {
            name: Some("Eiffel Tower".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("Eiffel Tower".into()));
    assert_eq!(extract::extract_media_type(&msg), Some("location".into()));
}

#[test]
fn extract_text_location_without_name_fallback() {
    use wa_rs_proto::whatsapp::message::LocationMessage;
    let msg = WaMessage {
        location_message: Some(Box::new(LocationMessage::default())),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("📍 Location".into()));
}

#[test]
fn extract_text_contact() {
    use wa_rs_proto::whatsapp::message::ContactMessage;
    let msg = WaMessage {
        contact_message: Some(Box::new(ContactMessage {
            display_name: Some("Jane Doe".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("👤 Jane Doe".into()));
    assert_eq!(extract::extract_media_type(&msg), Some("contact".into()));
}

#[test]
fn extract_text_contact_without_name_fallback() {
    use wa_rs_proto::whatsapp::message::ContactMessage;
    let msg = WaMessage {
        contact_message: Some(Box::new(ContactMessage::default())),
        ..Default::default()
    };
    assert_eq!(extract::extract_text(&msg), Some("👤 Contact".into()));
}

#[test]
fn extract_media_type_sticker() {
    use wa_rs_proto::whatsapp::message::StickerMessage;
    let msg = WaMessage {
        sticker_message: Some(Box::new(StickerMessage::default())),
        ..Default::default()
    };
    assert_eq!(extract::extract_media_type(&msg), Some("sticker".into()));
}

#[test]
fn extract_media_metadata_video() {
    use wa_rs_proto::whatsapp::message::VideoMessage;
    let msg = WaMessage {
        video_message: Some(Box::new(VideoMessage {
            mimetype: Some("video/mp4".into()),
            file_length: Some(2_000_000),
            seconds: Some(30),
            width: Some(1280),
            height: Some(720),
            ..Default::default()
        })),
        ..Default::default()
    };
    let meta = extract::extract_media_metadata(&msg).unwrap();
    assert_eq!(meta["mimetype"], "video/mp4");
    assert_eq!(meta["file_size"], 2_000_000);
    assert_eq!(meta["duration_secs"], 30);
    assert_eq!(meta["width"], 1280);
    assert_eq!(meta["height"], 720);
    assert_eq!(meta["media_type"], "video");
}

#[test]
fn extract_media_metadata_audio_voice_note() {
    use wa_rs_proto::whatsapp::message::AudioMessage;
    let msg = WaMessage {
        audio_message: Some(Box::new(AudioMessage {
            mimetype: Some("audio/ogg; codecs=opus".into()),
            file_length: Some(12345),
            seconds: Some(7),
            ptt: Some(true),
            ..Default::default()
        })),
        ..Default::default()
    };
    let meta = extract::extract_media_metadata(&msg).unwrap();
    assert_eq!(meta["mimetype"], "audio/ogg; codecs=opus");
    assert_eq!(meta["file_size"], 12345);
    assert_eq!(meta["duration_secs"], 7);
    assert_eq!(meta["voice_note"], true);
    assert_eq!(meta["media_type"], "audio");
}

#[test]
fn extract_media_metadata_encodes_download_fields_base64() {
    use wa_rs_proto::whatsapp::message::ImageMessage;
    let msg = WaMessage {
        image_message: Some(Box::new(ImageMessage {
            mimetype: Some("image/jpeg".into()),
            media_key: Some(vec![1, 2, 3]),
            file_sha256: Some(vec![4, 5, 6]),
            file_enc_sha256: Some(vec![7, 8, 9]),
            ..Default::default()
        })),
        ..Default::default()
    };
    let meta = extract::extract_media_metadata(&msg).unwrap();
    // base64(STANDARD) of [1,2,3] = "AQID", [4,5,6] = "BAUG", [7,8,9] = "BwgJ"
    assert_eq!(meta["media_key"], "AQID");
    assert_eq!(meta["file_sha256"], "BAUG");
    assert_eq!(meta["file_enc_sha256"], "BwgJ");
}

#[test]
fn build_wa_message_file_content_is_error() {
    let content = MessageContent::File {
        path: std::env::temp_dir().join("z.png"),
        caption: Some("cap".into()),
        mime_type: Some("image/png".into()),
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
    };
    assert!(build_wa_message(&content, None).is_err());
}

#[test]
fn build_wa_message_text_with_context_uses_extended() {
    let content = MessageContent::from_text("hello");
    let ctx = ContextInfo {
        stanza_id: Some("q1".into()),
        ..Default::default()
    };
    let msg = build_wa_message(&content, Some(ctx)).unwrap();
    assert!(msg.conversation.is_none());
    let ext = msg.extended_text_message.as_ref().unwrap();
    assert_eq!(ext.text, Some("hello".into()));
    assert_eq!(
        ext.context_info.as_ref().unwrap().stanza_id,
        Some("q1".into())
    );
}

#[test]
fn is_system_message_keep_in_chat() {
    use wa_rs_proto::whatsapp::message::KeepInChatMessage;
    let msg = WaMessage {
        keep_in_chat_message: Some(KeepInChatMessage::default()),
        ..Default::default()
    };
    assert!(sync::is_system_message(&msg));
}

#[test]
fn is_system_message_pin_in_chat() {
    use wa_rs_proto::whatsapp::message::PinInChatMessage;
    let msg = WaMessage {
        pin_in_chat_message: Some(PinInChatMessage::default()),
        ..Default::default()
    };
    assert!(sync::is_system_message(&msg));
}

// --- history sync via Event::JoinedGroup -------------------------------------
//
// Regression guard for PR #74 review: `LazyConversation::conversation()` clears
// `conv.messages` after decoding as a memory optimisation, so storing from it
// persists conversation metadata and zero messages. The connector must decode
// with `get()`, which keeps the messages. These tests pin that difference so a
// future edit back to `conversation()` fails loudly instead of silently
// dropping the backfill.

fn history_conversation_bytes(chat_jid: &str, texts: &[&str]) -> Vec<u8> {
    use prost::Message as _;
    use wa_rs_proto::whatsapp::{
        Conversation as WaConversation, HistorySyncMsg, MessageKey, WebMessageInfo,
    };

    let messages = texts
        .iter()
        .enumerate()
        .map(|(i, text)| HistorySyncMsg {
            message: Some(WebMessageInfo {
                key: MessageKey {
                    remote_jid: Some(chat_jid.to_string()),
                    from_me: Some(false),
                    id: Some(format!("MSG{i}")),
                    ..Default::default()
                },
                message: Some(WaMessage {
                    conversation: Some((*text).to_string()),
                    ..Default::default()
                }),
                message_timestamp: Some(1_700_000_000 + i as u64),
                push_name: Some("Tester".into()),
                ..Default::default()
            }),
            msg_order_id: Some(i as u64),
        })
        .collect();

    let conv = WaConversation {
        id: chat_jid.to_string(),
        name: Some("History chat".into()),
        messages,
        ..Default::default()
    };
    conv.encode_to_vec()
}

#[test]
fn lazy_conversation_conversation_strips_messages_but_get_keeps_them() {
    use wa_rs::types::events::LazyConversation;

    let bytes = history_conversation_bytes("33612345678@s.whatsapp.net", &["one", "two"]);

    // get(): messages preserved. This is what the connector relies on.
    let lazy = LazyConversation::new(bytes.clone());
    let conv = lazy.get().expect("valid conversation");
    assert_eq!(conv.messages.len(), 2);

    // conversation(): same payload, messages cleared by the memory optimisation.
    let lazy = LazyConversation::new(bytes);
    assert!(lazy.conversation().messages.is_empty());
}

#[test]
fn lazy_conversation_get_returns_none_on_garbage() {
    use wa_rs::types::events::LazyConversation;

    // Empty payload decodes to a default Conversation with an empty id, not a
    // panic: prost succeeds on [] and get() is None because id is empty.
    assert!(LazyConversation::new(Vec::new()).get().is_none());
    let empty = LazyConversation::new(Vec::new());
    assert!(empty.conversation().id.is_empty());
}

#[test]
fn store_conversation_from_lazy_get_persists_messages() {
    use wa_rs::types::events::LazyConversation;

    let db = void_core::db::Database::open_in_memory().unwrap();
    let bytes = history_conversation_bytes("33612345678@s.whatsapp.net", &["one", "two", "three"]);
    let lazy = LazyConversation::new(bytes);
    let own = OwnIdentity::default();

    let stored = sync::store_conversation(&db, "test-conn", &own, lazy.get().unwrap()).unwrap();

    assert_eq!(stored, 3);
    let rows = db
        .list_messages("wa_test-conn_33612345678@s.whatsapp.net", 10, None, None)
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].body.as_deref(), Some("one"));
}

#[test]
fn store_conversation_from_lazy_conversation_stores_nothing() {
    use wa_rs::types::events::LazyConversation;

    // The bug this PR review caught: metadata lands, messages do not.
    let db = void_core::db::Database::open_in_memory().unwrap();
    let bytes = history_conversation_bytes("33698765432@s.whatsapp.net", &["one", "two"]);
    let lazy = LazyConversation::new(bytes);
    let own = OwnIdentity::default();

    let stored = sync::store_conversation(&db, "test-conn", &own, lazy.conversation()).unwrap();

    assert_eq!(stored, 0);
}

fn text_content(body: &str) -> MessageContent {
    MessageContent::Text {
        body: body.to_string(),
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
    }
}

/// Builds a real `wa_rs::Client` that has never connected, so `is_connected()`
/// is false and its noise socket slot is empty. This is the dead-socket state
/// the 2026-09-11 failure sent into.
async fn disconnected_client() -> Arc<wa_rs::client::Client> {
    client_with(crate::transport::WebSocketTransportFactory::new(), None).await
}

/// A client that can be run without reaching WhatsApp: nothing listens on its
/// address, and the version it announces is given instead of downloaded.
pub(super) async fn offline_client() -> Arc<wa_rs::client::Client> {
    let nowhere = crate::transport::WebSocketTransportFactory::to("ws://127.0.0.1:1");
    client_with(nowhere, Some((2, 3000, 0))).await
}

async fn client_with(
    transport: crate::transport::WebSocketTransportFactory,
    version: Option<(u32, u32, u32)>,
) -> Arc<wa_rs::client::Client> {
    use wa_rs::store::persistence_manager::PersistenceManager;
    use wa_rs::store::traits::Backend;

    let db = format!(
        "file:void_wa_delivery_{}?mode=memory&cache=shared",
        uuid::Uuid::new_v4().simple()
    );
    let backend = Arc::new(
        wa_rs_sqlite_storage::SqliteStore::new(&db)
            .await
            .expect("in-memory wa-rs store"),
    ) as Arc<dyn Backend>;
    let pm = Arc::new(
        PersistenceManager::new(backend)
            .await
            .expect("persistence manager"),
    );
    let (client, _sync_rx) = wa_rs::client::Client::new(
        pm,
        Arc::new(transport),
        Arc::new(wa_rs_ureq_http::UreqHttpClient::new()),
        version,
    )
    .await;
    client
}

fn connector_with_client(client: Arc<wa_rs::client::Client>) -> WhatsAppConnector {
    let connector = WhatsAppConnector::new("WA-french", "/nonexistent/session.db");
    *connector.client.try_lock().expect("fresh mutex") = Some(client);
    connector
}

#[tokio::test]
async fn send_on_dead_socket_fails_instead_of_reporting_success() {
    let connector = connector_with_client(disconnected_client().await);

    let err = connector
        .send_via_sync(
            "33612345678",
            text_content("this must never be reported as sent"),
        )
        .await
        .expect_err("a send on a dead socket must not succeed");

    let text = err.to_string();
    assert!(
        text.contains("WhatsApp send aborted"),
        "unexpected error: {text}"
    );
    assert!(text.contains("WA-french"), "unexpected error: {text}");
    assert!(text.contains("was not sent"), "unexpected error: {text}");
    // The old behaviour returned Ok(message_id) here.
    assert!(!text.contains("Message sent"), "unexpected error: {text}");
}

#[tokio::test]
async fn reply_on_dead_socket_fails_instead_of_reporting_success() {
    let connector = connector_with_client(disconnected_client().await);

    let err = connector
        .reply_via_sync(
            "33612345678@s.whatsapp.net:3EB01E021E254E73BF2930",
            text_content("this must never be reported as sent"),
            false,
        )
        .await
        .expect_err("a reply on a dead socket must not succeed");

    assert!(
        err.to_string().contains("WhatsApp send aborted"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn dead_socket_send_fails_fast() {
    let connector = connector_with_client(disconnected_client().await);

    let started = std::time::Instant::now();
    let _ = connector
        .send_via_sync("33612345678", text_content("fail fast"))
        .await
        .expect_err("must fail");
    let elapsed = started.elapsed();

    // The precheck retries a few times to absorb a transient `try_lock` miss,
    // then gives up. It must not sit on the 12s barrier or the 30s write cap.
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "precheck took {elapsed:?}, expected a fast failure"
    );
}

#[tokio::test]
async fn barrier_on_dead_socket_reports_transport_failure() {
    use super::delivery::confirm_stream_past_write;

    let client = disconnected_client().await;
    let err = confirm_stream_past_write(&client, "WA-french", "3EB01E021E254E73BF2930")
        .await
        .expect_err("the barrier cannot round-trip on a dead socket");

    let text = err.to_string();
    assert!(text.contains("NOT confirmed"), "unexpected error: {text}");
    assert!(
        text.contains("3EB01E021E254E73BF2930"),
        "unexpected error: {text}"
    );
}

/// The production failure of 2026-09-11, reproduced at the seam.
///
/// `wa-rs` handed back `Ok(id)` for a stanza the server never saw, and the CLI
/// printed "Message sent (id: 3EB01E021E254E73BF2930)". Here the write is
/// stubbed to succeed exactly like that, and the barrier that follows it cannot
/// round-trip. The composed result must be an error.
#[tokio::test]
async fn a_send_that_returns_an_id_but_is_never_confirmed_is_a_failure() {
    use super::delivery::{confirm_stream_past_write, with_send_timeout};

    let client = disconnected_client().await;

    let msg_id = with_send_timeout("WA-french", async {
        Ok::<_, anyhow::Error>("3EB01E021E254E73BF2930".to_string())
    })
    .await
    .expect("the library reports success as soon as the bytes are written");
    assert_eq!(msg_id, "3EB01E021E254E73BF2930");

    let err = confirm_stream_past_write(&client, "WA-french", &msg_id)
        .await
        .expect_err("an unconfirmed send must not be reported as sent");
    assert!(err.to_string().contains("NOT confirmed"), "{err}");
}

#[test]
fn determine_media_type_heic_and_heif_are_images() {
    // iPhone photos land as .heic/.heif and must not fall through to Document.
    assert_eq!(
        media::determine_media_type("IMG_0042.heic").0,
        WaMediaType::Image
    );
    assert_eq!(
        media::determine_media_type("IMG_0042.heif").0,
        WaMediaType::Image
    );
    assert_eq!(
        media::determine_media_type("IMG_0042.HEIC").0,
        WaMediaType::Image
    );
}

#[cfg(feature = "heic")]
#[test]
fn determine_media_type_heic_declares_jpeg_because_we_transcode() {
    // With the `heic` feature we transcode before upload, so MIME is JPEG.
    assert_eq!(media::determine_media_type("IMG_0042.heic").1, "image/jpeg");
    assert_eq!(media::determine_media_type("IMG_0042.heif").1, "image/jpeg");
    assert_eq!(media::determine_media_type("IMG_0042.HEIC").1, "image/jpeg");
}

#[cfg(not(feature = "heic"))]
#[test]
fn determine_media_type_does_not_lie_about_heic_without_feature() {
    // Without libheif we must not announce image/jpeg over raw HEIC bytes.
    assert_eq!(media::determine_media_type("IMG_0042.heic").1, "image/heic");
    assert_eq!(media::determine_media_type("IMG_0042.heif").1, "image/heif");
}

#[test]
fn determine_media_type_does_not_lie_about_png_gif_webp() {
    // Announcing image/jpeg on PNG bytes breaks rendering on receiving clients.
    assert_eq!(media::determine_media_type("a.png").1, "image/png");
    assert_eq!(media::determine_media_type("a.gif").1, "image/gif");
    assert_eq!(media::determine_media_type("a.webp").1, "image/webp");
    assert_eq!(media::determine_media_type("a.jpg").1, "image/jpeg");
    assert_eq!(media::determine_media_type("a.jpeg").1, "image/jpeg");
}

// --- prepare_image: dimensions, thumbnail, HEIC transcoding ---

/// Builds a real PNG in memory, no fixture file on disk.
fn png_bytes(w: u32, h: u32) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    let img = image::RgbImage::from_fn(w, h, |x, y| {
        image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
    });
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut buf, image::ImageFormat::Png)
        .expect("encoding a PNG in memory must succeed");
    buf.into_inner()
}

#[test]
fn prepare_image_reports_the_real_dimensions() {
    let prepared = media::prepare_image(png_bytes(640, 360), "image/png")
        .expect("a valid PNG must prepare successfully");

    assert_eq!(prepared.width, 640);
    assert_eq!(prepared.height, 360);
}

#[test]
fn prepare_image_keeps_png_bytes_and_mime_untouched() {
    // Only HEIC/HEIF needs transcoding. A PNG must be uploaded as-is.
    let original = png_bytes(32, 32);

    let prepared = media::prepare_image(original.clone(), "image/png").unwrap();

    assert_eq!(prepared.bytes, original, "PNG bytes must not be re-encoded");
    assert_eq!(prepared.mime, "image/png");
}

#[test]
fn prepare_image_thumbnail_is_a_decodable_jpeg() {
    let prepared = media::prepare_image(png_bytes(800, 600), "image/png").unwrap();

    let thumb = prepared
        .thumbnail
        .expect("an image must carry a jpeg_thumbnail");
    let decoded = image::load_from_memory_with_format(&thumb, image::ImageFormat::Jpeg)
        .expect("the thumbnail must re-decode as JPEG");

    // Scaled down, aspect ratio preserved, and small enough to ride inline.
    assert!(
        decoded.width() <= 200 && decoded.height() <= 200,
        "{decoded:?}"
    );
    assert!(
        decoded.width() > decoded.height(),
        "landscape must stay landscape"
    );
    assert!(
        thumb.len() < 64 * 1024,
        "thumbnail is {} bytes",
        thumb.len()
    );
}

#[test]
fn prepare_image_rejects_bytes_that_are_not_an_image() {
    let err = media::prepare_image(b"this is not an image".to_vec(), "image/png")
        .expect_err("garbage bytes must not be reported as a valid image");
    assert!(
        err.to_string().to_lowercase().contains("image"),
        "error should mention the image decode: {err}"
    );
}

#[cfg(feature = "heic")]
#[test]
fn prepare_image_transcodes_heic_to_jpeg() {
    // 16x12 HEIC produced with `heif-enc -q 50` from a 16x12 PNG.
    //
    // The fixture's HEVC *coded* size matters more than its display size.
    // libheif enforces `max_image_size_pixels` against the coded frame, and a
    // source build of libheif (what CI compiles, since Ubuntu LTS only ships
    // 1.17) defaults that limit to 6080 pixels, far below the 1073741824 of
    // the Homebrew build used on macOS. The previous fixture displayed 16x12
    // but carried a 160x64 coded frame (10240 pixels), so it decoded on macOS
    // and failed everywhere else with "Security limit exceeded: Image size
    // 160x64 exceeds the maximum image size 6080". This one codes at 64x64
    // (4096 pixels), which is under the limit on every build.
    //
    // If this fixture is ever regenerated, check the coded size in the SPS,
    // not just `heif-info`'s reported dimensions.
    let heic = include_bytes!("fixtures/tiny.heic").to_vec();

    let prepared = media::prepare_image(heic.clone(), "image/heic")
        .expect("libheif must decode the fixture HEIC");

    assert_ne!(
        prepared.bytes, heic,
        "HEIC bytes must be replaced by a JPEG re-encode"
    );
    assert_eq!(prepared.mime, "image/jpeg");
    assert_eq!((prepared.width, prepared.height), (16, 12));

    let decoded = image::load_from_memory_with_format(&prepared.bytes, image::ImageFormat::Jpeg)
        .expect("transcoded bytes must be a real JPEG");
    assert_eq!((decoded.width(), decoded.height()), (16, 12));

    let thumb = prepared
        .thumbnail
        .expect("HEIC send path must still carry a jpeg_thumbnail");
    image::load_from_memory_with_format(&thumb, image::ImageFormat::Jpeg)
        .expect("thumbnail must be JPEG");
}

#[cfg(feature = "heic")]
#[test]
fn prepare_image_detects_heic_even_when_announced_as_jpeg() {
    // determine_media_type announces image/jpeg for .heic (post-transcode MIME).
    // Sniffing must still force a re-encode, otherwise we upload HEIC labeled JPEG.
    let heic = include_bytes!("fixtures/tiny.heic").to_vec();

    let prepared = media::prepare_image(heic.clone(), "image/jpeg")
        .expect("sniffed HEIC must decode via libheif hooks");

    assert_ne!(prepared.bytes, heic);
    assert_eq!(prepared.mime, "image/jpeg");
    image::load_from_memory_with_format(&prepared.bytes, image::ImageFormat::Jpeg)
        .expect("must be JPEG after sniff-triggered transcode");
}

#[cfg(not(feature = "heic"))]
#[test]
fn prepare_image_rejects_heic_without_feature() {
    let heic = include_bytes!("fixtures/tiny.heic").to_vec();
    let err = media::prepare_image(heic, "image/heic")
        .expect_err("HEIC prepare must fail without the heic feature");
    let msg = err.to_string();
    assert!(
        msg.contains("heic") || msg.contains("HEIC"),
        "error should mention the heic feature: {msg}"
    );
}

// --- Issue #153: messages sent by void are stored ---------------------------

fn own_identity() -> OwnIdentity {
    OwnIdentity {
        phone_jid: Some("33600000000@s.whatsapp.net".into()),
        lid_jid: Some("94004066660357@lid".into()),
    }
}

fn existing_dm(db: &void_core::db::Database, chat_jid: &str, name: &str) {
    db.upsert_conversation(&void_core::models::Conversation {
        id: format!("wa_test-conn_{chat_jid}"),
        connection_id: "test-conn".into(),
        connector: "whatsapp".into(),
        external_id: chat_jid.into(),
        name: Some(name.into()),
        kind: void_core::models::ConversationKind::Dm,
        last_message_at: Some(1_000),
        unread_count: 0,
        is_muted: false,
        metadata: None,
    })
    .unwrap();
}

#[test]
fn sent_message_is_stored_in_its_conversation() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    existing_dm(&db, "12345@lid", "Alice");
    let msg = build_wa_message(&MessageContent::from_text("diagnostic"), None).unwrap();

    let connector = WhatsAppConnector::new("test-conn", "/nonexistent/wa.db");
    connector.store_sent(&db, &own_identity(), "12345@lid", "3EB0AAAA", &msg);

    let stored = db
        .get_message("wa_test-conn_3EB0AAAA")
        .unwrap()
        .expect("sent message must be stored");
    assert_eq!(stored.external_id, "3EB0AAAA");
    assert_eq!(stored.conversation_id, "wa_test-conn_12345@lid");
    assert_eq!(stored.sender, "94004066660357@lid");
    assert_eq!(stored.body.as_deref(), Some("diagnostic"));
    assert!(stored.reply_to_id.is_none());
    assert!(!stored.is_archived);
    assert!(stored.timestamp > 1_000);

    // The contact's name is kept, only the activity time moves.
    let conv = db
        .get_conversation("wa_test-conn_12345@lid")
        .unwrap()
        .unwrap();
    assert_eq!(conv.name.as_deref(), Some("Alice"));
    assert_eq!(conv.last_message_at, Some(stored.timestamp));
}

#[test]
fn sent_quote_reply_keeps_the_quoted_id() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    existing_dm(&db, "12345@lid", "Alice");
    let ctx = ContextInfo {
        stanza_id: Some("ORIG123".into()),
        ..Default::default()
    };
    let msg = build_wa_message(&MessageContent::from_text("ok"), Some(ctx)).unwrap();

    sync::store_sent_message(
        &db,
        "test-conn",
        &own_identity(),
        "12345@lid",
        "3EB0BBBB",
        &msg,
        2_000,
    )
    .unwrap();

    let stored = db.get_message("wa_test-conn_3EB0BBBB").unwrap().unwrap();
    assert_eq!(stored.reply_to_id.as_deref(), Some("ORIG123"));
    assert_eq!(stored.body.as_deref(), Some("ok"));
    assert_eq!(stored.timestamp, 2_000);
}

#[test]
fn sent_message_to_new_chat_creates_the_conversation() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let msg = build_wa_message(&MessageContent::from_text("hi"), None).unwrap();

    sync::store_sent_message(
        &db,
        "test-conn",
        &own_identity(),
        "33611111111@s.whatsapp.net",
        "3EB0CCCC",
        &msg,
        3_000,
    )
    .unwrap();

    let conv = db
        .get_conversation("wa_test-conn_33611111111@s.whatsapp.net")
        .unwrap()
        .expect("conversation created");
    assert_eq!(conv.kind, void_core::models::ConversationKind::Dm);
    assert_eq!(conv.last_message_at, Some(3_000));
    let rows = db
        .list_messages("wa_test-conn_33611111111@s.whatsapp.net", 10, None, None)
        .unwrap();
    assert_eq!(rows.len(), 1);
}

#[test]
fn sent_notes_to_self_is_filed_under_own_lid() {
    let identity = own_identity();
    assert_eq!(
        SentTo::SelfChat("33600000000").chat_jid(&identity),
        "94004066660357@lid"
    );
    assert_eq!(SentTo::Chat("12345@lid").chat_jid(&identity), "12345@lid");
    // LID unknown: keep the target rather than dropping the message.
    assert_eq!(
        SentTo::SelfChat("33600000000@s.whatsapp.net").chat_jid(&OwnIdentity::default()),
        "33600000000@s.whatsapp.net"
    );

    let db = void_core::db::Database::open_in_memory().unwrap();
    let msg = build_wa_message(&MessageContent::from_text("note"), None).unwrap();
    sync::store_sent_message(
        &db,
        "test-conn",
        &identity,
        "94004066660357@lid",
        "3EB0DDDD",
        &msg,
        4_000,
    )
    .unwrap();
    let conv = db
        .get_conversation("wa_test-conn_94004066660357@lid")
        .unwrap()
        .unwrap();
    assert_eq!(conv.kind, void_core::models::ConversationKind::SelfChat);
    assert_eq!(conv.name.as_deref(), Some(SELF_CHAT_DISPLAY_NAME));
}

// -- handle_message (live messages) --

pub(super) fn live_info(
    id: &str,
    chat: &str,
    sender: &str,
    is_from_me: bool,
    push_name: &str,
) -> wa_rs::types::message::MessageInfo {
    let chat = parse_jid(chat).unwrap();
    wa_rs::types::message::MessageInfo {
        id: id.into(),
        push_name: push_name.into(),
        timestamp: chrono::Utc::now(),
        source: wa_rs::types::message::MessageSource {
            is_group: chat.server == "g.us",
            chat,
            // FromStr, unlike parse_jid, reads a `:device` suffix.
            sender: sender.parse().unwrap(),
            is_from_me,
            ..Default::default()
        },
        ..Default::default()
    }
}

pub(super) fn text_msg(body: &str) -> WaMessage {
    WaMessage {
        conversation: Some(body.into()),
        ..Default::default()
    }
}

fn seed_conversation(db: &void_core::db::Database, jid: &str, name: &str, unread: i64) {
    db.upsert_conversation(&void_core::models::Conversation {
        id: format!("wa_c_{jid}"),
        connection_id: "c".into(),
        connector: "whatsapp".into(),
        external_id: jid.into(),
        name: Some(name.into()),
        kind: if jid.ends_with("@g.us") {
            void_core::models::ConversationKind::Group
        } else {
            void_core::models::ConversationKind::Dm
        },
        last_message_at: Some(1),
        unread_count: unread,
        is_muted: false,
        metadata: None,
    })
    .unwrap();
}

/// A live group message must not rename the group to its JID (WA-04).
#[test]
fn live_group_message_keeps_the_history_name_and_unread_count() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    seed_conversation(&db, "120363@g.us", "Family", 4);
    let info = live_info(
        "M1",
        "120363@g.us",
        "33611111111@s.whatsapp.net",
        false,
        "Bob",
    );

    sync::handle_message(&db, "c", &text_msg("hi"), &info, &OwnIdentity::default()).unwrap();

    let conv = db.get_conversation("wa_c_120363@g.us").unwrap().unwrap();
    assert_eq!(conv.name.as_deref(), Some("Family"));
    assert_eq!(conv.unread_count, 4);
    assert_eq!(conv.kind, void_core::models::ConversationKind::Group);
}

/// My own message from the phone must not rename the chat after me.
#[test]
fn own_message_in_a_dm_does_not_rename_it() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    seed_conversation(&db, "33622222222@s.whatsapp.net", "Alice", 0);
    let info = live_info(
        "M2",
        "33622222222@s.whatsapp.net",
        "33600000000@s.whatsapp.net",
        true,
        "Me Myself",
    );

    sync::handle_message(&db, "c", &text_msg("yo"), &info, &OwnIdentity::default()).unwrap();

    let conv = db
        .get_conversation("wa_c_33622222222@s.whatsapp.net")
        .unwrap()
        .unwrap();
    assert_eq!(conv.name.as_deref(), Some("Alice"));
}

#[test]
fn inbound_dm_names_a_new_conversation_after_the_contact() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let info = live_info(
        "M3",
        "33622222222@s.whatsapp.net",
        "33622222222@s.whatsapp.net",
        false,
        "Alice",
    );

    sync::handle_message(&db, "c", &text_msg("hello"), &info, &OwnIdentity::default()).unwrap();

    let conv = db
        .get_conversation("wa_c_33622222222@s.whatsapp.net")
        .unwrap()
        .unwrap();
    assert_eq!(conv.name.as_deref(), Some("Alice"));
    assert!(db.find_message_by_external_id("c", "M3").unwrap().is_some());
}

// -- recipient normalisation (WA-05) --

#[test]
fn normalize_recipient_strips_phone_formatting() {
    assert_eq!(
        normalize_recipient("+33612345678").unwrap().to_string(),
        "33612345678@s.whatsapp.net"
    );
    assert_eq!(
        normalize_recipient("+33 6 12 34 56 78")
            .unwrap()
            .to_string(),
        "33612345678@s.whatsapp.net"
    );
    assert_eq!(
        normalize_recipient("+33612345678@s.whatsapp.net")
            .unwrap()
            .to_string(),
        "33612345678@s.whatsapp.net"
    );
}

#[test]
fn normalize_recipient_refuses_an_unresolved_name() {
    let err = normalize_recipient("#Family").unwrap_err();
    assert!(err
        .to_string()
        .contains("no WhatsApp conversation named 'Family'"));
}

#[test]
fn normalize_recipient_refuses_bogus_jids() {
    assert!(normalize_recipient("@g.us").is_err());
    assert!(normalize_recipient("alice").is_err());
    assert!(normalize_recipient("123").is_err());
    assert!(normalize_recipient("x@example.com").is_err());
}

#[test]
fn normalize_recipient_keeps_valid_jids() {
    for jid in [
        "120363@g.us",
        "94004066660357@lid",
        "33612345678@s.whatsapp.net",
    ] {
        assert_eq!(normalize_recipient(jid).unwrap().to_string(), jid);
    }
}

#[test]
fn lid_chats_are_addressed_by_phone_number_when_known() {
    use super::send::address_dm_by_phone;
    let to = |jid: &str, phone| {
        address_dm_by_phone(normalize_recipient(jid).unwrap(), phone).to_string()
    };
    assert_eq!(to(LID, Some("33612345678")), PN);
    // No mapping: the LID is the only address there is.
    assert_eq!(to(LID, None), LID);
    // Groups and phone JIDs are left alone.
    assert_eq!(to("120363@g.us", Some("33612345678")), "120363@g.us");
    assert_eq!(to(PN, Some("33700000000")), PN);
}

// -- one conversation per contact, PN or LID (WA-06) --

const PN: &str = "33612345678@s.whatsapp.net";
const LID: &str = "123456789012345@lid";

/// `void send --to <phone>` files the sent message under the PN; the answer
/// arrives addressed by LID with the PN as `sender_alt`, and must land in the
/// same conversation.
#[test]
fn inbound_lid_message_lands_in_the_conversation_of_a_send_to_the_phone() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let identity = OwnIdentity::default();
    sync::store_sent_message(&db, "c", &identity, PN, "SENT1", &text_msg("hi"), 100).unwrap();

    let mut info = live_info("REPLY1", LID, LID, false, "Alice");
    info.source.sender_alt = Some(parse_jid(PN).unwrap());
    sync::handle_message(&db, "c", &text_msg("hello back"), &info, &identity).unwrap();

    let reply = db
        .find_message_by_external_id("c", "REPLY1")
        .unwrap()
        .unwrap();
    assert_eq!(reply.conversation_id, format!("wa_c_{PN}"));
    assert!(db
        .get_conversation(&format!("wa_c_{LID}"))
        .unwrap()
        .is_none());

    // Once the pair is known, a later send to the LID joins it too.
    sync::store_sent_message(&db, "c", &identity, LID, "SENT2", &text_msg("again"), 200).unwrap();
    let sent = db
        .find_message_by_external_id("c", "SENT2")
        .unwrap()
        .unwrap();
    assert_eq!(sent.conversation_id, format!("wa_c_{PN}"));
}

#[test]
fn unrelated_jids_are_not_merged() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let identity = OwnIdentity::default();
    sync::store_sent_message(&db, "c", &identity, PN, "S1", &text_msg("hi"), 100).unwrap();
    let info = live_info("R1", LID, LID, false, "Someone else");
    sync::handle_message(&db, "c", &text_msg("hey"), &info, &identity).unwrap();
    let msg = db.find_message_by_external_id("c", "R1").unwrap().unwrap();
    assert_eq!(msg.conversation_id, format!("wa_c_{LID}"));
}

#[test]
fn transfer_timeout_grows_with_size_and_is_capped() {
    use super::media::transfer_timeout;
    assert_eq!(transfer_timeout(0), std::time::Duration::from_secs(30));
    assert_eq!(
        transfer_timeout(10_000_000),
        std::time::Duration::from_secs(130)
    );
    assert_eq!(transfer_timeout(u64::MAX), MAX_TRANSFER_TIMEOUT);
}

/// An image the decoder cannot read is sent as a document, not an error
/// that fails the whole send (WA-12).
#[test]
fn undecodable_image_is_sent_as_a_document() {
    let prepared = media::prepare_media("broken.jpg", b"not really a jpeg".to_vec());
    assert_eq!(prepared.media_type, WaMediaType::Document);
    assert_eq!(prepared.mime, "image/jpeg");
    assert_eq!(prepared.data, b"not really a jpeg");
}

#[test]
fn non_image_media_keeps_its_bytes_and_mime() {
    let prepared = media::prepare_media("song.mp3", vec![1, 2, 3]);
    assert_eq!(prepared.media_type, WaMediaType::Audio);
    assert_eq!(prepared.mime, "audio/mpeg");
    assert_eq!(prepared.data, vec![1, 2, 3]);
}

// -- quoted ids and media metadata (WA-13) --

fn quoting(id: &str) -> Option<Box<ContextInfo>> {
    Some(Box::new(ContextInfo {
        stanza_id: Some(id.into()),
        ..Default::default()
    }))
}

#[test]
fn quoted_id_of_an_image_reply() {
    let msg = WaMessage {
        image_message: Some(Box::new(wa_rs_proto::whatsapp::message::ImageMessage {
            context_info: quoting("ORIG1"),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(extract::extract_quoted_id(&msg).as_deref(), Some("ORIG1"));
}

#[test]
fn quoted_id_through_an_ephemeral_wrapper() {
    let inner = WaMessage {
        extended_text_message: Some(Box::new(ExtendedTextMessage {
            text: Some("reply".into()),
            context_info: quoting("ORIG2"),
            ..Default::default()
        })),
        ..Default::default()
    };
    let msg = WaMessage {
        ephemeral_message: Some(Box::new(
            wa_rs_proto::whatsapp::message::FutureProofMessage {
                message: Some(Box::new(inner)),
            },
        )),
        ..Default::default()
    };
    assert_eq!(extract::extract_quoted_id(&msg).as_deref(), Some("ORIG2"));
}

#[test]
fn sticker_and_video_note_have_download_metadata() {
    let sticker = WaMessage {
        sticker_message: Some(Box::new(wa_rs_proto::whatsapp::message::StickerMessage {
            direct_path: Some("/s".into()),
            media_key: Some(vec![1]),
            file_sha256: Some(vec![2]),
            file_enc_sha256: Some(vec![3]),
            mimetype: Some("image/webp".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    let meta = extract::extract_media_metadata(&sticker).expect("sticker metadata");
    assert_eq!(meta["media_type"], "sticker");
    assert_eq!(meta["direct_path"], "/s");
    assert!(meta["media_key"].is_string());

    let note = WaMessage {
        ptv_message: Some(Box::new(wa_rs_proto::whatsapp::message::VideoMessage {
            direct_path: Some("/v".into()),
            media_key: Some(vec![1]),
            ..Default::default()
        })),
        ..Default::default()
    };
    let meta = extract::extract_media_metadata(&note).expect("video note metadata");
    assert_eq!(meta["media_type"], "video");
    assert_eq!(meta["video_note"], true);
}

// -- one `sender` for my own messages (WA-14) --

#[test]
fn own_messages_get_the_same_sender_on_every_path() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let identity = OwnIdentity {
        phone_jid: Some("33600000000@s.whatsapp.net".into()),
        lid_jid: Some("94004066660357@lid".into()),
    };
    let chat = "33622222222@s.whatsapp.net";

    // Live, from my phone, with a device suffix on `from`.
    let info = live_info("LIVE", chat, "33600000000:12@s.whatsapp.net", true, "Me");
    sync::handle_message(&db, "c", &text_msg("from phone"), &info, &identity).unwrap();

    // Sent by void.
    sync::store_sent_message(
        &db,
        "c",
        &identity,
        chat,
        "SENT",
        &text_msg("from void"),
        100,
    )
    .unwrap();

    // History.
    let conv = wa_rs_proto::whatsapp::Conversation {
        id: chat.into(),
        messages: vec![wa_rs_proto::whatsapp::HistorySyncMsg {
            message: Some(wa_rs_proto::whatsapp::WebMessageInfo {
                key: wa_rs_proto::whatsapp::MessageKey {
                    id: Some("HIST".into()),
                    from_me: Some(true),
                    ..Default::default()
                },
                message: Some(text_msg("from history")),
                message_timestamp: Some(50),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    sync::store_conversation(&db, "c", &identity, &conv).unwrap();

    for id in ["LIVE", "SENT", "HIST"] {
        let msg = db.find_message_by_external_id("c", id).unwrap().unwrap();
        assert_eq!(msg.sender, "94004066660357@lid", "{id}");
        assert_eq!(msg.metadata.unwrap()["is_from_me"], true, "{id}");
    }
}

#[test]
fn inbound_sender_is_stored_without_its_device_suffix() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let info = live_info(
        "IN",
        "120363@g.us",
        "33611111111:3@s.whatsapp.net",
        false,
        "Bob",
    );
    sync::handle_message(&db, "c", &text_msg("hi"), &info, &OwnIdentity::default()).unwrap();
    let msg = db.find_message_by_external_id("c", "IN").unwrap().unwrap();
    assert_eq!(msg.sender, "33611111111@s.whatsapp.net");
    assert!(msg.metadata.is_none());
}

#[test]
fn context_window_joins_within_an_hour_and_splits_after() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let identity = OwnIdentity::default();
    let chat = "33622222222@s.whatsapp.net";
    for (id, ts) in [
        ("A", 1_000),
        ("B", 1_000 + 3_600),
        ("C", 1_000 + 3_600 + 3_601),
    ] {
        sync::store_sent_message(&db, "c", &identity, chat, id, &text_msg(id), ts).unwrap();
    }
    let ctx = |id| {
        db.find_message_by_external_id("c", id)
            .unwrap()
            .unwrap()
            .context_id
            .unwrap()
    };
    assert_eq!(ctx("A"), ctx("B"));
    assert_ne!(ctx("B"), ctx("C"));
    assert_eq!(
        ctx("C"),
        format!("wa_c-group-{chat}-{}", 1_000 + 3_600 + 3_601)
    );
}

// -- remaining WA-18 cases --

fn reaction_msg(target: &str, emoji: &str) -> WaMessage {
    WaMessage {
        reaction_message: Some(wa_rs_proto::whatsapp::message::ReactionMessage {
            key: Some(wa_rs_proto::whatsapp::MessageKey {
                id: Some(target.into()),
                ..Default::default()
            }),
            text: Some(emoji.into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn reactions_of(db: &void_core::db::Database, id: &str) -> serde_json::Value {
    db.find_message_by_external_id("c", id)
        .unwrap()
        .unwrap()
        .metadata
        .unwrap_or_default()["reactions"]
        .clone()
}

#[test]
fn reactions_are_added_replaced_and_removed_per_sender() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let identity = OwnIdentity::default();
    let chat = "120363@g.us";
    let bob = "33611111111@s.whatsapp.net";
    let carol = "33633333333@s.whatsapp.net";
    sync::handle_message(
        &db,
        "c",
        &text_msg("hi"),
        &live_info("T", chat, bob, false, "Bob"),
        &identity,
    )
    .unwrap();

    let react = |id: &str, sender: &str, emoji: &str| {
        let info = live_info(id, chat, sender, false, "x");
        sync::handle_message(&db, "c", &reaction_msg("T", emoji), &info, &identity).unwrap();
    };
    react("R1", bob, "👍");
    react("R2", carol, "❤️");
    react("R3", bob, "😂");
    let reactions = reactions_of(&db, "T");
    assert_eq!(reactions.as_array().unwrap().len(), 2);
    assert!(reactions
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["sender"] == bob && r["emoji"] == "😂"));

    react("R4", bob, "");
    let reactions = reactions_of(&db, "T");
    assert_eq!(reactions.as_array().unwrap().len(), 1);
    assert_eq!(reactions[0]["sender"], carol);

    // A reaction is not a message.
    assert!(db.find_message_by_external_id("c", "R1").unwrap().is_none());
}

/// The user's reaction sent by void, then again from the phone (under another
/// of their addresses), then a history page: one entry, still theirs.
#[test]
fn our_own_reaction_is_stored_once_and_survives_syncs() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let identity = OwnIdentity {
        phone_jid: Some("33600000000@s.whatsapp.net".into()),
        lid_jid: Some("94004066660357@lid".into()),
    };
    for chat in ["120363@g.us", "33611111111@s.whatsapp.net"] {
        let target = format!("T-{chat}");
        let bob = "33611111111@s.whatsapp.net";
        let message = live_info(&target, chat, bob, false, "Bob");
        sync::handle_message(&db, "c", &text_msg("hi"), &message, &identity).unwrap();
        let id = db
            .find_message_by_external_id("c", &target)
            .unwrap()
            .unwrap()
            .id;

        // `void react` without the daemon: only the phone number is known.
        let phone_only = OwnIdentity {
            lid_jid: None,
            ..identity.clone()
        };
        let sent = super::reaction::own_reaction(&phone_only, "c", None, Some("👍".into()));
        db.apply_reaction_change(&id, &sent).unwrap();
        let theirs = live_info("R1", chat, bob, false, "Bob");
        sync::handle_message(&db, "c", &reaction_msg(&target, "😂"), &theirs, &identity).unwrap();
        let ours = live_info("R2", chat, "94004066660357@lid", true, "Me");
        sync::handle_message(&db, "c", &reaction_msg(&target, "👍"), &ours, &identity).unwrap();
        sync::handle_message(&db, "c", &text_msg("hi"), &message, &identity).unwrap();

        let stored = reactions_of(&db, &target);
        let own: Vec<bool> = stored
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["is_from_me"].as_bool().unwrap())
            .collect();
        assert_eq!(own, [false, true], "{stored}");
        assert_eq!(stored[1]["sender"], "94004066660357@lid");

        let gone = live_info("R3", chat, "94004066660357@lid", true, "Me");
        sync::handle_message(&db, "c", &reaction_msg(&target, ""), &gone, &identity).unwrap();
        let stored = reactions_of(&db, &target);
        assert_eq!(stored.as_array().unwrap().len(), 1);
        assert_eq!(stored[0]["emoji"], "😂");
    }
}

#[test]
fn reaction_to_an_unknown_message_is_ignored() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let info = live_info(
        "R",
        "120363@g.us",
        "33611111111@s.whatsapp.net",
        false,
        "Bob",
    );
    sync::handle_message(
        &db,
        "c",
        &reaction_msg("MISSING", "👍"),
        &info,
        &OwnIdentity::default(),
    )
    .unwrap();
}

#[test]
fn reaction_replaces_non_object_metadata() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let identity = OwnIdentity::default();
    let chat = "120363@g.us";
    let bob = "33611111111@s.whatsapp.net";
    sync::handle_message(
        &db,
        "c",
        &text_msg("hi"),
        &live_info("T", chat, bob, false, "Bob"),
        &identity,
    )
    .unwrap();
    let id = db
        .find_message_by_external_id("c", "T")
        .unwrap()
        .unwrap()
        .id;
    db.update_message_metadata(&id, &serde_json::json!("garbage"))
        .unwrap();
    sync::handle_message(
        &db,
        "c",
        &reaction_msg("T", "👍"),
        &live_info("R", chat, bob, false, "Bob"),
        &identity,
    )
    .unwrap();
    assert_eq!(reactions_of(&db, "T")[0]["emoji"], "👍");
}

#[test]
fn notes_to_self_message_lands_in_the_self_chat() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let identity = OwnIdentity {
        phone_jid: Some("33600000000@s.whatsapp.net".into()),
        lid_jid: Some("94004066660357@lid".into()),
    };
    let info = live_info("N", "94004066660357@lid", "94004066660357@lid", true, "Me");
    sync::handle_message(&db, "c", &text_msg("note"), &info, &identity).unwrap();
    let conv = db
        .get_conversation("wa_c_94004066660357@lid")
        .unwrap()
        .unwrap();
    assert_eq!(conv.kind, void_core::models::ConversationKind::SelfChat);
    assert_eq!(conv.name.as_deref(), Some(SELF_CHAT_DISPLAY_NAME));
}

#[test]
fn message_without_content_is_not_stored_and_wrapped_text_is() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let chat = "33622222222@s.whatsapp.net";
    let info = live_info("EMPTY", chat, chat, false, "Alice");
    let stored = sync::handle_message(
        &db,
        "c",
        &WaMessage::default(),
        &info,
        &OwnIdentity::default(),
    )
    .unwrap();
    assert!(stored.is_none());
    assert!(db
        .find_message_by_external_id("c", "EMPTY")
        .unwrap()
        .is_none());

    let wrapped = WaMessage {
        ephemeral_message: Some(Box::new(
            wa_rs_proto::whatsapp::message::FutureProofMessage {
                message: Some(Box::new(text_msg("disappearing"))),
            },
        )),
        ..Default::default()
    };
    let info = live_info("WRAPPED", chat, chat, false, "Alice");
    sync::handle_message(&db, "c", &wrapped, &info, &OwnIdentity::default()).unwrap();
    let msg = db
        .find_message_by_external_id("c", "WRAPPED")
        .unwrap()
        .unwrap();
    assert_eq!(msg.body.as_deref(), Some("disappearing"));
}

#[test]
fn history_keeps_unread_count_and_falls_back_to_the_participant() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let conv = wa_rs_proto::whatsapp::Conversation {
        id: "120363@g.us".into(),
        name: Some("Family".into()),
        unread_count: Some(3),
        messages: vec![wa_rs_proto::whatsapp::HistorySyncMsg {
            message: Some(wa_rs_proto::whatsapp::WebMessageInfo {
                key: wa_rs_proto::whatsapp::MessageKey {
                    id: Some("H1".into()),
                    from_me: Some(false),
                    ..Default::default()
                },
                participant: Some("33611111111@s.whatsapp.net".into()),
                message: Some(text_msg("old")),
                message_timestamp: Some(10),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    sync::store_conversation(&db, "c", &OwnIdentity::default(), &conv).unwrap();
    let stored = db.get_conversation("wa_c_120363@g.us").unwrap().unwrap();
    assert_eq!(stored.unread_count, 3);
    let msg = db.find_message_by_external_id("c", "H1").unwrap().unwrap();
    assert_eq!(msg.sender, "33611111111@s.whatsapp.net");
}

/// `void reply --file` stores the quoted id of the media reply (WA-13/18).
#[test]
fn sent_media_reply_keeps_its_quoted_id() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let msg = WaMessage {
        image_message: Some(Box::new(wa_rs_proto::whatsapp::message::ImageMessage {
            caption: Some("look".into()),
            context_info: quoting("ORIG"),
            ..Default::default()
        })),
        ..Default::default()
    };
    sync::store_sent_message(
        &db,
        "c",
        &OwnIdentity::default(),
        "33622222222@s.whatsapp.net",
        "SENTIMG",
        &msg,
        10,
    )
    .unwrap();
    let stored = db
        .find_message_by_external_id("c", "SENTIMG")
        .unwrap()
        .unwrap();
    assert_eq!(stored.reply_to_id.as_deref(), Some("ORIG"));
    assert_eq!(stored.body.as_deref(), Some("look"));
}

#[test]
fn context_id_falls_back_when_the_previous_message_has_none() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let chat = "33622222222@s.whatsapp.net";
    sync::store_sent_message(
        &db,
        "c",
        &OwnIdentity::default(),
        chat,
        "A",
        &text_msg("a"),
        100,
    )
    .unwrap();
    // Strip A's context id, as rows stored before context groups existed.
    let mut a = db.find_message_by_external_id("c", "A").unwrap().unwrap();
    a.context_id = None;
    // upsert keeps an existing context_id (COALESCE), so write a fresh row.
    a.external_id = "A0".into();
    a.id = "wa_c_A0".into();
    a.timestamp = 150;
    db.upsert_message(&a).unwrap();
    sync::store_sent_message(
        &db,
        "c",
        &OwnIdentity::default(),
        chat,
        "B",
        &text_msg("b"),
        200,
    )
    .unwrap();
    let b = db.find_message_by_external_id("c", "B").unwrap().unwrap();
    assert_eq!(
        b.context_id.as_deref(),
        Some(format!("wa_c-group-{chat}-150").as_str())
    );
}

fn fake_upload() -> wa_rs::upload::UploadResponse {
    wa_rs::upload::UploadResponse {
        url: "https://mmg/x".into(),
        direct_path: "/v/x".into(),
        media_key: vec![1],
        file_enc_sha256: vec![2],
        file_sha256: vec![3],
        file_length: 4,
    }
}

#[test]
fn media_message_document_keeps_its_file_name_and_caption_goes_on_images() {
    let doc = media::media_message(
        media::prepare_media("report.pdf", vec![0]),
        fake_upload(),
        None,
        "report.pdf",
        None,
    );
    let d = doc.document_message.expect("document");
    assert_eq!(d.file_name.as_deref(), Some("report.pdf"));
    assert_eq!(d.mimetype.as_deref(), Some("application/pdf"));

    let prepared = media::PreparedMedia {
        media_type: WaMediaType::Image,
        data: Vec::new(),
        mime: "image/png".into(),
        width: Some(1),
        height: Some(1),
        thumbnail: None,
    };
    let img = media::media_message(
        prepared,
        fake_upload(),
        Some("cap"),
        "a.png",
        quoting("Q").map(|b| *b),
    )
    .image_message
    .expect("image");
    assert_eq!(img.caption.as_deref(), Some("cap"));
    assert_eq!(img.context_info.unwrap().stanza_id.as_deref(), Some("Q"));
}

// -- hooks: backfill and own sends are not events (CORE-04 / WA-03) --

#[derive(Default)]
struct CountingExecutor(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl void_core::hooks::HookExecutor for CountingExecutor {
    async fn execute(
        &self,
        _hook: &void_core::hooks::Hook,
        prompt: &str,
        _run_id: &str,
        _cancel: &tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<void_core::hooks::HookExecResult> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(void_core::hooks::HookExecResult {
            input_prompt: prompt.into(),
            raw_output: String::new(),
            result_summary: "ok".into(),
            status: void_core::hooks::RunStatus::Success,
            error: None,
        })
    }
}

/// A database whose `new_message` hook (any connector, any age) counts runs.
fn db_with_counting_hook() -> (Arc<void_core::db::Database>, Arc<CountingExecutor>) {
    let db = Arc::new(void_core::db::Database::open_in_memory().unwrap());
    let exec = Arc::new(CountingExecutor::default());
    let mut hook = void_core::hooks::Hook::new(
        "count",
        void_core::hooks::Trigger::new_message(None),
        "{message_id}",
    );
    hook.max_message_age_secs = 0;
    let runner = void_core::hooks::HookRunner::new(vec![hook])
        .with_executor(Arc::clone(&exec) as Arc<dyn void_core::hooks::HookExecutor>);
    db.set_hook_runner(Arc::new(runner));
    (db, exec)
}

async fn hook_runs_after_settling(exec: &CountingExecutor) -> usize {
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    exec.0.load(std::sync::atomic::Ordering::SeqCst)
}

#[tokio::test]
async fn history_and_own_sends_fire_no_hook_but_a_live_message_does() {
    let (db, exec) = db_with_counting_hook();
    let now = chrono::Utc::now().timestamp();
    let chat = "33622222222@s.whatsapp.net";

    let conv = wa_rs_proto::whatsapp::Conversation {
        id: chat.into(),
        messages: vec![wa_rs_proto::whatsapp::HistorySyncMsg {
            message: Some(wa_rs_proto::whatsapp::WebMessageInfo {
                key: wa_rs_proto::whatsapp::MessageKey {
                    id: Some("HIST".into()),
                    from_me: Some(false),
                    ..Default::default()
                },
                message: Some(text_msg("old news")),
                message_timestamp: Some(now as u64),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    sync::store_conversation(&db, "c", &OwnIdentity::default(), &conv).unwrap();
    sync::store_sent_message(
        &db,
        "c",
        &OwnIdentity::default(),
        chat,
        "SENT",
        &text_msg("mine"),
        now,
    )
    .unwrap();
    assert_eq!(hook_runs_after_settling(&exec).await, 0);

    // Control: a live inbound message is an event.
    let info = live_info("LIVE", chat, chat, false, "Alice");
    sync::handle_message(&db, "c", &text_msg("news"), &info, &OwnIdentity::default()).unwrap();
    assert_eq!(hook_runs_after_settling(&exec).await, 1);
}

// -- merging conversations duplicated before PN/LID pairs were known (WA-06) --

fn seed_dm(db: &void_core::db::Database, jid: &str, name: &str, unread: i64, msg: &str, ts: i64) {
    seed_conversation(db, jid, name, unread);
    let mut info = live_info(msg, jid, jid, false, "");
    info.timestamp = chrono::DateTime::from_timestamp(ts, 0).unwrap();
    sync::handle_message(db, "c", &text_msg(msg), &info, &OwnIdentity::default()).unwrap();
}

#[test]
fn learning_a_pair_merges_the_two_existing_conversations() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    seed_dm(&db, PN, PN, 1, "TO_PN", 100);
    seed_dm(&db, LID, "Alice", 2, "FROM_LID", 200);

    // WhatsApp now reports the pair: the LID conversation folds into the PN one.
    let mut info = live_info("NEW", LID, LID, false, "Alice");
    info.source.sender_alt = Some(parse_jid(PN).unwrap());
    sync::handle_message(&db, "c", &text_msg("again"), &info, &OwnIdentity::default()).unwrap();

    assert!(db
        .get_conversation(&format!("wa_c_{LID}"))
        .unwrap()
        .is_none());
    let conv = db.get_conversation(&format!("wa_c_{PN}")).unwrap().unwrap();
    assert_eq!(conv.name.as_deref(), Some("Alice"));
    assert_eq!(conv.unread_count, 3);
    for id in ["TO_PN", "FROM_LID", "NEW"] {
        let msg = db.find_message_by_external_id("c", id).unwrap().unwrap();
        assert_eq!(msg.conversation_id, format!("wa_c_{PN}"), "{id}");
    }
}

#[test]
fn startup_sweep_merges_recorded_pairs_once() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    // The pair was recorded before both conversations existed.
    jid_alias::remember(&db, "c", PN, LID);
    seed_dm(&db, PN, PN, 0, "A", 100);
    seed_dm(&db, LID, LID, 0, "B", 200);

    assert_eq!(jid_alias::merge_known_duplicates(&db, "c"), 1);
    assert!(db
        .get_conversation(&format!("wa_c_{LID}"))
        .unwrap()
        .is_none());
    let b = db.find_message_by_external_id("c", "B").unwrap().unwrap();
    assert_eq!(b.conversation_id, format!("wa_c_{PN}"));

    // Recorded in sync_state: a second run does nothing.
    seed_dm(&db, LID, LID, 0, "C", 300);
    assert_eq!(jid_alias::merge_known_duplicates(&db, "c"), 0);
    // And a single remaining conversation is left alone by a direct merge.
    assert!(!jid_alias::merge_pair(
        &db,
        "c",
        "33699999999@s.whatsapp.net",
        LID
    ));
}

// -- streaming downloads to a file (WA-19) --

#[cfg(unix)]
#[test]
fn download_part_file_is_owner_only_and_next_to_the_output() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile_dir("void-wa-part");
    let out = dir.join("photo.jpg");
    let (part, _file) = media::create_part_file(&out).unwrap();
    assert_eq!(part, dir.join("photo.jpg.void-part"));
    let mode = std::fs::metadata(&part).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn daemon_refuses_a_relative_download_path() {
    let connector = WhatsAppConnector::new("c", "/nonexistent/whatsapp-c.db");
    let err = connector
        .dispatch_rpc(crate::rpc::RpcMethod::DownloadMediaToFile {
            params: crate::rpc::RpcDownloadParams {
                direct_path: "/v".into(),
                media_key: String::new(),
                file_sha256: String::new(),
                file_enc_sha256: String::new(),
                file_length: 0,
                media_type: "image".into(),
            },
            path: "void.db".into(),
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("relative"), "{err}");
}

// -- group messages carrying the sender's key --

#[test]
fn content_next_to_a_sender_key_is_stored() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    let identity = OwnIdentity::default();
    let chat = "120363@g.us";
    let bob = "33611111111@s.whatsapp.net";
    let with_key = |msg: WaMessage| WaMessage {
        sender_key_distribution_message: Some(Default::default()),
        ..msg
    };
    let with_fast_key = |msg: WaMessage| WaMessage {
        fast_ratchet_key_sender_key_distribution_message: Some(Default::default()),
        ..msg
    };
    let live = |id: &str, msg: &WaMessage| {
        let info = live_info(id, chat, bob, false, "Bob");
        sync::handle_message(&db, "c", msg, &info, &identity).unwrap();
    };
    live("M1", &with_key(text_msg("resent")));
    live("M2", &with_fast_key(text_msg("resent too")));
    live("R1", &with_key(reaction_msg("M1", "👍")));
    live("KEY", &with_key(WaMessage::default()));

    let body = |id: &str| {
        db.find_message_by_external_id("c", id)
            .unwrap()
            .and_then(|m| m.body)
    };
    assert_eq!(body("M1").as_deref(), Some("resent"));
    assert_eq!(body("M2").as_deref(), Some("resent too"));
    assert_eq!(reactions_of(&db, "M1")[0]["emoji"], "👍");
    assert_eq!(body("KEY"), None);

    let history = history_chat(
        chat,
        vec![history_msg("H1", bob, with_key(text_msg("old")))],
    );
    sync::store_conversation(&db, "c", &identity, &history).unwrap();
    assert_eq!(body("H1").as_deref(), Some("old"));
}

fn history_msg(
    id: &str,
    participant: &str,
    message: WaMessage,
) -> wa_rs_proto::whatsapp::WebMessageInfo {
    wa_rs_proto::whatsapp::WebMessageInfo {
        key: wa_rs_proto::whatsapp::MessageKey {
            id: Some(id.into()),
            from_me: Some(false),
            participant: Some(participant.into()),
            ..Default::default()
        },
        message: Some(message),
        message_timestamp: Some(1_700_000_000),
        ..Default::default()
    }
}

fn history_chat(
    jid: &str,
    messages: Vec<wa_rs_proto::whatsapp::WebMessageInfo>,
) -> wa_rs_proto::whatsapp::Conversation {
    wa_rs_proto::whatsapp::Conversation {
        id: jid.into(),
        messages: messages
            .into_iter()
            .map(|message| wa_rs_proto::whatsapp::HistorySyncMsg {
                message: Some(message),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

// -- edits and "delete for everyone" --

const BOB: &str = "33611111111@s.whatsapp.net";
const CAROL: &str = "33633333333@s.whatsapp.net";
const GROUP: &str = "120363@g.us";

fn protocol_msg(
    target: &str,
    kind: wa_rs_proto::whatsapp::message::protocol_message::Type,
    edited: Option<WaMessage>,
) -> WaMessage {
    WaMessage {
        protocol_message: Some(Box::new(wa_rs_proto::whatsapp::message::ProtocolMessage {
            key: Some(wa_rs_proto::whatsapp::MessageKey {
                id: Some(target.into()),
                ..Default::default()
            }),
            r#type: Some(kind as i32),
            edited_message: edited.map(Box::new),
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn revoke_msg(target: &str) -> WaMessage {
    use wa_rs_proto::whatsapp::message::protocol_message::Type;
    protocol_msg(target, Type::Revoke, None)
}

/// An edit, in the wrapper WhatsApp puts around it.
fn edit_msg(target: &str, content: WaMessage) -> WaMessage {
    use wa_rs_proto::whatsapp::message::protocol_message::Type;
    WaMessage {
        edited_message: Some(Box::new(
            wa_rs_proto::whatsapp::message::FutureProofMessage {
                message: Some(Box::new(protocol_msg(
                    target,
                    Type::MessageEdit,
                    Some(content),
                ))),
            },
        )),
        ..Default::default()
    }
}

/// Handle a live message of connection `c` sent by `sender` (me: `ME`).
fn live(db: &void_core::db::Database, id: &str, chat: &str, sender: &str, msg: &WaMessage) {
    let identity = own_identity();
    let me = identity.is_own_address(sender);
    let info = live_info(id, chat, sender, me, "x");
    sync::handle_message(db, "c", msg, &info, &identity).unwrap();
}

fn stored(db: &void_core::db::Database, id: &str) -> Option<void_core::models::Message> {
    db.find_message_by_external_id("c", id).unwrap()
}

const ME: &str = "33600000000@s.whatsapp.net";

#[test]
fn a_message_deleted_by_its_author_is_deleted() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    for (id, chat, author) in [
        ("DM", BOB, BOB),
        ("MINE", BOB, ME),
        ("GROUP", GROUP, BOB),
        ("MINE-G", GROUP, ME),
    ] {
        live(&db, id, chat, author, &text_msg("oops"));
        assert!(stored(&db, id).is_some());
        live(&db, "DEL", chat, author, &revoke_msg(id));
        assert!(stored(&db, id).is_none(), "{id}");
        assert!(stored(&db, "DEL").is_none());
    }
    // A message that is not stored: nothing to do.
    live(&db, "DEL", BOB, BOB, &revoke_msg("UNKNOWN"));
}

#[test]
fn a_message_is_kept_when_someone_else_deletes_it() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    live(&db, "G", GROUP, BOB, &text_msg("bob"));
    live(&db, "MINE", BOB, ME, &text_msg("mine"));
    live(&db, "THEIRS", BOB, BOB, &text_msg("theirs"));

    // Another member of the group, not known to be an admin.
    live(&db, "D", GROUP, CAROL, &revoke_msg("G"));
    // The other person of a direct chat, and me for theirs.
    live(&db, "D", BOB, BOB, &revoke_msg("MINE"));
    live(&db, "D", BOB, ME, &revoke_msg("THEIRS"));
    // The author, but from another chat.
    live(&db, "D", BOB, BOB, &revoke_msg("G"));
    for id in ["G", "MINE", "THEIRS"] {
        assert!(stored(&db, id).is_some(), "{id}");
    }

    let info = live_info("D", GROUP, CAROL, false, "Carol");
    let revoke = |by_admin| {
        revision::apply(&db, "c", &revoke_msg("G"), &info, &own_identity(), by_admin).unwrap()
    };
    assert_eq!(revoke(false), revision::Outcome::NeedsAdmin);
    assert_eq!(revoke(true), revision::Outcome::Applied);
    assert!(stored(&db, "G").is_none());

    // My phone only lets me do it as an admin.
    live(&db, "G2", GROUP, BOB, &text_msg("bob"));
    live(&db, "D", GROUP, ME, &revoke_msg("G2"));
    assert!(stored(&db, "G2").is_none());
}

#[tokio::test]
async fn an_edit_updates_the_stored_message_and_nothing_else() {
    let (db, exec) = db_with_counting_hook();
    live(&db, "M", GROUP, BOB, &text_msg("helo"));
    live(&db, "R", GROUP, CAROL, &reaction_msg("M", "👍"));
    let before = stored(&db, "M").unwrap();
    db.mark_message_archived(&before.id).unwrap();

    live(&db, "E1", GROUP, BOB, &edit_msg("M", text_msg("hello")));
    let after = stored(&db, "M").unwrap();
    assert_eq!(after.body.as_deref(), Some("hello"));
    assert!(after.is_archived);
    assert_eq!(after.timestamp, before.timestamp);
    assert!(after.metadata.unwrap()["edited_at"].is_i64());
    assert_eq!(reactions_of(&db, "M")[0]["emoji"], "👍");

    // Not by the author, from another chat, of a message that is not stored.
    live(&db, "E2", GROUP, CAROL, &edit_msg("M", text_msg("forged")));
    live(&db, "E3", BOB, BOB, &edit_msg("M", text_msg("forged")));
    live(&db, "E4", GROUP, BOB, &edit_msg("GONE", text_msg("new")));
    assert_eq!(stored(&db, "M").unwrap().body.as_deref(), Some("hello"));
    for id in ["E1", "E2", "E3", "E4", "GONE"] {
        assert!(stored(&db, id).is_none(), "{id}");
    }
    assert_eq!(hook_runs_after_settling(&exec).await, 1, "only for M");
}

/// The edited caption of a photo may come without the photo's keys.
#[test]
fn an_edited_caption_keeps_the_download_metadata() {
    let photo = |caption: &str, media_key| WaMessage {
        image_message: Some(Box::new(wa_rs_proto::whatsapp::message::ImageMessage {
            caption: Some(caption.into()),
            media_key,
            ..Default::default()
        })),
        ..Default::default()
    };
    let db = void_core::db::Database::open_in_memory().unwrap();
    live(&db, "P", BOB, BOB, &photo("sunst", Some(vec![1])));
    live(&db, "E", BOB, BOB, &edit_msg("P", photo("sunset", None)));
    let message = stored(&db, "P").unwrap();
    assert_eq!(message.body.as_deref(), Some("sunset"));
    assert_eq!(message.media_type.as_deref(), Some("image"));
    assert!(message.metadata.unwrap()["media_key"].is_string());
}

// -- history chunks and what is already stored --

#[test]
fn a_history_chunk_does_not_reset_a_live_conversation() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    seed_conversation(&db, BOB, "Bob", 4);
    live(&db, "NEW", BOB, BOB, &text_msg("now"));
    let before = db
        .get_conversation(&format!("wa_c_{BOB}"))
        .unwrap()
        .unwrap();
    assert!(before.last_message_at > Some(1_700_000_000));
    let after = |chunk: &wa_rs_proto::whatsapp::Conversation| {
        sync::store_conversation(&db, "c", &own_identity(), chunk).unwrap();
        db.get_conversation(&format!("wa_c_{BOB}"))
            .unwrap()
            .unwrap()
    };

    let mut chunk = history_chat(BOB, vec![history_msg("OLD", BOB, text_msg("then"))]);
    let merged = after(&chunk);
    assert_eq!(merged.name, before.name);
    assert_eq!(merged.last_message_at, before.last_message_at);
    assert_eq!(merged.unread_count, 4);

    // What the chunk does say is taken.
    chunk.name = Some("Robert".into());
    chunk.unread_count = Some(0);
    let merged = after(&chunk);
    assert_eq!(merged.name.as_deref(), Some("Robert"));
    assert_eq!(merged.unread_count, 0);
}

#[test]
fn reactions_listed_in_the_history_are_imported() {
    let reaction =
        |participant: Option<&str>, from_me: bool, emoji: &str| wa_rs_proto::whatsapp::Reaction {
            key: Some(wa_rs_proto::whatsapp::MessageKey {
                from_me: Some(from_me),
                participant: participant.map(Into::into),
                ..Default::default()
            }),
            text: Some(emoji.into()),
            ..Default::default()
        };
    let db = void_core::db::Database::open_in_memory().unwrap();
    let import = |chat: &str, id: &str, reactions: Vec<wa_rs_proto::whatsapp::Reaction>| {
        let mut message = history_msg(id, BOB, text_msg("hi"));
        message.reactions = reactions;
        let chat = history_chat(chat, vec![message]);
        sync::store_conversation(&db, "c", &own_identity(), &chat).unwrap();
        let stored = reactions_of(&db, id);
        stored
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                let by = r["sender"].as_str().unwrap().to_string();
                let emoji = r["emoji"].as_str().unwrap().to_string();
                (by, emoji, r["is_from_me"].as_bool().unwrap())
            })
            .collect::<Vec<_>>()
    };
    let own = own_identity().own_sender("c");
    let group = || {
        vec![
            reaction(Some(CAROL), false, "👍"),
            reaction(None, true, "😂"),
            reaction(Some(BOB), false, ""),
            reaction(None, false, "❓"),
        ]
    };
    let imported = [
        (CAROL.to_string(), "👍".to_string(), false),
        (own, "😂".to_string(), true),
    ];
    assert_eq!(import(GROUP, "G", group()), imported);
    assert_eq!(import(GROUP, "G", group()), imported, "once");
    assert_eq!(
        import(BOB, "D", vec![reaction(None, false, "👍")]),
        [(BOB.to_string(), "👍".to_string(), false)]
    );

    // Carol takes hers back; an older chunk does not bring it back.
    live(&db, "R", GROUP, CAROL, &reaction_msg("G", ""));
    assert_eq!(import(GROUP, "G", group()), imported[1..]);
}

// -- text that goes with a file --

#[test]
fn a_document_carries_its_caption() {
    let document = |caption| {
        media::media_message(
            media::prepare_media("report.pdf", vec![0]),
            fake_upload(),
            caption,
            "report.pdf",
            quoting("Q").map(|b| *b),
        )
    };
    let msg = document(Some("the Q3 report"));
    assert!(msg.document_message.is_none());
    let inner = msg.document_with_caption_message.as_ref().unwrap();
    let doc = inner.message.as_ref().unwrap().document_message.as_ref();
    assert_eq!(doc.unwrap().caption.as_deref(), Some("the Q3 report"));
    // What is stored for the send.
    assert_eq!(
        extract::extract_text(&msg).as_deref(),
        Some("the Q3 report")
    );
    assert_eq!(extract::extract_quoted_id(&msg).as_deref(), Some("Q"));
    assert_eq!(
        extract::extract_media_metadata(&msg).unwrap()["file_name"],
        "report.pdf"
    );
    assert!(document(Some(" ")).document_message.is_some());
}

#[test]
fn only_the_text_of_an_audio_file_is_sent_apart() {
    let after = |file: &str, caption| media::text_after_file(file.as_ref(), caption);
    assert_eq!(
        after("/tmp/memo.mp3", Some("listen")).as_deref(),
        Some("listen")
    );
    assert_eq!(after("/tmp/memo.mp3", Some(" ")), None);
    assert_eq!(after("/tmp/memo.mp3", None), None);
    // These carry their caption.
    for file in ["a.pdf", "a.jpg", "a.mp4", "a.wav"] {
        assert_eq!(after(file, Some("look")), None, "{file}");
    }
}

// -- quoted replies --

#[test]
fn a_quote_names_the_author_and_the_text() {
    let db = void_core::db::Database::open_in_memory().unwrap();
    live(&db, "DM", BOB, BOB, &text_msg("lunch?"));
    live(&db, "DM-ME", BOB, ME, &text_msg("sure"));
    live(&db, "G", GROUP, CAROL, &text_msg("hello all"));
    live(&db, "G-ME", GROUP, ME, &text_msg("hi"));

    let my_lid = own_identity().lid_jid.unwrap();
    let quote = |id: &str, chat: &str| {
        let to = parse_jid(chat).unwrap();
        let ctx = quote::quote_context(Some(&db), "c", &own_identity(), chat, &to, id.to_string());
        assert_eq!(ctx.stanza_id.as_deref(), Some(id));
        let text = ctx.quoted_message.and_then(|m| m.conversation);
        (ctx.participant, text)
    };
    let known = |author: &str, text: &str| (Some(author.to_string()), Some(text.to_string()));
    assert_eq!(quote("DM", BOB), known(BOB, "lunch?"));
    assert_eq!(quote("DM-ME", BOB), known(ME, "sure"));
    assert_eq!(quote("G", GROUP), known(CAROL, "hello all"));
    assert_eq!(quote("G-ME", GROUP), known(&my_lid, "hi"));

    // Not stored, or in another chat: its text must not leak into this one.
    assert_eq!(quote("UNKNOWN", BOB), (None, None));
    assert_eq!(quote("G", BOB), (None, None));
}

/// A run that ends on its own must stop its periodic tasks: the supervisor's
/// token is not cancelled, and the next run starts new ones.
#[tokio::test]
async fn the_refreshers_of_a_run_stop_with_it() {
    let db = Arc::new(void_core::db::Database::open_in_memory().unwrap());
    let connector = WhatsAppConnector::new("c", "/nonexistent/whatsapp-c.db");
    let supervisor = tokio_util::sync::CancellationToken::new();
    // Each task holds the connector's client slot.
    let holders = || Arc::strong_count(&connector.client);

    let run = connector.spawn_refreshers(db, &supervisor);
    assert_eq!(holders(), 3);
    drop(run);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while holders() > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both tasks stop");
    assert!(!supervisor.is_cancelled());
}
