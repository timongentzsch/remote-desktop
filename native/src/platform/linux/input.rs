//! Keyboard and pointer injection through the kernel's uinput interface, which every desktop accepts.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use super::typing::Typist;
use crate::typing::{self, MODIFIERS};

/// The kernel's device through which input devices are made.
pub const DEVICE: &str = "/dev/uinput";
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_HI_RES: u16 = 11;
const REL_HWHEEL_HI_RES: u16 = 12;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
pub const KEY_LEFTSHIFT: u16 = 42;
/// Codes from here on are pointer buttons, not keys.
const BTN_MOUSE: u16 = 0x110;
/// The keyboard's codes run up to this one, which the kernel calls KEY_MICMUTE; the pointer has five buttons:
/// left, right, middle, back and forward.
const KEYS: u16 = 248;
const BUTTONS: u16 = 5;
/// Pointer positions arrive normalised to this range.
const ABS_RANGE: i32 = crate::screen::POINTER_RANGE;

// linux/uinput.h ioctls (identical on x86_64 and arm64)
const UI_DEV_CREATE: u32 = 0x5501;
const UI_DEV_SETUP: u32 = 0x405C_5503;
const UI_ABS_SETUP: u32 = 0x401C_5504;
const UI_SET_EVBIT: u32 = 0x4004_5564;
const UI_SET_KEYBIT: u32 = 0x4004_5565;
const UI_SET_RELBIT: u32 = 0x4004_5566;
const UI_SET_ABSBIT: u32 = 0x4004_5567;

/// struct uinput_setup
#[repr(C)]
struct Setup {
    id: [u16; 4], // bus, vendor, product, version
    name: [u8; 80],
    effects: u32,
}

/// struct uinput_abs_setup
#[repr(C)]
struct AbsoluteSetup {
    code: u16,
    info: [i32; 6], // value, minimum, maximum, fuzz, flat, resolution
}

/// What a client is told of a host that may not make its devices.
const NO_DEVICES: &str =
    "The host may not use /dev/uinput, so it cannot control its desktop. On the host, run: remote-desktop install";

pub struct Input {
    /// The keyboard and the pointer, once the host could make them.
    devices: OnceLock<[File; 2]>,
    /// Which of `MODIFIERS` are held down, a bit each.
    modifiers: AtomicU8,
    /// What types text into the desktop, once some was to be typed.
    typist: OnceLock<Mutex<Typist>>,
}

impl Input {
    /// A host that may not make its devices, as one whose user has no access to the kernel's device, shows
    /// the desktop without controlling it, says so to its clients (`problems`), and makes them once it may.
    pub fn open() -> Self {
        let input = Self { devices: OnceLock::new(), modifiers: AtomicU8::new(0), typist: OnceLock::new() };
        if let Err(error) = input.make() {
            warn!("cannot control the desktop: {DEVICE}: {error}; run `remote-desktop install`");
        }
        input
    }

    /// Makes the keyboard and the pointer, unless they are there.
    fn make(&self) -> io::Result<()> {
        if self.devices.get().is_none() {
            let keyboard = device("Remote desktop keyboard", &(1..KEYS).collect::<Vec<_>>(), &[], &[])?;
            let pointer = device(
                "Remote desktop pointer",
                &(BTN_MOUSE..BTN_MOUSE + BUTTONS).collect::<Vec<_>>(),
                &[REL_HWHEEL, REL_WHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES],
                &[ABS_X, ABS_Y],
            )?;
            let _ = self.devices.set([keyboard, pointer]);
        }
        Ok(())
    }

    /// What keeps the host from controlling the desktop, in words for the client's page.
    pub fn problems(&self) -> Vec<&'static str> {
        if self.make().is_ok() { Vec::new() } else { vec![NO_DEVICES] }
    }

    fn emit(&self, to_pointer: bool, events: &[(u16, u16, i32)]) {
        if let Some(devices) = self.devices.get() {
            emit(&devices[usize::from(to_pointer)], events);
        }
    }

    /// Presses or releases a key or, for codes from BTN_MOUSE up, a pointer button.
    pub fn key(&self, code: u16, down: bool) {
        if let Some(modifier) = MODIFIERS.iter().position(|&modifier| modifier == code) {
            let _ = if down {
                self.modifiers.fetch_or(1 << modifier, Ordering::Relaxed)
            } else {
                self.modifiers.fetch_and(!(1 << modifier), Ordering::Relaxed)
            };
        }
        self.emit(code >= BTN_MOUSE, &[(EV_KEY, code, down as i32)]);
    }

    /// Types text (see typing.rs): as it is where the desktop has a way to, and as keys where it has none,
    /// where that way fails, and while a modifier makes a shortcut of it.
    pub fn text(&self, text: &str) {
        let mut typist = self.typist.get_or_init(|| Mutex::new(Typist::open())).lock().unwrap();
        if self.modifiers.load(Ordering::Relaxed) == 0 {
            match typist.write(text) {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => warn!("typed text goes by the keyboard's keys: {error}"),
            }
        }
        typing::by_keys(text, typist.layout(), |code, down| self.key(code, down));
    }

    /// Moves the pointer to a position given in 0..=65535 on each axis.
    pub fn move_to(&self, x: i32, y: i32) {
        self.emit(true, &[(EV_ABS, ABS_X, x), (EV_ABS, ABS_Y, y)]);
    }

    /// Scrolls by high-resolution wheel units, 120 per notch.
    pub fn scroll(&self, horizontal: i32, vertical: i32) {
        self.emit(true, &[(EV_REL, REL_HWHEEL_HI_RES, horizontal), (EV_REL, REL_WHEEL_HI_RES, vertical)]);
    }
}

fn device(name: &str, keys: &[u16], relative: &[u16], absolute: &[u16]) -> io::Result<File> {
    let file = OpenOptions::new().write(true).open(DEVICE)?;
    let control = |request: u32, argument: usize| match unsafe { libc::ioctl(file.as_raw_fd(), request as _, argument) }
    {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    };
    for (event, set_bit, codes) in
        [(EV_KEY, UI_SET_KEYBIT, keys), (EV_REL, UI_SET_RELBIT, relative), (EV_ABS, UI_SET_ABSBIT, absolute)]
    {
        if !codes.is_empty() {
            control(UI_SET_EVBIT, event as usize)?;
        }
        for &code in codes {
            control(set_bit, code as usize)?;
        }
    }
    let mut setup = Setup { id: [6, 1, 1, 1], name: [0; 80], effects: 0 }; // bus 6 = virtual
    setup.name[..name.len()].copy_from_slice(name.as_bytes());
    control(UI_DEV_SETUP, &raw const setup as usize)?;
    for &code in absolute {
        let axis = AbsoluteSetup { code, info: [0, 0, ABS_RANGE, 0, 0, 0] };
        control(UI_ABS_SETUP, &raw const axis as usize)?;
    }
    control(UI_DEV_CREATE, 0)?;
    Ok(file)
}

/// Writes (type, code, value) events followed by a sync report, as one write so they arrive together.
fn emit(mut device: &File, events: &[(u16, u16, i32)]) {
    let batch: Vec<libc::input_event> = events
        .iter()
        .chain([&(EV_SYN, 0, 0)])
        .map(|&(type_, code, value)| libc::input_event {
            time: libc::timeval { tv_sec: 0, tv_usec: 0 },
            type_,
            code,
            value,
        })
        .collect();
    let bytes = unsafe { std::slice::from_raw_parts(batch.as_ptr().cast::<u8>(), size_of_val(&batch[..])) };
    // An event the kernel refuses (an out-of-range code from the client) is simply not injected.
    let _ = device.write_all(bytes);
}
