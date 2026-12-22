//! The clipboard of an X11 session. X has no clipboard as such: an application says it owns the `CLIPBOARD`
//! selection and hands its content to whoever asks. This asks whenever the owner changes which types it offers,
//! then for its files, its text or its image, in that order, and becomes the owner itself to offer what the
//! client copied.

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

use super::{Clip, Copied, FILE_TYPES, Inbox, PNG, candidates, clip_from, content, fresh, kinds};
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
    /// The types this side knows, by their names.
    kinds: Vec<(&'static str, Atom)>,
    targets: Atom,
    incr: Atom,
    /// The property of this side's window that answers are put in.
    received: Atom,
}

fn share(inbox: &Inbox, shared: &Shared, mut copied: Copied) -> Result<(), Failure> {
    let (x, screen) = x11rb::connect(None)?;
    let root = x.setup().roots[screen].root;
    let atom = |name: &str| -> Result<Atom, Failure> { Ok(x.intern_atom(false, name.as_bytes())?.reply()?.atom) };
    let mut kinds = Vec::new();
    for name in FILE_TYPES.into_iter().chain([PNG]) {
        kinds.push((name, atom(name)?));
    }
    let atoms = Atoms {
        clipboard: atom("CLIPBOARD")?,
        kinds,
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

    // The types still to ask the owner for, and the content an owner is handing over in instalments, by its type.
    let (mut own, mut last) = (None::<Clip>, None::<Clip>);
    let mut asking: Vec<&str> = Vec::new();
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
                // Those types: ask for the first worth having. Some owners hand over whatever they hold whichever
                // type is asked for, so only one they offer is.
                Event::SelectionNotify(answer)
                    if answer.property == atoms.received && answer.target == atoms.targets =>
                {
                    let offered = x.get_property(true, window, atoms.received, AtomEnum::ATOM, 0, 1024)?.reply()?;
                    let offered: Vec<String> = offered
                        .value32()
                        .into_iter()
                        .flatten()
                        .filter_map(|atom| Some(atoms.name(atom)?.to_string()))
                        .collect();
                    asking = candidates(&offered);
                    ask_next(&x, window, &atoms, &mut asking, answer.time)?;
                    None
                }
                // The owner would not give that type after all.
                Event::SelectionNotify(answer) if answer.property == x11rb::NONE && answer.target != atoms.targets => {
                    ask_next(&x, window, &atoms, &mut asking, answer.time)?;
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
            // A type that gives nothing usable, such as a list of links rather than files, makes way for the next.
            let clip = match arrived {
                Some((kind, value)) => match clip_from(value, atoms.name(kind).unwrap_or_default()) {
                    None => {
                        ask_next(&x, window, &atoms, &mut asking, x11rb::CURRENT_TIME)?;
                        None
                    }
                    clip => clip,
                },
                None => None,
            };
            if let Some(clip) = clip.filter(|clip| fresh(&mut last, clip)) {
                copied(clip);
            }
        }
        if let Some(new) = inbox.take().filter(|new| fresh(&mut last, new)) {
            own = Some(new);
            x.set_selection_owner(window, atoms.clipboard, x11rb::CURRENT_TIME)?;
        }
        events.wait(&x, Some(inbox.waker()), super::LOOK)?;
    }
    // An X11 clipboard is gone with its owner: what the client copied stays for pasting until something else is.
    if x.get_selection_owner(atoms.clipboard)?.reply()?.owner == window {
        std::thread::spawn(move || {
            while let Ok(event) = x.wait_for_event() {
                match event {
                    Event::SelectionRequest(request) => {
                        if answer(&x, &request, &atoms, own.as_ref()).and_then(|()| Ok(x.flush()?)).is_err() {
                            return;
                        }
                    }
                    Event::SelectionClear(_) => return,
                    _ => {}
                }
            }
        });
    }
    Ok(())
}

impl Atoms {
    fn atom(&self, name: &str) -> Option<Atom> {
        self.kinds.iter().find(|(known, _)| *known == name).map(|(_, atom)| *atom)
    }

    fn name(&self, atom: Atom) -> Option<&'static str> {
        self.kinds.iter().find(|(_, known)| *known == atom).map(|(name, _)| *name)
    }
}

fn ask_next(x: &RustConnection, window: u32, atoms: &Atoms, asking: &mut Vec<&str>, time: u32) -> Result<(), Failure> {
    if !asking.is_empty()
        && let Some(kind) = atoms.atom(asking.remove(0))
    {
        x.convert_selection(window, atoms.clipboard, kind, atoms.received, time)?;
    }
    Ok(())
}

/// The most of a type that is passed on, in bytes and in the 32-bit words the server counts properties in.
fn limit(kind: Atom, atoms: &Atoms) -> usize {
    if atoms.name(kind) == Some(PNG) { IMAGE_LIMIT } else { TEXT_LIMIT }
}

fn words(kind: Atom, atoms: &Atoms) -> u32 {
    (limit(kind, atoms) / 4) as u32
}

/// Answers an application that asks for this side's selection: with the content in the type asked for, with the
/// list of types it comes in, or with a refusal for any other type, or a content larger than the server takes in
/// one request.
fn answer(
    x: &RustConnection,
    request: &SelectionRequestEvent,
    atoms: &Atoms,
    own: Option<&Clip>,
) -> Result<(), Failure> {
    let offered: Vec<Atom> = own.map(kinds).unwrap_or_default().iter().filter_map(|name| atoms.atom(name)).collect();
    // Applications from before 1988 name no property; they mean the one called like the target.
    let property = if request.property == x11rb::NONE { request.target } else { request.property };
    let asked = atoms.name(request.target).filter(|_| offered.contains(&request.target));
    let given = match (own, asked) {
        (Some(own), Some(name)) => {
            let content = content(own, name);
            if content.len() + 1024 <= x.maximum_request_bytes() {
                x.change_property8(PropMode::REPLACE, request.requestor, property, request.target, &content)?;
                property
            } else {
                x11rb::NONE
            }
        }
        _ if request.target == atoms.targets => {
            let types: Vec<Atom> = [atoms.targets].into_iter().chain(offered).collect();
            x.change_property32(PropMode::REPLACE, request.requestor, property, AtomEnum::ATOM, &types)?;
            property
        }
        _ => x11rb::NONE,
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
