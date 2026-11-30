//! A virtual output of KWin, KDE's compositor, at the size of the client's window: KWin makes one for as long as
//! a screen cast asks for it (`stream_virtual_output`), so the host asks for one on a connection of its own and
//! keeps it, while the capture streams it by name as any other output. KWin names it itself ("Virtual-" and the
//! name asked for), so it is found among the outputs that are new. On a real desktop (KWin's DRM backend) the
//! output's mode is the size asked for, in pixels, at the scale asked for; it takes a mode of another size later,
//! as on a resize. KWin's virtual backend, which the tests run, makes it 1920x1080 whatever is asked. The machine's own
//! outputs are switched off meanwhile, and on again when it goes. All but the asking is done through
//! `kscreen-doctor`, Plasma's tool for its screens.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_stream_unstable_v1::{
    self as cast, ZkdeScreencastStreamUnstableV1,
};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

use super::wait_for;
use crate::platform::linux::{compositor, hyprland};
use crate::screen::{self, Window};

/// The name the output is asked for by.
const NAME: &str = crate::NAME;
/// How long KWin may take to make the output and switch the others off.
const APPEARING: Duration = Duration::from_secs(3);
/// How often the connection that keeps the output looks whether it is still wanted.
const LOOK: Duration = Duration::from_millis(250);
/// The pointer is drawn by the capture's own cast; this one is never watched.
const POINTER_METADATA: u32 = 4;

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
        let new = |screens: Vec<screen::Screen>| screens.into_iter().find(|screen| !own.contains(&screen.name));
        if !wait_for(APPEARING, || new(screen::list()).is_some()) {
            return Err("KWin's virtual screen did not appear".into());
        }
        made.name = new(screen::list()).map(|screen| screen.name).unwrap_or_default();
        std::fs::write(marker(), own.join("\n")).map_err(|error| format!("cannot note the virtual screen: {error}"))?;
        made.resize(window)?;
        kscreen(&own.iter().map(|name| format!("output.{name}.disable")).collect::<Vec<_>>())?;
        let alone = wait_for(APPEARING, || {
            let screens = screen::list();
            screens.len() == 1 && screens[0].name == made.name && (screens[0].x, screens[0].y) == (0, 0)
        });
        if !alone {
            return Err("the machine's own screens did not go off".into());
        }
        Ok(made)
    }
}

impl Output {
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
        while !state.created && state.failed.is_none() {
            compositor::turn(&mut events, &mut state, None, LOOK)?;
        }
        if let Some(reason) = state.failed {
            return Err(format!("KWin made no virtual screen: {reason}"));
        }
        let _ = said.send(Ok(()));
        while !stop.load(Ordering::Relaxed) && state.failed.is_none() {
            compositor::turn(&mut events, &mut state, None, LOOK)?;
        }
        Ok(())
    })();
    if let Err(reason) = made {
        let _ = said.send(Err(reason));
    }
}

/// Brings the machine's screens back if a host ended with a virtual screen up, as one that crashed would. The
/// virtual one went with that host's connection.
pub fn restore_leftover() {
    if marker().exists() {
        restore();
    }
}

fn restore() {
    let noted = std::fs::read_to_string(marker()).unwrap_or_default();
    let enable: Vec<String> = noted.lines().map(|name| format!("output.{name}.enable")).collect();
    if !enable.is_empty()
        && let Err(error) = kscreen(&enable)
    {
        warn!("could not bring the screens back: {error}");
    }
    let _ = std::fs::remove_file(marker());
}

/// Notes the machine's screens that are switched off, one a line.
fn marker() -> PathBuf {
    hyprland::marker("remote-desktop-kde-screen")
}

/// Applies `settings` at once, as kscreen-doctor asks of them.
fn kscreen(settings: &[String]) -> Result<(), String> {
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

/// What KWin has said about the cast that keeps the output.
#[derive(Default)]
struct Cast {
    created: bool,
    failed: Option<String>,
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
            cast::Event::Created { .. } => state.created = true,
            cast::Event::Failed { error } => state.failed = Some(error),
            cast::Event::Closed => state.failed = Some("it was closed".into()),
            _ => {}
        }
    }
}

compositor::ignore_registry!(Cast);

delegate_noop!(Cast: ZkdeScreencastUnstableV1);
