//! Decoder configuration records, which tell a decoder how to decode the stream before its first frame: avcC
//! for H.264 and hvcC for HEVC (ISO/IEC 14496-15). The page hands them to its decoder as they are, and reads
//! the codec's string for it from them (index.html).

/// HEVC's NAL unit types of the parameter sets, as nal.h has them.
const HEVC_VPS: u8 = 32;
const HEVC_SPS: u8 = 33;
const HEVC_PPS: u8 = 34;
/// Each NAL unit in the stream has its length in four bytes in front (see nal.c).
const LENGTH_SIZE_MINUS_ONE: u8 = 3;

/// The avcC record of a stream with these parameter sets (raw, without start code or length). Its SPS says that
/// frames may be left out (see `allowing_gaps`).
pub fn avc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let sps = &allowing_gaps(sps);
    let mut record = vec![1, sps[1], sps[2], sps[3], 0xFC | LENGTH_SIZE_MINUS_ONE, 0xE1];
    record.extend((sps.len() as u16).to_be_bytes());
    record.extend(sps);
    record.push(1);
    record.extend((pps.len() as u16).to_be_bytes());
    record.extend(pps);
    if matches!(sps[1], 100 | 110 | 122 | 244) {
        // High profiles also state the chroma format, 4:2:0, and 8-bit depth.
        record.extend([0xFC | 1, 0xF8, 0xF8, 0]);
    }
    record
}

/// The hvcC record of an HEVC stream with these parameter sets (raw, without start code or length):
/// 4:2:0 or native 4:4:4, 8-bit or 10-bit, one temporal layer, frames at no fixed rate.
pub fn hevc(vps: &[u8], sps: &[u8], pps: &[u8], chroma444: bool, bit10: bool) -> Vec<u8> {
    // The SPS's general profile, tier and level: 12 bytes after its two-byte header and one byte of ids,
    // read where emulation prevention has not put bytes between.
    let rbsp = unescape(&sps[2..]);
    let mut record = vec![1];
    record.extend(&rbsp[1..13]);
    record.extend([0xF0, 0x00]); // min_spatial_segmentation_idc: none
    record.push(0xFC); // parallelismType: none
    record.push(0xFC | if chroma444 { 3 } else { 1 }); // chroma format: 4:4:4 or 4:2:0
    let depth_minus8 = if bit10 { 2 } else { 0 };
    record.extend([0xF8 | depth_minus8, 0xF8 | depth_minus8]); // 8-bit or 10-bit luma and chroma
    record.extend([0, 0]); // avgFrameRate: not said
    // constantFrameRate 0, numTemporalLayers 1, temporalIdNested 1, and the length's size.
    record.push(1 << 3 | 1 << 2 | LENGTH_SIZE_MINUS_ONE);
    record.push(3);
    for (unit, kind) in [(vps, HEVC_VPS), (sps, HEVC_SPS), (pps, HEVC_PPS)] {
        record.push(0x80 | kind); // the array has every unit of the kind
        record.extend(1u16.to_be_bytes());
        record.extend((unit.len() as u16).to_be_bytes());
        record.extend(unit);
    }
    record
}

/// The av1C record of an AV1 stream built from its Sequence Header OBU (ISO/IEC 14496-15 / AV1-ISOBMFF).
pub fn av1(seq_header_obu: &[u8]) -> Vec<u8> {
    // Skip OBU header (1 byte), optional extension header (1 byte), and optional LEB128 size.
    let mut pos = 0usize;
    let (mut profile, mut level, mut tier, mut high_bitdepth, mut twelve_bit) = (0u8, 8u8, 0u8, 0u8, 0u8);
    let (mut mono, mut sub_x, mut sub_y, mut chroma_pos) = (0u8, 1u8, 1u8, 0u8);
    if !seq_header_obu.is_empty() {
        let hdr = seq_header_obu[pos];
        pos += 1;
        if hdr & 0x04 != 0 {
            pos += 1; // obu_extension_flag
        }
        if hdr & 0x02 != 0 {
            while pos < seq_header_obu.len() {
                let b = seq_header_obu[pos];
                pos += 1;
                if b & 0x80 == 0 {
                    break;
                }
            }
        }
        if let Some(payload) = seq_header_obu.get(pos..) {
            let mut bits = Bits { bytes: payload, at: 0 };
            let parsed = (|| -> Option<()> {
                profile = bits.read(3)? as u8;
                bits.read(1)?; // still_picture
                let reduced = bits.read(1)? != 0;
                if reduced {
                    level = bits.read(5)? as u8;
                } else {
                    let timing = bits.read(1)? != 0;
                    if timing {
                        bits.read(32)?; // num_units_in_display_tick
                        bits.read(32)?; // time_scale
                        if bits.read(1)? != 0 {
                            bits.read(1)?; // equal_picture_interval -> uvlc ignored
                        }
                        if bits.read(1)? != 0 {
                            // decoder_model_info_present_flag; fall back to defaults
                            return Some(());
                        }
                    }
                    let initial_delay = bits.read(1)? != 0;
                    let op_cnt = bits.read(5)? + 1;
                    if op_cnt > 0 {
                        bits.read(12)?; // operating_point_idc[0]
                        level = bits.read(5)? as u8;
                        if level > 7 {
                            tier = bits.read(1)? as u8;
                        }
                        if initial_delay && bits.read(1)? != 0 {
                            return Some(());
                        }
                    }
                    // Skip remaining operating points conservatively; fallback leaves 8-bit 4:2:0.
                    if op_cnt > 1 {
                        return Some(());
                    }
                }
                let frame_w_bits = bits.read(4)? as usize + 1;
                let frame_h_bits = bits.read(4)? as usize + 1;
                bits.read(frame_w_bits)?;
                bits.read(frame_h_bits)?;
                if !reduced && bits.read(1)? != 0 {
                    bits.read(4)?; // delta_frame_id_length_minus_2
                    bits.read(3)?; // additional_frame_id_length_minus_1
                }
                bits.read(1)?; // use_128x128_superblock
                bits.read(1)?; // enable_filter_intra
                bits.read(1)?; // enable_intra_edge_filter
                if !reduced {
                    bits.read(4)?; // interintra, masked_compound, warped_motion, dual_filter
                    let order_hint = bits.read(1)? != 0;
                    if order_hint {
                        bits.read(2)?; // jnt_comp, ref_frame_mvs
                    }
                    if bits.read(1)? != 0 {
                        // choose_screen_content_tools
                    } else {
                        bits.read(1)?; // force_screen_content_tools
                    }
                    if bits.read(1)? != 0 {
                        // force_integer_mv present when not forced screen content? skip safely
                    }
                    if order_hint {
                        bits.read(3)?; // order_hint_bits_minus_1
                    }
                }
                bits.read(3)?; // enable_superres, enable_cdef, enable_restoration
                // color_config():
                high_bitdepth = bits.read(1)? as u8;
                if profile == 2 && high_bitdepth != 0 {
                    twelve_bit = bits.read(1)? as u8;
                }
                if profile != 1 {
                    mono = bits.read(1)? as u8;
                }
                if mono != 0 {
                    sub_x = 1;
                    sub_y = 1;
                } else {
                    if bits.read(1)? != 0 {
                        bits.read(8)?; // color_primaries
                        bits.read(8)?; // transfer_characteristics
                        bits.read(8)?; // matrix_coefficients
                    }
                    let _ = (profile, high_bitdepth);
                    bits.read(1)?; // color_range
                    if profile == 0 {
                        sub_x = 1;
                        sub_y = 1;
                    } else if profile == 1 {
                        sub_x = 0;
                        sub_y = 0;
                    } else if twelve_bit != 0 || high_bitdepth != 0 {
                        sub_x = bits.read(1)? as u8;
                        sub_y = if sub_x != 0 { bits.read(1)? as u8 } else { 0 };
                    } else {
                        sub_x = 1;
                        sub_y = 0;
                    }
                    if sub_x != 0 && sub_y != 0 {
                        chroma_pos = bits.read(2)? as u8;
                    }
                }
                Some(())
            })();
            let _ = parsed;
        }
    }
    let mut record = Vec::with_capacity(4 + seq_header_obu.len());
    record.push(0x81); // marker = 1, version = 1
    record.push(((profile & 0x07) << 5) | (level & 0x1F));
    record.push(
        ((tier & 1) << 7)
            | ((high_bitdepth & 1) << 6)
            | ((twelve_bit & 1) << 5)
            | ((mono & 1) << 4)
            | ((sub_x & 1) << 3)
            | ((sub_y & 1) << 2)
            | (chroma_pos & 0x03),
    );
    record.push(0); // initial_presentation_delay_present = 0
    record.extend_from_slice(seq_header_obu);
    record
}

/// An H.264 SPS that says gaps in the frame numbers are meant: a client that lost frames goes on from one sent
/// before them (see session/datagrams.rs), and a decoder told otherwise takes the gap for damage. Chromium's
/// own decoder then let a fifth of the frames after such gaps go unseen. The flag follows the profile's fields,
/// the frame number's and picture order's sizes and the number of reference frames; an SPS laid out in a way
/// not read here (a scaling matrix, picture order type 1) is left as it is.
fn allowing_gaps(sps: &[u8]) -> Vec<u8> {
    let mut rbsp = unescape(&sps[1..]);
    let flag = (|| {
        let mut bits = Bits { bytes: &rbsp, at: 0 };
        let profile = bits.read(8)?;
        bits.read(16)?; // constraints and level
        bits.exp_golomb()?; // seq_parameter_set_id
        if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
            if bits.exp_golomb()? == 3 {
                bits.read(1)?; // separate_colour_plane_flag
            }
            bits.exp_golomb()?; // bit depths
            bits.exp_golomb()?;
            bits.read(1)?; // qpprime_y_zero_transform_bypass_flag
            if bits.read(1)? == 1 {
                return None; // a scaling matrix
            }
        }
        bits.exp_golomb()?; // log2_max_frame_num_minus4
        match bits.exp_golomb()? {
            0 => {
                bits.exp_golomb()?; // log2_max_pic_order_cnt_lsb_minus4
            }
            2 => {}
            _ => return None,
        }
        bits.exp_golomb()?; // max_num_ref_frames
        Some(bits.at)
    })();
    match flag {
        Some(at) if at / 8 < rbsp.len() => {
            rbsp[at / 8] |= 0x80 >> (at % 8);
            [&sps[..1], &escape(&rbsp)].concat()
        }
        _ => sps.to_vec(),
    }
}

/// Reads an RBSP bit by bit, most significant first.
struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn read(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.bytes.get(self.at / 8)?;
            value = value << 1 | (byte >> (7 - self.at % 8) & 1) as u32;
            self.at += 1;
        }
        Some(value)
    }

    /// An unsigned Exp-Golomb number.
    fn exp_golomb(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.read(zeros)?)
    }
}

/// An RBSP with emulation prevention: a 3 before any byte up to 3 that follows two zero bytes.
fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(rbsp.len() + rbsp.len() / 2);
    let mut zeros = 0;
    for &byte in rbsp {
        if zeros >= 2 && byte <= 3 {
            bytes.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        bytes.push(byte);
    }
    bytes
}

/// A NAL unit's payload without the emulation prevention bytes: a 3 after two zero bytes.
fn unescape(bytes: &[u8]) -> Vec<u8> {
    let mut plain = Vec::with_capacity(bytes.len());
    let mut zeros = 0;
    for &byte in bytes {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        plain.push(byte);
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_hevc_record_carries_the_profile_and_the_three_sets() {
        // An SPS's start as vaapi_hevc.c writes it: header, ids, then Main profile, compatible with Main and Main
        // 10, progressive frames only (B0), with emulation prevention after the first two zero constraint bytes,
        // and level 150.
        let sps =
            [0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0xB0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x96, 0xA0];
        let record = hevc(&[0x40, 0x01, 0x0C], &sps, &[0x44, 0x01, 0xC1], false, false);
        assert_eq!(record[..13], [1, 0x01, 0x60, 0, 0, 0, 0xB0, 0, 0, 0, 0, 0, 150], "profile, tier and level");
        assert_eq!(record[16] & 0x03, 1, "4:2:0 chroma format idc");
        assert_eq!(&record[17..19], &[0xF8, 0xF8], "8-bit luma and chroma");
        assert_eq!(record[22], 3, "three arrays");
        assert_eq!(record[23..28], [0x80 | 32, 0, 1, 0, 3], "the VPS first");
        let record444 = hevc(&[0x40, 0x01, 0x0C], &sps, &[0x44, 0x01, 0xC1], true, false);
        assert_eq!(record444[16] & 0x03, 3, "4:4:4 chroma format idc");
        let record10 = hevc(&[0x40, 0x01, 0x0C], &sps, &[0x44, 0x01, 0xC1], false, true);
        assert_eq!(&record10[17..19], &[0xFA, 0xFA], "10-bit luma and chroma");
        assert_eq!(unescape(&[0, 0, 3, 1, 0, 0, 3, 0]), [0, 0, 1, 0, 0, 0]);
        assert_eq!(escape(&[0, 0, 1, 0, 0, 0]), [0, 0, 3, 1, 0, 0, 3, 0]);
    }

    #[test]
    fn an_av1_record_carries_the_marker_profile_level_and_seq_header() {
        // Minimal Main profile (0), reduced still picture header = 1, level 8 (4.0) OBU:
        // header = 0x08 (type=1, has_size=0), payload starts with 000 0 1 01000 ...
        let seq = [0x08, 0x0A, 0x00, 0x00, 0x00];
        let rec = av1(&seq);
        assert_eq!(rec[0], 0x81, "marker=1, version=1");
        assert_eq!((rec[1] >> 5) & 0x07, 0, "Main profile");
        assert_eq!(rec[1] & 0x1F, 8, "level 4.0");
        assert_eq!(rec[3], 0, "no initial presentation delay");
        assert_eq!(&rec[4..], &seq, "configOBUs carry the sequence header OBU");
    }

    /// x264's SPS at 1280x720 with 16 frames kept, and NVENC's (High profile, picture order type 2): the gaps
    /// flag sits after the number of reference frames, and the bytes around it stay as they were.
    #[test]
    fn an_avc_record_allows_gaps_in_the_frame_numbers() {
        let hex = |text: &str| {
            (0..text.len()).step_by(2).map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap()).collect::<Vec<_>>()
        };
        let x264 = hex("67640032ac4c2202802dd37010101a50000003001000000788f1832118");
        assert_eq!(allowing_gaps(&x264), hex("67640032ac4c2302802dd37010101a50000003001000000788f1832118"));
        let nvenc = hex("67640032ac2b0880a00b7602dc0404069400000fa00007530210");
        let allowed = allowing_gaps(&nvenc);
        assert_eq!(allowed.len(), nvenc.len());
        assert_eq!(allowed.iter().zip(&nvenc).filter(|(a, b)| a != b).count(), 1, "one bit set");
        assert_eq!(allowing_gaps(&allowed), allowed, "and set once");
        let record = avc(&x264, &[0x68, 0xEE]);
        assert_eq!(record[8..8 + x264.len()], hex("67640032ac4c2302802dd37010101a50000003001000000788f1832118"));
    }
}
