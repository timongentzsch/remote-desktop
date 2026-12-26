//! The controls of a program's windows, as it tells them to screen readers over the accessibility bus (AT-SPI).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nix::sys::socket::UnixAddr;
use rustbus::connection::Timeout;
use rustbus::message_builder::{MarshalledMessage, MessageBuilder, MessageType};
use rustbus::params::{Container, Param};
use rustbus::wire::ObjectPath;
use rustbus::wire::unmarshal::traits::Variant;
use rustbus::{RpcConn, Unmarshal};

use crate::platform::agent::{self, Agent, Controls, Element, Elements, no_window};
use crate::screen::Screen;

/// A program that hangs, or a window of thousands of elements, must not hold up the agent's answer.
const PATIENCE: Duration = Duration::from_millis(250);
const WALK: Duration = Duration::from_millis(1500);
const DEEPEST: usize = 40;
/// Programs that only tell of their controls once somebody asks get this long to begin.
const WAKING: Duration = Duration::from_secs(1);

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";

/// Numbers of AT-SPI's states,
const ACTIVE: u32 = 1;
const CHECKED: u32 = 4;
const FOCUSED: u32 = 12;
const MULTI_LINE: u32 = 17;
const SELECTED: u32 = 23;
const SENSITIVE: u32 = 24;
const SHOWING: u32 = 25;
/// and of its roles.
const LABEL: u32 = 29;
const PASSWORD: u32 = 40;
const TEXTS: [u32; 2] = [61, 79];
const CHECKABLE: [u32; 6] = [7, 8, 44, 45, 62, 130];

fn control(role: u32) -> Option<&'static str> {
    Some(match role {
        7 => "checkbox",
        8 | 33 | 35 | 45 => "menuitem",
        11 => "combobox",
        32 => "listitem",
        37 => "tab",
        PASSWORD => "passwordfield",
        43 | 129 => "button",
        44 => "radiobutton",
        51 => "slider",
        52 => "spinbutton",
        61 | 79 => "textfield",
        62 => "togglebutton",
        88 => "link",
        90 => "row",
        91 => "treeitem",
        130 => "switch",
        _ => return None,
    })
}

/// Whether programs were asked here to tell of their controls.
static WOKEN: AtomicBool = AtomicBool::new(false);

/// An object of a program: the program's name on the bus, and the object's path there.
#[derive(Clone)]
struct Object(String, String);

struct Bus(RpcConn);

impl Bus {
    fn new(mut connection: RpcConn) -> Self {
        connection.set_filter(Box::new(|message| matches!(message.typ, MessageType::Reply | MessageType::Error)));
        Self(connection)
    }

    /// The accessibility bus. `wake` asks programs to tell of their controls, if nobody has yet.
    fn connect(wake: bool) -> Option<Self> {
        let mut session = Self::new(RpcConn::session_conn(Timeout::Duration(PATIENCE)).ok()?);
        let service = Object("org.a11y.Bus".into(), "/org/a11y/bus".into());
        let address: String = session.ask(&service, "org.a11y.Bus", "GetAddress", &[])?;
        if wake && !session.property::<bool>(&service, "org.a11y.Status", "IsEnabled").unwrap_or(true) {
            WOKEN.store(session.set_enabled(true), Ordering::Relaxed);
            std::thread::sleep(WAKING);
        }
        let mut parts = address.strip_prefix("unix:")?.split(',').filter_map(|part| part.split_once('='));
        let address = parts.find_map(|(key, value)| match key {
            "path" => UnixAddr::new(value).ok(),
            "abstract" => UnixAddr::new_abstract(value.as_bytes()).ok(),
            _ => None,
        })?;
        Some(Self::new(RpcConn::connect_to_path(address, Timeout::Duration(PATIENCE)).ok()?))
    }

    fn set_enabled(&mut self, on: bool) -> bool {
        let service = Object("org.a11y.Bus".into(), "/org/a11y/bus".into());
        let value = Param::from(Container::make_variant(Param::from(on)));
        let arguments = ["org.a11y.Status".into(), "IsEnabled".into(), value];
        self.call(&service, "org.freedesktop.DBus.Properties", "Set", &arguments).is_some()
    }

    fn call(&mut self, to: &Object, interface: &str, method: &str, with: &[Param]) -> Option<MarshalledMessage> {
        let mut message = MessageBuilder::new().call(method).on(&to.1).with_interface(interface).at(&to.0).build();
        message.body.push_old_params(with).ok()?;
        let serial = self.0.send_message(&mut message).ok()?.write_all().ok()?;
        let reply = self.0.wait_response(serial, Timeout::Duration(PATIENCE)).ok()?;
        (reply.typ == MessageType::Reply).then_some(reply)
    }

    fn ask<T: for<'a> Unmarshal<'a, 'a>>(
        &mut self,
        to: &Object,
        interface: &str,
        method: &str,
        with: &[Param],
    ) -> Option<T> {
        self.call(to, interface, method, with)?.body.parser().get().ok()
    }

    fn property<T: for<'a> Unmarshal<'a, 'a>>(&mut self, of: &Object, interface: &str, name: &str) -> Option<T> {
        let reply = self.call(of, "org.freedesktop.DBus.Properties", "Get", &[interface.into(), name.into()])?;
        reply.body.parser().get::<Variant>().ok()?.get().ok()
    }

    fn name(&mut self, of: &Object) -> String {
        self.property(of, ACCESSIBLE, "Name").unwrap_or_default()
    }

    fn role(&mut self, of: &Object) -> Option<u32> {
        self.ask(of, ACCESSIBLE, "GetRole", &[])
    }

    fn states(&mut self, of: &Object) -> impl Fn(u32) -> bool + use<> {
        let states = self.ask::<Vec<u32>>(of, ACCESSIBLE, "GetState", &[]).unwrap_or_default();
        move |state| states.first().is_some_and(|low| low & (1 << state) != 0)
    }

    fn children(&mut self, of: &Object) -> Vec<Object> {
        let children: Option<Vec<(String, ObjectPath<String>)>> = self.ask(of, ACCESSIBLE, "GetChildren", &[]);
        children.unwrap_or_default().into_iter().map(|(program, path)| Object(program, path.as_ref().into())).collect()
    }

    /// Whether `place` holds for a program's objects. No Wayland window knows where it is, and GTK 4 tells of
    /// places within its own window only.
    fn placed(&mut self, program: &Object) -> bool {
        const APPLICATION: &str = "org.a11y.atspi.Application";
        !super::compositor::available()
            && !(self.property::<String>(program, APPLICATION, "ToolkitName").is_some_and(|name| name == "GTK")
                && self
                    .property::<String>(program, APPLICATION, "Version")
                    .is_none_or(|version| version.starts_with('4')))
    }

    /// Where it is on the X server's screen: x, y, width and height.
    fn place(&mut self, of: &Object) -> Option<(i32, i32, i32, i32)> {
        self.ask(of, COMPONENT, "GetExtents", &[0u32.into()])
    }

    /// The name, or for one without, the labels in it.
    fn label(&mut self, of: &Object, end: Instant) -> String {
        let name = self.name(of);
        if !name.is_empty() {
            return name;
        }
        let mut texts = Vec::new();
        self.gather(of, 4, &mut texts, end);
        texts.join(" | ")
    }

    fn gather(&mut self, of: &Object, depth: usize, texts: &mut Vec<String>, end: Instant) {
        for child in self.children(of) {
            if texts.len() >= 3 || Instant::now() > end {
                return;
            }
            if self.role(&child) == Some(LABEL) {
                texts.extend(Some(self.name(&child)).filter(|name| !name.is_empty()));
            } else if depth > 1 {
                self.gather(&child, depth - 1, texts, end);
            }
        }
    }
}

struct Walk<'a> {
    screen: &'a Screen,
    placed: bool,
    all: Vec<Element>,
    told: Vec<Told>,
    end: Instant,
    complete: bool,
}

impl Walk<'_> {
    fn visit(&mut self, bus: &mut Bus, object: Object, depth: usize) {
        if depth > DEEPEST || Instant::now() > self.end {
            self.complete = false;
            return;
        }
        let Some(role) = bus.role(&object) else { return };
        let is = bus.states(&object);
        // Scrolled out of sight, on a page that is not shown, or in a closed menu.
        if depth > 0 && !is(SHOWING) {
            return;
        }
        let place = if self.placed { bus.place(&object) } else { None };
        if let Some(kind) = control(role)
            && (!self.placed || place.is_some_and(|place| meets(place, self.screen)))
        {
            let label = bus.label(&object, self.end);
            // What is in a password field is nobody's business, and of a long text some may be scrolled away.
            let value = if role == PASSWORD {
                "hidden".into()
            } else if TEXTS.contains(&role) && !is(MULTI_LINE) {
                bus.ask(&object, "org.a11y.atspi.Text", "GetText", &[0i32.into(), (-1i32).into()]).unwrap_or_default()
            } else if CHECKABLE.contains(&role) {
                if is(CHECKED) { "1" } else { "0" }.into()
            } else if is(SELECTED) {
                "selected".into()
            } else {
                String::new()
            };
            self.all.push(Element {
                role: kind.into(),
                label: label.clone(),
                value,
                at: place.map(|(x, y, width, height)| {
                    (f64::from(x) + f64::from(width) / 2.0, f64::from(y) + f64::from(height) / 2.0)
                }),
                enabled: is(SENSITIVE),
                focused: is(FOCUSED),
            });
            self.told.push(Told { object: object.clone(), label, placed: self.placed });
        }
        for child in bus.children(&object) {
            self.visit(bus, child, depth + 1);
        }
    }
}

fn meets((x, y, width, height): (i32, i32, i32, i32), screen: &Screen) -> bool {
    x < screen.x + screen.width && x + width > screen.x && y < screen.y + screen.height && y + height > screen.y
}

const ELSEWHERE: &str = "The window may be on another screen, so its controls are not told.";

/// Whether a window that does not know its place is on `screen`: with several of them, only the compositor can say
/// it, of the one that has the keyboard, which `focus` is.
fn surely_on(screen: &Screen, focus: &Option<(String, String)>) -> bool {
    super::screens().is_ok_and(|all| all.len() == 1) || focus.as_ref().is_some_and(|(name, _)| *name == screen.name)
}

pub fn elements(screen: &Screen, window: Option<&str>) -> Result<Elements, String> {
    let mut bus = Bus::connect(true).ok_or("There is no accessibility bus on this desktop.")?;
    let end = Instant::now() + WALK;
    let mut walk = Walk { screen, placed: false, all: Vec::new(), told: Vec::new(), end, complete: true };
    let wanted = window.map(str::to_lowercase);
    let (mut any, mut elsewhere, mut programs) = (false, false, Vec::new());
    let focus = if window.is_none() { super::Desktop::focused() } else { None };
    let here = surely_on(screen, &focus);
    let root = Object("org.a11y.atspi.Registry".into(), "/org/a11y/atspi/accessible/root".into());
    for program in bus.children(&root) {
        let called = bus.name(&program);
        for object in bus.children(&program) {
            if Instant::now() > end {
                walk.complete = false;
                break;
            }
            let is = bus.states(&object);
            let named = |name: &str, part: &str| name.to_lowercase().contains(part);
            let this = match &wanted {
                None => is(ACTIVE),
                Some(part) => is(SHOWING) && (named(&called, part) || named(&bus.name(&object), part)),
            };
            if is(SHOWING) {
                programs.push(called.clone());
            }
            if this {
                walk.placed = bus.placed(&program);
                if !walk.placed && !here {
                    elsewhere = true;
                    continue;
                }
                any = true;
                walk.visit(&mut bus, object, 0);
            }
        }
    }
    if elsewhere && !any {
        return Err(ELSEWHERE.into());
    }
    if wanted.is_some() && !any {
        return Err(no_window(programs));
    }
    let controls = Listed { told: walk.told, focus };
    Ok(Elements { all: walk.all, complete: walk.complete, controls: Box::new(controls) })
}

pub fn agent_left() {
    if WOKEN.swap(false, Ordering::Relaxed)
        && let Ok(session) = RpcConn::session_conn(Timeout::Duration(PATIENCE))
    {
        Bus::new(session).set_enabled(false);
    }
}

/// A control that was told of, what it was called then, and whether it knows its place.
struct Told {
    object: Object,
    label: String,
    placed: bool,
}

struct Listed {
    told: Vec<Told>,
    /// The window that had the keyboard, if they are of that one.
    focus: Option<(String, String)>,
}

impl Controls for Listed {
    fn act(&self, index: usize, text: Option<&str>, screen: &Screen) -> Result<(), String> {
        let Told { object, label, placed } = &self.told[index];
        let mut bus = Bus::connect(false).ok_or(agent::GONE)?;
        let is = bus.states(object);
        let there = if *placed {
            bus.place(object).is_some_and(|place| meets(place, screen))
        } else {
            surely_on(screen, &self.focus) && (self.focus.is_none() || super::Desktop::focused() == self.focus)
        };
        if !is(SHOWING) || !there || bus.label(object, Instant::now() + PATIENCE) != *label {
            return Err(agent::GONE.into());
        }
        if !is(SENSITIVE) {
            return Err(agent::DISABLED.into());
        }
        let (interface, method, argument, unable) = match text {
            Some(text) => ("org.a11y.atspi.EditableText", "SetTextContents", text.into(), agent::NO_TEXT),
            None => ("org.a11y.atspi.Action", "DoAction", 0i32.into(), agent::NO_PRESS),
        };
        let can = bus.ask::<Vec<String>>(object, ACCESSIBLE, "GetInterfaces", &[]).unwrap_or_default();
        if !can.iter().any(|can| can == interface) {
            return Err(unable.into());
        }
        match bus.ask(object, interface, method, &[argument]) {
            Some(true) => Ok(()),
            Some(false) => Err(unable.into()),
            None => Err(agent::UNCERTAIN.into()),
        }
    }
}
