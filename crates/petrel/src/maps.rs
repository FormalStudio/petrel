//! What Apple Maps knows. Its answers only come to the main thread of a program that waits there for events,
//! which the server does not do, so it asks in a process of its own.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use petrel_proto::{ErrorCode, Point};
use serde::{Deserialize, Serialize};

use crate::app::Result;
use crate::driver::Refusal;

#[cfg(target_os = "macos")]
mod mac;

/// A picture of the map around a place.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct View {
    latitude: f64,
    longitude: f64,
    /// In points. The picture has `scale` times as many pixels.
    width: u32,
    height: u32,
    #[serde(default = "one")]
    scale: u32,
    #[serde(default)]
    dark: bool,
    /// The metres that fit in the longest side.
    span: u32,
}

fn one() -> u32 {
    1
}

impl View {
    pub fn is_possible(&self) -> bool {
        // On the projection of the map there is nothing beyond these latitudes.
        (-85.0..=85.0).contains(&self.latitude)
            && (-180.0..=180.0).contains(&self.longitude)
            && [self.width, self.height].iter().all(|side| (16..=2048).contains(side))
            && (1..=3).contains(&self.scale)
            && (50..=10_000_000).contains(&self.span)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Question {
    /// Where an address is.
    Locate(String),
    Draw(View),
}

/// What Apple Maps made of an address.
#[derive(Debug, Default)]
struct Match {
    latitude: f64,
    longitude: f64,
    /// Of the area it stands for, in metres.
    radius: f64,
    postcode: Option<String>,
    town: Option<String>,
    street: Option<String>,
    number: Option<String>,
}

impl Match {
    /// Apple Maps always has an answer, and it can be a street with that name in another town.
    fn certain(self, address: &str) -> Option<Point> {
        let address = address.to_lowercase();
        let fields: Vec<&str> = address.split(',').map(str::trim).collect();
        let has = |text: &Option<String>| {
            text.as_ref().is_some_and(|text| {
                let text = text.to_lowercase();
                let words = |field: &&str| format!(" {field} ").contains(&format!(" {text} "));
                !text.is_empty() && fields.iter().any(words)
            })
        };
        // Find My and Apple Maps can have a different postcode for one street.
        let is_there = has(&self.postcode) || has(&self.town) && (self.postcode.is_none() || has(&self.street));
        // The number of a house is a field of its own or the end or start of its street's.
        let accuracy = if has(&self.number) { 100.0 } else { 500.0_f64 }.max(self.radius);
        is_there.then_some(Point { latitude: self.latitude, longitude: self.longitude, accuracy })
    }
}

fn failed() -> Refusal {
    Refusal::new(ErrorCode::Failed, "Apple Maps did not answer on the Mac")
}

/// `None` when Apple Maps does not know the address for certain.
#[cfg(target_os = "macos")]
pub async fn locate(address: &str) -> Result<Option<Point>> {
    let found = mac::ask(&Question::Locate(address.to_owned())).await?;
    serde_json::from_slice(&found).map_err(|_| failed())
}

/// A PNG.
pub async fn draw(view: View) -> Result<Vec<u8>> {
    #[cfg(target_os = "macos")]
    return mac::ask(&Question::Draw(view)).await;
    #[cfg(not(target_os = "macos"))]
    {
        let _ = Question::Draw(view);
        Err(failed())
    }
}

/// Answers the one question on standard input.
pub fn answer() -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    return mac::answer();
    #[cfg(not(target_os = "macos"))]
    anyhow::bail!("this needs a Mac")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(postcode: Option<&str>, town: &str, number: Option<&str>, radius: f64) -> Match {
        let text = |text: &str| Some(text.to_owned());
        Match {
            latitude: 28.1,
            longitude: -15.4,
            radius,
            postcode: postcode.and_then(text),
            town: text(town),
            street: None,
            number: number.and_then(text),
        }
    }

    #[test]
    fn a_match_has_to_be_in_the_town_of_the_address() {
        let address = "Calle Inventada, 12, 35001 Las Palmas, Canary Islands";
        let accuracy = |found: Match| found.certain(address).map(|point| point.accuracy);
        assert_eq!(accuracy(found(Some("35001"), "Las Palmas", Some("12"), 70.0)), Some(100.0));
        assert_eq!(accuracy(found(Some("35001"), "Las Palmas", None, 70.0)), Some(500.0));
        assert_eq!(accuracy(found(Some("35001"), "Las Palmas", Some("1"), 8000.0)), Some(8000.0));
        assert_eq!(accuracy(found(Some("28008"), "Las Palmas", Some("12"), 70.0)), None);
        assert_eq!(accuracy(found(None, "LAS PALMAS", None, 900.0)), Some(900.0));
        assert_eq!(accuracy(found(None, "Palma", None, 900.0)), None);
        assert!(found(Some("35001"), "Las Palmas", None, 1.0).certain("Home").is_none());
        let street = |street: &str, town| {
            accuracy(Match { street: Some(street.into()), ..found(Some("35002"), town, Some("12"), 70.0) })
        };
        assert_eq!(street("Calle Inventada", "Las Palmas"), Some(100.0));
        assert_eq!(street("Calle Inventada", "Madrid"), None);
        assert_eq!(street("Calle de Prueba", "Las Palmas"), None);
    }

    #[test]
    fn a_map_has_bounds() {
        let view = |query: &str| axum::extract::Query::<View>::try_from_uri(&query.parse().unwrap()).unwrap().0;
        assert!(view("/?latitude=28.1&longitude=-15.4&width=300&height=160&scale=2&dark=true&span=800").is_possible());
        assert!(!view("/?latitude=99&longitude=0&width=300&height=160&span=800").is_possible());
        assert!(!view("/?latitude=NaN&longitude=0&width=300&height=160&span=800").is_possible());
        assert!(!view("/?latitude=0&longitude=0&width=30000&height=160&span=800").is_possible());
        assert!(!view("/?latitude=0&longitude=0&width=300&height=160&scale=9&span=800").is_possible());
    }
}
