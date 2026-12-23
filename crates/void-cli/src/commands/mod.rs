pub mod archive;
pub mod avatar;
pub mod calendar;
pub mod channels;
pub mod config;
pub mod connector_factory;
pub mod contacts;
pub mod delete;
pub mod doctor;
mod doctor_hooks;
pub mod download;
pub mod edit;
pub mod forward;
pub mod gmail;
pub mod googlenews;
pub mod hackernews;
pub mod hook;
pub mod inbox;
pub mod linkedin;
pub mod mcp;
pub mod me;
pub mod members;
pub mod messages;
pub mod mute;
pub mod pagination;
pub mod react;
pub mod read;
pub mod reddit;
pub mod remote;
pub mod reply;
pub mod resolve;
pub mod scheduled;
pub mod search;
pub mod send;
pub mod setup;
pub mod slack;
pub mod snooze;
pub mod status;
pub mod sync;
pub mod telegram;
pub mod time_args;
pub mod update;
pub mod watch;
pub mod whatsapp;

/// Write downloaded bytes to `path`, creating parent directories as needed.
/// Download commands receive staging paths in remote mode; the staging
/// directory may not exist yet on a fresh store.
/// `-` and `/dev/stdout` stream the bytes to stdout untouched.
/// Agents (hook or MCP) may only write where `guard::check_download_target`
/// allows (CLI-03).
pub(crate) fn write_download(path: &str, data: &[u8]) -> std::io::Result<()> {
    crate::service::guard::check_download_target(path).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            crate::service::guard::Refused(e.to_string()),
        )
    })?;
    write_download_to(path, data, &mut std::io::stdout().lock())
}

/// Prepare `path` (not stdout) for a download written by someone else (the
/// WhatsApp daemon streams media straight to disk): the agent `--out` guard
/// (CLI-03), then the parent directories. Returns the absolute path.
pub(crate) fn prepare_download_file(path: &str) -> anyhow::Result<std::path::PathBuf> {
    crate::service::guard::check_download_target(path)?;
    prepare_download_path(path)
}

fn prepare_download_path(path: &str) -> anyhow::Result<std::path::PathBuf> {
    let path = std::path::absolute(path)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(path)
}

fn write_download_to(
    path: &str,
    data: &[u8],
    stdout: &mut impl std::io::Write,
) -> std::io::Result<()> {
    if void_core::store::is_stdout_path(path) {
        stdout.write_all(data)?;
        return stdout.flush();
    }
    let path = std::path::Path::new(path);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(path, data)
}

/// A file name chosen by a message's sender, made safe to join to a local
/// directory: the last path component only, characters outside
/// `[A-Za-z0-9._ -]` replaced by `_`, no leading dot, at most 120 bytes,
/// `file` when nothing is left.
pub(crate) fn safe_file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut out: String = last
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ' ' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = out.trim_start_matches(['.', ' ']).trim_end().to_string();
    out = trimmed;
    while out.len() > 120 {
        out.pop();
    }
    if out.is_empty() {
        "file".into()
    } else {
        out
    }
}

/// `<dir>/<i>_<safe name>`, guaranteed to be directly inside `dir`.
pub(crate) fn numbered_download_path(
    dir: &str,
    index: usize,
    name: &str,
) -> anyhow::Result<std::path::PathBuf> {
    let base = std::path::Path::new(dir);
    let dest = base.join(format!("{index}_{}", safe_file_name(name)));
    if dest.parent() != Some(base) {
        anyhow::bail!("refusing to write {} outside {dir}", dest.display());
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::{
        numbered_download_path, prepare_download_path, safe_file_name, write_download,
        write_download_to,
    };

    /// WA-19: a streamed download gets an absolute path whose parent exists.
    #[test]
    fn prepare_download_path_is_absolute_with_parents() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a/b/photo.jpg");
        let prepared = prepare_download_path(target.to_str().unwrap()).unwrap();
        assert!(prepared.is_absolute());
        assert!(dir.path().join("a/b").is_dir());
        assert!(!prepared.exists());
    }

    #[test]
    fn sender_file_names_cannot_leave_the_output_directory() {
        for (name, expected) in [
            ("../../evil", "evil"),
            ("../../../escaped_cli.txt", "escaped_cli.txt"),
            ("a/b.png", "b.png"),
            ("C:\\x\\..\\y.doc", "y.doc"),
            ("", "file"),
            ("..", "file"),
            ("/etc/passwd", "passwd"),
            (".bashrc", "bashrc"),
            ("rapport d'été.pdf", "rapport d__t_.pdf"),
        ] {
            assert_eq!(safe_file_name(name), expected, "{name:?}");
        }
        let p = numbered_download_path("/tmp/out", 0, "../../etc/x").unwrap();
        assert_eq!(p, std::path::Path::new("/tmp/out/0_x"));
        assert_eq!(safe_file_name(&"a".repeat(300)).len(), 120);
    }

    /// `--out -` / `--out /dev/stdout` stream raw bytes (issue #155).
    #[test]
    fn write_download_streams_binary_to_stdout() {
        let jpeg_head: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];
        for path in ["-", "/dev/stdout"] {
            let mut out = Vec::new();
            write_download_to(path, jpeg_head, &mut out).unwrap();
            assert_eq!(out, jpeg_head, "{path}");
        }
        assert!(!std::path::Path::new("-").exists());
    }

    #[test]
    fn write_download_creates_parent_directories() {
        let dir = std::env::temp_dir().join(format!("void-write-dl-{}", uuid::Uuid::new_v4()));
        let out = dir.join("staging").join("file.bin");
        write_download(out.to_str().unwrap(), b"data").unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"data");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn write_download_handles_bare_filename() {
        let dir = std::env::temp_dir().join(format!("void-write-dl-cwd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("plain.bin");
        write_download(out.to_str().unwrap(), b"x").unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(dir);
    }
}
