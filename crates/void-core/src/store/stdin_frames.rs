//! The file a proxied command reads from stdin (`--file -`), cut in frames.
//!
//! When the client is stopped or the connection drops, the remote command only
//! sees its stdin end: it would send the part of the file it got. So the client
//! sends the size of each piece before it and a zero at the end, and the remote
//! command, told with [`STDIN_FRAMED_FLAG`], refuses a stdin without that zero.

use std::io::{self, Read, Write};

/// Hidden option of `send` and `reply`, added by the client.
pub const STDIN_FRAMED_FLAG: &str = "--stdin-framed";

const PIECE: usize = 64 * 1024;

/// Copy all of `from` to `to`, in frames.
pub fn write_frames(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
    let mut piece = vec![0; PIECE];
    loop {
        let n = match from.read(&mut piece) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&(n as u32).to_be_bytes())?;
        to.write_all(&piece[..n])?;
        if n == 0 {
            return to.flush();
        }
    }
}

/// Reads back what [`write_frames`] wrote. Fails when it was cut.
pub struct FrameReader<R> {
    from: R,
    /// Left to read in the current frame.
    left: u32,
    ended: bool,
}

impl<R: Read> FrameReader<R> {
    pub fn new(from: R) -> Self {
        Self {
            from,
            left: 0,
            ended: false,
        }
    }
}

fn cut() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the connection ended before the end of the file",
    )
}

impl<R: Read> Read for FrameReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.ended || out.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let mut size = [0; 4];
            self.from
                .read_exact(&mut size)
                .map_err(|e| match e.kind() {
                    io::ErrorKind::UnexpectedEof => cut(),
                    _ => e,
                })?;
            self.left = u32::from_be_bytes(size);
            if self.left == 0 {
                self.ended = true;
                return Ok(0);
            }
        }
        let wanted = out.len().min(self.left as usize);
        let n = self.from.read(&mut out[..wanted])?;
        if n == 0 {
            return Err(cut());
        }
        self.left -= n as u32;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(mut framed: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        FrameReader::new(&mut framed).read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn a_file_comes_back_whole_or_not_at_all() {
        for size in [0, 1, PIECE, 3 * PIECE + 7] {
            let file: Vec<u8> = (0..size).map(|i| i as u8).collect();
            let mut framed = Vec::new();
            write_frames(&mut file.as_slice(), &mut framed).unwrap();
            assert_eq!(read(&framed).unwrap(), file);
            // Cut anywhere, even between two frames.
            for end in [0, 2, framed.len() - 4, framed.len() - 1] {
                let error = read(&framed[..end]).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{size} {end}");
            }
        }
    }
}
