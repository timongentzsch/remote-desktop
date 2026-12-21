//! Screen capture on KDE. KWin, KDE's compositor, casts an output to a PipeWire stream when asked through its
//! own Wayland protocol (see kwin.rs). Plasma before 6.8 only lets programs use that protocol whose desktop file
//! declares it, which is why `install` writes one.

use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

use super::pipewire;
use crate::platform::linux::compositor::{self, bind, lost};
use crate::platform::linux::kwin::{Cast, POINTER_EMBEDDED, POINTER_METADATA};
use crate::stream::Stream;

pub fn run(mut stream: Stream) -> Result<(), String> {
    while stream.wanted() {
        let (_connection, globals, mut events) = compositor::connect::<Cast>()?;
        let queue = events.handle();
        let output = compositor::output(&globals, &queue, &stream)?;
        let screencast: ZkdeScreencastUnstableV1 = bind(&globals, &queue)?;
        let pointer = if stream.settings.cursor { POINTER_EMBEDDED } else { POINTER_METADATA };
        // The cast lasts as long as this object and the connection it belongs to.
        let _cast = screencast.stream_output(&output, pointer, &queue, ());

        let mut said = Cast::default();
        while said.node.is_none() && said.failed.is_none() {
            events.blocking_dispatch(&mut said).map_err(lost)?;
        }
        match (said.node, said.failed) {
            (Some(node), _) => match pipewire::run(node, stream, "KDE", None)? {
                Some(next) => stream = next,
                None => return Ok(()),
            },
            (None, reason) => return Err(format!("KDE refused the screen cast: {}", reason.unwrap_or_default())),
        }
    }
    Ok(())
}
