//! `void download` for iMessage, over a synthetic Messages folder.

use std::path::PathBuf;

use serde_json::json;
use void_core::models::Message;
use void_core::test_fixtures::make_message;

use super::attachments::download;
use super::test_fixtures::{add_attachment, make_chat_db};
use super::DownloadedFile;

const HEIC: &[u8] = include_bytes!("fixtures/gradient.heic");

struct Folder {
    dir: tempfile::TempDir,
    db_path: PathBuf,
    conn: rusqlite::Connection,
}

/// `<tmp>/Messages/{chat.db,Attachments/}` with one message, ROWID 1.
fn folder() -> Folder {
    let dir = tempfile::tempdir().unwrap();
    let messages = dir.path().join("Messages");
    std::fs::create_dir_all(messages.join("Attachments")).unwrap();
    let db_path = messages.join("chat.db");
    let conn = make_chat_db(&db_path);
    conn.execute("INSERT INTO message (ROWID, guid) VALUES (1, 'g1')", [])
        .unwrap();
    Folder { dir, db_path, conn }
}

impl Folder {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join("Messages/Attachments").join(name)
    }

    /// Attach `name` with `content`, stored in the attachments folder.
    fn attach(&self, name: &str, content: &[u8]) {
        std::fs::write(self.path(name), content).unwrap();
        let path = self.path(name);
        add_attachment(&self.conn, 1, path.to_str(), name, false);
    }

    async fn download(
        &self,
        entries: serde_json::Value,
        index: Option<usize>,
        to_jpeg: bool,
    ) -> anyhow::Result<Vec<DownloadedFile>> {
        download(&self.db_path, "im", &message(entries), index, to_jpeg).await
    }

    /// The error of a message whose only attachment has this path.
    async fn error_for(&self, filename: Option<&str>) -> String {
        self.conn
            .execute_batch("DELETE FROM attachment; DELETE FROM message_attachment_join")
            .unwrap();
        add_attachment(&self.conn, 1, filename, "x.jpg", false);
        let mut files = self
            .download(entries(&["x.jpg"]), None, false)
            .await
            .unwrap();
        format!("{:#}", files.remove(0).1.unwrap_err())
    }
}

fn message(attachments: serde_json::Value) -> Message {
    let mut msg = make_message("m1", "c1", "im", "", 1_700_000_000);
    msg.external_id = "imessage_im_g1".into();
    msg.metadata = Some(json!({ "attachments": attachments }));
    msg
}

/// `metadata.attachments` as sync writes it (the fixtures' guid is the name).
fn entries(names: &[&str]) -> serde_json::Value {
    names
        .iter()
        .map(|n| json!({ "guid": n, "transfer_name": n }))
        .collect()
}

fn ok(files: Vec<DownloadedFile>) -> Vec<(String, Vec<u8>)> {
    files.into_iter().map(|(n, d)| (n, d.unwrap())).collect()
}

#[tokio::test]
async fn one_file_all_files_or_the_one_at_an_index() {
    let f = folder();
    f.attach("a.jpg", b"aa");
    f.attach("b.pdf", b"bb");
    let both = entries(&["a.jpg", "b.pdf"]);

    let all = ok(f.download(both.clone(), None, false).await.unwrap());
    assert_eq!(
        all,
        [
            ("a.jpg".into(), b"aa".to_vec()),
            ("b.pdf".into(), b"bb".to_vec())
        ]
    );
    let second = ok(f.download(both.clone(), Some(1), false).await.unwrap());
    assert_eq!(second, all[1..]);
    let err = f.download(both, Some(2), false).await.unwrap_err();
    assert!(err.to_string().contains("message has 2"), "{err}");
    let err = f.download(json!([]), None, false).await.unwrap_err();
    assert!(err.to_string().contains("no attachments"), "{err}");
}

/// Messages stored by earlier versions list stickers and link previews, and
/// have no guid: the index still designates the entry at that position.
#[tokio::test]
async fn index_follows_the_list_of_messages_already_stored() {
    let f = folder();
    let sticker = f.path("s.png");
    std::fs::write(&sticker, b"s").unwrap();
    add_attachment(&f.conn, 1, sticker.to_str(), "s.png", true);
    f.attach("p.pluginPayloadAttachment", b"p");
    f.attach("photo.jpg", b"photo");
    let old = json!([
        { "transfer_name": "s.png" },
        { "transfer_name": "p.pluginPayloadAttachment" },
        { "transfer_name": "photo.jpg" },
    ]);

    let expected = [("photo.jpg".to_string(), b"photo".to_vec())];
    let at_2 = f.download(old.clone(), Some(2), false).await.unwrap();
    assert_eq!(ok(at_2), expected);
    // The photo is the only file the sender attached.
    let only = f.download(old.clone(), None, false).await.unwrap();
    assert_eq!(ok(only), expected);
    for index in [0, 1] {
        let mut files = f.download(old.clone(), Some(index), false).await.unwrap();
        let err = files.remove(0).1.unwrap_err().to_string();
        assert!(err.contains("not an attachment"), "{err}");
    }
}

#[tokio::test]
async fn paths_outside_the_attachments_folder_are_refused() {
    let secret = "outside the Messages attachments folder";
    let f = folder();
    let outside = f.dir.path().join("secret.txt");
    std::fs::write(&outside, b"secret").unwrap();
    std::os::unix::fs::symlink(&outside, f.path("link.jpg")).unwrap();

    let traversal = f.path("../../secret.txt");
    for path in [&outside, &traversal, &f.path("link.jpg"), &f.db_path] {
        let err = f.error_for(path.to_str()).await;
        assert!(err.contains(secret), "{}: {err}", path.display());
    }
    // `~` is the home directory, not a folder name.
    assert!(f.error_for(Some("~")).await.contains(secret));
}

#[tokio::test]
async fn a_file_only_in_icloud_is_an_error_not_an_empty_file() {
    let missing = "not on this Mac";
    let f = folder();
    assert!(f.error_for(None).await.contains(missing));

    let evicted = f.path("evicted.jpg");
    assert!(f.error_for(evicted.to_str()).await.contains(missing));

    std::fs::write(f.path("empty.jpg"), b"").unwrap();
    let empty = f.path("empty.jpg");
    assert!(f.error_for(empty.to_str()).await.contains(missing));

    // Deleted in Messages since it was synced.
    let mut files = f.download(entries(&["x"]), None, false).await.unwrap();
    let err = files.remove(0).1.unwrap_err().to_string();
    assert!(err.contains(missing), "{err}");
}

#[tokio::test]
async fn a_document_package_is_named_as_such() {
    let f = folder();
    std::fs::create_dir(f.path("notes.pages")).unwrap();
    let path = f.path("notes.pages");
    let err = f.error_for(path.to_str()).await;
    assert!(err.contains("is a folder"), "{err}");
}

#[tokio::test]
async fn heic_becomes_jpeg_on_request_and_other_files_are_unchanged() {
    let f = folder();
    f.attach("IMG_1.HEIC", HEIC);
    f.attach("b.pdf", b"%PDF");
    let both = entries(&["IMG_1.HEIC", "b.pdf"]);

    let kept = ok(f.download(both.clone(), Some(0), false).await.unwrap());
    assert_eq!(kept, [("IMG_1.HEIC".to_string(), HEIC.to_vec())]);

    let converted = ok(f.download(both, None, true).await.unwrap());
    assert_eq!(converted[0].0, "IMG_1.jpg");
    assert_eq!(converted[0].1[..3], [0xff, 0xd8, 0xff]);
    assert_eq!(converted[1], ("b.pdf".to_string(), b"%PDF".to_vec()));
}
