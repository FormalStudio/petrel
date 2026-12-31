//! The window of Messages as it is at one moment, and how a message is told apart in it.

use std::ops::Range;

use petrel_proto::{ErrorCode, Message, Part};

use super::Refusal;
use super::system::{Element, Read, System, Unreadable};

/// Why an action stopped.
#[derive(Debug)]
pub enum Trouble {
    Unreadable,
    Refused(Refusal),
}

impl From<Unreadable> for Trouble {
    fn from(_: Unreadable) -> Self {
        Self::Unreadable
    }
}

impl From<Refusal> for Trouble {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

pub fn refuse<T>(code: ErrorCode, why: &str) -> Result<T, Trouble> {
    Err(Refusal::new(code, why).into())
}

#[derive(Clone)]
pub struct Node<E> {
    pub element: E,
    pub role: String,
    pub identifier: String,
}

/// Everything in an element and itself, top to bottom, without the commands of the menu bar and the
/// thousands of emoji in the list of all of them: looking at those takes seconds.
pub fn everything<E: Element>(root: &E) -> Read<Vec<Node<E>>> {
    let mut found = Vec::new();
    let mut left = vec![(root.clone(), false)];
    while let Some((element, in_popover)) = left.pop() {
        let role = element.role()?;
        if role == "AXMenuBar" || (role == "AXApplication" && !found.is_empty()) {
            continue;
        }
        let identifier = element.identifier()?;
        let in_popover = in_popover || role == "AXPopover";
        if !(in_popover && role == "AXTable") {
            left.extend(element.children()?.into_iter().rev().map(|child| (child, in_popover)));
        }
        found.push(Node { element, role, identifier });
    }
    Ok(found)
}

/// The first ones with that role, looking no further.
pub fn first<E: Element>(root: &E, role: &str, most: usize) -> Read<Vec<E>> {
    let mut found = Vec::new();
    let mut left = vec![root.clone()];
    while let Some(element) = left.pop() {
        if element.role()? == role {
            found.push(element);
            if found.len() == most {
                break;
            }
            continue;
        }
        left.extend(element.children()?.into_iter().rev());
    }
    Ok(found)
}

pub const SEVERAL_WINDOWS: &str = "Messages has more than one window open on the Mac";

fn is_window<E>(node: &Node<E>) -> bool {
    node.role == "AXWindow" && node.identifier == "SceneWindow"
}

/// The windows of Messages that show conversations.
pub fn scene_windows<E: Element>(app: &E) -> Result<Vec<E>, Trouble> {
    let mut found = Vec::new();
    for child in app.children()? {
        match child.role()?.as_str() {
            // In a disconnected session Accessibility can return the app itself in place of its window.
            "AXApplication" => return refuse(ErrorCode::Busy, "Accessibility cannot see the Messages window"),
            "AXWindow" if child.identifier()? == "SceneWindow" => found.push(child),
            _ => {}
        }
    }
    Ok(found)
}

/// Whether nobody began anything in a window: no text in a field, nobody addressed, nothing open over it.
pub fn holds_nothing<E: Element>(window: &E) -> Read<bool> {
    let nodes = everything(window)?;
    let mut addresses = false;
    for node in &nodes {
        if ["AXMenu", "AXSheet", "AXPopover"].contains(&node.role.as_str()) {
            return Ok(false);
        }
        let is_field = ["messageBodyField", "To:"].contains(&node.identifier.as_str());
        if is_field && !node.element.value()?.is_empty() {
            return Ok(false);
        }
        addresses |= node.identifier == "To:";
    }
    Ok(named_buttons(&nodes, "Send edit")?.is_empty() && !(addresses && !recipients(&nodes)?.is_empty()))
}

pub struct Screen<E> {
    pub app: E,
    pub window: E,
    pub nodes: Vec<Node<E>>,
}

impl<E: Element> Screen<E> {
    pub fn read(app: E) -> Result<Self, Trouble> {
        let mut english = false;
        for child in app.children()? {
            if child.role()? == "AXMenuBar" {
                let titles = child.children()?.iter().map(E::title).collect::<Read<Vec<_>>>()?;
                english = ["Edit", "View"].iter().all(|title| titles.iter().any(|other| other == title));
            }
        }
        if !english {
            return refuse(ErrorCode::Unavailable, "Messages on the Mac has to run in English");
        }
        let nodes = everything(&app)?;
        let mut windows = nodes.iter().filter(|node| is_window(node));
        let Some(window) = windows.next().map(|node| node.element.clone()) else {
            return refuse(ErrorCode::Busy, "Messages has no window open on the Mac");
        };
        // A second one shows a chat that the preferences do not name.
        if windows.next().is_some() {
            return refuse(ErrorCode::Busy, SEVERAL_WINDOWS);
        }
        Ok(Self { app, window, nodes })
    }

    fn role(&self, role: &str) -> Option<E> {
        self.nodes.iter().find(|node| node.role == role).map(|node| node.element.clone())
    }

    pub fn with_identifier(&self, identifier: &str) -> Option<E> {
        self.nodes.iter().find(|node| node.identifier == identifier).map(|node| node.element.clone())
    }

    /// The field a message is written in. It is not there while something covers the conversation.
    pub fn field(&self) -> Option<E> {
        self.with_identifier("messageBodyField")
    }

    pub fn menu(&self) -> Option<E> {
        self.role("AXMenu")
    }

    pub fn sheet(&self) -> Option<E> {
        self.role("AXSheet")
    }

    pub fn popover(&self) -> Option<E> {
        self.role("AXPopover")
    }

    pub fn transcript(&self) -> Option<Transcript<E>> {
        let element = self.with_identifier("TranscriptCollectionView")?;
        let entry = self.with_identifier("MessageEntryView");
        Some(Transcript { element, entry })
    }

    /// The buttons with that name.
    pub fn buttons(&self, name: &str) -> Read<Vec<E>> {
        named_buttons(&self.nodes, name)
    }

    /// The items of the open menu that can be chosen and have that name in Messages.
    pub fn items(&self, name: &str) -> Read<Vec<E>> {
        let Some(menu) = self.menu() else { return Ok(vec![]) };
        let mut found = Vec::new();
        for node in everything(&menu)? {
            if node.role == "AXMenuItem" && same_emoji(&node.identifier, name) && node.element.enabled()? {
                found.push(node.element);
            }
        }
        Ok(found)
    }

    /// The row of the open chat in the list of conversations.
    pub fn row(&self) -> Read<Option<E>> {
        let Some(list) = self.with_identifier("ConversationList") else { return Ok(None) };
        let mut rows = list.elements("AXSelectedChildren")?;
        Ok(if rows.len() == 1 { rows.pop() } else { None })
    }

    /// The people a new message is addressed to.
    pub fn recipients(&self) -> Read<Vec<String>> {
        recipients(&self.nodes)
    }

    /// Whether anything is open that a person has to finish first.
    pub fn is_occupied(&self) -> Read<bool> {
        Ok(self.menu().is_some()
            || self.sheet().is_some()
            || self.popover().is_some()
            || self.with_identifier("TapbackPickerCollectionView").is_some()
            || !self.buttons("Send edit")?.is_empty()
            || !self.buttons("Close custom emoji picker")?.is_empty())
    }

    pub fn has_keyboard(&self, element: &E) -> Read<bool> {
        Ok(self.app.elements("AXFocusedUIElement")?.first() == Some(element))
    }
}

pub fn named_buttons<E: Element>(nodes: &[Node<E>], name: &str) -> Read<Vec<E>> {
    let mut found = Vec::new();
    for node in nodes.iter().filter(|node| node.role == "AXButton") {
        if node.element.label()? == name || node.element.title()? == name {
            found.push(node.element.clone());
        }
    }
    Ok(found)
}

pub fn recipients<E: Element>(nodes: &[Node<E>]) -> Read<Vec<String>> {
    let tokens = nodes.iter().filter(|node| node.role == "AXPopUpButton");
    tokens.map(|node| node.element.label()).collect()
}

/// The conversation as Messages shows it. There is no guid in it anywhere.
pub struct Transcript<E> {
    pub element: E,
    entry: Option<E>,
}

#[derive(Clone, PartialEq)]
pub struct Bubble<E> {
    pub element: E,
    /// Absent when it shows something else than text.
    text: Option<String>,
    is_link: bool,
    label: String,
    from_me: bool,
}

impl<E> Bubble<E> {
    fn looks_like(&self, other: &Self) -> bool {
        (&self.text, self.is_link, &self.label, self.from_me)
            == (&other.text, other.is_link, &other.label, other.from_me)
    }
}

impl<E: Element> Transcript<E> {
    /// Top to bottom.
    pub fn bubbles(&self) -> Read<Vec<Bubble<E>>> {
        // The transcript extends behind the sidebar. The entry bar spans just the conversation,
        // so even a wide incoming bubble is closer to its left edge than to its right.
        let whole = self.entry.as_ref().unwrap_or(&self.element).frame()?;
        let mut bubbles = Vec::new();
        for node in everything(&self.element)?.into_iter().filter(|node| node.identifier == "Sticker") {
            let mut text = None;
            for child in node.element.children()? {
                if child.identifier()? == "CKBalloonTextView" {
                    text = Some(normalized(&child.value()?));
                }
            }
            let frame = node.element.frame()?;
            let (before, after) = (frame.x - whole.x, whole.x + whole.width - frame.x - frame.width);
            let label = node.element.label()?;
            // A small copy of what the message below it replies to.
            if label.contains(", Reply Preview, ") {
                continue;
            }
            // The line break Messages puts before a file that came alone has a bubble with nothing in it.
            if text.as_ref().is_some_and(String::is_empty) {
                continue;
            }
            let bubble =
                Bubble { element: node.element, text, is_link: node.role == "AXLink", label, from_me: before > after };
            bubbles.push((frame.y, bubble));
        }
        // Messages does not always list them as they stand: a video can come after the text below it.
        bubbles.sort_by(|(one, _), (other, _)| one.total_cmp(other));
        Ok(bubbles.into_iter().map(|(_, bubble)| bubble).collect())
    }

    /// The button that leaves the view of one thread, which is there only in that view.
    pub fn leave_thread(&self) -> Read<Option<E>> {
        for child in self.element.children()? {
            if child.role()? == "AXButton" {
                return Ok(Some(child));
            }
        }
        Ok(None)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Content {
    Text(String),
    Link(String),
    Other,
}

/// What a bubble has to show to be a certain part of a message.
#[derive(Clone, Debug, PartialEq)]
struct Look {
    content: Content,
    from_me: bool,
    time: String,
}

/// A part of a message, and what stands around it: many look the same, as two photos of one minute do.
#[derive(Clone, Debug)]
pub struct Sought {
    pub guid: String,
    pub part: u32,
    look: Look,
    /// The nearest one first.
    before: Vec<Look>,
    after: Vec<Look>,
    /// For what is no text: the nearest text, and how many bubbles further down it stands.
    pub anchor: Option<(Box<Sought>, isize)>,
}

impl Look {
    /// `None` when that part has no bubble.
    fn new(mac: &impl System, message: &Message, part: u32) -> Option<Self> {
        let mut content = None;
        for candidate in &message.parts {
            match candidate {
                Part::Text { index, runs } if *index == part => {
                    let text = normalized(&runs.iter().map(|run| run.text.as_str()).collect::<String>());
                    content = Some(match (&message.app, &message.link) {
                        (Some(_), _) => Content::Other,
                        (_, Some(_)) => Content::Link(text),
                        _ if text.is_empty() => Content::Other,
                        _ => Content::Text(text),
                    });
                }
                Part::Attachment { index, .. } if *index == part => content = Some(Content::Other),
                _ => {}
            }
        }
        // An app's message, such as a poll, can have no parts.
        let content = content.or((message.app.is_some() && part == 0).then_some(Content::Other))?;
        Some(Self { content, from_me: message.from_me, time: mac.time_of_day(message.date) })
    }

    fn matches<E>(&self, bubble: &Bubble<E>) -> bool {
        let shown = match (&self.content, &bubble.text) {
            (Content::Text(text) | Content::Link(text), Some(shown)) => text == shown,
            (Content::Link(_), None) => bubble.is_link,
            (Content::Other, None) => !bubble.is_link,
            _ => false,
        };
        shown && self.from_me == bubble.from_me && ends_with_time(&bubble.label, &self.time)
    }
}

impl Look {
    /// For the log, which never has the text.
    fn shape(&self) -> String {
        let kind = match self.content {
            Content::Text(_) => 'T',
            Content::Link(_) => 'L',
            Content::Other => 'O',
        };
        format!("{kind}{}{}", if self.from_me { '>' } else { '<' }, self.time)
    }
}

impl<E> Bubble<E> {
    /// For the log. The label ends in the time, after the name and the text.
    fn shape(&self) -> String {
        let kind = match (&self.text, self.is_link) {
            (_, true) => 'L',
            (Some(_), _) => 'T',
            _ => 'O',
        };
        let end = self.label.rsplit(", ").next().unwrap_or_default();
        let is_time = end.contains(':') && end.chars().all(|sign| !sign.is_alphabetic() || "APM".contains(sign));
        format!("{kind}{}{}", if self.from_me { '>' } else { '<' }, if is_time { end } else { "?" })
    }
}

/// Fewer than the messages that are read on either side.
const ALIKE: usize = 20;

/// How many of the looks around a message go in the log.
const LOGGED: usize = 4;

impl Sought {
    /// `near` is the conversation around the message, oldest first, and can hold others as well.
    /// `keep` is the anchor to count from, if one was chosen before.
    pub fn new(
        mac: &impl System,
        message: &Message,
        part: u32,
        near: &[Message],
        keep: Option<&Self>,
    ) -> Result<Self, Trouble> {
        if message.parts.iter().any(|candidate| matches!(candidate, Part::Unsent { index } if *index == part)) {
            return refuse(ErrorCode::Invalid, "that part of the message was unsent");
        }
        // A client that does not know the parts names the first, and Messages can count one with no bubble
        // before the only one there is.
        let mut shown = message.parts.iter().map(part_index).filter(|part| Look::new(mac, message, *part).is_some());
        let part = match (Look::new(mac, message, part), shown.next(), shown.next()) {
            (None, Some(only), None) => only,
            _ => part,
        };
        let Some(look) = Look::new(mac, message, part) else {
            return refuse(ErrorCode::NotFound, "the message has no such part");
        };
        let is_known = near.iter().any(|near| near.guid == message.guid);
        let near = if is_known { near } else { std::slice::from_ref(message) };
        let mut row = Vec::new();
        for near in near.iter().filter(|near| near.chat == message.chat && near.sticker_on.is_none()) {
            let mut parts: Vec<u32> = near.parts.iter().map(part_index).collect();
            parts.dedup();
            if parts.is_empty() {
                parts.push(0);
            }
            let look = |part| Some((near.guid.as_str(), part, Look::new(mac, near, part)?));
            row.extend(parts.into_iter().filter_map(look));
        }
        let at = |place: usize| {
            let looks =
                |row: &[(&str, u32, Look)]| -> Vec<Look> { row.iter().map(|(.., look)| look.clone()).collect() };
            let (guid, part, look) = &row[place];
            let (mut before, after) = (looks(&row[..place]), looks(&row[place + 1..]));
            before.reverse();
            Self { guid: (*guid).to_owned(), part: *part, look: look.clone(), before, after, anchor: None }
        };
        let place = row.iter().position(|(guid, index, _)| *guid == message.guid && *index == part);
        let Some(place) = place else {
            return Ok(Self { guid: message.guid.clone(), part, look, before: vec![], after: vec![], anchor: None });
        };
        let mut sought = at(place);
        if sought.text().is_none() {
            let mut texts = (0..row.len()).filter(|other| matches!(row[*other].2.content, Content::Text(_)));
            let anchor = match keep {
                Some(keep) => texts.find(|text| (row[*text].0, row[*text].1) == (&keep.guid, keep.part)),
                None => texts.min_by_key(|other| other.abs_diff(place)),
            };
            sought.anchor = anchor.map(|anchor| (Box::new(at(anchor)), anchor as isize - place as isize));
        }
        Ok(sought)
    }

    pub fn text(&self) -> Option<&str> {
        match &self.look.content {
            Content::Text(text) => Some(text),
            _ => None,
        }
    }

    /// The bubble that shows it. Of more than one it is the one with the most of its surroundings, and
    /// `None` when two have as much.
    pub fn find<E: Element>(&self, transcript: &Transcript<E>) -> Read<Option<E>> {
        let bubbles = transcript.bubbles()?;
        let surroundings = |place: usize| {
            let above = bubbles[..place].iter().rev().zip(&self.before);
            let below = bubbles[place + 1..].iter().zip(&self.after);
            above.take_while(|(bubble, look)| look.matches(bubble)).count()
                + below.take_while(|(bubble, look)| look.matches(bubble)).count()
        };
        let mut found: Vec<(usize, usize)> = (0..bubbles.len())
            .filter(|place| self.look.matches(&bubbles[*place]))
            .map(|place| (surroundings(place), place))
            .collect();
        found.sort_unstable();
        Ok(match found.as_slice() {
            [.., (second, _), (most, _)] if second == most => None,
            found => found.last().map(|(_, place)| bubbles[*place].element.clone()),
        })
    }

    /// What it has to look like with what stands around it, top to bottom, and what the window showed
    /// instead. For the log: a refusal has to say what did not fit.
    pub fn shapes<E>(&self, shown: &[Bubble<E>]) -> (String, String) {
        let shapes = |looks: &[Look]| looks.iter().take(LOGGED).map(Look::shape).collect::<Vec<_>>();
        let mut wanted = shapes(&self.before);
        wanted.reverse();
        wanted.push(format!("[{}]", self.look.shape()));
        wanted.extend(shapes(&self.after));
        let anchor = self.anchor.as_ref().map(|(_, distance)| format!(" anchor {distance:+}")).unwrap_or_default();
        let shown = shown.iter().map(Bubble::shape).collect::<Vec<_>>();
        (wanted.join(" ") + &anchor, shown.join(" "))
    }

    /// How far down its anchor is, and what has to be right above and below it. `None` when so many look
    /// the same that the end of them is not known.
    fn around(&self) -> Option<(isize, &[Look], &[Look])> {
        let (_, distance) = self.anchor.as_ref()?;
        let run = |looks: &[Look]| looks.iter().take_while(|look| **look == self.look).count() + 1;
        let (above, below) = (run(&self.before), run(&self.after));
        if above.max(below) > ALIKE {
            return None;
        }
        let between = distance.unsigned_abs();
        let (above, below) = if *distance < 0 { (between, below) } else { (above, between) };
        let first = |looks: &'_ Vec<Look>, count: usize| count.min(looks.len());
        Some((*distance, &self.before[..first(&self.before, above)], &self.after[..first(&self.after, below)]))
    }

    /// The bubble that shows it, counted from the one of its anchor. Everything up to the anchor has to be
    /// right, and on the other side everything up to the first that looks different: an album can be a
    /// single bubble, and then the count is off.
    pub fn find_beside<E: Element>(&self, strip: &Strip<E>, shown: &[Bubble<E>]) -> Place<E> {
        let (Some((distance, before, after)), [first, .., last]) = (self.around(), shown) else {
            return Place::Nowhere;
        };
        let (up, down) = (Place::Further(first.element.clone()), Place::Further(last.element.clone()));
        let Some(place) = strip.anchor.checked_add_signed(-distance) else { return up };
        let Some(bubble) = strip.bubbles.get(place) else { return down };
        if !self.look.matches(bubble) {
            return Place::Nowhere;
        }
        let mut above = strip.bubbles[..place].iter().rev();
        let mut below = strip.bubbles[place + 1..].iter();
        for (bubbles, looks, further) in [
            (&mut above as &mut dyn Iterator<Item = &Bubble<E>>, before, up.clone()),
            (&mut below, after, down.clone()),
        ] {
            for look in looks {
                match bubbles.next() {
                    Some(bubble) if look.matches(bubble) => {}
                    Some(_) => return Place::Nowhere,
                    None => return further,
                }
            }
            // Past the end of what the database has, any of them can be the wrong one.
            if looks.iter().all(|look| *look == self.look) && bubbles.next().is_some() {
                return Place::Nowhere;
            }
        }
        if strip.shown.contains(&place) {
            Place::Here(bubble.element.clone())
        } else if place < strip.shown.start {
            up
        } else {
            down
        }
    }
}

#[derive(Clone)]
pub enum Place<E> {
    Here(E),
    /// It takes more of the conversation to tell, past this bubble.
    Further(E),
    Nowhere,
}

/// The part of a conversation that was in the window so far. The window holds only what is near the view.
pub struct Strip<E> {
    bubbles: Vec<Bubble<E>>,
    /// Which of them the window holds now. The elements of the others can be in use for these.
    shown: Range<usize>,
    anchor: usize,
}

impl<E: Element> Strip<E> {
    pub fn new(shown: &[Bubble<E>], anchor: &E) -> Option<Self> {
        Some(Self {
            anchor: shown.iter().position(|bubble| bubble.element == *anchor)?,
            bubbles: shown.to_vec(),
            shown: 0..shown.len(),
        })
    }

    /// Adds what the window holds now, unless it is not certain where that belongs: the list uses the
    /// elements of bubbles that went out of view again, and swaps those of bubbles that look the same.
    pub fn take(&mut self, shown: &[Bubble<E>], sought: &Sought) -> bool {
        let held = &self.bubbles[self.shown.clone()];
        let place_of = |element: &E| held.iter().position(|bubble| bubble.element == *element);
        // A text there is only one of says where the others are. Without one, the elements have to.
        let is_only = |text: &Bubble<E>| {
            let count = |bubbles: &[Bubble<E>]| bubbles.iter().filter(|bubble| bubble.looks_like(text)).count();
            let known = [&sought.look].into_iter().chain(&sought.before).chain(&sought.after);
            text.text.as_ref().is_some_and(|text| !text.is_empty())
                && known.filter(|look| look.matches(text)).count() == 1
                && count(&self.bubbles) == 1
                && count(shown) == 1
        };
        let places =
            || shown.iter().enumerate().filter_map(|(at, bubble)| Some((at, bubble, place_of(&bubble.element)?)));
        let landmark = places().find(|(_, bubble, place)| held[*place] == **bubble && is_only(bubble));
        let Some((at, _, place)) = landmark.or_else(|| places().next()) else { return false };
        let place = self.shown.start + place;
        let shift = place as isize - at as isize;
        let mut kept = 0;
        for (at, bubble) in shown.iter().enumerate() {
            let before = at.checked_add_signed(shift).and_then(|place| self.bubbles.get(place));
            if before == Some(bubble) {
                kept += 1;
            } else if before.is_some_and(|before| !before.looks_like(bubble))
                || landmark.is_none() && place_of(&bubble.element).is_some()
            {
                return false;
            }
        }
        // A single one can be in use for another that looks the same.
        if landmark.is_none() && kept < 2 {
            return false;
        }
        let (above, start) = (at.saturating_sub(place), place.saturating_sub(at));
        let end = self.bubbles.len().min(start + shown.len() - above);
        self.bubbles.splice(start..end, shown.iter().cloned());
        self.shown = start..start + shown.len();
        self.anchor += above;
        true
    }
}

pub fn part_index(part: &Part) -> u32 {
    let (Part::Text { index, .. } | Part::Attachment { index, .. } | Part::Unsent { index }) = part;
    *index
}

pub fn normalized(text: &str) -> String {
    text.replace('\u{fffc}', "").trim().to_owned()
}

fn ends_with_time(label: &str, time: &str) -> bool {
    // Some locales put a narrow space before AM and PM.
    let plain = |text: &str| text.replace(['\u{202f}', '\u{a0}'], " ").trim().to_owned();
    let (label, time) = (plain(label), plain(time));
    // 11:50 ends in 1:50.
    label.strip_suffix(&time).is_some_and(|rest| !rest.ends_with(|last: char| last.is_ascii_digit()))
}

/// The variation selector that makes a sign an emoji is not always written.
pub fn same_emoji(one: &str, other: &str) -> bool {
    let signs = |text: &str| text.chars().filter(|sign| *sign != '\u{fe0f}').collect::<String>();
    one == other || !one.is_empty() && signs(one) == signs(other)
}

/// Whether a name Messages shows for somebody is or holds that address.
pub fn shows_address(shown: &str, address: &str) -> bool {
    let digits = |text: &str| text.chars().filter(char::is_ascii_digit).collect::<String>();
    if address.contains('@') {
        let word =
            |sign: char| sign == ',' || sign.is_whitespace() || matches!(sign, '<' | '>' | '(' | ')' | '\u{200e}');
        return shown.split(word).any(|part| part.eq_ignore_ascii_case(address));
    }
    let number = digits(address);
    // A number can be shown as it is dialled in its own country.
    shown.split(',').any(|part| {
        let part = digits(part);
        let national = part.trim_start_matches('0');
        national.len() >= 7 && number.ends_with(national)
    })
}

/// The guid in the name Messages gives an item of its list of conversations. `None` for an item that
/// is no conversation.
pub fn chat_in_item(item: &str) -> Option<&str> {
    let guid = item.strip_prefix("list-").or_else(|| item.strip_prefix("pinned-"))?;
    (guid.split(';').count() == 3).then_some(guid)
}

/// The address or room in the guid of a chat.
pub fn chat_identifier(guid: &str) -> &str {
    guid.rsplit(';').next().unwrap_or(guid)
}

/// The service in a guid says how the chat began and not which chat it is.
pub fn same_chat(one: &str, other: &str) -> bool {
    let rest = |guid: &str| guid.split_once(';').map(|(_, rest)| rest.to_ascii_lowercase());
    one == other || rest(one).is_some() && rest(one) == rest(other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_time_at_the_end_in_the_macs_own_notation() {
        assert!(ends_with_time("Someone, see you at 9:00, 13:50", "13:50"));
        assert!(!ends_with_time("Someone, see you at 13:50, 13:51", "13:50"));
        assert!(ends_with_time("Someone, hi, 1:50\u{202f}PM", "1:50 PM"));
        assert!(!ends_with_time("Someone, hi, 11:50 PM", "1:50\u{202f}PM"));
    }

    #[test]
    fn reads_the_guid_in_the_name_of_an_open_item() {
        assert_eq!(chat_in_item("list-any;-;ana@example.com"), Some("any;-;ana@example.com"));
        assert_eq!(chat_in_item("pinned-any;+;chat1-2"), Some("any;+;chat1-2"));
        for item in ["CKConversationListNewMessageCellIdentifier", "list-", "list-any", "any;-;ana@example.com"] {
            assert_eq!(chat_in_item(item), None);
        }
    }

    #[test]
    fn tells_chats_apart_by_kind_and_address() {
        assert!(same_chat("any;-;ana@example.com", "iMessage;-;ana@example.com"));
        assert!(!same_chat("any;-;1", "any;+;1"));
        assert!(!same_chat("any;-;ana@example.com", "any;-;eva@example.com"));
    }

    #[test]
    fn knows_an_address_as_messages_shows_it() {
        assert!(shows_address("\u{200e}Ana, ana@example.com", "Ana@example.com"));
        assert!(!shows_address("diana@example.com", "ana@example.com"));
        assert!(shows_address("612 34 56 78", "+34612345678"));
        assert!(shows_address("07700 900123", "+447700900123"));
        assert!(!shows_address("612 34 56 79", "+34612345678"));
        assert!(!shows_address("2 People", "+34612345678"));
    }
}
