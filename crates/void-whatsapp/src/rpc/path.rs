//! Cross-platform IPC endpoint paths for the WhatsApp RPC server.
//!
//! On Unix the socket lives in a directory only its owner can use: the store
//! directory when the resulting path fits in `sun_path`, else a per-user
//! runtime directory (`$XDG_RUNTIME_DIR`, or `<temp>/void-<uid>` created
//! 0700). It used to be `/tmp/void-wa-<hash>.sock`: a predictable name in a
//! world-writable directory, which another local user could bind first and
//! receive every message the CLI sends.

use std::path::Path;
// `PathBuf` is only used by the Unix socket path; on Windows the endpoint is a
// named-pipe `String`, so the import would be unused (and `-D warnings` fails).
#[cfg(unix)]
use std::path::PathBuf;

/// Stable short hash of the store path: the first 8 bytes of its SHA-256, in
/// hex. Fixed by this documentation, unlike `DefaultHasher`, so a CLI and a
/// daemon built with different toolchains agree on the endpoint.
fn store_hash(store_path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(store_path.to_string_lossy().as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Socket file name inside the store directory.
#[cfg(unix)]
const SOCKET_NAME: &str = "whatsapp-rpc.sock";

/// Longest socket path used as is. `sun_path` holds 104 bytes on macOS
/// (108 on Linux), NUL included.
#[cfg(unix)]
const MAX_SOCKET_PATH: usize = 100;

/// Unix domain socket path for the store at `store_path` (a directory).
#[cfg(unix)]
pub fn endpoint_path(store_path: &Path) -> PathBuf {
    let in_store = store_path.join(SOCKET_NAME);
    if in_store.as_os_str().len() <= MAX_SOCKET_PATH {
        return in_store;
    }
    runtime_dir().join(format!("void-wa-{}.sock", store_hash(store_path)))
}

/// Per-user directory for sockets whose store path is too long.
#[cfg(unix)]
fn runtime_dir() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir,
        _ => std::env::temp_dir().join(format!("void-{}", own_uid())),
    }
}

/// Effective uid of this process.
#[cfg(unix)]
pub fn own_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Make sure the directory holding `endpoint` exists and only its owner (us)
/// can use it. The store directory is used as is; the fallback runtime
/// directory is created 0700 and refused if someone else owns it or can
/// write to it.
#[cfg(unix)]
pub fn prepare_endpoint_dir(endpoint: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let Some(dir) = endpoint.parent() else {
        return Ok(());
    };
    if endpoint.file_name().and_then(|n| n.to_str()) == Some(SOCKET_NAME) {
        return Ok(());
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != own_uid() || meta.mode() & 0o022 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "refusing to use {} for the WhatsApp RPC socket: not a directory owned by \
                 this user and closed to others",
                dir.display()
            ),
        ));
    }
    Ok(())
}

/// Whether the socket file at `endpoint` can be pruned by the system: true
/// only for the fallback location under the temporary directory (macOS
/// deletes old files there). A socket in the store directory stays put.
#[cfg(unix)]
pub fn endpoint_may_be_pruned(endpoint: &Path) -> bool {
    endpoint.file_name().and_then(|n| n.to_str()) != Some(SOCKET_NAME)
        && endpoint.starts_with(std::env::temp_dir())
}

/// Whether `path` is a socket owned by this user. The CLI checks it before
/// handing a message to whatever listens there.
#[cfg(unix)]
pub fn endpoint_owned_by_us(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.uid() == own_uid())
}

/// Named pipe identifier derived from the store path (Windows).
#[cfg(windows)]
pub fn endpoint_path(store_path: &Path) -> String {
    format!(r"\\.\pipe\void-wa-rpc-{}", store_hash(store_path))
}

/// Remove a stale Unix socket before binding.
#[cfg(unix)]
pub fn remove_stale_endpoint(path: &Path) {
    if path.exists() {
        std::fs::remove_file(path).ok();
    }
}

/// Whether a server is currently accepting connections on `path`.
///
/// A socket file left behind by a dead process refuses connections, while one
/// owned by a live server accepts them. Probing before unlinking is what keeps
/// a second `void sync` from destroying the running daemon's endpoint.
#[cfg(unix)]
pub async fn endpoint_is_live(path: &Path) -> bool {
    path.exists() && tokio::net::UnixStream::connect(path).await.is_ok()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn endpoint_path_is_deterministic_for_same_store() {
        let store = PathBuf::from("/home/u/.void");
        assert_eq!(endpoint_path(&store), endpoint_path(&store));
    }

    #[test]
    fn endpoint_path_differs_for_distinct_stores() {
        let a = endpoint_path(&PathBuf::from("/home/a/void"));
        let b = endpoint_path(&PathBuf::from("/home/b/void"));
        assert_ne!(a, b);
    }

    #[test]
    fn endpoint_lives_in_the_store_directory_not_in_tmp() {
        let p = endpoint_path(&PathBuf::from("/home/u/.local/share/void"));
        assert_eq!(
            p,
            PathBuf::from("/home/u/.local/share/void/whatsapp-rpc.sock")
        );
    }

    #[test]
    fn long_store_paths_fall_back_to_a_per_user_directory() {
        let long = PathBuf::from(format!("/home/u/{}", "x".repeat(120)));
        let p = endpoint_path(&long);
        assert!(p.as_os_str().len() < 104, "{}", p.display());
        assert!(!p.starts_with("/tmp/void-wa-"), "{}", p.display());
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("void-wa-") && name.ends_with(".sock"),
            "{name}"
        );
    }

    /// The hash is part of the endpoint contract between CLI and daemon.
    #[test]
    fn only_a_socket_under_the_temp_dir_needs_the_watchdog() {
        assert!(!endpoint_may_be_pruned(Path::new(
            "/home/u/.void/whatsapp-rpc.sock"
        )));
        assert!(endpoint_may_be_pruned(
            &std::env::temp_dir()
                .join("void-501")
                .join("void-wa-0123.sock")
        ));
    }

    #[test]
    fn store_hash_is_stable() {
        assert_eq!(
            store_hash(Path::new("/home/u/.void")),
            store_hash(Path::new("/home/u/.void"))
        );
        assert_eq!(store_hash(Path::new("")), "e3b0c44298fc1c14");
    }

    #[test]
    fn fallback_directory_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("void-wa-dir-{}", uuid::Uuid::new_v4()));
        let endpoint = base.join("void-wa-0123.sock");
        prepare_endpoint_dir(&endpoint).unwrap();
        let mode = std::fs::metadata(&base).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn fallback_directory_open_to_others_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("void-wa-open-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = prepare_endpoint_dir(&base.join("void-wa-0123.sock")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn remove_stale_endpoint_deletes_existing_file() {
        let dir = std::env::temp_dir().join(format!("void-wa-path-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("stale.sock");
        std::fs::write(&file, b"x").unwrap();
        assert!(file.exists());

        remove_stale_endpoint(&file);
        assert!(!file.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn remove_stale_endpoint_is_noop_for_missing_file() {
        let missing =
            std::env::temp_dir().join(format!("void-wa-missing-{}", uuid::Uuid::new_v4()));
        // Should not panic when the path does not exist.
        remove_stale_endpoint(&missing);
        assert!(!missing.exists());
    }
}
