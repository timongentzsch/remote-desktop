//! Keys and buttons come over the WebSocket and, where there is a link, over UDP too, whichever is quicker. They
//! count in the order the client sent them, among its other messages that change something: text before Enter,
//! a copied text before Ctrl+V.

use std::collections::VecDeque;

pub type Key = (u16, bool);

/// The client's messages that may be overtaken: they say how things are, or have a count of their own.
/// client/settings.js has the same list.
pub fn counts(kind: Option<&str>) -> bool {
    !matches!(kind, Some("ping" | "decode" | "display" | "move" | "refresh" | "udp"))
}

#[derive(Default)]
pub struct Order {
    /// How many messages that count were read from the WebSocket.
    read: u32,
    /// The keys right after those that came over UDP and are done.
    early: VecDeque<Key>,
}

impl Order {
    /// Whether the key that is number `place` of the messages is next. It is then taken as done.
    pub fn early(&mut self, place: u32, key: Key) -> bool {
        let next = place == self.read.wrapping_add(self.early.len() as u32 + 1);
        if next {
            self.early.push_back(key);
        }
        next
    }

    /// The next message was read from the WebSocket, a `key` or something else: whether it is still to be done.
    pub fn read(&mut self, key: Option<Key>) -> bool {
        self.read = self.read.wrapping_add(1);
        match self.early.pop_front() {
            Some(done) => key != Some(done),
            None => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOWN: Key = (30, true);
    const UP: Key = (30, false);

    #[test]
    fn a_key_is_done_once_whichever_way_is_quicker() {
        let mut order = Order::default();
        assert!(order.early(1, DOWN) && order.early(2, UP));
        assert!(!order.early(1, DOWN) && !order.early(2, UP), "a copy of a datagram");
        assert!(!order.read(Some(DOWN)) && !order.read(Some(UP)));
        assert!(order.read(Some(DOWN)));
        assert!(!order.early(3, DOWN), "the WebSocket was quicker");
    }

    #[test]
    fn a_key_waits_for_what_was_sent_before_it() {
        let mut order = Order::default();
        assert!(!order.early(2, DOWN), "a text or a lost key is on its way");
        assert!(order.read(None));
        assert!(order.early(2, DOWN));
        assert!(!order.early(4, DOWN), "the release was lost");
        assert!(!order.read(Some(DOWN)) && order.read(Some(UP)) && order.read(Some(DOWN)));
    }
}
