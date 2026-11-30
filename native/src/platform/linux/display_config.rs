//! GNOME's arrangement of its monitors, through Mutter's DisplayConfig service: which monitors are on, where, at
//! which mode and scale. It is read as a whole and set as a whole, for as long as the session lasts (Mutter's
//! "temporary" method), which is how the machine's own monitors are switched off while a client has a screen
//! of its own (virtual_screen/gnome.rs).

use rustbus::params::{Base, Container, Param};
use serde_json::{Value, json};

use super::gnome::{self, Service};

const SERVICE: &str = "org.gnome.Mutter.DisplayConfig";
const OBJECT: &str = "/org/gnome/Mutter/DisplayConfig";
/// Applied until changed again, and not saved: the next login has the machine's own arrangement.
const TEMPORARY: u32 = 1;

/// A monitor and the modes it has: each one's id, and the scales Mutter allows at it.
pub struct Monitor {
    pub connector: String,
    pub current: Option<String>,
    pub modes: Vec<(String, Vec<f64>)>,
}

/// Monitors shown as one area: where it is, at which scale, and each monitor in it with the mode it shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    pub monitors: Vec<(String, String)>,
}

/// The arrangement as Mutter has it now: the number it must be set against, the monitors, and the areas that
/// are on.
pub struct Arrangement {
    serial: u32,
    pub monitors: Vec<Monitor>,
    pub areas: Vec<Area>,
}

pub fn current() -> Result<Arrangement, String> {
    let mut mutter = Service::connect(SERVICE)?;
    let reply = mutter.call(OBJECT, SERVICE, "GetCurrentState", &[])?;
    // Each part is read into values of its own before the next: the reader stays lent to what it gave out.
    let mut parser = reply.body.parser();
    let serial = parser.get::<u32>().map_err(gnome::unreadable)?;
    let unreadable = || gnome::unreadable("an arrangement of monitors");
    let monitors: Vec<Monitor> = items(&parser.get_param().map_err(gnome::unreadable)?)
        .iter()
        .map(|monitor| {
            let [spec, modes, _] = fields(monitor) else { return None };
            let modes: Vec<(String, Vec<f64>, bool)> = items(modes)
                .iter()
                .map(|mode| {
                    let [id, _, _, _, _, scales, properties] = fields(mode) else { return None };
                    let scales = items(scales).iter().filter_map(double).collect();
                    let current = entry(properties, "is-current").and_then(boolean).unwrap_or(false);
                    Some((text(id)?.to_owned(), scales, current))
                })
                .collect::<Option<_>>()?;
            Some(Monitor {
                connector: text(fields(spec).first()?)?.to_owned(),
                current: modes.iter().find(|(_, _, current)| *current).map(|(id, _, _)| id.clone()),
                modes: modes.into_iter().map(|(id, scales, _)| (id, scales)).collect(),
            })
        })
        .collect::<Option<_>>()
        .ok_or_else(unreadable)?;
    let areas = items(&parser.get_param().map_err(gnome::unreadable)?)
        .iter()
        .map(|area| {
            let [x, y, scale, transform, primary, specs, _] = fields(area) else { return None };
            let monitors = items(specs)
                .iter()
                .map(|spec| {
                    let connector = text(fields(spec).first()?)?.to_owned();
                    let mode = monitors.iter().find(|monitor| monitor.connector == connector)?.current.clone()?;
                    Some((connector, mode))
                })
                .collect::<Option<_>>()?;
            Some(Area {
                x: int(x)?,
                y: int(y)?,
                scale: double(scale)?,
                transform: uint(transform)?,
                primary: boolean(primary)?,
                monitors,
            })
        })
        .collect::<Option<_>>()
        .ok_or_else(unreadable)?;
    Ok(Arrangement { serial, monitors, areas })
}

impl Arrangement {
    /// Puts `areas` on in place of what is on now, until changed again.
    pub fn apply(&self, areas: &[Area]) -> Result<(), String> {
        let areas = areas.iter().map(|area| {
            let monitors = area.monitors.iter().map(|(connector, mode)| {
                let properties = gnome::options(Vec::new());
                Param::from(Container::make_struct(vec![connector.clone().into(), mode.clone().into(), properties]))
            });
            let monitors = Container::make_array("(ssa{sv})", monitors).expect("monitors of one type");
            Container::make_struct(vec![
                Param::from(area.x),
                area.y.into(),
                Param::Base(Base::Double(area.scale.to_bits())),
                area.transform.into(),
                area.primary.into(),
                monitors.into(),
            ])
        });
        let areas = Container::make_array("(iiduba(ssa{sv}))", areas).expect("areas of one type");
        let arguments = [self.serial.into(), TEMPORARY.into(), areas.into(), gnome::options(Vec::new())];
        Service::connect(SERVICE)?.call(OBJECT, SERVICE, "ApplyMonitorsConfig", &arguments).map(drop)
    }
}

/// Areas as kept in a file, to be put on again by a host that starts after one that crashed.
pub fn to_json(areas: &[Area]) -> Value {
    Value::Array(
        areas
            .iter()
            .map(|area| {
                json!({"x": area.x, "y": area.y, "scale": area.scale, "transform": area.transform,
                       "primary": area.primary, "monitors": area.monitors})
            })
            .collect(),
    )
}

pub fn from_json(kept: &Value) -> Option<Vec<Area>> {
    kept.as_array()?
        .iter()
        .map(|area| {
            let monitors = area["monitors"]
                .as_array()?
                .iter()
                .map(|pair| Some((pair[0].as_str()?.to_owned(), pair[1].as_str()?.to_owned())))
                .collect::<Option<_>>()?;
            Some(Area {
                x: area["x"].as_i64()? as i32,
                y: area["y"].as_i64()? as i32,
                scale: area["scale"].as_f64()?,
                transform: area["transform"].as_u64()? as u32,
                primary: area["primary"].as_bool()?,
                monitors,
            })
        })
        .collect()
}

fn fields<'a>(param: &'a Param) -> &'a [Param<'a, 'a>] {
    match param {
        Param::Container(Container::Struct(fields)) => fields,
        _ => &[],
    }
}

fn items<'a>(param: &'a Param) -> &'a [Param<'a, 'a>] {
    match param {
        Param::Container(Container::Array(array)) => &array.values,
        _ => &[],
    }
}

/// An entry of a dictionary of named options (`a{sv}`), unwrapped from its variant.
fn entry<'a>(param: &'a Param, name: &str) -> Option<&'a Param<'a, 'a>> {
    let Param::Container(Container::Dict(dict)) = param else { return None };
    dict.map.iter().find_map(|(key, value)| match (key, value) {
        (Base::String(key), Param::Container(Container::Variant(variant))) if key == name => Some(&variant.value),
        _ => None,
    })
}

fn text<'a>(param: &'a Param) -> Option<&'a str> {
    match param {
        Param::Base(Base::String(text)) => Some(text),
        Param::Base(Base::StringRef(text)) => Some(text),
        _ => None,
    }
}

fn int(param: &Param) -> Option<i32> {
    if let Param::Base(Base::Int32(value)) = param { Some(*value) } else { None }
}

fn uint(param: &Param) -> Option<u32> {
    if let Param::Base(Base::Uint32(value)) = param { Some(*value) } else { None }
}

fn double(param: &Param) -> Option<f64> {
    if let Param::Base(Base::Double(bits)) = param { Some(f64::from_bits(*bits)) } else { None }
}

fn boolean(param: &Param) -> Option<bool> {
    if let Param::Base(Base::Boolean(value)) = param { Some(*value) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn areas_come_back_from_their_file_as_they_were() {
        let areas = vec![
            Area {
                x: 0,
                y: 0,
                scale: 1.25,
                transform: 0,
                primary: true,
                monitors: vec![("eDP-1".into(), "1920x1200@60".into())],
            },
            Area {
                x: 1536,
                y: 0,
                scale: 1.0,
                transform: 1,
                primary: false,
                monitors: vec![("DP-2".into(), "2560x1440@144".into())],
            },
        ];
        assert_eq!(from_json(&to_json(&areas)), Some(areas));
    }
}
