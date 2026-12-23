//! Media handling: type detection, upload, and download.

use anyhow::Context;
use wa_rs::client::Client;
use wa_rs::download::MediaType as WaMediaType;
use wa_rs_proto::whatsapp::message::{
    AudioMessage, DocumentMessage, FutureProofMessage, ImageMessage, VideoMessage,
};
use wa_rs_proto::whatsapp::{ContextInfo, Message as WaMessage};

use super::WhatsAppConnector;

/// Maps a file name to the wa_rs MediaType and the MIME announced for it.
///
/// See [`name_for_type`] for a file whose MIME type is given.
pub(crate) fn determine_media_type(filename: &str) -> (WaMediaType, &'static str) {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    match ext.as_str() {
        "jpg" | "jpeg" => (WaMediaType::Image, "image/jpeg"),
        // HEIC/HEIF: with the `heic` feature we transcode to JPEG before
        // upload and announce image/jpeg. Without it, announce the real MIME
        // so we never ship HEIC bytes labelled as JPEG (see #95).
        #[cfg(feature = "heic")]
        "heic" | "heif" => (WaMediaType::Image, "image/jpeg"),
        #[cfg(not(feature = "heic"))]
        "heic" => (WaMediaType::Image, "image/heic"),
        #[cfg(not(feature = "heic"))]
        "heif" => (WaMediaType::Image, "image/heif"),
        "png" => (WaMediaType::Image, "image/png"),
        "gif" => (WaMediaType::Image, "image/gif"),
        "webp" => (WaMediaType::Image, "image/webp"),
        // Each format announces its real MIME. WhatsApp plays MP4 video and
        // Ogg/Opus, MPEG and MP4 audio inline; other containers go out as
        // documents (with their honest MIME) so the recipient can still open
        // them instead of getting a player that fails.
        "mp4" | "m4v" => (WaMediaType::Video, "video/mp4"),
        "3gp" => (WaMediaType::Video, "video/3gpp"),
        "mov" => (WaMediaType::Document, "video/quicktime"),
        "avi" => (WaMediaType::Document, "video/x-msvideo"),
        "ogg" | "opus" => (WaMediaType::Audio, "audio/ogg; codecs=opus"),
        "mp3" => (WaMediaType::Audio, "audio/mpeg"),
        "m4a" | "aac" => (WaMediaType::Audio, "audio/mp4"),
        "wav" => (WaMediaType::Document, "audio/wav"),
        "pdf" => (WaMediaType::Document, "application/pdf"),
        _ => (WaMediaType::Document, "application/octet-stream"),
    }
}

/// The name that [`determine_media_type`] must go by: the file's own, or one
/// with the extension of the given MIME type. A type WhatsApp does not show
/// inline gives a name without extension, so a document.
pub(crate) fn name_for_type<'a>(
    filename: &'a str,
    mime_type: Option<&str>,
) -> std::borrow::Cow<'a, str> {
    const EXTENSIONS: [&str; 12] = [
        "jpg", "png", "gif", "webp", "heic", "heif", "mp4", "3gp", "ogg", "mp3", "m4a", "pdf",
    ];
    let Some(mime) = mime_type else {
        return filename.into();
    };
    let mime = mime.split(';').next().unwrap_or_default().trim();
    let known = EXTENSIONS.iter().find(|ext| {
        let own = determine_media_type(&format!("f.{ext}")).1;
        own.split(';').next() == Some(mime) || format!("image/{ext}") == mime
    });
    match known {
        Some(ext) => format!("file.{ext}").into(),
        None => "file".into(),
    }
}

/// An image ready to be uploaded: decoded, possibly transcoded, measured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedImage {
    /// Bytes to upload. Same as the input unless the source was transcoded.
    pub bytes: Vec<u8>,
    /// MIME string that honestly describes `bytes`.
    pub mime: String,
    pub width: u32,
    pub height: u32,
    /// Small JPEG preview shown before the full image is downloaded.
    pub thumbnail: Option<Vec<u8>>,
}

/// Decodes an image, optionally transcoding HEIC/HEIF to JPEG, and measures it.
///
/// Pure: no network, no client, no filesystem. `declared_mime` is what
/// `determine_media_type` announced for these bytes (or an extension-aware
/// override such as `image/heic`).
///
/// HEIC/HEIF cannot be rendered by WhatsApp clients. With the `heic` feature
/// (system libheif, LGPL) those bytes are re-encoded as JPEG. Without it,
/// callers should not invoke this on HEIC — upload with an honest MIME
/// instead. Every other format is uploaded untouched: re-encoding a photo
/// the user picked would silently lose quality.
pub(crate) fn prepare_image(data: Vec<u8>, declared_mime: &str) -> anyhow::Result<PreparedImage> {
    register_heif_hooks();

    let source_is_heif = looks_like_heif(&data)
        || declared_mime.eq_ignore_ascii_case("image/heic")
        || declared_mime.eq_ignore_ascii_case("image/heif");

    #[cfg(not(feature = "heic"))]
    if source_is_heif {
        anyhow::bail!(
            "HEIC/HEIF send requires the `heic` Cargo feature \
             (links system libheif under LGPL-3.0-or-later). \
             Rebuild with `--features heic`, or convert the photo to JPEG/PNG first."
        );
    }

    // ImageReader (used by load_from_memory) consults the libheif hooks when
    // the `heic` feature is on. The free-function guess_format does not:
    // never use it to detect HEIC.
    let decoded = image::load_from_memory(&data).context("failed to decode image data")?;
    let (width, height) = (decoded.width(), decoded.height());

    // WhatsApp clients cannot decode HEIC, so transcode when the `heic`
    // feature is on. Announcing image/jpeg over HEIC bytes would be worse
    // than the Document fallback it replaces.
    #[cfg(feature = "heic")]
    let (bytes, mime) = if source_is_heif {
        (
            encode_jpeg(&decoded, JPEG_QUALITY)?,
            "image/jpeg".to_string(),
        )
    } else {
        (data, declared_mime.to_string())
    };
    #[cfg(not(feature = "heic"))]
    let (bytes, mime) = (data, declared_mime.to_string());

    let thumbnail = build_thumbnail(&decoded);

    Ok(PreparedImage {
        bytes,
        mime,
        width,
        height,
        thumbnail,
    })
}

/// Quality used when we have to re-encode HEIC→JPEG. 85 is the usual knee.
#[cfg(feature = "heic")]
const JPEG_QUALITY: u8 = 85;

/// Longest edge of the inline preview, in pixels.
const THUMBNAIL_MAX_EDGE: u32 = 200;

/// Registers libheif's decoders into the `image` crate, exactly once.
///
/// The `image` crate does not decode HEIC on its own (image-rs/image#1375).
#[cfg(feature = "heic")]
fn register_heif_hooks() {
    static HOOKS: std::sync::Once = std::sync::Once::new();
    HOOKS.call_once(libheif_rs::integration::image::register_all_decoding_hooks);
}

#[cfg(not(feature = "heic"))]
fn register_heif_hooks() {}

/// ISO BMFF `ftyp` brands that mean "this is HEIF-family, not a plain JPEG".
///
/// iPhone camera output uses major brand `heic`. Structural brands `mif1` /
/// `mif2` also appear. We deliberately omit `avif`: that is a different codec
/// and must not be silently JPEG-transcoded.
fn looks_like_heif(data: &[u8]) -> bool {
    const BRANDS: &[&[u8; 4]] = &[
        b"heic", b"heix", b"heif", b"hevc", b"hevx", b"mif1", b"mif2",
    ];
    if data.len() < 12 || &data[4..8] != b"ftyp" {
        return false;
    }
    if BRANDS.iter().any(|b| &data[8..12] == *b) {
        return true;
    }
    // Compatible brands start at offset 16, four bytes each.
    let end = data.len().min(64);
    let mut off = 16;
    while off + 4 <= end {
        if BRANDS.iter().any(|b| &data[off..off + 4] == *b) {
            return true;
        }
        off += 4;
    }
    false
}

fn encode_jpeg(img: &image::DynamicImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let mut out = std::io::Cursor::new(Vec::new());
    // JPEG has no alpha channel; drop it rather than letting the encoder fail.
    image::DynamicImage::ImageRgb8(img.to_rgb8())
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
            &mut out, quality,
        ))
        .context("failed to encode JPEG")?;
    Ok(out.into_inner())
}

/// Small JPEG preview shown by receiving clients before the full download.
///
/// Returns None rather than failing the send: a missing preview is a cosmetic
/// loss, a failed send is not.
fn build_thumbnail(img: &image::DynamicImage) -> Option<Vec<u8>> {
    let thumb = img.thumbnail(THUMBNAIL_MAX_EDGE, THUMBNAIL_MAX_EDGE);
    match encode_jpeg(&thumb, 70) {
        Ok(bytes) => Some(bytes),
        Err(e) => {
            tracing::warn!("could not build image thumbnail: {e}");
            None
        }
    }
}

/// Ceiling of a single media upload or download.
pub const MAX_TRANSFER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Deadline for moving `bytes` to or from the media servers: 30 s plus one
/// second per 100 KB, capped. ureq's default agent has no timeout at all, so
/// without this a stalled connection hangs the send (and the CLI) forever.
pub(crate) fn transfer_timeout(bytes: u64) -> std::time::Duration {
    std::time::Duration::from_secs(30 + bytes / 100_000).min(MAX_TRANSFER_TIMEOUT)
}

/// Largest file WhatsApp accepts (documents; 2 GB). Checked before reading
/// the file: the whole file is held in memory for encryption and upload.
pub const MAX_UPLOAD_BYTES: u64 = 2_000_000_000;

/// What will be uploaded, and as what.
#[derive(Debug)]
pub(crate) struct PreparedMedia {
    pub media_type: WaMediaType,
    pub data: Vec<u8>,
    pub mime: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub thumbnail: Option<Vec<u8>>,
}

/// Decide how a file is sent. Pure, so testable without a client.
///
/// Images go through `prepare_image` so non-HEIC formats get dimensions and
/// a thumbnail. HEIC is only prepared when the `heic` feature is on (libheif
/// / LGPL); otherwise its bytes go out with an honest MIME. An image the
/// decoder cannot read (truncated, unusual encoding) is sent as a document
/// rather than failing the whole send.
pub(crate) fn prepare_media(filename: &str, data: Vec<u8>) -> PreparedMedia {
    let (media_type, default_mime) = determine_media_type(filename);
    if media_type != WaMediaType::Image {
        return PreparedMedia {
            media_type,
            data,
            mime: default_mime.to_string(),
            width: None,
            height: None,
            thumbnail: None,
        };
    }

    let prepare_mime = heic_aware_declared_mime(filename, default_mime);
    let source_is_heif = looks_like_heif(&data)
        || prepare_mime.eq_ignore_ascii_case("image/heic")
        || prepare_mime.eq_ignore_ascii_case("image/heif");
    if source_is_heif && !cfg!(feature = "heic") {
        return PreparedMedia {
            media_type,
            data,
            mime: prepare_mime.to_string(),
            width: None,
            height: None,
            thumbnail: None,
        };
    }
    // prepare_image consumes the bytes; keep a copy for the document fallback.
    match prepare_image(data.clone(), prepare_mime) {
        Ok(prepared) => PreparedMedia {
            media_type,
            data: prepared.bytes,
            mime: prepared.mime,
            width: Some(prepared.width),
            height: Some(prepared.height),
            thumbnail: prepared.thumbnail,
        },
        Err(e) => {
            tracing::warn!(filename, error = %e, "image cannot be decoded, sending it as a document");
            PreparedMedia {
                media_type: WaMediaType::Document,
                data,
                mime: prepare_mime.to_string(),
                width: None,
                height: None,
                thumbnail: None,
            }
        }
    }
}

/// Uploads a file to WhatsApp and builds the appropriate WaMessage.
pub(crate) async fn upload_and_build_media_message(
    client: &Client,
    path: &std::path::Path,
    mime_type: Option<&str>,
    caption: Option<&str>,
    context_info: Option<ContextInfo>,
) -> anyhow::Result<WaMessage> {
    let size = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("failed to read file {}", path.display()))?
        .len();
    if size > MAX_UPLOAD_BYTES {
        anyhow::bail!(
            "{} is {} MB, above WhatsApp's {} MB limit for a file",
            path.display(),
            size / 1_000_000,
            MAX_UPLOAD_BYTES / 1_000_000
        );
    }
    let data = tokio::fs::read(path)
        .await
        .with_context(|| format!("failed to read file {}", path.display()))?;
    let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let PreparedMedia {
        media_type,
        data,
        mut mime,
        width,
        height,
        thumbnail,
    } = prepare_media(&name_for_type(filename, mime_type), data);
    if let Some(given) = mime_type.filter(|_| media_type == WaMediaType::Document) {
        mime = given.to_string();
    }

    let limit = transfer_timeout(data.len() as u64);
    let upload = tokio::time::timeout(limit, client.upload(data, media_type))
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "WhatsApp media upload did not finish within {}s; the message was not sent",
                limit.as_secs()
            )
        })?
        .context("WhatsApp media upload failed")?;

    Ok(media_message(
        PreparedMedia {
            media_type,
            data: Vec::new(),
            mime,
            width,
            height,
            thumbnail,
        },
        upload,
        caption,
        filename,
        context_info,
    ))
}

/// The text to send after a file as a message of its own: WhatsApp has no
/// caption on an audio file. `None` when the file carries it itself.
pub(crate) fn text_after_file(path: &std::path::Path, caption: Option<&str>) -> Option<String> {
    let filename = path.file_name()?.to_str()?;
    let (media_type, _) = determine_media_type(filename);
    caption
        .filter(|c| media_type == WaMediaType::Audio && !c.trim().is_empty())
        .map(str::to_string)
}

/// The message announcing uploaded media. Pure: the upload already happened.
/// `prepared.data` is not used (the bytes are on the media server).
pub(crate) fn media_message(
    prepared: PreparedMedia,
    upload: wa_rs::upload::UploadResponse,
    caption: Option<&str>,
    filename: &str,
    context_info: Option<ContextInfo>,
) -> WaMessage {
    let PreparedMedia {
        media_type,
        mime,
        width,
        height,
        thumbnail,
        ..
    } = prepared;
    #[allow(clippy::wildcard_in_or_patterns)]
    match media_type {
        WaMediaType::Image => WaMessage {
            image_message: Some(Box::new(ImageMessage {
                url: Some(upload.url),
                direct_path: Some(upload.direct_path),
                media_key: Some(upload.media_key),
                file_sha256: Some(upload.file_sha256),
                file_enc_sha256: Some(upload.file_enc_sha256),
                file_length: Some(upload.file_length),
                mimetype: Some(mime),
                caption: caption.map(|c| c.to_string()),
                width,
                height,
                jpeg_thumbnail: thumbnail,
                context_info: context_info.map(Box::new),
                ..Default::default()
            })),
            ..Default::default()
        },
        WaMediaType::Video => WaMessage {
            video_message: Some(Box::new(VideoMessage {
                url: Some(upload.url),
                direct_path: Some(upload.direct_path),
                media_key: Some(upload.media_key),
                file_sha256: Some(upload.file_sha256),
                file_enc_sha256: Some(upload.file_enc_sha256),
                file_length: Some(upload.file_length),
                mimetype: Some(mime),
                caption: caption.map(|c| c.to_string()),
                context_info: context_info.map(Box::new),
                ..Default::default()
            })),
            ..Default::default()
        },
        WaMediaType::Audio => WaMessage {
            audio_message: Some(Box::new(AudioMessage {
                url: Some(upload.url),
                direct_path: Some(upload.direct_path),
                media_key: Some(upload.media_key),
                file_sha256: Some(upload.file_sha256),
                file_enc_sha256: Some(upload.file_enc_sha256),
                file_length: Some(upload.file_length),
                mimetype: Some(mime),
                context_info: context_info.map(Box::new),
                ..Default::default()
            })),
            ..Default::default()
        },
        _ => {
            let caption = caption.filter(|c| !c.trim().is_empty());
            let document = DocumentMessage {
                url: Some(upload.url),
                direct_path: Some(upload.direct_path),
                media_key: Some(upload.media_key),
                file_sha256: Some(upload.file_sha256),
                file_enc_sha256: Some(upload.file_enc_sha256),
                file_length: Some(upload.file_length),
                mimetype: Some(mime),
                file_name: Some(filename.to_string()),
                caption: caption.map(str::to_string),
                context_info: context_info.map(Box::new),
                ..Default::default()
            };
            let message = WaMessage {
                document_message: Some(Box::new(document)),
                ..Default::default()
            };
            if caption.is_none() {
                return message;
            }
            // WhatsApp puts a document that has a caption in this wrapper.
            WaMessage {
                document_with_caption_message: Some(Box::new(FutureProofMessage {
                    message: Some(Box::new(message)),
                })),
                ..Default::default()
            }
        }
    }
}

/// MIME passed to `prepare_image` for HEIC/HEIF detection.
///
/// `determine_media_type` announces `image/jpeg` for `.heic` because we
/// transcode before upload. That announcement alone cannot tell
/// `prepare_image` the *source* is HEIC, so the extension fills the gap
/// when the caller did not pass an explicit HEIC MIME.
fn heic_aware_declared_mime(filename: &str, default_mime: &'static str) -> &'static str {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "heic" => "image/heic",
        "heif" => "image/heif",
        _ => default_mime,
    }
}

pub(crate) async fn download_media_with_client(
    client: &Client,
    direct_path: &str,
    media_key_b64: &str,
    file_sha256_b64: &str,
    file_enc_sha256_b64: &str,
    file_length: u64,
    media_type_str: &str,
) -> Result<Vec<u8>, crate::error::WhatsAppError> {
    let (media_key, file_sha256, file_enc_sha256, media_type) = decode_download_params(
        media_key_b64,
        file_sha256_b64,
        file_enc_sha256_b64,
        media_type_str,
    )?;

    let limit = transfer_timeout(file_length);
    tokio::time::timeout(
        limit,
        client.download_from_params(
            direct_path,
            &media_key,
            &file_sha256,
            &file_enc_sha256,
            file_length,
            media_type,
        ),
    )
    .await
    .map_err(|_| {
        crate::error::WhatsAppError::Media(format!(
            "download did not finish within {}s",
            limit.as_secs()
        ))
    })?
    .map_err(|e| crate::error::WhatsAppError::Media(format!("download failed: {e}")))
}

impl WhatsAppConnector {
    /// Download encrypted media from WhatsApp using direct_path and keys.
    /// Opens a standalone connection when the sync daemon is not running.
    pub async fn download_media(
        &self,
        direct_path: &str,
        media_key_b64: &str,
        file_sha256_b64: &str,
        file_enc_sha256_b64: &str,
        file_length: u64,
        media_type_str: &str,
    ) -> Result<Vec<u8>, crate::error::WhatsAppError> {
        let connection = self
            .connect()
            .await
            .map_err(|e| crate::error::WhatsAppError::Connection(format!("{e:#}")))?;
        // Clone the client out of the mutex: the transfer can take minutes.
        let client = self.client.lock().await.clone().ok_or_else(|| {
            crate::error::WhatsAppError::Connection("WhatsApp not connected".into())
        })?;
        let data = download_media_with_client(
            &client,
            direct_path,
            media_key_b64,
            file_sha256_b64,
            file_enc_sha256_b64,
            file_length,
            media_type_str,
        )
        .await;
        connection.close().await;
        data
    }

    /// Download media straight into the absolute path `out` without holding
    /// it in memory, over a standalone connection (no daemon running).
    /// Returns the number of bytes written.
    pub async fn download_media_to_file(
        &self,
        params: &crate::rpc::RpcDownloadParams,
        out: &std::path::Path,
    ) -> Result<u64, crate::error::WhatsAppError> {
        let connection = self
            .connect()
            .await
            .map_err(|e| crate::error::WhatsAppError::Connection(format!("{e:#}")))?;
        let client = self.client.lock().await.clone().ok_or_else(|| {
            crate::error::WhatsAppError::Connection("WhatsApp not connected".into())
        })?;
        let written = download_params_to_path(&client, params, out).await;
        connection.close().await;
        written
    }
}

pub(crate) async fn download_params_to_path(
    client: &Client,
    params: &crate::rpc::RpcDownloadParams,
    out: &std::path::Path,
) -> Result<u64, crate::error::WhatsAppError> {
    download_media_to_path_with_client(
        client,
        &params.direct_path,
        &params.media_key,
        &params.file_sha256,
        &params.file_enc_sha256,
        params.file_length,
        &params.media_type,
        out,
    )
    .await
}

/// The part file a download is written to before being renamed over `out`:
/// created owner-only, next to `out` so the rename stays on one filesystem.
pub(crate) fn create_part_file(
    out: &std::path::Path,
) -> std::io::Result<(std::path::PathBuf, std::fs::File)> {
    let mut name = out
        .file_name()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "output path has no file name",
            )
        })?
        .to_os_string();
    name.push(".void-part");
    let part = out.with_file_name(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&part)?;
    Ok((part, file))
}

/// Download media straight into `out` (absolute), streaming instead of
/// holding the whole file in memory, and return its size. The bytes land in
/// a 0600 part file renamed over `out` once complete, so a failed download
/// never leaves a truncated `out`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_media_to_path_with_client(
    client: &Client,
    direct_path: &str,
    media_key_b64: &str,
    file_sha256_b64: &str,
    file_enc_sha256_b64: &str,
    file_length: u64,
    media_type_str: &str,
    out: &std::path::Path,
) -> Result<u64, crate::error::WhatsAppError> {
    use crate::error::WhatsAppError;
    let (media_key, file_sha256, file_enc_sha256, media_type) = decode_download_params(
        media_key_b64,
        file_sha256_b64,
        file_enc_sha256_b64,
        media_type_str,
    )?;
    let (part, file) = create_part_file(out)
        .map_err(|e| WhatsAppError::Media(format!("cannot create {}: {e}", out.display())))?;

    let limit = transfer_timeout(file_length);
    let result = tokio::time::timeout(
        limit,
        client.download_from_params_to_writer(
            direct_path,
            &media_key,
            &file_sha256,
            &file_enc_sha256,
            file_length,
            media_type,
            file,
        ),
    )
    .await;
    let finished = match result {
        Err(_) => Err(WhatsAppError::Media(format!(
            "download did not finish within {}s",
            limit.as_secs()
        ))),
        Ok(Err(e)) => Err(WhatsAppError::Media(format!("download failed: {e}"))),
        Ok(Ok(file)) => file
            .sync_all()
            .and_then(|()| file.metadata())
            .and_then(|meta| std::fs::rename(&part, out).map(|()| meta.len()))
            .map_err(|e| WhatsAppError::Media(format!("cannot write {}: {e}", out.display()))),
    };
    if finished.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    finished
}

type DecodedParams = (Vec<u8>, Vec<u8>, Vec<u8>, WaMediaType);

fn decode_download_params(
    media_key_b64: &str,
    file_sha256_b64: &str,
    file_enc_sha256_b64: &str,
    media_type_str: &str,
) -> Result<DecodedParams, crate::error::WhatsAppError> {
    use crate::error::WhatsAppError;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    let decode = |b64: &str| {
        STANDARD
            .decode(b64)
            .map_err(|e| WhatsAppError::Decode(e.to_string()))
    };
    let media_type = match media_type_str {
        "image" => WaMediaType::Image,
        "video" => WaMediaType::Video,
        "audio" => WaMediaType::Audio,
        "document" => WaMediaType::Document,
        "sticker" => WaMediaType::Sticker,
        other => {
            return Err(WhatsAppError::Media(format!(
                "unsupported media type: {other}"
            )))
        }
    };
    Ok((
        decode(media_key_b64)?,
        decode(file_sha256_b64)?,
        decode(file_enc_sha256_b64)?,
        media_type,
    ))
}
