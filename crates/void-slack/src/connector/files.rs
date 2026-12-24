//! Slack file metadata and local download helpers.

use void_core::db::Database;

use crate::api::SlackFile;
use crate::connector::SlackConnector;

/// Build the `metadata.files[]` entry stored on messages.
pub(crate) fn file_metadata_entry(f: &SlackFile) -> serde_json::Value {
    serde_json::json!({
        "id": f.id,
        "name": f.name,
        "title": f.title,
        "mimetype": f.mimetype,
        "filetype": f.filetype,
        "size": f.size,
        "url_private": f.url_private,
        "url_private_download": f.url_private_download,
        "permalink": f.permalink,
        "is_external": f.is_external,
        "external_type": f.external_type,
    })
}

/// Whether the file is a web page, by what Slack says of it. The source of a
/// page shared as a snippet has the type `text/plain`.
pub(crate) fn is_html(file: &serde_json::Value) -> bool {
    let text = |key: &str| file[key].as_str().unwrap_or("").to_ascii_lowercase();
    let mime = text("mimetype");
    mime.starts_with("text/html")
        || mime.starts_with("application/xhtml")
        || text("filetype") == "html"
        || has_html_name(std::path::Path::new(&text("name")))
}

fn has_html_name(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "html" | "htm" | "xhtml"))
}

/// Whether a cached file is a web page although its name says otherwise.
fn is_misnamed_page(path: &std::path::Path) -> bool {
    use std::io::Read;
    let mut start = Vec::new();
    let read = std::fs::File::open(path).and_then(|f| f.take(256).read_to_end(&mut start));
    if has_html_name(path) || read.is_err() {
        return false;
    }
    let start = String::from_utf8_lossy(&start).to_ascii_lowercase();
    let start = start.trim_start();
    start.starts_with("<!doctype html") || start.starts_with("<html")
}

/// `sync_state` key set once [`SlackConnector::drop_saved_sign_in_pages`] ran.
const PAGES_DROPPED_KEY: &str = "sign_in_pages_dropped";

impl SlackConnector {
    /// Once per connection: earlier versions saved Slack's sign-in page as the
    /// file when the app could not read files. Forget those, so that they are
    /// downloaded.
    pub(crate) fn drop_saved_sign_in_pages(&self, db: &Database) -> anyhow::Result<usize> {
        let id = &self.connection_id;
        if db.get_sync_state(id, PAGES_DROPPED_KEY)?.is_some() {
            return Ok(0);
        }
        let mut pages: std::collections::HashSet<std::path::PathBuf> =
            std::fs::read_dir(self.files_dir())
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| is_misnamed_page(path))
                .collect();
        if !pages.is_empty() {
            // A page someone shared has the size Slack gives.
            let is_shared = |file: &serde_json::Value, path: &std::path::Path| {
                let len = std::fs::metadata(path).ok().map(|m| m.len());
                is_html(file) || (len.is_some() && file["size"].as_u64() == len)
            };
            let mut shared = Vec::new();
            for conv in db.list_conversations(Some(id), Some("slack"), i64::MAX, true)? {
                for msg in db.list_messages(&conv.id, i64::MAX, None, None)? {
                    let files = msg.metadata.as_ref().and_then(|m| m["files"].as_array());
                    let mut any_page = false;
                    for file in files.into_iter().flatten() {
                        let path = file["local_path"].as_str().map(std::path::Path::new);
                        let Some(path) = path.filter(|p| pages.contains(*p)) else {
                            continue;
                        };
                        if is_shared(file, path) {
                            shared.push(path.to_path_buf());
                        } else {
                            any_page = true;
                        }
                    }
                    if !any_page {
                        continue;
                    }
                    db.edit_message_metadata(&msg.id, |meta| {
                        for file in meta["files"].as_array_mut().into_iter().flatten() {
                            let path = file["local_path"].as_str().map(std::path::Path::new);
                            if path.is_some_and(|p| pages.contains(p) && !is_shared(file, p)) {
                                file.as_object_mut().map(|f| f.remove("local_path"));
                            }
                        }
                    })?;
                }
            }
            for path in &shared {
                pages.remove(path);
            }
            for page in &pages {
                let _ = std::fs::remove_file(page);
            }
        }
        db.set_sync_state(id, PAGES_DROPPED_KEY, "1")?;
        Ok(pages.len())
    }
}

/// Longest file name kept (bytes); longer names are cut on a char boundary.
const MAX_FILE_NAME_BYTES: usize = 128;

/// A file name safe to join under a directory: Slack file names are chosen
/// by whoever uploaded the file and may contain `/`, `..` or an absolute
/// path. Keeps only the last path component, replaces anything outside
/// `[A-Za-z0-9._ -]` with `_`, caps the length and falls back to `"file"`.
pub fn safe_file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut cleaned: String = last
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ' ' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.len() > MAX_FILE_NAME_BYTES {
        let mut cut = MAX_FILE_NAME_BYTES;
        while !cleaned.is_char_boundary(cut) {
            cut -= 1;
        }
        cleaned.truncate(cut);
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed.chars().all(|c| c == '.') {
        "file".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Destination of a cached file inside `dir`, or `None` if it would not be
/// directly inside it.
pub(crate) fn cache_destination(
    dir: &std::path::Path,
    file_id: &str,
    file_name: &str,
) -> Option<std::path::PathBuf> {
    let id = safe_file_name(file_id);
    let dest = dir.join(format!("{id}_{}", safe_file_name(file_name)));
    (dest.parent() == Some(dir)).then_some(dest)
}

pub(crate) fn mark_download_skipped(file: &mut serde_json::Value, reason: &str) {
    file["download_skipped"] = serde_json::Value::Bool(true);
    file["download_skip_reason"] = serde_json::Value::String(reason.to_string());
}

/// Whether this URL points at a full file on Slack's CDN (not a thumbnail or third-party host).
pub(crate) fn is_slack_hosted_download_url(url: &str) -> bool {
    url.starts_with("https://files.slack.com/") && !url.contains("/files-tmb/")
}

fn is_external_file_metadata(file: &serde_json::Value) -> bool {
    if file
        .get("is_external")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return true;
    }
    let external_type = file
        .get("external_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !external_type.is_empty() {
        return true;
    }
    matches!(
        file.get("filetype").and_then(|v| v.as_str()),
        Some("gdoc" | "gslide" | "gsheet" | "gdrive" | "dropbox" | "box" | "remote")
    )
}

/// Pick the best download URL for a cached file entry, if any.
pub(crate) fn resolve_download_url(file: &serde_json::Value) -> Option<&str> {
    if file
        .get("download_skipped")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return None;
    }
    if is_external_file_metadata(file) {
        return None;
    }

    let private_download = file.get("url_private_download").and_then(|v| v.as_str());
    if let Some(url) = private_download.filter(|u| is_slack_hosted_download_url(u)) {
        return Some(url);
    }

    let private = file.get("url_private").and_then(|v| v.as_str());
    if let Some(url) = private.filter(|u| is_slack_hosted_download_url(u)) {
        return Some(url);
    }

    None
}

/// Why a file cannot be downloaded locally (external host, thumbnail-only, etc.).
pub(crate) fn skip_download_reason(file: &serde_json::Value) -> Option<&'static str> {
    if file
        .get("download_skipped")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return None;
    }
    if is_external_file_metadata(file) {
        return Some("external");
    }

    let private_download = file.get("url_private_download").and_then(|v| v.as_str());
    let private = file.get("url_private").and_then(|v| v.as_str());

    let has_slack_url = [private_download, private]
        .into_iter()
        .flatten()
        .any(is_slack_hosted_download_url);
    if has_slack_url {
        return None;
    }

    if [private_download, private]
        .into_iter()
        .flatten()
        .any(|u| !u.starts_with("https://files.slack.com/"))
    {
        return Some("external_url");
    }

    if [private_download, private]
        .into_iter()
        .flatten()
        .any(|u| u.contains("/files-tmb/"))
    {
        return Some("thumbnail_only");
    }

    if private_download.is_some() || private.is_some() {
        return Some("no_download_url");
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_file_name_strips_paths_and_odd_characters() {
        assert_eq!(safe_file_name("../../etc/x"), "x");
        assert_eq!(safe_file_name("a/b.png"), "b.png");
        assert_eq!(safe_file_name("/etc/passwd"), "passwd");
        assert_eq!(safe_file_name("..\\..\\win.ini"), "win.ini");
        assert_eq!(safe_file_name(""), "file");
        assert_eq!(safe_file_name(".."), "file");
        assert_eq!(safe_file_name("dir/"), "file");
        assert_eq!(safe_file_name("résumé v2.pdf"), "r_sum_ v2.pdf");
        assert!(safe_file_name(&"a".repeat(500)).len() <= MAX_FILE_NAME_BYTES);
    }

    #[test]
    fn cache_destination_stays_inside_the_directory() {
        let dir = std::path::Path::new("/tmp/void-files/slack-x");
        for name in ["../../etc/x", "a/b.png", "", "/abs/path.txt", ".."] {
            let dest = cache_destination(dir, "F1", name).unwrap();
            assert_eq!(dest.parent(), Some(dir), "{name}");
        }
        let dest = cache_destination(dir, "../F2", "x").unwrap();
        assert_eq!(dest.parent(), Some(dir));
    }

    #[test]
    fn prefers_url_private_download_over_private() {
        let file = serde_json::json!({
            "url_private": "https://files.slack.com/files-tmb/T-F-thumb.mp4",
            "url_private_download": "https://files.slack.com/files-pri/T-F-F/full.mp4",
        });
        assert_eq!(
            resolve_download_url(&file),
            Some("https://files.slack.com/files-pri/T-F-F/full.mp4")
        );
    }

    #[test]
    fn rejects_thumbnail_url_without_download_link() {
        let file = serde_json::json!({
            "url_private": "https://files.slack.com/files-tmb/T-F-thumb.mp4",
        });
        assert!(resolve_download_url(&file).is_none());
        assert_eq!(skip_download_reason(&file), Some("thumbnail_only"));
    }

    #[test]
    fn skips_google_docs_external_files() {
        let file = serde_json::json!({
            "is_external": true,
            "external_type": "gdoc",
            "url_private": "https://docs.google.com/presentation/d/abc/edit",
        });
        assert!(resolve_download_url(&file).is_none());
        assert_eq!(skip_download_reason(&file), Some("external"));
    }

    #[test]
    fn skips_non_slack_urls_without_is_external_flag() {
        let file = serde_json::json!({
            "url_private": "https://docs.google.com/presentation/d/abc/edit",
        });
        assert!(resolve_download_url(&file).is_none());
        assert_eq!(skip_download_reason(&file), Some("external_url"));
    }
}
