//! Hyprland can paint its cursor even in captures requesting no cursor. Its visibility
//! switch affects the entire desktop, so all live viewers must use the same mode.
use super::{Note, hyprland};
use std::sync::{Mutex, Once};
use std::thread;
use std::time::Duration;

const NOTE: Note = Note("remote-desktop-pointer");
const SWITCH: &str = "cursor:invisible";
const LOOK: Duration = Duration::from_secs(1);

struct State {
    viewers: usize,
    streamed: bool,
    restore: bool,
}
static STATE: Mutex<State> = Mutex::new(State { viewers: 0, streamed: false, restore: false });

pub use super::hyprland::running as shared;

pub struct Pointer;

pub fn mode(streamed: &mut bool) -> Option<Pointer> {
    if !shared() {
        return None;
    }
    let mut state = STATE.lock().unwrap();
    if state.viewers == 0 {
        *state = State::first(*streamed, hyprland::is_on(SWITCH) == Some(true), hide);
    }
    state.viewers += 1;
    *streamed = state.streamed;
    Some(Pointer)
}

impl State {
    fn first(requested: bool, hidden: bool, hide: impl FnOnce() -> bool) -> Self {
        // Only undo our own change, never a user's pre-existing preference.
        let restore = !hidden && !requested && hide();
        Self { viewers: 0, streamed: !hidden && !restore, restore }
    }
}

fn hide() -> bool {
    if let Err(error) = NOTE.write("") {
        warn!("cannot record the pointer change: {error}");
        return false;
    }
    if let Err(error) = set_invisible(true) {
        NOTE.remove();
        warn!("using a streamed pointer: {error}");
        return false;
    }
    hyprland::keep_settings();
    static WATCH: Once = Once::new();
    WATCH.call_once(|| {
        thread::spawn(|| {
            loop {
                thread::sleep(LOOK);
                let watching = STATE.lock().unwrap().restore;
                if watching && hyprland::is_on(SWITCH) == Some(false) {
                    hide_again();
                }
            }
        });
    });
    true
}

impl Drop for Pointer {
    fn drop(&mut self) {
        let mut state = STATE.lock().unwrap();
        state.viewers -= 1;
        if state.viewers == 0 && state.restore {
            state.restore = false;
            show();
        }
    }
}

/// A config reload or lock screen can undo a temporary change.
pub fn hide_again() {
    let state = STATE.lock().unwrap();
    if state.restore
        && let Err(error) = set_invisible(true)
    {
        warn!("the desktop's pointer is back in the picture: {error}");
    }
}

pub fn restore_leftover() {
    if NOTE.read().is_some() && shared() {
        show();
    }
}

fn show() {
    if let Err(error) = set_invisible(false) {
        warn!("could not show the desktop's pointer again: {error}");
    } else {
        NOTE.remove();
    }
}

fn set_invisible(invisible: bool) -> Result<(), String> {
    let value = if invisible { "true" } else { "false" };
    hyprland::setting(&format!("{{ cursor = {{ invisible = {value} }} }}"), [SWITCH, value])
}

#[cfg(test)]
mod tests {
    use super::State;

    #[test]
    fn only_a_successful_hide_needs_restoration() {
        let mode = |requested, hidden, works| {
            let state = State::first(requested, hidden, || works);
            (state.streamed, state.restore)
        };
        assert_eq!(mode(false, false, true), (false, true));
        assert_eq!(mode(false, false, false), (true, false));
        assert_eq!(mode(true, false, true), (true, false));
        assert_eq!(mode(true, true, true), (false, false));
    }
}
