//! The controls of a window, as programs tell them to screen readers through UI Automation.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible,
};
use windows::core::{BOOL, BSTR, PWSTR};

use crate::platform::agent::{self, Controls, Element, Elements, no_window};
use crate::screen::Screen;

/// How long a program may take to answer, in milliseconds: one that hangs must not hold up the agent.
const PATIENCE: u32 = 1500;
/// Chromium begins to tell of its page once somebody asks. It gets this long to.
const WAKING: Duration = Duration::from_secs(2);

fn control(kind: UIA_CONTROLTYPE_ID) -> Option<&'static str> {
    #[allow(non_upper_case_globals)] // they are Windows' names
    Some(match kind {
        UIA_ButtonControlTypeId | UIA_SplitButtonControlTypeId => "button",
        UIA_CheckBoxControlTypeId => "checkbox",
        UIA_ComboBoxControlTypeId => "combobox",
        UIA_DataItemControlTypeId => "row",
        UIA_DocumentControlTypeId => "textarea",
        UIA_EditControlTypeId => "textfield",
        UIA_HyperlinkControlTypeId => "link",
        UIA_ListItemControlTypeId => "listitem",
        UIA_MenuItemControlTypeId => "menuitem",
        UIA_RadioButtonControlTypeId => "radiobutton",
        UIA_SliderControlTypeId => "slider",
        UIA_SpinnerControlTypeId => "spinbutton",
        UIA_TabItemControlTypeId => "tab",
        UIA_TreeItemControlTypeId => "treeitem",
        _ => return None,
    })
}

fn failed(error: windows::core::Error) -> String {
    format!("The controls could not be read: {error}")
}

fn automation() -> windows::core::Result<IUIAutomation2> {
    // COM for every thread of the host: the elements are used from others than the one that found them.
    static COM: OnceLock<windows::core::Result<()>> = OnceLock::new();
    COM.get_or_init(|| unsafe { CoIncrementMTAUsage() }.map(drop)).clone()?;
    unsafe {
        let automation: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        automation.SetConnectionTimeout(PATIENCE)?;
        automation.SetTransactionTimeout(PATIENCE)?;
        Ok(automation)
    }
}

/// Runs `work` with places told in the screen's own pixels, also where Windows enlarges what is on it.
pub fn in_pixels<T>(work: impl FnOnce() -> T) -> T {
    let before = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let done = work();
    unsafe { SetThreadDpiAwarenessContext(before) };
    done
}

/// The windows that are open, whether or not others cover them.
fn windows() -> Vec<HWND> {
    extern "system" fn add(window: HWND, to: LPARAM) -> BOOL {
        if unsafe { IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() } && !title(window).is_empty() {
            unsafe { &mut *(to.0 as *mut Vec<HWND>) }.push(window);
        }
        true.into()
    }
    let mut all = Vec::new();
    let _ = unsafe { EnumWindows(Some(add), LPARAM(&raw mut all as isize)) };
    all
}

fn title(window: HWND) -> String {
    let mut text = [0; 512];
    let length = unsafe { GetWindowTextW(window, &mut text) };
    String::from_utf16_lossy(&text[..length as usize])
}

/// Whether it is of a browser or another program that is built on Chromium.
fn chromium(window: HWND) -> bool {
    let mut class = [0; 64];
    let length = unsafe { GetClassNameW(window, &mut class) };
    String::from_utf16_lossy(&class[..length as usize]).starts_with("Chrome_WidgetWin")
}

/// The name of the window's program, without its folder and ending.
fn program(window: HWND) -> Option<String> {
    let (mut id, mut path, mut length) = (0, [0; 1024], 1024);
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut id));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).ok()?;
        let read = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut length);
        let _ = CloseHandle(process);
        read.ok()?;
    }
    let path = String::from_utf16_lossy(&path[..length as usize]);
    Some(std::path::Path::new(&path).file_stem()?.to_string_lossy().into_owned())
}

/// The screen that the middle of the keyboard's window is on, and the window's title and program.
pub fn focused() -> Option<(String, String)> {
    let window = unsafe { GetForegroundWindow() };
    let mut place = RECT::default();
    unsafe { GetWindowRect(window, &mut place) }.ok()?;
    let (x, y) = ((place.left + place.right) / 2, (place.top + place.bottom) / 2);
    let middle = RECT { left: x, top: y, right: x + 1, bottom: y + 1 };
    let screen = super::screens().ok()?.into_iter().find(|screen| seen(middle, screen).is_some())?;
    Some((screen.name, format!("{} ({})", title(window), program(window).unwrap_or_default())))
}

pub fn last_input() -> Option<Duration> {
    let mut last = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    let idle = unsafe { GetLastInputInfo(&mut last).as_bool().then(|| GetTickCount().wrapping_sub(last.dwTime)) };
    idle.map(|idle| Duration::from_millis(idle.into()))
}

/// The part of `place` that is on `screen`, if any.
fn seen(place: RECT, screen: &Screen) -> Option<RECT> {
    let seen = RECT {
        left: place.left.max(screen.x),
        top: place.top.max(screen.y),
        right: place.right.min(screen.x + screen.width),
        bottom: place.bottom.min(screen.y + screen.height),
    };
    (seen.left < seen.right && seen.top < seen.bottom).then_some(seen)
}

pub fn elements(screen: &Screen, window: Option<&str>) -> Result<Elements, String> {
    let wanted = match window {
        None => vec![unsafe { GetForegroundWindow() }],
        Some(part) => {
            let part = part.to_lowercase();
            let all: Vec<_> = windows().into_iter().map(|w| (w, program(w).unwrap_or_default())).collect();
            let named = |name: &str| name.to_lowercase().contains(&part);
            let found: Vec<_> = all.iter().filter(|(w, name)| named(name) || named(&title(*w))).map(|w| w.0).collect();
            if found.is_empty() {
                return Err(no_window(all.into_iter().map(|(_, name)| name).collect()));
            }
            found
        }
    };
    let automation = automation().map_err(failed)?;
    let (mut all, mut told, mut complete) = (Vec::new(), Vec::new(), true);
    for window in wanted.into_iter().filter(|window| !window.is_invalid()) {
        // One that does not answer in time leaves the others.
        let (asked, before) = (Instant::now(), all.len());
        loop {
            all.truncate(before);
            told.truncate(before);
            complete &= unsafe { tell(&automation, window, screen, &mut all, &mut told) }.is_ok();
            let page = !chromium(window) || all[before..].iter().any(|element| element.role == "textarea");
            if page || asked.elapsed() > WAKING {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(Elements { all, complete, controls: Box::new(Listed(told)) })
}

/// Adds the controls of a window, which are all asked for in one question.
unsafe fn tell(
    automation: &IUIAutomation2,
    window: HWND,
    screen: &Screen,
    all: &mut Vec<Element>,
    told: &mut Vec<(IUIAutomationElement, BSTR)>,
) -> windows::core::Result<()> {
    unsafe {
        let request = automation.CreateCacheRequest()?;
        for property in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_HasKeyboardFocusPropertyId,
            UIA_ValueValuePropertyId,
            UIA_ToggleToggleStatePropertyId,
            UIA_SelectionItemIsSelectedPropertyId,
        ] {
            request.AddProperty(property)?;
        }
        let root = automation.ElementFromHandle(window)?;
        let found = root.FindAllBuildCache(TreeScope_Descendants, &automation.ControlViewCondition()?, &request)?;
        for index in 0..found.Length()? {
            let element = found.GetElement(index)?;
            let kind = element.CachedControlType()?;
            let (Some(role), Some(place)) = (control(kind), seen(element.CachedBoundingRectangle()?, screen)) else {
                continue;
            };
            if element.CachedIsOffscreen()?.as_bool() {
                continue;
            }
            let name = element.CachedName().unwrap_or_default();
            let secret = element.CachedIsPassword()?.as_bool();
            let said = |property| element.GetCachedPropertyValue(property).ok();
            // What is in a password field is nobody's business, of a long text some may be scrolled away,
            // and a link's address is not on the screen.
            let value = if secret {
                "hidden".into()
            } else if role == "checkbox" {
                said(UIA_ToggleToggleStatePropertyId).and_then(|v| i32::try_from(&v).ok()).unwrap_or(0).to_string()
            } else if said(UIA_SelectionItemIsSelectedPropertyId).is_some_and(|v| bool::try_from(&v) == Ok(true)) {
                "selected".into()
            } else if matches!(role, "textarea" | "link") {
                String::new()
            } else {
                let value = said(UIA_ValueValuePropertyId).and_then(|v| BSTR::try_from(&v).ok()).unwrap_or_default();
                Some(value.to_string()).filter(|value| !value.contains(['\r', '\n'])).unwrap_or_default()
            };
            all.push(Element {
                role: if secret { "passwordfield" } else { role }.into(),
                label: name.to_string(),
                value,
                at: Some((f64::from(place.left + place.right) / 2.0, f64::from(place.top + place.bottom) / 2.0)),
                enabled: element.CachedIsEnabled()?.as_bool(),
                focused: element.CachedHasKeyboardFocus()?.as_bool(),
            });
            told.push((element, name));
        }
    }
    Ok(())
}

/// The controls that were told of, and what they were called then.
struct Listed(Vec<(IUIAutomationElement, BSTR)>);

// They belong to no thread: see `automation`.
unsafe impl Send for Listed {}

impl Controls for Listed {
    fn act(&self, index: usize, text: Option<&str>, screen: &Screen) -> Result<(), String> {
        let (element, name) = &self.0[index];
        unsafe {
            let place = in_pixels(|| element.CurrentBoundingRectangle()).ok().and_then(|place| seen(place, screen));
            let hidden = element.CurrentIsOffscreen().map_or(true, |hidden| hidden.as_bool());
            if place.is_none() || hidden || element.CurrentName().as_ref() != Ok(name) {
                return Err(agent::GONE.into());
            }
            if !element.CurrentIsEnabled().is_ok_and(|enabled| enabled.as_bool()) {
                return Err(agent::DISABLED.into());
            }
            let why = |error: windows::core::Error, unable: &str| {
                if error.code().0 as u32 == UIA_E_TIMEOUT { agent::UNCERTAIN } else { unable }.to_owned()
            };
            if let Some(text) = text {
                return element
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .and_then(|field| field.SetValue(&BSTR::from(text)))
                    .map_err(|error| why(error, agent::NO_TEXT));
            }
            // What pressing means to it: pushing a button, ticking a box or choosing a row.
            element
                .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
                .and_then(|control| control.DoDefaultAction())
                .map_err(|error| why(error, agent::NO_PRESS))
        }
    }
}
