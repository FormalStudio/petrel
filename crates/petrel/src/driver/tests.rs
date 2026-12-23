use std::cell::RefMut;
use std::time::Duration;

use petrel_proto::{Chat, ErrorCode, Feature, Message, Part, ReactionKind, Run};

use super::fake::{Conversation, FakeMac, Line, MenuOf, Picker, Sheet, State, line};
use super::messages::Messages;
use super::system::{Key, System};
use super::{Action, Driver, FEATURES, Refusal};

const HOME: &str = "any;-;eva@example.com";
const ANA: &str = "any;-;ana@example.com";
const GROUP: &str = "any;+;chat1";
const TEN: i64 = 36_000_000;

struct Desk {
    mac: FakeMac,
    driver: Messages<FakeMac>,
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
    Desk { driver: Messages::new(mac.clone()), mac }
}

impl Desk {
    fn state(&self) -> RefMut<'_, State> {
        self.mac.state.borrow_mut()
    }

    /// Does an action, and checks what holds after each one.
    fn perform(&mut self, action: &Action) -> Result<(), Refusal> {
        let start = self.mac.now();
        let done = self.driver.perform(action);
        assert!(self.mac.now() - start < Duration::from_secs(15), "{:?}", self.mac.now() - start);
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
        |state| state.windows = 2,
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
    let comes: [fn(&mut State); 2] = [|state| state.in_front = true, |state| state.show(GROUP)];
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
fn never_presses_a_key_while_the_session_is_not_on_the_display() {
    for action in all() {
        let mut desk = desk();
        desk.state().on_console = false;
        // What was in front when the display went to another user stays so.
        desk.state().in_front = true;
        let needs_keys = matches!(
            action,
            Action::Reply { .. }
                | Action::Compose { .. }
                | Action::Rename { .. }
                | Action::AddMember { .. }
                | Action::React { kind: ReactionKind::Emoji, .. }
        );
        if needs_keys {
            desk.refuses(&action, ErrorCode::Unavailable);
            assert!(desk.state().is_clean());
        } else {
            assert_eq!(desk.perform(&action), Ok(()));
        }
        assert!(desk.state().keys.is_empty());
    }
}

#[test]
fn takes_the_text_back_when_the_display_goes_to_another_user() {
    let mut desk = desk();
    desk.state().after_write = Some(Box::new(|state| state.on_console = false));
    desk.refuses(&reply(), ErrorCode::Unavailable);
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
    let off: Vec<_> = whole.driver.features().into_iter().filter(|state| !state.available).collect();
    let features: Vec<_> = off.iter().map(|state| state.feature).collect();
    let keys = [Feature::ReactEmoji, Feature::Reply, Feature::GroupName, Feature::GroupMembers];
    assert_eq!(features, keys);
    assert!(off.iter().all(|state| state.reason.as_ref().unwrap().contains("display")));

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
    let mut driver = super::open();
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
                        state.in_front = true;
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
