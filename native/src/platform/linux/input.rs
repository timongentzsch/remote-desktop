//! Keyboard and pointer injection through the kernel's uinput interface, which every desktop accepts.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock, mpsc};

use super::typing::Typist;
use crate::typing::{self, BTN_LEFT, BUTTONS};

/// The kernel's device through which input devices are made.
pub const DEVICE: &str = "/dev/uinput";
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_HI_RES: u16 = 11;
const REL_HWHEEL_HI_RES: u16 = 12;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
/// Keyboard codes below KEY_MICMUTE.
const KEYS: u16 = 248;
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

struct Devices {
    devices: OnceLock<[File; 2]>,
    modifiers: AtomicU8,
}

impl Devices {
    fn emit(&self, to_pointer: bool, events: &[(u16, u16, i32)]) {
        if let Some(devices) = self.devices.get() {
            emit(&devices[usize::from(to_pointer)], events);
        }
    }

    fn key(&self, code: u16, down: bool) {
        typing::modifier(&self.modifiers, code, down);
        self.emit(code >= BTN_LEFT, &[(EV_KEY, code, down as i32)]);
    }
}

pub struct Input {
    inner: Arc<Devices>,
    /// Background thread that owns `Typist` so 30–60 ms `SETTLE` sleeps never block the WS reader thread.
    typing_tx: OnceLock<mpsc::SyncSender<String>>,
}

impl Input {
    /// A host that may not make its devices, as one whose user has no access to the kernel's device, shows
    /// the desktop without controlling it, says so to its clients (`problems`), and makes them once it may.
    pub fn open() -> Self {
        let input = Self {
            inner: Arc::new(Devices { devices: OnceLock::new(), modifiers: AtomicU8::new(0) }),
            typing_tx: OnceLock::new(),
        };
        if let Err(error) = input.make() {
            warn!("cannot control the desktop: {DEVICE}: {error}; run `remote-desktop install`");
        }
        input
    }

    fn make(&self) -> io::Result<()> {
        if self.inner.devices.get().is_none() {
            let keyboard = device("Remote desktop keyboard", &(1..KEYS).collect::<Vec<_>>(), &[], &[])?;
            let pointer = device(
                "Remote desktop pointer",
                &(BTN_LEFT..BTN_LEFT + BUTTONS).collect::<Vec<_>>(),
                &[REL_X, REL_Y, REL_HWHEEL, REL_WHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES],
                &[ABS_X, ABS_Y],
            )?;
            let _ = self.inner.devices.set([keyboard, pointer]);
        }
        Ok(())
    }

    /// What keeps the host from controlling the desktop, in words for the client's page.
    pub fn problems(&self) -> Vec<&'static str> {
        if self.make().is_ok() { Vec::new() } else { vec![NO_DEVICES] }
    }

    /// Presses or releases a key or, for codes from BTN_LEFT up, a pointer button.
    pub fn key(&self, code: u16, down: bool) {
        self.inner.key(code, down);
    }

    /// Types text (see typing.rs) on a dedicated worker thread so compositor `SETTLE` sleeps never stall input.
    pub fn text(&self, text: &str) {
        let tx = self.typing_tx.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<String>(64);
            let inner = self.inner.clone();
            std::thread::spawn(move || {
                let mut typist = Typist::open();
                while let Ok(chunk) = rx.recv() {
                    if inner.modifiers.load(Ordering::Relaxed) == 0 {
                        match typist.write(&chunk) {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(error) => warn!("typed text goes by the keyboard's keys: {error}"),
                        }
                    }
                    typing::by_keys(&chunk, typist.layout(), |code, down| inner.key(code, down));
                }
            });
            tx
        });
        let _ = tx.try_send(text.to_owned());
    }

    /// Moves the pointer to a position given in 0..=65535 on each axis.
    pub fn move_to(&self, x: i32, y: i32) {
        self.inner.emit(true, &[(EV_ABS, ABS_X, x), (EV_ABS, ABS_Y, y)]);
    }

    /// Moves the pointer relatively (for pointer lock / 3D / CAD).
    pub fn move_rel(&self, dx: i32, dy: i32) {
        self.inner.emit(true, &[(EV_REL, REL_X, dx), (EV_REL, REL_Y, dy)]);
    }

    /// Scrolls by high-resolution wheel units, 120 per notch.
    pub fn scroll(&self, horizontal: i32, vertical: i32) {
        self.inner.emit(true, &[(EV_REL, REL_HWHEEL_HI_RES, horizontal), (EV_REL, REL_WHEEL_HI_RES, vertical)]);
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
