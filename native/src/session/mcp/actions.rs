//! One bounded input plan. Parsing finishes before any key or button goes down.
use super::{Access, Host, caption};
use crate::{
    platform::Input,
    screen::{self, POINTER_RANGE},
    typing::{self, ALT, CTRL, META},
};
use serde_json::Value;
use std::time::Duration;

pub(super) const MAX_SCROLL: i64 = 4000;
pub(super) const MAX_ACTIONS: usize = 8;
pub(super) const MAX_WAIT_MS: u64 = 10_000;
pub(super) const MAX_REPEAT: u64 = 100;
/// Characters of a call, typed in pieces of `typing::MOST`.
pub(super) const MAX_TEXT: usize = 4000;
pub(super) const MAX_VIA: usize = 64;
const DRAG_STEPS: usize = 20;
const STEP: Duration = Duration::from_millis(12);
const ENTER: u16 = 28;
const TAB: u16 = 15;
const MAX_CHORD: usize = 5;
const NO_ELEMENT: &str = "There is no such element. List them again.";

type Point = (i32, i32);
pub(super) struct Action {
    held: Vec<u16>,
    kind: Step,
    caption: Option<String>,
}

enum Step {
    Move(Point),
    Click(Point, u16, u8),
    Drag(Point, Vec<Point>),
    Scroll(Point, i32, i32),
    Type(String),
    Press(Vec<u16>, Duration, u64),
    Pause(Duration),
    Use(usize, Option<String>),
}

impl Action {
    /// Whether this takes the pointer or the keyboard, which a person at the host may be using.
    pub(super) fn takes_hands(&self) -> bool {
        !matches!(self.kind, Step::Pause(_) | Step::Use(..))
    }

    /// How long this waits or holds keys, at least.
    fn lasts(&self) -> Duration {
        match self.kind {
            Step::Pause(duration) => duration,
            Step::Press(_, duration, times) => duration * times as u32,
            _ => Duration::ZERO,
        }
    }
}

// Scope every chord and button press to a single action, even on revocation.
struct Held<'a>(&'a Input, &'a [u16]);

impl<'a> Held<'a> {
    fn new(input: &'a Input, codes: &'a [u16]) -> Self {
        for &code in codes {
            input.key(code, true);
        }
        Self(input, codes)
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        for &code in self.1.iter().rev() {
            self.0.key(code, false);
        }
    }
}

impl Access {
    /// Whether every control that `actions` use was told of, before the first of them is done.
    pub(super) fn knows(&self, actions: &[Action]) -> Result<(), String> {
        let count = self.listed.lock().unwrap().as_ref().map_or(0, |(count, _)| *count);
        let unknown = |action: &Action| matches!(action.kind, Step::Use(index, _) if index >= count);
        if actions.iter().any(unknown) { Err(NO_ELEMENT.into()) } else { Ok(()) }
    }

    pub(super) fn send(&self, host: &Host, action: &Action) -> Result<(), String> {
        let screens = self.check(host)?;
        self.say(host, action.caption.as_deref())?;
        let input = &host.input;
        if let Some(problem) = input.problems().first() {
            return Err(problem.to_string());
        }
        let place = |(x, y)| screen::place(&self.screen, &screens, x, y);
        let move_to = |p| {
            let (x, y) = place(p);
            input.move_to(x, y);
            (x, y)
        };
        let pause = |mut remaining: Duration| {
            while !remaining.is_zero() {
                let step = remaining.min(STEP);
                std::thread::sleep(step);
                self.ensure_active(host)?;
                remaining -= step;
            }
            Ok::<(), String>(())
        };
        let _guard = self.input.lock().unwrap();
        self.ensure_active(host)?;
        let _keys = Held::new(input, &action.held);
        match action.kind {
            Step::Type(ref value) => {
                for piece in value.split_inclusive(['\n', '\t']) {
                    self.ensure_active(host)?;
                    let text = piece.trim_end_matches(['\n', '\t']);
                    for part in text.chars().collect::<Vec<_>>().chunks(typing::MOST) {
                        input.text(&part.iter().collect::<String>());
                        input.typed();
                        self.ensure_active(host)?;
                    }
                    match piece.as_bytes().last() {
                        Some(b'\n') => drop(Held::new(input, &[ENTER])),
                        Some(b'\t') => drop(Held::new(input, &[TAB])),
                        _ => {}
                    }
                }
            }
            Step::Move(point) => {
                move_to(point);
            }
            Step::Click(point, button, count) => {
                move_to(point);
                for _ in 0..count {
                    Held::new(input, &[button]);
                }
            }
            Step::Scroll(point, dx, dy) => {
                move_to(point);
                input.scroll(dx, -dy);
            }
            Step::Drag(from, ref path) => {
                let mut last = move_to(from);
                let _button = Held::new(input, &[typing::BTN_LEFT]);
                // Keep short gestures smooth. Every supplied waypoint is visited.
                let steps = DRAG_STEPS.div_ceil(path.len()) as i32;
                for &point in path {
                    let end = place(point);
                    for i in 1..=steps {
                        pause(STEP)?;
                        let at = |x: i32, y: i32| x + (y - x) * i / steps;
                        input.move_to(at(last.0, end.0), at(last.1, end.1));
                    }
                    last = end;
                }
            }
            Step::Press(ref keys, duration, times) => {
                for time in 0..times {
                    if time > 0 {
                        pause(STEP)?;
                    }
                    let _keys = Held::new(input, keys);
                    pause(duration)?;
                }
            }
            Step::Pause(duration) => pause(duration)?,
            Step::Use(index, ref text) => {
                let listed = self.listed.lock().unwrap();
                let (_, controls) = listed.as_ref().filter(|(count, _)| index < *count).ok_or(NO_ELEMENT)?;
                controls.act(index, text.as_deref(), &self.screen)?;
            }
        }
        Ok(())
    }
}

fn parse_action(name: Option<&str>, args: &Value, (width, height): (usize, usize)) -> Result<Action, String> {
    let mut fields = args.as_object().ok_or("Expected an object.")?.clone();
    let caption = caption(&mut fields)?;
    let tag = name.is_none().then(|| fields.remove("type")).flatten();
    let name = name.or_else(|| tag.as_ref()?.as_str()).ok_or("Missing action type.")?;
    let mut held = Vec::new();
    if matches!(name, "click" | "drag" | "scroll")
        && let Some(keys) = fields.remove("modifiers")
    {
        held = shortcut(keys.as_str().ok_or("Invalid modifiers.")?)?;
        if held.iter().any(|&key| !matches!(key, typing::CTRL | typing::ALT | typing::META | typing::SHIFT)) {
            return Err("Expected only modifiers.".into());
        }
    }
    let mut point = |x: &str, y: &str| -> Result<Point, String> {
        Ok((
            coordinate(&fields.remove(x).unwrap_or_default(), width)?,
            coordinate(&fields.remove(y).unwrap_or_default(), height)?,
        ))
    };
    let kind = match name {
        "type_text" => {
            let text = typeable(fields.remove("text"))?;
            if text.is_empty() {
                return Err("Invalid text.".into());
            }
            Step::Type(text)
        }
        "use_element" => {
            let id = fields.remove("id").and_then(|id| id.as_u64()).ok_or("Expected an id.")?;
            Step::Use(id as usize, fields.remove("text").map(|text| typeable(Some(text))).transpose()?)
        }
        "press" => {
            let keys = shortcut(fields.remove("keys").as_ref().and_then(Value::as_str).ok_or("Expected keys.")?)?;
            let hold = fields.remove("ms").map(duration).transpose()?.unwrap_or_default();
            let times = fields.remove("repeat").map_or(Some(1), |n| n.as_u64());
            let times = times.filter(|n| (1..=MAX_REPEAT).contains(n)).ok_or("Invalid repeat.")?;
            Step::Press(keys, hold, times)
        }
        "move" => Step::Move(point("x", "y")?),
        "click" => {
            let pos = point("x", "y")?;
            let (offset, count) = match fields.remove("button").as_ref().map_or(Some("left"), Value::as_str) {
                Some("left") => (0, 1),
                Some("right") => (1, 1),
                Some("middle") => (2, 1),
                Some("double") => (0, 2),
                Some("triple") => (0, 3),
                _ => return Err("Unknown button.".into()),
            };
            Step::Click(pos, typing::BTN_LEFT + offset, count)
        }
        "drag" => {
            let start = point("x", "y")?;
            let end = point("to_x", "to_y")?;
            let mut path = Vec::new();
            if let Some(via) = fields.remove("via") {
                for p in via.as_array().filter(|a| a.len() <= MAX_VIA).ok_or("Invalid path.")? {
                    if p.as_object().is_none_or(|o| o.len() != 2) {
                        return Err("Expected x and y.".into());
                    }
                    path.push((coordinate(&p["x"], width)?, coordinate(&p["y"], height)?));
                }
            }
            path.push(end);
            Step::Drag(start, path)
        }
        "scroll" => {
            let pos = point("x", "y")?;
            let mut delta = |key: &str| {
                fields
                    .remove(key)
                    .and_then(|v| v.as_i64())
                    .filter(|v| v.unsigned_abs() <= MAX_SCROLL as u64)
                    .ok_or("Invalid scroll amount.")
            };
            Step::Scroll(pos, delta("dx")? as i32, delta("dy")? as i32)
        }
        "wait" => Step::Pause(duration(fields.remove("ms").ok_or("Missing wait.")?)?),
        _ => return Err("Unknown tool.".into()),
    };
    if !fields.is_empty() {
        return Err("Unexpected argument.".into());
    }
    Ok(Action { held, kind, caption })
}

pub(super) fn plan(name: &str, args: &Value, size: (usize, usize)) -> Result<Vec<Action>, String> {
    if name != "sequence" {
        return short_enough(vec![parse_action(Some(name), args, size)?]);
    }
    let steps = args["actions"]
        .as_array()
        .filter(|steps| (1..=MAX_ACTIONS).contains(&steps.len()))
        .ok_or("Invalid action list.")?;
    let actions: Result<_, String> = steps
        .iter()
        .enumerate()
        .map(|(i, a)| parse_action(None, a, size).map_err(|e| format!("Step {} invalid. No input sent. {e}", i + 1)))
        .collect();
    short_enough(actions?)
}

/// A client gives up on a call after a while, and must not have its last steps done after that.
fn short_enough(actions: Vec<Action>) -> Result<Vec<Action>, String> {
    if actions.iter().map(Action::lasts).sum::<Duration>() > Duration::from_millis(MAX_WAIT_MS) {
        return Err("Waits and holds may take 10 seconds in all. No input sent.".into());
    }
    Ok(actions)
}

fn typeable(text: Option<Value>) -> Result<String, String> {
    let Some(Value::String(text)) = text else { return Err("Invalid text.".into()) };
    let typeable = |c: char| !c.is_control() || matches!(c, '\n' | '\t');
    if text.chars().count() > MAX_TEXT || !text.chars().all(typeable) {
        return Err("Invalid text.".into());
    }
    Ok(text)
}

fn duration(value: Value) -> Result<Duration, String> {
    value
        .as_u64()
        .filter(|ms| (1..=MAX_WAIT_MS).contains(ms))
        .map(Duration::from_millis)
        .ok_or("Invalid duration.".into())
}

fn coordinate(value: &Value, length: usize) -> Result<i32, String> {
    let pos = value.as_u64().filter(|&v| v < length as u64).ok_or("Point outside screenshot.")?;
    Ok(((2 * pos + 1) * POINTER_RANGE as u64 / (2 * length as u64)) as i32)
}

fn shortcut(keys: &str) -> Result<Vec<u16>, String> {
    let lower = keys.to_ascii_lowercase();
    let mut codes = Vec::new();
    for key in lower.split('+') {
        let code = match key {
            "ctrl" | "control" => CTRL,
            "alt" | "option" => ALT,
            "shift" => typing::SHIFT,
            "meta" | "cmd" | "super" => META,
            "enter" | "return" => ENTER,
            "tab" => TAB,
            "esc" | "escape" => 1,
            "space" => 57,
            "backspace" => 14,
            "delete" => 111,
            "up" | "arrowup" => 103,
            "down" | "arrowdown" => 108,
            "left" | "arrowleft" => 105,
            "right" | "arrowright" => 106,
            "home" => 102,
            "end" => 107,
            "pageup" => 104,
            "pagedown" => 109,
            "f11" => 87,
            "f12" => 88,
            _ if key.len() == 1 => {
                typing::key_for(key.chars().next().unwrap()).filter(|(_, shift)| !shift).ok_or("Unknown key.")?.0
            }
            _ => {
                58 + key
                    .strip_prefix('f')
                    .and_then(|n| n.parse::<u16>().ok())
                    .filter(|n| (1..=10).contains(n))
                    .ok_or("Unknown key.")?
            }
        };
        if codes.len() >= MAX_CHORD || codes.contains(&code) {
            return Err("Invalid shortcut.".into());
        }
        codes.push(code);
    }
    Ok(codes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn coordinates_stay_on_selected_screen() {
        for x in [json!(-1), json!(1.2), json!(1280), Value::Null] {
            assert!(coordinate(&x, 1280).is_err());
        }
        assert!(coordinate(&json!(0), 1280).unwrap() > 0);
        assert!(coordinate(&json!(1279), 1280).unwrap() < POINTER_RANGE);
    }

    #[test]
    fn validate_whole_sequence_before_touching_the_desktop() {
        let frame = (1280, 720);
        let first = json!({"type":"move","x":0,"y":719});
        let next = json!({"type":"press","keys":"Cmd+f"});
        let group = plan("sequence", &json!({"actions":[first,next]}), frame).unwrap();
        assert!(matches!(
            group.as_slice(),
            [Action { kind: Step::Move(_), .. }, Action { kind: Step::Press(_, _, 1), .. }]
        ));
        for bad in [
            json!({"type":"click","x":1280,"y":0}),
            json!({"type":"click","x":12,"y":0,"keys":["Shift"]}),
            json!({"type":"wait","ms":MAX_WAIT_MS + 1}),
            json!({"type":"screenshot"}),
            json!({"type":"click","x":0,"y":0,"modifiers":"Ctrl+z"}),
            json!({"type":"press","keys":"Shift","ms":0}),
            json!({"type":"press","keys":"Down","repeat":0}),
            json!({"type":"use_element","id":-1}),
            json!({"type":"use_element","id":1,"text":"\u{1b}"}),
            json!({"type":"press","keys":"Down","repeat":MAX_REPEAT + 1}),
            json!({"type":"drag","x":0,"y":0,"to_x":3,"to_y":3,"via":[{"x":1,"y":720}]}),
            json!({"type":"drag","x":0,"y":0,"to_x":3,"to_y":3,"via":vec![json!({"x":0,"y":0}); MAX_VIA+1]}),
            json!({"type":"sequence","actions":[first]}),
        ] {
            let error = plan("sequence", &json!({"actions":[first,bad]}), frame).err().unwrap();
            assert!(error.contains("Step 2 invalid"));
        }
        let long = |ms: u64| json!({"type":"press","keys":"Down","ms":ms,"repeat":5});
        assert!(plan("sequence", &json!({"actions":[long(1000), long(1000)]}), frame).is_ok());
        assert!(plan("sequence", &json!({"actions":[long(1000), long(1001)]}), frame).is_err());
        for actions in [vec![], vec![first; MAX_ACTIONS + 1]] {
            assert!(plan("sequence", &json!({"actions":actions}), frame).is_err());
        }
    }

    #[test]
    fn text_may_hold_line_breaks_and_tabs_but_no_other_control_characters() {
        let typed = |text: &str| plan("type_text", &json!({"text":text}), (1280, 720));
        assert!(typed("a\tb\n").is_ok() && typed(&"ü".repeat(MAX_TEXT)).is_ok());
        for bad in ["", "\u{1b}[A", "a\r\n", &"a".repeat(MAX_TEXT + 1)] {
            assert!(typed(bad).is_err());
        }
    }

    #[test]
    fn shortcuts_validate_the_entire_chord_before_input() {
        assert_eq!(shortcut("Ctrl+Shift+s").unwrap(), [29, typing::SHIFT, 31]);
        assert_eq!(shortcut("Meta+ArrowDown").unwrap(), [125, 108]);
        assert_eq!(shortcut("F12").unwrap(), [88]);
        for invalid in ["", "Ctrl+", "Ctrl+Ctrl", "Alt+missing", "F13"] {
            assert!(shortcut(invalid).is_err());
        }
    }
}
