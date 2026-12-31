use std::cell::{Cell, RefCell, RefMut};
use std::rc::Rc;
use std::time::Duration;

use petrel_proto::{Chat, ErrorCode, Message, Part, ReactionKind, Run};

use super::fake::{Conversation, FakeMac, Id, Line, MenuOf, Picker, Sheet, State, line};
use super::messages::Messages;
use super::screen::{Screen, Sought, Strip};
use super::system::{Key, System};
use super::{Action, Driver, FEATURES, Refusal};

const HOME: &str = "any;-;eva@example.com";
const ANA: &str = "any;-;ana@example.com";
const GROUP: &str = "any;+;chat1";
const TEN: i64 = 36_000_000;

struct Desk {
    mac: FakeMac,
    driver: Messages<FakeMac>,
    near: Rc<RefCell<Vec<Message>>>,
}

fn desk() -> Desk {
    let one = |guid: &str, name: &str, lines| Conversation {
        guid: guid.into(),
        name: name.into(),
        members: vec![guid.rsplit(';').next().unwrap().into()],
        lines,
        ..Conversation::default()
    };
    let mac = FakeMac::new(vec![
        one(HOME, "Eva", vec![line("H1", "hello", "10:00", false)]),
        one(ANA, "Ana", vec![line("A1", "hello", "10:00", false), line("A2", "mine", "10:01", true)]),
        Conversation {
            members: ["ana@example.com", "eva@example.com", "+34600000001"].map(str::to_owned).to_vec(),
            ..one(GROUP, "Trip", vec![line("G1", "where to?", "10:00", false)])
        },
    ]);
    let near = Rc::<RefCell<Vec<Message>>>::default();
    let now = near.clone();
    Desk { driver: Messages::new(mac.clone(), Box::new(move |_| Some(now.borrow().clone()))), mac, near }
}

impl Desk {
    fn state(&self) -> RefMut<'_, State> {
        self.mac.state.borrow_mut()
    }

    /// Does an action, and checks what holds after each one.
    fn perform(&mut self, action: &Action) -> Result<(), Refusal> {
        let start = self.mac.now();
        let done = self.driver.perform(action);
        assert!(
            self.mac.now() - start < Duration::from_secs(16),
            "{:?} {action:?} {done:?} {:?}",
            self.mac.now() - start,
            self.state().log
        );
        self.state().stop = Duration::MAX;
        if let Err(refusal) = &done {
            for private in ["hello", "mine", "where to", "ana", "Ana", "example.com", "Trip"] {
                assert!(!refusal.message.contains(private), "{}", refusal.message);
            }
        }
        done
    }

    /// Does it, and gives what was done in Messages besides moving about.
    fn does(&mut self, action: &Action) -> Vec<String> {
        assert_eq!(self.perform(action), Ok(()));
        assert!(self.state().is_clean());
        assert_eq!(self.state().open, HOME);
        self.done()
    }

    fn done(&self) -> Vec<String> {
        self.state().log.iter().filter(|done| !done.starts_with("link ")).cloned().collect()
    }

    #[track_caller]
    fn refuses(&mut self, action: &Action, code: ErrorCode) {
        let refusal = self.perform(action).unwrap_err();
        assert_eq!((refusal.code, refusal.acted), (code, false), "{}", refusal.message);
        assert_eq!(self.done(), Vec::<String>::new());
    }
}

fn message(chat: &str, guid: &str, text: &str, minute: i64, from_me: bool) -> Message {
    let runs = vec![Run { text: text.into(), ..Run::default() }];
    Message {
        guid: guid.into(),
        chat: chat.into(),
        from_me,
        date: TEN + minute * 60_000,
        parts: vec![Part::Text { index: 0, runs }],
        ..Message::default()
    }
}

fn hers() -> Message {
    message(ANA, "A1", "hello", 0, false)
}

fn mine() -> Message {
    message(ANA, "A2", "mine", 1, true)
}

fn chat(guid: &str) -> Chat {
    let last = match guid {
        GROUP => message(GROUP, "G1", "where to?", 0, false),
        ANA => mine(),
        _ => message(HOME, "H1", "hello", 0, false),
    };
    Chat {
        guid: guid.into(),
        is_group: guid == GROUP,
        last_message: Some(Box::new(last)),
        ..serde_json::from_str(r#"{"guid":"","identifier":"","service":"iMessage","is_group":false,"members":[]}"#)
            .unwrap()
    }
}

fn react(kind: ReactionKind, emoji: Option<&str>, on: bool) -> Action {
    Action::React { message: hers(), part: 0, kind, emoji: emoji.map(str::to_owned), on }
}

fn love() -> Action {
    react(ReactionKind::Love, None, true)
}

fn reply() -> Action {
    Action::Reply { message: hers(), part: 0, text: "hi".into() }
}

fn compose(addresses: &[&str]) -> Action {
    Action::Compose { addresses: addresses.iter().map(ToString::to_string).collect(), text: "hi".into() }
}

/// One of each that changes something.
fn all() -> Vec<Action> {
    vec![
        love(),
        react(ReactionKind::Emoji, Some("🔥"), true),
        reply(),
        Action::Edit { message: mine(), part: 0, text: "new".into() },
        Action::Unsend { message: mine(), part: 0 },
        Action::MarkRead { chat: chat(ANA), read: false },
        Action::Typing { chat: chat(ANA), typing: true },
        compose(&["new@example.com"]),
        Action::Rename { chat: chat(GROUP), name: "Trip 2".into() },
        Action::AddMember { chat: chat(GROUP), address: "new@example.com".into() },
        Action::RemoveMember { chat: chat(GROUP), address: "+34600000001".into() },
        Action::Leave { chat: chat(GROUP) },
        Action::Delete { chat: chat(GROUP) },
    ]
}

#[test]
fn puts_a_tapback_on_and_takes_it_off() {
    assert_eq!(desk().does(&love()), ["heart A1"]);
    let mut desk = desk();
    desk.state().chats[1].lines[0].tapbacks = vec!["heart".into()];
    assert_eq!(desk.does(&love()), Vec::<String>::new());
    assert_eq!(desk.does(&react(ReactionKind::Love, None, false)), ["heart A1"]);
}

#[test]
fn chooses_an_emoji_with_the_keyboard_only_when_the_menu_lacks_it() {
    let fire = |on| react(ReactionKind::Emoji, Some("🔥"), on);
    assert_eq!(desk().does(&fire(true)), ["emoji 🔥"]);
    assert_eq!(desk().does(&react(ReactionKind::Emoji, Some("🦀"), true)), ["emoji 🦀"]);
    assert_eq!(desk().does(&fire(false)), Vec::<String>::new());
    let mut desk = desk();
    desk.state().chats[1].lines[0].tapbacks = vec!["🔥".into()];
    assert_eq!(desk.does(&fire(false)), ["🔥 A1"]);
    assert!(desk.state().keys.is_empty());
}

#[test]
fn chooses_the_skin_tone_that_was_asked_for() {
    let mut desk = desk();
    desk.state().asks_tone = true;
    // The list shows the first one it has, whatever tone that is.
    desk.refuses(&react(ReactionKind::Emoji, Some("👋🏽"), true), ErrorCode::Failed);
    assert_eq!(desk.does(&react(ReactionKind::Emoji, Some("👋"), true)), ["emoji 👋"]);
}

fn photo(guid: &str, minute: i64, from_me: bool) -> Message {
    let attachment = petrel_proto::Attachment::default();
    let parts = vec![Part::Attachment { index: 0, attachment }];
    Message { parts, ..message(ANA, guid, "", minute, from_me) }
}

/// Replies to a message of a conversation with Ana.
fn replies_to(place: usize, conversation: &[Message]) -> (Desk, Action) {
    let desk = desk();
    let lines = conversation.iter().map(|message| {
        let time = format!("10:{:02}", (message.date - TEN) / 60_000);
        line(&message.guid, &message.text(), &time, message.from_me)
    });
    let lines = lines.collect();
    desk.state().chats.iter_mut().find(|chat| chat.guid == ANA).unwrap().lines = lines;
    let reply = Action::Reply { message: conversation[place].clone(), part: 0, text: "hi".into() };
    desk.near.replace(conversation.to_vec());
    (desk, reply)
}

#[test]
fn finds_a_photo_by_what_stands_around_it() {
    let said = |guid, text, from_me| message(ANA, guid, text, 2, from_me);
    let conversation = [
        photo("P1", 2, false),
        said("T1", "yeah", true),
        said("T2", "ok", true),
        photo("P2", 2, false),
        photo("P3", 2, false),
        said("T3", "ok", true),
        said("T4", "hop on", false),
    ];
    for place in 0..conversation.len() {
        let (mut desk, reply) = replies_to(place, &conversation);
        let guid = &conversation[place].guid;
        assert_eq!(desk.does(&reply), [format!("send hi to {ANA} under {guid}")]);
    }
}

#[test]
fn takes_the_only_bubble_of_a_message_when_the_named_part_has_none() {
    let mut video = photo("P1", 2, false);
    video.parts = vec![Part::Attachment { index: 1, attachment: petrel_proto::Attachment::default() }];
    let conversation = [message(ANA, "T1", "yeah", 2, true), video];
    let (mut desk, reply) = replies_to(1, &conversation);
    assert_eq!(desk.does(&reply), [format!("send hi to {ANA} under P1")]);
}

#[test]
fn does_not_take_the_same_photo_in_another_chat() {
    for millis in [700, 6000] {
        let conversation = [photo("P1", 0, false), message(ANA, "T1", "merry christmas", 0, false)];
        let (mut desk, reply) = replies_to(0, &conversation);
        {
            let mut state = desk.state();
            state.view_takes = Duration::from_millis(millis);
            let home = state.chats.iter_mut().find(|chat| chat.guid == HOME).unwrap();
            home.lines = vec![line("H1", "", "10:00", false), line("H2", "merry christmas", "10:00", false)];
        }
        let done = desk.perform(&reply);
        assert!(!desk.done().iter().any(|entry| entry.contains(HOME)), "{millis}: {:?}", desk.done());
        assert_eq!(done.is_ok(), millis == 700, "{done:?}");
    }
}

#[test]
fn does_not_count_on_past_an_album() {
    let said = |guid, text| message(ANA, guid, text, 2, false);
    let conversation = [
        said("T1", "hi"),
        photo("P1", 2, false),
        photo("P2", 2, false),
        photo("P3", 2, false),
        photo("P4", 2, false),
        said("T2", "nice"),
    ];
    for place in 1..5 {
        let (mut desk, reply) = replies_to(place, &conversation);
        // It shows the first three as one.
        desk.state().chats.iter_mut().find(|chat| chat.guid == ANA).unwrap().lines.drain(2..4);
        desk.refuses(&reply, ErrorCode::Ambiguous);
    }
}

#[test]
fn does_not_count_on_past_an_album_at_the_end() {
    let text = message(ANA, "T1", "hi", 2, false);
    let photos = ["P1", "P2", "P3", "P4"].map(|guid| photo(guid, 2, false));
    let below = [std::slice::from_ref(&text), &photos].concat();
    let above = [&photos[..], &[text]].concat();
    for (conversation, first) in [(below, 1), (above, 0)] {
        // It shows the first three as one, or all of them.
        for album in [first + 1..first + 3, first + 1..first + 4] {
            for place in first..first + 4 {
                let (mut desk, reply) = replies_to(place, &conversation);
                desk.state().chats[1].lines.drain(album.clone());
                desk.refuses(&reply, ErrorCode::Ambiguous);
            }
        }
    }
}

#[test]
fn scrolls_to_photos_the_window_does_not_hold_yet() {
    let text = |guid, text| message(ANA, guid, text, 2, false);
    let photos = ["P1", "P2", "P3", "P4", "P5", "P6"].map(|guid| photo(guid, 2, false));
    let start = [text("T0", "one"), text("T1", "two")];
    for conversation in [[&start[..], &photos].concat(), [&photos[..], &start].concat()] {
        for (place, message) in conversation.iter().enumerate() {
            let (mut desk, reply) = replies_to(place, &conversation);
            desk.state().holds = Some(2);
            assert_eq!(desk.does(&reply), [format!("send hi to {ANA} under {}", message.guid)]);
        }
    }
}

#[test]
fn does_not_count_a_photo_that_came_in_for_the_one_that_was_there() {
    let text = message(ANA, "T1", "hi", 2, false);
    let photos = ["P1", "P2", "P3"].map(|guid| photo(guid, 2, false));
    let conversation = [std::slice::from_ref(&text), &photos].concat();
    // The first two are an album, and the third gets into the database after the first look.
    let (mut desk, reply) = replies_to(2, &conversation);
    desk.state().chats[1].lines.remove(1);
    let looked = Cell::new(false);
    let near = move |_: &Message| Some(conversation[..if looked.replace(true) { 4 } else { 3 }].to_vec());
    desk.driver = Messages::new(desk.mac.clone(), Box::new(near));
    desk.refuses(&reply, ErrorCode::Ambiguous);
}

#[test]
fn does_not_choose_when_the_window_has_a_photo_the_database_lacks() {
    let text = message(ANA, "T1", "hi", 2, false);
    let [first, second] = ["P1", "P2"].map(|guid| photo(guid, 2, false));
    let apart = [false, true];
    for ((conversation, place), apart) in [
        (vec![text.clone(), first.clone()], 1),
        (vec![first.clone(), text.clone()], 0),
        (vec![text.clone(), first.clone(), second.clone()], 2),
    ]
    .into_iter()
    .flat_map(|case| apart.map(|apart| (case.clone(), apart)))
    {
        let (mut desk, reply) = replies_to(place, &conversation);
        let extra = Line { guid: "Q".into(), ..desk.state().chats[1].lines[place].clone() };
        for at in [place, place + 1] {
            let mut lines = desk.state().chats[1].lines.clone();
            lines.insert(at, extra.clone());
            if apart {
                lines.insert(place + 1, line("S", "from elsewhere", "10:02", false));
            }
            let before = std::mem::replace(&mut desk.state().chats[1].lines, lines);
            desk.refuses(&reply, ErrorCode::Ambiguous);
            desk.state().chats[1].lines = before;
        }
    }
}

#[test]
fn does_not_count_from_an_anchor_that_became_another() {
    let ok = |guid| message(ANA, guid, "ok", 2, false);
    let conversation = [ok("T1"), photo("P1", 2, false), ok("T2"), photo("P2", 2, false), ok("T3")];
    for swapped in [["T1", "T2"], ["T2", "T3"], ["P1", "P2"]] {
        for (place, guid) in [(1, "P1"), (3, "P2")] {
            let (mut desk, reply) = replies_to(place, &conversation);
            desk.state().after_scroll = Some(Box::new(move |state| state.swapped = Some(swapped)));
            assert_eq!(desk.does(&reply), [format!("send hi to {ANA} under {guid}")]);
        }
    }
}

#[test]
fn does_not_count_from_a_new_text_like_the_one_it_went_to() {
    let ok = |guid| message(ANA, guid, "ok", 2, false);
    let photo = |guid| photo(guid, 2, false);
    let conversation = [ok("T0"), photo("Pa"), photo("Pb"), ok("T1"), photo("P1"), photo("P2"), ok("T3")];
    for looks in 1..6 {
        let (mut desk, reply) = replies_to(5, &conversation);
        // The database has the last one before the window does.
        let late = desk.state().chats[1].lines.pop().unwrap();
        desk.state().after(Duration::from_millis(2500), move |state| state.chats[1].lines.push(late));
        let (seen, conversation) = (Cell::new(0), conversation.clone());
        let near = move |_: &Message| {
            seen.set(seen.get() + 1);
            Some(conversation[..if seen.get() > looks { 7 } else { 6 }].to_vec())
        };
        desk.driver = Messages::new(desk.mac.clone(), Box::new(near));
        if desk.perform(&reply).is_ok() {
            assert_eq!(desk.done(), [format!("send hi to {ANA} under P2")]);
        } else {
            assert_eq!(desk.done(), Vec::<String>::new());
        }
    }
}

#[test]
fn replies_to_a_wide_incoming_bubble_even_when_the_same_text_was_sent_back() {
    let mut desk = desk();
    desk.state().chats[1].lines.push(line("A3", "hello", "10:00", true));
    assert_eq!(desk.does(&reply()), [format!("send hi to {ANA} under A1")]);
}

#[test]
fn scrolls_up_in_a_long_thread() {
    let mut desk = desk();
    desk.state().thread_end = Some("A2".into());
    assert_eq!(desk.does(&reply()), [format!("send hi to {ANA} under A1")]);
}

#[test]
fn notices_elements_that_became_those_of_other_bubbles() {
    let names = ["T1", "P1", "P2", "P3", "P4"];
    let lines = names.map(|name| line(name, if name == "T1" { "hi" } else { "" }, "10:00", false));
    let mac = FakeMac::new(vec![Conversation { guid: ANA.into(), lines: lines.into(), ..Conversation::default() }]);
    let screen = Screen::read(mac.element(Id::App)).unwrap();
    let all = screen.transcript().unwrap().bubbles().unwrap();
    let shown = |places: &[usize]| places.iter().map(|place| all[*place].clone()).collect::<Vec<_>>();
    let anchor = mac.element(Id::Bubble("T1".into()));
    let conversation = [message(ANA, "T1", "hi", 0, false), photo("P1", 0, false)];
    let sought = Sought::new(&mac, &conversation[1], 0, &conversation, None).unwrap();
    let strip = || Strip::new(&shown(&[0, 1, 2]), &anchor).unwrap();
    assert!(strip().take(&shown(&[1, 2, 3]), &sought));
    // The text did not move, so the photos were swapped.
    assert!(strip().take(&shown(&[0, 2, 1]), &sought));
    assert!(!strip().take(&shown(&[2, 1]), &sought));
    assert!(!strip().take(&shown(&[2, 3, 4]), &sought));
    assert!(!strip().take(&shown(&[3, 4]), &sought));
    // One of two texts that look the same says nothing.
    let twice = [&conversation[..], &[message(ANA, "T2", "hi", 0, false)]].concat();
    let twice = Sought::new(&mac, &twice[1], 0, &twice, None).unwrap();
    assert!(!strip().take(&shown(&[0, 2, 1]), &twice));
    let mut strip = strip();
    // One that went out of view comes back with another element.
    assert!(strip.take(&shown(&[1, 2, 3]), &sought) && strip.take(&shown(&[4, 2, 3]), &sought));
}

#[test]
fn replies_to_a_photo_while_its_chat_shows_typing() {
    let text = |guid, text| message(ANA, guid, text, 2, false);
    let conversation = [text("T0", "old"), text("T1", "hi"), photo("P1", 2, false), photo("P2", 2, false)];
    let (mut desk, reply) = replies_to(3, &conversation);
    let last_message = Some(Box::new(conversation[3].clone()));
    let typing = Action::Typing { chat: Chat { last_message, ..chat(ANA) }, typing: true };
    assert_eq!(desk.perform(&typing), Ok(()));
    assert_eq!(desk.perform(&reply), Ok(()));
    assert_eq!(desk.done().last(), Some(&format!("send hi to {ANA} under P2")));
}

#[test]
fn does_not_guess_which_photo_it_is() {
    let photos = [photo("P1", 2, false), photo("P2", 2, false), photo("P3", 2, false)];
    let (mut desk, reply) = replies_to(1, &photos);
    // The window lacks the one that was asked for, or shows no other message.
    desk.state().chats.iter_mut().find(|chat| chat.guid == ANA).unwrap().lines.remove(0);
    desk.refuses(&reply, ErrorCode::Ambiguous);
    let (mut desk, reply) = replies_to(0, &photos[..1]);
    desk.near.take();
    desk.refuses(&reply, ErrorCode::Ambiguous);
}

#[test]
fn replies_under_the_message() {
    assert_eq!(desk().does(&reply()), [format!("send hi to {ANA} under A1")]);
}

#[test]
fn edits_and_unsends_only_the_owners_messages() {
    let edit = |message| Action::Edit { message, part: 0, text: "new".into() };
    assert_eq!(desk().does(&edit(mine())), ["edit A2 to new"]);
    assert_eq!(desk().does(&Action::Unsend { message: mine(), part: 0 }), ["undo_send A2"]);
    desk().refuses(&edit(hers()), ErrorCode::Invalid);
    let mut late = desk();
    late.state().missing.insert("undo_send".into());
    late.refuses(&Action::Unsend { message: mine(), part: 0 }, ErrorCode::Failed);
    assert!(late.state().is_clean());
}

#[test]
fn marks_a_chat_read_only_when_it_is_not() {
    let read = Action::MarkRead { chat: chat(ANA), read: true };
    assert_eq!(desk().does(&read), Vec::<String>::new());
    let mut desk = desk();
    desk.state().chats[1].unread = true;
    assert_eq!(desk.does(&read), [format!("Mark as Read {ANA}")]);
}

#[test]
fn shows_typing_until_it_ends_and_then_goes_back() {
    let mut desk = desk();
    assert_eq!(desk.perform(&Action::Typing { chat: chat(ANA), typing: true }), Ok(()));
    assert_eq!(desk.state().open, ANA);
    assert_eq!(desk.state().chats[1].draft, " ");
    // Nothing else is kept from its work by it.
    assert_eq!(desk.perform(&love()), Ok(()));
    assert_eq!(desk.perform(&Action::Typing { chat: chat(ANA), typing: true }), Ok(()));
    desk.does(&Action::Typing { chat: chat(ANA), typing: false });
}

#[test]
fn starts_a_new_chat_with_exactly_the_people_asked_for() {
    assert_eq!(desk().does(&compose(&["a@example.com", "+34600000002"])), ["send hi to a@example.com++34600000002"]);
    desk().refuses(&compose(&[]), ErrorCode::Invalid);
    let mut there = desk();
    there.state().link_opens = Some(GROUP.into());
    there.refuses(&compose(&["a@example.com", "b@example.com"]), ErrorCode::Ambiguous);
    assert!(there.state().is_clean() && there.state().keys.is_empty());
    desk().refuses(&compose(&["a@example.com,b@example.com"]), ErrorCode::Invalid);
}

#[test]
fn changes_a_group() {
    let group = || chat(GROUP);
    assert_eq!(
        desk().does(&Action::Rename { chat: group(), name: "Trip 2".into() }),
        [format!("name Trip 2 on {GROUP}")]
    );
    let address = || "new@example.com".to_owned();
    assert_eq!(
        desk().does(&Action::AddMember { chat: group(), address: address() }),
        [format!("add new@example.com to {GROUP}")]
    );
    let remove = |address: &str| Action::RemoveMember { chat: group(), address: address.into() };
    assert_eq!(desk().does(&remove("+34600000001")), [format!("Remove +34600000001 from {GROUP}")]);
    desk().refuses(&remove("other@example.com"), ErrorCode::NotFound);
    assert_eq!(desk().does(&Action::Leave { chat: group() }), [format!("Leave {GROUP}")]);
    for explains in [false, true] {
        let mut desk = desk();
        desk.state().explains = explains;
        assert_eq!(desk.does(&Action::Delete { chat: group() }), [format!("Delete {GROUP}")]);
    }
    for action in [Action::Leave { chat: chat(ANA) }, Action::Rename { chat: chat(ANA), name: "x".into() }] {
        desk().refuses(&action, ErrorCode::Invalid);
    }
}

#[test]
fn deletes_only_a_chat_that_shows_its_last_message_or_name() {
    let mut other = chat(GROUP);
    other.last_message = Some(Box::new(message(GROUP, "G2", "something else", 0, false)));
    desk().refuses(&Action::Delete { chat: other.clone() }, ErrorCode::Ambiguous);
    other.last_message = None;
    desk().refuses(&Action::Leave { chat: other.clone() }, ErrorCode::Ambiguous);
    other.name = Some("Trip".into());
    assert_eq!(desk().does(&Action::Delete { chat: other }), [format!("Delete {GROUP}")]);
}

#[test]
fn does_not_go_back_to_a_chat_it_deleted() {
    let mut desk = desk();
    desk.state().show(GROUP);
    assert_eq!(desk.perform(&Action::Delete { chat: chat(GROUP) }), Ok(()));
    assert_eq!(desk.state().log, [format!("Delete {GROUP}")]);
}

#[test]
fn refuses_a_message_it_cannot_tell_apart() {
    let mut twice = desk();
    twice.state().chats[1].lines.push(line("A3", "hello", "10:00", false));
    twice.refuses(&love(), ErrorCode::Ambiguous);
    let mut elsewhere = desk();
    // That chat has the same text at the same time.
    elsewhere.state().link_opens = Some(HOME.into());
    elsewhere.refuses(&love(), ErrorCode::Ambiguous);
    let mut nowhere = desk();
    nowhere.state().ignores_links = true;
    nowhere.refuses(&love(), ErrorCode::Ambiguous);
    let mut changed = desk();
    changed.state().chats[1].lines[0].text = "hello!".into();
    changed.refuses(&love(), ErrorCode::Ambiguous);
}

#[test]
fn leaves_messages_alone_while_somebody_uses_it() {
    let uses: [fn(&mut State); 9] = [
        |state| state.in_front = true,
        |state| state.left_front = Some(Duration::from_secs(995)),
        |state| (state.input, state.pointer) = (Some(Duration::from_secs(995)), (10.0, 10.0)),
        |state| state.chats[0].draft = "unfinished".into(),
        |state| state.menu = Some(MenuOf::Title),
        |state| state.editing = Some(("H1".into(), "hello".into())),
        |state| state.addressing = Some(vec!["a@example.com".into()]),
        |state| (state.windows, state.spare) = (2, "unfinished".into()),
        |state| state.picker = Some(Picker::default()),
    ];
    for (which, using) in uses.into_iter().enumerate() {
        for action in all() {
            let mut desk = desk();
            using(&mut desk.state());
            let refusal = desk.perform(&action).unwrap_err();
            assert_eq!((refusal.code, refusal.acted), (ErrorCode::Busy, false), "{which}: {}", refusal.message);
            assert!(desk.state().log.is_empty(), "{which}");
        }
    }
    let mut long_ago = desk();
    (long_ago.state().left_front, long_ago.state().input) = (Some(Duration::from_secs(900)), Some(Duration::ZERO));
    assert_eq!(long_ago.does(&love()), ["heart A1"]);
}

#[test]
fn the_periodic_check_reopens_a_closed_window_without_selecting_a_chat() {
    let mut desk = desk();
    desk.state().windows = 0;
    desk.driver.features();
    assert_eq!(desk.state().windows, 1);
    assert_eq!(desk.state().open, HOME);
    assert!(desk.state().log.is_empty());
}

#[test]
fn an_inaccessible_window_waits_for_accessibility_instead_of_reopening() {
    let mut desk = desk();
    desk.state().hidden_windows = true;
    desk.state().windows = 2;
    let read = Action::MarkRead { chat: chat(ANA), read: true };
    desk.refuses(&read, ErrorCode::Busy);
    assert_eq!(desk.state().windows, 2);
    desk.state().hidden_windows = false;
    desk.state().windows = 1;
    desk.state().chats[1].unread = true;
    assert_eq!(desk.does(&read), [format!("Mark as Read {ANA}")]);
}

#[test]
fn off_console_notify_checks_the_last_message_again_after_finding_the_button() {
    let background = || {
        let desk = desk();
        desk.state().on_console = false;
        desk.state().hidden_windows = true;
        desk
    };
    let notify = Action::Notify { message: mine() };
    let mut available = background();
    assert_eq!(available.does(&notify), ["Notify Anyway"]);
    let mut wrong = background();
    wrong.state().link_opens = Some(GROUP.into());
    wrong.refuses(&notify, ErrorCode::Busy);
    let mut unread = background();
    unread.state().chats[1].unread = true;
    unread.refuses(&notify, ErrorCode::Busy);
    assert!(unread.state().log.is_empty());
    let mut ambiguous = background();
    ambiguous.state().pending_notify = true;
    ambiguous.refuses(&notify, ErrorCode::Busy);
    assert!(ambiguous.state().log.is_empty());
    let mut newer = background();
    newer.state().after(Duration::from_millis(700), |state| {
        state.chats[1].lines.push(line("A3", "next", "10:02", true));
    });
    newer.refuses(&notify, ErrorCode::Busy);
    let mut interrupted = background();
    interrupted.state().after(Duration::from_millis(700), |state| state.on_console = true);
    interrupted.refuses(&notify, ErrorCode::Busy);
}

#[test]
fn off_console_a_link_reads_the_chat_and_returns_to_the_previous_one() {
    let mut desk = desk();
    desk.state().hidden_windows = true;
    desk.state().on_console = false;
    desk.state().chats[1].unread = true;
    let read = Action::MarkRead { chat: chat(ANA), read: true };
    desk.state().input = Some(desk.mac.now());
    desk.refuses(&read, ErrorCode::Busy);
    desk.state().input = None;
    desk.state().chats[0].unread = true;
    desk.refuses(&read, ErrorCode::Busy);
    desk.state().chats[0].unread = false;
    desk.refuses(&Action::MarkRead { chat: chat(ANA), read: false }, ErrorCode::Busy);
    assert!(desk.state().log.is_empty());
    desk.state().ignores_links = true;
    desk.refuses(&read, ErrorCode::Busy);
    desk.state().ignores_links = false;
    desk.refuses(&read, ErrorCode::Busy);
    desk.mac.sleep(Duration::from_secs(61));
    desk.driver.idle();
    desk.state().newest = i64::MAX;
    desk.refuses(&read, ErrorCode::Busy);
    desk.state().newest = 0;
    assert!(desk.does(&read).is_empty());
    assert!(!desk.state().chats[1].unread);
    assert_eq!(desk.state().log, ["link groupid", "link groupid"]);
}

#[test]
fn the_conversation_menu_reads_only_the_requested_chat_when_selection_does_not() {
    let mut desk = desk();
    desk.state().hidden_windows = true;
    desk.state().needs_read_command = true;
    desk.state().on_console = false;
    desk.state().chats[1].unread = true;
    desk.state().chats[2].unread = true;
    let read = Action::MarkRead { chat: chat(ANA), read: true };
    assert_eq!(desk.does(&read), [format!("Mark as Read {ANA}")]);
    assert!(!desk.state().chats[1].unread);
    assert!(desk.state().chats[2].unread);
}

#[test]
fn a_late_read_link_returns_only_while_the_previous_chat_is_still_read_and_nobody_is_there() {
    for case in ["late", "input", "unread", "console", "other"] {
        let mut desk = desk();
        desk.state().hidden_windows = true;
        desk.state().on_console = false;
        desk.state().chats[1].unread = true;
        desk.state().link_takes = Duration::from_secs(6);
        if case == "other" {
            desk.state().link_opens = Some(GROUP.into());
        }
        desk.refuses(&Action::MarkRead { chat: chat(ANA), read: true }, ErrorCode::Busy);
        desk.mac.sleep(Duration::from_secs(2));
        desk.state().link_takes = Duration::from_millis(100);
        match case {
            "input" => desk.state().input = Some(desk.mac.now()),
            "unread" => desk.state().chats[0].unread = true,
            "console" => desk.state().on_console = true,
            _ => {}
        }
        desk.driver.idle();
        let expected = match case {
            "late" => HOME,
            "other" => GROUP,
            _ => ANA,
        };
        assert_eq!(desk.state().open, expected, "{case}");
    }
}

#[test]
fn reopens_a_closed_window_before_marking_a_chat_read() {
    let read = Action::MarkRead { chat: chat(ANA), read: true };
    let mut desk = desk();
    desk.state().windows = 0;
    desk.state().chats[1].unread = true;
    desk.state().in_front = true;
    desk.refuses(&read, ErrorCode::Busy);
    assert_eq!(desk.state().windows, 0);
    desk.state().in_front = false;
    assert_eq!(desk.does(&read), [format!("Mark as Read {ANA}")]);
    assert_eq!(desk.state().windows, 1);
}

#[test]
fn closes_the_windows_that_hold_nothing_while_nobody_is_there() {
    let mut desk = desk();
    desk.state().windows = 3;
    assert_eq!(desk.does(&love()), ["heart A1"]);
    assert_eq!(desk.state().windows, 1);

    let mut in_use = self::desk();
    (in_use.state().windows, in_use.state().in_front) = (2, true);
    in_use.refuses(&love(), ErrorCode::Busy);
    assert_eq!(in_use.state().windows, 2);
}

#[test]
fn leaves_a_draft_in_another_chat_as_it_is_and_goes_back() {
    // The first seven are about that chat.
    for action in &all()[..7] {
        let mut desk = desk();
        desk.state().chats[1].draft = "unfinished".into();
        desk.refuses(action, ErrorCode::Busy);
        assert_eq!(desk.state().open, HOME);
        assert_eq!(desk.state().chats[1].draft, "unfinished");
    }
}

#[test]
fn stops_when_somebody_comes_in_between() {
    let comes: [fn(&mut State); 2] = [State::is_used, |state| state.show(GROUP)];
    for comes in comes {
        let mut at_menu = desk();
        at_menu.state().after_menu = Some(Box::new(comes));
        let refusal = at_menu.perform(&love()).unwrap_err();
        assert!(!refusal.acted);
        assert!(at_menu.done().is_empty());
        let mut at_text = desk();
        at_text.state().after_write = Some(Box::new(comes));
        assert!(at_text.perform(&reply()).is_err());
        assert!(at_text.done().is_empty());
        assert!(at_text.state().chats.iter().all(|chat| chat.draft.is_empty()));
    }
}

#[test]
fn does_everything_while_the_session_is_not_on_the_display() {
    for action in all() {
        for stayed_in_front in [false, true] {
            let mut desk = desk();
            // What was in front when the display went to another user stays so.
            (desk.state().on_console, desk.state().in_front) = (false, stayed_in_front);
            assert_eq!(desk.perform(&action), Ok(()));
            assert_eq!(desk.state().forward, 0);
        }
    }
}

#[test]
fn comes_to_the_front_for_keys_and_only_when_nobody_uses_the_mac() {
    for action in all() {
        let mut idle = desk();
        assert_eq!(idle.perform(&action), Ok(()));
        assert!(!idle.state().in_front && idle.state().forward == 0);
        let needs_keys = !idle.state().keys.is_empty();

        let mut in_use = desk();
        in_use.state().input = Some(Duration::from_secs(995));
        if needs_keys {
            in_use.refuses(&action, ErrorCode::Busy);
            assert!(in_use.state().is_clean() && in_use.state().keys.is_empty());
        } else {
            assert_eq!(in_use.perform(&action), Ok(()));
        }

        let mut behind = desk();
        behind.state().comes_forward = false;
        assert_eq!(behind.perform(&action).is_err(), needs_keys);
        assert!(behind.state().keys.is_empty() && behind.state().forward == 0);
        assert!(behind.state().is_clean() || !needs_keys);
    }
}

#[test]
fn leaves_the_front_to_whoever_starts_to_use_messages() {
    let mut desk = desk();
    desk.state().after_write = Some(Box::new(|state| {
        state.is_used();
        state.pointer = (10.0, 10.0);
    }));
    desk.refuses(&reply(), ErrorCode::Busy);
    assert!(desk.state().in_front && desk.state().open == ANA && desk.state().forward == 0);
    // Typing meant for the program that was in front goes back to it.
    let mut elsewhere = self::desk();
    elsewhere.state().after_write = Some(Box::new(|state| {
        state.pointer = (10.0, 10.0);
        state.is_typed("");
    }));
    elsewhere.refuses(&reply(), ErrorCode::Busy);
    assert!(!elsewhere.state().in_front && elsewhere.state().forward == 0);
}

#[test]
fn gives_the_front_back_as_soon_as_somebody_types() {
    let mut desk = desk();
    desk.state().after_write = Some(Box::new(|state| {
        for time in (100..3000).step_by(100) {
            state.after(Duration::from_millis(time), |state| state.is_typed("x"));
        }
    }));
    assert!(desk.perform(&reply()).is_err());
    let state = desk.state();
    let typed: usize = state.chats.iter().map(|chat| chat.draft.matches('x').count()).sum();
    assert!((1..=4).contains(&typed), "{typed}");
    assert!(!state.in_front && state.keys.is_empty());
}

#[test]
fn says_that_it_may_have_been_done_when_somebody_pressed_return() {
    let mut desk = desk();
    desk.state().after_write = Some(Box::new(|state| {
        state.after(Duration::from_millis(100), |state| {
            state.chat().draft.clear();
            state.input = Some(Duration::from_secs(1001));
        });
    }));
    assert!(desk.perform(&reply()).unwrap_err().acted);

    // The new chat takes the place of the new message, and can do so later than the field is empty.
    for later in (0..600).step_by(50) {
        let mut desk = self::desk();
        desk.state().after_write = Some(Box::new(move |state| {
            state.after(Duration::from_millis(100), move |state| {
                state.chat().draft.clear();
                state.is_typed("");
                state.after(Duration::from_millis(later), |state| state.addressing = None);
            });
        }));
        assert!(desk.perform(&compose(&["new@example.com"])).unwrap_err().acted, "{later}");
    }
}

#[test]
fn adds_nobody_who_is_not_on_imessage() {
    let add = Action::AddMember { chat: chat(GROUP), address: "new@example.com".into() };
    let mut never = desk();
    never.state().registered = false;
    never.refuses(&add, ErrorCode::Invalid);
    assert!(never.state().is_clean());
    let mut later = desk();
    later.state().registered = false;
    later.state().after_write = Some(Box::new(|state| {
        state.after(Duration::from_secs(2), |state| state.registered = true);
    }));
    assert_eq!(later.does(&add).len(), 1);
}

#[test]
fn takes_the_text_back_when_something_else_comes_to_the_front() {
    let mut desk = desk();
    desk.state().after_write = Some(Box::new(|state| state.in_front = false));
    desk.refuses(&reply(), ErrorCode::Busy);
    assert!(desk.state().is_clean() && desk.state().keys.is_empty());
}

#[test]
fn says_that_it_may_have_been_done() {
    let mut desk = desk();
    desk.state().sends = false;
    let refusal = desk.perform(&reply()).unwrap_err();
    assert_eq!((refusal.code, refusal.acted), (ErrorCode::Failed, true));
    assert!(desk.state().is_clean());
    assert_eq!(desk.state().keys, [Key::Return]);
}

#[test]
fn says_when_messages_opens_no_menu() {
    let mut desk = desk();
    desk.state().opens_menus = false;
    let refusal = desk.perform(&love()).unwrap_err();
    assert_eq!(refusal.message, "Messages did not open the menu");
}

#[test]
fn says_which_features_work_and_why_others_do_not() {
    let mut whole = desk();
    let states = whole.driver.features();
    assert_eq!(states.len(), FEATURES.len());
    assert!(states.iter().all(|state| state.available && state.reason.is_none()));

    whole.state().on_console = false;
    assert!(whole.driver.features().iter().all(|state| state.available));

    type Change = fn(&mut State);
    let breaks: [(Change, &str); 4] = [
        (|state| state.allowed = false, "The List"),
        (|state| state.reads_disk = false, "Full Disk Access"),
        (|state| state.running = false, "not open"),
        (|state| state.english = false, "English"),
    ];
    for (breaks, reason) in breaks {
        let mut desk = desk();
        breaks(&mut desk.state());
        for state in desk.driver.features() {
            assert!(!state.available && state.reason.unwrap().contains(reason));
        }
        desk.refuses(&love(), ErrorCode::Unavailable);
        assert!(desk.state().log.is_empty());
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn says_that_it_needs_a_mac() {
    let mut driver = super::open(Box::new(|_| None));
    assert!(driver.features().iter().all(|state| !state.available && state.reason.is_some()));
    assert_eq!(driver.perform(&love()).unwrap_err().code, ErrorCode::Unavailable);
}

/// Another group to go wrong with.
const OTHER: &str = "any;+;chat2";

fn lagging(millis: u64) -> Desk {
    let desk = desk();
    let other = Conversation {
        guid: OTHER.into(),
        name: "Work".into(),
        members: ["ana@example.com", "eva@example.com", "+34600000001"].map(str::to_owned).to_vec(),
        lines: vec![line("W1", "tomorrow", "09:00", false)],
        ..Conversation::default()
    };
    desk.state().chats.push(other);
    desk.state().show(OTHER);
    desk.state().view_takes = Duration::from_millis(millis);
    desk
}

#[test]
fn acts_only_in_the_chat_it_was_asked_to_while_the_window_lags() {
    for millis in [0, 200, 500, 700, 1000, 1500, 3000, 6000] {
        for action in all() {
            let mut desk = lagging(millis);
            let done = desk.perform(&action);
            let state = desk.state();
            let wrong = |entry: &String| entry.contains(OTHER);
            assert!(!state.log.iter().any(wrong), "{millis}: {:?}", state.log);
            assert_eq!(state.chats[3].draft, "", "{millis}: {action:?}");
            assert!(done.is_ok() || state.log.iter().all(|entry| entry.starts_with("link ")), "{millis}: {done:?}");
            assert!(done.is_ok() || millis > 1000, "{millis}: {done:?}");
        }
    }
}

#[test]
fn does_not_take_the_same_last_message_in_another_chat_for_proof() {
    for millis in [700, 6000] {
        for action in &all()[8..] {
            let mut desk = lagging(millis);
            desk.state().chats[3].lines[0] = line("W1", "where to?", "10:00", false);
            let done = desk.perform(action);
            assert!(!desk.state().log.iter().any(|entry| entry.contains(OTHER)), "{millis}: {:?}", desk.state().log);
            assert_eq!(done.is_ok(), millis == 700, "{done:?}");
        }
    }
}

#[test]
fn survives_a_menu_that_closes_by_itself() {
    for lasts in 1..12 {
        for action in all() {
            let mut desk = desk();
            desk.state().menu_lasts = Some(lasts);
            if let Err(refusal) = desk.perform(&action) {
                assert!(desk.done().is_empty() || refusal.acted, "{lasts}: {refusal:?}");
            }
        }
    }
}

#[test]
fn leaves_what_somebody_else_opened() {
    let opens: [fn(&mut State); 4] = [
        |state| state.editing = Some(("A2".into(), "half an edit".into())),
        |state| state.opens_sheet(Sheet::Name { text: "half a name".into(), noticed: true }),
        |state| (state.menu, state.opened) = (Some(MenuOf::Title), state.opened + 1),
        |state| state.picker = Some(Picker { query: "fire".into(), ..Picker::default() }),
    ];
    let mut seen = [0; 4];
    for (which, opens) in opens.into_iter().enumerate() {
        for action in all() {
            for after in (300..2000).step_by(100) {
                let mut desk = desk();
                desk.state().after(Duration::from_millis(after), move |state| {
                    let free = state.menu.is_none() && state.sheet.is_none() && state.picker.is_none();
                    if free && state.editing.is_none() && state.addressing.is_none() {
                        opens(state);
                        state.is_used();
                        state.log.push("somebody".into());
                    }
                });
                let _ = desk.perform(&action);
                let state = desk.state();
                let Some(came) = state.log.iter().position(|entry| entry == "somebody") else { continue };
                // A link that was on its way already cannot be called back. None is opened after that.
                let links = state.log[came..].iter().filter(|entry| entry.starts_with("link ")).count();
                assert!(links <= 1 && (links == 0 || state.log[came + 1].starts_with("link ")));
                if links == 1 {
                    continue;
                }
                seen[which] += 1;
                let kept =
                    [state.editing.is_some(), state.sheet.is_some(), state.menu.is_some(), state.picker.is_some()];
                assert!(kept[which], "{which} at {after}: {action:?} {:?}", state.log);
            }
        }
    }
    assert!(seen.iter().all(|seen| *seen > 20), "{seen:?}");
}

fn typing(typing: bool) -> Action {
    Action::Typing { chat: chat(ANA), typing }
}

impl Desk {
    /// Lets time pass as the driver's thread does.
    fn rest(&mut self, time: Duration) {
        let end = self.mac.now() + time;
        while self.mac.now() < end {
            let start = self.mac.now();
            let next = self.driver.idle();
            assert!(self.mac.now() - start < Duration::from_secs(15));
            self.state().stop = Duration::MAX;
            self.mac.sleep(next.unwrap_or(time).min(Duration::from_secs(1)));
        }
    }

    fn typed(&self) -> bool {
        self.state().chats.iter().any(|chat| !chat.draft.is_empty())
    }
}

#[test]
fn ends_typing_when_nobody_asks_for_it_again() {
    let mut desk = desk();
    assert_eq!(desk.perform(&typing(true)), Ok(()));
    desk.rest(Duration::from_secs(20));
    assert_eq!(desk.perform(&typing(true)), Ok(()));
    desk.rest(Duration::from_secs(20));
    assert!(desk.typed());
    desk.rest(Duration::from_secs(15));
    assert!(!desk.typed());
    assert_eq!(desk.state().open, HOME);
}

#[test]
fn ends_typing_in_a_chat_that_changed_meanwhile() {
    let changes: [fn(&mut Vec<Line>); 3] = [
        |lines| lines[1].text = "edited".into(),
        |lines| drop(lines.pop()),
        |lines| lines.push(line("A3", "mine", "10:01", true)),
    ];
    for change in changes {
        for (moves, own_draft) in [(false, " "), (true, " "), (true, "")] {
            let mut desk = desk();
            assert_eq!(desk.perform(&typing(true)), Ok(()));
            change(&mut desk.state().chats[1].lines);
            desk.state().chats[1].draft = own_draft.into();
            if moves {
                desk.state().show(GROUP);
            }
            desk.rest(Duration::from_secs(120));
            assert!(!desk.typed());
            assert_eq!(desk.state().open, if moves { GROUP } else { HOME });
            let links = |desk: &Desk| desk.state().log.iter().filter(|done| done.starts_with("link ")).count();
            let opened = links(&desk);
            desk.rest(Duration::from_secs(600));
            assert_eq!(links(&desk), opened);
        }
    }
}

#[test]
fn takes_the_space_out_once_the_owner_is_gone() {
    let mut desk = desk();
    assert_eq!(desk.perform(&typing(true)), Ok(()));
    desk.state().in_front = true;
    let _ = desk.perform(&typing(false));
    desk.rest(Duration::from_secs(60));
    assert!(desk.typed() && desk.state().open == ANA);
    desk.state().in_front = false;
    desk.rest(Duration::from_secs(120));
    assert!(!desk.typed());
    assert_eq!(desk.state().open, HOME);
}

#[test]
fn takes_the_space_out_of_a_chat_the_owner_left() {
    let mut desk = desk();
    assert_eq!(desk.perform(&typing(true)), Ok(()));
    desk.state().show(GROUP);
    assert_eq!(desk.perform(&typing(false)), Ok(()));
    desk.rest(Duration::from_secs(120));
    assert!(!desk.typed());
    assert_eq!(desk.state().open, GROUP);
}

#[test]
fn takes_the_space_out_that_came_late() {
    let mut desk = desk();
    desk.state().writes_late = Some(Duration::from_millis(1500));
    assert!(desk.perform(&typing(true)).unwrap_err().acted);
    desk.state().writes_late = None;
    desk.rest(Duration::from_secs(120));
    assert!(!desk.typed());
    assert_eq!(desk.state().open, HOME);
}

#[test]
fn keeps_what_the_owner_writes_after_the_space() {
    let mut desk = desk();
    assert_eq!(desk.perform(&typing(true)), Ok(()));
    desk.state().chats[1].draft = " unfinished".into();
    assert_eq!(desk.perform(&typing(false)), Ok(()));
    desk.rest(Duration::from_secs(120));
    assert_eq!(desk.state().chats[1].draft, " unfinished");
}

#[test]
fn takes_back_a_text_that_messages_wrote_differently() {
    let mut desk = desk();
    desk.state().rewrites = |text| text.replace("...", "…");
    let action = Action::Reply { message: hers(), part: 0, text: "well...".into() };
    desk.refuses(&action, ErrorCode::Failed);
    assert!(!desk.typed());
}

#[test]
fn writes_line_breaks_as_messages_has_them() {
    let action = Action::Reply { message: hers(), part: 0, text: "one\r\ntwo\rthree".into() };
    assert_eq!(desk().does(&action), [format!("send one\ntwo\nthree to {ANA} under A1")]);
}

#[test]
fn says_that_it_may_be_done_when_messages_does_not_ask() {
    for action in &all()[10..] {
        let mut desk = desk();
        desk.state().asks = false;
        if let Err(refusal) = desk.perform(action) {
            assert!(refusal.acted && desk.done().len() == 1, "{refusal:?}");
        }
        assert_eq!(desk.done().len(), 1);
    }
}

#[test]
fn does_not_write_to_a_chat_that_was_there_already() {
    let mut desk = desk();
    desk.state().knows_addresses = true;
    desk.refuses(&compose(&["ana@example.com"]), ErrorCode::Ambiguous);
    assert_eq!(desk.state().open, HOME);
}

#[test]
fn needs_the_row_of_a_chat_only_for_what_is_done_to_the_row() {
    for action in all() {
        let mut desk = desk();
        desk.state().shows_rows = false;
        match action {
            Action::MarkRead { .. } | Action::Delete { .. } => desk.refuses(&action, ErrorCode::Failed),
            _ => assert_eq!(desk.perform(&action), Ok(())),
        }
    }
}
