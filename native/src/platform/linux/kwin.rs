//! KWin, KDE's compositor: its screen-cast protocol, through which the capture streams an output
//! (capture/kwin.rs) and a virtual output is made (virtual_screen/kwin.rs), and `kscreen-doctor`, Plasma's tool
//! for its screens.

use std::process::Command;

use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_stream_unstable_v1::{
    self as cast, ZkdeScreencastStreamUnstableV1,
};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

use super::compositor;

/// The protocol's name, by which a compositor announces it.
pub const PROTOCOL: &str = "zkde_screencast_unstable_v1";
/// KWin's pointer modes: painted into the picture, or left out of it and its shape told beside it.
pub const POINTER_EMBEDDED: u32 = 2;
pub const POINTER_METADATA: u32 = 4;

/// Whether the desktop is KDE's, as the protocol says.
pub fn offered() -> bool {
    compositor::protocols().is_ok_and(|offered| offered.iter().any(|name| name == PROTOCOL))
}

/// What KWin has said about a cast so far: its PipeWire node once it is made, or why it is not.
#[derive(Default)]
pub struct Cast {
    pub node: Option<u32>,
    pub failed: Option<String>,
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for Cast {
    fn event(
        state: &mut Self,
        _: &ZkdeScreencastStreamUnstableV1,
        event: cast::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            cast::Event::Created { node } => state.node = Some(node),
            cast::Event::Failed { error } => state.failed = Some(error),
            cast::Event::Closed => state.failed = Some("it was closed".into()),
            _ => {}
        }
    }
}

compositor::ignore_registry!(Cast);

delegate_noop!(Cast: ZkdeScreencastUnstableV1);
delegate_noop!(Cast: ignore WlOutput);

/// Applies `settings` to the screens at once, as kscreen-doctor asks of them.
pub fn kscreen(settings: &[String]) -> Result<(), String> {
    let output = Command::new("kscreen-doctor")
        .args(settings)
        .output()
        .map_err(|error| format!("cannot run kscreen-doctor: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("kscreen-doctor {}: {}", settings.join(" "), String::from_utf8_lossy(&output.stderr).trim()))
    }
}
