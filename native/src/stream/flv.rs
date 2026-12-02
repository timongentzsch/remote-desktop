//! FLV, the container the video reaches the page in (client/media.js reads it): a header, then one tag for each
//! decoder configuration and each frame. Over UDP a tag of another type may come between them (see `resume`).

use super::encode::Codec;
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
/// The bytes of a tag before its data, and of the size that follows it.
const TAG_HEAD: u32 = 11;
const VIDEO_HEAD: u32 = 5;

/// What a video tag carries.
#[derive(Clone, Copy)]
pub enum Packet {
    /// How to decode what follows (an avcC or hvcC record); counts as a keyframe. Whether its pictures carry
    /// full colour detail stacked in twice the height (stream/convert.rs) is said where a frame's tag has its
    /// composition offset, which a configuration has no use for.
    Configuration { stacked: bool },
    /// One frame, and whether it is a keyframe.
    Frame { keyframe: bool },
}

/// The tag in front of a frame that refers to none after piece `after` (see session/datagrams.rs): a client
/// that lost pieces after that one goes on from here if it has it.
pub fn resume(after: u32) -> Vec<u8> {
    let size = 4u32;
    let mut tag = vec![DATA];
    tag.extend(&size.to_be_bytes()[1..]);
    tag.extend([0; 7]); // no time, no stream
    tag.extend(after.to_be_bytes());
    tag.extend((size + TAG_HEAD).to_be_bytes());
    tag
}

/// One video tag of a stream in `codec`, at `time` milliseconds into the stream.
pub fn tag(packet: Packet, codec: Codec, time: u32, payload: &[u8]) -> Vec<u8> {
    let (kind, packet_type, stacked) = match packet {
        Packet::Configuration { stacked } => (KEYFRAME, 0, stacked),
        Packet::Frame { keyframe } => (if keyframe { KEYFRAME } else { INTERFRAME }, 1, false),
    };
    let kind = kind | if codec == Codec::Hevc { HEVC } else { AVC };
    let size = payload.len() as u32 + VIDEO_HEAD;
    let time = time.to_be_bytes();
    let mut tag = Vec::with_capacity(payload.len() + (TAG_HEAD + VIDEO_HEAD + 4) as usize);
    tag.push(VIDEO);
    tag.extend(&size.to_be_bytes()[1..]);
    tag.extend([time[1], time[2], time[3], time[0], 0, 0, 0]); // the time's lower 24 bits, its top 8, the stream
    tag.extend([kind, packet_type, stacked as u8, 0, 0]); // frames are shown as they come, with no composition offset
    tag.extend(payload);
    tag.extend((size + TAG_HEAD).to_be_bytes());
    tag
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_has_its_head_its_data_and_its_size_behind() {
        let tag = tag(Packet::Frame { keyframe: false }, Codec::H264, 0x0102_0304, b"abc");
        assert_eq!(tag[..11], [9, 0, 0, 8, 2, 3, 4, 1, 0, 0, 0]);
        assert_eq!(tag[11..19], [0x27, 1, 0, 0, 0, b'a', b'b', b'c']);
        assert_eq!(tag[19..], 19u32.to_be_bytes());
        assert_eq!(super::tag(Packet::Configuration { stacked: false }, Codec::H264, 0, b"")[11..14], [0x17, 0, 0]);
        assert_eq!(super::tag(Packet::Configuration { stacked: true }, Codec::H264, 0, b"")[11..14], [0x17, 0, 1]);
        assert_eq!(super::tag(Packet::Frame { keyframe: true }, Codec::Hevc, 0, b"")[11..13], [0x1C, 1], "HEVC is 12");
    }

    #[test]
    fn a_resume_tag_carries_its_piece_number() {
        assert_eq!(resume(0x0102_0304), [18, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 0, 0, 0, 15]);
    }
}
