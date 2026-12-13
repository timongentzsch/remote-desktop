//! A virtual output of KWin, KDE's compositor, at the size of the client's window: KWin makes one for as long as
//! a screen cast asks for it (`stream_virtual_output`), so the host asks for one on a connection of its own and
//! keeps it, while the capture streams it by name as any other output. Verify the virtual output and its
//! logical size before switching off the machine's own screens through `kscreen-doctor`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

use super::{APPEARING, shown_alone};
use crate::platform::linux::kwin::{Cast, POINTER_METADATA, kscreen};
use crate::platform::linux::{Note, compositor, wait_for};
use crate::screen::{self, Screen, Window};

/// The name the output is asked for by.
const NAME: &str = crate::NAME;
/// Notes the machine's screens that are switched off, one a line.
const NOTE: Note = Note("remote-desktop-kde-screen");
/// How often the connection that keeps the output looks whether it is still wanted.
const LOOK: Duration = Duration::from_millis(250);

// Both KWin's DRM and virtual backends prefix the requested name. A monitor
// plugged in while we wait must never become the target of our mode changes.
fn appeared(name: &str, own: &[String], screens: &[Screen]) -> bool {
    screens.iter().any(|s| s.name == name) && screens.iter().all(|s| s.name == name || own.contains(&s.name))
}

/// The output while it is there. Dropping it brings the machine's own screens back.
pub struct Output {
    name: String,
    fps: u32,
    stop: Arc<AtomicBool>,
    keeper: Option<JoinHandle<()>>,
}

impl Output {
    pub fn create(window: Window, fps: u32) -> Result<Self, String> {
        let own: Vec<_> = crate::platform::screens()?.into_iter().map(|screen| screen.name).collect();
        let name = format!("Virtual-{NAME}");
        if own.contains(&name) {
            return Err(format!("KWin already has a screen named {name}"));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (said, heard) = mpsc::channel();
        let keeper = thread::spawn({
            let stop = stop.clone();
            move || keep(window, &stop, &said)
        });
        // From here on, dropping it undoes what was done, also after a failure halfway.
        let made = Self { name, fps, stop, keeper: Some(keeper) };
        heard.recv_timeout(APPEARING).map_err(|_| "KWin made no virtual screen".to_string())??;
        if !wait_for(APPEARING, || appeared(&made.name, &own, &screen::list())) {
            return Err("KWin's virtual screen did not appear".into());
        }
        made.resize(window)?;
        NOTE.write(&own.join("\n"))?;
        kscreen(&own.iter().map(|name| format!("output.{name}.disable")).collect::<Vec<_>>())?;
        shown_alone(&made.name, None)?;
        Ok(made)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Gives the screen the size of the client's window as it is now: a mode of that size, made for it.
    pub fn resize(&self, window: Window) -> Result<(), String> {
        let ((width, height), (name, fps)) = (window.pixels(), (&self.name, self.fps));
        let settings = [
            format!("output.{name}.mode.{width}x{height}@{fps}"),
            format!("output.{name}.scale.{}", window.scale()),
            format!("output.{name}.position.0,0"),
        ];
        // kscreen-doctor resolves modes from its initial snapshot. A new custom
        // mode becomes selectable only after the change has been applied.
        if kscreen(&settings).is_err() {
            kscreen(&[format!("output.{name}.addCustomMode.{width}.{height}.{}.full", fps * 1000)])?;
            kscreen(&settings)?;
        }
        let size = window.size();
        if !wait_for(APPEARING, || screen::list().iter().any(|s| s.name == *name && (s.width, s.height) == size)) {
            return Err(format!("KWin did not apply {width}x{height} to {name}"));
        }
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.join();
        }
        restore();
    }
}

/// Asks KWin for the output and keeps it until `stop`, saying through `said` whether it was made.
fn keep(window: Window, stop: &AtomicBool, said: &mpsc::Sender<Result<(), String>>) {
    let made = (|| {
        let (_connection, globals, mut events) = compositor::connect::<Cast>()?;
        let queue = events.handle();
        let screencast: ZkdeScreencastUnstableV1 = compositor::bind_versions(&globals, &queue, 2..=4)?;
        let (width, height) = window.pixels();
        let (width, height) = (width as i32, height as i32);
        // Some KWin backends multiply these pixels by the initial scale.
        // Request the physical mode once and apply the desktop scale in resize.
        let _cast = screencast.stream_virtual_output(NAME.into(), width, height, 1.0, POINTER_METADATA, &queue, ());
        let mut state = Cast::default();
        let going = |state: &Cast| !stop.load(Ordering::Relaxed) && state.failed.is_none();
        while going(&state) && state.node.is_none() {
            compositor::turn(&mut events, &mut state, None, LOOK)?;
        }
        if let Some(reason) = state.failed.take() {
            return Err(format!("KWin made no virtual screen: {reason}"));
        }
        let _ = said.send(Ok(()));
        while going(&state) {
            compositor::turn(&mut events, &mut state, None, LOOK)?;
        }
        Ok(())
    })();
    if let Err(reason) = made {
        let _ = said.send(Err(reason));
    }
}

/// Switches the screens noted as switched off back on: when the output goes, and at the start of a host after
/// one that ended with an output up, as one that crashed would, whose output went with its connection.
pub fn restore() {
    let Some(noted) = NOTE.read() else { return };
    let enable: Vec<String> = noted.lines().map(|name| format!("output.{name}.enable")).collect();
    if !enable.is_empty()
        && let Err(error) = kscreen(&enable)
    {
        warn!("could not bring the screens back: {error}");
    }
    NOTE.remove();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hotplug_is_not_the_requested_virtual_screen() {
        let screen = |name: &str| Screen { name: name.into(), x: 0, y: 0, width: 1920, height: 1080 };
        let own = ["DP-1".into()];
        let name = format!("Virtual-{NAME}");
        assert!(!appeared(&name, &own, &[screen("DP-1"), screen("DP-2")]));
        assert!(!appeared(&name, &own, &[screen("DP-2"), screen(&name)]));
        assert!(appeared(&name, &own, &[screen("DP-1"), screen(&name)]));
    }
}
