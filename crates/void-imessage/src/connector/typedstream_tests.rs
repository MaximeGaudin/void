//! Tests for the `typedstream` decoder.
//!
//! Fixtures in `fixtures/` were generated on macOS by `NSArchiver`, the same
//! encoder Messages uses to write `message.attributedBody`. They contain
//! synthetic strings only, never anyone's real messages. Regenerate with:
//!
//! ```swift
//! let s = NSMutableAttributedString(string: "Hello from a synthetic fixture")
//! let data = NSArchiver.archivedData(withRootObject: s)
//! ```

use super::typedstream::decode_text;

const ASCII: &[u8] = include_bytes!("fixtures/ts_ascii.bin");
const UNICODE: &[u8] = include_bytes!("fixtures/ts_unicode.bin");
const EMPTY: &[u8] = include_bytes!("fixtures/ts_empty.bin");
const LONG: &[u8] = include_bytes!("fixtures/ts_long.bin");
const NEWLINES: &[u8] = include_bytes!("fixtures/ts_newlines.bin");

#[test]
fn decodes_plain_ascii_body() {
    assert_eq!(
        decode_text(ASCII).unwrap(),
        Some("Hello from a synthetic fixture".to_string())
    );
}

#[test]
fn decodes_multibyte_unicode_body() {
    // Accented Latin, an em dash, an emoji outside the BMP, and CJK. If the
    // decoder walks bytes instead of UTF-8, this is where it breaks.
    assert_eq!(
        decode_text(UNICODE).unwrap(),
        Some("café — naïve 😀 你好".to_string())
    );
}

#[test]
fn decodes_empty_string_body_as_empty_not_none() {
    // An empty attributed string is a real message (an attachment-only one),
    // not a decode failure. The distinction matters: None means "could not
    // read", Some("") means "read it, there was no text".
    assert_eq!(decode_text(EMPTY).unwrap(), Some(String::new()));
}

#[test]
fn decodes_body_longer_than_one_byte_length_prefix() {
    // typedstream encodes lengths under 128 in a single byte and switches to
    // a wider form above that. 600 chars forces the wide path.
    let decoded = decode_text(LONG).unwrap().unwrap();
    assert_eq!(decoded.len(), 600);
    assert!(decoded.chars().all(|c| c == 'A'));
}

#[test]
fn preserves_newlines_and_tabs() {
    assert_eq!(
        decode_text(NEWLINES).unwrap(),
        Some("line one\nline two\ttabbed".to_string())
    );
}

#[test]
fn rejects_blob_without_streamtyped_magic() {
    let err = decode_text(b"this is not a typedstream archive").unwrap_err();
    assert!(
        err.to_string().contains("streamtyped"),
        "error should name the missing magic, got: {err}"
    );
}

#[test]
fn rejects_truncated_blob_instead_of_panicking() {
    // A truncated blob must produce an error, never an out-of-bounds panic:
    // this runs inside the sync loop over a live database.
    let truncated = &ASCII[..ASCII.len() / 2];
    assert!(decode_text(truncated).is_err());
}

#[test]
fn empty_input_is_an_error_not_a_panic() {
    assert!(decode_text(&[]).is_err());
}

/// Header + class chain stand-in + text marker, then `len_bytes`, then `body`.
fn synthetic_blob(len_bytes: &[u8], body: &[u8]) -> Vec<u8> {
    let mut blob = b"\x04\x0bstreamtyped\x81\xe8\x03\x84\x01\x40".to_vec();
    blob.extend_from_slice(&[0x84, 0x01, b'+']);
    blob.extend_from_slice(len_bytes);
    blob.extend_from_slice(body);
    blob.extend_from_slice(&[0x86, 0x84]);
    blob
}

/// A body of 32 768-65 535 bytes uses the 16-bit form with the high bit set:
/// read as signed it was a negative length and the message lost its body.
#[test]
fn decodes_a_body_longer_than_32767_bytes() {
    let body = "a".repeat(40_000);
    let len = 40_000u16.to_le_bytes();
    let blob = synthetic_blob(&[0x81, len[0], len[1]], body.as_bytes());
    assert_eq!(decode_text(&blob).unwrap(), Some(body));
}

#[test]
fn decodes_a_32_bit_length() {
    let body = "b".repeat(70_000);
    let blob = synthetic_blob(&[0x82], &[]);
    let mut blob = blob[..blob.len() - 2].to_vec();
    blob.extend_from_slice(&70_000u32.to_le_bytes());
    blob.extend_from_slice(body.as_bytes());
    assert_eq!(decode_text(&blob).unwrap(), Some(body));
}

/// The text marker is located once; marker bytes inside the body itself are
/// just text.
#[test]
fn body_containing_the_marker_bytes_is_returned_whole() {
    let body = [b'x', 0x84, 0x01, b'+', b'y'];
    let blob = synthetic_blob(&[body.len() as u8], &body);
    assert_eq!(
        decode_text(&blob).unwrap(),
        Some(String::from_utf8_lossy(&body).into_owned())
    );
}

#[test]
fn huge_declared_length_is_an_error_not_a_panic() {
    let blob = synthetic_blob(&[0x82, 0xff, 0xff, 0xff, 0xff], b"short");
    assert!(decode_text(&blob).is_err());
}
