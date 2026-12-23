//! Which ways each [`GraphProfile`] may use, in which directions and how
//! fast, read from a way's tags.

use super::GraphProfile;
use crate::tags::TagLookup;

/// The directions a way may be travelled in, relative to its node order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Both,
    Forward,
    Backward,
}

/// What a profile makes of a way it may use.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Usable<'a> {
    /// The `highway` value, or `ferry` or `shuttle_train`.
    pub class: &'static str,
    pub direction: Direction,
    /// The access value that let the profile in; `None` when no access tag
    /// says anything and the class alone does.
    pub access: Option<&'a str>,
    pub maxspeed_kph: Option<f32>,
    pub speed_kph: f32,
}

/// Whether a class of way is open to a profile, and the speed assumed on it
/// in km/h.
#[derive(Debug, Clone, Copy)]
enum Open {
    /// Unless an access tag says otherwise.
    Yes(f32),
    /// Only when a tag for this mode of travel (`foot=yes`, not `access=yes`)
    /// says so.
    IfTagged(f32),
}
use Open::{IfTagged, Yes};

struct Class {
    name: &'static str,
    drive: Open,
    bike: Open,
    walk: Open,
}

const fn class(name: &'static str, drive: Open, bike: Open, walk: Open) -> Class {
    Class {
        name,
        drive,
        bike,
        walk,
    }
}

const RIDE: f32 = 16.0;
/// Riding on unpaved or shared ways.
const RIDE_SLOWLY: f32 = 12.0;
const WALK: f32 = 5.0;
const CLIMB: f32 = 3.0;
const SAIL: f32 = 10.0;

/// The ways that can be in a graph. A `highway` value that is not here, such
/// as `construction` or `proposed`, never is. The defaults are the OSM wiki's
/// worldwide ones, except that `track` is closed to cars unless tagged, as
/// OSRM and OSMnx have it; the driving speeds are OSRM's.
const CLASSES: &[Class] = &[
    class("motorway", Yes(90.0), IfTagged(RIDE), IfTagged(WALK)),
    class("motorway_link", Yes(45.0), IfTagged(RIDE), IfTagged(WALK)),
    class("trunk", Yes(85.0), Yes(RIDE), Yes(WALK)),
    class("trunk_link", Yes(40.0), Yes(RIDE), Yes(WALK)),
    class("primary", Yes(65.0), Yes(RIDE), Yes(WALK)),
    class("primary_link", Yes(30.0), Yes(RIDE), Yes(WALK)),
    class("secondary", Yes(55.0), Yes(RIDE), Yes(WALK)),
    class("secondary_link", Yes(25.0), Yes(RIDE), Yes(WALK)),
    class("tertiary", Yes(40.0), Yes(RIDE), Yes(WALK)),
    class("tertiary_link", Yes(20.0), Yes(RIDE), Yes(WALK)),
    class("unclassified", Yes(25.0), Yes(RIDE), Yes(WALK)),
    class("residential", Yes(25.0), Yes(RIDE), Yes(WALK)),
    class("living_street", Yes(10.0), Yes(RIDE), Yes(WALK)),
    class("service", Yes(15.0), Yes(RIDE), Yes(WALK)),
    class("road", Yes(25.0), Yes(RIDE), Yes(WALK)),
    class("track", IfTagged(15.0), Yes(RIDE_SLOWLY), Yes(WALK)),
    class("path", IfTagged(10.0), Yes(RIDE_SLOWLY), Yes(WALK)),
    class("cycleway", IfTagged(10.0), Yes(RIDE), IfTagged(WALK)),
    class(
        "bridleway",
        IfTagged(10.0),
        IfTagged(RIDE_SLOWLY),
        IfTagged(WALK),
    ),
    class(
        "pedestrian",
        IfTagged(10.0),
        IfTagged(RIDE_SLOWLY),
        Yes(WALK),
    ),
    class("footway", IfTagged(10.0), IfTagged(RIDE_SLOWLY), Yes(WALK)),
    class("steps", IfTagged(5.0), IfTagged(CLIMB), Yes(CLIMB)),
    class("corridor", IfTagged(5.0), IfTagged(WALK), Yes(WALK)),
    class("platform", IfTagged(5.0), IfTagged(WALK), Yes(WALK)),
    class("busway", IfTagged(25.0), IfTagged(RIDE), IfTagged(WALK)),
    // `route=...` on ways without a usable `highway`. A ferry carries cars
    // only when it says so.
    class("ferry", IfTagged(SAIL), Yes(SAIL), Yes(SAIL)),
    class("shuttle_train", Yes(35.0), IfTagged(35.0), IfTagged(35.0)),
];

/// The access tags that apply to a profile, the most specific first. The last
/// is `access`, which speaks for no mode in particular.
fn access_keys(profile: GraphProfile) -> &'static [&'static str] {
    match profile {
        GraphProfile::Drive => &["motorcar", "motor_vehicle", "vehicle", "access"],
        GraphProfile::Bike => &["bicycle", "vehicle", "access"],
        GraphProfile::Walk => &["foot", "access"],
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Access<'a> {
    /// No access tag this module understands.
    Unsaid,
    Denied,
    Allowed {
        value: &'a str,
        /// By a tag for this mode of travel rather than by `access`.
        for_mode: bool,
    },
}

/// What the most specific access tag with a known value says. Of a list
/// (`agricultural;destination`), one allowed value is enough.
fn access<T: TagLookup + ?Sized>(profile: GraphProfile, tags: &T) -> Access<'_> {
    for &key in access_keys(profile) {
        let Some(value) = tags.tag(key) else { continue };
        let mut denied = false;
        for part in value.split(';').map(str::trim) {
            match part {
                "yes" | "permissive" | "designated" | "official" | "destination" | "customers"
                | "public" => {
                    return Access::Allowed {
                        value: part,
                        for_mode: key != "access",
                    };
                }
                "no" | "private" | "agricultural" | "forestry" | "delivery" | "emergency"
                | "psv" | "bus" | "military" | "restricted" | "residents" | "employees"
                | "permit" | "dismount" | "use_sidepath" => denied = true,
                _ => {}
            }
        }
        if denied {
            return Access::Denied;
        }
    }
    Access::Unsaid
}

/// What `profile` makes of a way with these tags; `None` when it may not use
/// it.
pub(super) fn usable<T: TagLookup + ?Sized>(profile: GraphProfile, tags: &T) -> Option<Usable<'_>> {
    let named = |name: &str| CLASSES.iter().find(|class| class.name == name);
    let class = match tags.tag("highway") {
        Some("ferry" | "shuttle_train") => None,
        Some(highway) => named(highway),
        None => None,
    }
    .or_else(|| match tags.tag("route") {
        Some(route @ ("ferry" | "shuttle_train")) => named(route),
        _ => None,
    })?;

    let mut open = match profile {
        GraphProfile::Drive => class.drive,
        GraphProfile::Bike => class.bike,
        GraphProfile::Walk => class.walk,
    };
    if profile != GraphProfile::Drive
        && tags.tag("motorroad") == Some("yes")
        && let Yes(speed) = open
    {
        open = IfTagged(speed);
    }
    if profile == GraphProfile::Drive
        && tags.tag("service") == Some("emergency_access")
        && let Yes(speed) = open
    {
        open = IfTagged(speed);
    }
    // The outline of a square is a way around it on foot, not a road.
    if profile != GraphProfile::Walk && tags.tag("area") == Some("yes") {
        return None;
    }

    let access = match (access(profile, tags), open) {
        (Access::Denied, _)
        | (Access::Unsaid, IfTagged(_))
        | (
            Access::Allowed {
                for_mode: false, ..
            },
            IfTagged(_),
        ) => return None,
        (Access::Unsaid, Yes(_)) => None,
        (Access::Allowed { value, .. }, _) => Some(value),
    };
    let maxspeed_kph = tags.tag("maxspeed").and_then(parse_maxspeed);
    let (Yes(assumed) | IfTagged(assumed)) = open;
    Some(Usable {
        class: class.name,
        direction: direction(profile, class.name, tags)?,
        access,
        maxspeed_kph,
        speed_kph: match profile {
            GraphProfile::Drive => maxspeed_kph.unwrap_or(assumed),
            GraphProfile::Bike | GraphProfile::Walk => assumed,
        },
    })
}

/// The directions open to `profile`; `None` for a reversible road, whose
/// direction depends on the time of day.
fn direction<T: TagLookup + ?Sized>(
    profile: GraphProfile,
    class: &str,
    tags: &T,
) -> Option<Direction> {
    let read = |value: &str| match value {
        "yes" | "true" | "1" => Some(Direction::Forward),
        "-1" | "reverse" => Some(Direction::Backward),
        "no" | "false" | "0" => Some(Direction::Both),
        _ => None,
    };
    let for_mode: &[&str] = match profile {
        GraphProfile::Drive => &["oneway:motorcar", "oneway:motor_vehicle", "oneway:vehicle"],
        GraphProfile::Bike => &["oneway:bicycle", "oneway:vehicle"],
        GraphProfile::Walk => &["oneway:foot"],
    };
    if let Some(direction) = for_mode.iter().find_map(|key| tags.tag(key).and_then(read)) {
        return Some(direction);
    }
    // `oneway` is about vehicles.
    if profile == GraphProfile::Walk {
        return Some(Direction::Both);
    }
    let oneway = tags.tag("oneway");
    if oneway == Some("reversible") {
        return None;
    }
    let implied = || {
        if class == "motorway" || matches!(tags.tag("junction"), Some("roundabout" | "circular")) {
            Direction::Forward
        } else {
            Direction::Both
        }
    };
    let direction = oneway.and_then(read).unwrap_or_else(implied);
    if profile == GraphProfile::Bike && direction != Direction::Both && has_contraflow_lane(tags) {
        return Some(Direction::Both);
    }
    Some(direction)
}

/// Whether bicycles may ride against a one-way street, by its cycle lanes.
fn has_contraflow_lane<T: TagLookup + ?Sized>(tags: &T) -> bool {
    let opposite = |key: &str| {
        tags.tag(key)
            .is_some_and(|value| value.starts_with("opposite"))
    };
    let two_way = |key: &str| matches!(tags.tag(key), Some("-1" | "no"));
    [
        "cycleway",
        "cycleway:left",
        "cycleway:right",
        "cycleway:both",
    ]
    .into_iter()
    .any(opposite)
        || ["cycleway:left:oneway", "cycleway:right:oneway"]
            .into_iter()
            .any(two_way)
}

/// A `maxspeed` value in km/h. `None` for one that is not a number with an
/// optional unit: `none`, or a zone such as `PL:urban`, whose limit depends on
/// the country.
fn parse_maxspeed(value: &str) -> Option<f32> {
    let value = value.trim();
    let digits = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let number: f32 = value[..digits].parse().ok()?;
    let kph = match value[digits..].trim() {
        "" | "km/h" | "kmh" | "kph" => number,
        "mph" => number * 1.609_344,
        _ => return None,
    };
    (kph > 0.0 && kph.is_finite()).then_some(kph)
}

/// Whether the `barrier` node with these tags stops `profile`.
pub(super) fn blocks<T: TagLookup + ?Sized>(profile: GraphProfile, tags: &T) -> bool {
    let Some(barrier) = tags.tag("barrier") else {
        return false;
    };
    match access(profile, tags) {
        Access::Denied => return true,
        Access::Allowed { for_mode: true, .. } => return false,
        Access::Allowed { .. } | Access::Unsaid => {}
    }
    if tags.tag("locked") == Some("yes") {
        return true;
    }
    match barrier {
        "wall" | "fence" | "hedge" | "debris" => true,
        "stile" | "turnstile" | "full-height_turnstile" | "kissing_gate" => {
            profile != GraphProfile::Walk
        }
        "bollard" => profile == GraphProfile::Drive && tags.tag("bollard") != Some("rising"),
        "block" | "bus_trap" | "chain" | "cycle_barrier" | "horse_stile" | "jersey_barrier"
        | "log" | "motorcycle_barrier" | "planter" | "rope" | "sump_buster" => {
            profile == GraphProfile::Drive
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tags::Tags;
    use GraphProfile::{Bike, Drive, Walk};

    fn tags(pairs: &[(&str, &str)]) -> Tags {
        pairs.iter().copied().collect()
    }

    /// Which of drive, bike and walk may use a way.
    fn open(pairs: &[(&str, &str)]) -> [bool; 3] {
        [Drive, Bike, Walk].map(|profile| usable(profile, &tags(pairs)).is_some())
    }

    fn directions(pairs: &[(&str, &str)]) -> [Option<Direction>; 3] {
        [Drive, Bike, Walk].map(|profile| usable(profile, &tags(pairs)).map(|way| way.direction))
    }

    #[test]
    fn classes_open_to_each_profile() {
        assert_eq!(open(&[("highway", "residential")]), [true, true, true]);
        assert_eq!(open(&[("highway", "motorway")]), [true, false, false]);
        assert_eq!(open(&[("highway", "track")]), [false, true, true]);
        assert_eq!(open(&[("highway", "cycleway")]), [false, true, false]);
        assert_eq!(open(&[("highway", "footway")]), [false, false, true]);
        assert_eq!(open(&[("highway", "construction")]), [false; 3]);
        assert_eq!(open(&[("highway", "ferry")]), [false; 3]);
        assert_eq!(open(&[("building", "yes")]), [false; 3]);
        assert_eq!(open(&[("route", "ferry")]), [false, true, true]);
        assert_eq!(
            open(&[("route", "ferry"), ("motor_vehicle", "yes")]),
            [true; 3]
        );
        assert_eq!(
            open(&[("highway", "trunk"), ("motorroad", "yes")]),
            [true, false, false]
        );
        assert_eq!(
            open(&[("highway", "pedestrian"), ("area", "yes")]),
            [false, false, true]
        );
        assert_eq!(
            open(&[("highway", "service"), ("service", "emergency_access")]),
            [false, true, true]
        );
    }

    #[test]
    fn the_most_specific_access_tag_decides() {
        let road = ("highway", "residential");
        assert_eq!(open(&[road, ("access", "private")]), [false; 3]);
        assert_eq!(
            open(&[road, ("access", "no"), ("foot", "yes")]),
            [false, false, true]
        );
        assert_eq!(
            open(&[road, ("vehicle", "no"), ("bicycle", "yes")]),
            [false, true, true]
        );
        assert_eq!(
            open(&[road, ("motor_vehicle", "agricultural;forestry")]),
            [false, true, true]
        );
        assert_eq!(
            open(&[road, ("motor_vehicle", "agricultural;destination")]),
            [true; 3]
        );
        // A value nobody knows leaves the word to the next tag.
        assert_eq!(
            open(&[road, ("foot", "sometimes"), ("access", "no")]),
            [false; 3]
        );
        // `access=yes` does not turn a footway into a road; a tag for the
        // mode does.
        let footway = ("highway", "footway");
        assert_eq!(open(&[footway, ("access", "yes")]), [false, false, true]);
        assert_eq!(open(&[footway, ("bicycle", "yes")]), [false, true, true]);
        assert_eq!(
            open(&[footway, ("bicycle", "dismount")]),
            [false, false, true]
        );

        let access = |pairs: &[(&str, &str)]| {
            let tags = tags(pairs);
            usable(Drive, &tags).unwrap().access.map(str::to_owned)
        };
        assert_eq!(access(&[road]), None);
        assert_eq!(
            access(&[road, ("access", "yes"), ("motor_vehicle", "destination")]).as_deref(),
            Some("destination")
        );
    }

    #[test]
    fn directions_per_profile() {
        use Direction::{Backward, Both, Forward};
        let road = ("highway", "residential");
        let all = |drive, bike, walk| [Some(drive), Some(bike), Some(walk)];
        assert_eq!(directions(&[road]), all(Both, Both, Both));
        assert_eq!(
            directions(&[road, ("oneway", "yes")]),
            all(Forward, Forward, Both)
        );
        assert_eq!(
            directions(&[road, ("oneway", "-1")]),
            all(Backward, Backward, Both)
        );
        assert_eq!(
            directions(&[road, ("junction", "roundabout")]),
            all(Forward, Forward, Both)
        );
        assert_eq!(
            directions(&[road, ("oneway", "yes"), ("oneway:bicycle", "no")]),
            all(Forward, Both, Both)
        );
        assert_eq!(
            directions(&[road, ("oneway", "yes"), ("cycleway:left", "opposite_lane")]),
            all(Forward, Both, Both)
        );
        assert_eq!(
            directions(&[road, ("oneway", "yes"), ("oneway:foot", "yes")]),
            all(Forward, Forward, Forward)
        );
        assert_eq!(
            directions(&[road, ("oneway", "reversible")]),
            [None, None, Some(Both)]
        );
        assert_eq!(
            directions(&[("highway", "motorway")]),
            [Some(Forward), None, None]
        );
        assert_eq!(
            directions(&[("highway", "motorway"), ("oneway", "no")]),
            [Some(Both), None, None]
        );
    }

    #[test]
    fn speeds_come_from_the_limit_or_the_class() {
        assert_eq!(parse_maxspeed("50"), Some(50.0));
        assert_eq!(parse_maxspeed(" 50 km/h"), Some(50.0));
        assert!((parse_maxspeed("30 mph").unwrap() - 48.28).abs() < 0.01);
        for unknown in ["", "none", "PL:urban", "0", "50;30", "10 knots", "walk"] {
            assert_eq!(parse_maxspeed(unknown), None, "{unknown}");
        }
        let limited = tags(&[("highway", "residential"), ("maxspeed", "30")]);
        let drive = usable(Drive, &limited).unwrap();
        assert_eq!((drive.maxspeed_kph, drive.speed_kph), (Some(30.0), 30.0));
        let walk = usable(Walk, &limited).unwrap();
        assert_eq!((walk.maxspeed_kph, walk.speed_kph), (Some(30.0), WALK));
        let plain = tags(&[("highway", "motorway")]);
        assert_eq!(usable(Drive, &plain).unwrap().speed_kph, 90.0);
    }

    #[test]
    fn barriers_that_stop_each_profile() {
        let stops = |pairs: &[(&str, &str)]| {
            [Drive, Bike, Walk].map(|profile| blocks(profile, &tags(pairs)))
        };
        assert_eq!(stops(&[("barrier", "gate")]), [false; 3]);
        assert_eq!(
            stops(&[("barrier", "gate"), ("access", "private")]),
            [true; 3]
        );
        assert_eq!(stops(&[("barrier", "gate"), ("locked", "yes")]), [true; 3]);
        assert_eq!(stops(&[("barrier", "bollard")]), [true, false, false]);
        assert_eq!(
            stops(&[("barrier", "bollard"), ("bollard", "rising")]),
            [false; 3]
        );
        assert_eq!(
            stops(&[("barrier", "bollard"), ("motor_vehicle", "yes")]),
            [false; 3]
        );
        assert_eq!(stops(&[("barrier", "stile")]), [true, true, false]);
        assert_eq!(stops(&[("highway", "crossing")]), [false; 3]);
    }
}
