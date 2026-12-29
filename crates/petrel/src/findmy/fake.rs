//! Find My as it was read on macOS 27.3: the identifiers, the nesting and what each button does are
//! recorded, the people are made up.

use std::cell::{RefCell, RefMut};
use std::rc::Rc;
use std::time::Duration;

use petrel_proto::Millis;

use super::system::System;
use crate::driver::system::{Element, Read, Rect, Unreadable};

/// The day the clock starts at.
pub const START: Millis = 1_800_000_000_000;

#[derive(Clone, Debug)]
pub struct Friend {
    pub name: String,
    /// The whole address, which only the person's page has. Empty when there is no location.
    pub address: String,
    pub at: Millis,
}

pub struct State {
    pub friends: Vec<Friend>,
    pub allowed: bool,
    pub english: bool,
    pub in_front: bool,
    pub running: bool,
    pub aside: bool,
    /// Whether it is started or closed with something else than the list in the window.
    pub tab: &'static str,
    pub welcome: bool,
    pub has_window: bool,
    /// The row that is unfolded, and the person whose page is open.
    pub unfolded: Option<usize>,
    pub page: Option<usize>,
    /// Since when it follows people.
    pub live_since: Duration,
    /// Somebody turns to Find My at this press.
    pub used_at_press: Option<usize>,
    /// The page of another person opens than the one that was asked for.
    pub opens: Option<usize>,
    /// What was done, in order.
    pub log: Vec<String>,
    clock: Duration,
    stop: Duration,
}

impl State {
    fn date(&self) -> Millis {
        START + Millis::try_from(self.clock.as_millis()).unwrap()
    }

    pub fn is_paused(&self) -> bool {
        self.clock - self.live_since > Duration::from_secs(180)
    }

    fn row(&self, index: usize) -> String {
        let friend = &self.friends[index];
        let fields: Vec<&str> = friend.address.split(", ").collect();
        let paused = if self.is_paused() { "\u{a0}· Paused" } else { "" };
        if friend.address.is_empty() {
            return format!("{}\u{a0}· No location found{paused}", friend.name);
        }
        let place = match (&fields[..], self.unfolded == Some(index)) {
            ([street, .., region], true) => format!("{street}, {region}"),
            ([_, .., region], false) => (*region).to_owned(),
            _ => friend.address.clone(),
        };
        let minutes = (self.date() - friend.at) / 60_000;
        let age = match minutes {
            0 => "Now".to_owned(),
            1..60 => format!("{minutes} min ago"),
            _ => format!("{} hr ago", minutes / 60),
        };
        format!("{}\u{a0}· {place}\u{a0}· {age}{paused}", friend.name)
    }
}

#[derive(Clone)]
pub struct FakeMac(pub Rc<RefCell<State>>);

pub fn friend(name: &str, address: &str, minutes: Millis) -> Friend {
    Friend { name: name.into(), address: address.into(), at: START - minutes * 60_000 }
}

impl FakeMac {
    pub fn new(friends: Vec<Friend>) -> Self {
        Self(Rc::new(RefCell::new(State {
            friends,
            allowed: true,
            english: true,
            in_front: false,
            running: false,
            aside: false,
            tab: "People",
            welcome: false,
            has_window: true,
            unfolded: None,
            page: None,
            live_since: Duration::ZERO,
            used_at_press: None,
            opens: None,
            log: vec![],
            clock: Duration::ZERO,
            stop: Duration::MAX,
        })))
    }

    pub fn state(&self) -> RefMut<'_, State> {
        self.0.borrow_mut()
    }

    pub fn passes(&self, seconds: u64) {
        self.state().clock += Duration::from_secs(seconds);
    }

    /// What was done since the last time this was asked.
    pub fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.state().log)
    }
}

impl System for FakeMac {
    type Element = FakeElement;

    fn allowed(&self) -> bool {
        self.state().allowed
    }

    fn permission_list(&self) -> &'static str {
        "System & App Protection Override"
    }

    fn in_english(&self) -> bool {
        self.state().english
    }

    fn app(&self) -> Option<FakeElement> {
        self.state().running.then(|| FakeElement { mac: self.clone(), what: What::App })
    }

    fn is_in_front(&self) -> bool {
        self.state().in_front
    }

    fn start(&self, aside: bool) {
        let mut state = self.state();
        state.log.push(if aside { "start aside" } else { "start" }.into());
        (state.running, state.aside, state.has_window) = (true, aside, true);
        (state.page, state.unfolded, state.live_since) = (None, None, state.clock);
    }

    fn is_aside(&self) -> bool {
        self.state().aside
    }

    fn bring_back(&self) {
        let mut state = self.state();
        state.log.push("bring back".into());
        state.aside = false;
    }

    fn quit(&self) {
        let mut state = self.state();
        state.log.push("quit".into());
        (state.running, state.aside) = (false, false);
    }

    fn date(&self) -> Millis {
        self.state().date()
    }

    fn now(&self) -> Duration {
        self.state().clock
    }

    fn sleep(&self, time: Duration) {
        self.state().clock += time;
    }

    fn stop_at(&self, time: Duration) {
        self.state().stop = time;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum What {
    App,
    MenuBar,
    Window,
    Continue,
    Tab(&'static str),
    Heading,
    HeadingText,
    Close,
    Address,
    Row(usize),
    Map,
    Shop,
}

#[derive(Clone)]
pub struct FakeElement {
    mac: FakeMac,
    what: What,
}

impl PartialEq for FakeElement {
    fn eq(&self, other: &Self) -> bool {
        self.what == other.what
    }
}

impl FakeElement {
    fn state(&self) -> Read<RefMut<'_, State>> {
        let state = self.mac.state();
        if !state.running || state.clock >= state.stop { Err(Unreadable) } else { Ok(state) }
    }
}

impl Element for FakeElement {
    fn text(&self, attribute: &str) -> Read<String> {
        let state = self.state()?;
        let text: &str = match (attribute, self.what) {
            ("AXRole", What::App) => "AXApplication",
            ("AXRole", What::MenuBar) => "AXMenuBar",
            ("AXRole", What::Window) => "AXWindow",
            ("AXRole", What::Tab(_)) => "AXRadioButton",
            ("AXRole", What::Heading | What::Address) => "AXGroup",
            ("AXRole", What::HeadingText) => "AXStaticText",
            ("AXRole", What::Continue | What::Close | What::Row(_) | What::Shop) => "AXButton",
            ("AXRole", What::Map) => "AXImage",
            ("AXIdentifier", What::Window) => "SceneWindow",
            ("AXIdentifier", What::Heading) => "PrimaryLabel",
            ("AXIdentifier", What::Address) => "SecondaryLabel",
            ("AXIdentifier", What::Close) => "Close",
            // The map must not be looked into.
            ("AXIdentifier", What::Row(_) | What::Shop) => "ListEntityRow",
            ("AXDescription", What::Continue) => "Continue",
            ("AXDescription", What::Tab(name)) => name,
            ("AXDescription", What::HeadingText) => match state.page {
                Some(page) => &state.friends[page].name,
                None => state.tab,
            },
            ("AXDescription", What::Address) => state.page.map_or("", |page| &state.friends[page].address),
            ("AXDescription", What::Row(index)) => return Ok(state.row(index)),
            ("AXDescription", What::Shop) => "Bakery · Now",
            _ => "",
        };
        Ok(text.to_owned())
    }

    fn flag(&self, attribute: &str) -> Read<Option<bool>> {
        let state = self.state()?;
        Ok(match (attribute, self.what) {
            ("AXValue", What::Tab(name)) => Some(state.tab == name),
            _ => None,
        })
    }

    fn elements(&self, attribute: &str) -> Read<Vec<Self>> {
        let state = self.state()?;
        let what = match (attribute, self.what) {
            ("AXChildren", What::App) if state.has_window => vec![What::MenuBar, What::Window],
            ("AXChildren", What::App) => vec![What::MenuBar],
            ("AXChildren", What::Window) if state.welcome => vec![What::Map, What::Continue],
            ("AXChildren", What::Window) => {
                let mut found = vec![What::Map, What::Tab("People"), What::Tab("Devices"), What::Heading];
                if state.page.is_some() {
                    found.push(What::Address);
                } else if state.tab == "People" {
                    found.extend((0..state.friends.len()).map(What::Row));
                }
                found
            }
            ("AXChildren", What::Heading) if state.page.is_some() => vec![What::HeadingText, What::Close],
            ("AXChildren", What::Heading) => vec![What::HeadingText],
            ("AXChildren", What::Map) => vec![What::Shop],
            _ => vec![],
        };
        drop(state);
        Ok(what.into_iter().map(|what| Self { mac: self.mac.clone(), what }).collect())
    }

    fn frame(&self) -> Read<Rect> {
        Err(Unreadable)
    }

    fn actions(&self) -> Read<Vec<String>> {
        let state = self.state()?;
        let own = |name: &str| format!("Name:{name}\nTarget:0x0\nSelector:(null)");
        Ok(match self.what {
            What::Row(index) if state.unfolded == Some(index) => {
                let names = ["Remove Friend", "Open Details", "Directions", "Contact"];
                ["AXPress".to_owned()].into_iter().chain(names.map(own)).collect()
            }
            _ => vec!["AXPress".to_owned()],
        })
    }

    fn perform(&self, action: &str) -> bool {
        let Ok(mut state) = self.state() else { return false };
        let name = action.lines().next().unwrap_or_default().trim_start_matches("Name:").to_owned();
        let presses = state.log.len() + 1;
        match self.what {
            What::Row(index) if action == "AXPress" => {
                state.unfolded = Some(index);
                state.log.push(format!("unfold {index}"));
            }
            What::Row(index) => {
                assert_eq!((name.as_str(), state.unfolded), ("Open Details", Some(index)));
                state.page = Some(state.opens.unwrap_or(index));
                state.log.push(format!("open {index}"));
            }
            What::Close => {
                state.page = None;
                state.log.push("close".into());
            }
            What::Tab(tab) => {
                state.tab = tab;
                state.log.push(format!("tab {tab}"));
            }
            other => panic!("{other:?} was pressed"),
        }
        if state.used_at_press == Some(presses) {
            state.in_front = true;
        }
        true
    }

    fn write(&self, _: &str) -> bool {
        unreachable!("nothing is written in Find My")
    }
}
