//! Where a session leaves what the client copied, on the systems whose clipboard is looked at a few times a
//! second, macOS and Windows: the clipboard's thread picks it up at its next look.

use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::capture::Shared;
pub use crate::platform::clip::{Clip, Copied};

/// How often the clipboard is looked at.
const LOOK: Duration = Duration::from_millis(100);

pub struct Inbox {
    clip: Mutex<Option<Clip>>,
}

impl Inbox {
    pub fn new() -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self { clip: Mutex::new(None) }))
    }

    pub fn put(&self, clip: Clip) {
        *self.clip.lock().unwrap() = Some(clip);
    }

    pub fn take(&self) -> Option<Clip> {
        self.clip.lock().unwrap().take()
    }
}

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
