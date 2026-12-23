//! Messages between a hook's container and the void that started it.
//!
//! A frame is an ID, a length (both `u32`, big-endian) and a payload; a
//! payload is a list of fields, each with its length. A request holds the
//! run's token and the arguments of a void command, an answer the exit code
//! (`i32`), stdout and stderr.

use std::io::{self, Read, Write};

/// What the gateway prints once it is ready. The number changes with the
/// protocol: void refuses an image built for another one.
pub const GREETING: &[u8] = b"void-hook-gateway 1\n";

/// Where the gateway's sockets are, in both containers.
pub const SOCKET_DIR: &str = "/run/void";

/// Variable holding the run's token in the agent's container.
pub const TOKEN_ENV_VAR: &str = "VOID_HOOK_TOKEN";

pub const HEADER_LEN: usize = 8;
pub const MAX_REQUEST: usize = 1024 * 1024;
pub const MAX_ANSWER: usize = 64 * 1024 * 1024;

pub fn header(id: u32, len: usize) -> [u8; HEADER_LEN] {
    let mut out = [0; HEADER_LEN];
    out[..4].copy_from_slice(&id.to_be_bytes());
    out[4..].copy_from_slice(&(len as u32).to_be_bytes());
    out
}

/// The ID and the length in `header`; `None` above `max`.
pub fn parse_header(header: [u8; HEADER_LEN], max: usize) -> Option<(u32, usize)> {
    let word = |i: usize| u32::from_be_bytes([0, 1, 2, 3].map(|n| header[i + n]));
    let len = word(4) as usize;
    (len <= max).then_some((word(0), len))
}

pub fn write_frame(out: &mut impl Write, id: u32, payload: &[u8]) -> io::Result<()> {
    out.write_all(&header(id, payload.len()))?;
    out.write_all(payload)?;
    out.flush()
}

pub fn read_frame(from: &mut impl Read, max: usize) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0; HEADER_LEN];
    from.read_exact(&mut header)?;
    let (id, len) = parse_header(header, max)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "message too large"))?;
    let mut payload = vec![0; len];
    from.read_exact(&mut payload)?;
    Ok((id, payload))
}

pub fn encode<'a>(fields: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut out = Vec::new();
    for field in fields {
        out.extend_from_slice(&(field.len() as u32).to_be_bytes());
        out.extend_from_slice(field);
    }
    out
}

pub fn decode(mut payload: &[u8]) -> Option<Vec<&[u8]>> {
    let mut fields = Vec::new();
    while !payload.is_empty() {
        let (len, rest) = payload.split_first_chunk::<4>()?;
        let (field, rest) = rest.split_at_checked(u32::from_be_bytes(*len) as usize)?;
        fields.push(field);
        payload = rest;
    }
    Some(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_and_fields_round_trip() {
        let payload = encode([&b"token"[..], b"", b"inbox"]);
        let mut wire = Vec::new();
        write_frame(&mut wire, 7, &payload).unwrap();
        let (id, read) = read_frame(&mut wire.as_slice(), MAX_REQUEST).unwrap();
        assert_eq!(id, 7);
        assert_eq!(decode(&read).unwrap(), [&b"token"[..], b"", b"inbox"]);
    }

    #[test]
    fn malformed_input_is_refused() {
        assert!(decode(&[0, 0, 0, 9, 1]).is_none());
        assert!(decode(&[0, 0]).is_none());
        assert!(read_frame(&mut &header(1, 11)[..], 10).is_err());
    }
}
