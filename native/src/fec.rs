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

/// Products in the field of 256 elements that x^8 + x^4 + x^3 + x^2 + 1 defines, and each element's inverse.
const ELEMENTS: usize = u8::MAX as usize + 1;
type Field = ([[u8; ELEMENTS]; ELEMENTS], [u8; ELEMENTS]);
static FIELD: Field = field();

const fn field() -> Field {
    const POLYNOMIAL: u16 = 0x11D;
    let (mut products, mut inverses) = ([[0u8; ELEMENTS]; ELEMENTS], [0u8; ELEMENTS]);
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
        a += 1;
    }
    (products, inverses)
}

/// What shard `shard` of a block is multiplied by in its spare `spare`.
fn factor(spare: usize, shard: usize) -> u8 {
    FIELD.1[shard ^ (ELEMENTS - 1 - spare)]
}

/// Adds `factor` times `from` to `to`.
fn add(to: &mut [u8], from: &[u8], factor: u8) {
    let products = &FIELD.0[factor as usize];
    for (to, from) in to.iter_mut().zip(from) {
        *to ^= products[*from as usize];
    }
}

/// Count losses before the k-th successful delivery. Each term adds the chance of needing exactly
/// one more spare, so the whole negative binomial tail takes one pass.
fn spares_needed(k: usize, loss: f64) -> usize {
    let loss = loss.clamp(0.0, 0.5);
    let mut exactly = (1.0 - loss).powi(k as i32);
    let mut delivered = exactly;
    for m in 1..BLOCK {
        exactly *= (k + m - 1) as f64 * loss / m as f64;
        delivered += exactly;
        if 1.0 - delivered < GOES_MISSING {
            return m;
        }
    }
    BLOCK
}

/// The datagrams that carry piece `number` where a datagram has `room` bytes, with the spares it takes on a
/// link that loses the share `loss` of them, and at least the share `least` of its shards in spares.
pub fn cut(number: u32, piece: &[u8], room: usize, loss: f64, least: f64) -> Vec<Vec<u8>> {
    // As few shards as fit, all of the same length, the last filled up with zeros.
    let count = piece.len().div_ceil(room - HEAD).max(1);
    let length = piece.len().div_ceil(count).max(1);
    let blocks = count.div_ceil(BLOCK);
    let mut datagrams = Vec::with_capacity(count);
    let mut before = 0;
    for block in 0..blocks {
        let k = count / blocks + usize::from(block < count % blocks);
        let m = spares_needed(k, loss).max((k as f64 * least) as usize);
        let data = piece.get(before * length..).unwrap_or_default().chunks(length).take(k);
        for index in 0..k + m {
            // Leave room for the WebTransport session byte when QUIC takes ownership.
            let mut datagram = Vec::with_capacity(1 + HEAD + length);
            datagram.push(ws::VIDEO);
            datagram.extend(number.to_be_bytes());
            datagram.extend(&(piece.len() as u32).to_be_bytes()[1..]);
            datagram.extend((before as u16).to_be_bytes());
            datagram.extend([k as u8, m as u8, index as u8]);
            if index < k {
                datagram.extend_from_slice(data.clone().nth(index).unwrap_or_default());
            }
            datagram.resize(HEAD + length, 0);
            if index >= k {
                for (i, shard) in data.clone().enumerate() {
                    add(&mut datagram[HEAD..], shard, factor(index - k, i));
                }
            }
            datagrams.push(datagram);
        }
        before += k;
    }
    // Spread consecutive losses across blocks. Keep probes in block order for periodic drops.
    if blocks > 1 && least == 0.0 {
        datagrams.sort_by_key(|packet| packet[HEAD - 1]);
    }
    datagrams
}

/// The index high bit is free (at most 64 originals and 64 spares). Only clients
/// advertising pairedRepair understand this variant of the first spare.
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
                let scale = &FIELD.0[FIELD.1[rows[col][col] as usize] as usize];
                let (above, rest) = rows.split_at_mut(col);
                let (pivot, below) = rest.split_first_mut()?;
                for byte in &mut *pivot {
                    *byte = scale[*byte as usize];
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
    fn the_field_multiplies_and_inverts() {
        assert_eq!(FIELD.0[2][0x80], 0x1D, "2 * x^7 wraps around by the polynomial");
        for element in 1..=255u8 {
            assert_eq!(FIELD.0[element as usize][FIELD.1[element as usize] as usize], 1);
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
        let needed = |loss: f64| [1, 5, 20, 64].map(|k| spares_needed(k, loss));
        assert_eq!(needed(0.0), [1, 1, 1, 1]);
        assert_eq!(needed(0.01), [1, 2, 3, 5]);
        assert_eq!(needed(0.05), [3, 4, 7, 12]);
        assert_eq!(needed(0.9), needed(0.5), "a link that loses more than half is beyond spares");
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
