//! What the driver needs from the Mac. `mac` has the real one, and the tests one that runs anywhere.

use std::time::Duration;

/// An element could not be read. That says nothing about it either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unreadable;

/// macOS does not let this program read the preferences of Messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoDiskAccess;

pub type Read<T> = Result<T, Unreadable>;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn contains(&self, (x, y): (f64, f64)) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Return,
    Space,
    Delete,
    Down,
    Right,
    Escape,
}

/// An element of an Accessibility tree, read anew each time it is asked. Two are equal when they are
/// the same element.
pub trait Element: Clone + PartialEq {
    /// Empty when the element has no such attribute.
    fn text(&self, attribute: &str) -> Read<String>;
    fn flag(&self, attribute: &str) -> Read<Option<bool>>;
    fn elements(&self, attribute: &str) -> Read<Vec<Self>>;
    fn frame(&self) -> Read<Rect>;
    fn actions(&self) -> Read<Vec<String>>;
    fn perform(&self, action: &str) -> bool;
    fn write(&self, value: &str) -> bool;

    fn role(&self) -> Read<String> {
        self.text("AXRole")
    }
    fn identifier(&self) -> Read<String> {
        self.text("AXIdentifier")
    }
    fn title(&self) -> Read<String> {
        self.text("AXTitle")
    }
    fn label(&self) -> Read<String> {
        self.text("AXDescription")
    }
    fn value(&self) -> Read<String> {
        self.text("AXValue")
    }
    fn children(&self) -> Read<Vec<Self>> {
        self.elements("AXChildren")
    }
    fn enabled(&self) -> Read<bool> {
        Ok(self.flag("AXEnabled")?.unwrap_or(true))
    }
    /// Whether a menu item has a check mark.
    fn checked(&self) -> Read<bool> {
        Ok(!self.text("AXMenuItemMarkChar")?.is_empty())
    }
    /// The full name of an action Messages added itself. Its first line is `Name:` and what a person sees.
    fn own_action(&self, name: &str) -> Read<Option<String>> {
        let named = |action: &String| action.lines().next().and_then(|line| line.strip_prefix("Name:")) == Some(name);
        Ok(self.actions()?.into_iter().find(named))
    }
}

#[derive(serde::Deserialize)]
pub struct NotifyButton {
    pub pid: i32,
    pub window: u32,
    pub x: f64,
    pub y: f64,
}

pub trait System {
    type Element: Element;

    /// Whether macOS lets this program control Messages.
    fn allowed(&self) -> bool;
    /// The list in Privacy & Security where the owner allows it.
    fn permission_list(&self) -> &'static str;
    fn is_running(&self) -> bool;
    /// Whether Messages is in English, as every name the driver looks for is.
    fn in_english(&self) -> bool;
    fn messages(&self) -> Option<Self::Element>;
    /// A text in the preferences of Messages.
    fn preference(&self, key: &str) -> Result<Option<String>, NoDiskAccess>;
    /// Whether this user's session is the one on the display. With fast user switching it need not be.
    fn on_console(&self) -> bool;
    /// How long ago Messages was last in front.
    fn since_in_front(&self) -> Duration;
    /// How long ago somebody used the keyboard or the pointer in this session.
    fn since_input(&self) -> Duration;
    /// How long ago somebody pressed a button of the pointer in this session.
    fn since_click(&self) -> Duration;
    fn pointer(&self) -> (f64, f64);
    /// Brings Messages to the front of this session, which need not be the one on the display.
    fn come_forward(&self);
    /// Puts in front again what was there before `come_forward`. False when that was Messages.
    fn step_back(&self) -> bool;
    /// Leaves Messages in front instead, for whoever uses it now.
    fn stay_in_front(&self);
    fn read_allowed(&self, guid: &str, through: Option<i64>) -> bool;
    fn is_read(&self, guid: &str) -> bool {
        self.read_allowed(guid, None)
    }
    fn can_leave_for_notify(&self, guid: &str) -> bool;
    fn can_notify(&self, message: &petrel_proto::Message) -> bool;
    fn notify_button(&self, text: &str) -> Result<NotifyButton, &'static str>;
    fn click_notify(&self, button: NotifyButton) -> bool;
    fn reopen(&self);
    /// Has Messages open a link, without bringing it to the front.
    fn open(&self, link: &str);
    /// Gives Messages, and no other program, a press of a key. False when it is not in front: Messages
    /// has no window for keys then and crashes on one, so none is given.
    fn press(&self, key: Key) -> bool;
    /// The time of day as Messages writes it.
    fn time_of_day(&self, millis: i64) -> String;
    fn now(&self) -> Duration;
    fn sleep(&self, time: Duration);
    /// From then on, by `now`, elements cannot be read or changed.
    fn stop_at(&self, time: Duration);
}
