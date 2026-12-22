//! Screen capture on GNOME. Mutter is asked to cast the chosen monitor and delivers the pictures as a
//! PipeWire stream. For a client with a screen of its own, it casts a virtual monitor instead, which it makes
//! for the cast at the size the stream asks for; the machine's own monitors are then switched off.

use std::sync::Arc;
use std::time::Duration;

use super::pipewire;
use crate::platform::linux::display_config::{self, Area, Arrangement};
use crate::platform::linux::gnome::{self, Service};
use crate::platform::linux::wait_for;
use crate::screen::{self, Layout, Window};
use crate::stream::Stream;

/// How long GNOME may take to start the screen cast it was asked for.
const STARTING: Duration = Duration::from_secs(5);
/// How long Mutter may take to make the virtual monitor once the stream is open.
const APPEARING: Duration = Duration::from_secs(5);

const SERVICE: &str = "org.gnome.Mutter.ScreenCast";
const SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";
/// Cursor modes for a browser-drawn pointer, a streamed pointer or separate shape updates.
const CURSOR_HIDDEN: u32 = 0;
const CURSOR_EMBEDDED: u32 = 1;
const CURSOR_METADATA: u32 = 2;

pub fn run(mut stream: Stream) -> Result<(), String> {
    while stream.wanted() {
        let screens = if stream.settings.virtual_window.is_some() { Vec::new() } else { screen::list() };
        let connector = stream.choose(&screens)?.map_or("", |screen| screen.name.as_str());
        let cursor = if stream.settings.cursor { CURSOR_EMBEDDED } else { CURSOR_METADATA };
        let (mut service, node) = cast(&stream, connector, cursor)?;
        // Mutter can send only pointer metadata on an idle output. Retry that same named
        // display without shape updates. Never recreate a virtual monitor or change displays.
        let mut retry = |stream: &Stream| {
            let (next, node) = cast(stream, connector, CURSOR_HIDDEN)?;
            service = next;
            Ok(node)
        };
        let fallback = cursor == CURSOR_METADATA && !connector.is_empty();
        match pipewire::run(node, stream, "GNOME", fallback.then_some(&mut retry))? {
            Some(next) => stream = next,
            None => return Ok(()),
        }
    }
    Ok(())
}

fn cast(stream: &Stream, connector: &str, cursor: u32) -> Result<(Service, u32), String> {
    let unavailable = "this desktop offers no screen capture this program knows: it needs a Wayland capture protocol, GNOME, KDE or X11";
    let mut mutter = Service::connect(SERVICE).map_err(|_| unavailable)?;
    let session = mutter
        .call("/org/gnome/Mutter/ScreenCast", SERVICE, "CreateSession", &[gnome::options(Vec::new())])
        .map_err(|_| unavailable)?;
    let session = gnome::path(&session)?;
    let (cast, made) = match stream.settings.virtual_window {
        // The virtual monitor counts as one of the machine's, not as a remote one beside them.
        Some(window) => {
            let before = display_config::current()?;
            let options = vec![("cursor-mode", cursor.into()), ("is-platform", true.into())];
            let made = mutter.call(&session, SESSION, "RecordVirtual", &[gnome::options(options)])?;
            (gnome::path(&made)?, Some((window, before)))
        }
        // Mutter knows a monitor by the name of its connector, which is the name its output goes by. An empty
        // name stands for the primary monitor.
        None => {
            let options = vec![("cursor-mode", cursor.into())];
            let made = mutter.call(&session, SESSION, "RecordMonitor", &[connector.into(), gnome::options(options)])?;
            (gnome::path(&made)?, None)
        }
    };
    mutter.call(&session, SESSION, "Start", &[])?;

    // Mutter announces the stream's PipeWire node once the session has started.
    let node = loop {
        let signal = mutter.signal(&cast, STARTING)?.ok_or("GNOME did not start the screen cast")?;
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
    Ok((mutter, node))
}

/// Waits for the virtual monitor, the one not among those `before`, then makes it the only one, at the scale
/// nearest the client's window that Mutter allows, and has the session place its pointer anew.
fn alone(window: Window, before: &Arrangement, screens: &Arc<Layout>) -> Result<(), String> {
    let mut found = None;
    wait_for(APPEARING, || {
        found = display_config::current().ok().and_then(|now| {
            let new = now
                .monitors
                .iter()
                .position(|monitor| before.monitors.iter().all(|old| old.connector != monitor.connector))?;
            Some((now, new))
        });
        found.is_some()
    });
    let (now, made) = found.ok_or("GNOME made no virtual screen")?;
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
