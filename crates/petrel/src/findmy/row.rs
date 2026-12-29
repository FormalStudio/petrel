//! What the rows of the list of people say.

use std::time::Duration;

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// How long ago something was, which Find My rounds down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Age {
    pub least: Duration,
    pub most: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// The age is missing when it is written in a way that is not known.
    At(String, Option<Age>),
    /// It has no location, or the person stopped sharing it.
    Nowhere,
    /// It is still looking.
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub place: Place,
    /// Find My stopped following the person live, which it does when it was in the background for a while.
    pub paused: bool,
}

/// Reads `Ana Díaz · Las Palmas, Canary Islands · 4 min ago`. The spaces before the dots do not break.
pub fn read(label: &str) -> Option<Row> {
    let mut fields = label.split('·').map(str::trim).filter(|field| !field.is_empty());
    let name = fields.next()?.to_owned();
    let mut fields: Vec<&str> = fields.collect();
    let count = fields.len();
    fields.retain(|field| *field != "Paused");
    let paused = fields.len() < count;
    let place = match fields[..] {
        [first, ..] if first.starts_with("Locating") => Place::Pending,
        [ref place @ .., last] if !place.is_empty() => Place::At(place.join(", "), age(last)),
        [_] => Place::Nowhere,
        _ => Place::Pending,
    };
    Some(Row { name, place, paused })
}

fn age(text: &str) -> Option<Age> {
    let text = text.to_lowercase();
    let whole = |count: u64, unit: u64| Age {
        least: Duration::from_secs(count * unit),
        most: Duration::from_secs((count + 1) * unit),
    };
    match &*text {
        "now" | "just now" | "live" => return Some(whole(0, MINUTE)),
        "yesterday" => return Some(whole(1, DAY)),
        _ => {}
    }
    let (count, unit) = text.strip_suffix(" ago")?.split_once(' ')?;
    let count = if matches!(count, "a" | "an") { 1 } else { count.parse().ok().filter(|count| *count < 1000)? };
    let units =
        [("sec", 1), ("min", MINUTE), ("h", HOUR), ("d", DAY), ("w", 7 * DAY), ("mo", 30 * DAY), ("y", 365 * DAY)];
    units.iter().find(|(name, _)| unit.starts_with(name)).map(|(_, seconds)| whole(count, *seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(place: &str, least: u64, most: u64) -> Place {
        let age = Age { least: Duration::from_secs(least), most: Duration::from_secs(most) };
        Place::At(place.into(), Some(age))
    }

    #[test]
    fn a_row_has_a_name_a_place_and_an_age() {
        let row = read("Ana Díaz\u{a0}· Las Palmas, Canary Islands\u{a0}· 4 min ago").unwrap();
        assert_eq!(
            row,
            Row { name: "Ana Díaz".into(), place: at("Las Palmas, Canary Islands", 240, 300), paused: false }
        );
        let place = |label: &str| read(label).unwrap().place;
        assert_eq!(place("Ana · Home · Now"), at("Home", 0, 60));
        assert_eq!(place("Ana · Home · 1 hr ago"), at("Home", 3600, 7200));
        assert_eq!(place("Ana · Home · 2 mo ago"), at("Home", 60 * DAY, 90 * DAY));
        assert_eq!(place("Ana · Home · yesterday"), at("Home", DAY, 2 * DAY));
        assert_eq!(place("Ana · Home · at some point"), Place::At("Home".into(), None));
    }

    #[test]
    fn a_person_can_have_no_place() {
        for (label, place) in [
            ("Ben · No location found", Place::Nowhere),
            ("Ben · No location found, invitation sent", Place::Nowhere),
            ("Ben · Locating…", Place::Pending),
            ("Ben", Place::Pending),
        ] {
            assert_eq!(read(label).unwrap(), Row { name: "Ben".into(), place, paused: false }, "{label}");
        }
        assert_eq!(read(" "), None);
    }

    #[test]
    fn paused_is_no_part_of_the_place() {
        assert_eq!(read("Ana · Home · 4 min ago · Paused").unwrap().place, at("Home", 240, 300));
        let row = read("Ben · No location found · Paused").unwrap();
        assert_eq!((row.place, row.paused), (Place::Nowhere, true));
    }
}
