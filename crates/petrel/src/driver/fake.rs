//! Messages as it was read on macOS 27.3: the identifiers, the nesting and what each action does are
//! recorded, the conversations are made up.

use std::cell::{RefCell, RefMut};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use super::system::{Element, Key, NoDiskAccess, Read, Rect, System, Unreadable};

#[derive(Clone, Debug)]
pub struct Line {
    pub guid: String,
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
    pub chosen: bool,
    pub asks_tone: bool,
}

type Work = Box<dyn FnOnce(&mut State)>;
type Hook = Option<Work>;

pub struct State {
    pub chats: Vec<Conversation>,
    /// The guid of the open chat.
    pub open: String,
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
    pub left_front: Option<Duration>,
    pub input: Option<Duration>,
    pub pointer: (f64, f64),
    pub windows: usize,
    pub link_takes: Duration,
    /// The chat links open, when it is not the one they are for.
    pub link_opens: Option<String>,
    pub ignores_links: bool,
    pub opens_menus: bool,
    pub takes_text: bool,
    pub sends: bool,
    pub asks_tone: bool,
    /// Whether it says where deleted messages go.
    pub explains: bool,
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
        let open = self.open.clone();
        self.chats.iter_mut().find(|chat| chat.guid == open).unwrap()
    }

    fn line(&self, guid: &str) -> Option<&Line> {
        self.chats.iter().flat_map(|chat| &chat.lines).find(|line| line.guid == guid)
    }

    pub fn show(&mut self, chat: &str) {
        if self.open != chat || self.addressing.is_some() {
            (self.menu, self.thread, self.editing, self.marked) = (None, None, None, None);
            (self.addressing, self.details) = (None, false);
            self.open = chat.into();
        }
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
        if name == "addresses" {
            self.addressing = Some(value.split(',').map(str::to_owned).collect());
            return;
        }
        let message = value.split_once('/').map(|(_, guid)| guid.to_owned());
        let found = self.chats.iter().find(|chat| match &message {
            Some(guid) => chat.lines.iter().any(|line| line.guid == *guid),
            None => chat.guid.ends_with(&format!(";{value}")),
        });
        if let Some(chat) = self.link_opens.clone().or(found.map(|chat| chat.guid.clone())) {
            self.show(&chat);
            self.marked = message;
        }
    }

    fn press(&mut self, key: Key) {
        self.keys.push(key);
        if let Some(picker) = &mut self.picker {
            match key {
                Key::Down => picker.chosen = true,
                Key::Return if picker.chosen && self.asks_tone => picker.asks_tone = true,
                Key::Return if picker.chosen => self.pick(),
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
                let to = self.addressing.take().map_or(self.open.clone(), |addresses| addresses.join("+"));
                let thread = self.thread.as_ref().map(|guid| format!(" under {guid}")).unwrap_or_default();
                self.log.push(format!("send {text} to {to}{thread}"));
            }
            _ => {}
        }
    }

    fn pick(&mut self) {
        let emoji = found(&self.picker.take().unwrap().query).unwrap();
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
                self.sheet = Some(Sheet::Name { text: self.chat().name.clone(), noticed: false });
            }
            (MenuOf::Person(address), "Remove from Group") => {
                self.sheet = Some(Sheet::Ask { button: "Remove", about: address });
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

fn found(query: &str) -> Option<String> {
    emojis::iter().find(|emoji| !query.is_empty() && emoji.name() == query).map(|emoji| emoji.as_str().to_owned())
}

#[derive(Clone, Debug, PartialEq)]
pub enum Id {
    App,
    MenuBar,
    MenuBarItem(&'static str),
    Window(usize),
    List,
    Row(String),
    Title,
    Transcript,
    Dismiss,
    Bubble(String),
    Text(String),
    Editor,
    /// The field of a chat. One that was left can still be written to, and nothing of it gets there.
    Field(String),
    Token(String),
    Menu,
    Item(String),
    Sheet,
    SheetField,
    SheetToken(String),
    SheetButton(&'static str),
    Header,
    Button(&'static str),
    Person(String),
    Popover,
    Search,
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
            Id::App => (0..state.windows).map(Id::Window).chain([Id::MenuBar]).collect(),
            Id::MenuBar if state.english => ["File", "Edit", "View"].map(Id::MenuBarItem).to_vec(),
            Id::MenuBar => ["Archivo", "Edición"].map(Id::MenuBarItem).to_vec(),
            Id::Window(0) => {
                if state.picker.is_some() {
                    return vec![Id::Popover];
                }
                let mut parts = vec![Id::List, Id::Title];
                parts.extend(state.addressing.clone().unwrap_or_default().into_iter().map(Id::Token));
                parts.push(Id::Transcript);
                if state.sheet.is_none() {
                    parts.push(Id::Field(state.open.clone()));
                }
                if state.editing.is_some() {
                    parts.extend([Id::Button("Cancel edit"), Id::Button("Send edit")]);
                }
                if state.details {
                    parts.extend([Id::Header, Id::Button("Add"), Id::Button("Leave this Conversation")]);
                    parts.extend(state.chat().members.clone().into_iter().map(Id::Person));
                }
                parts.extend(state.sheet.is_some().then_some(Id::Sheet));
                parts.extend(state.menu.is_some().then_some(Id::Menu));
                parts
            }
            Id::List => state.chats.iter().map(|chat| Id::Row(chat.guid.clone())).collect(),
            Id::Transcript if state.addressing.is_some() => vec![],
            Id::Transcript => {
                let thread = state.thread.clone();
                let shown = |line: &&Line| thread.as_ref().is_none_or(|guid| *guid == line.guid);
                let bubbles: Vec<Id> =
                    state.chat().lines.iter().filter(shown).map(|line| Id::Bubble(line.guid.clone())).collect();
                thread.iter().map(|_| Id::Dismiss).chain(bubbles).collect()
            }
            Id::Bubble(guid) if state.editing.as_ref().is_some_and(|(edited, _)| edited == guid) => vec![Id::Editor],
            Id::Bubble(guid) => vec![Id::Text(guid.clone())],
            Id::Menu => state.items().into_iter().map(Id::Item).collect(),
            Id::Sheet => match state.sheet.as_ref().unwrap() {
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
                let mut parts = vec![Id::Search];
                parts.extend(found(&picker.query).map(Id::Found));
                if picker.asks_tone {
                    parts.extend(["👋", "👋🏻", "👋🏼", "👋🏽", "👋🏾", "👋🏿"].map(Id::Button));
                }
                parts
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
                Id::Editor | Id::Field(_) | Id::SheetField | Id::Search => "AXTextField",
                Id::Token(_) | Id::SheetToken(_) => "AXPopUpButton",
                Id::Menu => "AXMenu",
                Id::Item(_) => "AXMenuItem",
                Id::Sheet => "AXSheet",
                Id::Popover => "AXPopover",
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
                Id::Bubble(_) => "Sticker",
                Id::Text(_) => "CKBalloonTextView",
                Id::Field(_) => "messageBodyField",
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
            ("AXDescription", Id::Token(address) | Id::SheetToken(address)) => format!("{address}, iMessage"),
            ("AXDescription", Id::Found(emoji)) => emoji.clone(),
            ("AXDescription", Id::Bubble(guid)) => {
                let line = state.line(guid).ok_or(Unreadable)?;
                format!("{}, {}, {}", if line.from_me { "Your iMessage" } else { "Ana" }, line.text, line.time)
            }
            ("AXPlaceholderValue", Id::Field(_)) => "iMessage".into(),
            ("AXValue", Id::Text(guid)) => state.line(guid).ok_or(Unreadable)?.text.clone(),
            ("AXValue", Id::Field(guid)) => {
                state.chats.iter().find(|chat| chat.guid == *guid).ok_or(Unreadable)?.draft.clone()
            }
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
            ("AXSelected", Id::Bubble(guid)) => Some(state.marked.as_ref() == Some(guid)),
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
            ("AXSelectedChildren", Id::List) if state.addressing.is_none() => vec![Id::Row(state.open.clone())],
            ("AXFocusedUIElement", Id::App) => vec![match (&state.picker, &state.sheet) {
                (Some(_), _) => Id::Search,
                (None, Some(_)) => Id::SheetField,
                _ => Id::Field(state.open.clone()),
            }],
            _ => vec![],
        };
        Ok(found.into_iter().map(|id| Self { state: self.state.clone(), id }).collect())
    }

    fn frame(&self) -> Read<Rect> {
        let state = self.read()?;
        let (x, width) = match &self.id {
            Id::Bubble(guid) => (if state.line(guid).ok_or(Unreadable)?.from_me { 1090.0 } else { 310.0 }, 200.0),
            Id::Transcript => (300.0, 1000.0),
            _ => (0.0, 1300.0),
        };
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
                    Id::Bubble(guid) => MenuOf::Message(guid.clone()),
                    Id::Person(address) => MenuOf::Person(address.clone()),
                    _ => MenuOf::Title,
                };
                state.menu = state.opens_menus.then_some(menu);
                if let Some(hook) = state.after_menu.take() {
                    hook(&mut state);
                }
            }
            ("AXCancel", Id::Menu) => state.menu = None,
            ("AXCancel", Id::Dismiss) => state.thread = None,
            ("AXPress", Id::Item(name)) => state.choose(name),
            ("AXPress", Id::Button("Send edit")) => {
                let (guid, text) = state.editing.take().unwrap();
                state.log.push(format!("edit {guid} to {text}"));
            }
            ("AXPress", Id::Button("Cancel edit")) => state.editing = None,
            ("AXPress", Id::Button("Add")) => state.sheet = Some(Sheet::Add { text: String::new(), token: None }),
            ("AXPress", Id::Button("Leave this Conversation")) => {
                state.sheet = Some(Sheet::Ask { button: "Leave", about: state.open.clone() });
            }
            ("AXPress", Id::Button(tone)) if state.picker.is_some() => {
                state.picker = None;
                state.log.push(format!("emoji {tone}"));
            }
            ("AXPress", Id::SheetButton(name)) => {
                let sheet = state.sheet.take();
                match (*name, sheet.unwrap()) {
                    ("Done", Sheet::Name { text, .. }) => state.log.push(format!("name {text}")),
                    ("Add", Sheet::Add { token, .. }) => state.log.push(format!("add {}", token.unwrap())),
                    ("Delete", Sheet::Ask { about, .. }) if state.explains => {
                        state.explains = false;
                        state.sheet = Some(Sheet::Ask { button: "OK", about });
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
                state.sheet = Some(Sheet::Ask { button: "Delete", about: guid.clone() });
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
            Id::Field(guid) if state.open == *guid => {
                if value == " " {
                    state.log.push(format!("typing in {guid}"));
                }
                state.chat().draft = value.into();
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
    pub fn new(chats: Vec<Conversation>) -> Self {
        let state = State {
            open: chats[0].guid.clone(),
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
            left_front: None,
            input: None,
            pointer: (-1.0, -1.0),
            windows: 1,
            link_takes: Duration::from_millis(250),
            link_opens: None,
            ignores_links: false,
            opens_menus: true,
            takes_text: true,
            sends: true,
            asks_tone: false,
            explains: false,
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
    fn pointer(&self) -> (f64, f64) {
        self.state.borrow().pointer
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
        if state.on_console {
            state.press(key);
        }
        state.on_console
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
