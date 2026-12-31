//! Works the window of Messages. Nothing is touched that was not recognised first, and whatever goes
//! wrong before the last button leaves everything as it was.

use std::cell::{Cell, RefCell};
use std::iter::repeat_n;
use std::time::Duration;

use petrel_proto::{Chat, ErrorCode, FeatureState, Message, ReactionKind};

use super::screen::{
    Node, Place, SEVERAL_WINDOWS, Screen, Sought, Strip, Trouble, chat_identifier, chat_in_item, everything, first,
    holds_nothing, named_buttons, normalized, part_index, recipients, refuse, same_chat, same_emoji, scene_windows,
    shows_address,
};
use super::system::{Element, Key, NoDiskAccess, Read, System};
use super::{Action, Driver, Near, Refusal, states};

/// How long an action may take to its last button, and with everything put back. The last read can
/// hang for a second more.
const ACTION: Duration = Duration::from_secs(10);
const WHOLE: Duration = Duration::from_secs(14);
const PATIENCE: Duration = Duration::from_secs(5);
/// How often an action starts while Messages cannot be read and nothing was done.
const TRIES: u32 = 3;
/// How much of that time has to be left to bring Messages to the front and use it there.
const FORWARD: Duration = Duration::from_secs(3);
/// How long an open menu may take to show all of its items.
const MENU: Duration = Duration::from_millis(1500);
const STEP: Duration = Duration::from_millis(100);
/// Messages passes over a press that comes right after the change that allows it.
const SETTLE: Duration = Duration::from_millis(300);
/// How long to wait for a link to select its bubble before it is opened again.
const SELECTS: Duration = Duration::from_millis(1500);
/// Somebody who was in Messages this recently is taken to be there still.
const RECENTLY: Duration = Duration::from_secs(15);
/// How long the conversation in the window may lag behind the chat that is open.
const LAG: Duration = Duration::from_secs(5);
/// Typing ends by itself when nobody says again that it goes on.
const TYPES: Duration = Duration::from_secs(30);
/// How soon is tried again to end it, and how long that wait gets.
const RETRY: Duration = Duration::from_secs(5);
const RETRY_MOST: Duration = Duration::from_secs(60);

const OPEN_CHAT: &str = "CKLastSelectedItemIdentifier";
/// What the preference holds while a new message is being addressed.
const NEW_MESSAGE: &str = "CKConversationListNewMessageCell";
/// What shows others that somebody is typing. Messages does not send a message that is only this.
const TYPING: &str = " ";

const BUSY: &str = "Messages is being used on the Mac";
const NO_FIELD: &str = "the conversation in Messages on the Mac has no field for a message";
const DRAFT: &str = "a message is being written in Messages on the Mac";
const NOT_CERTAIN: &str = "the message could not be told apart with certainty in Messages on the Mac";
const NO_CHAT: &str = "Messages did not open the conversation";
const NO_MENU: &str = "Messages did not open the menu";
const NOT_OFFERED: &str = "Messages does not offer that for the message";
const NOT_IN_FRONT: &str = "Messages did not come to the front on the Mac";
const NOT_THIS_CHAT: &str = "the conversation could not be told apart with certainty in Messages on the Mac";
const NOT_FINISHED: &str = "Messages on the Mac is waiting for somebody to finish something";
const NO_TEXT: &str = "Messages did not take the text";

type Done<T = ()> = Result<T, Trouble>;

/// The names Messages gives its own menu items.
fn tapback(kind: ReactionKind) -> Option<&'static str> {
    Some(match kind {
        ReactionKind::Love => "heart",
        ReactionKind::Like => "thumbs_up",
        ReactionKind::Dislike => "thumbs_down",
        ReactionKind::Laugh => "ha_ha!",
        ReactionKind::Emphasize => "exclamation_mark",
        ReactionKind::Question => "question_mark",
        ReactionKind::Emoji | ReactionKind::Sticker => return None,
    })
}

/// What an action opens on its way, and has to close when it stops halfway.
#[derive(Clone, Copy, PartialEq)]
enum Thing {
    Menu,
    Sheet,
    Editor,
    Picker,
}

/// The chat that shows typing: there is a space in its field.
#[derive(Clone)]
struct Typing {
    chat: Chat,
    /// The chat to come back to.
    from: Option<String>,
    /// When it is taken out, and how long after that it is tried again.
    due: Duration,
    retry: Duration,
}

struct LinkReturn {
    back: String,
    target: String,
    started: Duration,
}

pub struct Messages<S: System> {
    returning: RefCell<Option<LinkReturn>>,
    retry_link: Cell<Duration>,
    mac: S,
    until: Cell<Duration>,
    stop: Cell<Duration>,
    /// Whether the last button was pressed.
    acted: Cell<bool>,
    /// What this action opened, and the element it turned out to be.
    opened: RefCell<Vec<(Thing, Option<S::Element>)>>,
    typing: RefCell<Option<Typing>>,
    near: Near,
    /// What was seen of the conversation around the message that is no text.
    strip: RefCell<Option<Strip<S::Element>>>,
    /// Whether looking for it moved the conversation.
    moved: Cell<bool>,
    /// When this action brought Messages to the front.
    in_front: Cell<Option<Duration>>,
    /// When a chat was opened whose conversation did not get into the window while that was looked at.
    lags_since: Cell<Option<Duration>>,
}

impl<S: System> Driver for Messages<S> {
    fn features(&mut self) -> Vec<FeatureState> {
        let obstacle = self.obstacle();
        if obstacle.is_none()
            && let Some(app) = self.mac.messages()
        {
            self.mac.stop_at(self.mac.now() + PATIENCE);
            if let Err(Trouble::Refused(reason)) = self.ensure_window(&app)
                && reason.message != BUSY
            {
                tracing::warn!(reason = reason.message, "Messages has no usable window");
            }
        }
        states(|_| obstacle.clone())
    }

    fn perform(&mut self, action: &Action) -> Result<(), Refusal> {
        let mut tries = 0;
        let done = loop {
            self.begin();
            let done = self.act(action);
            self.step_back();
            tries += 1;
            // A Mac that is busy answers late. Nothing was done yet, so the action can start over.
            if !matches!(done, Err(Trouble::Unreadable)) || self.acted.get() || tries == TRIES {
                break done;
            }
            tracing::warn!(tries, "Messages could not be read, and the action starts over");
        };
        done.map_err(|trouble| {
            let mut refusal = match trouble {
                Trouble::Refused(refusal) => refusal,
                Trouble::Unreadable => Refusal::new(ErrorCode::Failed, "Messages on the Mac could not be read"),
            };
            refusal.acted = self.acted.get();
            refusal
        })
    }

    fn idle(&mut self) -> Option<Duration> {
        if self.returning.borrow().is_some() {
            self.finish_link();
            if self.returning.borrow().is_some() {
                return Some(Duration::from_millis(250));
            }
        }
        let due = self.typing.borrow().as_ref()?.due;
        if self.mac.now() >= due {
            self.begin();
            self.try_to_end_typing();
        }
        let due = self.typing.borrow().as_ref()?.due;
        Some(due.saturating_sub(self.mac.now()).max(STEP))
    }
}

impl<S: System> Messages<S> {
    pub fn new(mac: S, near: Near) -> Self {
        Self {
            mac,
            returning: RefCell::default(),
            retry_link: Cell::default(),
            until: Cell::default(),
            stop: Cell::default(),
            acted: Cell::default(),
            opened: RefCell::default(),
            typing: RefCell::default(),
            near,
            strip: RefCell::default(),
            moved: Cell::default(),
            in_front: Cell::default(),
            lags_since: Cell::default(),
        }
    }

    fn begin(&self) {
        let start = self.mac.now();
        self.acted.set(false);
        self.opened.borrow_mut().clear();
        self.until.set(start + ACTION);
        self.stop.set(start + WHOLE);
        self.mac.stop_at(start + WHOLE);
    }

    /// Time to put things back, also after an action that used up its own on a slow Mac.
    fn time_to_tidy(&self) {
        let until = self.mac.now() + Duration::from_secs(3);
        self.until.set(self.until.get().max(until));
        self.stop.set(self.stop.get().max(until));
        self.mac.stop_at(self.stop.get());
    }

    /// What stands in the way of everything, without a look at Messages itself.
    fn obstacle(&self) -> Option<String> {
        if !self.mac.allowed() {
            let list = self.mac.permission_list();
            return Some(format!(
                "allow Petrel to control Messages on the Mac, in System Settings, Privacy & Security, {list}"
            ));
        }
        if self.mac.preference(OPEN_CHAT).is_err() {
            return Some(NO_DISK_ACCESS.into());
        }
        if !self.mac.is_running() {
            return Some("Messages is not open on the Mac".into());
        }
        (!self.mac.in_english()).then(|| "Messages on the Mac has to run in English".into())
    }

    fn act(&self, action: &Action) -> Done {
        if let Some(reason) = self.obstacle() {
            return refuse(ErrorCode::Unavailable, &reason);
        }
        match action {
            Action::React { message, part, kind, emoji, on } => match (tapback(*kind), kind, emoji) {
                (Some(item), ..) => self.react(message, *part, item, *on),
                (None, ReactionKind::Emoji, Some(emoji)) => self.react_emoji(message, *part, emoji, *on),
                (None, ReactionKind::Emoji, None) => refuse(ErrorCode::Invalid, "the reaction has no emoji"),
                _ => refuse(ErrorCode::Unavailable, "Petrel cannot put stickers on messages"),
            },
            Action::Reply { message, part, text } => self.reply(message, *part, text),
            Action::Edit { message, part, text } => self.edit(message, *part, text),
            Action::Unsend { message, part } => self.unsend(message, *part),
            Action::Notify { message } => self.notify(message),
            Action::MarkRead { chat, read } => self.mark_read(chat, *read),
            Action::Typing { chat, typing: true } => self.start_typing(chat),
            Action::Typing { chat, typing: false } => self.stop_typing(chat),
            Action::Compose { addresses, text } => self.compose(addresses, text),
            Action::Rename { chat, name } => self.rename(chat, name),
            Action::AddMember { chat, address } => self.add_member(chat, address),
            Action::RemoveMember { chat, address } => self.remove_member(chat, address),
            Action::Leave { chat } => self.leave(chat),
            Action::Delete { chat } => self.delete(chat),
        }
    }

    // What is done to a message

    fn react(&self, message: &Message, part: u32, item: &str, on: bool) -> Done {
        self.at_message(message, part, |sought, bubble| {
            let screen = self.open_menu(message, sought, bubble, item)?;
            let choice = &self.item(&screen, item)?;
            // Choosing the one that is on takes it off.
            if choice.checked()? == on {
                return Ok(());
            }
            self.alone(&message.chat, &screen, "")?;
            self.press_last(choice, "Messages did not take the tapback")
        })
    }

    fn react_emoji(&self, message: &Message, part: u32, emoji: &str, on: bool) -> Done {
        let Some(known) = emojis::get(emoji) else { return refuse(ErrorCode::Invalid, "that is not one emoji") };
        self.at_message(message, part, |sought, bubble| {
            let screen = self.open_menu(message, sought, bubble, "add_emoji_as_tapback")?;
            // The menu has the one that is on, and some that were used before.
            if let Some(choice) = screen.items(emoji)?.first() {
                if choice.checked()? == on {
                    return Ok(());
                }
                self.alone(&message.chat, &screen, "")?;
                return self.press_last(choice, "Messages did not take the reaction");
            }
            if !on {
                return Ok(());
            }
            // The menu closes when Messages comes to the front.
            self.close_menu()?;
            self.come_forward()?;
            let screen = self.open_menu(message, sought, bubble, "add_emoji_as_tapback")?;
            self.alone(&message.chat, &screen, "")?;
            let more = self.item(&screen, "add_emoji_as_tapback")?;
            self.press_opening(Thing::Picker, &more, "Messages did not open its list of emoji")?;
            self.pick_emoji(&message.chat, known)
        })
    }

    /// Pressing an emoji in the list does nothing, so the keyboard has to choose it: down goes to the first one
    /// found, and right to the next. Six are on a row.
    fn pick_emoji(&self, chat: &str, emoji: &emojis::Emoji) -> Done {
        let search = self.wait("Messages did not open its list of emoji", emoji_search)?;
        let base = emoji.with_skin_tone(emojis::SkinTone::Default).unwrap_or(emoji);
        self.nobody(chat, &self.screen()?)?;
        if !search.write(base.name()) {
            return refuse(ErrorCode::Failed, "Messages did not search its list of emoji");
        }
        let mut before = vec![];
        // It shows people in the skin tone they were last used in.
        let (rows, down, right) = self.wait("Messages does not find that emoji", |screen| {
            if emoji_search(screen)?.is_none_or(|field| field != search) || !screen.has_keyboard(&search)? {
                return Ok(None);
            }
            let rows = found_emoji(screen)?;
            if std::mem::replace(&mut before, rows.clone()) != rows {
                return Ok(None);
            }
            let place = rows
                .iter()
                .enumerate()
                .find_map(|(down, row)| Some((down, row.iter().position(|found| same_emoji(found, emoji.as_str()))?)));
            Ok(place.map(|(down, right)| (rows, down, right)))
        })?;
        self.key(Key::Down)?;
        self.mac.sleep(SETTLE);
        let screen = self.screen()?;
        self.nobody(chat, &screen)?;
        if found_emoji(&screen)? != rows {
            return refuse(ErrorCode::Failed, "Messages does not find that emoji");
        }
        for key in repeat_n(Key::Down, down).chain(repeat_n(Key::Right, right)) {
            self.key(key)?;
        }
        self.last_key()?;
        let mut toned = false;
        self.wait("Messages did not take the reaction", |screen| {
            // The first time, it asks for the skin tone, and then tells how to change it.
            let mut tones = Vec::new();
            for node in screen.nodes.iter().filter(|node| node.role == "AXButton") {
                if same_emoji(&node.element.title()?, emoji.as_str()) {
                    tones.push(&node.element);
                }
            }
            if let ([tone], false) = (tones.as_slice(), toned) {
                toned = tone.perform("AXPress");
            } else if let Some(popover) = screen.popover()
                && let [ok] = named_buttons(&everything(&popover)?, "OK")?.as_slice()
            {
                ok.perform("AXPress");
            }
            Ok((!screen.is_occupied()?).then_some(()))
        })
    }

    fn reply(&self, message: &Message, part: u32, text: &str) -> Done {
        if normalized(text).is_empty() {
            return refuse(ErrorCode::Invalid, "the reply is empty");
        }
        const NOT_OPENED: &str = "Messages did not open the reply";
        self.at_message(message, part, |sought, bubble| {
            let chat = &message.chat;
            let menu = self.open_menu(message, sought, bubble, "reply…")?;
            self.alone(chat, &menu, "")?;
            self.press(&self.item(&menu, "reply…")?, NOT_OPENED)?;
            // The button that leaves the thread in which the message was.
            let thread = RefCell::new(None);
            let in_thread = |screen: &Screen<S::Element>| -> Done<bool> {
                let Some(transcript) = screen.transcript() else { return Ok(false) };
                let leave = transcript.leave_thread()?;
                if !self.is_open(chat)? || leave.is_none() {
                    return Ok(false);
                }
                if *thread.borrow() == leave {
                    return Ok(true);
                }
                if sought.find(&transcript)?.is_some() {
                    thread.replace(leave);
                    return Ok(true);
                }
                // It opens at the end, and the message is at the top.
                if let Some(first) = transcript.bubbles()?.first() {
                    self.nobody(chat, screen)?;
                    first.element.perform("AXScrollToVisible");
                }
                Ok(false)
            };
            let field = self.wait(NOT_OPENED, |screen| Ok(if in_thread(screen)? { screen.field() } else { None }))?;
            self.send(chat, &field, text, in_thread)
        })
    }

    /// Writes a text in the field of a chat and sends it. What was not sent does not stay there.
    fn send(
        &self,
        chat: &str,
        field: &S::Element,
        text: &str,
        is_right: impl Fn(&Screen<S::Element>) -> Done<bool>,
    ) -> Done {
        let text = &line_breaks(text);
        self.alone(chat, &self.screen()?, "")?;
        self.come_forward()?;
        self.alone(chat, &self.screen()?, "")?;
        // Messages can make something else of it.
        let mut held = String::new();
        let mut was_written = false;
        let sent = (|| {
            let taken = field.write(text);
            let value = field.value();
            was_written = value.as_ref().map_or(taken, |value| !value.is_empty());
            held = value.unwrap_or_default();
            if !taken {
                return refuse(ErrorCode::Failed, NO_TEXT);
            }
            let written = |screen: &Screen<S::Element>| -> Done<bool> {
                let Some(field) = screen.field() else { return Ok(false) };
                Ok(field.value()? == *text && screen.has_keyboard(&field)? && is_right(screen)?)
            };
            self.wait(NO_TEXT, |screen| Ok(written(screen)?.then_some(())))?;
            self.mac.sleep(SETTLE);
            let screen = self.screen()?;
            if !written(&screen)? {
                return refuse(ErrorCode::Failed, NO_TEXT);
            }
            self.alone(chat, &screen, text)?;
            self.last_key()?;
            self.wait("Messages did not send the text", |screen| {
                let Some(field) = screen.field() else { return Ok(None) };
                Ok(field.value()?.is_empty().then_some(()))
            })
        })();
        let Err(trouble) = sent else { return Ok(()) };
        self.until.set(self.until.get() + Duration::from_secs(2));
        if self.take_back(chat, &[text.as_str(), &held], was_written) {
            return Err(trouble);
        }
        if self.acted.get() {
            return refuse(
                ErrorCode::Failed,
                "it is not certain whether the text was sent, look at the chat on the Mac",
            );
        }
        refuse(ErrorCode::Busy, "the text was not sent and is still in the message field on the Mac")
    }

    /// Takes the text out of the field, and says whether it is certain to be gone. Messages keeps what
    /// is in the field as the draft of its chat, and a field of a chat that is no longer open takes a
    /// new value without passing it on. So only the open field counts, in the right chat.
    fn take_back(&self, chat: &str, texts: &[&str], was_written: bool) -> bool {
        let cleared_here = Cell::new(false);
        let is_empty = || -> Done<bool> {
            let Some(field) = self.screen()?.field() else { return Ok(false) };
            let value = field.value()?;
            if !value.is_empty() && texts.contains(&value.as_str()) {
                cleared_here.set(true);
                field.write("");
            }
            self.mac.sleep(STEP);
            Ok(field.value()?.is_empty())
        };
        let mut asked = false;
        while self.mac.now() < self.until.get() {
            self.give_way();
            let cleared = is_empty().unwrap_or(false);
            if cleared && self.is_open(chat).unwrap_or(false) && is_empty().unwrap_or(false) {
                self.acted.set(self.acted.get() || was_written && !cleared_here.get());
                return self.is_open(chat).unwrap_or(false);
            }
            let away = !chat.starts_with(NEW_MESSAGE) && matches!(self.is_open(chat), Ok(false));
            if away && !asked && self.screen().is_ok_and(|screen| matches!(self.somebody_is_here(&screen), Ok(false))) {
                self.mac.open(&chat_link(chat));
                asked = true;
            }
            self.mac.sleep(STEP);
        }
        self.acted.set(self.acted.get() || was_written && !cleared_here.get());
        false
    }

    fn edit(&self, message: &Message, part: u32, text: &str) -> Done {
        if normalized(text).is_empty() {
            return refuse(ErrorCode::Invalid, "the new text is empty");
        }
        self.own(message)?;
        let text = &line_breaks(text);
        const NOT_OPENED: &str = "Messages did not open the message for editing";
        self.at_message(message, part, |sought, bubble| {
            let Some(old) = sought.text() else { return refuse(ErrorCode::Invalid, "only text can be edited") };
            let menu = self.open_menu(message, sought, bubble, "edit")?;
            self.alone(&message.chat, &menu, "")?;
            self.press_opening(Thing::Editor, &self.item(&menu, "edit")?, NOT_OPENED)?;
            let field = self.wait(NOT_OPENED, |screen| {
                let Some((field, _)) = editor(screen)? else { return Ok(None) };
                Ok((normalized(&field.value()?) == old).then_some(field))
            })?;
            self.alone(&message.chat, &self.screen()?, "")?;
            if !field.write(text) {
                return refuse(ErrorCode::Failed, NO_TEXT);
            }
            self.mac.sleep(SETTLE);
            let send = self.wait(NO_TEXT, |screen| {
                let Some((field, send)) = editor(screen)? else { return Ok(None) };
                Ok((field.value()? == *text && send.enabled()?).then_some(send))
            })?;
            self.alone(&message.chat, &self.screen()?, "")?;
            self.press_last(&send, "Messages did not take the edit")?;
            self.wait("Messages did not send the edit", |screen| Ok(editor(screen)?.is_none().then_some(())))
        })
    }

    fn unsend(&self, message: &Message, part: u32) -> Done {
        self.own(message)?;
        self.at_message(message, part, |sought, bubble| {
            let menu = self.open_menu(message, sought, bubble, "undo_send")?;
            self.alone(&message.chat, &menu, "")?;
            self.press_last(&self.item(&menu, "undo_send")?, "Messages did not unsend the message")
        })
    }

    fn own(&self, message: &Message) -> Done {
        if message.from_me { Ok(()) } else { refuse(ErrorCode::Invalid, "only your own messages can be changed") }
    }

    fn notify_by_link(&self, message: &Message) -> Done {
        let idle = || !self.mac.on_console() && self.mac.since_input() >= RECENTLY;
        if !idle() || self.returning.borrow().is_some() || self.typing.borrow().is_some() {
            return refuse(ErrorCode::Busy, BUSY);
        }
        let Some(item) = self.open_item()? else { return refuse(ErrorCode::Busy, NO_CHAT) };
        let Some(back) = chat_in_item(&item) else { return refuse(ErrorCode::Busy, DRAFT) };
        let restore = !same_chat(back, &message.chat);
        if (restore && !self.mac.can_leave_for_notify(back))
            || !self.mac.can_notify(message)
            || !idle()
            || !self.is_open(back)?
        {
            return refuse(ErrorCode::Busy, "Only the latest quietly delivered message can notify someone");
        }
        if restore {
            self.returning.replace(Some(LinkReturn {
                back: back.to_owned(),
                target: message.chat.clone(),
                started: self.mac.now(),
            }));
        }
        self.in_front.set(Some(self.mac.now()));
        self.mac.come_forward();
        let result = (|| {
            if !idle() || !self.is_open(back)? || !self.mac.can_notify(message) {
                return refuse(ErrorCode::Busy, BUSY);
            }
            self.mac.open(&chat_link(&message.chat));
            let until = self.mac.now() + PATIENCE;
            while idle() && self.mac.now() < until && !self.is_open(&message.chat)? {
                self.mac.sleep(STEP);
            }
            self.mac.sleep(SETTLE);
            let safe = || -> Done<bool> {
                Ok(self.mac.now() < self.until.get()
                    && self.mac.can_notify(message)
                    && self.is_open(&message.chat)?
                    && idle())
            };
            if !safe()? {
                return refuse(ErrorCode::Busy, BUSY);
            }
            let button =
                self.mac.notify_button(&message.text()).map_err(|why| Refusal::new(ErrorCode::Unavailable, why))?;
            if !safe()? || !self.mac.click_notify(button) {
                return refuse(ErrorCode::Busy, BUSY);
            }
            self.acted.set(true);
            self.mac.sleep(SETTLE);
            Ok(())
        })();
        self.finish_link();
        result
    }

    fn notify(&self, message: &Message) -> Done {
        self.own(message)?;
        if !self.mac.on_console()
            && let Some(app) = self.mac.messages()
            && matches!(scene_windows(&app), Err(Trouble::Refused(_)))
        {
            return self.notify_by_link(message);
        }
        let part = message.parts.iter().map(part_index).max().unwrap_or(0);
        self.at_message(message, part, |sought, _| {
            let button = self.wait("Messages does not offer to notify them anyway", |screen| {
                let Some(transcript) = screen.transcript() else { return Ok(None) };
                // The button is for the last message.
                let nodes = everything(&transcript.element)?;
                let last = nodes.iter().rfind(|node| node.identifier == "Sticker").map(|node| &node.element);
                let found = sought.find(&transcript)?;
                let mut buttons = named_buttons(&nodes, "Notify Anyway")?;
                Ok(if found.is_some() && found.as_ref() == last && buttons.len() == 1 { buttons.pop() } else { None })
            })?;
            self.alone(&message.chat, &self.screen()?, "")?;
            self.press_last(&button, "Messages did not notify them")
        })
    }

    // What is done to a chat

    fn finish_link(&self) {
        let Some(trip) = self.returning.take() else { return };
        let elapsed = self.mac.now().saturating_sub(trip.started);
        if elapsed > RECENTLY || self.mac.on_console() || self.mac.since_input() < elapsed {
            return;
        }
        if self.is_open(&trip.back).unwrap_or(false) {
            self.returning.replace(Some(trip));
        } else if self.mac.is_read(&trip.back) && self.is_open(&trip.target).unwrap_or(false) {
            self.mac.open(&chat_link(&trip.back));
            let until = self.mac.now() + Duration::from_secs(2);
            while self.mac.now() < until && !self.is_open(&trip.back).unwrap_or(false) {
                self.mac.sleep(STEP);
            }
        }
    }

    fn read_command(&self) -> Read<Option<S::Element>> {
        let Some(app) = self.mac.messages() else { return Ok(None) };
        for bar in app.children()? {
            if bar.role()? != "AXMenuBar" {
                continue;
            }
            for menu in bar.children()? {
                if menu.title()? != "Conversation" {
                    continue;
                }
                for node in everything(&menu)? {
                    if node.role == "AXMenuItem"
                        && node.identifier == "mark_as_read"
                        && node.element.title()? == "Mark as Read"
                        && node.element.enabled()?
                    {
                        return Ok(Some(node.element));
                    }
                }
            }
        }
        Ok(None)
    }

    fn read_by_link(&self, chat: &Chat) -> Done {
        if self.mac.now() < self.retry_link.get() || self.returning.borrow().is_some() {
            return refuse(ErrorCode::Busy, BUSY);
        }
        let Some(item) = self.open_item()? else { return refuse(ErrorCode::Busy, NO_CHAT) };
        let Some(back) = chat_in_item(&item) else { return refuse(ErrorCode::Busy, DRAFT) };
        let restore = !same_chat(back, &chat.guid);
        let idle = || !self.mac.on_console() && self.mac.since_input() >= RECENTLY;
        if !idle() || self.typing.borrow().is_some() || (restore && !self.mac.is_read(back)) {
            return refuse(ErrorCode::Busy, BUSY);
        }

        // Opening the conversation can mark it read without a row action. Selection alone proves nothing.
        let through = chat.last_message.as_ref().map(|message| message.date);
        if !self.mac.read_allowed(&chat.guid, through) || !idle() || !self.is_open(back)? {
            return refuse(ErrorCode::Busy, BUSY);
        }
        if restore {
            self.returning.replace(Some(LinkReturn {
                back: back.to_owned(),
                target: chat.guid.clone(),
                started: self.mac.now(),
            }));
        }
        self.mac.open(&chat_link(&chat.guid));
        let until = self.mac.now() + PATIENCE;
        let mut confirmed = false;
        let mut pressed = false;
        while idle() && self.mac.now() < until {
            self.mac.sleep(Duration::from_millis(100));
            if !self.is_open(&chat.guid)? {
                continue;
            }
            if self.mac.is_read(&chat.guid) {
                confirmed = true;
                break;
            }
            // The menu bar still works when Accessibility hides the conversation list.
            if !pressed
                && let Ok(Some(command)) = self.read_command()
                && self.mac.read_allowed(&chat.guid, through)
                && idle()
                && self.is_open(&chat.guid)?
                && command.identifier().is_ok_and(|id| id == "mark_as_read")
            {
                pressed = true;
                command.perform("AXPress");
            }
        }
        self.finish_link();
        if confirmed {
            return Ok(());
        }
        self.retry_link.set(self.mac.now() + Duration::from_secs(60));
        refuse(ErrorCode::Busy, "Messages has not marked the conversation read yet")
    }

    fn mark_read(&self, chat: &Chat, read: bool) -> Done {
        if read
            && !self.mac.on_console()
            && let Some(app) = self.mac.messages()
            && matches!(scene_windows(&app), Err(Trouble::Refused(_)))
        {
            return self.read_by_link(chat);
        }
        let (wanted, other) =
            if read { ("Mark as Read", "Mark as Unread") } else { ("Mark as Unread", "Mark as Read") };
        self.at_row(chat, |row| {
            if row.own_action(wanted)?.is_none() && row.own_action(other)?.is_none() {
                // A row that is not on screen offers nothing.
                row.perform("AXScrollToVisible");
            }
            let choice = self.wait("Messages does not offer that for the conversation", |screen| {
                let Some(row) = screen.row()? else { return Ok(None) };
                let action = row.own_action(wanted)?;
                Ok((action.is_some() || row.own_action(other)?.is_some()).then_some((row, action)))
            })?;
            let (row, Some(action)) = choice else { return Ok(()) };
            self.alone(&chat.guid, &self.screen()?, "")?;
            self.acted.set(true);
            if row.perform(&action) { Ok(()) } else { refuse(ErrorCode::Failed, "Messages did not mark it") }
        })
    }

    fn start_typing(&self, chat: &Chat) -> Done {
        let known = self.typing.borrow().clone();
        if let Some(typing) = known {
            let screen = self.settled(|| self.screen())?;
            let shown = screen.field().map(|field| field.value()).transpose()?.is_some_and(|text| text == TYPING);
            if shown && same_chat(&typing.chat.guid, &chat.guid) && self.is_open(&chat.guid)? {
                self.nobody(&chat.guid, &screen)?;
                self.end_typing_in(TYPES);
                return Ok(());
            }
            self.end_typing()?;
        }
        let from = self.arrive()?;
        let there = self.go_to_view(chat, &from).and_then(|()| {
            let screen = self.screen()?;
            self.alone(&chat.guid, &screen, "")?;
            self.certain(chat, &screen)?;
            screen.field().ok_or(Trouble::Unreadable)
        });
        let field = match there {
            Ok(field) => field,
            Err(trouble) => {
                self.go_back(&from);
                return Err(trouble);
            }
        };
        self.typing.replace(Some(Typing { chat: chat.clone(), from, due: Duration::ZERO, retry: RETRY }));
        self.acted.set(true);
        if field.write(TYPING) {
            self.end_typing_in(TYPES);
            return Ok(());
        }
        // It can still get there.
        self.end_typing_in(RETRY);
        refuse(ErrorCode::Failed, NO_TEXT)
    }

    fn stop_typing(&self, chat: &Chat) -> Done {
        if self.typing.borrow().as_ref().is_some_and(|typing| same_chat(&typing.chat.guid, &chat.guid)) {
            // What does not work now is done later, so for whoever asked it is over.
            self.try_to_end_typing();
        }
        Ok(())
    }

    fn end_typing_in(&self, time: Duration) {
        if let Some(typing) = &mut *self.typing.borrow_mut() {
            (typing.due, typing.retry) = (self.mac.now() + time, RETRY);
        }
    }

    fn try_to_end_typing(&self) {
        let ended = if self.obstacle().is_some() { refuse(ErrorCode::Unavailable, NO_CHAT) } else { self.end_typing() };
        if ended.is_err()
            && let Some(typing) = &mut *self.typing.borrow_mut()
        {
            typing.due = self.mac.now() + typing.retry;
            typing.retry = (typing.retry * 2).min(RETRY_MOST);
        }
    }

    /// Takes the space out of the chat that shows typing, wherever Messages is now, and goes back.
    fn end_typing(&self) -> Done {
        let Some(typing) = self.typing.borrow().clone() else { return Ok(()) };
        let guid = &typing.chat.guid;
        let (at, back) = if self.is_open(guid)? {
            let screen = self.settled(|| self.screen())?;
            if screen.is_occupied()? {
                return refuse(ErrorCode::Busy, NOT_FINISHED);
            }
            self.nobody(guid, &screen)?;
            (Some(guid.clone()), typing.from.clone())
        } else {
            let at = self.arrive()?;
            (at.clone(), at)
        };
        let ended = self.go_to_typing(&typing.chat, &at).and_then(|()| {
            let screen = self.screen()?;
            self.nobody(guid, &screen)?;
            let field = screen.field().ok_or(Trouble::Unreadable)?;
            // Whoever wrote something else ended it.
            if field.value()? == TYPING {
                field.write("");
                self.mac.sleep(STEP);
                if field.value()? == TYPING {
                    return refuse(ErrorCode::Failed, NO_TEXT);
                }
            }
            Ok(())
        });
        if ended.is_ok() {
            self.typing.take();
        }
        if ended.is_ok() || !same_chat(guid, at.as_deref().unwrap_or_default()) {
            self.go_back(&back);
        }
        ended
    }

    fn compose(&self, addresses: &[String], text: &str) -> Done {
        if addresses.is_empty() || addresses.iter().any(|address| address.contains(',')) || normalized(text).is_empty()
        {
            return refuse(ErrorCode::Invalid, "a new conversation needs addresses and a text");
        }
        let back = self.arrive()?;
        self.mac.open(&link(&[("addresses", &addresses.join(","))]));
        let sent = (|| {
            let mut before = None;
            let (chat, field) = self.wait("Messages did not address the new message", |screen| {
                let (Some(item), Some(field)) = (self.open_item()?, screen.field()) else { return Ok(None) };
                if let (Some(guid), [address]) = (chat_in_item(&item), addresses)
                    && guid.contains(";-;")
                    && chat_identifier(guid).eq_ignore_ascii_case(address)
                {
                    // The window does not say whose field it shows, and may still show another's.
                    return refuse(ErrorCode::Ambiguous, "there is a conversation with that address already");
                }
                let is_another = |open: &str| !back.as_ref().is_some_and(|back| same_chat(open, back));
                if addresses.len() > 1
                    && chat_in_item(&item).is_some_and(|open| open.contains(";+;") && is_another(open))
                {
                    return refuse(ErrorCode::Ambiguous, "there is a group with these addresses already");
                }
                if !item.starts_with(NEW_MESSAGE) || !addressed(&screen.recipients()?, addresses) {
                    return Ok(None);
                }
                let chat = item;
                let now = Some((chat, field));
                Ok(if std::mem::replace(&mut before, now.clone()) == now { now } else { None })
            })?;
            // Until Messages knows better, it takes a new address for one that only gets texts.
            let patience = self.mac.now() + Duration::from_secs(3);
            while field.text("AXPlaceholderValue")? != "iMessage" && self.mac.now() < patience {
                self.mac.sleep(STEP);
            }
            self.send(&chat, &field, text, |screen| {
                Ok(self.is_open(&chat)? && addressed(&screen.recipients()?, addresses))
            })
        })();
        self.go_back(&back);
        sent
    }

    fn rename(&self, chat: &Chat, name: &str) -> Done {
        self.group(chat)?;
        const NOT_OPENED: &str = "Messages did not open the name of the group";
        self.at_view(chat, || {
            let screen = self.screen()?;
            let Some(title) = screen.with_identifier("ConversationTitle") else {
                return refuse(ErrorCode::Failed, NOT_OPENED);
            };
            self.alone(&chat.guid, &screen, "")?;
            self.come_forward()?;
            self.alone(&chat.guid, &screen, "")?;
            self.certain(chat, &screen)?;
            self.press_menu(&title)?;
            let menu = self.wait_menu("edit_name_&_photo", NOT_OPENED, |_| Ok(true))?;
            self.alone(&chat.guid, &menu, "")?;
            self.certain(chat, &menu)?;
            self.press_opening(Thing::Sheet, &self.item(&menu, "edit_name_&_photo")?, NOT_OPENED)?;
            let parts = |screen: &Screen<S::Element>| -> Done<Option<(S::Element, S::Element)>> {
                let Some(sheet) = screen.sheet() else { return Ok(None) };
                let nodes = everything(&sheet)?;
                let mut done = named_buttons(&nodes, "Done")?;
                let mut fields = nodes.into_iter().filter(|node| node.role == "AXTextField");
                Ok(match (fields.next(), fields.next(), done.pop()) {
                    (Some(field), None, Some(done)) => Some((field.element, done)),
                    _ => None,
                })
            };
            let (field, _) = self.wait(NOT_OPENED, parts)?;
            if field.value()? == name {
                return Ok(());
            }
            self.nobody(&chat.guid, &self.screen()?)?;
            if !field.write(name) {
                return refuse(ErrorCode::Failed, "Messages did not take the name");
            }
            self.wait("Messages did not take the name", |screen| {
                Ok((field.value()? == name && screen.has_keyboard(&field)?).then_some(()))
            })?;
            // Only a key makes the sheet notice that its name changed.
            self.key(Key::Space)?;
            self.key(Key::Delete)?;
            self.mac.sleep(SETTLE);
            let done = self.wait("Messages did not take the name", |screen| {
                let Some((field, done)) = parts(screen)? else { return Ok(None) };
                Ok((field.value()? == name && done.enabled()?).then_some(done))
            })?;
            self.still(chat, &self.screen()?)?;
            self.press_last(&done, "Messages did not rename the group")?;
            self.sheet_closes("Messages did not rename the group")
        })
    }

    fn add_member(&self, chat: &Chat, address: &str) -> Done {
        self.group(chat)?;
        const NOT_OFFERED: &str = "Messages does not offer to add somebody to the group";
        const NOT_TAKEN: &str = "Messages did not take the address";
        self.with_details(chat, || {
            let screen = self.screen()?;
            let buttons = screen.buttons("Add")?;
            let [add] = buttons.as_slice() else { return refuse(ErrorCode::Failed, NOT_OFFERED) };
            if !add.enabled()? {
                return refuse(ErrorCode::Failed, NOT_OFFERED);
            }
            self.alone(&chat.guid, &screen, "")?;
            self.come_forward()?;
            self.alone(&chat.guid, &screen, "")?;
            self.certain(chat, &screen)?;
            self.press_opening(Thing::Sheet, add, NOT_OFFERED)?;
            let field = self.wait(NOT_OFFERED, |screen| {
                let Some(sheet) = screen.sheet() else { return Ok(None) };
                Ok(everything(&sheet)?.into_iter().find(|node| node.identifier == "To:").map(|node| node.element))
            })?;
            self.nobody(&chat.guid, &self.screen()?)?;
            if !field.write(address) {
                return refuse(ErrorCode::Failed, NOT_TAKEN);
            }
            self.wait(NOT_TAKEN, |screen| {
                Ok((field.value()? == address && screen.has_keyboard(&field)?).then_some(()))
            })?;
            self.mac.sleep(SETTLE);
            self.nobody(&chat.guid, &self.screen()?)?;
            self.key(Key::Return)?;
            let add = self.wait(NOT_TAKEN, |screen| {
                let Some(sheet) = screen.sheet() else { return Ok(None) };
                let nodes = everything(&sheet)?;
                if !addressed(&recipients(&nodes)?, &[address.to_owned()]) {
                    return Ok(None);
                }
                let mut add = named_buttons(&nodes, "Add")?;
                Ok(if add.len() == 1 && add[0].enabled()? { add.pop() } else { None })
            })?;
            // As with a new message, that can come before Messages knows better.
            let patience = self.mac.now() + Duration::from_secs(3);
            self.wait(NOT_TAKEN, |screen| {
                let Some(sheet) = screen.sheet() else { return Ok(None) };
                let shown = recipients(&everything(&sheet)?)?;
                if !shown.iter().any(|shown| shown.ends_with("Not registered")) {
                    return Ok(Some(()));
                }
                if self.mac.now() > patience {
                    return refuse(ErrorCode::Invalid, "that address is not on iMessage");
                }
                Ok(None)
            })?;
            self.still(chat, &self.screen()?)?;
            self.press_last(&add, "Messages did not add them")?;
            self.sheet_closes("Messages did not add them")
        })
    }

    fn remove_member(&self, chat: &Chat, address: &str) -> Done {
        self.group(chat)?;
        self.with_details(chat, || {
            let people = self.screen()?.nodes.into_iter();
            for person in people.filter(|node| node.identifier.starts_with("AvatarView-GroupParticipant")) {
                let screen = self.screen()?;
                self.alone(&chat.guid, &screen, "")?;
                self.certain(chat, &screen)?;
                self.press_menu(&person.element)?;
                let shown = self.wait(NO_MENU, |screen| {
                    let Some(menu) = screen.menu() else { return Ok(None) };
                    let nodes = everything(&menu)?;
                    let titles = nodes.iter().map(|node| node.element.title()).collect::<Read<Vec<_>>>()?;
                    // Its address is the one item without a name.
                    let items = nodes.iter().zip(titles);
                    let address = items.filter(|(node, title)| node.identifier.is_empty() && !title.is_empty());
                    Ok(address.map(|(_, title)| title).next())
                })?;
                if shows_address(&shown, address) {
                    let screen = self.screen()?;
                    let remove = screen.items("Remove from Group")?;
                    let [remove] = remove.as_slice() else {
                        return refuse(
                            ErrorCode::Failed,
                            "Messages does not let anybody be removed from a group this small",
                        );
                    };
                    self.alone(&chat.guid, &screen, "")?;
                    self.certain(chat, &screen)?;
                    self.press_asking(remove, "Messages did not remove them")?;
                    self.confirm(chat, "Remove", "Messages did not remove them")?;
                    return self.sheet_closes("Messages did not remove them");
                }
                self.close_menu()?;
            }
            refuse(ErrorCode::NotFound, "Messages does not show that address in the group")
        })
    }

    fn leave(&self, chat: &Chat) -> Done {
        self.group(chat)?;
        self.with_details(chat, || {
            let screen = self.screen()?;
            let buttons = screen.buttons("Leave this Conversation")?;
            let button = match buttons.as_slice() {
                [button] if button.enabled()? => button,
                _ => {
                    return refuse(
                        ErrorCode::Failed,
                        "Messages only lets you leave a group of iMessage with at least three others",
                    );
                }
            };
            self.certain(chat, &screen)?;
            self.alone(&chat.guid, &screen, "")?;
            self.press_asking(button, "Messages did not leave the group")?;
            self.confirm(chat, "Leave", "Messages did not leave the group")?;
            self.sheet_closes("Messages did not leave the group")
        })
    }

    fn delete(&self, chat: &Chat) -> Done {
        const NOT_DELETED: &str = "Messages did not delete the conversation";
        let from = self.arrive()?;
        let before = self.row_before(chat, &from)?;
        let deleted = self.go_to_view(chat, &from).and_then(|()| {
            let row = self.row_of(chat, &before)?;
            let screen = self.screen()?;
            if row.own_action("Delete…")?.is_none() {
                row.perform("AXScrollToVisible");
                self.mac.sleep(SETTLE);
            }
            let Some(action) = row.own_action("Delete…")? else { return refuse(ErrorCode::Failed, NOT_DELETED) };
            if screen.row()?.as_ref() != Some(&row) {
                return refuse(ErrorCode::Ambiguous, NO_CHAT);
            }
            self.alone(&chat.guid, &screen, "")?;
            self.certain(chat, &screen)?;
            self.opening(Thing::Sheet, &screen)?;
            self.acted.set(true);
            if !row.perform(&action) {
                return refuse(ErrorCode::Failed, NOT_DELETED);
            }
            self.confirm(chat, "Delete", NOT_DELETED)?;
            self.wait(NOT_DELETED, |screen| {
                // The first time, it tells where the messages went, and deletes nothing until that is read.
                if let Some(sheet) = screen.sheet()
                    && let [ok] = named_buttons(&everything(&sheet)?, "OK")?.as_slice()
                {
                    ok.perform("AXPress");
                }
                Ok((screen.sheet().is_none() && !self.is_open(&chat.guid)?).then_some(()))
            })
        });
        // A link to a chat that is gone starts a new one.
        self.go_back(&from.filter(|from| !same_chat(from, &chat.guid)));
        deleted
    }

    fn group(&self, chat: &Chat) -> Done {
        if chat.is_group { Ok(()) } else { refuse(ErrorCode::Invalid, "that conversation is not a group") }
    }

    /// The proof that the conversation in the window is this chat's: it shows the chat's last message,
    /// or its name. The window follows some time after the preferences and the list.
    fn certain(&self, chat: &Chat, screen: &Screen<S::Element>) -> Done {
        let shown = match self.last_message(chat) {
            Some(sought) => match screen.transcript() {
                Some(transcript) => sought.find(&transcript)?.is_some(),
                None => false,
            },
            None => {
                let title = screen.with_identifier("ConversationTitle").map(|title| title.label()).transpose()?;
                let title = title.unwrap_or_default();
                chat.name.as_ref().is_some_and(|name| !name.is_empty() && title.trim_matches('\u{200e}') == name)
            }
        };
        if shown { Ok(()) } else { refuse(ErrorCode::Ambiguous, NOT_THIS_CHAT) }
    }

    /// What the bubble of the last message of a chat shows.
    fn last_message(&self, chat: &Chat) -> Option<Sought> {
        let message = chat.last_message.as_ref()?;
        let part = message.parts.iter().map(part_index).max()?;
        self.sought(message, part, None).ok()
    }

    fn sought(&self, message: &Message, part: u32, keep: Option<&Sought>) -> Done<Sought> {
        Sought::new(&self.mac, message, part, &(self.near)(message).unwrap_or_default(), keep)
    }

    /// The last look before the button of a sheet this action opened. A sheet that hides the
    /// conversation stays with the one it was opened from.
    fn still(&self, chat: &Chat, screen: &Screen<S::Element>) -> Done {
        self.nobody(&chat.guid, screen)?;
        if screen.transcript().is_some() {
            return self.certain(chat, screen);
        }
        let sheet = screen.sheet();
        if sheet.is_some() && self.opened.borrow().contains(&(Thing::Sheet, sheet)) {
            return Ok(());
        }
        refuse(ErrorCode::Ambiguous, NOT_THIS_CHAT)
    }

    /// Presses the button of the question Messages asks before it does something for good.
    fn confirm(&self, chat: &Chat, name: &str, why: &str) -> Done {
        let button = self.wait(why, |screen| {
            let Some(sheet) = screen.sheet() else { return Ok(None) };
            let mut buttons = named_buttons(&everything(&sheet)?, name)?;
            Ok(if buttons.len() == 1 { buttons.pop() } else { None })
        })?;
        // It asks, so nothing was done yet.
        self.acted.set(false);
        self.still(chat, &self.screen()?)?;
        self.press_last(&button, why)
    }

    fn sheet_closes(&self, why: &str) -> Done {
        self.wait(why, |screen| Ok(screen.sheet().is_none().then_some(())))
    }

    /// Does `work` with the details of a group open, and closes them unless they were.
    fn with_details(&self, chat: &Chat, work: impl FnOnce() -> Done) -> Done {
        const DETAILS: &str = "DetailsHeaderTitle";
        const NOT_OPENED: &str = "Messages did not open the details of the group";
        let toggle = |screen: &Screen<S::Element>| -> Done {
            let title = screen.with_identifier("ConversationTitle");
            let action = title.as_ref().map(|title| title.own_action("Conversation Details")).transpose()?.flatten();
            match (title, action) {
                (Some(title), Some(action)) if title.perform(&action) => Ok(()),
                _ => refuse(ErrorCode::Failed, NOT_OPENED),
            }
        };
        self.at_view(chat, || {
            let screen = self.screen()?;
            let were_open = screen.with_identifier(DETAILS).is_some();
            if !were_open {
                self.alone(&chat.guid, &screen, "")?;
                self.certain(chat, &screen)?;
                toggle(&screen)?;
                self.wait(NOT_OPENED, |screen| Ok(screen.with_identifier(DETAILS).map(drop)))?;
                self.mac.sleep(SETTLE);
            }
            let done = work();
            if !were_open {
                self.time_to_tidy();
                self.tidy();
                if let Ok(screen) = self.screen()
                    && screen.with_identifier(DETAILS).is_some()
                    && self.is_open(&chat.guid).unwrap_or(false)
                {
                    let _ = toggle(&screen);
                }
            }
            done
        })
    }

    // Pressing

    /// Keys only reach Messages in front. Whoever is typing somewhere else would then type in it, so this
    /// waits for nobody to use the Mac. It comes as late as it can: a chat that is open in front is read.
    fn come_forward(&self) -> Done {
        if self.in_front.get().is_some() {
            return Ok(());
        }
        if self.mac.since_input() < RECENTLY {
            return refuse(ErrorCode::Busy, "the Mac is being used");
        }
        if self.mac.now() + FORWARD > self.until.get() {
            return refuse(ErrorCode::Failed, "Messages on the Mac is too slow");
        }
        self.in_front.set(Some(self.mac.now()));
        self.mac.come_forward();
        self.wait(NOT_IN_FRONT, |screen| Ok((screen.app.flag("AXFrontmost")? == Some(true)).then_some(())))?;
        self.mac.sleep(SETTLE);
        Ok(())
    }

    /// Steps back at once when somebody starts to use the Mac: what they type belongs to the program that
    /// was in front, and in Messages their Return would send it.
    fn give_way(&self) -> bool {
        let is_used =
            self.in_front.get().is_some_and(|since| self.mac.since_input() < self.mac.now().saturating_sub(since));
        if is_used {
            self.step_back();
        }
        is_used
    }

    fn step_back(&self) {
        let Some(since) = self.in_front.take() else { return };
        let clicked = self.mac.since_click() < self.mac.now().saturating_sub(since);
        let pointed_at =
            |screen: &Screen<S::Element>| screen.window.frame().is_ok_and(|window| window.contains(self.mac.pointer()));
        // A look takes long in a slow Messages, and until then what somebody types goes to it.
        if clicked && self.settled(|| self.screen()).is_ok_and(|screen| pointed_at(&screen)) {
            return self.mac.stay_in_front();
        }
        if self.mac.step_back() {
            // Accessibility can be behind with it, and then it looks as if somebody was there.
            let start = self.mac.now();
            while self.mac.now() < start + Duration::from_secs(1)
                && self.mac.messages().is_some_and(|app| app.flag("AXFrontmost").is_ok_and(|front| front == Some(true)))
            {
                self.mac.sleep(STEP);
            }
        }
    }

    fn key(&self, key: Key) -> Done {
        if self.mac.press(key) { Ok(()) } else { refuse(ErrorCode::Busy, NOT_IN_FRONT) }
    }

    /// Return, where that is what does it.
    fn last_key(&self) -> Done {
        self.key(Key::Return)?;
        self.acted.set(true);
        Ok(())
    }

    fn press(&self, element: &S::Element, why: &str) -> Done {
        if element.perform("AXPress") { Ok(()) } else { refuse(ErrorCode::Failed, why) }
    }

    /// The press that does it. An answer that did not come in time does not mean it was not taken.
    fn press_last(&self, element: &S::Element, why: &str) -> Done {
        self.acted.set(true);
        self.press(element, why)
    }

    /// A press after which Messages asks whether it should. It is not certain to ask.
    fn press_asking(&self, element: &S::Element, why: &str) -> Done {
        self.opening(Thing::Sheet, &self.screen()?)?;
        self.press_last(element, why)
    }

    fn press_opening(&self, thing: Thing, element: &S::Element, why: &str) -> Done {
        self.opening(thing, &self.screen()?)?;
        self.press(element, why)
    }

    fn press_menu(&self, element: &S::Element) -> Done {
        self.opening(Thing::Menu, &self.screen()?)?;
        if element.perform("AXShowMenu") { Ok(()) } else { refuse(ErrorCode::Failed, NO_MENU) }
    }

    /// The item of the open menu with that name. A menu can close between two looks.
    fn item(&self, screen: &Screen<S::Element>, name: &str) -> Done<S::Element> {
        match screen.items(name)?.as_slice() {
            [item] => Ok(item.clone()),
            _ => refuse(ErrorCode::Failed, "the menu closed in Messages on the Mac"),
        }
    }

    // What is opened on the way

    /// Says that the next press opens something, so that it is known whose it is.
    fn opening(&self, thing: Thing, screen: &Screen<S::Element>) -> Done {
        if find_thing(thing, screen)?.is_some() {
            return refuse(ErrorCode::Busy, BUSY);
        }
        self.opened.borrow_mut().push((thing, None));
        Ok(())
    }

    /// Keeps the elements of what was opened, as they appear.
    fn recognise(&self, screen: &Screen<S::Element>) -> Read<()> {
        for (thing, element) in self.opened.borrow_mut().iter_mut().filter(|(_, element)| element.is_none()) {
            *element = find_thing(*thing, screen)?;
        }
        Ok(())
    }

    /// Waits for a menu with that item in it once.
    fn wait_menu(
        &self,
        item: &str,
        why: &str,
        is_right: impl Fn(&Screen<S::Element>) -> Done<bool>,
    ) -> Done<Screen<S::Element>> {
        let since = Cell::new(None);
        let opened = self.wait_for_screen(why, |screen| {
            if screen.menu().is_none() {
                return Ok(false);
            }
            if is_right(screen)? && screen.items(item)?.len() == 1 {
                return Ok(true);
            }
            let first = since.get().unwrap_or(self.mac.now());
            since.set(Some(first));
            if self.mac.now() > first + MENU { refuse(ErrorCode::Failed, why) } else { Ok(false) }
        });
        match opened {
            Err(Trouble::Refused(refusal)) if refusal.message == why && since.get().is_none() => {
                refuse(ErrorCode::Failed, NO_MENU)
            }
            opened => opened,
        }
    }

    /// Opens the menu of the message's bubble, unless the bubble became another's.
    fn open_menu(
        &self,
        message: &Message,
        sought: &Sought,
        bubble: &S::Element,
        item: &str,
    ) -> Done<Screen<S::Element>> {
        let mut bubble = bubble.clone();
        let mut looks = 0;
        loop {
            // A bubble that is not in view opens no menu, and says that it did.
            bubble.perform("AXScrollToVisible");
            self.mac.sleep(SETTLE);
            if sought.anchor.is_none() {
                break;
            }
            // Scrolling can swap the elements of photos that look the same.
            self.moved.set(false);
            let found = self.find_beside(message, sought)?;
            if found == bubble && !self.moved.get() {
                break;
            }
            looks += 1;
            if looks == 3 {
                return refuse(ErrorCode::Ambiguous, NOT_CERTAIN);
            }
            bubble = found;
        }
        let anchor = sought.anchor.as_ref().map(|(anchor, _)| &**anchor);
        self.alone(&message.chat, &self.screen()?, "")?;
        self.press_menu(&bubble)?;
        self.wait_menu(item, NOT_OFFERED, |screen| {
            let Some(transcript) = screen.transcript() else { return Ok(false) };
            if sought.anchor.is_none() {
                return Ok(sought.find(&transcript)?.as_ref() == Some(&bubble));
            }
            let shown = transcript.bubbles()?;
            let sought = self.sought(message, sought.part, anchor)?;
            let mut strip = self.strip.borrow_mut();
            let Some(strip) = strip.as_mut() else { return Ok(false) };
            Ok(strip.take(&shown, &sought)
                && matches!(sought.find_beside(strip, &shown), Place::Here(found) if found == bubble))
        })
    }

    fn close_menu(&self) -> Done {
        if let Some((Thing::Menu, Some(menu))) = self.opened.borrow().last() {
            menu.perform("AXCancel");
        }
        self.wait("a menu stays open in Messages on the Mac", |screen| Ok(screen.menu().is_none().then_some(())))
    }

    // Whoever is at the Mac

    fn somebody_is_here(&self, screen: &Screen<S::Element>) -> Read<bool> {
        self.somebody_is_at(&screen.app, std::slice::from_ref(&screen.window))
    }

    fn somebody_is_at(&self, app: &S::Element, windows: &[S::Element]) -> Read<bool> {
        let used = self.mac.since_input() < RECENTLY;
        // The keys of the driver do not count as input.
        if self.in_front.get().is_some() {
            return Ok(used);
        }
        let in_front = app.flag("AXFrontmost")?.unwrap_or(false);
        // A window can be scrolled without coming to the front.
        let mut pointed_at = false;
        for window in windows {
            pointed_at |= used && window.frame()?.contains(self.mac.pointer());
        }
        if self.mac.on_console() {
            return Ok(in_front || self.mac.since_in_front() < RECENTLY || pointed_at);
        }
        // What was in front when the display went to another user stays so. Only somebody who shares
        // the screen of this session can be there, and that shows as input.
        Ok(in_front && used || pointed_at)
    }

    fn nobody(&self, chat: &str, screen: &Screen<S::Element>) -> Done {
        if self.somebody_is_here(screen)? {
            return refuse(ErrorCode::Busy, BUSY);
        }
        if !self.is_open(chat)? {
            return refuse(ErrorCode::Busy, "another conversation was opened in Messages on the Mac");
        }
        Ok(())
    }

    /// The last look before each step that changes something. It reads as little as it can, for as
    /// little as possible to happen between it and the step.
    fn alone(&self, chat: &str, screen: &Screen<S::Element>, draft: &str) -> Done {
        match screen.field() {
            Some(field) if field.value()? == draft => {
                if !draft.is_empty() && !screen.has_keyboard(&field)? {
                    return refuse(ErrorCode::Failed, NO_TEXT);
                }
            }
            Some(_) => return refuse(ErrorCode::Busy, DRAFT),
            None => return refuse(ErrorCode::Busy, NO_FIELD),
        }
        self.nobody(chat, screen)
    }

    // Getting there and back

    /// What Messages has open: an item of its list of conversations.
    fn open_item(&self) -> Done<Option<String>> {
        match self.mac.preference(OPEN_CHAT) {
            Ok(item) => Ok(item),
            Err(NoDiskAccess) => refuse(ErrorCode::Unavailable, NO_DISK_ACCESS),
        }
    }

    /// Whether a chat is open, or the new message whose item `chat` is.
    fn is_open(&self, chat: &str) -> Done<bool> {
        let item = self.open_item()?;
        Ok(item.is_some_and(|item| item == chat || chat_in_item(&item).is_some_and(|open| same_chat(open, chat))))
    }

    fn ensure_window(&self, app: &S::Element) -> Done<Vec<S::Element>> {
        let mut windows = self.settled(|| scene_windows(app))?;
        if windows.is_empty() {
            if self.somebody_is_at(app, &windows)? {
                return refuse(ErrorCode::Busy, BUSY);
            }
            tracing::info!("reopening the closed Messages window");
            self.mac.reopen();
            let start = self.mac.now();
            while windows.is_empty() {
                if self.mac.now() > start + Duration::from_secs(2) {
                    return refuse(ErrorCode::Busy, "Messages has not opened a window yet");
                }
                self.mac.sleep(STEP);
                windows = scene_windows(app)?;
            }
        }
        Ok(windows)
    }

    /// Messages opens every window again that it had when it was quit, and a second one that nobody is
    /// there to close would stop every action from then on. The ones that hold nothing are closed, and
    /// the main one stays.
    fn one_window(&self) -> Done {
        let Some(app) = self.mac.messages() else { return Ok(()) };
        let windows = self.ensure_window(&app)?;
        if windows.len() < 2 {
            return Ok(());
        }
        if self.somebody_is_at(&app, &windows)? {
            return refuse(ErrorCode::Busy, BUSY);
        }
        let mut kept = None;
        let mut spare = Vec::new();
        for window in windows {
            if holds_nothing(&window)? {
                spare.push(window);
            } else if kept.replace(window).is_some() {
                return refuse(ErrorCode::Busy, SEVERAL_WINDOWS);
            }
        }
        if kept.is_none() {
            let mut main = 0;
            for (place, window) in spare.iter().enumerate().rev() {
                if window.flag("AXMain")? == Some(true) {
                    main = place;
                }
            }
            spare.remove(main);
        }
        for window in &spare {
            // The last look, as before every step that changes something.
            if self.somebody_is_at(&app, &scene_windows(&app)?)? {
                return refuse(ErrorCode::Busy, BUSY);
            }
            if !holds_nothing(window)? {
                return refuse(ErrorCode::Busy, SEVERAL_WINDOWS);
            }
            let closes = window.elements("AXCloseButton")?.first().is_some_and(|button| button.perform("AXPress"));
            if !closes {
                return refuse(ErrorCode::Busy, SEVERAL_WINDOWS);
            }
        }
        let start = self.mac.now();
        while scene_windows(&app)?.len() > 1 {
            if self.mac.now() > start + Duration::from_secs(2) {
                return refuse(ErrorCode::Busy, SEVERAL_WINDOWS);
            }
            self.mac.sleep(STEP);
        }
        self.mac.sleep(SETTLE);
        Ok(())
    }

    /// Makes sure nobody is there and nothing is half done, and gives the chat to come back to.
    fn arrive(&self) -> Done<Option<String>> {
        self.one_window()?;
        let typing = self.typing.borrow().as_ref().map(|typing| typing.chat.guid.clone());
        if let Some(chat) = typing
            && self.is_open(&chat)?
        {
            self.end_typing()?;
        }
        let mut screen = self.settled(|| self.screen())?;
        if screen.is_occupied()? {
            return refuse(ErrorCode::Busy, NOT_FINISHED);
        }
        // The conversation is gone for a moment after the list of emoji closed.
        let start = self.mac.now();
        while screen.field().is_none() && self.mac.now() < start + Duration::from_secs(1) {
            self.mac.sleep(STEP);
            screen = self.settled(|| self.screen())?;
        }
        let Some(item) = self.open_item()? else { return refuse(ErrorCode::Busy, NO_CHAT) };
        let Some(chat) = chat_in_item(&item) else {
            let mut empty = item.starts_with(NEW_MESSAGE) && screen.recipients()?.is_empty();
            for field in [screen.with_identifier("To:"), screen.field()].into_iter().flatten() {
                empty &= field.value()?.is_empty();
            }
            if !empty {
                return refuse(ErrorCode::Busy, DRAFT);
            }
            self.nobody(&item, &screen)?;
            return Ok(None);
        };
        match screen.field() {
            Some(field) if field.value()? == TYPING => {
                self.nobody(chat, &screen)?;
                field.write("");
                self.mac.sleep(STEP);
            }
            _ => self.alone(chat, &screen, "")?,
        }
        self.leave_thread(chat)?;
        self.alone(chat, &self.screen()?, "")?;
        Ok(Some(chat.to_owned()))
    }

    fn go_back(&self, back: &Option<String>) {
        // What was opened here goes away even in front of somebody.
        self.time_to_tidy();
        self.tidy();
        self.step_back();
        let _ = (|| -> Done {
            let Some(item) = self.open_item()? else { return Ok(()) };
            let open = chat_in_item(&item).unwrap_or(&item);
            if !item.starts_with(NEW_MESSAGE) {
                self.leave_thread(open)?;
            }
            let Some(back) = back else { return Ok(()) };
            if same_chat(open, back) {
                return Ok(());
            }
            // Whoever is there now matters more than what was open. A draft stays with its chat.
            let screen = self.screen()?;
            self.nobody(open, &screen)?;
            let before = looks(&screen)?;
            self.lags_since.set(Some(self.mac.now()));
            self.mac.open(&chat_link(back));
            self.wait(NO_CHAT, |screen| Ok((self.is_open(back)? && looks(screen)? != before).then_some(())))?;
            self.lags_since.set(None);
            Ok(())
        })();
    }

    /// Closes what an action that stopped halfway left open, and nothing that somebody else opened.
    fn tidy(&self) {
        self.give_way();
        let start = self.mac.now();
        while self.mac.now() < start + Duration::from_secs(2) {
            self.give_way();
            let is_late = self.mac.now() > start + Duration::from_secs(1);
            match self.screen().and_then(|screen| self.close_last(&screen, is_late)) {
                Ok(true) => break,
                _ => self.mac.sleep(STEP),
            }
        }
        self.opened.borrow_mut().clear();
    }

    /// Closes the last thing that was opened. True when there is none left.
    fn close_last(&self, screen: &Screen<S::Element>, is_late: bool) -> Done<bool> {
        let Some((thing, element)) = self.opened.borrow().last().cloned() else { return Ok(true) };
        let is_ours = match (find_thing(thing, screen)?, &element) {
            // It was closed, or did not come.
            (None, Some(_)) => false,
            (None, None) if is_late => false,
            (None, None) => return Ok(false),
            (Some(now), Some(element)) if now == *element => true,
            // The list of emoji is made of more than one thing, and what was not seen to open can only
            // be somebody else's when there is somebody.
            (Some(_), element) => (element.is_none() || thing == Thing::Picker) && !self.somebody_is_here(screen)?,
        };
        if !is_ours {
            self.opened.borrow_mut().pop();
            return Ok(false);
        }
        match thing {
            Thing::Menu => drop(screen.menu().map(|menu| menu.perform("AXCancel"))),
            Thing::Sheet => {
                if let Some(sheet) = screen.sheet() {
                    for cancel in named_buttons(&everything(&sheet)?, "Cancel")? {
                        cancel.perform("AXPress");
                    }
                }
            }
            Thing::Editor => drop(screen.buttons("Cancel edit")?.first().map(|cancel| cancel.perform("AXPress"))),
            Thing::Picker => {
                if let Some(search) = emoji_search(screen)? {
                    search.write("");
                }
                match screen.buttons("Close custom emoji picker")?.first() {
                    Some(close) if screen.popover().is_none() => drop(close.perform("AXPress")),
                    // Without a window in front there is no key to give.
                    _ if self.mac.press(Key::Escape) => {}
                    _ => drop(screen.popover().map(|popover| popover.perform("AXCancel"))),
                }
                self.mac.sleep(SETTLE);
            }
        }
        Ok(false)
    }

    fn leave_thread(&self, chat: &str) -> Done {
        let until = self.mac.now() + Duration::from_secs(2);
        while self.mac.now() < until {
            let screen = self.settled(|| self.screen())?;
            let button = screen.transcript().map(|transcript| transcript.leave_thread()).transpose()?.flatten();
            let Some(button) = button else { return Ok(()) };
            self.alone(chat, &screen, "")?;
            // Pressing it does nothing.
            button.perform("AXCancel");
            self.mac.sleep(STEP);
        }
        refuse(ErrorCode::Busy, "a thread stays open in Messages on the Mac")
    }

    /// Goes to a message, does `work` there and brings the chat back that was open.
    fn at_message(&self, message: &Message, part: u32, work: impl FnOnce(&Sought, &S::Element) -> Done) -> Done {
        let sought = self.sought(message, part, None)?;
        let back = self.arrive()?;
        let found = self.find(message, &sought);
        let done = found.and_then(|bubble| work(&sought, &bubble));
        self.go_back(&back);
        done
    }

    /// Goes to a part of a message and finds its bubble. A link to a photo does nothing, so what is no text
    /// is found from the nearest text.
    fn find(&self, message: &Message, sought: &Sought) -> Done<S::Element> {
        let Some((anchor, _)) = &sought.anchor else { return self.find_text(&message.chat, sought) };
        self.find_text(&message.chat, anchor)?;
        self.strip.take();
        self.find_beside(message, sought)
    }

    /// Finds the bubble of what is no text once its anchor is in the window, and scrolls for as long as it
    /// takes more of the conversation to be certain.
    fn find_beside(&self, message: &Message, sought: &Sought) -> Done<S::Element> {
        let Some((anchor, _)) = &sought.anchor else { return refuse(ErrorCode::Ambiguous, NOT_CERTAIN) };
        let mut last = None;
        let mut asked: Option<Duration> = None;
        let mut seen = None;
        let found = self.wait(NOT_CERTAIN, |screen| {
            let before = last.take();
            let Some(transcript) = screen.transcript() else { return Ok(None) };
            if !self.is_open(&message.chat)? {
                return Ok(None);
            }
            let shown = transcript.bubbles()?;
            // Read after the window, which has a message later than the database.
            let sought = self.sought(message, sought.part, Some(anchor))?;
            seen = Some(sought.shapes(&shown));
            // Another text can look like the one whose link was opened, so there is no other to count from.
            let Some((anchor, _)) = &sought.anchor else { return Ok(None) };
            let mut strip = self.strip.borrow_mut();
            if !strip.as_mut().is_some_and(|strip| strip.take(&shown, &sought)) {
                // The element of the anchor can have become another's as well.
                let mut selected = anchor.find(&transcript)?;
                if let Some(bubble) = &selected
                    && !bubble.flag("AXSelected")?.unwrap_or(false)
                {
                    selected = None;
                }
                let Some(new) = selected.and_then(|element| Strip::new(&shown, &element)) else {
                    if asked.is_none_or(|asked| self.mac.now() > asked + SELECTS) {
                        self.nobody(&message.chat, screen)?;
                        asked = Some(self.mac.now());
                        self.moved.set(true);
                        self.mac.open(&message_link(&anchor.guid, anchor.part));
                    }
                    return Ok(None);
                };
                *strip = Some(new);
            }
            match strip.as_ref().map(|strip| sought.find_beside(strip, &shown)) {
                Some(Place::Here(found)) => last = Some(found),
                Some(Place::Further(edge)) => {
                    self.nobody(&message.chat, screen)?;
                    self.moved.set(true);
                    edge.perform("AXScrollToVisible");
                }
                _ => {}
            }
            Ok(if last == before { last.clone() } else { None })
        });
        if found.is_err() {
            not_told_apart(seen);
        }
        found.map_err(ambiguous)
    }

    /// Opens the link of a message and finds its bubble, once the same one was there twice in a row: the
    /// list moves while a chat opens, and reuses its bubbles for other messages. Messages selects the bubble
    /// a link is for, which is the proof that the list already is this chat's.
    fn find_text(&self, chat: &str, sought: &Sought) -> Done<S::Element> {
        // One like it that is still selected from before would pass for it.
        let is_selected = |screen: &Screen<S::Element>| -> Done<bool> {
            let Some(transcript) = screen.transcript() else { return Ok(false) };
            let found = sought.find(&transcript)?;
            Ok(found.map(|bubble| bubble.flag("AXSelected")).transpose()?.flatten().unwrap_or(false))
        };
        self.wait(NOT_CERTAIN, |screen| Ok((!is_selected(screen)?).then_some(()))).map_err(ambiguous)?;
        self.mac.open(&message_link(&sought.guid, sought.part));
        let mut last: Option<S::Element> = None;
        let mut selected = false;
        let mut seen = None;
        let found = self.wait(NOT_CERTAIN, |screen| {
            let mut found = None;
            if self.is_open(chat)?
                && let Some(transcript) = screen.transcript()
                && transcript.leave_thread()?.is_none()
            {
                seen = Some(sought.shapes(&transcript.bubbles()?));
                found = sought.find(&transcript)?;
            }
            selected = match &found {
                Some(bubble) => {
                    selected && last.as_ref() == Some(bubble) || bubble.flag("AXSelected")?.unwrap_or(false)
                }
                None => false,
            };
            let same = found.is_some() && found == last;
            last = found;
            Ok(if same && selected { last.clone() } else { None })
        });
        if found.is_err() {
            not_told_apart(seen);
        }
        found.map_err(ambiguous)
    }

    /// Goes to a chat, does `work` with its row in the list and brings the chat back that was open.
    fn at_row(&self, chat: &Chat, work: impl FnOnce(&S::Element) -> Done) -> Done {
        let back = self.arrive()?;
        let before = self.row_before(chat, &back)?;
        if !is_same(&back, chat) {
            self.mac.open(&chat_link(&chat.guid));
        }
        let done = self.row_of(chat, &before).and_then(|row| work(&row));
        self.go_back(&back);
        done
    }

    /// The same for what is done in its conversation, which has to be in the window for that.
    fn at_view(&self, chat: &Chat, work: impl FnOnce() -> Done) -> Done {
        let back = self.arrive()?;
        let done = self.go_to_view(chat, &back).and_then(|()| work());
        self.go_back(&back);
        done
    }

    /// Goes to a chat and waits until its conversation is in the window. When what was there before
    /// would pass for it, only the bubble that Messages selects for a link is proof.
    fn go_to_view(&self, chat: &Chat, back: &Option<String>) -> Done {
        let moves = !is_same(back, chat);
        let lags = self.lags_since.get().is_some_and(|since| self.mac.now() < since + LAG);
        let is_doubtful = (moves || lags) && self.certain(chat, &self.screen()?).is_ok();
        let last = self.last_message(chat);
        if is_doubtful {
            let Some(sought) = last else { return refuse(ErrorCode::Ambiguous, NOT_THIS_CHAT) };
            let Some(message) = &chat.last_message else { return refuse(ErrorCode::Ambiguous, NOT_THIS_CHAT) };
            return self.find(message, &sought).map(drop);
        }
        if moves {
            self.mac.open(&chat_link(&chat.guid));
        }
        let start = self.mac.now();
        let mut asked = false;
        self.wait(NOT_THIS_CHAT, |screen| {
            if !self.is_open(&chat.guid)? || screen.field().is_none() {
                return Ok(None);
            }
            match self.certain(chat, screen) {
                Ok(()) => return Ok(Some(())),
                Err(Trouble::Unreadable) => return Err(Trouble::Unreadable),
                Err(_) => {}
            }
            // It can be scrolled to another place.
            if let Some(last) = &last
                && !asked
                && self.mac.now() > start + Duration::from_secs(1)
            {
                asked = true;
                self.nobody(&chat.guid, screen)?;
                let last = last.anchor.as_ref().map_or(last, |(anchor, _)| anchor);
                self.mac.open(&message_link(&last.guid, last.part));
            }
            Ok(None)
        })
        .map_err(ambiguous)
    }

    /// Goes to the chat that shows typing. What it showed last can be another message by now, so the proof
    /// is the space: no other field has only that. A field without it is this chat's when the window
    /// had the time to follow.
    fn go_to_typing(&self, chat: &Chat, back: &Option<String>) -> Done {
        let moves = !is_same(back, chat);
        let lags = self.lags_since.get().is_some_and(|since| self.mac.now() < since + LAG);
        if !moves && !lags {
            return Ok(());
        }
        let is_doubtful = self.certain(chat, &self.screen()?).is_ok();
        if moves {
            self.mac.open(&chat_link(&chat.guid));
        }
        self.wait(NO_CHAT, |screen| Ok((self.is_open(&chat.guid)? && screen.field().is_some()).then_some(())))?;
        let start = self.mac.now();
        let shown = self.wait(NOT_THIS_CHAT, |screen| {
            if !self.is_open(&chat.guid)? {
                return refuse(ErrorCode::Busy, NO_CHAT);
            }
            let Some(field) = screen.field() else { return Ok(None) };
            let is_there = field.value()? == TYPING || !is_doubtful && self.certain(chat, screen).is_ok();
            Ok((is_there || self.mac.now() >= start + LAG).then_some(()))
        });
        shown.map_err(ambiguous)
    }

    /// The row that is selected before Messages goes to a chat, when it is another's.
    fn row_before(&self, chat: &Chat, back: &Option<String>) -> Done<Option<S::Element>> {
        Ok(if is_same(back, chat) { None } else { self.screen()?.row()? })
    }

    /// The row of the chat that was opened. The list follows the preferences: it is this chat's once
    /// another row is selected than before.
    fn row_of(&self, chat: &Chat, before: &Option<S::Element>) -> Done<S::Element> {
        let mut last = None;
        self.wait("Messages did not select the conversation in its list", |screen| {
            let row = if self.is_open(&chat.guid)? { screen.row()? } else { None };
            let row = row.filter(|row| Some(row) != before.as_ref());
            let same = row.is_some() && row == last;
            last = row;
            Ok(if same { last.clone() } else { None })
        })
    }

    // Looking

    fn screen(&self) -> Done<Screen<S::Element>> {
        match self.mac.messages() {
            Some(app) => Screen::read(app),
            None => refuse(ErrorCode::Unavailable, "Messages is not open on the Mac"),
        }
    }

    fn wait<T>(&self, why: &str, mut look: impl FnMut(&Screen<S::Element>) -> Done<Option<T>>) -> Done<T> {
        let mut found = None;
        self.wait_for_screen(why, |screen| {
            found = look(screen)?;
            Ok(found.is_some())
        })?;
        found.ok_or(Trouble::Unreadable)
    }

    /// The window changes while it is read, which fails that read and not the next.
    fn wait_for_screen(
        &self,
        why: &str,
        mut look: impl FnMut(&Screen<S::Element>) -> Done<bool>,
    ) -> Done<Screen<S::Element>> {
        let until = self.until.get().min(self.mac.now() + PATIENCE);
        loop {
            let looked = self.screen().and_then(|screen| {
                self.recognise(&screen)?;
                Ok(look(&screen)?.then_some(screen))
            });
            let unreadable = match looked {
                Ok(Some(screen)) => return Ok(screen),
                Ok(None) => false,
                Err(Trouble::Unreadable) => true,
                Err(refused) => return Err(refused),
            };
            if self.give_way() && !self.acted.get() {
                return refuse(ErrorCode::Busy, "the Mac is being used");
            }
            if self.mac.now() >= until {
                return if unreadable { Err(Trouble::Unreadable) } else { refuse(ErrorCode::Failed, why) };
            }
            self.mac.sleep(STEP);
        }
    }

    fn settled<T>(&self, look: impl Fn() -> Done<T>) -> Done<T> {
        for _ in 0..2 {
            match look() {
                Err(Trouble::Unreadable) => self.mac.sleep(STEP),
                done => return done,
            }
        }
        look()
    }
}

const NO_DISK_ACCESS: &str =
    "give Petrel access to the disk of the Mac, in System Settings, Privacy & Security, Full Disk Access";

/// When something could not be told apart in time, that is what the refusal is for.
fn ambiguous(trouble: Trouble) -> Trouble {
    match trouble {
        Trouble::Refused(refusal) if [NOT_CERTAIN, NOT_THIS_CHAT].contains(&refusal.message.as_str()) => {
            Refusal { code: ErrorCode::Ambiguous, ..refusal }.into()
        }
        other => other,
    }
}

/// Says in the log what was looked for and what the window showed, as shapes without any text.
fn not_told_apart(seen: Option<(String, String)>) {
    match seen {
        Some((wanted, shown)) => tracing::warn!(wanted, shown, "a message could not be told apart"),
        None => tracing::warn!("a message could not be told apart: its chat never showed"),
    }
}

fn is_same(open: &Option<String>, chat: &Chat) -> bool {
    open.as_ref().is_some_and(|open| same_chat(open, &chat.guid))
}

/// What of the window is one conversation's: its name and its bubbles.
fn looks<E: Element>(screen: &Screen<E>) -> Read<Vec<String>> {
    let shows = |node: &&Node<E>| node.identifier == "ConversationTitle" || node.identifier == "Sticker";
    screen.nodes.iter().filter(shows).map(|node| node.element.label()).collect()
}

fn find_thing<E: Element>(thing: Thing, screen: &Screen<E>) -> Read<Option<E>> {
    Ok(match thing {
        Thing::Menu => screen.menu(),
        Thing::Sheet => screen.sheet(),
        Thing::Editor => screen.buttons("Cancel edit")?.pop(),
        Thing::Picker => match screen.popover() {
            Some(popover) => Some(popover),
            None => screen.buttons("Close custom emoji picker")?.pop(),
        },
    })
}

/// The one kind of line break Messages has in a text.
fn line_breaks(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn message_link(guid: &str, part: u32) -> String {
    link(&[("message-guid", &format!("p:{part}/{guid}"))])
}

fn link(query: &[(&str, &str)]) -> String {
    let query: Vec<String> = query.iter().map(|(name, value)| format!("{name}={}", percent_encoded(value))).collect();
    format!("imessage:open?{}", query.join("&"))
}

/// Messages does not read a plus as a space, so this is not the encoding of web forms.
fn percent_encoded(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(byte.into());
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// `groupid` also opens the chat with one person, and unlike `address` never starts a new one.
fn chat_link(guid: &str) -> String {
    link(&[("groupid", chat_identifier(guid))])
}

/// Whether the recipients shown are these addresses and nobody else.
fn addressed(shown: &[String], addresses: &[String]) -> bool {
    let once = |address: &String| shown.iter().filter(|shown| shows_address(shown, address)).count() == 1;
    let known = |shown: &String| addresses.iter().any(|address| shows_address(shown, address));
    shown.len() == addresses.len() && addresses.iter().all(once) && shown.iter().all(known)
}

fn emoji_search<E: Element>(screen: &Screen<E>) -> Done<Option<E>> {
    let Some(popover) = screen.popover() else { return Ok(None) };
    for Node { element, role, .. } in everything(&popover)? {
        if role == "AXTextField" && element.text("AXSubrole")? == "AXSearchField" {
            return Ok(Some(element));
        }
    }
    Ok(None)
}

/// The first emoji the search found.
/// The first rows of what the list of emoji found.
fn found_emoji<E: Element>(screen: &Screen<E>) -> Read<Vec<Vec<String>>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let Some(popover) = screen.popover() else { return Ok(rows) };
    // Until it has searched, this is the first of thousands.
    let cells = first(&popover, "AXCell", 1)?;
    let [cell] = cells.as_slice() else { return Ok(rows) };
    if !cell.label()?.starts_with("Search Result") {
        return Ok(rows);
    }
    let mut top = None;
    for emoji in first(cell, "AXUnknown", 24)? {
        let (y, emoji) = (Some(emoji.frame()?.y), emoji.label()?);
        match rows.last_mut() {
            Some(row) if top == y => row.push(emoji),
            _ => rows.push(vec![emoji]),
        }
        top = y;
    }
    Ok(rows)
}

/// The field and the send button of the message that is being edited.
fn editor<E: Element>(screen: &Screen<E>) -> Read<Option<(E, E)>> {
    let Some(send) = screen.buttons("Send edit")?.pop() else { return Ok(None) };
    let mut field = None;
    for node in &screen.nodes {
        if node.identifier != "Sticker" {
            continue;
        }
        for child in node.element.children()? {
            if child.role()? == "AXTextField" {
                field = Some(child);
            }
        }
    }
    Ok(field.map(|field| (field, send)))
}
