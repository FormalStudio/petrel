//! The window of Messages as it is at one moment, and how a message is told apart in it.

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
        if role == "AXMenuBar" {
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
        let mut windows = nodes.iter().filter(|node| node.role == "AXWindow" && node.identifier == "SceneWindow");
        let Some(window) = windows.next().map(|node| node.element.clone()) else {
            return refuse(ErrorCode::Unavailable, "Messages has no window open on the Mac");
        };
        // A second one shows a chat that the preferences do not name.
        if windows.next().is_some() {
            return refuse(ErrorCode::Busy, "Messages has more than one window open on the Mac");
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
        self.with_identifier("TranscriptCollectionView").map(|element| Transcript { element })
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
}

pub struct Bubble<E> {
    pub element: E,
    /// Absent when it shows something else than text.
    text: Option<String>,
    is_link: bool,
    label: String,
    from_me: bool,
}

impl<E: Element> Transcript<E> {
    /// Top to bottom.
    pub fn bubbles(&self) -> Read<Vec<Bubble<E>>> {
        let whole = self.element.frame()?;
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
            bubbles.push(Bubble {
                element: node.element,
                text,
                is_link: node.role == "AXLink",
                label,
                from_me: before > after,
            });
        }
        Ok(bubbles)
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
#[derive(Clone, Debug)]
pub struct Sought {
    content: Content,
    from_me: bool,
    time: String,
}

impl Sought {
    pub fn new(mac: &impl System, message: &Message, part: u32) -> Result<Self, Trouble> {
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
                Part::Unsent { index } if *index == part => {
                    return refuse(ErrorCode::Invalid, "that part of the message was unsent");
                }
                _ => {}
            }
        }
        // An app's message, such as a poll, can have no parts.
        let content = content.or((message.app.is_some() && part == 0).then_some(Content::Other));
        let Some(content) = content else { return refuse(ErrorCode::NotFound, "the message has no such part") };
        Ok(Self { content, from_me: message.from_me, time: mac.time_of_day(message.date) })
    }

    pub fn text(&self) -> Option<&str> {
        match &self.content {
            Content::Text(text) => Some(text),
            _ => None,
        }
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

    /// The one bubble that shows it. `None` when there are none or more.
    pub fn find<E: Element>(&self, transcript: &Transcript<E>) -> Read<Option<E>> {
        let mut found = transcript.bubbles()?.into_iter().filter(|bubble| self.matches(bubble));
        Ok(match (found.next(), found.next()) {
            (Some(bubble), None) => Some(bubble.element),
            _ => None,
        })
    }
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
