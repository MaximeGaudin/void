//! `void download` for iMessage: read a message's files from the Messages
//! attachments folder.
//!
//! The paths come from the Messages database, whose content is chosen by
//! whoever sends messages: a path is resolved (`~`, `..`, symlinks) and
//! refused unless it ends inside that folder.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use void_core::models::Message;

use super::store::{self, Attachment, AttachmentKind};
use super::DownloadedFile;

/// Longest one HEIC conversion may take.
const CONVERT_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) async fn download(
    db_path: &Path,
    connection_id: &str,
    msg: &Message,
    index: Option<usize>,
    to_jpeg: bool,
) -> Result<Vec<DownloadedFile>> {
    let folder = attachments_folder(db_path);
    let mut out = Vec::new();
    for attachment in select(listed(db_path, connection_id, msg)?, index)? {
        let name = name_of(&attachment);
        out.push(match read(&folder, &attachment) {
            Ok(data) if to_jpeg && is_heic(&data) => {
                let name = Path::new(&name).with_extension("jpg");
                let jpeg = heic_to_jpeg(&data).await;
                (name.to_string_lossy().into_owned(), jpeg)
            }
            data => (name, data),
        });
    }
    Ok(out)
}

/// `Attachments`, next to the database.
fn attachments_folder(db_path: &Path) -> PathBuf {
    db_path.with_file_name("Attachments")
}

fn name_of(attachment: &Attachment) -> String {
    attachment
        .transfer_name
        .as_deref()
        .or(attachment.filename.as_deref())
        .unwrap_or("attachment")
        .to_string()
}

/// The attachments of `metadata.attachments`, in its order, as the Messages
/// database describes them now: a file may have been downloaded since the
/// message was synced.
///
/// Entries stored by older versions have no `guid`, but list every row of the
/// message in order, so their position identifies them.
fn listed(db_path: &Path, connection_id: &str, msg: &Message) -> Result<Vec<Attachment>> {
    let stored = msg
        .metadata
        .as_ref()
        .and_then(|m| m["attachments"].as_array())
        .filter(|list| !list.is_empty())
        .ok_or_else(|| anyhow!("Message has no attachments."))?;
    let conn = store::open_read_only(db_path)?;
    let (_, guid) = super::send::split_reply_id(connection_id, &msg.external_id);
    let current = match store::find_rowid(&conn, guid)? {
        Some(rowid) => store::fetch_attachments(&conn, rowid)?,
        None => Vec::new(),
    };
    let text = |entry: &serde_json::Value, key: &str| entry[key].as_str().map(str::to_string);
    Ok(stored
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            match entry["guid"].as_str() {
                Some(guid) => current.iter().find(|a| a.guid.as_deref() == Some(guid)),
                None => current
                    .get(i)
                    .filter(|a| a.transfer_name.as_deref() == entry["transfer_name"].as_str()),
            }
            .cloned()
            // Deleted in Messages: no path, so reading it says so.
            .unwrap_or_else(|| Attachment {
                guid: None,
                kind: AttachmentKind::File,
                filename: None,
                mime_type: text(entry, "mime_type"),
                transfer_name: text(entry, "transfer_name"),
                total_bytes: 0,
            })
        })
        .collect())
}

/// The attachment at `index`; without one, the only file the sender attached,
/// else the whole list.
fn select(mut list: Vec<Attachment>, index: Option<usize>) -> Result<Vec<Attachment>> {
    if let Some(i) = index {
        if i >= list.len() {
            bail!("No attachment at index {i} (message has {}).", list.len());
        }
        return Ok(vec![list.swap_remove(i)]);
    }
    let is_file = |a: &Attachment| a.kind == AttachmentKind::File;
    match list.iter().filter(|a| is_file(a)).count() {
        0 => bail!("Message has no attachments."),
        1 => list.retain(is_file),
        _ => {}
    }
    Ok(list)
}

/// Content of `attachment`, only from inside `folder`.
fn read(folder: &Path, attachment: &Attachment) -> Result<Vec<u8>> {
    if attachment.kind != AttachmentKind::File {
        bail!("this is a sticker or a link preview, not an attachment");
    }
    let name = name_of(attachment);
    let missing = || {
        anyhow!(
            "{name} is not on this Mac: it is only in iCloud, or was deleted. \
             Open the conversation in the Messages app and download it, then try again"
        )
    };
    let path = attachment.filename.as_deref().ok_or_else(missing)?;
    let path = match resolve(folder, path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(missing()),
        other => other.with_context(|| format!("cannot read {name}"))?,
    };
    if path.is_dir() {
        bail!("{name} is a folder (a document package), which cannot be downloaded as one file");
    }
    if !path.is_file() {
        bail!("{name} is not a regular file");
    }
    let data = std::fs::read(&path).with_context(|| format!("cannot read {name}"))?;
    if data.is_empty() && attachment.total_bytes > 0 {
        return Err(missing());
    }
    Ok(data)
}

/// Real location of `path`, refused when it is not inside `folder`.
fn resolve(folder: &Path, path: &str) -> std::io::Result<PathBuf> {
    let folder = folder.canonicalize()?;
    let real = void_core::config::expand_tilde(path).canonicalize()?;
    if real.starts_with(&folder) {
        Ok(real)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "its path is outside the Messages attachments folder",
        ))
    }
}

/// Whether `data` is a HEIF container holding HEVC pictures (HEIC), by its
/// `ftyp` brand: a name or a declared type proves nothing.
fn is_heic(data: &[u8]) -> bool {
    data.get(4..8) == Some(b"ftyp")
        && data.get(8..12).is_some_and(|brand| {
            [
                b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"mif1", b"msf1",
            ]
            .iter()
            .any(|b| brand == b.as_slice())
        })
}

/// Convert with `sips`, which ships with macOS: no codec to link.
async fn heic_to_jpeg(heic: &[u8]) -> Result<Vec<u8>> {
    let dir = tempfile::tempdir().context("creating a temporary directory")?;
    let (input, output) = (dir.path().join("in.heic"), dir.path().join("out.jpg"));
    std::fs::write(&input, heic).context("writing the picture to convert")?;
    let sips = tokio::process::Command::new("/usr/bin/sips")
        .args(["-s", "format", "jpeg"])
        .arg(&input)
        .arg("--out")
        .arg(&output)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let result = tokio::time::timeout(CONVERT_TIMEOUT, sips)
        .await
        .map_err(|_| anyhow!("converting to JPEG took more than {CONVERT_TIMEOUT:?}"))?
        .context("running sips")?;
    // sips reports some failures with exit code 0: trust the file.
    std::fs::read(&output).map_err(|_| {
        anyhow!(
            "cannot convert to JPEG: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )
    })
}
