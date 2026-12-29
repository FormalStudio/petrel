//! What reading Find My needs from the Mac. `mac` has the real one, and the tests one that runs anywhere.

use std::time::Duration;

use petrel_proto::Millis;

use crate::driver::system::Element;

pub trait System {
    type Element: Element;

    /// Whether macOS lets this program control Find My.
    fn allowed(&self) -> bool;
    /// The list in Privacy & Security where the owner allows it.
    fn permission_list(&self) -> &'static str;
    /// Whether Find My is in English, as every name that is looked for is.
    fn in_english(&self) -> bool;
    /// Find My, when it is running.
    fn app(&self) -> Option<Self::Element>;
    fn is_in_front(&self) -> bool;
    /// Starts Find My behind everything else. `aside` moves its window to the edge of the displays, where
    /// only a strip of it is in view: what it shows can be read there, and not when it is hidden.
    fn start(&self, aside: bool);
    /// Whether its window is at the edge.
    fn is_aside(&self) -> bool;
    /// Moves the window to where it was before `start` moved it.
    fn bring_back(&self);
    fn quit(&self);
    fn date(&self) -> Millis;
    fn now(&self) -> Duration;
    fn sleep(&self, time: Duration);
    /// From then on, by `now`, elements cannot be read or pressed.
    fn stop_at(&self, time: Duration);
}
