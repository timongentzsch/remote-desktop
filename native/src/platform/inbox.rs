//! The clipboard's thread on the systems whose clipboard is looked at a few times a second, macOS and Windows: it
//! picks up what the client copied from the inbox at its next look.

use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use crate::capture::Shared;
use crate::platform::clip::{Clip, Copied, Inbox};

/// How often the clipboard is looked at.
const LOOK: Duration = Duration::from_millis(100);

/// Shares the clipboard until `shared.stop` is set. What the client copied is `put` on it; what the desktop copies,
/// which the system counts as `changes`, is `read` and handed to `copied`, but not what was put there: that is not
/// told back to the client it came from.
pub fn share(
    inbox: &Inbox,
    shared: &Shared,
    mut copied: Copied,
    changes: impl Fn() -> i64,
    mut put: impl FnMut(&Clip),
    mut read: impl FnMut() -> Option<Clip>,
) {
    let mut seen = changes();
    while !shared.stop.load(Ordering::Relaxed) {
        if let Some(clip) = inbox.take() {
            put(&clip);
            seen = changes();
        }
        let now = changes();
        if now != seen {
            seen = now;
            if let Some(clip) = read() {
                copied(clip);
            }
        }
        thread::sleep(LOOK);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicI64;
    use std::sync::{Arc, Mutex};

    use super::*;

    /// A clipboard stood in for by a counter of changes and what is on it: what the client copied goes on it and
    /// is not told back; what the desktop copies is told once.
    #[test]
    fn the_client_s_copy_goes_on_and_the_desktop_s_comes_back_once() {
        let (inbox, shared) = (Inbox::new().unwrap(), Arc::new(Shared::default()));
        let board = Arc::new((AtomicI64::new(0), Mutex::new(None::<Clip>)));
        let told = Arc::new(Mutex::new(Vec::new()));
        let sharing = thread::spawn({
            let (inbox, shared, board, told) = (inbox.clone(), shared.clone(), board.clone(), told.clone());
            move || {
                let copied: Copied = Box::new(move |clip| told.lock().unwrap().push(clip));
                let put = |clip: &Clip| {
                    *board.1.lock().unwrap() = Some(clip.clone());
                    board.0.fetch_add(1, Ordering::SeqCst);
                };
                share(
                    &inbox,
                    &shared,
                    copied,
                    || board.0.load(Ordering::SeqCst),
                    put,
                    || board.1.lock().unwrap().clone(),
                );
            }
        });
        inbox.put(Clip::Text("from the client".into()));
        thread::sleep(LOOK * 3);
        assert_eq!(*board.1.lock().unwrap(), Some(Clip::Text("from the client".into())));
        *board.1.lock().unwrap() = Some(Clip::Text("on the desktop".into()));
        board.0.fetch_add(1, Ordering::SeqCst);
        thread::sleep(LOOK * 3);
        shared.stop.store(true, Ordering::Relaxed);
        sharing.join().unwrap();
        assert_eq!(*told.lock().unwrap(), vec![Clip::Text("on the desktop".into())]);
    }
}
