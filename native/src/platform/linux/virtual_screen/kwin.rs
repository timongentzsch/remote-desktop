//! A virtual output of KWin, KDE's compositor, at the size of the client's window: KWin makes one for as long as
//! a screen cast asks for it (`stream_virtual_output`), so the host asks for one on a connection of its own and
//! keeps it, while the capture streams it by name as any other output. KWin names it itself ("Virtual-" and the
//! name asked for), so it is found among the outputs that are new. On a real desktop (KWin's DRM backend) the
//! output's mode is the size asked for, in pixels, at the scale asked for; it takes a mode of another size later,
//! as on a resize. KWin's virtual backend, which the tests run, makes it 1920x1080 whatever is asked. The
//! machine's own outputs are switched off meanwhile, and on again when it goes, through `kscreen-doctor`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

use super::{APPEARING, shown_alone};
use crate::platform::linux::kwin::{Cast, POINTER_METADATA, kscreen};
use crate::platform::linux::{Note, compositor, wait_for};
use crate::screen::{self, Window};

/// The name the output is asked for by.
const NAME: &str = crate::NAME;
/// Notes the machine's screens that are switched off, one a line.
const NOTE: Note = Note("remote-desktop-kde-screen");
/// How often the connection that keeps the output looks whether it is still wanted.
const LOOK: Duration = Duration::from_millis(250);

/// The output while it is there. Dropping it brings the machine's own screens back.
pub struct Output {
    name: String,
    fps: u32,
    stop: Arc<AtomicBool>,
    keeper: Option<JoinHandle<()>>,
}

impl Output {
    /// Makes the output for `window` at `fps` frames a second and switches the machine's own screens off.
    pub fn create(window: Window, fps: u32) -> Result<Self, String> {
        let own: Vec<String> = screen::list().into_iter().map(|screen| screen.name).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let (said, heard) = mpsc::channel();
        let keeper = thread::spawn({
            let stop = stop.clone();
            move || keep(window, &stop, &said)
        });
        // From here on, dropping it undoes what was done, also after a failure halfway.
        let mut made = Self { name: String::new(), fps, stop, keeper: Some(keeper) };
        heard.recv_timeout(APPEARING).map_err(|_| "KWin made no virtual screen".to_string())??;
        let appeared = wait_for(APPEARING, || {
            let new = screen::list().into_iter().find(|screen| !own.contains(&screen.name));
            new.map(|screen| made.name = screen.name).is_some()
        });
        if !appeared {
            return Err("KWin's virtual screen did not appear".into());
        }
        NOTE.write(&own.join("\n"))?;
        made.resize(window)?;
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
        kscreen(&[
            format!("output.{name}.addCustomMode.{width}.{height}.{}.full", fps * 1000),
            format!("output.{name}.mode.{width}x{height}@{fps}"),
            format!("output.{name}.scale.{}", window.scale()),
            format!("output.{name}.position.0,0"),
        ])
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
        let _cast =
            screencast.stream_virtual_output(NAME.into(), width, height, window.scale(), POINTER_METADATA, &queue, ());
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
