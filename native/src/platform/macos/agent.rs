//! What an agent gets of a Mac: the controls through Accessibility (elements.m), and its captions (caption.m).

use super::screens;
use crate::platform::agent::{Agent, Controls, Element, Elements, no_window};
use crate::screen::Screen;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::time::Duration;

/// Events as from the keyboard and mouse, the host's own among them (see input.rs).
const HID_SYSTEM_STATE: i32 = 1;
const ANY_INPUT: u32 = !0;

type Found = extern "C" fn(*mut c_void, *const c_char, *const c_char, *const c_char, f64, f64, bool, bool);

unsafe extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state: i32, kind: u32) -> f64;

    // In elements.m.
    fn focused_window(name: *mut c_char, size: c_int, x: *mut f64, y: *mut f64) -> bool;
    fn elements(
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        named: *const c_char,
        tell: Found,
        to: *mut c_void,
        complete: *mut bool,
    ) -> *mut c_void;
    fn forget_elements(listed: *mut c_void);
    fn let_pages_sleep();
    fn use_element(
        listed: *mut c_void,
        index: usize,
        value: *const c_char,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> *const c_char;

    // In caption.m.
    fn caption_show(words: *const c_char, seconds: f64, x: f64, y: f64, width: f64, height: f64);
    fn caption_hide();
}

pub struct Desktop;

impl Agent for Desktop {
    const ELEMENTS: bool = true;
    const CAPTIONS: bool = true;

    fn focused() -> Option<(String, String)> {
        let (mut name, mut x, mut y) = ([0 as c_char; 1024], 0.0, 0.0);
        if !unsafe { focused_window(name.as_mut_ptr(), name.len() as c_int, &mut x, &mut y) } {
            return None;
        }
        let inside = |from: i32, length: i32, at: f64| (from as f64..(from + length) as f64).contains(&at);
        let screen = screens().ok()?.into_iter().find(|s| inside(s.x, s.width, x) && inside(s.y, s.height, y))?;
        Some((screen.name, text(name.as_ptr())))
    }

    fn last_input() -> Option<Duration> {
        let idle = unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, ANY_INPUT) };
        Duration::try_from_secs_f64(idle).ok()
    }

    fn elements(screen: &Screen, window: Option<&str>) -> Result<Elements, String> {
        extern "C" fn tell(
            to: *mut c_void,
            role: *const c_char,
            label: *const c_char,
            value: *const c_char,
            x: f64,
            y: f64,
            enabled: bool,
            focused: bool,
        ) {
            let all = unsafe { &mut *to.cast::<Vec<Element>>() };
            all.push(Element {
                role: text(role),
                label: text(label),
                value: text(value),
                at: Some((x, y)),
                enabled,
                focused,
            });
        }
        let window = window.map(CString::new).transpose().map_err(|_| "Invalid text.")?;
        let named = window.as_ref().map_or(std::ptr::null(), |window| window.as_ptr());
        let (mut all, mut complete) = (Vec::<Element>::new(), false);
        let (x, y, width, height) = bounds(screen);
        let listed = unsafe { elements(x, y, width, height, named, tell, (&raw mut all).cast(), &mut complete) };
        if listed.is_null() {
            return Err(no_window(all.into_iter().map(|program| program.label).collect()));
        }
        Ok(Elements { all, complete, controls: Box::new(Listed(listed)) })
    }

    fn agent_left() {
        unsafe { let_pages_sleep() }
    }

    fn show_caption(words: &str, lasting: Duration, screen: &Screen) {
        let Ok(words) = CString::new(words) else { return };
        let (x, y, width, height) = bounds(screen);
        unsafe { caption_show(words.as_ptr(), lasting.as_secs_f64(), x, y, width, height) }
    }

    fn hide_caption() {
        unsafe { caption_hide() }
    }
}

struct Listed(*mut c_void);

// Accessibility's elements may be used from any thread.
unsafe impl Send for Listed {}

impl Drop for Listed {
    fn drop(&mut self) {
        unsafe { forget_elements(self.0) }
    }
}

impl Controls for Listed {
    fn act(&self, index: usize, value: Option<&str>, screen: &Screen) -> Result<(), String> {
        let value = value.map(CString::new).transpose().map_err(|_| "Invalid text.")?;
        let value = value.as_ref().map_or(std::ptr::null(), |value| value.as_ptr());
        let (x, y, width, height) = bounds(screen);
        let problem = unsafe { use_element(self.0, index, value, x, y, width, height) };
        if problem.is_null() { Ok(()) } else { Err(text(problem)) }
    }
}

fn text(from: *const c_char) -> String {
    unsafe { CStr::from_ptr(from) }.to_string_lossy().into_owned()
}

fn bounds(screen: &Screen) -> (f64, f64, f64, f64) {
    (screen.x.into(), screen.y.into(), screen.width.into(), screen.height.into())
}
