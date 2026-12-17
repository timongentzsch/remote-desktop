//! A TLS connection that one thread can read while another writes.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::{ServerConfig, ServerConnection};

/// One client's encrypted connection. A reader thread and a writer thread share it: the TLS state is locked only
/// while bytes are encrypted or decrypted, never while waiting on the network, so neither holds the other up.
pub struct Connection {
    tls: Mutex<ServerConnection>,
    socket: TcpStream,
    /// Set when reading produced a TLS-level reply that the writer still has to send.
    reply_pending: AtomicBool,
}

impl Connection {
    /// Does the TLS handshake. The client gets `patience` for it, and then for each wait in `read`.
    pub fn accept(configuration: &Arc<ServerConfig>, mut socket: TcpStream, patience: Duration) -> io::Result<Self> {
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(patience))?;
        #[cfg(unix)]
        crate::platform::tcp::limit_unsent(&socket);
        let mut tls = ServerConnection::new(configuration.clone()).map_err(io::Error::other)?;
        tls.set_buffer_limit(None); // `write` hands everything to the socket right away
        while tls.is_handshaking() {
            tls.complete_io(&mut socket)?;
        }
        while tls.wants_write() {
            tls.write_tls(&mut socket)?;
        }
        Ok(Self { tls: Mutex::new(tls), socket, reply_pending: AtomicBool::new(false) })
    }

    #[cfg(target_os = "linux")]
    pub fn congestion(&self) -> crate::platform::tcp::Congestion<'_> {
        crate::platform::tcp::Congestion::new(&self.socket)
    }

    /// Changes how long `read` waits for the client to send something.
    pub fn set_patience(&self, patience: Duration) {
        let _ = self.socket.set_read_timeout(Some(patience));
    }

    /// Encrypts and sends `slices`. Only one thread may write at a time; an empty slice just sends pending replies.
    pub fn write_slices(&self, slices: &[&[u8]]) -> io::Result<()> {
        let total: usize = slices.iter().map(|slice| slice.len()).sum();
        let mut wire = Vec::with_capacity(total + 256);
        {
            let mut tls = self.tls.lock().unwrap();
            for slice in slices {
                tls.writer().write_all(slice)?;
            }
            while tls.wants_write() {
                tls.write_tls(&mut wire)?;
            }
        }
        (&self.socket).write_all(&wire)
    }

    pub fn write(&self, bytes: &[u8]) -> io::Result<()> {
        self.write_slices(&[bytes])
    }

    /// Whether a TLS-level reply is waiting for the writer; asking clears the flag.
    pub fn take_reply_pending(&self) -> bool {
        self.reply_pending.swap(false, Ordering::Relaxed)
    }

    pub fn close(&self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

impl Read for &Connection {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.tls.lock().unwrap().reader().read(buffer) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            // Nothing decrypted is left: wait for the network without holding the lock the writer needs. A wait
            // longer than the patience fails (WouldBlock on Unix, TimedOut on Windows).
            self.socket.peek(&mut [0])?;
            let mut tls = self.tls.lock().unwrap();
            if tls.read_tls(&mut &self.socket)? == 0 {
                return Ok(0);
            }
            tls.process_new_packets().map_err(io::Error::other)?;
            if tls.wants_write() {
                self.reply_pending.store(true, Ordering::Relaxed);
            }
        }
    }
}
