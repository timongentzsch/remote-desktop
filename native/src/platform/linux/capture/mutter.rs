//! Screen capture on GNOME. Mutter is asked to cast the chosen monitor and delivers the pictures as a
//! PipeWire stream. For a client with a screen of its own, it casts a virtual monitor instead, which it makes
//! for the cast at the size the stream asks for; the machine's own monitors are then switched off.

use std::sync::Arc;
use std::time::Duration;

use super::pipewire;
use crate::platform::linux::display_config::{self, Area, Arrangement};
use crate::platform::linux::gnome::{self, Service};
use crate::screen::{self, Layout, Window};
use crate::stream::Stream;

/// How long GNOME may take to start the screen cast it was asked for.
const STARTING: Duration = Duration::from_secs(5);

const SERVICE: &str = "org.gnome.Mutter.ScreenCast";
const SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";
/// Mutter's cursor modes: left out of the picture, or painted into it.
const CURSOR_EMBEDDED: u32 = 1;
/// Not in the picture, but its shape told beside it, for the client to draw.
const CURSOR_METADATA: u32 = 2;

/// Captures the chosen monitor until the stream is no longer wanted or GNOME ends the cast.
pub fn run(stream: Stream) -> Result<(), String> {
    let unavailable = "this desktop offers no screen capture this program knows: it needs a Wayland capture protocol, GNOME, KDE or X11";
    let mut mutter = Service::connect(SERVICE).map_err(|_| unavailable)?;
    let session = mutter
        .call("/org/gnome/Mutter/ScreenCast", SERVICE, "CreateSession", &[gnome::options(Vec::new())])
        .map_err(|_| unavailable)?;
    let session = gnome::path(&session)?;
    let cursor = if stream.settings.cursor { CURSOR_EMBEDDED } else { CURSOR_METADATA };
    let made = match stream.settings.virtual_window {
        // The virtual monitor counts as one of the machine's, not as a remote one beside them.
        Some(window) => {
            let before = display_config::current()?;
            let options = vec![("cursor-mode", cursor.into()), ("is-platform", true.into())];
            mutter.call(&session, SESSION, "RecordVirtual", &[gnome::options(options)])?;
            Some((window, before))
        }
        // Mutter knows a monitor by the name of its connector, which is the name its output goes by. An empty
        // name stands for the primary monitor.
        None => {
            let screens = screen::list();
            let connector =
                screen::choose(&screens, stream.settings.screen.as_deref()).map_or("", |screen| &screen.name);
            let options = vec![("cursor-mode", cursor.into())];
            mutter.call(&session, SESSION, "RecordMonitor", &[connector.into(), gnome::options(options)])?;
            None
        }
    };
    mutter.call(&session, SESSION, "Start", &[])?;

    // Mutter announces the stream's PipeWire node once the session has started.
    let node = loop {
        let signal = mutter.signal(STARTING)?.ok_or("GNOME did not start the screen cast")?;
        if signal.dynheader.member.as_deref() == Some("PipeWireStreamAdded") {
            break signal.body.parser().get::<u32>().map_err(gnome::unreadable)?;
        }
    };
    // The virtual monitor appears once the stream is open, which `pipewire::run` does.
    if let Some((window, before)) = made {
        let screens = stream.shared.screens.clone();
        std::thread::spawn(move || {
            if let Err(error) = alone(window, &before, &screens) {
                warn!("the machine's own screens stay on: {error}");
            }
        });
    }
    pipewire::run(node, stream, "GNOME")
}

/// How long Mutter may take to make the virtual monitor once the stream is open.
const APPEARING: Duration = Duration::from_secs(5);
const LOOK: Duration = Duration::from_millis(100);

/// Waits for the virtual monitor, the one not among those `before`, then makes it the only one, at the scale
/// nearest the client's window that Mutter allows, and has the session place its pointer anew.
fn alone(window: Window, before: &Arrangement, screens: &Arc<Layout>) -> Result<(), String> {
    let began = std::time::Instant::now();
    let (now, made) = loop {
        let now = display_config::current()?;
        let new = now
            .monitors
            .iter()
            .position(|monitor| before.monitors.iter().all(|old| old.connector != monitor.connector));
        if let Some(new) = new {
            break (now, new);
        }
        if began.elapsed() > APPEARING {
            return Err("GNOME made no virtual screen".into());
        }
        std::thread::sleep(LOOK);
    };
    let monitor = &now.monitors[made];
    let mode = monitor.current.clone().ok_or("the virtual screen has no mode")?;
    let scales = monitor.modes.iter().find(|(id, _)| *id == mode).map(|(_, scales)| scales.as_slice()).unwrap_or(&[]);
    let wanted = window.scale();
    let scale = scales.iter().copied().min_by(|a, b| (a - wanted).abs().total_cmp(&(b - wanted).abs())).unwrap_or(1.0);
    let area =
        Area { x: 0, y: 0, scale, transform: 0, primary: true, monitors: vec![(monitor.connector.clone(), mode)] };
    now.apply(&[area])?;
    screens.refresh().map(drop)
}
