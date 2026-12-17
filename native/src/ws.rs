//! The small part of WebSocket (RFC 6455) this server needs: the handshake key and unfragmented frames.

use std::io::{self, Read};

use base64::prelude::{BASE64_STANDARD, Engine};
use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use serde_json::Value;

pub const TEXT: u8 = 1;
pub const BINARY: u8 = 2;
const CLOSE: u8 = 8;

/// The first byte of a binary message says what it carries. Video's stream begins with "F" and goes on in tags
/// that begin with 9, which a datagram that carries part of it begins with as well (see fec.rs).
pub const PADDING: u8 = 0;
pub const POINTER: u8 = 7;
pub const SOUND: u8 = 8;
pub const VIDEO: u8 = 9;
/// A piece of an image on the clipboard, in either direction (session/incoming.rs).
pub const CLIPBOARD: u8 = 10;
/// A piece of a file, in either direction (session/files.rs).
pub const FILE: u8 = 11;
/// How much one piece of an image or a file carries, so that it stays under the 64 kB `read` takes.
pub const PIECE: usize = 60_000;

/// What RFC 6455 has every server append to the client's key before hashing it.
const ACCEPT_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// The Sec-WebSocket-Accept value answering a client's Sec-WebSocket-Key.
pub fn accept_key(key: &str) -> String {
    BASE64_STANDARD.encode(digest(&SHA1_FOR_LEGACY_USE_ONLY, &[key.as_bytes(), ACCEPT_GUID].concat()).as_ref())
}

/// Reads the client's next message. `None` when it closes or sends what this server never expects: more than
/// 64 kB at once, or a frame that is not masked as every client's must be.
pub fn read(stream: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut head = [0; 2];
    stream.read_exact(&mut head)?;
    let mut length = (head[1] & 127) as usize;
    if head[0] & 15 == CLOSE || length == 127 || head[1] & 0x80 == 0 {
        return Ok(None);
    }
    if length == 126 {
        let mut extended = [0; 2];
        stream.read_exact(&mut extended)?;
        length = u16::from_be_bytes(extended) as usize;
    }
    let mut mask = [0; 4];
    stream.read_exact(&mut mask)?;
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload)?;
    for (i, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[i % 4];
    }
    Ok(Some(payload))
}

/// A text message for the client: a JSON array whose first element names it.
pub fn json(message: &Value) -> Vec<u8> {
    frame(TEXT, message.to_string().as_bytes())
}

/// `bytes` cut into binary messages for the client, each a piece beginning with `tag`.
pub fn pieces(tag: u8, bytes: &[u8]) -> impl Iterator<Item = Vec<u8>> + '_ {
    let prefix = [tag];
    bytes.chunks(PIECE).map(move |chunk| frame_parts(BINARY, &[&prefix, chunk]))
}

/// The browser counts payload bytes, excluding the unmasked server frame header.
/// A pending TLS reply wakes the writer with an empty buffer.
pub fn payload_len(frame: &[u8]) -> u64 {
    frame.len().saturating_sub(match frame.get(1) {
        Some(126) => 4,
        Some(127) => 10,
        _ => 2,
    }) as u64
}

/// Encodes an unmasked WebSocket server frame header for `opcode` and payload `len`.
pub fn header(opcode: u8, len: usize) -> ([u8; 10], usize) {
    let mut head = [0u8; 10];
    head[0] = 0x80 | opcode;
    let size = match len {
        0..126 => {
            head[1] = len as u8;
            2
        }
        126..65536 => {
            head[1] = 126;
            head[2..4].copy_from_slice(&(len as u16).to_be_bytes());
            4
        }
        _ => {
            head[1] = 127;
            head[2..10].copy_from_slice(&(len as u64).to_be_bytes());
            10
        }
    };
    (head, size)
}

/// Builds a WebSocket frame from concatenated `parts` with a single allocation.
pub fn frame_parts(opcode: u8, parts: &[&[u8]]) -> Vec<u8> {
    let len: usize = parts.iter().map(|part| part.len()).sum();
    let (head, size) = header(opcode, len);
    let mut frame = Vec::with_capacity(size + len);
    frame.extend_from_slice(&head[..size]);
    for part in parts {
        frame.extend_from_slice(part);
    }
    frame
}

/// One message for the client, as the bytes to send.
pub fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    frame_parts(opcode, &[payload])
}

#[cfg(test)]
pub fn client_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = frame(TEXT, payload);
    frame[1] |= 0x80;
    let start = frame.len() - payload.len();
    frame.splice(start..start, [0; 4]); // all-zero mask
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_key_matches_the_rfc_example() {
        assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn reads_a_masked_client_frame() {
        // "Hello" as sent by a client, from RFC 6455 section 5.7.
        let frame = [0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58];
        assert_eq!(read(&mut &frame[..]).unwrap().as_deref(), Some(&b"Hello"[..]));
        let close = [0x88, 0x80, 0, 0, 0, 0];
        assert_eq!(read(&mut &close[..]).unwrap(), None);
        let unmasked = [0x81, 0x05, b'H', b'e', b'l', b'l', b'o'];
        assert_eq!(read(&mut &unmasked[..]).unwrap(), None);
    }

    #[test]
    fn writes_each_length_form() {
        let frame = |length: usize| frame(BINARY, &vec![7; length]);
        assert_eq!(payload_len(&[]), 0);
        for length in [0, 125, 126, 127, 128, 65535, 65536] {
            let bytes = vec![7; length];
            let received = read(&mut client_frame(&bytes).as_slice()).unwrap();
            assert_eq!(received, (length <= u16::MAX as usize).then_some(bytes));
            assert_eq!(payload_len(&frame(length)), length as u64);
        }
        assert_eq!(frame(5)[..2], [0x82, 5]);
        assert_eq!(frame(300)[..4], [0x82, 126, 1, 44]);
        assert_eq!(frame(70000)[..10], [0x82, 127, 0, 0, 0, 0, 0, 1, 0x11, 0x70]);
        assert_eq!(frame(70000).len(), 70010);
    }

    #[test]
    fn pieces_carry_their_tag_and_stay_small() {
        let bytes = vec![7; PIECE * 2 + 1];
        let cut: Vec<_> = pieces(10, &bytes).collect();
        assert_eq!(cut.len(), 3);
        // Each is a binary frame, its length in one byte or, from 126 on, in two more; then the tag.
        let tag = |piece: &Vec<u8>| if piece[1] == 126 { 4 } else { 2 };
        assert!(cut.iter().all(|piece| piece[0] == 0x82 && piece[tag(piece)] == 10 && piece.len() <= PIECE + 5));
        assert_eq!(cut.iter().map(|piece| piece.len() - tag(piece) - 1).sum::<usize>(), bytes.len());
    }
}
