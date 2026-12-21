//! FLV, the container the video reaches the page in (index.html reads it): a header, then one tag for each
//! decoder configuration and each frame. Over UDP a tag of another type may come between them (see `resume`).

use super::encode::{Codec, Encoder};
use crate::ws;

/// The stream's header: "FLV", version 1, video only, the header's length (9), and the size of the tag before
/// the first, which there is none of.
pub const HEADER: &[u8] = b"FLV\x01\x01\x00\x00\x00\x09\x00\x00\x00\x00";
/// A tag's type: video. The page tells video by it among the binary messages (see ws.rs).
const VIDEO: u8 = ws::VIDEO;
/// A tag's type that FLV has for data, here a piece number (see `resume`).
const DATA: u8 = 18;
/// A video tag's first byte: the frame's kind (1 a keyframe, 2 another) in the high four bits, the codec in the
/// low four: 7 for H.264, and for HEVC 12, as FLV's extension for it has it.
const KEYFRAME: u8 = 0x10;
const INTERFRAME: u8 = 0x20;
const AVC: u8 = 7;
const HEVC: u8 = 12;
const AV1: u8 = 13;
/// The bytes of a tag before its data, and of the size that follows it.
const TAG_HEAD: u32 = 11;
const VIDEO_HEAD: u32 = 5;

/// What a video tag carries.
#[derive(Clone, Copy)]
pub enum Packet {
    /// How to decode what follows (an avcC, hvcC or av1C record); counts as a keyframe. Byte 13 carries the
    /// colour/depth layout: 0 = 4:2:0 8-bit, 1 = stacked 4:4:4 8-bit, 2 = native 4:4:4 8-bit,
    /// 3 = 4:2:0 10-bit, 4 = native 4:4:4 10-bit.
    Configuration { chroma_mode: u8 },
    /// One frame, and whether it is a keyframe.
    Frame { keyframe: bool, movement: u32 },
}

/// The tag in front of a frame that refers to none after piece `after` (see session/datagrams.rs): a client
/// that lost pieces after that one goes on from here if it has it.
pub fn resume(after: u32) -> [u8; 19] {
    let [a0, a1, a2, a3] = after.to_be_bytes();
    let [s0, s1, s2, s3] = (4u32 + TAG_HEAD).to_be_bytes();
    [DATA, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, a0, a1, a2, a3, s0, s1, s2, s3]
}

pub fn configuration(encoder: &mut Encoder, chroma_mode: u8, started: std::time::Instant) -> Vec<u8> {
    tag(
        Packet::Configuration { chroma_mode },
        encoder.codec,
        started.elapsed().as_millis() as u32,
        &encoder.configuration(),
    )
}

/// One video tag of a stream in `codec`, at `time` milliseconds into the stream.
pub fn tag(packet: Packet, codec: Codec, time: u32, payload: &[u8]) -> Vec<u8> {
    let (kind, packet_type, chroma_mode, movement) = match packet {
        Packet::Configuration { chroma_mode } => (KEYFRAME, 0, chroma_mode, 0),
        Packet::Frame { keyframe, movement } => (if keyframe { KEYFRAME } else { INTERFRAME }, 1, 0, movement),
    };
    let kind = kind
        | match codec {
            Codec::H264 => AVC,
            Codec::Hevc => HEVC,
            Codec::Av1 => AV1,
        };
    let size = payload.len() as u32 + VIDEO_HEAD;
    let time = time.to_be_bytes();
    let mov = movement.to_be_bytes();
    let size_bytes = size.to_be_bytes();
    let head = [
        VIDEO,
        size_bytes[1],
        size_bytes[2],
        size_bytes[3],
        time[1],
        time[2],
        time[3],
        time[0],
        // Only touch clients opt into using the otherwise zero stream ID for the low 24 bits of the move count.
        mov[1],
        mov[2],
        mov[3],
        kind,
        packet_type,
        chroma_mode,
        0,
        0, // frames are shown as they come, with no composition offset
    ];
    let mut tag = Vec::with_capacity(head.len() + payload.len() + 4);
    tag.extend_from_slice(&head);
    tag.extend_from_slice(payload);
    tag.extend_from_slice(&(size + TAG_HEAD).to_be_bytes());
    tag
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_has_its_head_its_data_and_its_size_behind() {
        let tag = tag(Packet::Frame { keyframe: false, movement: 0 }, Codec::H264, 0x0102_0304, b"abc");
        assert_eq!(tag[..11], [9, 0, 0, 8, 2, 3, 4, 1, 0, 0, 0]);
        assert_eq!(tag[11..19], [0x27, 1, 0, 0, 0, b'a', b'b', b'c']);
        assert_eq!(tag[19..], 19u32.to_be_bytes());
        assert_eq!(super::tag(Packet::Configuration { chroma_mode: 0 }, Codec::H264, 0, b"")[11..14], [0x17, 0, 0]);
        assert_eq!(super::tag(Packet::Configuration { chroma_mode: 1 }, Codec::H264, 0, b"")[11..14], [0x17, 0, 1]);
        assert_eq!(super::tag(Packet::Configuration { chroma_mode: 2 }, Codec::Hevc, 0, b"")[11..14], [0x1C, 0, 2]);
        assert_eq!(super::tag(Packet::Configuration { chroma_mode: 3 }, Codec::Hevc, 0, b"")[11..14], [0x1C, 0, 3]);
        assert_eq!(super::tag(Packet::Configuration { chroma_mode: 4 }, Codec::Hevc, 0, b"")[11..14], [0x1C, 0, 4]);
        assert_eq!(super::tag(Packet::Configuration { chroma_mode: 0 }, Codec::Av1, 0, b"")[11..14], [0x1D, 0, 0]);
        assert_eq!(
            super::tag(Packet::Frame { keyframe: true, movement: 0x1234_5678 }, Codec::Hevc, 0, b"")[8..13],
            [0x34, 0x56, 0x78, 0x1C, 1],
            "touch move and HEVC"
        );
    }

    #[test]
    fn a_resume_tag_carries_its_piece_number() {
        assert_eq!(resume(0x0102_0304), [18, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 0, 0, 0, 15]);
    }
}
