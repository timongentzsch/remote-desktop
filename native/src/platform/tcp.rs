//! Bound unsent TCP data on Unix and choose congestion control on Linux.

#[cfg(unix)]
use std::net::TcpStream;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::time::Instant;
#[cfg(any(target_os = "linux", test))]
use std::{ffi::CStr, time::Duration};

/// Without a limit a slow connection can buffer seconds of stale video in the kernel.
#[cfg(unix)]
pub fn limit_unsent(socket: &TcpStream) {
    #[cfg(target_os = "linux")]
    use libc::TCP_NOTSENT_LOWAT;
    #[cfg(target_os = "macos")]
    const TCP_NOTSENT_LOWAT: libc::c_int = 0x201; // <netinet/tcp.h>
    const LIMIT: i32 = 16 * 1024;
    set(socket, TCP_NOTSENT_LOWAT, &LIMIT.to_ne_bytes());
}

/// If a socket option isn't supported, keep the kernel default.
#[cfg(unix)]
fn set(socket: &TcpStream, option: libc::c_int, value: &[u8]) {
    unsafe { libc::setsockopt(socket.as_raw_fd(), libc::IPPROTO_TCP, option, value.as_ptr().cast(), value.len() as _) };
}

/// BBR handles losses well, but its periodic RTT probes can stall a busy stream.
/// Prefer Cubic on longer paths once retransmissions stop.
#[cfg(any(target_os = "linux", test))]
fn suited(round_trip: Duration, calm: Duration) -> &'static CStr {
    const NEAR: Duration = Duration::from_millis(5);
    const CALM: Duration = Duration::from_secs(8);
    if round_trip < NEAR || calm < CALM { c"bbr" } else { c"cubic" }
}

#[cfg(target_os = "linux")]
pub struct Congestion<'a> {
    socket: &'a TcpStream,
    control: Option<&'static CStr>,
    reviewed: Instant,
    retransmitted: u32,
    lost: Instant,
}

#[cfg(target_os = "linux")]
impl<'a> Congestion<'a> {
    pub fn new(socket: &'a TcpStream) -> Self {
        let now = Instant::now();
        Self { socket, control: None, reviewed: now, retransmitted: 0, lost: now }
    }

    pub fn review(&mut self, now: Instant) {
        const REVIEW: Duration = Duration::from_secs(1);
        if now.duration_since(self.reviewed) < REVIEW {
            return;
        }
        self.reviewed = now;
        let mut info = std::mem::MaybeUninit::<libc::tcp_info>::zeroed();
        let mut size = size_of::<libc::tcp_info>() as libc::socklen_t;
        let read = unsafe {
            libc::getsockopt(
                self.socket.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                info.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if read != 0 {
            return;
        }
        let info = unsafe { info.assume_init() };
        if info.tcpi_total_retrans != self.retransmitted {
            (self.retransmitted, self.lost) = (info.tcpi_total_retrans, now);
        }
        let control = suited(Duration::from_micros(info.tcpi_rtt.into()), now.duration_since(self.lost));
        if Some(control) != self.control {
            self.control = Some(control);
            set(self.socket, libc::TCP_CONGESTION, control.to_bytes());
        }
    }
}

#[test]
fn each_path_gets_the_congestion_control_that_suits_it() {
    let (near, far) = (Duration::from_millis(2), Duration::from_millis(30));
    assert_eq!(suited(near, Duration::from_secs(8)), c"bbr");
    assert_eq!(suited(far, Duration::from_secs(8)), c"cubic");
    assert_eq!(suited(far, Duration::from_secs(7)), c"bbr");
}
