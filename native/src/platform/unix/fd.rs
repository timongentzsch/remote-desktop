//! Waiting on file descriptors, and waking a thread that waits on one: `poll` and a socket pair, which every Unix has.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Waits until one of `fds` can be read, for up to `limit` or else for good, and says which can. A negative
/// one is skipped.
pub fn wait_readable<const N: usize>(fds: [RawFd; N], limit: Option<Duration>) -> [bool; N] {
    let mut polled = fds.map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    let millis = limit.map_or(-1, crate::platform::poll_millis);
    unsafe { libc::poll(polled.as_mut_ptr(), N as libc::nfds_t, millis) };
    polled.map(|polled| polled.revents != 0)
}

/// A socket pair whose end one thread makes readable to wake another waiting on it (see `wait_readable`).
pub struct Waker {
    read: UnixStream,
    write: UnixStream,
}

impl Waker {
    pub fn new() -> io::Result<Self> {
        let (read, write) = UnixStream::pair()?;
        read.set_nonblocking(true)?;
        write.set_nonblocking(true)?;
        Ok(Self { read, write })
    }

    /// Makes it readable until `settle` is called. A full buffer is as readable as it gets.
    pub fn wake(&self) {
        let _ = (&self.write).write(&[1]);
    }

    /// Waits until `socket` can be read or `wake` is called, for up to `limit`, and takes back every `wake`.
    pub fn wait(&self, socket: &impl AsRawFd, limit: Duration) {
        wait_readable([socket.as_raw_fd(), self.fd()], Some(limit));
        self.settle();
    }

    /// Takes back every `wake` so far.
    pub fn settle(&self) {
        let mut drained = [0u8; 64];
        while matches!((&self.read).read(&mut drained), Ok(1..)) {}
    }

    pub fn fd(&self) -> RawFd {
        self.read.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_waker_wakes_until_it_settles() {
        let waker = Waker::new().unwrap();
        let quick = Some(Duration::ZERO);
        assert_eq!(wait_readable([waker.fd()], quick), [false]);
        waker.wake();
        waker.wake();
        assert_eq!(wait_readable([waker.fd(), -1], quick), [true, false]);
        waker.settle();
        assert_eq!(wait_readable([waker.fd()], quick), [false]);
    }
}
