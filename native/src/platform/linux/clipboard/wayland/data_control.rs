//! Clipboard sharing through a data-control protocol. The standard one and the wlroots one it grew out of
//! differ in nothing but their names, so this file is compiled once for each: as a module of ext.rs and of
//! wlr.rs, which say what `Manager`, `Device`, `Offer` and `Source` stand for.

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{Device, Manager, Offer, Source, device, offer, source};
use crate::capture::Shared;
use crate::platform::linux::clipboard::{Clip, Copied, Inbox, candidates, content, kinds, read_clip};
use crate::platform::linux::compositor::{self, bind};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop, event_created_child};

/// An extra type on what this side puts on the clipboard. The compositor announces every clipboard change,
/// this side's own too; the mark tells those apart, so that they are not read back and sent to the client.
const OWN: &str = "application/x-remote-desktop-own";

pub fn run(inbox: &Inbox, shared: &Shared, copied: Copied) -> Result<(), String> {
    let (connection, globals, mut events) = compositor::connect::<Clipboard>()?;
    let queue = events.handle();
    let seat: WlSeat = bind(&globals, &queue)?;
    let manager: Manager = bind(&globals, &queue)?;
    let device = manager.get_data_device(&seat, &queue, ());
    let mut clipboard = Clipboard {
        connection,
        manager,
        device,
        offers: HashMap::new(),
        own: None,
        last: None,
        copied,
        finished: false,
    };

    while !shared.stop.load(Ordering::Relaxed) && !clipboard.finished {
        compositor::turn(&mut events, &mut clipboard, Some(inbox.waker()), crate::platform::linux::clipboard::LOOK)?;
        if let Some(clip) = inbox.take() {
            clipboard.set(clip, &queue);
        }
    }
    Ok(())
}

struct Clipboard {
    connection: Connection,
    manager: Manager,
    device: Device,
    /// The types each announced offer comes in.
    offers: HashMap<ObjectId, Vec<String>>,
    /// The selection this side put on the clipboard, and what it holds.
    own: Option<(Source, Arc<Clip>)>,
    /// What was last passed in either direction, so that it is not passed straight back.
    last: Option<Clip>,
    copied: Copied,
    finished: bool,
}

impl Clipboard {
    /// Puts what the client copied on the desktop's clipboard.
    fn set(&mut self, clip: Clip, queue: &QueueHandle<Self>) {
        if self.last.as_ref() == Some(&clip) {
            return;
        }
        let source = self.manager.create_data_source(queue, ());
        for kind in kinds(&clip).iter().chain([&OWN]) {
            source.offer(kind.to_string());
        }
        self.device.set_selection(Some(&source));
        self.last = Some(clip.clone());
        if let Some((replaced, _)) = self.own.replace((source, Arc::new(clip))) {
            replaced.destroy();
        }
    }

    /// Reads an offer as `kind`. The owning application writes it into a pipe; one that stalls is given up on.
    fn receive(&self, offer: &Offer, kind: &str) -> Option<Clip> {
        let mut ends = [0; 2];
        if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return None;
        }
        let (reading, writing) = unsafe { (File::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
        offer.receive(kind.to_string(), writing.as_fd());
        self.connection.flush().ok()?;
        drop(writing);
        read_clip(reading, kind)
    }
}

impl Dispatch<Device, ()> for Clipboard {
    fn event(state: &mut Self, _: &Device, event: device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            device::Event::DataOffer { id } => {
                state.offers.insert(id.id(), Vec::new());
            }
            device::Event::Selection { id: Some(offer) } => {
                let offered = state.offers.remove(&offer.id()).unwrap_or_default();
                if offered.iter().any(|offered| offered == OWN) {
                    // our own clip coming back
                } else if let Some(clip) = candidates(&offered).into_iter().find_map(|kind| state.receive(&offer, kind))
                    && state.last.as_ref() != Some(&clip)
                {
                    state.last = Some(clip.clone());
                    (state.copied)(clip);
                }
                offer.destroy();
            }
            device::Event::Finished => state.finished = true,
            _ => {}
        }
    }

    event_created_child!(Clipboard, Device, [
        device::EVT_DATA_OFFER_OPCODE => (Offer, ()),
    ]);
}

impl Dispatch<Offer, ()> for Clipboard {
    fn event(state: &mut Self, offer: &Offer, event: offer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let offer::Event::Offer { mime_type } = event {
            state.offers.entry(offer.id()).or_default().push(mime_type);
        }
    }
}

impl Dispatch<Source, ()> for Clipboard {
    fn event(state: &mut Self, source: &Source, event: source::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let current = state.own.as_ref().filter(|(own, _)| own == source);
        match event {
            // An application on the desktop is pasting: hand it the clip, from a thread of its own so that an
            // application slow to read a large image does not hold up the clipboard.
            source::Event::Send { fd, mime_type } => {
                if let Some((_, clip)) = current {
                    let clip = clip.clone();
                    std::thread::spawn(move || drop(File::from(fd).write_all(&content(&clip, &mime_type))));
                }
            }
            // Something else was copied on the desktop, so what this side copied is no longer the
            // clipboard's.
            source::Event::Cancelled => {
                if current.is_some() {
                    state.own = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

compositor::ignore_registry!(Clipboard);

delegate_noop!(Clipboard: ignore WlSeat);
delegate_noop!(Clipboard: Manager);
