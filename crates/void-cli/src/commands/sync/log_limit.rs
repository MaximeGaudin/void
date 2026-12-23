//! Keep the daemon's log from filling the disk.
//!
//! The daemon writes to stderr, which `void sync start --daemon` or a service
//! manager points at a file. That file is inherited and stays open, so it
//! cannot be renamed away: past the limit it is copied to `<log>.1`, replacing
//! the previous copy, then emptied in place.

#[cfg(unix)]
mod imp {
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    /// Rotate the file behind `fd` when it is larger than `max_bytes`. Returns
    /// where the copy went, or `None` when there was nothing to do: a
    /// terminal, a pipe, a small file, or one not opened for appending, which
    /// would keep its write position and grow a hole.
    pub(crate) fn rotate(fd: BorrowedFd<'_>, max_bytes: u64) -> std::io::Result<Option<PathBuf>> {
        let file = std::fs::File::from(fd.try_clone_to_owned()?);
        let meta = file.metadata()?;
        // SAFETY: F_GETFL only reads the flags of an open descriptor.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if !meta.is_file() || meta.len() <= max_bytes || flags & libc::O_APPEND == 0 {
            return Ok(None);
        }
        let Some(path) = path_of(file.as_raw_fd()) else {
            return Ok(None);
        };
        // The path must still name this file, not one that replaced it.
        match std::fs::metadata(&path) {
            Ok(m) if m.ino() == meta.ino() && m.dev() == meta.dev() => {}
            _ => return Ok(None),
        }
        let mut copy = path.clone().into_os_string();
        copy.push(".1");
        let copy = PathBuf::from(copy);
        let mut source = std::fs::File::open(&path)?;
        let mut target = std::fs::File::create(&copy)?;
        void_core::config::restrict_file(&copy)?;
        copy_all(&mut source, &mut target)?;
        file.set_len(0)?;
        Ok(Some(copy))
    }

    /// Copy `source` to its end, also what other threads append during the
    /// copy: 20 MB take long enough for a few lines. Only one written between
    /// the last read and the emptying can still be lost.
    pub(crate) fn copy_all(source: &mut impl Read, target: &mut impl Write) -> std::io::Result<()> {
        // A bounded number of passes, whatever the pace of the log.
        for _ in 0..100 {
            if std::io::copy(source, target)? == 0 {
                break;
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn path_of(fd: RawFd) -> Option<PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        let mut buf = [0u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH writes at most PATH_MAX bytes, NUL included.
        if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } < 0 {
            return None;
        }
        let len = buf.iter().position(|b| *b == 0)?;
        Some(Path::new(std::ffi::OsStr::from_bytes(&buf[..len])).to_path_buf())
    }

    #[cfg(not(target_os = "macos"))]
    fn path_of(fd: RawFd) -> Option<PathBuf> {
        std::fs::read_link(Path::new("/proc/self/fd").join(fd.to_string())).ok()
    }
}

#[cfg(unix)]
pub(super) use imp::rotate;

/// Largest log kept, besides its previous copy.
#[cfg(unix)]
const MAX_LOG_BYTES: u64 = 20 * 1024 * 1024;

/// Rotate the log this process writes its stderr to, if it is too large.
pub(super) fn rotate_stderr() {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        match rotate(std::io::stderr().as_fd(), MAX_LOG_BYTES) {
            Ok(Some(copy)) => tracing::info!(copy = %copy.display(), "rotated the sync log"),
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "could not rotate the sync log"),
        }
    }
}

/// Rotate a log about to be handed to a new daemon, if it is too large.
pub(super) fn rotate_file(log: &std::fs::File) {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        if let Err(e) = rotate(log.as_fd(), MAX_LOG_BYTES) {
            tracing::warn!(error = %e, "could not rotate the sync log");
        }
    }
    #[cfg(not(unix))]
    let _ = log;
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Write;
    use std::os::fd::AsFd;

    use super::*;

    #[test]
    fn a_large_log_is_copied_and_emptied_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("void-sync.log");
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        log.write_all(&[b'x'; 100]).unwrap();
        assert!(rotate(log.as_fd(), 100).unwrap().is_none(), "not too large");
        log.write_all(b"y").unwrap();
        let copy = rotate(log.as_fd(), 100).unwrap().unwrap();
        assert_eq!(std::fs::read(&copy).unwrap().len(), 101);
        // The descriptor still open goes on at the start of the emptied file.
        log.write_all(b"next").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"next");
    }

    #[test]
    fn lines_written_during_the_copy_are_in_it() {
        /// A file that grows each time its end is reached.
        struct Growing(Vec<&'static [u8]>);
        impl std::io::Read for Growing {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let part = self.0.pop().unwrap_or_default();
                buf[..part.len()].copy_from_slice(part);
                Ok(part.len())
            }
        }
        let mut copy = Vec::new();
        let mut log = Growing(vec![b"last\n", b"", b"late\n", b"", b"first\n"]);
        imp::copy_all(&mut log, &mut copy).unwrap();
        assert_eq!(copy, b"first\nlate\nlast\n");
    }

    #[test]
    fn a_file_not_opened_for_appending_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let mut log = std::fs::File::create(&path).unwrap();
        log.write_all(&[b'x'; 100]).unwrap();
        assert!(rotate(log.as_fd(), 10).unwrap().is_none());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 100);
    }
}
