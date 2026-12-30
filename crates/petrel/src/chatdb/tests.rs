use petrel_proto::{GroupEvent, Part, PartRef, Position, ReactionKind};
use plist::{Uid, Value};

use super::fixture::{ANA, BEN, DM, Fixture, GROUP, Said, blob};
use super::{Search, from_apple, to_apple};

const T: i64 = 1_790_000_000_000;

fn said<'a>(guid: &'a str, text: &'a str, from: Option<i64>, date: i64) -> Said<'a> {
    Said { chat: 1, guid, text: Some(text), from, date }
}

#[test]
fn dates_round_trip_and_zero_is_none() {
    assert_eq!(from_apple(to_apple(T)), Some(T));
    assert_eq!(from_apple(0), None);
    assert_eq!(from_apple(500_000_000), Some(1_478_307_200_000));
}

#[test]
fn a_message_with_formatting_files_and_an_unsent_part() {
    let fixture = Fixture::new();
    let row = fixture.say(said("M", "\u{FFFC}caption\u{FFFC}", Some(1), T));
    fixture.db.execute("UPDATE message SET attributedBody = ?1, thread_originator_guid = 'ROOT', thread_originator_part = '2:0:4', \
        date_read = date + 5000000000, part_count = 4 WHERE ROWID = ?2", rusqlite::params![blob("mixed"), row]).unwrap();
    let mut summary = plist::Dictionary::new();
    summary.insert("rp".into(), Value::Array(vec![Value::Integer(3.into())]));
    let mut bytes = Vec::new();
    Value::Dictionary(summary).to_writer_binary(&mut bytes).unwrap();
    fixture.db.execute("UPDATE message SET message_summary_info = ?1", [bytes]).unwrap();
    fixture.attach(row, "at_0_A", "a.png", "image/png", Some(b"picture"));
    fixture.attach(row, "at_2_A", "b.mov", "video/quicktime", None);
    let message = fixture.open().message("M").unwrap().unwrap();
    assert_eq!((message.chat.as_str(), message.from.as_deref(), message.read_at), (DM, Some(ANA), Some(T + 5000)));
    assert_eq!(message.reply_to, Some(PartRef { message: "ROOT".into(), part: 2 }));
    assert_eq!(message.text(), "caption");
    let shape: Vec<_> = message
        .parts
        .iter()
        .map(|part| match part {
            Part::Text { index, .. } => format!("{index} text"),
            Part::Attachment { index, attachment } => format!("{index} {} {}", attachment.name, attachment.ready),
            Part::Unsent { index } => format!("{index} unsent"),
        })
        .collect();
    assert_eq!(shape, ["0 a.png true", "1 text", "2 b.mov false", "3 unsent"]);
    let picture = message.attachments().next().unwrap();
    assert_eq!((picture.width, picture.height, picture.bytes), (Some(641), Some(480), 7));
}

#[test]
fn a_line_break_before_a_file_that_came_alone_is_no_part() {
    let fixture = Fixture::new();
    let row = fixture.say(said("M", "\n\u{FFFC}", Some(1), T));
    fixture
        .db
        .execute("UPDATE message SET attributedBody = ?1 WHERE ROWID = ?2", rusqlite::params![blob("alone"), row])
        .unwrap();
    fixture.attach(row, "at_1_00000000-0000-0000-0000-00000000000A", "a.mov", "video/quicktime", None);
    let message = fixture.open().message("M").unwrap().unwrap();
    assert!(matches!(message.parts.as_slice(), [Part::Attachment { index: 1, .. }]));
}

#[test]
fn damaged_rich_text_falls_back_to_the_plain_copy() {
    let fixture = Fixture::new();
    let row = fixture.say(said("M", "still here", Some(1), T));
    fixture.set(row, "attributedBody = x'040b7374'");
    assert_eq!(fixture.open().message("M").unwrap().unwrap().text(), "still here");
}

#[test]
fn reactions_fold_per_person_and_part() {
    let fixture = Fixture::new();
    fixture.say(said("M", "hi", None, T));
    fixture.react("p:0/M", 2000, Some(1), None, T + 1);
    fixture.react("p:0/M", 2001, Some(1), None, T + 2);
    fixture.react("bp:M", 2006, None, Some("🎉"), T + 3);
    fixture.react("p:0/M", 2003, Some(2), None, T + 4);
    fixture.react("p:0/M", 3003, Some(2), None, T + 5);
    let db = fixture.open();
    let message = db.message("M").unwrap().unwrap();
    let seen: Vec<_> = message.reactions.iter().map(|r| (r.kind, r.from.as_deref(), r.emoji.as_deref())).collect();
    assert_eq!(seen, [(ReactionKind::Like, Some(ANA), None), (ReactionKind::Emoji, None, Some("🎉"))]);
    let page = db.before(DM, None, 10).unwrap();
    assert_eq!(page.messages.len(), 1, "a reaction is no message of its own");
}

#[test]
fn chats_have_members_names_unread_and_the_last_message() {
    let fixture = Fixture::new();
    fixture.say(said("A", "one", Some(1), T));
    fixture.say(said("B", "two", Some(1), T + 1));
    fixture.react("p:0/B", 2000, Some(1), None, T + 2);
    fixture.say(Said { chat: 2, guid: "C", text: Some("group"), from: None, date: T });
    let chats = fixture.open().chats().unwrap();
    let [dm, group] = &chats[..] else { panic!("{chats:?}") };
    assert_eq!((dm.guid.as_str(), dm.is_group, dm.unread), (DM, false, 2));
    assert_eq!(dm.last_message.as_ref().unwrap().guid, "B");
    assert_eq!((group.guid.as_str(), group.name.as_deref(), group.unread), (GROUP, Some("Friends"), 0));
    assert_eq!(group.members, [ANA, BEN]);
    fixture.db.execute("UPDATE chat SET last_read_message_timestamp = ?1 WHERE ROWID = 1", [to_apple(T)]).unwrap();
    assert_eq!(fixture.open().chat(DM).unwrap().unwrap().unread, 1);
}

#[test]
fn a_deleted_chat_is_not_listed_until_somebody_writes_in_it() {
    let fixture = Fixture::new();
    fixture.say(said("A", "one", Some(1), T));
    let listed = || fixture.open().chats().unwrap().iter().any(|chat| chat.guid == DM);
    let delete = "INSERT INTO chat_recoverable_message_join (chat_id, message_id, delete_date) \
         SELECT chat_id, message_id, 1 FROM chat_message_join WHERE chat_id = 1; DELETE FROM chat_message_join WHERE chat_id = 1";
    assert!(listed());
    fixture.db.execute_batch(delete).unwrap();
    assert!(!listed() && fixture.open().chat(DM).unwrap().is_some());
    fixture.say(said("B", "two", Some(1), T + 1));
    assert!(listed());
}

#[test]
fn a_chat_filed_as_rcs_is_misfiled_while_the_other_person_writes_over_imessage() {
    let fixture = Fixture::new();
    fixture.say(said("A", "hi", Some(1), T));
    fixture.say(said("B", "sent over RCS", None, T + 1));
    fixture.db.execute("UPDATE message SET service = 'RCS' WHERE guid = 'B'", []).unwrap();
    assert_eq!(fixture.open().misfiled(DM).unwrap(), None);
    fixture.db.execute("UPDATE chat SET service_name = 'RCS'", []).unwrap();
    assert_eq!(fixture.open().misfiled(DM).unwrap().as_deref(), Some(ANA));
    assert_eq!(fixture.open().misfiled(GROUP).unwrap(), None);
    fixture.say(said("C", "never arrived", None, T + 2));
    fixture.db.execute("UPDATE message SET error = 22 WHERE guid = 'C'", []).unwrap();
    assert_eq!(fixture.open().misfiled(DM).unwrap(), None);
    fixture.say(said("D", "still on iMessage", Some(1), T + 3));
    assert_eq!(fixture.open().misfiled(DM).unwrap().as_deref(), Some(ANA));
    fixture.say(said("E", "from an Android phone", Some(1), T + 4));
    fixture.db.execute("UPDATE message SET service = 'RCS' WHERE guid = 'E'", []).unwrap();
    assert_eq!(fixture.open().misfiled(DM).unwrap(), None);
}

#[test]
fn only_a_chat_of_two_over_imessage_has_an_address_to_send_to() {
    let fixture = Fixture::new();
    assert_eq!(fixture.open().direct_over_imessage(DM).unwrap().as_deref(), Some(ANA));
    assert_eq!(fixture.open().direct_over_imessage(GROUP).unwrap(), None);
    fixture.db.execute("UPDATE chat SET service_name = 'RCS'", []).unwrap();
    assert_eq!(fixture.open().direct_over_imessage(DM).unwrap(), None);
}

#[test]
fn paging_neither_skips_nor_repeats_messages_of_one_millisecond() {
    let fixture = Fixture::new();
    for n in 0..25 {
        let guid = format!("M{n}");
        let row = fixture.say(said(&guid, "x", Some(1), T));
        // Finer than a millisecond, and in another order than the rows.
        let date = to_apple(T) + (n * 7 % 25) * 1000;
        fixture.set(row, &format!("date = {date}"));
        fixture
            .db
            .execute("UPDATE chat_message_join SET message_date = ?1 WHERE message_id = ?2", [date, row])
            .unwrap();
    }
    let db = fixture.open();
    let mut down = Vec::new();
    let mut at = None;
    loop {
        let page = db.before(DM, at, 4).unwrap();
        at = page.messages.last().map(|m| m.position());
        down.extend(page.messages.into_iter().map(|m| m.guid));
        if !page.more {
            break;
        }
    }
    let mut unique = down.clone();
    unique.sort();
    unique.dedup();
    assert_eq!((down.len(), unique.len()), (25, 25));
    let oldest = db.message(down.last().unwrap()).unwrap().unwrap().position();
    let up = db.after(DM, oldest, 100).unwrap();
    assert_eq!(up.messages.iter().map(|m| m.guid.clone()).collect::<Vec<_>>(), down[..24]);
    assert_eq!(oldest.to_string().parse::<Position>().unwrap(), oldest);
}

#[test]
fn search_reads_rich_text_too() {
    let fixture = Fixture::new();
    fixture.say(said("A", "Lunch in ÁVILA", Some(1), T));
    let row = fixture.say(Said { chat: 1, guid: "B", text: None, from: None, date: T + 1 });
    fixture
        .db
        .execute("UPDATE message SET attributedBody = ?1 WHERE ROWID = ?2", rusqlite::params![blob("plain"), row])
        .unwrap();
    let db = fixture.open();
    let find = |search: Search| {
        db.search(&Search { limit: 10, ..search }).unwrap().messages.into_iter().map(|m| m.guid).collect::<Vec<_>>()
    };
    assert_eq!(find(Search { text: "ávila".into(), ..Search::default() }), ["A"]);
    assert_eq!(find(Search { text: "HELLO".into(), ..Search::default() }), ["B"]);
    assert_eq!(find(Search::default()), ["B", "A"]);
    assert_eq!(find(Search { from: vec![ANA.into()], ..Search::default() }), ["A"]);
    assert_eq!(find(Search { from_me: true, ..Search::default() }), ["B"]);
    assert_eq!(find(Search { until: Some(T), ..Search::default() }), ["A"]);
}

#[test]
fn group_events_name_who_they_are_about() {
    let fixture = Fixture::new();
    let row = fixture.say(Said { chat: 2, guid: "E", text: None, from: Some(1), date: T });
    fixture.set(row, "item_type = 1, group_action_type = 0, other_handle = 2");
    assert_eq!(fixture.open().message("E").unwrap().unwrap().event, Some(GroupEvent::Added { who: Some(BEN.into()) }));
    fixture.set(row, "item_type = 2, group_title = 'New name'");
    assert_eq!(
        fixture.open().message("E").unwrap().unwrap().event,
        Some(GroupEvent::Renamed { name: Some("New name".into()) })
    );
}

#[test]
fn a_link_preview_and_its_picture() {
    let class = |name: &str| dict([("$classname", name.into())]);
    let uid = |n| Value::Uid(Uid::new(n));
    let objects = Value::Array(vec![
        "$null".into(),
        dict([("richLinkMetadata", uid(2))]),
        dict([
            ("originalURL", uid(3)),
            ("title", uid(5)),
            ("summary", uid(0)),
            ("siteName", uid(6)),
            ("image", uid(7)),
        ]),
        dict([("NS.base", uid(0)), ("NS.relative", uid(4))]),
        "https://example.com/story".into(),
        "A story".into(),
        "Example".into(),
        dict([("richLinkImageAttachmentSubstituteIndex", Value::Integer(1.into()))]),
        class("RichLink"),
    ]);
    let archive = dict([("$top", dict([("root", uid(1))])), ("$objects", objects)]);
    let mut payload = Vec::new();
    archive.to_writer_binary(&mut payload).unwrap();
    let fixture = Fixture::new();
    let row = fixture.say(said("L", "https://example.com/story", Some(1), T));
    fixture.attach(row, "ICON", "1.pluginPayloadAttachment", "image/png", Some(b"i"));
    fixture.attach(row, "PICTURE", "2.pluginPayloadAttachment", "image/png", Some(b"p"));
    fixture
        .db
        .execute(
            "UPDATE message SET balloon_bundle_id = 'com.apple.messages.URLBalloonProvider', payload_data = ?1",
            [payload],
        )
        .unwrap();
    let message = fixture.open().message("L").unwrap().unwrap();
    let link = message.link.clone().unwrap();
    assert_eq!(
        (link.url.as_str(), link.title.as_deref(), link.summary),
        ("https://example.com/story", Some("A story"), None)
    );
    assert_eq!((link.site.as_deref(), link.image.as_deref()), (Some("Example"), Some("PICTURE")));
    assert_eq!(message.attachments().count(), 0);
}

fn dict<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Dictionary(entries.into_iter().map(|(key, value)| (key.to_owned(), value)).collect())
}

#[test]
fn an_arrival_is_complete_once_its_chat_body_and_files_are_there() {
    let fixture = Fixture::new();
    let row = fixture.row(&Said { chat: 1, guid: "A", text: None, from: Some(1), date: T });
    let db = fixture.open();
    let complete = || db.arrivals(row - 1).unwrap()[0].complete;
    assert!(!complete());
    fixture.place(row, 1);
    assert!(!complete());
    fixture.set(row, "text = 'x', cache_has_attachments = 1");
    assert!(!complete());
    fixture.attach(row, "F", "f.txt", "text/plain", Some(b"f"));
    assert!(complete());
    assert!(db.arrivals(row).unwrap().is_empty());
}

#[test]
fn digests_change_with_receipts_and_files_only() {
    let fixture = Fixture::new();
    let a = fixture.say(said("A", "one", None, T));
    let b = fixture.say(said("B", "two", None, T));
    let db = fixture.open();
    let before = db.digests(10).unwrap();
    fixture.set(a, "date_read = 5");
    fixture.set(b, "is_played = 1");
    let after = db.digests(10).unwrap();
    assert_ne!(before[&a], after[&a]);
    assert_eq!(before[&b], after[&b]);
    fixture.attach(b, "F", "f.txt", "text/plain", None);
    assert_ne!(after[&b], db.digests(10).unwrap()[&b]);
}

#[test]
fn pins_are_read_from_the_preferences() {
    let fixture = Fixture::new();
    let folder = fixture.dir.join("Library/Preferences");
    std::fs::create_dir_all(&folder).unwrap();
    let pins = dict([("pD", dict([("pP", Value::Array(vec![ANA.into(), "G-1".into()]))]))]);
    pins.to_file_binary(folder.join("com.apple.messages.pinning.plist")).unwrap();
    assert!(fixture.open().chats().unwrap().iter().all(|chat| chat.pinned));
}

#[test]
fn a_message_in_two_chats_is_whole_in_both() {
    let fixture = Fixture::new();
    let row = fixture.say(said("M", "x", Some(1), T));
    fixture.attach(row, "F", "f.txt", "text/plain", Some(b"f"));
    fixture.react("M", 2000, Some(1), None, T + 1);
    fixture.place(row, 2);
    let messages = fixture.open().messages_by_row([row]).unwrap();
    assert_eq!(messages.len(), 2);
    assert!(messages.iter().all(|message| message.attachments().count() == 1 && message.reactions.len() == 1));
}
