//! What a coding agent gets of a desktop besides its picture and input (session/mcp.rs). Each system's `Desktop`
//! has what it can tell or show. The rest is as here: the tools that need it are then not offered.

pub use super::os::Desktop;
use crate::screen::Screen;
use std::time::Duration;

pub trait Agent {
    /// Whether `show_caption` shows anything: clients do otherwise.
    const CAPTIONS: bool = false;

    /// The window that has the keyboard: the name of its screen, and its title and program.
    fn focused() -> Option<(String, String)> {
        None
    }

    /// How long ago the keyboard or the mouse was last used, whether by a person or by the host.
    fn last_input() -> Option<Duration> {
        None
    }

    /// The controls in sight on `screen`: of the window that has the keyboard and what is open over it, or else of
    /// the windows, also those behind others, whose title or program has `window` in its name.
    fn elements(screen: &Screen, window: Option<&str>) -> Result<Elements, String>;

    /// The agent is gone: what programs were asked to do for it, they need not do any longer.
    fn agent_left() {}

    /// Shows a line of text over everything else on `screen`, in place of the one before, and returns once it is
    /// there. The pictures that an agent gets must not have it.
    fn show_caption(_words: &str, _lasting: Duration, _screen: &Screen) {}
    fn hide_caption() {}
}

/// The answer where no window is called that, with the programs that have one.
pub fn no_window(mut programs: Vec<String>) -> String {
    programs.sort_unstable();
    programs.dedup();
    programs.retain(|program| !program.is_empty());
    format!("No such window. These programs have one: {}.", programs.join(", "))
}

/// A control on the screen.
pub struct Element {
    pub role: String,
    pub label: String,
    pub value: String,
    /// Its middle in the screens' own coordinates, if the system tells.
    pub at: Option<(f64, f64)>,
    pub enabled: bool,
    pub focused: bool,
}

pub struct Elements {
    pub all: Vec<Element>,
    /// Whether there was time for all of them.
    pub complete: bool,
    pub controls: Box<dyn Controls>,
}

/// Why a control could not be used.
pub const GONE: &str = "That element is gone or has changed. List them again.";
pub const DISABLED: &str = "That element is disabled.";
pub const NO_TEXT: &str = "That element takes no text this way. Click it and type.";
pub const NO_PRESS: &str = "That element cannot be pressed this way. Click it.";
pub const UNCERTAIN: &str =
    "The application did not answer in time, so it may have happened. Look before trying again.";

/// Holds on to the controls that were told of.
pub trait Controls: Send {
    /// Presses the one at `index` of `Elements::all`, or puts `text` into it, without the pointer or the keyboard.
    /// It has to be what it was, and on `screen` still.
    fn act(&self, index: usize, text: Option<&str>, screen: &Screen) -> Result<(), String>;
}
