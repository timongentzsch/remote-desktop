//! Something large the client sends, such as an image it copied: a header says its size, then it comes in pieces
//! of under 64 kB, each a message of its own. A new header drops what is left of the one before.

#[derive(Default)]
pub struct Incoming {
    /// How many bytes are announced, 0 while nothing is under way, and those that came so far.
    expected: usize,
    bytes: Vec<u8>,
}

impl Incoming {
    /// Expects `size` bytes, if that is no more than `limit`; otherwise the pieces that follow are ignored.
    pub fn begin(&mut self, size: usize, limit: usize) {
        self.expected = if size <= limit { size } else { 0 };
        self.bytes = Vec::with_capacity(self.expected);
    }

    /// Takes the next piece, and gives back all the bytes once the last has come. Pieces beyond what was announced,
    /// or with nothing announced, are ignored.
    pub fn add(&mut self, piece: &[u8]) -> Option<Vec<u8>> {
        if self.bytes.len() + piece.len() > self.expected {
            self.expected = 0;
            return None;
        }
        self.bytes.extend_from_slice(piece);
        (self.bytes.len() == self.expected).then(|| {
            self.expected = 0;
            std::mem::take(&mut self.bytes)
        })
    }
}

/// `bytes` cut into the messages that carry them, each beginning with `tag`.
pub fn pieces(tag: u8, bytes: &[u8]) -> impl Iterator<Item = Vec<u8>> + '_ {
    bytes.chunks(PIECE).map(move |chunk| [&[tag], chunk].concat())
}

/// How much one piece carries, so that it stays under the 64 kB the host takes in one message (ws.rs).
pub const PIECE: usize = 60_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_join_up_to_what_was_announced() {
        let mut incoming = Incoming::default();
        incoming.begin(5, 10);
        assert_eq!(incoming.add(b"ab"), None);
        assert_eq!(incoming.add(b"cde"), Some(b"abcde".to_vec()));
        assert_eq!(incoming.add(b"f"), None, "nothing is under way after the last piece");
    }

    #[test]
    fn a_new_header_drops_the_old_and_too_much_is_refused() {
        let mut incoming = Incoming::default();
        incoming.begin(4, 10);
        assert_eq!(incoming.add(b"ab"), None);
        incoming.begin(2, 10);
        assert_eq!(incoming.add(b"xy"), Some(b"xy".to_vec()));
        incoming.begin(11, 10);
        assert_eq!(incoming.add(b"a"), None, "larger than the limit");
        incoming.begin(2, 10);
        assert_eq!(incoming.add(b"abc"), None, "more than announced");
        assert_eq!(incoming.add(b"ab"), None, "and the rest of it too");
    }

    #[test]
    fn pieces_carry_their_tag_and_stay_small() {
        let bytes = vec![7; PIECE * 2 + 1];
        let cut: Vec<_> = pieces(10, &bytes).collect();
        assert_eq!(cut.len(), 3);
        assert!(cut.iter().all(|piece| piece[0] == 10 && piece.len() <= PIECE + 1));
        assert_eq!(cut.iter().map(|piece| piece.len() - 1).sum::<usize>(), bytes.len());
    }
}
