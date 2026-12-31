//! Messages as it was read on macOS 27.3: the identifiers, the nesting and what each action does are
//! recorded, the conversations are made up.

use std::cell::{RefCell, RefMut};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use super::system::{Element, Key, NoDiskAccess, NotifyButton, Read, Rect, System, Unreadable};

#[derive(Clone, Debug)]
pub struct Line {
    pub guid: String,
    /// Empty for a photo.
    pub text: String,
    pub time: String,
    pub from_me: bool,
    pub tapbacks: Vec<String>,
}

pub fn line(guid: &str, text: &str, time: &str, from_me: bool) -> Line {
    Line { guid: guid.into(), text: text.into(), time: time.into(), from_me, tapbacks: vec![] }
}

#[derive(Clone, Debug, Default)]
pub struct Conversation {
    pub guid: String,
    pub name: String,
    pub members: Vec<String>,
    pub lines: Vec<Line>,
    pub unread: bool,
    pub draft: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MenuOf {
    Message(String),
    Title,
    Person(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Sheet {
    Name { text: String, noticed: bool },
    Add { text: String, token: Option<String> },
    Ask { button: &'static str, about: String },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Picker {
    pub query: String,
    pub chosen: Option<usize>,
    pub asks_tone: bool,
}

type Work = Box<dyn FnOnce(&mut State)>;
type Hook = Option<Work>;

pub struct State {
    pub chats: Vec<Conversation>,
    /// The guid of the open chat, as the preferences and the list have it.
    pub open: String,
    /// The chat whose conversation is in the window. It follows later.
    pub view: String,
    pub view_takes: Duration,
    pub addressing: Option<Vec<String>>,
    pub menu: Option<MenuOf>,
    pub sheet: Option<Sheet>,
    pub picker: Option<Picker>,
    pub thread: Option<String>,
    pub editing: Option<(String, String)>,
    pub details: bool,
    pub marked: Option<String>,

    pub allowed: bool,
    pub running: bool,
    pub english: bool,
    pub reads_disk: bool,
    pub on_console: bool,
    pub in_front: bool,
    pub comes_forward: bool,
    /// Whether an address that is added is on iMessage.
    pub registered: bool,
    /// How often it was brought to the front and did not go back.
    pub forward: i32,
    pub left_front: Option<Duration>,
    pub input: Option<Duration>,
    pub click: Option<Duration>,
    pub pointer: (f64, f64),
    pub windows: usize,
    pub hidden_windows: bool,
    pub needs_read_command: bool,
    pub pending_notify: bool,
    pub newest: i64,
    /// What is written in the field of every window after the first.
    pub spare: String,
    pub link_takes: Duration,
    /// The chat links open, when it is not the one they are for.
    pub link_opens: Option<String>,
    pub ignores_links: bool,
    /// Whether the row of the open chat is in the part of the list that is in view.
    pub shows_rows: bool,
    /// Whether a link for a single address opens the chat there is with it.
    pub knows_addresses: bool,
    pub opens_menus: bool,
    pub takes_text: bool,
    pub sends: bool,
    pub asks_tone: bool,
    /// Whether it says where deleted messages go.
    pub explains: bool,
    /// Whether it asks before it removes, leaves or deletes.
    pub asks: bool,
    /// What becomes of a text that is written.
    pub rewrites: fn(&str) -> String,
    /// How much later than its answer, which is that it failed, a text gets into the field.
    pub writes_late: Option<Duration>,
    /// After how many looks at it the menu closes by itself.
    pub menu_lasts: Option<usize>,
    /// Counts what was opened, by whomever: no two menus or sheets are the same.
    pub opened: u32,
    /// How many bubbles the window holds on each side of the one in view, when that is not all of them.
    pub holds: Option<usize>,
    pub in_view: String,
    /// Two bubbles that have each other's element.
    pub swapped: Option<[&'static str; 2]>,
    pub after_scroll: Hook,
    /// The bubble a thread opens at, when it does not show the message it is about at first.
    pub thread_end: Option<String>,
    pub missing: HashSet<String>,
    pub after_menu: Hook,
    pub after_write: Hook,

    /// What was done, in order.
    pub log: Vec<String>,
    pub keys: Vec<Key>,
    clock: Duration,
    pub stop: Duration,
    later: Vec<(Duration, Work)>,
}

impl State {
    pub fn chat(&mut self) -> &mut Conversation {
        let view = self.view.clone();
        self.chats.iter_mut().find(|chat| chat.guid == view).unwrap()
    }

    pub fn after(&mut self, time: Duration, work: impl FnOnce(&mut Self) + 'static) {
        self.later.push((self.clock + time, Box::new(work)));
    }

    /// Somebody types, in whatever is in front.
    pub fn is_typed(&mut self, text: &str) {
        self.input = Some(self.clock);
        if self.in_front {
            self.chat().draft.push_str(text);
        }
    }

    /// Somebody uses Messages from now on.
    pub fn is_used(&mut self) {
        (self.in_front, self.input, self.click) = (true, Some(self.clock), Some(self.clock));
    }

    pub fn opens_sheet(&mut self, sheet: Sheet) {
        self.opened += 1;
        self.sheet = Some(sheet);
    }

    /// Gone from the menu or the details of the group, unless it asks first.
    fn asks(&mut self, button: &'static str, about: String) {
        if self.asks {
            self.opens_sheet(Sheet::Ask { button, about });
        } else {
            self.log.push(format!("{button} {about}"));
        }
    }

    /// The message in the element that is named after one, and the other way round.
    fn behind(&self, guid: &str) -> String {
        match self.swapped {
            Some([one, other]) if guid == one => other.into(),
            Some([one, other]) if guid == other => one.into(),
            _ => guid.into(),
        }
    }

    fn line(&self, guid: &str) -> Option<&Line> {
        self.chats.iter().flat_map(|chat| &chat.lines).find(|line| line.guid == guid)
    }

    pub fn show(&mut self, chat: &str) {
        if self.open != chat || self.addressing.is_some() {
            self.addressing = None;
            self.open = chat.into();
            let chat = chat.to_owned();
            let turn = move |state: &mut Self| {
                if state.open == chat && state.view != chat {
                    (state.menu, state.thread, state.editing, state.marked) = (None, None, None, None);
                    state.details = false;
                    state.view = chat;
                }
            };
            if self.view_takes.is_zero() { turn(self) } else { self.after(self.view_takes, turn) }
        }
    }

    fn mark(&mut self, message: String) {
        self.marked = Some(message.clone());
        self.in_view = message.clone();
        self.after(Duration::from_secs(2), move |state| {
            if state.marked.as_ref() == Some(&message) {
                state.marked = None;
            }
        });
    }

    pub fn is_clean(&self) -> bool {
        self.menu.is_none()
            && self.sheet.is_none()
            && self.picker.is_none()
            && self.thread.is_none()
            && self.editing.is_none()
            && self.addressing.is_none()
            && !self.details
            && self.chats.iter().all(|chat| chat.draft.is_empty())
    }

    fn follow(&mut self, link: &str) {
        let (name, value) = link.strip_prefix("imessage:open?").unwrap().split_once('=').unwrap();
        let value = value.replace("%3A", ":").replace("%2F", "/").replace("%40", "@").replace("%2B", "+");
        let value = value.replace("%2C", ",");
        self.log.push(format!("link {name}"));
        let known = self.chats.iter().find(|chat| self.knows_addresses && chat.guid.ends_with(&format!(";{value}")));
        if name == "addresses" && known.is_none() && self.link_opens.is_none() {
            self.addressing = Some(value.split(',').map(str::to_owned).collect());
            return;
        }
        let message = value.split_once('/').map(|(_, guid)| guid.to_owned());
        // One to a photo does nothing.
        if message.as_ref().is_some_and(|guid| self.line(guid).is_some_and(|line| line.text.is_empty())) {
            return;
        }
        let found = self.chats.iter().find(|chat| match &message {
            Some(guid) => chat.lines.iter().any(|line| line.guid == *guid),
            None => chat.guid.ends_with(&format!(";{value}")),
        });
        if let Some(chat) = self.link_opens.clone().or(found.map(|chat| chat.guid.clone())) {
            self.show(&chat);
            if self.hidden_windows
                && !self.needs_read_command
                && let Some(open) = self.chats.iter_mut().find(|c| c.guid == chat)
            {
                open.unread = false;
            }
            if let Some(message) = message {
                if self.view_takes.is_zero() {
                    self.mark(message);
                } else {
                    self.after(self.view_takes, move |state| state.mark(message));
                }
            }
        }
    }

    pub fn press(&mut self, key: Key) {
        self.keys.push(key);
        if let Some(picker) = &mut self.picker {
            match key {
                Key::Down => picker.chosen = Some(picker.chosen.map_or(0, |place| place + 2)),
                Key::Right => picker.chosen = picker.chosen.map(|place| place + 1),
                Key::Return if picker.chosen.is_some() && self.asks_tone => picker.asks_tone = true,
                Key::Return if picker.chosen.is_some() => self.pick(),
                Key::Escape => self.picker = None,
                _ => {}
            }
            return;
        }
        match (&mut self.sheet, key) {
            (Some(Sheet::Name { noticed, .. }), Key::Space | Key::Delete) => *noticed = true,
            (Some(Sheet::Add { text, token }), Key::Return) => *token = Some(std::mem::take(text)),
            (Some(_), _) => {}
            (None, Key::Return) if self.sends => {
                let text = std::mem::take(&mut self.chat().draft);
                let to = self.addressing.take().map_or(self.view.clone(), |addresses| addresses.join("+"));
                let thread = self.thread.as_ref().map(|guid| format!(" under {guid}")).unwrap_or_default();
                self.log.push(format!("send {text} to {to}{thread}"));
            }
            _ => {}
        }
    }

    fn pick(&mut self) {
        let picker = self.picker.take().unwrap();
        let emoji = found(&picker.query).remove(picker.chosen.unwrap_or(0));
        self.log.push(format!("emoji {emoji}"));
    }

    fn choose(&mut self, item: &str) {
        let menu = self.menu.take().unwrap();
        match (menu, item) {
            (MenuOf::Message(guid), "reply…") => self.thread = Some(guid),
            (MenuOf::Message(guid), "edit") => {
                let text = self.line(&guid).unwrap().text.clone();
                self.editing = Some((guid, text));
            }
            (MenuOf::Message(_), "add_emoji_as_tapback") => self.picker = Some(Picker::default()),
            (MenuOf::Title, "edit_name_&_photo") => {
                let text = self.chat().name.clone();
                self.opens_sheet(Sheet::Name { text, noticed: false });
            }
            (MenuOf::Person(address), "Remove from Group") => {
                let about = format!("{address} from {}", self.view);
                self.asks("Remove", about);
            }
            (MenuOf::Message(guid), item) => self.log.push(format!("{item} {guid}")),
            (_, item) => self.log.push(item.into()),
        }
    }

    fn items(&self) -> Vec<String> {
        let names = match self.menu.as_ref().unwrap() {
            MenuOf::Title => vec!["edit_name_&_photo"],
            MenuOf::Person(_) => vec!["", "Remove from Group"],
            MenuOf::Message(guid) => {
                let line = self.line(guid).unwrap();
                let mut names =
                    vec!["heart", "thumbs_up", "thumbs_down", "ha_ha!", "exclamation_mark", "question_mark"];
                names.extend(line.tapbacks.iter().map(String::as_str).filter(|name| !name.is_ascii()));
                names.extend(["add_emoji_as_tapback", "reply…"]);
                names.extend(if line.from_me { vec!["edit", "undo_send"] } else { vec![] });
                names
            }
        };
        names.into_iter().filter(|name| !self.missing.contains(*name)).map(str::to_owned).collect()
    }
}

fn found(query: &str) -> Vec<String> {
    if query == "crab" {
        return ["♋️", "🐚", "🐙", "🦀"].map(str::to_owned).into();
    }
    let named = emojis::iter().filter(|emoji| !query.is_empty() && emoji.name() == query);
    named.map(|emoji| emoji.as_str().to_owned()).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub enum Id {
    App,
    MenuBar,
    MenuBarItem(&'static str),
    ConversationMenu,
    Window(usize),
    Close(usize),
    SpareField,
    List,
    Row(String),
    Title,
    Transcript,
    Entry,
    Dismiss,
    Bubble(String),
    Text(String),
    Editor,
    /// The field of a chat. One that was left can still be written to, and nothing of it gets there.
    Field(String),
    Token(String),
    Menu(u32),
    Item(String),
    Sheet(u32),
    SheetField,
    SheetToken(String),
    SheetButton(&'static str),
    Header,
    Button(&'static str),
    Person(String),
    Popover,
    Search,
    Results,
    Found(String),
}

#[derive(Clone)]
pub struct FakeElement {
    state: Rc<RefCell<State>>,
    pub id: Id,
}

impl PartialEq for FakeElement {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl FakeElement {
    fn read(&self) -> Read<RefMut<'_, State>> {
        let state = self.state.borrow_mut();
        if state.clock >= state.stop { Err(Unreadable) } else { Ok(state) }
    }

    fn children_of(&self, state: &mut State) -> Vec<Id> {
        match &self.id {
            Id::App if state.hidden_windows => vec![Id::App, Id::MenuBar],
            Id::App => (0..state.windows).map(Id::Window).chain([Id::MenuBar]).collect(),
            Id::MenuBar if state.english => ["File", "Edit", "View", "Conversation"].map(Id::MenuBarItem).to_vec(),
            Id::MenuBar => ["Archivo", "Edición"].map(Id::MenuBarItem).to_vec(),
            Id::MenuBarItem("Conversation") => vec![Id::ConversationMenu],
            Id::ConversationMenu => {
                let single = if state.chat().unread { "Mark as Read" } else { "Mark as Unread" };
                vec![Id::Item("Mark All as Read".into()), Id::Item(single.into())]
            }
            Id::Window(0) => {
                if state.picker.is_some() {
                    return vec![Id::Popover];
                }
                let mut parts = vec![Id::List, Id::Title];
                parts.extend(state.addressing.clone().unwrap_or_default().into_iter().map(Id::Token));
                parts.extend([Id::Transcript, Id::Entry]);
                if state.sheet.is_none() {
                    parts.push(Id::Field(state.view.clone()));
                }
                if state.editing.is_some() {
                    parts.extend([Id::Button("Cancel edit"), Id::Button("Send edit")]);
                }
                if state.details {
                    parts.extend([Id::Header, Id::Button("Add"), Id::Button("Leave this Conversation")]);
                    parts.extend(state.chat().members.clone().into_iter().map(Id::Person));
                }
                parts.extend(state.sheet.is_some().then_some(Id::Sheet(state.opened)));
                parts.extend(state.menu.is_some().then_some(Id::Menu(state.opened)));
                parts
            }
            Id::Window(_) => vec![Id::SpareField],
            Id::List => state.chats.iter().map(|chat| Id::Row(chat.guid.clone())).collect(),
            Id::Transcript if state.addressing.is_some() => vec![],
            Id::Transcript => {
                let thread = state.thread.clone();
                let top = state.thread_end.clone().or(thread.clone());
                let shown = |line: &&Line| thread.is_none() || top.as_ref() == Some(&line.guid);
                let (holds, in_view) = (state.holds.unwrap_or(usize::MAX), state.in_view.clone());
                let lines = &state.chat().lines;
                let middle = lines.iter().position(|line| line.guid == in_view).unwrap_or(lines.len() - 1);
                let near = lines.iter().enumerate().filter(|(place, _)| place.abs_diff(middle) <= holds);
                let near = near.map(|(_, line)| line).filter(shown);
                let guids: Vec<String> = near.map(|line| line.guid.clone()).collect();
                let bubbles = guids.iter().map(|guid| Id::Bubble(state.behind(guid)));
                thread.iter().map(|_| Id::Dismiss).chain(bubbles).collect()
            }
            Id::Bubble(guid) if state.editing.as_ref().is_some_and(|(edited, _)| *edited == state.behind(guid)) => {
                vec![Id::Editor]
            }
            Id::Bubble(guid) if state.line(&state.behind(guid)).is_some_and(|line| line.text.is_empty()) => vec![],
            Id::Bubble(guid) => vec![Id::Text(state.behind(guid))],
            Id::Menu(_) if state.menu.is_none() => vec![],
            Id::Menu(_) => {
                let items = state.items().into_iter().map(Id::Item).collect();
                if let Some(lasts) = &mut state.menu_lasts {
                    *lasts = lasts.saturating_sub(1);
                    if *lasts == 0 {
                        state.menu = None;
                    }
                }
                items
            }
            Id::Sheet(_) if state.sheet.is_none() => vec![],
            Id::Sheet(_) => match state.sheet.as_ref().unwrap() {
                Sheet::Name { .. } => vec![Id::SheetField, Id::SheetButton("Cancel"), Id::SheetButton("Done")],
                Sheet::Add { token, .. } => {
                    let mut parts = vec![Id::SheetField, Id::SheetButton("Cancel"), Id::SheetButton("Add")];
                    parts.extend(token.clone().map(Id::SheetToken));
                    parts
                }
                Sheet::Ask { button: "OK", .. } => vec![Id::SheetButton("OK")],
                Sheet::Ask { button, .. } => vec![Id::SheetButton("Cancel"), Id::SheetButton(button)],
            },
            Id::Popover => {
                let picker = state.picker.as_ref().unwrap();
                let mut parts = vec![Id::Search, Id::Results];
                if picker.asks_tone {
                    parts.extend(["👋", "👋🏻", "👋🏼", "👋🏽", "👋🏾", "👋🏿"].map(Id::Button));
                }
                parts
            }
            Id::Results => {
                let query = state.picker.as_ref().map(|picker| picker.query.clone());
                found(&query.unwrap_or_default()).into_iter().map(Id::Found).collect()
            }
            _ => vec![],
        }
    }
}

impl Element for FakeElement {
    fn text(&self, attribute: &str) -> Read<String> {
        let mut state = self.read()?;
        let state = &mut *state;
        Ok(match (attribute, &self.id) {
            ("AXRole", id) => match id {
                Id::App => "AXApplication",
                Id::MenuBar => "AXMenuBar",
                Id::Window(_) => "AXWindow",
                Id::Title | Id::Dismiss | Id::SheetButton(_) | Id::Button(_) | Id::Person(_) => "AXButton",
                Id::Text(_) => "AXTextArea",
                Id::Editor | Id::Field(_) | Id::SpareField | Id::SheetField | Id::Search => "AXTextField",
                Id::Token(_) | Id::SheetToken(_) => "AXPopUpButton",
                Id::Menu(_) | Id::ConversationMenu => "AXMenu",
                Id::Item(_) => "AXMenuItem",
                Id::Sheet(_) => "AXSheet",
                Id::Popover => "AXPopover",
                Id::Results => "AXCell",
                Id::Found(_) => "AXUnknown",
                _ => "AXGroup",
            }
            .into(),
            ("AXSubrole", Id::Search) => "AXSearchField".into(),
            ("AXIdentifier", id) => match id {
                Id::Window(_) => "SceneWindow",
                Id::List => "ConversationList",
                Id::Title => "ConversationTitle",
                Id::Transcript => "TranscriptCollectionView",
                Id::Entry => "MessageEntryView",
                Id::Bubble(_) => "Sticker",
                Id::Text(_) => "CKBalloonTextView",
                Id::Field(_) | Id::SpareField => "messageBodyField",
                Id::Item(name) if name == "Mark as Read" => "mark_as_read",
                Id::Item(name) if name == "Mark All as Read" => "mark_all_as_read",
                Id::Item(name) => name,
                Id::SheetField if matches!(state.sheet, Some(Sheet::Add { .. })) => "To:",
                Id::Header => "DetailsHeaderTitle",
                Id::Person(_) => "AvatarView-GroupParticipant",
                _ => "",
            }
            .into(),
            ("AXTitle", Id::MenuBarItem(name)) => (*name).into(),
            ("AXTitle", Id::Item(name)) => match (&state.menu, name.as_str()) {
                (Some(MenuOf::Person(address)), "") => address.clone(),
                _ => name.clone(),
            },
            ("AXTitle", Id::Button(name) | Id::SheetButton(name)) => (*name).into(),
            ("AXDescription", Id::Title) => state.chat().name.clone(),
            ("AXDescription", Id::Token(address) | Id::SheetToken(address)) => {
                format!("{address}, {}", if state.registered { "iMessage" } else { "Not registered" })
            }
            ("AXDescription", Id::Found(emoji)) => emoji.clone(),
            ("AXDescription", Id::Results) => "Search Results".into(),
            ("AXDescription", Id::Bubble(guid)) => {
                let line = state.line(&state.behind(guid)).ok_or(Unreadable)?;
                format!("{}, {}, {}", if line.from_me { "Your iMessage" } else { "Ana" }, line.text, line.time)
            }
            ("AXPlaceholderValue", Id::Field(_)) => "iMessage".into(),
            ("AXValue", Id::Text(guid)) => state.line(guid).ok_or(Unreadable)?.text.clone(),
            ("AXValue", Id::Field(guid)) => {
                state.chats.iter().find(|chat| chat.guid == *guid).ok_or(Unreadable)?.draft.clone()
            }
            ("AXValue", Id::SpareField) => state.spare.clone(),
            ("AXValue", Id::Editor) => state.editing.clone().ok_or(Unreadable)?.1,
            ("AXValue", Id::Search) => state.picker.clone().ok_or(Unreadable)?.query,
            ("AXValue", Id::SheetField) => match state.sheet.clone() {
                Some(Sheet::Name { text, .. } | Sheet::Add { text, .. }) => text,
                _ => return Err(Unreadable),
            },
            ("AXMenuItemMarkChar", Id::Item(name)) => match &state.menu {
                Some(MenuOf::Message(guid)) if state.line(guid).is_some_and(|line| line.tapbacks.contains(name)) => {
                    "✓".into()
                }
                _ => String::new(),
            },
            _ => String::new(),
        })
    }

    fn flag(&self, attribute: &str) -> Read<Option<bool>> {
        let mut state = self.read()?;
        Ok(match (attribute, &self.id) {
            ("AXFrontmost", Id::App) => Some(state.in_front),
            ("AXMain", Id::Window(place)) => Some(*place == 0),
            ("AXSelected", Id::Bubble(guid)) => {
                let guid = &state.behind(guid);
                Some(state.marked.as_ref() == Some(guid) && state.line(guid).is_some_and(|line| !line.text.is_empty()))
            }
            ("AXEnabled", Id::SheetButton("Done")) => {
                Some(matches!(state.sheet, Some(Sheet::Name { noticed: true, .. })))
            }
            ("AXEnabled", Id::SheetButton("Add")) => {
                Some(matches!(state.sheet, Some(Sheet::Add { token: Some(_), .. })))
            }
            ("AXEnabled", Id::Button("Leave this Conversation")) => Some(state.chat().members.len() > 2),
            _ => None,
        })
    }

    fn elements(&self, attribute: &str) -> Read<Vec<Self>> {
        let mut state = self.read()?;
        let found = match (attribute, &self.id) {
            ("AXChildren", _) => self.children_of(&mut state),
            ("AXCloseButton", Id::Window(place)) => vec![Id::Close(*place)],
            ("AXSelectedChildren", Id::List) if state.addressing.is_none() && state.shows_rows => {
                vec![Id::Row(state.open.clone())]
            }
            ("AXFocusedUIElement", Id::App) => vec![match (&state.picker, &state.sheet) {
                (Some(_), _) => Id::Search,
                (None, Some(_)) => Id::SheetField,
                _ => Id::Field(state.view.clone()),
            }],
            _ => vec![],
        };
        Ok(found.into_iter().map(|id| Self { state: self.state.clone(), id }).collect())
    }

    fn frame(&self) -> Read<Rect> {
        let state = self.read()?;
        let (x, width) = match &self.id {
            // The transcript extends behind the sidebar. A wide incoming bubble crosses its midpoint.
            Id::Transcript => (0.0, 1024.0),
            Id::Entry => (320.0, 704.0),
            Id::Bubble(guid) => {
                if state.line(&state.behind(guid)).ok_or(Unreadable)?.from_me {
                    (804.0, 200.0)
                } else {
                    (340.0, 366.5)
                }
            }
            _ => (0.0, 1300.0),
        };
        // Two on a row.
        if let (Id::Found(emoji), Some(picker)) = (&self.id, &state.picker) {
            let place = found(&picker.query).iter().position(|found| found == emoji).ok_or(Unreadable)?;
            return Ok(Rect { x: (place % 2 * 50) as f64, y: (place / 2 * 50) as f64, width: 40.0, height: 40.0 });
        }
        Ok(Rect { x, y: 0.0, width, height: 800.0 })
    }

    fn actions(&self) -> Read<Vec<String>> {
        let state = self.read()?;
        let own = |name: &str| format!("Name:{name}\nTarget:0x0\nSelector:(null)");
        Ok(match &self.id {
            Id::Row(guid) => {
                let unread = state.chats.iter().any(|chat| chat.guid == *guid && chat.unread);
                vec!["AXPress".into(), own(if unread { "Mark as Read" } else { "Mark as Unread" }), own("Delete…")]
            }
            Id::Title => vec!["AXPress".into(), own("Conversation Details")],
            _ => vec!["AXPress".into()],
        })
    }

    fn perform(&self, action: &str) -> bool {
        let Ok(mut state) = self.read() else { return false };
        let action = action.lines().next().unwrap();
        match (action, &self.id) {
            ("AXShowMenu", id) => {
                let menu = match id {
                    Id::Bubble(guid) => MenuOf::Message(state.behind(guid)),
                    Id::Person(address) => MenuOf::Person(address.clone()),
                    _ => MenuOf::Title,
                };
                state.opened += 1;
                state.menu = state.opens_menus.then_some(menu);
                if let Some(hook) = state.after_menu.take() {
                    hook(&mut state);
                }
            }
            ("AXScrollToVisible", Id::Bubble(guid)) => {
                state.in_view = state.behind(guid);
                if state.thread.is_some() {
                    state.thread_end = None;
                }
                if let Some(hook) = state.after_scroll.take() {
                    hook(&mut state);
                }
            }
            ("AXPress", Id::Close(place)) if *place > 0 && state.windows > 1 => state.windows -= 1,
            ("AXPress", Id::Close(_)) => return false,
            ("AXCancel", Id::Menu(_)) => state.menu = None,
            ("AXCancel", Id::Dismiss) => state.thread = None,
            ("AXPress", Id::Item(name)) if name == "Mark as Read" && state.menu.is_none() => {
                let chat = state.chat();
                chat.unread = false;
                let guid = chat.guid.clone();
                state.log.push(format!("Mark as Read {guid}"));
            }
            ("AXPress", Id::Item(_)) if state.menu.is_none() => return false,
            ("AXPress", Id::Item(name)) => state.choose(name),
            ("AXPress", Id::Button("Send edit")) => {
                let (guid, text) = state.editing.take().unwrap();
                state.log.push(format!("edit {guid} to {text}"));
            }
            ("AXPress", Id::Button("Cancel edit")) => state.editing = None,
            ("AXPress", Id::Button("Add")) => state.opens_sheet(Sheet::Add { text: String::new(), token: None }),
            ("AXPress", Id::Button("Leave this Conversation")) => {
                let about = state.view.clone();
                state.asks("Leave", about);
            }
            ("AXPress", Id::Button(tone)) if state.picker.is_some() => {
                state.picker = None;
                state.log.push(format!("emoji {tone}"));
            }
            ("AXPress", Id::SheetButton(name)) => {
                let sheet = state.sheet.take();
                match (*name, sheet.unwrap()) {
                    ("Done", Sheet::Name { text, .. }) => {
                        let group = state.view.clone();
                        state.log.push(format!("name {text} on {group}"));
                    }
                    ("Add", Sheet::Add { token, .. }) => {
                        let group = state.view.clone();
                        state.log.push(format!("add {} to {group}", token.unwrap()));
                    }
                    ("Delete", Sheet::Ask { about, .. }) if state.explains => {
                        state.explains = false;
                        state.opens_sheet(Sheet::Ask { button: "OK", about });
                    }
                    ("Delete" | "OK", Sheet::Ask { about, .. }) => {
                        state.log.push(format!("Delete {about}"));
                        state.addressing = Some(vec![]);
                    }
                    (name, Sheet::Ask { about, .. }) if name != "Cancel" => state.log.push(format!("{name} {about}")),
                    _ => {}
                }
            }
            ("Name:Conversation Details", _) => state.details = !state.details,
            ("Name:Delete…", Id::Row(guid)) => {
                state.asks("Delete", guid.clone());
                if !state.asks {
                    state.addressing = Some(vec![]);
                }
            }
            (name, Id::Row(guid)) if name.starts_with("Name:") => state.log.push(format!("{} {guid}", &name[5..])),
            _ => {}
        }
        true
    }

    fn write(&self, value: &str) -> bool {
        let Ok(mut state) = self.read() else { return false };
        if !state.takes_text {
            return false;
        }
        match &self.id {
            Id::Field(guid) if state.view == *guid => {
                if value == " " {
                    state.log.push(format!("typing in {guid}"));
                }
                let (value, guid) = ((state.rewrites)(value), guid.clone());
                if let Some(late) = state.writes_late {
                    let chat = move |chat: &&mut Conversation| chat.guid == guid;
                    state.after(late, move |state| state.chats.iter_mut().find(chat).unwrap().draft = value);
                    return false;
                }
                state.chat().draft = value;
            }
            Id::Editor => state.editing.as_mut().unwrap().1 = value.into(),
            Id::Search => state.picker.as_mut().unwrap().query = value.into(),
            Id::SheetField => {
                if let Some(Sheet::Name { text, .. } | Sheet::Add { text, .. }) = &mut state.sheet {
                    *text = value.into();
                }
            }
            _ => {}
        }
        if !value.is_empty()
            && let Some(hook) = state.after_write.take()
        {
            hook(&mut state);
        }
        true
    }
}

#[derive(Clone)]
pub struct FakeMac {
    pub state: Rc<RefCell<State>>,
}

impl FakeMac {
    pub fn element(&self, id: Id) -> FakeElement {
        FakeElement { state: self.state.clone(), id }
    }

    pub fn new(chats: Vec<Conversation>) -> Self {
        let state = State {
            open: chats[0].guid.clone(),
            view: chats[0].guid.clone(),
            view_takes: Duration::ZERO,
            chats,
            addressing: None,
            menu: None,
            sheet: None,
            picker: None,
            thread: None,
            editing: None,
            details: false,
            marked: None,
            allowed: true,
            running: true,
            english: true,
            reads_disk: true,
            on_console: true,
            in_front: false,
            comes_forward: true,
            registered: true,
            forward: 0,
            left_front: None,
            input: None,
            click: None,
            pointer: (-1.0, -1.0),
            windows: 1,
            hidden_windows: false,
            needs_read_command: false,
            pending_notify: false,
            newest: 0,
            spare: String::new(),
            link_takes: Duration::from_millis(250),
            link_opens: None,
            ignores_links: false,
            shows_rows: true,
            knows_addresses: false,
            opens_menus: true,
            takes_text: true,
            sends: true,
            asks_tone: false,
            explains: false,
            asks: true,
            rewrites: str::to_owned,
            writes_late: None,
            menu_lasts: None,
            opened: 0,
            holds: None,
            in_view: String::new(),
            swapped: None,
            after_scroll: None,
            thread_end: None,
            missing: HashSet::new(),
            after_menu: None,
            after_write: None,
            log: vec![],
            keys: vec![],
            clock: Duration::from_secs(1000),
            stop: Duration::MAX,
            later: vec![],
        };
        Self { state: Rc::new(RefCell::new(state)) }
    }
}

impl System for FakeMac {
    type Element = FakeElement;

    fn allowed(&self) -> bool {
        self.state.borrow().allowed
    }
    fn permission_list(&self) -> &'static str {
        "The List"
    }
    fn is_running(&self) -> bool {
        self.state.borrow().running
    }
    fn in_english(&self) -> bool {
        self.state.borrow().english
    }
    fn messages(&self) -> Option<FakeElement> {
        self.is_running().then(|| FakeElement { state: self.state.clone(), id: Id::App })
    }
    fn preference(&self, _: &str) -> Result<Option<String>, NoDiskAccess> {
        let state = self.state.borrow();
        if !state.reads_disk {
            return Err(NoDiskAccess);
        }
        Ok(Some(match state.addressing {
            Some(_) => "CKConversationListNewMessageCellIdentifier".into(),
            None => format!("list-{}", state.open),
        }))
    }
    fn on_console(&self) -> bool {
        self.state.borrow().on_console
    }
    fn since_in_front(&self) -> Duration {
        let state = self.state.borrow();
        state.left_front.map_or(Duration::MAX, |at| state.clock - at)
    }
    fn since_input(&self) -> Duration {
        let state = self.state.borrow();
        state.input.map_or(Duration::MAX, |at| state.clock - at)
    }
    fn since_click(&self) -> Duration {
        let state = self.state.borrow();
        state.click.map_or(Duration::MAX, |at| state.clock - at)
    }
    fn pointer(&self) -> (f64, f64) {
        self.state.borrow().pointer
    }
    fn come_forward(&self) {
        let mut state = self.state.borrow_mut();
        state.menu = None;
        if state.comes_forward {
            state.in_front = true;
        }
        state.forward += 1;
    }
    fn step_back(&self) -> bool {
        let mut state = self.state.borrow_mut();
        state.in_front = false;
        state.forward -= 1;
        true
    }
    fn stay_in_front(&self) {
        let mut state = self.state.borrow_mut();
        state.left_front = Some(state.clock);
        state.forward -= 1;
    }
    fn read_allowed(&self, guid: &str, through: Option<i64>) -> bool {
        let state = self.state.borrow();
        state.chats.iter().any(|chat| chat.guid == guid && (!chat.unread || Some(state.newest) <= through))
    }
    fn can_leave_for_notify(&self, guid: &str) -> bool {
        self.is_read(guid) && !self.state.borrow().pending_notify
    }
    fn can_notify(&self, message: &petrel_proto::Message) -> bool {
        self.state.borrow().chats.iter().any(|chat| {
            chat.guid == message.chat && !chat.unread && chat.lines.last().is_some_and(|line| line.guid == message.guid)
        })
    }
    fn notify_button(&self, _: &str) -> Result<NotifyButton, &'static str> {
        self.sleep(Duration::from_millis(200));
        Ok(NotifyButton { pid: 1, window: 2, x: 3.0, y: 4.0 })
    }
    fn click_notify(&self, button: NotifyButton) -> bool {
        assert_eq!((button.pid, button.window, button.x, button.y), (1, 2, 3.0, 4.0));
        let mut state = self.state.borrow_mut();
        if !state.in_front || state.on_console || state.view != state.open {
            return false;
        }
        state.log.push("Notify Anyway".into());
        true
    }
    fn reopen(&self) {
        let mut state = self.state.borrow_mut();
        let at = state.clock + state.link_takes;
        state.later.push((at, Box::new(|state| state.windows = 1)));
    }
    fn open(&self, link: &str) {
        let mut state = self.state.borrow_mut();
        if state.ignores_links {
            return;
        }
        let (at, link) = (state.clock + state.link_takes, link.to_owned());
        state.later.push((at, Box::new(move |state| state.follow(&link))));
    }
    fn press(&self, key: Key) -> bool {
        let mut state = self.state.borrow_mut();
        if state.in_front {
            state.press(key);
        }
        state.in_front
    }
    fn time_of_day(&self, millis: i64) -> String {
        format!("{:02}:{:02}", millis / 3_600_000 % 24, millis / 60_000 % 60)
    }
    fn now(&self) -> Duration {
        self.state.borrow().clock
    }
    fn sleep(&self, time: Duration) {
        let mut state = self.state.borrow_mut();
        state.clock += time;
        let clock = state.clock;
        let (due, later) = std::mem::take(&mut state.later).into_iter().partition(|(at, _)| *at <= clock);
        state.later = later;
        let due: Vec<(Duration, Work)> = due;
        for (_, work) in due {
            work(&mut state);
        }
    }
    fn stop_at(&self, time: Duration) {
        self.state.borrow_mut().stop = time;
    }
}
