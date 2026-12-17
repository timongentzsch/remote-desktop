//! Native clients can consume the host's video alongside ordinary MCP calls.
//! The video response has no input channel. It belongs to one explicit browser grant.
use super::{Access, Connection, Host, snapshot};
use crate::capture::{Output, Settings, Shared};
use crate::server::empty_response;
use crate::{
    platform,
    session::login::{CURSOR_PAINTED, Login},
};
use serde_json::{Value, json};
use std::io::{self, Read};
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

pub const LIVE: &str = "/mcp/live";
const POLL: Duration = Duration::from_millis(250);
const FPS: u32 = 15;
const KBPS: u32 = 2000;
const TYPE: &str = "video/x-flv";

pub fn capability() -> Value {
    json!({"desktopVideo":{"path":LIVE,"method":"POST","body":{},"mimeType":TYPE,"codec":"h264"}})
}

impl Access {
    pub(super) fn settings(&self) -> Settings {
        let mut settings = Login::read(&json!({
            "screen":self.screen.name,"cursor":CURSOR_PAINTED,"size":"host",
            "chroma":"420","fps":FPS,"bitrate":KBPS
        }))
        .settings;
        settings.longest = Some(snapshot::LONG_EDGE);
        settings
    }

    pub(super) fn capture_state(&self, snapshot: Option<snapshot::Request>) -> Arc<Shared> {
        Arc::new(Shared { granted_screen: Some(self.screen.clone()), snapshot, ..Shared::default() })
    }

    pub fn stream(self: &Arc<Self>, host: &Arc<Host>, connection: &Arc<Connection>) -> io::Result<()> {
        let Some(live) = &self.live else { return connection.write(&empty_response("403 Forbidden")) };
        let Ok(_only) = live.try_lock() else { return connection.write(&empty_response("409 Conflict")) };
        if self.check(host).is_err() {
            return connection.write(&empty_response("403 Forbidden"));
        }
        let _viewer = host.viewers.clone();
        connection.write(
            format!("HTTP/1.1 200 OK\r\nContent-Type: {TYPE}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )?;
        connection.set_patience(POLL);
        let shared = self.capture_state(None);
        let (access, output, desktop) = (self.clone(), connection.clone(), host.clone());
        let send = Box::new(move |event: Output| match event {
            Output::Video(tag, _) => access.check(&desktop).is_ok() && output.write(&tag).is_ok(),
            _ => true,
        });
        // No frame queue. A slow reader backpressures capture. Watch the socket
        // separately so an idle desktop or blocked writer cannot outlive its grant.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut reader = &**connection;
                while self.active.load(Ordering::Acquire) && host.files.load(Ordering::Relaxed) {
                    match reader.read(&mut [0]) {
                        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                        _ => break,
                    }
                }
                shared.stop.store(true, Ordering::Release);
                connection.close();
            });
            let _ = platform::capture(self.settings(), shared.clone(), send);
            connection.close();
        });
        Ok(())
    }
}
