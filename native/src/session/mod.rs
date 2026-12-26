//! One client's session: its login, the threads that stream the screen, sound and clipboard to it, and the
//! input it sends back.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::audio::Sound;
use crate::capture::{Output, Shared};
use crate::outbox::{Next, Outbox, Room};
use crate::platform::clip::{self, Clip};
use crate::platform::virtual_screen::VirtualScreen;
use crate::platform::{self, Input, clipboard};
use crate::quic::{Endpoint, Link};
use crate::rate::{self, Controller, Reading};
use crate::server::Host;
use crate::tls::Connection;
use crate::{hex, screen, typing, ws};

mod datagrams;
mod files;
mod incoming;
mod keys;
mod login;
pub mod mcp;

use datagrams::{Datagrams, Need};
use files::{Saved, Sending, Upload};
use incoming::Incoming;
use login::Login;

/// How long a logged-in client may stay silent. Its page measures the round trip several times a second, and
/// still once a minute while the browser has put a hidden tab to sleep, so longer means the client has gone.
const SILENCE_LIMIT: Duration = Duration::from_secs(180);
/// How often the writer looks at the connection when it has nothing to send.
const LOOK: Duration = Duration::from_millis(250);
const SHORT_LOOK: Duration = Duration::from_millis(5);
/// How often the writer tells the client how the stream is doing.
const REPORT: Duration = Duration::from_secs(1);
/// The longest round trip a client's report is taken at, in milliseconds.
const LONGEST_ROUND_TRIP: i64 = 60_000;
/// A page counts as in sight while its pings said within this long how much arrived (a hidden one says nothing).
const IN_SIGHT: Duration = Duration::from_secs(1);
/// How far above the quietest round trip a download may push it, in milliseconds: what keys and clicks wait behind.
const DOWNLOAD_DELAY: u32 = 25;
/// A cut of more than a third justifies replacing an outstanding repair.
const REPAIR_CUT_DIVISOR: u32 = 3;
/// Whatever sound takes of the rate, video is left at least one part in this many.
const MOSTLY_VIDEO: u32 = 2;
/// What the client's messages tell the session's writer.
struct FromClient {
    /// The highest bitrate it wants, in kbit/s.
    ceiling: AtomicU32,
    /// The round trip it last measured, in milliseconds; 0 while it has none to report. And the quietest it has
    /// reported, which a download keeps the round trip near (see files.rs).
    round_trip: AtomicU32,
    quietest: AtomicU32,
    /// How many bytes it said had arrived, and when it said so.
    received: Mutex<Option<rate::Mark>>,
}

fn screens(layout: &screen::Layout, wanted: Option<&str>) -> Option<(Vec<String>, String)> {
    let screens = layout.refresh().ok()?;
    let shown = screen::choose(&screens, wanted)?;
    Some((screens.iter().map(|s| s.name.clone()).collect(), shown.name.clone()))
}

/// Only an object starts a session. A cancelled display query or a command arriving before login must
/// never wake the desktop with default settings, even on a host that needs no password.
fn handshake(stream: &mut impl std::io::Read) -> Option<Value> {
    let message = ws::read(stream).ok()??;
    serde_json::from_slice(&message).ok().filter(Value::is_object)
}

/// Checks the client's login, then streams to it and injects its input until it leaves. On a host that answers
/// the tailnet only, the `owner`'s own devices need no password and every other one needs it: without a
/// password set, only the owner gets in.
pub fn run(connection: &Arc<Connection>, host: &Arc<Host>, owner: Option<String>) {
    let Some(login) = handshake(&mut &**connection) else { return };
    if let Some(mode) = login["mcp"].as_str() {
        if let Some(device) = owner
            && host.files.load(Ordering::Relaxed)
        {
            connection.set_patience(SILENCE_LIMIT);
            mcp::grant(connection, host, device, mode, login["screen"].as_str(), login["live"] == true);
        }
        return;
    }
    let touch = login["touch"] == true;
    let listing = login["listScreens"] == true;
    let login = Login::read(&login);
    let others_barred = host.tailnet_only && host.password.is_empty();
    if owner.is_none() && (others_barred || !login::admitted(login.password.as_bytes(), &host.password)) {
        let _ = connection.write(&ws::json(&json!(["refused"])));
        return;
    }
    // A display query must not wake the desktop, alter its layout or start capture.
    if listing {
        let list = screens(&host.screens, login.settings.screen.as_deref());
        let _ =
            connection.write(&ws::json(&json!(["displays", VirtualScreen::kind(), list, platform::shared_pointer()])));
        return;
    }
    connection.set_patience(SILENCE_LIMIT);
    #[cfg(target_os = "linux")]
    platform::wake_displays(&host.input);

    // A client that asked to match its device is shown a screen of its window's size, where one can be made;
    // it lasts as long as the session.
    let mut settings = login.settings;
    let mut made = login.device.and_then(|window| {
        VirtualScreen::create(window, settings.fps, settings.screen.as_deref())
            .map_err(|error| warn!("showing the machine's own screen: {error}"))
            .ok()
    });
    if let Some(display) = &made {
        settings.screen = Some(display.name().to_owned());
        settings.virtual_window = display.made_by_capture();
    }
    // In view-only sessions the host's pointer may move independently of this client.
    if login.auto_cursor {
        settings.cursor = !host.input.problems().is_empty();
    }
    let pointer = platform::pointer_mode(&mut settings.cursor);
    // The client is told which screens there are and which it is shown, and its pointer is placed on that one.
    let selected = settings.screen.clone();
    let outbox = Arc::new(Outbox::default());
    let mut audience = host.audience.lock().unwrap();
    audience.retain(|client| client.strong_count() > 0);
    audience.push(Arc::downgrade(&outbox));
    drop(audience);
    #[cfg(windows)]
    if let Some(screen) = &made {
        tell_scale(&outbox, screen);
    }
    let fallback = login.device.is_some() && made.is_none();
    outbox.push_json(&json!(["cursor", settings.cursor, pointer.is_some()]));
    outbox.push_json(&json!(["display", VirtualScreen::kind(), fallback]));
    if let Some((version, automatic)) = &*host.newer.lock().unwrap() {
        outbox.push_json(&json!(["update", version, automatic]));
    }
    let endpoint = host.udp.get();
    let link = endpoint.map(Endpoint::link);
    // Re-read the fingerprint on each request. The certificate can rotate during a session.
    let announce_udp = || {
        if let Some((udp, link)) = endpoint.zip(link.as_ref()) {
            outbox.push_json(&json!(["udp", udp.port, hex(&udp.fingerprint()), hex(&link.token)]));
        }
    };
    announce_udp();
    let shared = Arc::new(Shared {
        patience: login.patience.into(),
        display_hz: login.display_hz.into(),
        screens: host.screens.clone(),
        wanted_screen: Mutex::new(selected.clone()),
        ..Shared::default()
    });
    let told = Arc::new(FromClient {
        ceiling: login.ceiling.into(),
        round_trip: 0.into(),
        quietest: u32::MAX.into(),
        received: None.into(),
    });
    let inbox = clipboard::Inbox::new().ok();
    // The session lasts as long as its writer and its capture do. The clipboard and the sound may give up
    // without ending it.
    let mut threads = vec![
        thread::spawn({
            let (outbox, connection, shared, told) = (outbox.clone(), connection.clone(), shared.clone(), told.clone());
            let (link, host) = (link.clone(), host.clone());
            move || {
                let _ = send(&outbox, &connection, &shared, &told, link.as_deref(), &host.input);
                outbox.close();
                connection.close(); // wake the reader even on a failed write
            }
        }),
        thread::spawn({
            let (outbox, shared) = (outbox.clone(), shared.clone());
            move || {
                let sink = Box::new({
                    let (outbox, layout, shared) = (outbox.clone(), shared.screens.clone(), shared.clone());
                    move |output: Output| match output {
                        Output::ScreenSize(width, height) => {
                            let wanted = shared.wanted_screen.lock().ok().and_then(|g| g.clone());
                            if let Some((names, shown)) = screens(&layout, wanted.as_deref()) {
                                outbox.push_json(&json!(["screens", names, shown]));
                            }
                            outbox.push_json(&json!(["size", width, height]));
                            true
                        }
                        Output::Video(piece, frame) => outbox.push_video(piece, frame),
                        // A message of its own kind: the shape's size and the place of its tip, then its pixels.
                        Output::Pointer(shape) => {
                            let mut head = [ws::POINTER, 0, 0, 0, 0, 0, 0, 0, 0];
                            head[1..3].copy_from_slice(&shape.width.to_be_bytes());
                            head[3..5].copy_from_slice(&shape.height.to_be_bytes());
                            head[5..7].copy_from_slice(&shape.hot.0.to_be_bytes());
                            head[7..9].copy_from_slice(&shape.hot.1.to_be_bytes());
                            outbox.push_control(ws::frame_parts(ws::BINARY, &[&head, &shape.pixels]));
                            true
                        }
                    }
                });
                // The client is told why its picture stops, before the session closes.
                if let Err(reason) = platform::capture(settings, shared, sink) {
                    warn!("capture ended: {reason}");
                    outbox.push_json(&json!(["ended", reason]));
                }
                outbox.close();
            }
        }),
    ];
    // The clipboard goes both ways where the desktop allows it; the session works without. An image goes as a
    // header, then in pieces that take turns with the picture. Files copied on the desktop are offered, to be
    // downloaded only when the client asks, and the offer lasts until something else is copied.
    let files = host.files.load(Ordering::Relaxed);
    let offered = Arc::new(Mutex::new(Vec::new()));
    if let Some(inbox) = inbox.clone() {
        let (outbox, shared, offered) = (outbox.clone(), shared.clone(), offered.clone());
        threads.push(thread::spawn(move || {
            let copied = Box::new(move |copied: Clip| {
                let mut offered = offered.lock().unwrap();
                if !matches!(copied, Clip::Files(_)) && !offered.is_empty() {
                    offered.clear();
                    outbox.push_json(&json!(["files", []]));
                }
                match copied {
                    Clip::Text(copied) => outbox.push_json(&json!(["clipboard", copied])),
                    Clip::Image(png) => outbox.push_transfer(
                        ws::CLIPBOARD,
                        ws::json(&json!(["clipboard", {"type": clip::PNG, "size": png.len()}])),
                        ws::pieces(ws::CLIPBOARD, &png),
                    ),
                    Clip::Files(paths) if files => {
                        let listed;
                        (*offered, listed) = files::offer(&paths);
                        outbox.push_json(&json!(["files", listed]));
                    }
                    Clip::Files(_) => {}
                }
            });
            if let Err(reason) = clipboard::run(&inbox, &shared, copied) {
                warn!("the clipboard is not shared: {reason}");
            }
        }));
    }
    if login.sound {
        let (outbox, shared) = (outbox.clone(), shared.clone());
        threads.push(thread::spawn(move || {
            let packet = Box::new(move |packet: &[u8]| outbox.push_audio([&[ws::SOUND], packet].concat()));
            if let Err(reason) = Sound::new(packet).and_then(|mut sound| platform::record_sound(shared, &mut sound)) {
                warn!("no sound: {reason}");
            }
        }));
    }

    // The pointer's moves come over the connection and, where there is a link, over that as well. Each has its
    // count, and one that is not newer than the last made is left out: whichever way is quicker counts.
    let moved = Arc::new({
        let (host, shared, last) = (host.clone(), shared.clone(), AtomicU32::new(0));
        move |count: u32, x: i32, y: i32| {
            if count <= last.load(Ordering::Relaxed) {
                return;
            }
            // Keep the sequence check and injection together across the TCP and UDP receivers.
            let screens = host.screens.current.lock().unwrap();
            if last.fetch_max(count, Ordering::Relaxed) < count {
                mcp::take_over(&host);
                let wanted = shared.wanted_screen.lock().ok().and_then(|g| g.clone());
                let shown = screen::choose(&screens, wanted.as_deref());
                let (x, y) = shown.map_or((x, y), |screen| screen::place(screen, &screens, x, y));
                let inject = || host.input.move_to(x, y);
                if touch {
                    shared.move_touch(count, inject);
                } else {
                    inject();
                }
            }
        }
    });
    // Presses or releases a key or button; `held` is what is down.
    let press = {
        let (host, shared, link) = (host.clone(), shared.clone(), link.clone());
        move |held: &mut HashSet<u16>, (code, down): keys::Key| {
            if down {
                held.insert(code)
            } else {
                held.remove(&code)
            };
            host.input.key(code, down);
            shared.button_held.store(held.iter().any(|&c| typing::button(c)), Ordering::Relaxed);
            shared.wake_capture();
            if let Some(link) = &link
                && typing::button(code)
            {
                link.button();
            }
        }
    };
    let keys = Arc::new(Mutex::new((keys::Order::default(), HashSet::new())));
    if let Some(link) = &link {
        let (host_k, moved_k, press, keys) = (host.clone(), moved.clone(), press.clone(), keys.clone());
        link.on_key(Box::new(move |place, code, down, (count, x, y)| {
            // While the reader is at work with an earlier message, this key's copy comes right after it.
            let Ok(mut keys) = keys.try_lock() else { return };
            let (order, held) = &mut *keys;
            if order.early(place, (code, down)) {
                mcp::take_over(&host_k);
                if typing::button(code) {
                    moved_k(count, x.into(), y.into());
                }
                press(held, (code, down));
            }
        }));
        let moved = moved.clone();
        link.on_move(Box::new(move |count, x, y| moved(count, x.into(), y.into())));
        let (host_s, shared_s) = (host.clone(), shared.clone());
        link.on_scroll(Box::new(move |h, v| {
            mcp::take_over(&host_s);
            host_s.input.scroll(h, v);
            shared_s.wake_capture();
        }));
        let (host_r, shared_r) = (host.clone(), shared.clone());
        link.on_rel(Box::new(move |dx, dy| {
            mcp::take_over(&host_r);
            host_r.input.move_rel(dx, dy);
            shared_r.wake_capture();
        }));
        let (host_g, shared_g) = (host.clone(), shared.clone());
        link.on_gamepad(Box::new(move |buttons, axes, triggers| {
            mcp::take_over(&host_g);
            host_g.input.gamepad(buttons, axes, triggers);
            shared_g.wake_capture();
        }));
        let outbox = outbox.clone();
        link.on_missed(Box::new(move || outbox.wake()));
    }
    let mut pasted = Incoming::default();
    let (mut upload, mut sending) = (Upload::default(), Sending::default());
    // Each file saved is told to the client, and a whole batch goes on the desktop's clipboard.
    let uploaded = |result: Result<Option<Saved>, String>| match result {
        Ok(None) => {}
        Ok(Some(Saved { path, index, count, batch })) => {
            let name = files::name(&path);
            let folder = files::shown(path.parent().unwrap_or(&path));
            outbox.push_json(&json!(["saved", {"name": name, "folder": folder, "index": index, "count": count}]));
            if let (Some(inbox), Some(batch)) = (&inbox, batch) {
                inbox.put(Clip::Files(batch));
            }
        }
        Err(reason) => {
            warn!("an upload failed: {reason}");
            outbox.push_json(&json!(["file-failed", reason]));
        }
    };
    while let Ok(Some(message)) = ws::read(&mut &**connection) {
        if connection.take_reply_pending() {
            outbox.push_control(Vec::new());
        }
        let mut keys = keys.lock().unwrap();
        let (order, held) = &mut *keys;
        match message.split_first() {
            Some((&ws::CLIPBOARD, piece)) => {
                order.read(None);
                if let (Some(inbox), Some(png)) = (&inbox, pasted.add(piece)) {
                    inbox.put(Clip::Image(png));
                }
                continue;
            }
            Some((&ws::FILE, piece)) => {
                order.read(None);
                uploaded(upload.add(piece));
                continue;
            }
            _ => {}
        }
        let Ok(Value::Array(parts)) = serde_json::from_slice(&message) else {
            // The client has counted it, as text with half a character.
            order.read(None);
            continue;
        };
        let number = |index: usize| parts.get(index).and_then(Value::as_i64).unwrap_or(0);
        let kind = parts.first().and_then(Value::as_str);
        let key = (kind == Some("key")).then(|| (number(1) as u16, number(2) != 0));
        if keys::counts(kind) && !order.read(key) {
            continue;
        }
        if matches!(kind, Some("key" | "text" | "scroll" | "rel" | "gamepad")) {
            mcp::take_over(host);
        }
        match kind {
            Some("key") => press(held, key.unwrap()),
            Some("text") => {
                host.input.text(parts.get(1).and_then(Value::as_str).unwrap_or(""));
                shared.wake_capture();
            }
            Some("move") => moved(number(3) as u32, number(1) as i32, number(2) as i32),
            Some("rel") => {
                host.input.move_rel(number(1) as i32, number(2) as i32);
                shared.wake_capture();
            }
            Some("scroll") => {
                host.input.scroll(number(1) as i32, number(2) as i32);
                shared.wake_capture();
            }
            Some("gamepad") => {
                let buttons = number(1) as u16;
                let axes = [number(2) as i8, number(3) as i8, number(4) as i8, number(5) as i8];
                let triggers = [number(6).clamp(0, 255) as u8, number(7).clamp(0, 255) as u8];
                host.input.gamepad(buttons, axes, triggers);
                shared.wake_capture();
            }
            Some("screen") => {
                let name = parts.get(1).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
                if let Ok(mut wanted) = shared.wanted_screen.lock() {
                    *wanted = name.clone();
                }
                if let Some((names, shown)) = screens(&host.screens, name.as_deref()) {
                    outbox.push_json(&json!(["screens", names, shown]));
                }
                shared.wake_capture();
            }
            Some("bitrate") => {
                told.ceiling.store(login::ceiling(parts.get(1).unwrap_or(&Value::Null)), Ordering::Relaxed)
            }
            Some("patience") => {
                shared.patience.store(login::patience(parts.get(1).unwrap_or(&Value::Null)), Ordering::Relaxed)
            }
            Some("display") => {
                let longest = number(1).max(0) as u32;
                shared.longest.store(longest, Ordering::Relaxed);
                if let Some(hz) = parts.get(2).and_then(Value::as_i64) {
                    shared.display_hz.store(hz.clamp(0, 480) as u32, Ordering::Relaxed);
                }
            }
            // A resize can change the bounds of the whole desktop for every connected pointer.
            Some("window") => {
                if let (Some(made), Some(window)) = (&mut made, parts.get(1).and_then(login::window)) {
                    match made.resize(window) {
                        Ok(()) => drop(host.screens.refresh()),
                        Err(error) => warn!("the screen keeps its size: {error}"),
                    }
                    #[cfg(windows)]
                    tell_scale(&outbox, made);
                }
            }
            Some("udp") => announce_udp(),
            // Text, or the header of an image whose pieces follow.
            Some("clipboard") => match (&inbox, parts.get(1)) {
                (Some(inbox), Some(Value::String(text))) => inbox.put(Clip::Text(text.clone())),
                (_, Some(header)) if header["type"] == clip::PNG => {
                    pasted.begin(header["size"].as_u64().unwrap_or(0) as usize, clip::IMAGE_LIMIT)
                }
                _ => {}
            },
            // The header of a file the client uploads, whose pieces follow, or none to cancel the one under way.
            Some("file") => match parts.get(1) {
                Some(header @ Value::Object(_)) if files => uploaded(upload.begin(&platform::downloads(), header)),
                Some(Value::Object(_)) => uploaded(Err("the login screen takes no files".into())),
                _ => upload.cancel(),
            },
            // The client downloads the files offered, or stops doing so.
            Some("fetch") => match parts.get(1) {
                Some(Value::Null) => sending.stop(&outbox),
                _ => {
                    let told = told.clone();
                    let room = move || {
                        let quietest = told.quietest.load(Ordering::Relaxed).saturating_add(DOWNLOAD_DELAY);
                        told.round_trip.load(Ordering::Relaxed) <= quietest
                    };
                    sending.start(offered.lock().unwrap().clone(), outbox.clone(), room)
                }
            },
            Some("refresh") => {
                shared.fresh.store(true, Ordering::Relaxed);
                shared.wake_capture();
            }
            Some("decode") => shared.decode_micros.store(number(1).clamp(0, u32::MAX.into()) as u32, Ordering::Relaxed),
            // Echoed, with the time the client put into it, so that it can tell the round trip. It also carries
            // the round trip measured last and how many bytes have arrived, which the bitrate is set by.
            Some("ping") => {
                let round_trip = number(2).clamp(0, LONGEST_ROUND_TRIP) as u32;
                told.round_trip.store(round_trip, Ordering::Relaxed);
                if round_trip > 0 {
                    told.quietest.fetch_min(round_trip, Ordering::Relaxed);
                }
                let received = number(3);
                if received > 0 {
                    *told.received.lock().unwrap() = Some((Instant::now(), received as u64));
                }
                outbox.push_control(ws::frame(ws::TEXT, &message));
            }
            _ => {}
        }
    }
    shared.stop.store(true, Ordering::Relaxed);
    #[cfg(target_os = "linux")]
    drop(pointer);
    outbox.close();
    connection.close(); // frees the writer if it is stuck sending to a client that no longer listens
    for thread in threads {
        let _ = thread.join();
    }
    if let Some(link) = link {
        link.close();
    }
    for code in std::mem::take(&mut keys.lock().unwrap().1) {
        host.input.key(code, false);
    }
    if made.is_some() {
        drop(made);
        drop(host.screens.refresh());
    }
    // Return idle capture and encoder arenas after their worker threads exit.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Drain the outbox, adapt the rate and report stream statistics on the active path.
fn send(
    outbox: &Outbox,
    connection: &Connection,
    shared: &Shared,
    told: &FromClient,
    link: Option<&Link>,
    input: &Input,
) -> std::io::Result<()> {
    let write = |frame: &[u8]| connection.write(frame).map(|()| ws::payload_len(frame));
    let write_binary = |payload: &[u8]| -> std::io::Result<u64> {
        let (head, size) = ws::header(ws::BINARY, payload.len());
        connection.write_slices(&[&head[..size], payload]).map(|()| payload.len() as u64)
    };
    let ceiling = told.ceiling.load(Ordering::Relaxed);
    let mut controller = Controller::new(Instant::now(), ceiling, 0);
    let (mut written, mut patience) = (0, LOOK);
    let (mut reported, mut frames, mut sending, mut send) = (Instant::now(), 0, Duration::ZERO, 0.0);
    let mut datagrams = link.map(Datagrams::new);
    let (mut by_udp, mut kbps, mut pace) = (false, rate::start(ceiling), 0);
    // How many bytes of sound went out since the last report, and the rate that made, in kbit/s.
    let (mut spoken, mut sound) = (0, 0);
    let mut surplus = 0.0; // what a probe offers beyond the rate (see `rate::Verdict`)
    // What keeps the host from controlling the desktop, as the client was told last: at once, before a capture
    // that cannot start ends the session.
    let mut problems = input.problems();
    if !problems.is_empty() {
        outbox.push_json(&json!(["problems", problems]));
    }
    loop {
        let before = Instant::now();
        // On either way the video begins anew: what the other carried last may never have arrived. A page in
        // sight says how much arrived in each ping, a hidden one does not.
        let report = *told.received.lock().unwrap();
        let in_sight = report.is_some_and(|(at, _)| before.saturating_duration_since(at) < IN_SIGHT);
        let up = datagrams.as_ref().is_some_and(|datagrams| datagrams.link.is_up(in_sight, before));
        let switched = up != by_udp;
        if let Some(path) = datagrams.as_mut().filter(|_| switched) {
            by_udp = up;
            path.begin(before);
            if !up {
                written += write(&ws::json(&json!(["path", path.pieces])))?;
            }
            shared.fresh.store(true, Ordering::Relaxed);
        }
        // Let capture skip frames while the network is behind. Control and sound still go through.
        let mut udp = datagrams.as_mut().filter(|_| by_udp);
        let patient = Duration::from_millis(shared.patience.load(Ordering::Relaxed).into());
        let room = match &mut udp {
            Some(udp) => udp.has_room(before, &controller, patient),
            None => controller.tcp_room(before, written, report, patient),
        };
        let available = if room {
            Room::All
        } else {
            patience = patience.min(SHORT_LOOK);
            if by_udp { Room::TcpOnly } else { Room::Priority }
        };
        let mut left = 0; // frames that leave in this round
        // What goes over the connection: all but what the link takes.
        let next = outbox.next(patience, available);
        let now = Instant::now();
        match (next, &mut udp) {
            (Next::Closed, _) => break,
            (Next::Nothing, _) => {}
            (Next::Video(piece, ready, frame), Some(udp)) => {
                (left, sending) = (1, sending + now.saturating_duration_since(ready));
                udp.piece(piece, frame, kbps, pace, surplus, now);
            }
            (Next::Video(piece, ready, _), None) => {
                (left, sending) = (1, sending + now.saturating_duration_since(ready));
                written += write_binary(&piece)?;
            }
            (Next::Sound(packet), Some(udp)) => {
                spoken += udp.sound(packet, kbps, pace, now);
            }
            (Next::Sound(packet), None) => {
                spoken += packet.len() as u64;
                written += write_binary(&packet)?;
            }
            (Next::Send(message), _) => {
                written += write(&message)?;
            }
        }
        frames += left;
        let (coarse, held_up) = (shared.coarse.swap(0, Ordering::Relaxed), outbox.take_held_up());
        let ceiling = told.ceiling.load(Ordering::Relaxed);
        let (sent, received, round_trip, swing, lost_bytes) = match udp.as_mut().and_then(|udp| udp.measure(now)) {
            Some((sent, fared)) => (sent, Some(fared.arrived), fared.round_trip, Some(fared.swing), fared.lost),
            None => {
                let round_trip = Duration::from_millis(told.round_trip.load(Ordering::Relaxed).into());
                (written, *told.received.lock().unwrap(), round_trip, None, 0)
            }
        };
        let reading = Reading {
            now,
            written: sent,
            received,
            round_trip: (!round_trip.is_zero()).then_some(round_trip),
            swing,
            lost: udp.as_ref().map(|udp| udp.lately),
            lost_bytes,
            frames: left,
            coarse,
            held_up,
            ceiling,
            patience: patient,
        };
        if switched {
            // What was measured on the way so far says nothing about this one: the rate is found anew.
            controller = Controller::new(now, ceiling, sent);
        }
        let verdict = controller.step(&reading);
        let cut = kbps.saturating_sub(verdict.kbps) > kbps / REPAIR_CUT_DIVISOR;
        (kbps, pace, surplus) = (verdict.kbps, verdict.pace, verdict.surplus);
        // The rate is what the link is given in all. Sound takes its part of that, which on a slow link is
        // no small one, though never most; and over UDP the spare datagrams take their share of the rest.
        let share = udp.as_ref().map_or(1.0, |udp| udp.share());
        let video = kbps.saturating_sub(sound).max(kbps / MOSTLY_VIDEO);
        shared.kbps.store((video as f64 * share) as u32, Ordering::Relaxed);
        shared.climbing.store(verdict.climbing, Ordering::Relaxed);
        shared.held_back.store(verdict.held_back, Ordering::Relaxed);
        if let Some(udp) = &mut udp {
            let (confirmed, need) = udp.feedback(now, round_trip, cut);
            shared.confirmed.store(confirmed.map_or(0, |frame| frame + 1), Ordering::Relaxed);
            if let Some(need) = need {
                controller.recovering(&reading);
                surplus = 0.0;
                match need {
                    Need::Keyframe => shared.fresh.store(true, Ordering::Release),
                    Need::Recover => shared.recover.store(true, Ordering::Release),
                }
                shared.wake_capture(); // a still desktop has no next frame to carry it
            }
        }
        patience = if verdict.probing {
            SHORT_LOOK
        } else if udp.as_ref().is_some_and(|udp| udp.behind()) {
            datagrams::ASKED
        } else {
            LOOK
        };
        let elapsed = now.saturating_duration_since(reported);
        if elapsed >= REPORT {
            sound = rate::kbps(spoken, elapsed) as u32;
            spoken = 0;
            let encode = shared.encode_micros.load(Ordering::Relaxed) as f64 / 1000.0;
            if frames > 0 {
                send = sending.as_secs_f64() * 1000.0 / frames as f64;
            }
            let tenths = |milliseconds: f64| (milliseconds * 10.0).round() / 10.0;
            let encoder_info = shared.encoder_info.lock().map(|s| s.clone()).unwrap_or_default();
            let loss_pct = udp.as_ref().map_or(0.0, |u| tenths(u.lately * 100.0));
            outbox.push_json(&json!([
                "stats",
                tenths(encode),
                tenths(send),
                verdict.kbps,
                verdict.held_back,
                encoder_info,
                loss_pct
            ]));
            // A permission can be given or taken while the session runs: the client is told when it changes.
            let current_problems = input.problems();
            if current_problems != problems {
                problems = current_problems;
                outbox.push_json(&json!(["problems", problems]));
            }
            (reported, frames, sending) = (now, 0, Duration::ZERO);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn tell_scale(outbox: &Outbox, screen: &VirtualScreen) {
    if let Some(percent) = screen.scale_percent() {
        outbox.push_json(&json!(["scale", percent]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_login_object_starts_a_session() {
        let read = |text: &str| handshake(&mut ws::client_frame(text.as_bytes()).as_slice());
        assert!(handshake(&mut &[][..]).is_none());
        assert!(handshake(&mut &[0x88, 0x80, 0, 0, 0, 0][..]).is_none());
        for invalid in ["{", "null", "true", r#"["ping",1]"#] {
            assert!(read(invalid).is_none());
        }
        for login in
            [json!({}), json!({"listScreens": true}), json!({"mcp": "view"}), json!({"touch": true, "chroma": "420"})]
        {
            assert_eq!(read(&login.to_string()), Some(login));
        }
    }
}
