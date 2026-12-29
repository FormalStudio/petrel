//! Where the people are whom the owner follows in Find My. Apple gives that to no program of others, so it
//! is read from the window of Find My. `docs/spec.md` has the rules.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use petrel_proto::{Contact, Feature, FeatureState, Located, Locations, Millis, Point};
use sha2::{Digest, Sha256};

use crate::app::App;

#[cfg(test)]
mod fake;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(any(target_os = "macos", test))]
mod reader;
#[cfg(any(target_os = "macos", test))]
mod row;
#[cfg(any(target_os = "macos", test))]
mod system;
#[cfg(test)]
mod tests;

/// How long Find My is followed after somebody asked. A client that shows a location asks every minute.
const WANTED: Duration = Duration::from_secs(150);
/// Between two looks at Find My.
const PAUSE: Duration = Duration::from_secs(5);
/// How often is checked whether a permission was given or taken away.
const CHECK: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Person {
    pub name: String,
    pub place: Option<String>,
    pub at: Option<Millis>,
    pub point: Option<Point>,
}

impl Person {
    fn named(name: &str) -> Self {
        Self { name: name.to_owned(), ..Self::default() }
    }
}

/// What was read, and whether anybody wants to know.
#[derive(Default)]
pub struct FindMy {
    state: Mutex<State>,
    asked: Condvar,
}

#[derive(Default)]
struct State {
    /// When somebody asked last.
    wanted: Option<Instant>,
    /// Absent until it was looked at.
    feature: Option<FeatureState>,
    people: Vec<Person>,
    read_at: Option<Millis>,
    /// What clients were told last.
    told: Vec<Located>,
}

impl State {
    fn is_wanted(&self) -> bool {
        self.wanted.is_some_and(|wanted| wanted.elapsed() < WANTED)
    }
}

impl FindMy {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn feature(&self) -> Option<FeatureState> {
        self.state().feature.clone()
    }

    pub fn set_reason(&self, reason: Option<String>) {
        self.state().feature = Some(FeatureState { feature: Feature::FindMy, available: reason.is_none(), reason });
    }

    /// Has Find My followed for a while.
    pub fn ask(&self) {
        self.state().wanted = Some(Instant::now());
        self.asked.notify_all();
    }

    fn is_wanted(&self) -> bool {
        self.state().is_wanted()
    }

    /// Returns when somebody asks, or after a while.
    fn wait(&self) {
        drop(self.asked.wait_timeout_while(self.state(), CHECK, |state| !state.is_wanted()));
    }

    pub fn locations(&self, contacts: &[Contact]) -> Locations {
        let state = self.state();
        Locations { people: located(&state.people, contacts), read_at: state.read_at }
    }

    /// Everybody, when that is news to clients.
    pub fn set_people(&self, people: Vec<Person>, now: Millis, contacts: &[Contact]) -> Option<Locations> {
        let mut state = self.state();
        let is_first = state.read_at.is_none();
        (state.people, state.read_at) = (people, Some(now));
        let located = located(&state.people, contacts);
        if !is_first && state.told == located {
            return None;
        }
        state.told.clone_from(&located);
        Some(Locations { people: located, read_at: state.read_at })
    }
}

fn located(people: &[Person], contacts: &[Contact]) -> Vec<Located> {
    let count = |name: &str, people: &[Person]| people.iter().filter(|person| person.name == name).count();
    let located = |(index, person): (usize, &Person)| {
        let digest = Sha256::digest(format!("{} {}", count(&person.name, &people[..index]), person.name));
        let id = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
        // Find My does not tell two people with one name apart, so neither can this.
        let addresses = if count(&person.name, people) == 1 { addresses(&person.name, contacts) } else { vec![] };
        Located {
            id,
            name: person.name.clone(),
            addresses,
            place: person.place.clone(),
            at: person.at,
            point: person.point,
        }
    };
    people.iter().enumerate().map(located).collect()
}

/// The addresses of the one contact with that name. Several cards are one person when they share an address.
fn addresses(name: &str, contacts: &[Contact]) -> Vec<String> {
    // Find My shows the address of whom it has no contact for.
    let digits = name.chars().filter(char::is_ascii_digit).count();
    let is_number = name.starts_with('+') && digits >= 7 && !name.chars().any(char::is_alphabetic);
    if is_number || (name.contains('@') && !name.contains(char::is_whitespace)) {
        let number = || name.chars().filter(|c| *c == '+' || c.is_ascii_digit()).collect();
        return vec![if is_number { number() } else { name.to_lowercase() }];
    }
    let mut cards: Vec<&Contact> = contacts.iter().filter(|contact| contact.name.trim() == name).collect();
    let Some(first) = cards.pop() else { return vec![] };
    let mut found = first.addresses.clone();
    let mut seen: HashSet<&String> = first.addresses.iter().collect();
    while let Some(next) = cards.iter().position(|card| card.addresses.iter().any(|address| seen.contains(address))) {
        for address in &cards.swap_remove(next).addresses {
            if seen.insert(address) {
                found.push(address.clone());
            }
        }
    }
    if cards.is_empty() { found } else { vec![] }
}

/// Reads Find My for as long as clients ask, on this thread.
#[cfg(target_os = "macos")]
pub fn run(app: &Arc<App>, runtime: &tokio::runtime::Handle) {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    loop {
        let work = || {
            let locate = |address: &str| runtime.block_on(crate::maps::locate(address)).map_err(|_| reader::Offline);
            follow(app, reader::Reader::new(mac::ThisMac::new(), locate));
        };
        let _ = catch_unwind(AssertUnwindSafe(work));
        tracing::error!("reading Find My stopped halfway, and starts again");
        std::thread::sleep(CHECK);
    }
}

#[cfg(target_os = "macos")]
fn follow<S, L>(app: &Arc<App>, mut reader: reader::Reader<S, L>)
where
    S: system::System,
    L: FnMut(&str) -> Result<Option<Point>, reader::Offline>,
{
    loop {
        let is_wanted = app.find_my.is_wanted();
        if !is_wanted {
            reader.rest();
        }
        app.find_my.set_reason(reader.obstacle());
        app.tell_features();
        if !is_wanted {
            app.find_my.wait();
            continue;
        }
        if reader.mac.allowed() && reader.mac.in_english() {
            match reader.look() {
                Ok(people) => app.set_people(people),
                Err(trouble) => tracing::info!(?trouble, "Find My could not be read"),
            }
        }
        std::thread::sleep(PAUSE);
    }
}

#[cfg(not(target_os = "macos"))]
pub fn run(app: &Arc<App>, _: &tokio::runtime::Handle) {
    app.find_my.set_reason(Some("this needs Find My on a Mac".into()));
    app.tell_features();
}
