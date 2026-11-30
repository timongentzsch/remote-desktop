//! The clipboard of a GNOME session. GNOME offers programs no Wayland protocol for it; Mutter's remote-desktop
//! service takes its place: it says when the clipboard changes and hands out its content, and takes content
//! to offer in turn.

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::os::fd::FromRawFd;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rustbus::message_builder::MarshalledMessage;
use rustbus::params::Container;
use rustbus::wire::UnixFd;
use rustbus::wire::unmarshal::traits::Variant;

use super::{Clip, Copied, Inbox, candidates, content, kinds, read_clip};
use crate::capture::Shared;
use crate::platform::linux::gnome::{self, Service, unreadable};

/// How long the desktop's word on its clipboard is waited for before `shared.stop` is looked at again.
const LOOK: Duration = Duration::from_millis(100);
pub const SERVICE: &str = "org.gnome.Mutter.RemoteDesktop";
const SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";

pub fn run(inbox: &Inbox, shared: &Shared, mut copied: Copied) -> Result<(), String> {
    let mut mutter = Service::connect(SERVICE)?;
    let session = gnome::path(&mutter.call("/org/gnome/Mutter/RemoteDesktop", SERVICE, "CreateSession", &[])?)?;
    mutter.call(&session, SESSION, "Start", &[])?;
    mutter.call(&session, SESSION, "EnableClipboard", &[gnome::options(Vec::new())])?;

    // What this side offers, and what was last passed in either direction, so that it is not passed straight
    // back.
    let (mut own, mut last) = (None::<Clip>, None::<Clip>);
    while !shared.stop.load(Ordering::Relaxed) {
        if let Some(signal) = mutter.signal(LOOK)? {
            match signal.dynheader.member.as_deref() {
                // Something was copied on the desktop: fetch it if it is text, an image or files,
                // and not this side's own.
                Some("SelectionOwnerChanged") => {
                    let change = signal.body.parser().get::<HashMap<String, Variant>>().map_err(unreadable)?;
                    let ours = change.get("session-is-owner").and_then(|ours| ours.get::<bool>().ok()).unwrap_or(false);
                    let offered =
                        change.get("mime-types").and_then(|kinds| kinds.get::<Vec<String>>().ok()).unwrap_or_default();
                    // Each type in turn, until one gives a clip. By the time it is asked for, the content may have
                    // been replaced; then Mutter refuses.
                    let kinds = if ours { Vec::new() } else { candidates(&offered) };
                    let clip = kinds.into_iter().find_map(|kind| {
                        let reply = mutter.call(&session, SESSION, "SelectionRead", &[kind.into()]).ok()?;
                        read_clip(file(&reply).ok()?, kind)
                    });
                    if let Some(clip) = clip.filter(|clip| last.as_ref() != Some(clip)) {
                        last = Some(clip.clone());
                        copied(clip);
                    }
                }
                // An application on the desktop is pasting: write the clip where Mutter says.
                Some("SelectionTransfer") => {
                    let mut request = signal.body.parser();
                    let (kind, serial) =
                        (request.get::<&str>().map_err(unreadable)?, request.get::<u32>().map_err(unreadable)?);
                    // Mutter refuses if the application has stopped waiting meanwhile, which is no harm.
                    if let Ok(reply) = mutter.call(&session, SESSION, "SelectionWrite", &[serial.into()]) {
                        let written = own.as_ref().is_some_and(|own| {
                            file(&reply).is_ok_and(|mut file| file.write_all(&content(own, kind)).is_ok())
                        });
                        let _ = mutter.call(&session, SESSION, "SelectionWriteDone", &[serial.into(), written.into()]);
                    }
                }
                Some("Closed") => return Err("GNOME closed the session".into()),
                _ => {}
            }
        }
        if let Some(new) = inbox.take().filter(|new| last.as_ref() != Some(new)) {
            let offered = Container::make_array("s", kinds(&new).iter().copied()).expect("an array of strings");
            (own, last) = (Some(new.clone()), Some(new));
            mutter.call(&session, SESSION, "SetSelection", &[gnome::options(vec![("mime-types", offered.into())])])?;
        }
    }
    Ok(())
}

/// The file a reply carries, through which clipboard content is read or written.
fn file(reply: &MarshalledMessage) -> Result<File, String> {
    let descriptor = reply.body.parser().get::<UnixFd>().map_err(unreadable)?;
    let descriptor = descriptor.take_raw_fd().ok_or("GNOME sent no file for the clipboard's content")?;
    Ok(unsafe { File::from_raw_fd(descriptor) })
}
