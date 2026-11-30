//! The clipboard of an X11 session. X has no clipboard as such: an application says it owns the `CLIPBOARD`
//! selection and hands its content to whoever asks. This asks whenever the owner changes which types it offers,
//! then for its text or, if it has none, its image, and becomes the owner itself to offer what the client copied.

use std::sync::atomic::Ordering;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Property, SELECTION_NOTIFY_EVENT,
    SelectionNotifyEvent, SelectionRequestEvent, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::{Clip, Copied, Inbox, PNG, bytes};
use crate::capture::Shared;
use crate::platform::clip::{IMAGE_LIMIT, TEXT_LIMIT};
use crate::platform::linux::xserver::Events;

type Failure = Box<dyn std::error::Error>;

pub fn run(inbox: &Inbox, shared: &Shared, copied: Copied) -> Result<(), String> {
    share(inbox, shared, copied).map_err(|error| format!("the X server: {error}"))
}

/// The names this side uses, as the server knows them.
struct Atoms {
    clipboard: Atom,
    text: Atom,
    png: Atom,
    targets: Atom,
    incr: Atom,
    /// The property of this side's window that answers are put in.
    received: Atom,
}

fn share(inbox: &Inbox, shared: &Shared, mut copied: Copied) -> Result<(), Failure> {
    let (x, screen) = x11rb::connect(None)?;
    let root = x.setup().roots[screen].root;
    let atom = |name: &str| -> Result<Atom, Failure> { Ok(x.intern_atom(false, name.as_bytes())?.reply()?.atom) };
    let atoms = Atoms {
        clipboard: atom("CLIPBOARD")?,
        text: atom("UTF8_STRING")?,
        png: atom(PNG)?,
        targets: atom("TARGETS")?,
        incr: atom("INCR")?,
        received: atom("REMOTE_DESKTOP")?,
    };

    // Selections are held and asked for in a window's name; this one is never shown. Its property changes tell
    // when an owner that hands over a large content in instalments has put the next one there.
    let window = x.generate_id()?;
    let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
    x.create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &aux)?.check()?;
    x.xfixes_query_version(4, 0)?.reply()?;
    x.xfixes_select_selection_input(window, atoms.clipboard, SelectionEventMask::SET_SELECTION_OWNER)?.check()?;
    // What is on the clipboard already goes to the client too.
    x.convert_selection(window, atoms.clipboard, atoms.targets, atoms.received, x11rb::CURRENT_TIME)?;

    // What this side offers while it owns the selection, what was last passed in either direction, so that it is
    // not passed straight back, and the content an owner is handing over in instalments, by its type.
    let (mut own, mut last) = (None::<Clip>, None::<Clip>);
    let mut instalments: Option<(Atom, Vec<u8>)> = None;
    let mut events = Events::default();
    while !shared.stop.load(Ordering::Relaxed) {
        while let Some(event) = events.next(&x)? {
            let arrived = match event {
                // Someone copied something: ask which types it comes in, unless it was this side.
                Event::XfixesSelectionNotify(change) if change.owner != window => {
                    instalments = None;
                    x.convert_selection(window, atoms.clipboard, atoms.targets, atoms.received, change.timestamp)?;
                    None
                }
                // Those types: ask for the text, or else the image. Some owners hand over whatever they hold
                // whichever type is asked for, so only one they offer is.
                Event::SelectionNotify(answer)
                    if answer.property == atoms.received && answer.target == atoms.targets =>
                {
                    let offered = x.get_property(true, window, atoms.received, AtomEnum::ATOM, 0, 1024)?.reply()?;
                    let offered: Vec<Atom> = offered.value32().map(Iterator::collect).unwrap_or_default();
                    if let Some(kind) = [atoms.text, atoms.png].into_iter().find(|kind| offered.contains(kind)) {
                        x.convert_selection(window, atoms.clipboard, kind, atoms.received, answer.time)?;
                    }
                    None
                }
                // The answer: the content is in a property of the window, or it comes in instalments.
                Event::SelectionNotify(answer) if answer.property == atoms.received => {
                    let property = x
                        .get_property(true, window, atoms.received, AtomEnum::ANY, 0, words(answer.target, &atoms))?
                        .reply()?;
                    if property.type_ == atoms.incr {
                        instalments = Some((answer.target, Vec::new()));
                        None
                    } else {
                        // Longer contents are left alone.
                        (property.type_ == answer.target && property.bytes_after == 0)
                            .then_some((answer.target, property.value))
                    }
                }
                // The next instalment; an empty one ends them.
                Event::PropertyNotify(change)
                    if change.atom == atoms.received
                        && change.state == Property::NEW_VALUE
                        && instalments.is_some() =>
                {
                    let (kind, mut gathered) = instalments.take().expect("instalments under way");
                    let piece =
                        x.get_property(true, window, atoms.received, AtomEnum::ANY, 0, words(kind, &atoms))?.reply()?;
                    if piece.value.is_empty() {
                        Some((kind, gathered))
                    } else {
                        gathered.extend(piece.value);
                        if gathered.len() <= limit(kind, &atoms) {
                            instalments = Some((kind, gathered));
                        }
                        None
                    }
                }
                // An application on the desktop is pasting: hand it the content, or the list of types it comes in.
                Event::SelectionRequest(request) => {
                    answer(&x, &request, &atoms, own.as_ref())?;
                    None
                }
                _ => None,
            };
            let clip = arrived.map(|(kind, value)| match kind == atoms.png {
                true => Clip::Image(value),
                false => Clip::Text(String::from_utf8_lossy(&value).into_owned()),
            });
            if let Some(clip) = clip.filter(|clip| last.as_ref() != Some(clip)) {
                last = Some(clip.clone());
                copied(clip);
            }
        }
        if let Some(new) = inbox.take().filter(|new| last.as_ref() != Some(new)) {
            (own, last) = (Some(new.clone()), Some(new));
            x.set_selection_owner(window, atoms.clipboard, x11rb::CURRENT_TIME)?;
        }
        events.wait(&x, Some(inbox.waker()), super::LOOK)?;
    }
    Ok(())
}

/// The most of a type that is passed on, in bytes and in the 32-bit words the server counts properties in.
fn limit(kind: Atom, atoms: &Atoms) -> usize {
    if kind == atoms.png { IMAGE_LIMIT } else { TEXT_LIMIT }
}

fn words(kind: Atom, atoms: &Atoms) -> u32 {
    (limit(kind, atoms) / 4) as u32
}

/// Answers an application that asks for this side's selection: with the content, with the list of types it comes
/// in, or with a refusal for any other type, or a content larger than the server takes in one request.
fn answer(
    x: &RustConnection,
    request: &SelectionRequestEvent,
    atoms: &Atoms,
    own: Option<&Clip>,
) -> Result<(), Failure> {
    let kind = match own {
        Some(Clip::Image(_)) => atoms.png,
        _ => atoms.text,
    };
    // Applications from before 1988 name no property; they mean the one called like the target.
    let property = if request.property == x11rb::NONE { request.target } else { request.property };
    let content = own.map(bytes).unwrap_or_default();
    let given = if request.target == kind && content.len() + 1024 <= x.maximum_request_bytes() {
        x.change_property8(PropMode::REPLACE, request.requestor, property, kind, content)?;
        property
    } else if request.target == atoms.targets {
        x.change_property32(PropMode::REPLACE, request.requestor, property, AtomEnum::ATOM, &[atoms.targets, kind])?;
        property
    } else {
        x11rb::NONE
    };
    let reply = SelectionNotifyEvent {
        response_type: SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: request.time,
        requestor: request.requestor,
        selection: request.selection,
        target: request.target,
        property: given,
    };
    x.send_event(false, request.requestor, EventMask::NO_EVENT, reply)?;
    Ok(())
}
