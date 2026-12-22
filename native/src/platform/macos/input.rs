//! Keys and the pointer, posted as CGEvents. Keys come as Linux's evdev codes, which are turned into macOS's
//! key codes here; the pointer comes in the range of the box around all screens (see screen.rs).

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::screen::{POINTER_RANGE, bounds};
use crate::typing::{self, BTN_LEFT, BUTTONS};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Point {
    x: f64,
    y: f64,
}

type Event = *mut c_void;

unsafe extern "C" {
    /// In capture.m.
    safe fn ask_permissions();
    safe fn may_control() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceCreate(state: i32) -> *mut c_void;
    fn CGEventCreateKeyboardEvent(source: *mut c_void, key: u16, down: bool) -> Event;
    fn CGEventCreateMouseEvent(source: *mut c_void, kind: u32, at: Point, button: u32) -> Event;
    fn CGEventCreateScrollWheelEvent2(source: *mut c_void, units: u32, wheels: u32, y: i32, x: i32, z: i32) -> Event;
    fn CGEventSetIntegerValueField(event: Event, field: u32, value: i64);
    fn CGEventSetFlags(event: Event, flags: u64);
    fn CGEventSetType(event: Event, kind: u32);
    fn CGEventKeyboardSetUnicodeString(event: Event, length: usize, units: *const u16);
    fn CGEventPost(tap: u32, event: Event);
    fn CFRelease(object: *mut c_void);
}

const HID_TAP: u32 = 0;
/// Events as from the keyboard and mouse, so that the keys they hold count everywhere, the login window too.
const HID_SYSTEM_STATE: i32 = 1;
const FLAGS_CHANGED: u32 = 12;
const MOUSE_MOVED: u32 = 5;
const SCROLL_IN_PIXELS: u32 = 0;
/// What a client is told of a host that macOS does not let control the Mac.
const NOT_CONTROLLING: &str = "The host may not control this Mac. At the Mac, run: remote-desktop install";
/// The field of a mouse event that says which click of a double or triple click it is.
const CLICK_STATE: u32 = 1;
const MOUSE_DELTA_X: u32 = 4;
const MOUSE_DELTA_Y: u32 = 5;
const SCROLL_CONTINUOUS: u32 = 88;
const SCROLL_PHASE: u32 = 99;
const SCROLL_PHASE_CHANGED: i64 = 2;
/// Presses of the same button closer together than this are one double (or triple) click: macOS's default.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);
/// Each button's events: (down, up, dragged), as CGEventType numbers them for the left, right and other buttons.
const BUTTON_EVENTS: [(u32, u32, u32); 3] = [(1, 2, 6), (3, 4, 7), (25, 26, 27)];

/// Shift's flag: with it alone held, what is typed is still text.
const SHIFT_FLAG: u64 = 0x20000;
/// Modifier keys, as macOS key codes, and the flag each holds down.
const MODIFIERS: [(u16, u64); 8] = [
    (56, 0x20000),  // shift
    (60, 0x20000),  // right shift
    (59, 0x40000),  // control
    (62, 0x40000),  // right control
    (58, 0x80000),  // option
    (61, 0x80000),  // right option
    (55, 0x100000), // command
    (54, 0x100000), // right command
];

/// evdev's key codes and macOS's for the same key.
#[rustfmt::skip]
const KEYS: &[(u16, u16)] = &[
    (1, 53), (2, 18), (3, 19), (4, 20), (5, 21), (6, 23), (7, 22), (8, 26), (9, 28), (10, 25), (11, 29),
    (12, 27), (13, 24), (14, 51), (15, 48), (16, 12), (17, 13), (18, 14), (19, 15), (20, 17), (21, 16),
    (22, 32), (23, 34), (24, 31), (25, 35), (26, 33), (27, 30), (28, 36), (29, 59), (30, 0), (31, 1),
    (32, 2), (33, 3), (34, 5), (35, 4), (36, 38), (37, 40), (38, 37), (39, 41), (40, 39), (41, 50),
    (42, 56), (43, 42), (44, 6), (45, 7), (46, 8), (47, 9), (48, 11), (49, 45), (50, 46), (51, 43),
    (52, 47), (53, 44), (54, 60), (55, 67), (56, 58), (57, 49), (58, 57), (59, 122), (60, 120), (61, 99),
    (62, 118), (63, 96), (64, 97), (65, 98), (66, 100), (67, 101), (68, 109), (69, 71), (71, 89), (72, 91),
    (73, 92), (74, 78), (75, 86), (76, 87), (77, 88), (78, 69), (79, 83), (80, 84), (81, 85), (82, 82),
    (83, 65), (86, 10), (87, 103), (88, 111), (96, 76), (97, 62), (98, 75), (100, 61), (102, 115),
    (103, 126), (104, 116), (105, 123), (106, 124), (107, 119), (108, 125), (109, 121), (110, 114),
    (111, 117), (113, 74), (114, 73), (115, 72), (117, 81), (125, 55), (126, 54),
];

#[derive(Default)]
struct Held {
    /// The modifier flags and the buttons held down, and where the pointer is, in points.
    flags: u64,
    buttons: u16,
    at: Point,
    /// Cached desktop bounds `(DISPLAY_REVISION, (left, top, right, bottom))` to avoid CoreGraphics queries per move.
    bounds: Option<(u32, (i32, i32, i32, i32))>,
    /// The last press, of which button, and which click it was.
    pressed: Option<(Instant, u16)>,
    clicks: i64,
}

fn cached_bounds(held: &mut Held) -> (i32, i32, i32, i32) {
    let rev = super::DISPLAY_REVISION.load(std::sync::atomic::Ordering::Relaxed);
    if let Some((seen, rect)) = held.bounds
        && seen == rev
    {
        return rect;
    }
    let rect = bounds(&super::screens().unwrap_or_default()).unwrap_or_default();
    held.bounds = Some((rev, rect));
    rect
}

pub struct Input {
    source: *mut c_void,
    held: Mutex<Held>,
}

// The event source is only read by the calls that make events, which may come from any thread.
unsafe impl Send for Input {}
unsafe impl Sync for Input {}

/// Posts `event` with the modifiers held, and lets it go.
fn post(event: Event, flags: u64) {
    if event.is_null() {
        return;
    }
    unsafe {
        CGEventSetFlags(event, flags);
        CGEventPost(HID_TAP, event);
        CFRelease(event);
    }
}

impl Input {
    /// Has macOS ask its user, once, to let the host record the screen and control the Mac. The host serves
    /// meanwhile, and its clients are told what it may not do yet (`problems`, and capture.rs for the screen).
    pub fn open() -> Self {
        ask_permissions();
        Self { source: unsafe { CGEventSourceCreate(HID_SYSTEM_STATE) }, held: Mutex::default() }
    }

    /// What keeps the host from controlling the Mac, in words for the client's page.
    pub fn problems(&self) -> Vec<&'static str> {
        if may_control() { Vec::new() } else { vec![NOT_CONTROLLING] }
    }

    pub fn key(&self, code: u16, down: bool) {
        let mut held = self.held.lock().unwrap();
        if typing::button(code) {
            let button = code - BTN_LEFT;
            let (pressed, released, _) = BUTTON_EVENTS[(button as usize).min(2)];
            held.buttons = if down { held.buttons | 1 << button } else { held.buttons & !(1 << button) };
            if down {
                let again = held.pressed.is_some_and(|(at, last)| last == button && at.elapsed() < DOUBLE_CLICK);
                held.clicks = if again { held.clicks + 1 } else { 1 };
                held.pressed = Some((Instant::now(), button));
            }
            let kind = if down { pressed } else { released };
            let event = unsafe { CGEventCreateMouseEvent(self.source, kind, held.at, button as u32) };
            unsafe { CGEventSetIntegerValueField(event, CLICK_STATE, held.clicks) };
            post(event, held.flags);
            return;
        }
        let Some(&(_, key)) = KEYS.iter().find(|(evdev, _)| *evdev == code) else { return };
        let event = unsafe { CGEventCreateKeyboardEvent(self.source, key, down) };
        if let Some(&(_, flag)) = MODIFIERS.iter().find(|(modifier, _)| *modifier == key) {
            held.flags = if down { held.flags | flag } else { held.flags & !flag };
            unsafe { CGEventSetType(event, FLAGS_CHANGED) };
        }
        post(event, held.flags);
    }

    /// Types text (see typing.rs): each character as a key that makes just that, whatever the keyboard's
    /// layout, or as a US keyboard's key while Control, Option or Command makes a shortcut of it.
    pub fn text(&self, text: &str) {
        if self.held.lock().unwrap().flags & !SHIFT_FLAG != 0 {
            return typing::by_keys(text, None, |code, down| self.key(code, down));
        }
        for character in typing::characters(text) {
            let mut units = [0; 2];
            let units = character.encode_utf16(&mut units);
            for down in [true, false] {
                let event = unsafe { CGEventCreateKeyboardEvent(self.source, 0, down) };
                if !event.is_null() {
                    unsafe { CGEventKeyboardSetUnicodeString(event, units.len(), units.as_ptr()) };
                }
                post(event, 0);
            }
        }
    }

    /// Text is typed at once here (see Linux).
    pub fn typed(&self) {}

    pub fn move_to(&self, x: i32, y: i32) {
        let mut held = self.held.lock().unwrap();
        let (left, top, right, bottom) = cached_bounds(&mut held);
        let along = |from: i32, to: i32, at: i32| from as f64 + (to - from) as f64 * at as f64 / POINTER_RANGE as f64;
        held.at = Point { x: along(left, right, x), y: along(top, bottom, y) };
        // A move while a button is held is a drag of the lowest one held.
        let kind = match held.buttons.trailing_zeros() as usize {
            button if button < BUTTONS as usize => BUTTON_EVENTS[button.min(2)].2,
            _ => MOUSE_MOVED,
        };
        let button = held.buttons.trailing_zeros().min(BUTTONS as u32 - 1);
        post(unsafe { CGEventCreateMouseEvent(self.source, kind, held.at, button) }, held.flags);
    }

    pub fn move_rel(&self, dx: i32, dy: i32) {
        let mut held = self.held.lock().unwrap();
        let (left, top, right, bottom) = cached_bounds(&mut held);
        held.at = Point {
            x: (held.at.x + f64::from(dx)).clamp(f64::from(left), f64::from(right.max(left))),
            y: (held.at.y + f64::from(dy)).clamp(f64::from(top), f64::from(bottom.max(top))),
        };
        let kind = match held.buttons.trailing_zeros() as usize {
            button if button < BUTTONS as usize => BUTTON_EVENTS[button.min(2)].2,
            _ => MOUSE_MOVED,
        };
        let button = held.buttons.trailing_zeros().min(BUTTONS as u32 - 1);
        let event = unsafe { CGEventCreateMouseEvent(self.source, kind, held.at, button) };
        if !event.is_null() {
            unsafe {
                CGEventSetIntegerValueField(event, MOUSE_DELTA_X, i64::from(dx));
                CGEventSetIntegerValueField(event, MOUSE_DELTA_Y, i64::from(dy));
            }
        }
        post(event, held.flags);
    }

    /// Scrolls by the client's pixels, up and right where positive.
    pub fn scroll(&self, horizontal: i32, vertical: i32) {
        let held = self.held.lock().unwrap();
        let event =
            unsafe { CGEventCreateScrollWheelEvent2(self.source, SCROLL_IN_PIXELS, 2, vertical, -horizontal, 0) };
        if !event.is_null() {
            unsafe {
                CGEventSetIntegerValueField(event, SCROLL_CONTINUOUS, 1);
                CGEventSetIntegerValueField(event, SCROLL_PHASE, SCROLL_PHASE_CHANGED);
            }
        }
        post(event, held.flags);
    }

    pub fn gamepad(&self, _buttons: u16, _axes: [i8; 4], _triggers: [u8; 2]) {}
}
