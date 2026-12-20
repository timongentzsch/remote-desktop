//! Cuts a piece of the video stream into datagrams and adds spare ones, so that the piece arrives whole although
//! some of its datagrams get lost ("forward error correction"). The client rebuilds what is missing from the
//! spares (see index.html), which costs no round trip.
//!
//! A piece is cut into shards of equal length, in blocks of at most `BLOCK`. A block of k shards gets m spares,
//! and any k of those k + m datagrams give the block back (a Reed-Solomon code): spare j is the sum over the
//! shards i of shard i times 1 / (i + (255 - j)), calculated byte by byte in the field of 256 elements, where
//! adding is exclusive or. How many spares a block gets goes by how much the link loses: few shards need
//! more of them for their number than many do, and a link that loses nothing needs hardly any.

use crate::ws;

/// Every datagram of a piece begins with: the kind (video), the piece's number (4 bytes), its length (3), how
/// many shards of the piece come before this block (2), the block's k and m, and which of its k + m this is.
pub const HEAD: usize = 13;
/// The most shards in a block. Larger blocks ride out longer runs of loss, but making their spares takes time
/// in proportion to the block's size.
const BLOCK: usize = 64;
/// A block gets as many spares as it takes for it to go missing less often than this, where each datagram is
/// lost by chance. At 60 frames a second that is a frame every few minutes, which costs a moment's standstill.
const GOES_MISSING: f64 = 1e-4;

/// Products' inverses and 4-bit nibble tables in GF(2^8) defined by x^8 + x^4 + x^3 + x^2 + 1.
const ELEMENTS: usize = u8::MAX as usize + 1;
type Field = ([u8; ELEMENTS], [[u8; 16]; ELEMENTS], [[u8; 16]; ELEMENTS]);
static FIELD: Field = field();

const fn field() -> Field {
    const POLYNOMIAL: u16 = 0x11D;
    let (mut products, mut inverses) = ([[0u8; ELEMENTS]; ELEMENTS], [0u8; ELEMENTS]);
    let (mut low, mut high) = ([[0u8; 16]; ELEMENTS], [[0u8; 16]; ELEMENTS]);
    let mut a = 1;
    while a < products.len() {
        let mut b = 1;
        while b < products.len() {
            // a*b is twice a*floor(b/2), plus a when b is odd.
            let twice = (products[a][b >> 1] as u16) << 1;
            let even = if twice > u8::MAX as u16 { twice ^ POLYNOMIAL } else { twice };
            products[a][b] = even as u8 ^ if b & 1 == 1 { a as u8 } else { 0 };
            if products[a][b] == 1 {
                inverses[a] = b as u8;
            }
            b += 1;
        }
        let mut nibble = 0;
        while nibble < 16 {
            low[a][nibble] = products[a][nibble];
            high[a][nibble] = products[a][nibble << 4];
            nibble += 1;
        }
        a += 1;
    }
    (inverses, low, high)
}

/// What shard `shard` of a block is multiplied by in its spare `spare`.
fn factor(spare: usize, shard: usize) -> u8 {
    FIELD.0[shard ^ (ELEMENTS - 1 - spare)]
}

fn add_scalar(to: &mut [u8], from: &[u8], low: &[u8; 16], high: &[u8; 16]) {
    for (to, &from) in to.iter_mut().zip(from) {
        *to ^= low[(from & 0x0F) as usize] ^ high[(from >> 4) as usize];
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn add_neon(to: &mut [u8], from: &[u8], low: &[u8; 16], high: &[u8; 16]) -> usize {
    use std::arch::aarch64::*;
    let (mut i, len) = (0, to.len().min(from.len()));
    unsafe {
        let (t_lo, t_hi, mask) = (vld1q_u8(low.as_ptr()), vld1q_u8(high.as_ptr()), vdupq_n_u8(0x0F));
        while i + 16 <= len {
            let x = vld1q_u8(from.as_ptr().add(i));
            let lo = vqtbl1q_u8(t_lo, vandq_u8(x, mask));
            let hi = vqtbl1q_u8(t_hi, vshrq_n_u8::<4>(x));
            let cur = vld1q_u8(to.as_ptr().add(i));
            vst1q_u8(to.as_mut_ptr().add(i), veorq_u8(cur, veorq_u8(lo, hi)));
            i += 16;
        }
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn add_ssse3(to: &mut [u8], from: &[u8], low: &[u8; 16], high: &[u8; 16]) -> usize {
    use std::arch::x86_64::*;
    let (mut i, len) = (0, to.len().min(from.len()));
    unsafe {
        let t_lo = _mm_loadu_si128(low.as_ptr().cast());
        let t_hi = _mm_loadu_si128(high.as_ptr().cast());
        let mask = _mm_set1_epi8(0x0F);
        while i + 16 <= len {
            let x = _mm_loadu_si128(from.as_ptr().add(i).cast());
            let lo = _mm_shuffle_epi8(t_lo, _mm_and_si128(x, mask));
            let hi = _mm_shuffle_epi8(t_hi, _mm_and_si128(_mm_srli_epi16::<4>(x), mask));
            let cur = _mm_loadu_si128(to.as_ptr().add(i).cast());
            _mm_storeu_si128(to.as_mut_ptr().add(i).cast(), _mm_xor_si128(cur, _mm_xor_si128(lo, hi)));
            i += 16;
        }
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn add_avx2(to: &mut [u8], from: &[u8], low: &[u8; 16], high: &[u8; 16]) -> usize {
    use std::arch::x86_64::*;
    let (mut i, len) = (0, to.len().min(from.len()));
    unsafe {
        let t_lo = _mm256_broadcastsi128_si256(_mm_loadu_si128(low.as_ptr().cast()));
        let t_hi = _mm256_broadcastsi128_si256(_mm_loadu_si128(high.as_ptr().cast()));
        let mask = _mm256_set1_epi8(0x0F);
        while i + 32 <= len {
            let x = _mm256_loadu_si256(from.as_ptr().add(i).cast());
            let lo = _mm256_shuffle_epi8(t_lo, _mm256_and_si256(x, mask));
            let hi = _mm256_shuffle_epi8(t_hi, _mm256_and_si256(_mm256_srli_epi16::<4>(x), mask));
            let cur = _mm256_loadu_si256(to.as_ptr().add(i).cast());
            _mm256_storeu_si256(to.as_mut_ptr().add(i).cast(), _mm256_xor_si256(cur, _mm256_xor_si256(lo, hi)));
            i += 32;
        }
    }
    i
}

type SimdAdd = unsafe fn(&mut [u8], &[u8], &[u8; 16], &[u8; 16]) -> usize;

fn simd_add() -> Option<SimdAdd> {
    #[cfg(target_arch = "aarch64")]
    return Some(add_neon);
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            return Some(add_avx2);
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            return Some(add_ssse3);
        }
    }
    #[allow(unreachable_code)]
    None
}

fn add_with(to: &mut [u8], from: &[u8], factor: u8, simd: Option<SimdAdd>) {
    if factor == 0 {
        return;
    }
    if factor == 1 {
        for (to, &from) in to.iter_mut().zip(from) {
            *to ^= from;
        }
        return;
    }
    let (low, high) = (&FIELD.1[factor as usize], &FIELD.2[factor as usize]);
    let done = simd.map_or(0, |f| unsafe { f(to, from, low, high) });
    add_scalar(&mut to[done..], &from[done..], low, high);
}

/// Adds `factor` times `from` to `to`.
fn add(to: &mut [u8], from: &[u8], factor: u8) {
    add_with(to, from, factor, simd_add());
}

/// Count losses before the k-th successful delivery. Return 0 when loss is zero and `min_spares == 0`.
fn spares_needed(k: usize, loss: f64, min_spares: usize) -> usize {
    let loss = loss.clamp(0.0, 0.5);
    let mut exactly = (1.0 - loss).powi(k as i32);
    let mut delivered = exactly;
    if min_spares == 0 && 1.0 - delivered < GOES_MISSING {
        return 0;
    }
    for m in 1..BLOCK {
        exactly *= (k + m - 1) as f64 * loss / m as f64;
        delivered += exactly;
        if m >= min_spares && 1.0 - delivered < GOES_MISSING {
            return m;
        }
    }
    BLOCK
}

fn new_datagram(head: &[u8; HEAD], payload: &[u8], length: usize) -> Vec<u8> {
    // Leave room for a transport prefix when needed.
    let mut datagram = Vec::with_capacity(1 + HEAD + length);
    datagram.extend_from_slice(head);
    datagram.extend_from_slice(payload);
    datagram.resize(HEAD + length, 0);
    datagram
}

/// Unequal-error-protection packetizer: keyframes/RFI frames pass `min_spares = 1`, ordinary P-frames on clean LAN pass `0`.
pub fn cut_uep(number: u32, piece: &[u8], room: usize, loss: f64, least: f64, min_spares: usize) -> Vec<Vec<u8>> {
    // As few shards as fit, all of the same length, the last filled up with zeros.
    let count = piece.len().div_ceil(room - HEAD).max(1);
    let length = piece.len().div_ceil(count).max(1);
    let blocks = count.div_ceil(BLOCK);
    let max_k = count.div_ceil(blocks);
    let max_m = spares_needed(max_k, loss, min_spares).max((max_k as f64 * least) as usize);
    let mut datagrams = Vec::with_capacity(count + blocks * max_m);
    let (mut before, number_bytes, len_bytes) = (0, number.to_be_bytes(), (piece.len() as u32).to_be_bytes());
    let simd = simd_add();
    for block in 0..blocks {
        let k = count / blocks + usize::from(block < count % blocks);
        let m = spares_needed(k, loss, min_spares).max((k as f64 * least) as usize);
        let mut head = [0u8; HEAD];
        head[0] = ws::VIDEO;
        head[1..5].copy_from_slice(&number_bytes);
        head[5..8].copy_from_slice(&len_bytes[1..]);
        head[8..10].copy_from_slice(&(before as u16).to_be_bytes());
        head[10] = k as u8;
        head[11] = m as u8;
        let mut shards = piece.get(before * length..).unwrap_or_default().chunks(length);
        for index in 0..k {
            head[12] = index as u8;
            datagrams.push(new_datagram(&head, shards.next().unwrap_or_default(), length));
        }
        let spares_at = datagrams.len();
        for spare in 0..m {
            head[12] = (k + spare) as u8;
            datagrams.push(new_datagram(&head, &[], length));
        }
        let data = &piece.get(before * length..).unwrap_or_default()
            [..((k * length).min(piece.len().saturating_sub(before * length)))];
        for (i, shard) in data.chunks(length).enumerate() {
            for spare in 0..m {
                add_with(&mut datagrams[spares_at + spare][HEAD..], shard, factor(spare, i), simd);
            }
        }
        before += k;
    }
    // Always spread consecutive losses across blocks.
    if blocks > 1 {
        datagrams.sort_by_key(|packet| packet[HEAD - 1]);
    }
    datagrams
}

/// The index high bit marks a shared spare (at most 64 originals and 64 spares).
const PAIRED: u8 = 1 << 7;

/// XOR one extra equation from the previous piece into the current first spare.
/// Either complete piece unlocks the other's equation, without more wire bytes.
/// Only pair single blocks with room for the entire previous equation. A lost
/// one-shard piece leaves no header from which to reconstruct it.
pub fn pair(previous: &mut Vec<u8>, packets: &mut [Vec<u8>]) {
    let first = &packets[0];
    let (k, m) = (first[10] as usize, first[11] as usize);
    let length = first.len() - HEAD;
    if k + m != packets.len() || k < 2 {
        previous.clear();
        return;
    }
    if !previous.is_empty() && previous.len() <= length && m > 1 {
        let spare = &mut packets[k];
        spare[HEAD - 1] |= PAIRED;
        for (byte, mask) in spare[HEAD..].iter_mut().zip(previous.iter()) {
            *byte ^= mask;
        }
    }
    // Row BLOCK never coincides with a regular spare, even during a probe.
    previous.clear();
    previous.resize(length, 0);
    for (i, packet) in packets[..k].iter().enumerate() {
        add(previous, &packet[HEAD..], factor(BLOCK, i));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(number: u32, piece: &[u8], room: usize, loss: f64, least: f64) -> Vec<Vec<u8>> {
        cut_uep(number, piece, room, loss, least, 1)
    }

    fn gf_mul(a: u8, b: u8) -> u8 {
        FIELD.1[a as usize][(b & 0x0F) as usize] ^ FIELD.2[a as usize][(b >> 4) as usize]
    }

    /// What the client does: puts a piece together again from the datagrams that arrived, if they suffice.
    fn join(datagrams: &[&Vec<u8>]) -> Option<Vec<u8>> {
        let first = datagrams.first()?;
        let piece_length = u32::from_be_bytes([0, first[5], first[6], first[7]]) as usize;
        let length = first.len() - HEAD;
        let mut piece = vec![0; piece_length.div_ceil(length).max(1) * length];
        let mut covered = 0;
        let mut blocks = std::collections::BTreeMap::new();
        for packet in datagrams {
            let base = u16::from_be_bytes([packet[8], packet[9]]) as usize;
            blocks.entry(base).or_insert_with(Vec::new).push(*packet);
        }
        for (base, packets) in blocks {
            let k = packets[0][10] as usize;
            if packets.len() < k {
                return None;
            }
            // Solve the first k equations, including the identity rows for intact shards.
            let mut rows: Vec<Vec<u8>> = packets
                .iter()
                .take(k)
                .map(|packet| {
                    let index = packet[HEAD - 1] as usize;
                    let mut row: Vec<_> =
                        (0..k).map(|i| if index < k { u8::from(i == index) } else { factor(index - k, i) }).collect();
                    row.extend(&packet[HEAD..]);
                    row
                })
                .collect();
            for col in 0..k {
                let pivot = rows[col..].iter().position(|row| row[col] != 0)?;
                rows.swap(col, col + pivot);
                let inv = FIELD.0[rows[col][col] as usize];
                let (above, rest) = rows.split_at_mut(col);
                let (pivot, below) = rest.split_first_mut()?;
                for byte in &mut *pivot {
                    *byte = gf_mul(inv, *byte);
                }
                for row in above.iter_mut().chain(below).filter(|row| row[col] != 0) {
                    let by = row[col];
                    add(row, pivot, by);
                }
            }
            for (i, row) in rows.iter().enumerate() {
                piece[(base + i) * length..][..length].copy_from_slice(&row[k..]);
            }
            covered += k;
        }
        (covered * length >= piece_length).then(|| piece[..piece_length].to_vec())
    }

    fn noise(length: usize) -> Vec<u8> {
        let mut state = 0x9E37_79B9u32;
        (0..length)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn paired_spare_never_changes_packet_sizes_or_crosses_a_boundary() {
        let mut previous = Vec::new();
        for (length, paired) in [
            (2000, false),
            (2200, true),
            (1900, false),
            (400, false),
            (2200, false),
            (200_000, false),
            (2200, false),
            (2200, true),
        ] {
            let plain = cut(1, &noise(length), 1200, 0.02, 0.);
            let mut packets = plain.clone();
            pair(&mut previous, &mut packets);
            assert_eq!(packets.len(), plain.len());
            for (before, after) in plain.iter().zip(packets) {
                assert_eq!(before.len(), after.len());
                if paired && before[HEAD - 1] == before[10] {
                    assert_eq!(after[HEAD - 1], before[10] | PAIRED);
                } else {
                    assert_eq!(&after, before);
                }
            }
        }
    }

    #[test]
    fn simd_add_matches_scalar_reference_for_all_factors_and_lengths() {
        for len in [0, 1, 15, 16, 17, 31, 32, 33, 1187] {
            let from = noise(len);
            let initial = noise(len + 17)[17..].to_vec();
            for factor in 0..=u8::MAX {
                let mut got = initial.clone();
                let mut expected = initial.clone();
                add(&mut got, &from, factor);
                if factor != 0 {
                    add_scalar(&mut expected, &from, &FIELD.1[factor as usize], &FIELD.2[factor as usize]);
                }
                assert_eq!(got, expected, "mismatch at len={len}, factor={factor}");
            }
        }
    }

    #[test]
    fn the_field_multiplies_and_inverts() {
        assert_eq!(gf_mul(2, 0x80), 0x1D, "2 * x^7 wraps around by the polynomial");
        for element in 1..=255u8 {
            assert_eq!(gf_mul(element, FIELD.0[element as usize]), 1);
        }
    }

    #[test]
    fn a_piece_survives_the_loss_of_as_many_datagrams_as_it_has_spares() {
        for length in [0, 1, 700, 1187, 1188, 30_000, 200_000] {
            let piece = noise(length);
            let datagrams = cut(7, &piece, 1200, 0.05, 0.0);
            assert!(datagrams.iter().all(|datagram| datagram.len() <= 1200 && datagram.len() == datagrams[0].len()));
            assert_eq!(
                join(&datagrams.iter().collect::<Vec<_>>()).as_ref(),
                Some(&piece),
                "{length} bytes, nothing lost"
            );
            // From each block, lose as many as it has spares: the first of its shards, then every third datagram.
            let mut left_to_lose = std::collections::HashMap::new();
            let arrived: Vec<&Vec<u8>> = datagrams
                .iter()
                .enumerate()
                .filter(|(position, datagram)| {
                    let left = left_to_lose.entry((datagram[8], datagram[9])).or_insert(datagram[11]);
                    let lose = *left > 0 && (datagram[12] == 0 || position % 3 == 0);
                    *left -= u8::from(lose);
                    !lose
                })
                .map(|(_, datagram)| datagram)
                .collect();
            assert!(arrived.len() < datagrams.len());
            assert_eq!(join(&arrived).as_ref(), Some(&piece), "{length} bytes, as many lost as there are spares");
        }
    }

    #[test]
    fn a_piece_that_lost_more_than_its_spares_is_not_made_up() {
        let piece = noise(5000);
        let datagrams = cut(7, &piece, 1200, 0.05, 0.0);
        assert_eq!(datagrams.len(), 5 + 4);
        assert_eq!(join(&datagrams.iter().skip(4).collect::<Vec<_>>()).as_ref(), Some(&piece));
        assert_eq!(join(&datagrams.iter().skip(5).collect::<Vec<_>>()), None);
    }

    #[test]
    fn spares_go_by_the_loss_and_by_how_few_shards_there_are() {
        let needed = |loss: f64, min: usize| [1, 5, 20, 64].map(|k| spares_needed(k, loss, min));
        assert_eq!(needed(0.0, 0), [0, 0, 0, 0]);
        assert_eq!(needed(0.0, 1), [1, 1, 1, 1]);
        assert_eq!(needed(0.01, 1), [1, 2, 3, 5]);
        assert_eq!(needed(0.05, 1), [3, 4, 7, 12]);
        assert_eq!(needed(0.9, 1), needed(0.5, 1), "a link that loses more than half is beyond spares");
        // A large piece is several blocks, each with its own.
        let datagrams = cut(7, &noise(200_000), 1200, 0.05, 0.0);
        let shards = 200_000usize.div_ceil(1200 - HEAD);
        assert_eq!(datagrams.len(), shards + shards.div_ceil(BLOCK) * 12);
        // A single burst longer than one block's redundancy is spread over all three.
        assert_eq!(join(&datagrams.iter().skip(30).collect::<Vec<_>>()), Some(noise(200_000)));
    }

    #[test]
    fn a_probe_gives_a_piece_as_many_spares_as_shards() {
        let piece = noise(200_000);
        let datagrams = cut(7, &piece, 1200, 0.01, 1.0);
        assert!(datagrams.iter().all(|datagram| datagram[10] == datagram[11]), "k spares for k shards");
        // Every second datagram is lost, as on a link that drops half of twice what it carries.
        let arrived: Vec<&Vec<u8>> = datagrams.iter().step_by(2).collect();
        assert_eq!(join(&arrived).as_ref(), Some(&piece));
    }
}
