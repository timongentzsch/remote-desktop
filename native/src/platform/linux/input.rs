//! Keyboard and pointer injection through the kernel's uinput interface, which every desktop accepts.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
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
const ABS_Z: u16 = 2;
const ABS_RX: u16 = 3;
const ABS_RY: u16 = 4;
const ABS_RZ: u16 = 5;
const ABS_HAT0X: u16 = 16;
const ABS_HAT0Y: u16 = 17;
// Xbox 360 gamepad button codes (linux/input-event-codes.h)
const BTN_SOUTH: u16 = 0x130;
const BTN_EAST: u16 = 0x131;
const BTN_NORTH: u16 = 0x133;
const BTN_WEST: u16 = 0x134;
const BTN_TL: u16 = 0x136;
const BTN_TR: u16 = 0x137;
const BTN_SELECT: u16 = 0x13A;
const BTN_START: u16 = 0x13B;
const BTN_MODE: u16 = 0x13C;
const BTN_THUMBL: u16 = 0x13D;
const BTN_THUMBR: u16 = 0x13E;
const BTN_DPAD_UP: u16 = 0x220;
const BTN_DPAD_DOWN: u16 = 0x221;
const BTN_DPAD_LEFT: u16 = 0x222;
const BTN_DPAD_RIGHT: u16 = 0x223;
const GAMEPAD_BUTTONS: [u16; 15] = [
    BTN_SOUTH,
    BTN_EAST,
    BTN_WEST,
    BTN_NORTH,
    BTN_TL,
    BTN_TR,
    BTN_SELECT,
    BTN_START,
    BTN_THUMBL,
    BTN_THUMBR,
    BTN_DPAD_UP,
    BTN_DPAD_DOWN,
    BTN_DPAD_LEFT,
    BTN_DPAD_RIGHT,
    BTN_MODE,
];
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
    gamepad: OnceLock<File>,
    modifiers: AtomicU8,
    /// How many texts, and keys after them, wait to be typed.
    typing: AtomicUsize,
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

/// What is typed in the background, in order.
enum Typing {
    Text(String),
    Key(u16, bool),
    /// Closes its channel once all before it is typed.
    Done(mpsc::Sender<()>),
}

pub struct Input {
    inner: Arc<Devices>,
    /// Background thread that owns `Typist` so 30–60 ms `SETTLE` sleeps never block the WS reader thread.
    typing_tx: OnceLock<mpsc::SyncSender<Typing>>,
}

/// Types `text`, as keys where the desktop takes no text or a modifier is held.
fn type_out(typist: &mut Typist, devices: &Devices, text: &str) {
    if devices.modifiers.load(Ordering::Relaxed) == 0 {
        match typist.write(text) {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => warn!("typed text goes by the keyboard's keys: {error}"),
        }
    }
    typing::by_keys(text, typist.layout(), |code, down| devices.key(code, down));
}

impl Input {
    /// A host that may not make its devices, as one whose user has no access to the kernel's device, shows
    /// the desktop without controlling it, says so to its clients (`problems`), and makes them once it may.
    pub fn open() -> Self {
        let input = Self {
            inner: Arc::new(Devices {
                devices: OnceLock::new(),
                gamepad: OnceLock::new(),
                modifiers: AtomicU8::new(0),
                typing: AtomicUsize::new(0),
            }),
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

    /// Presses or releases a key or, for codes from BTN_LEFT up, a pointer button: after text still being typed,
    /// so that Enter does not come before it.
    pub fn key(&self, code: u16, down: bool) {
        if self.inner.typing.load(Ordering::Acquire) > 0
            && let Some(tx) = self.typing_tx.get()
        {
            self.inner.typing.fetch_add(1, Ordering::AcqRel);
            let _ = tx.send(Typing::Key(code, down));
        } else {
            self.inner.key(code, down);
        }
    }

    /// Types text (see typing.rs) on a dedicated worker thread so compositor `SETTLE` sleeps never stall input.
    pub fn text(&self, text: &str) {
        let tx = self.typing_tx.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<Typing>(64);
            let inner = self.inner.clone();
            std::thread::spawn(move || {
                let mut typist = Typist::open();
                while let Ok(next) = rx.recv() {
                    match next {
                        Typing::Text(text) => type_out(&mut typist, &inner, &text),
                        Typing::Key(code, down) => inner.key(code, down),
                        Typing::Done(done) => {
                            drop(done);
                            continue;
                        }
                    }
                    inner.typing.fetch_sub(1, Ordering::AcqRel);
                }
            });
            tx
        });
        self.inner.typing.fetch_add(1, Ordering::AcqRel);
        if tx.try_send(Typing::Text(text.to_owned())).is_err() {
            self.inner.typing.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Waits until the text given so far is typed.
    pub fn typed(&self) {
        let (done, typed) = mpsc::channel();
        if let Some(tx) = self.typing_tx.get()
            && tx.send(Typing::Done(done)).is_ok()
        {
            let _ = typed.recv();
        }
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

    /// Injects Xbox 360 gamepad state through a lazily created uinput device.
    pub fn gamepad(&self, buttons: u16, axes: [i8; 4], triggers: [u8; 2]) {
        let pad = match self.inner.gamepad.get() {
            Some(file) => file,
            None => {
                let Ok(file) = gamepad_device() else { return };
                let _ = self.inner.gamepad.set(file);
                let Some(file) = self.inner.gamepad.get() else { return };
                file
            }
        };
        let mut events = [(0u16, 0u16, 0i32); GAMEPAD_BUTTONS.len() + 8];
        for (bit, &code) in GAMEPAD_BUTTONS.iter().enumerate() {
            events[bit] = (EV_KEY, code, i32::from((buttons >> bit) & 1));
        }
        let hat_x = i32::from((buttons >> 13) & 1) - i32::from((buttons >> 12) & 1);
        let hat_y = i32::from((buttons >> 11) & 1) - i32::from((buttons >> 10) & 1);
        let base = GAMEPAD_BUTTONS.len();
        events[base] = (EV_ABS, ABS_X, i32::from(axes[0]) * 256);
        events[base + 1] = (EV_ABS, ABS_Y, i32::from(axes[1]) * 256);
        events[base + 2] = (EV_ABS, ABS_RX, i32::from(axes[2]) * 256);
        events[base + 3] = (EV_ABS, ABS_RY, i32::from(axes[3]) * 256);
        events[base + 4] = (EV_ABS, ABS_Z, i32::from(triggers[0]));
        events[base + 5] = (EV_ABS, ABS_RZ, i32::from(triggers[1]));
        events[base + 6] = (EV_ABS, ABS_HAT0X, hat_x);
        events[base + 7] = (EV_ABS, ABS_HAT0Y, hat_y);
        emit(pad, &events);
    }
}

fn gamepad_device() -> io::Result<File> {
    let file = OpenOptions::new().write(true).open(DEVICE)?;
    let control = |request: u32, argument: usize| match unsafe { libc::ioctl(file.as_raw_fd(), request as _, argument) }
    {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    };
    control(UI_SET_EVBIT, EV_KEY as usize)?;
    for &code in &GAMEPAD_BUTTONS {
        control(UI_SET_KEYBIT, code as usize)?;
    }
    control(UI_SET_EVBIT, EV_ABS as usize)?;
    let axes = [
        (ABS_X, -32768, 32767),
        (ABS_Y, -32768, 32767),
        (ABS_RX, -32768, 32767),
        (ABS_RY, -32768, 32767),
        (ABS_Z, 0, 255),
        (ABS_RZ, 0, 255),
        (ABS_HAT0X, -1, 1),
        (ABS_HAT0Y, -1, 1),
    ];
    for (code, min, max) in axes {
        control(UI_SET_ABSBIT, code as usize)?;
        let axis = AbsoluteSetup { code, info: [0, min, max, 0, 0, 0] };
        control(UI_ABS_SETUP, &raw const axis as usize)?;
    }
    let name = b"Remote desktop Xbox 360 gamepad";
    let mut setup = Setup { id: [3, 0x045E, 0x028E, 0x0110], name: [0; 80], effects: 0 };
    setup.name[..name.len()].copy_from_slice(name);
    control(UI_DEV_SETUP, &raw const setup as usize)?;
    control(UI_DEV_CREATE, 0)?;
    Ok(file)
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
    let to_ev =
        |&(type_, code, value)| libc::input_event { time: libc::timeval { tv_sec: 0, tv_usec: 0 }, type_, code, value };
    let mut stack =
        [libc::input_event { time: libc::timeval { tv_sec: 0, tv_usec: 0 }, type_: 0, code: 0, value: 0 }; 32];
    let overflow;
    let batch: &[libc::input_event] = if events.len() < stack.len() {
        for (dst, ev) in stack.iter_mut().zip(events.iter()) {
            *dst = to_ev(ev);
        }
        stack[events.len()] = to_ev(&(EV_SYN, 0, 0));
        &stack[..=events.len()]
    } else {
        overflow = events.iter().chain([&(EV_SYN, 0, 0)]).map(to_ev).collect::<Vec<_>>();
        &overflow
    };
    let bytes = unsafe { std::slice::from_raw_parts(batch.as_ptr().cast::<u8>(), size_of_val(batch)) };
    // An event the kernel refuses (an out-of-range code from the client) is simply not injected.
    let _ = device.write_all(bytes);
}
