//! Bound unsent TCP data on Unix and prefer BBR on Linux.

#[cfg(unix)]
use std::net::TcpStream;
#[cfg(unix)]
use std::os::fd::AsRawFd;

/// Without a limit a slow connection can buffer seconds of stale video in the kernel.
/// Prefer BBR once at connect time rather than thrashing between congestion controllers mid-stream.
#[cfg(unix)]
pub fn limit_unsent(socket: &TcpStream) {
    #[cfg(target_os = "linux")]
    use libc::TCP_NOTSENT_LOWAT;
    #[cfg(target_os = "macos")]
    const TCP_NOTSENT_LOWAT: libc::c_int = 0x201; // <netinet/tcp.h>
    const LIMIT: i32 = 16 * 1024;
    set(socket, TCP_NOTSENT_LOWAT, &LIMIT.to_ne_bytes());
    #[cfg(target_os = "linux")]
    {
        set(socket, libc::TCP_CONGESTION, b"bbr");
        set(socket, libc::TCP_QUICKACK, &1i32.to_ne_bytes());
    }
}

/// If a socket option isn't supported, keep the kernel default.
#[cfg(unix)]
fn set(socket: &TcpStream, option: libc::c_int, value: &[u8]) {
    unsafe { libc::setsockopt(socket.as_raw_fd(), libc::IPPROTO_TCP, option, value.as_ptr().cast(), value.len() as _) };
}
