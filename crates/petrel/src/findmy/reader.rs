//! Reads people and their addresses from the window of Find My.

use std::collections::HashMap;
use std::time::Duration;

use petrel_proto::{Millis, Point};

use super::Person;
use super::row::{self, Age, Place, Row};
use super::system::System;
use crate::driver::system::{Element, Read, Unreadable};

/// The longest one look may take.
const LOOK: Duration = Duration::from_secs(60);
/// How much of it goes to opening the pages of people. The rest of them is for the next look.
const PAGES: Duration = Duration::from_secs(10);
/// How long Find My may take to show something. A Mac that is busy with a build takes seconds.
const ANSWER: Duration = Duration::from_secs(8);
/// How long the list may stay empty after the start.
const FILLING: Duration = Duration::from_secs(20);
const MOMENT: Duration = Duration::from_millis(100);
/// Nothing is pressed for this long after somebody used Find My.
const QUIET: Duration = Duration::from_secs(15);
/// Find My is started again when it paused, though not sooner than this after the last time.
const LIVE: Duration = Duration::from_secs(60);
/// Apple Maps is left alone for this long after it did not answer.
const OFFLINE: Duration = Duration::from_secs(30);
/// What two readings of the time of one fix can differ.
const SLACK: Duration = Duration::from_secs(60);

/// Why a look came to nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// It can go better the next time.
    Unreadable,
    /// The owner has to do something first.
    Stuck(&'static str),
}

impl From<Unreadable> for Trouble {
    fn from(_: Unreadable) -> Self {
        Self::Unreadable
    }
}

/// Apple Maps did not answer.
#[derive(Debug)]
pub struct Offline;

struct Node<E> {
    element: E,
    role: String,
    identifier: String,
}

/// The window at one moment.
struct Page<E> {
    nodes: Vec<Node<E>>,
}

impl<E: Element> Page<E> {
    fn read(app: &E) -> Read<Self> {
        let mut nodes = Vec::new();
        let mut left = vec![app.clone()];
        while let Some(element) = left.pop() {
            let role = element.role()?;
            // The map is a picture with every shop and street in it.
            if role == "AXMenuBar" || role == "AXImage" {
                continue;
            }
            left.extend(element.children()?.into_iter().rev());
            let identifier = element.identifier()?;
            nodes.push(Node { element, role, identifier });
        }
        Ok(Self { nodes })
    }

    fn with_identifier(&self, identifier: &str) -> Option<&E> {
        self.nodes.iter().find(|node| node.identifier == identifier).map(|node| &node.element)
    }

    fn rows(&self) -> Read<Vec<(E, Row)>> {
        let rows = self.nodes.iter().filter(|node| node.role == "AXButton" && node.identifier == "ListEntityRow");
        let read = |node: &Node<E>| Ok(row::read(&node.element.label()?).map(|row| (node.element.clone(), row)));
        rows.filter_map(|node| read(node).transpose()).collect()
    }

    /// The button that switches the list to people.
    fn people(&self) -> Read<Option<&E>> {
        for node in self.nodes.iter().filter(|node| node.role == "AXRadioButton") {
            if node.element.label()? == "People" {
                return Ok(Some(&node.element));
            }
        }
        Ok(None)
    }

    /// The button that goes back from the page of a person to the list.
    fn close(&self) -> Option<&E> {
        self.with_identifier("SecondaryLabel")?;
        self.nodes.iter().find(|node| node.role == "AXButton" && node.identifier == "Close").map(|node| &node.element)
    }

    /// Whose page it is, and the address there.
    fn person(&self) -> Read<Option<(String, String)>> {
        let (Some(_), Some(heading), Some(address)) =
            (self.close(), self.with_identifier("PrimaryLabel"), self.with_identifier("SecondaryLabel"))
        else {
            return Ok(None);
        };
        for child in heading.children()? {
            if child.role()? == "AXStaticText" {
                let (name, address) = (child.label()?, address.label()?);
                return Ok(Some((name.trim().to_owned(), address.trim().to_owned())).filter(|(_, a)| !a.is_empty()));
            }
        }
        Ok(None)
    }

    fn is_welcome(&self) -> Read<bool> {
        for node in self.nodes.iter().filter(|node| node.role == "AXButton") {
            if [node.element.label()?, node.element.title()?].iter().any(|name| name == "Continue" || name == "Not Now")
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

struct Known {
    name: String,
    /// What the person's row says when it is this place: the row that is open says more than the others.
    texts: Vec<String>,
    /// The whole address, once it was read from the person's page.
    address: Option<String>,
    at: Option<Millis>,
}

pub struct Reader<S, L> {
    pub mac: S,
    locate: L,
    /// Petrel started the Find My that is running, and ends it.
    ours: bool,
    /// When it was started last.
    started: Option<Duration>,
    /// When somebody was last seen using it.
    used: Option<Duration>,
    known: Vec<Known>,
    points: HashMap<String, Option<Point>>,
    offline_until: Duration,
    stuck: Option<&'static str>,
}

fn millis(time: Duration) -> Millis {
    Millis::try_from(time.as_millis()).unwrap_or(Millis::MAX)
}

fn is_same_fix(at: Option<Millis>, age: Option<Age>, now: Millis) -> bool {
    match (at, age) {
        (Some(at), Some(age)) => {
            (now - millis(age.most) - millis(SLACK)..=now - millis(age.least) + millis(SLACK)).contains(&at)
        }
        (None, None) => true,
        _ => false,
    }
}

impl<S, L> Reader<S, L>
where
    S: System,
    L: FnMut(&str) -> Result<Option<Point>, Offline>,
{
    pub fn new(mac: S, locate: L) -> Self {
        Self {
            // One at the edge was left behind by a Petrel that was stopped.
            ours: mac.allowed() && mac.is_aside(),
            mac,
            locate,
            started: None,
            used: None,
            known: Vec::new(),
            points: HashMap::new(),
            offline_until: Duration::ZERO,
            stuck: None,
        }
    }

    /// Why nothing can be read, for the owner. This does not touch Find My.
    pub fn obstacle(&self) -> Option<String> {
        if !self.mac.allowed() {
            let list = self.mac.permission_list();
            return Some(format!(
                "allow Petrel to control Find My on the Mac, in System Settings, Privacy & Security, {list}"
            ));
        }
        if !self.mac.in_english() {
            return Some("Find My on the Mac has to run in English".into());
        }
        self.stuck.map(str::to_owned)
    }

    /// Everybody in Find My, as far as it is known. Starts Find My when it is not running.
    pub fn look(&mut self) -> Result<Vec<Person>, Trouble> {
        let start = self.mac.now();
        self.mac.stop_at(start + LOOK);
        let people = self.read();
        self.mac.stop_at(Duration::MAX);
        self.stuck = match people {
            Err(Trouble::Stuck(why)) => Some(why),
            _ => None,
        };
        people
    }

    /// Nobody wants to know any more. Whoever opened Find My keeps it.
    pub fn rest(&mut self) {
        self.stuck = None;
        self.is_free();
        if self.ours && self.mac.app().is_some() {
            self.mac.quit();
        }
        self.ours = false;
    }

    /// Whether something may be pressed. A window that somebody turns to goes back to its place.
    fn is_free(&mut self) -> bool {
        let now = self.mac.now();
        if self.mac.is_in_front() {
            self.used = Some(now);
            if std::mem::take(&mut self.ours) {
                self.mac.bring_back();
            }
        }
        self.used.is_none_or(|used| now - used >= QUIET)
    }

    fn start(&mut self) {
        self.mac.start(self.ours);
        self.started = Some(self.mac.now());
    }

    fn page(&self) -> Read<Page<S::Element>> {
        Page::read(&self.mac.app().ok_or(Unreadable)?)
    }

    fn wait<T>(&self, limit: Duration, found: impl Fn(&Page<S::Element>) -> Read<Option<T>>) -> Read<T> {
        let end = self.mac.now() + limit;
        loop {
            // A page that changes while it is read can be unreadable.
            if let Ok(Some(found)) = self.page().and_then(|page| found(&page)) {
                return Ok(found);
            }
            if self.mac.now() >= end {
                return Err(Unreadable);
            }
            self.mac.sleep(MOMENT);
        }
    }

    fn read(&mut self) -> Result<Vec<Person>, Trouble> {
        let mut free = self.is_free();
        if self.mac.app().is_none() {
            self.ours = true;
            self.start();
        }
        let mut rows = self.list(free)?;
        free = free && self.is_free();
        let is_live = self.started.is_none_or(|started| self.mac.now() - started >= LIVE);
        if free && is_live && rows.iter().any(|(_, row)| row.paused) {
            // Nothing else has Find My follow people again without taking it to the front.
            self.mac.quit();
            self.start();
            rows = self.list(free)?;
        }
        let names: Vec<&String> = rows.iter().map(|(_, row)| &row.name).collect();
        self.known.retain(|known| names.contains(&&known.name));
        let end = self.mac.now() + PAGES;
        let mut people: Vec<Person> = Vec::new();
        for (_, row) in &rows {
            let nth = people.iter().filter(|person| person.name == row.name).count();
            let person = self.person(row, nth, free && self.mac.now() < end)?;
            people.push(person);
        }
        Ok(people)
    }

    /// The rows of everybody, from whatever Find My shows at first.
    fn list(&mut self, free: bool) -> Result<Vec<(S::Element, Row)>, Trouble> {
        let is_new = self.started.is_some_and(|started| self.mac.now() - started < FILLING);
        let limit = if is_new { FILLING } else { ANSWER };
        let other = self.wait(limit, |page| {
            let people = match page.people()? {
                Some(people) => Some((people.clone(), people.flag("AXValue")?)),
                None => None,
            };
            Ok(match (page.close(), people) {
                (Some(close), _) => Some(Some(close.clone())),
                (None, Some((people, Some(false)))) => Some(Some(people)),
                (None, Some(_)) => Some(None),
                (None, None) => None,
            })
        });
        if free && let Ok(Some(button)) = &other {
            button.perform("AXPress");
        }
        let since = self.mac.now();
        let list = |page: &Page<S::Element>| {
            let selected = page.people()?.map(|people| people.flag("AXValue")).transpose()?.flatten();
            if selected != Some(true) || page.close().is_some() {
                return Ok(None);
            }
            let rows = page.rows()?;
            // An empty list can also be one that is still filling.
            Ok(Some(rows).filter(|rows| !rows.is_empty() || self.mac.now() - since >= limit / 2))
        };
        if other.is_ok()
            && let Ok(rows) = self.wait(limit, list)
        {
            return Ok(rows);
        }
        let page = self.page()?;
        if page.is_welcome()? {
            return Err(Trouble::Stuck("open Find My on the Mac once and go through its first questions"));
        }
        // It has no window, or one that is hidden and then has nothing in it.
        if free && self.is_free() && !self.ours && page.people()?.is_none() {
            self.mac.quit();
        }
        Err(Trouble::Unreadable)
    }

    fn person(&mut self, row: &Row, nth: usize, may_press: bool) -> Result<Person, Trouble> {
        let same = self.known.iter().enumerate().filter(|(_, known)| known.name == row.name);
        let index = same.map(|(index, _)| index).nth(nth);
        let (text, age) = match &row.place {
            Place::At(text, age) => (text, *age),
            Place::Nowhere => {
                if let Some(index) = index {
                    let known = &mut self.known[index];
                    (known.texts, known.address, known.at) = (vec![], None, None);
                }
                return Ok(Person { name: row.name.clone(), ..Person::default() });
            }
            Place::Pending => return Ok(index.map_or_else(|| Person::named(&row.name), |index| self.told(index))),
        };
        let now = self.mac.date();
        let at = age.map(|age| now - millis(age.least));
        let index = index.unwrap_or_else(|| {
            self.known.push(Known { name: row.name.clone(), texts: vec![], address: None, at });
            self.known.len() - 1
        });
        let known = &self.known[index];
        let is_here = known.texts.contains(text) && is_same_fix(known.at, age, now);
        if !is_here
            && may_press
            && let Ok((address, texts)) = self.address(&row.name, nth)
        {
            let known = &mut self.known[index];
            if known.address.as_ref() != Some(&address) {
                known.texts.clear();
                known.address = Some(address);
            }
            known.at = if is_same_fix(known.at, age, now) { known.at } else { at };
            known.texts.extend(texts);
            known.texts.push(text.clone());
        }
        if self.known[index].address.is_none() {
            // Better than nothing until the page can be opened.
            return Ok(Person { name: row.name.clone(), place: Some(text.clone()), at, point: None });
        }
        self.find(index);
        Ok(self.told(index))
    }

    /// What is known of somebody.
    fn told(&self, index: usize) -> Person {
        let known = &self.known[index];
        let point = known.address.as_ref().and_then(|address| self.points.get(address).copied().flatten());
        Person { name: known.name.clone(), place: known.address.clone(), at: known.at, point }
    }

    fn find(&mut self, index: usize) {
        let Some(address) = self.known[index].address.clone() else { return };
        if self.points.contains_key(&address) || self.mac.now() < self.offline_until {
            return;
        }
        match (self.locate)(&address) {
            Ok(point) => {
                if self.points.len() >= 500 {
                    self.points.clear();
                }
                self.points.insert(address, point);
            }
            Err(Offline) => self.offline_until = self.mac.now() + OFFLINE,
        }
    }

    /// Opens the page of a person for the whole address, and goes back to the list. Also gives what the row
    /// says afterwards.
    fn address(&mut self, name: &str, nth: usize) -> Result<(String, Option<String>), Trouble> {
        let row = |page: &Page<S::Element>| {
            let mut rows = page.rows()?.into_iter().filter(|(_, row)| row.name == name);
            Ok(rows.nth(nth))
        };
        let opens = |page: &Page<S::Element>| {
            let Some((element, _)) = row(page)? else { return Ok(None) };
            // The buttons beside this one remove the person or stop sharing with them.
            Ok(element.own_action("Open Details")?.map(|action| (element, action)))
        };
        let mut open = self.page().and_then(|page| opens(&page))?;
        if open.is_none() {
            let (element, _) = self.page().and_then(|page| row(&page))?.ok_or(Unreadable)?;
            self.press(&element, "AXPress")?;
            open = Some(self.wait(ANSWER, opens)?);
        }
        let (element, action) = open.ok_or(Unreadable)?;
        self.press(&element, &action)?;
        let address = self
            .wait(ANSWER, |page| Ok(page.person()?.filter(|(person, _)| person == name).map(|(_, address)| address)));
        // Also when it is somebody else's page.
        if !self.is_free() {
            return Err(Trouble::Unreadable);
        }
        if let Some(close) = self.page()?.close() {
            close.perform("AXPress");
        }
        let back = self.wait(ANSWER, |page| if page.close().is_some() { Ok(None) } else { row(page) });
        let text = back.ok().and_then(|(_, row)| match row.place {
            Place::At(text, _) => Some(text),
            _ => None,
        });
        Ok((address?, text))
    }

    /// Whether it worked is for whoever looks at the window: an answer can come too late.
    fn press(&mut self, element: &S::Element, action: &str) -> Result<(), Trouble> {
        if !self.is_free() {
            return Err(Trouble::Unreadable);
        }
        element.perform(action);
        Ok(())
    }
}
