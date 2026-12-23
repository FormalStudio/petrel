//! Works out what changed in the Messages database.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

use petrel_proto::{Chat, EventBody, Message, Millis, ReactionChange};
use unicode_normalization::UnicodeNormalization;

use crate::chatdb::{ChatDb, Known};
use crate::journal::{Job, Journal, Order, Watched, WatchedChange, maybe_sent};

/// How many of the newest rows are checked for changes. Receipts, edits and downloads happen to those.
const WINDOW: u32 = 2000;
/// How long a row may stay without its body or files before it is announced as it is.
const PATIENCE: Duration = Duration::from_secs(2);
/// How long a row may stay without a chat. Some never get one.
const PLACE_PATIENCE: Duration = Duration::from_secs(60);
/// When a message that is older than this arrives, it is said to be late.
const LATE: Millis = 30_000;
/// A row that shows up after others came is a new message when it is not older than this.
const RECENT: Millis = 3_600_000;
/// How long a send may take to show up in the database.
const CONFIRM: Millis = 60_000;

pub struct Watcher {
    db: ChatDb,
    state: Watched,
    pending: BTreeMap<i64, Instant>,
    /// Nothing was read yet in this run: what is new now arrived at a time nobody knows.
    starting: bool,
}

impl Watcher {
    pub fn new(db: ChatDb, journal: &Journal) -> anyhow::Result<Self> {
        let mut state = journal.watched()?;
        if let Some(known) = &state
            && is_another(&db, known)?
        {
            tracing::warn!("the Messages database was replaced, starting over");
            journal.start_over()?;
            state = None;
        }
        let state = match state {
            Some(state) => state,
            None => {
                let change = db.snapshot(|db| {
                    Ok(WatchedChange {
                        last_row: db.last_row()?,
                        rows: db.digests(u32::MAX)?.into_iter().collect(),
                        chats: db.bare_chats()?.iter().map(|chat| (chat.guid.clone(), digest(chat))).collect(),
                        ..WatchedChange::default()
                    })
                })?;
                journal.watch(&change, Vec::new())?;
                journal.watched()?.unwrap_or_default()
            }
        };
        Ok(Self { db, state, pending: BTreeMap::new(), starting: true })
    }

    /// Whether this is still the database that is at its path.
    pub fn is_current(&self) -> bool {
        self.db.is_current()
    }

    pub fn version(&self) -> anyhow::Result<i64> {
        Ok(self.db.version()?)
    }

    /// Up to which row nothing is missing any more. A row without its chat is in no answer, and who goes
    /// on after a later one would never get it. One that stays without is not waited for.
    pub fn settled(&self, now: Instant) -> i64 {
        let newest = self.state.ahead.last().map_or(self.state.last_row, |row| self.state.last_row.max(*row));
        let mut fresh = self.pending.iter().filter(|(_, since)| now.duration_since(**since) < PATIENCE);
        fresh.next().map_or(newest, |(row, _)| row - 1)
    }

    /// Rows that wait for their other half.
    pub fn is_waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Reads once, and writes what is new to the journal.
    pub fn tick(&mut self, journal: &Journal, now: Instant) -> anyhow::Result<()> {
        let window = if self.starting { u32::MAX } else { WINDOW };
        let Self { db, state, pending, starting } = self;
        let (change, mut events) = db.snapshot(|db| read(db, state, pending, window, *starting, now))?;
        let mut open = journal.handed()?;
        for event in &mut events {
            let EventBody::Message { message, send, .. } = event else { continue };
            // `confirm` can have been faster.
            *send = if message.from_me { journal.sender_of(&message.guid)? } else { None };
            if send.is_none()
                && let Some(at) = open.iter().position(|job| is_of(job, message))
            {
                *send = Some(open.remove(at).id);
            }
        }
        if !events.is_empty() || change.is_news(state) {
            journal.watch(&change, events)?;
            change.apply(state);
        }
        self.starting = false;
        self.confirm(journal)
    }

    /// Finds the rows of the sends that were handed to Messages.
    pub fn confirm(&self, journal: &Journal) -> anyhow::Result<()> {
        for job in journal.handed()? {
            let chat = match &job.order {
                Order::Chat { chat, .. } => Some(chat.as_str()),
                Order::New { .. } => None,
            };
            let mut found = None;
            for message in self.db.sent_after(chat, job.after_row)? {
                if is_of(&job, &message) && !journal.is_claimed(&message.guid)? {
                    found = Some(message);
                    break;
                }
            }
            if let Some(message) = found {
                journal.finish(&job, petrel_proto::SendState::Sent { message: Box::new(message) })?;
            } else if job.handed_at.is_some_and(|at| crate::journal::now() - at > CONFIRM) {
                journal.finish(&job, maybe_sent("Messages took the message and never showed it"))?;
            }
        }
        Ok(())
    }
}

/// Whether the database is not the one that was watched before. Its rows are numbered once and for all,
/// and a number is never used again.
fn is_another(db: &ChatDb, known: &Watched) -> rusqlite::Result<bool> {
    if db.highest_row()? < known.last_row {
        return Ok(true);
    }
    let sample: Vec<_> = known.rows.iter().rev().take(50).collect();
    let guids = db.guids(sample.iter().map(|(row, _)| **row))?;
    let same = |(row, known): &(&i64, &Known)| guids.get(row).map(|guid| *guid == known.guid);
    Ok(!sample.is_empty() && (guids.is_empty() || sample.iter().any(|entry| same(entry) == Some(false))))
}

/// A text as it is compared. Messages keeps a place for a file as a character, and a script passes on
/// no NUL.
fn comparable(text: &str) -> String {
    let text: String = text.replace("\r\n", "\n").replace('\r', "\n");
    text.chars().filter(|c| !matches!(c, '\0' | '\u{fffc}')).collect::<String>().trim().to_owned()
}

/// Whether `message` is what `job` sent.
fn is_of(job: &Job, message: &Message) -> bool {
    if !message.from_me || message.row <= job.after_row {
        return false;
    }
    let (text, name) = match &job.order {
        Order::Chat { chat, message: new } => {
            if message.chat != *chat {
                return false;
            }
            (new.text.as_deref(), new.name.as_deref())
        }
        Order::New { addresses, text } => {
            let there = match &addresses[..] {
                [address] => {
                    message.chat.rsplit_once(";-;").is_some_and(|(_, there)| there.eq_ignore_ascii_case(address))
                }
                _ => message.chat.contains(";+;"),
            };
            if !there {
                return false;
            }
            (Some(text.as_str()), None)
        }
    };
    if let Some(name) = name {
        // Messages takes an ü apart in the name of a file.
        return message.attachments().any(|file| file.name.nfc().eq(name.nfc()));
    }
    let sent = message.text();
    text.is_some_and(|text| comparable(text) == comparable(&sent))
}

fn read(
    db: &ChatDb,
    state: &Watched,
    pending: &mut BTreeMap<i64, Instant>,
    window: u32,
    starting: bool,
    now: Instant,
) -> rusqlite::Result<(WatchedChange, Vec<EventBody>)> {
    let rows = db.digests(window)?;
    let mut events = Vec::new();
    let mut change = WatchedChange { ahead: state.ahead.clone(), last_row: state.last_row, ..WatchedChange::default() };

    let mut arrived = Vec::new();
    let mut newest = state.last_row;
    for arrival in db.arrivals(state.last_row)? {
        newest = newest.max(arrival.row);
        if state.ahead.contains(&arrival.row) {
            continue;
        }
        let waited = now.duration_since(*pending.entry(arrival.row).or_insert(now));
        let placed = rows.contains_key(&arrival.row);
        let done = arrival.complete || arrival.scheduled || waited >= if placed { PATIENCE } else { PLACE_PATIENCE };
        if done {
            pending.remove(&arrival.row);
            change.ahead.insert(arrival.row);
            arrived.push(arrival);
        }
    }
    // A row that was deleted while it waited.
    pending.retain(|row, _| *row <= newest);
    change.last_row = pending.keys().next().map_or(newest, |first| first - 1);
    change.ahead.retain(|row| *row > change.last_row);

    let mut shown: BTreeMap<i64, Message> =
        db.messages_by_row(arrived.iter().map(|arrival| arrival.row))?.into_iter().map(|m| (m.row, m)).collect();
    for arrival in &arrived {
        if let Some(message) = shown.remove(&arrival.row) {
            let late = crate::journal::now() - message.date;
            let late_ms = (!starting && late > LATE).then_some(late);
            events.push(EventBody::Message { message: Box::new(message), late_ms, send: None });
        } else if arrival.reaction
            && let Some(row) = db.reaction_at(arrival.row)?
            && let Some(message) = db.message(&row.target)?
        {
            let reaction = ReactionChange { reaction: row.reaction, added: row.added };
            events.push(EventBody::MessageChanged { message: Box::new(message), reaction: Some(reaction) });
        }
    }

    let mut changed = Vec::new();
    let mut appeared = BTreeSet::new();
    for (row, known) in rows {
        if pending.contains_key(&row) {
            continue;
        }
        let old = state.rows.get(&row);
        if old == Some(&known) {
            continue;
        }
        if old.is_none() {
            appeared.insert(row);
        }
        if !arrived.iter().any(|arrival| arrival.row == row) {
            changed.push(row);
        }
        change.rows.push((row, known));
    }
    for message in db.messages_by_row(changed)? {
        let age = crate::journal::now() - message.date;
        // It got its chat late, or was one to send later. An old one was deleted and brought back.
        if appeared.contains(&message.row) && age < RECENT {
            let late_ms = (age > LATE).then_some(age);
            events.push(EventBody::Message { message: Box::new(message), late_ms, send: None });
        } else {
            events.push(EventBody::MessageChanged { message: Box::new(message), reaction: None });
        }
    }

    let (added, waiting) = (appeared.len(), pending.len());
    let count = db.placed_count()? as usize;
    if count < state.rows.len() + added || count > state.rows.len() + added + waiting {
        let placed = db.placed()?;
        for (row, known) in state.rows.iter().filter(|(row, _)| !placed.contains(row)) {
            change.removed_rows.push(*row);
            events.push(EventBody::MessageRemoved { guid: known.guid.clone() });
        }
    }

    let chats = db.bare_chats()?;
    let mut gone: HashMap<&String, &i64> = state.chats.iter().collect();
    for chat in chats {
        let digest = digest(&chat);
        if gone.remove(&chat.guid) != Some(&digest) {
            change.chats.push((chat.guid.clone(), digest));
            if let Some(chat) = db.chat(&chat.guid)? {
                events.push(EventBody::Chat { chat: Box::new(chat) });
            }
        }
    }
    for guid in gone.into_keys() {
        change.removed_chats.push(guid.clone());
        events.push(EventBody::ChatRemoved { guid: guid.clone() });
    }
    // A chat before its first message, so a client has somewhere to put it.
    events.sort_by_key(|event| !matches!(event, EventBody::Chat { .. }));
    Ok((change, events))
}

impl WatchedChange {
    fn is_news(&self, state: &Watched) -> bool {
        self.last_row != state.last_row
            || self.ahead != state.ahead
            || !self.rows.is_empty()
            || !self.removed_rows.is_empty()
    }

    fn apply(self, state: &mut Watched) {
        state.last_row = self.last_row;
        state.ahead = self.ahead;
        state.rows.extend(self.rows);
        for row in &self.removed_rows {
            state.rows.remove(row);
        }
        state.chats.extend(self.chats);
        for guid in &self.removed_chats {
            state.chats.remove(guid);
        }
    }
}

fn digest(chat: &Chat) -> i64 {
    let mut hasher = DefaultHasher::new();
    serde_json::to_string(chat).unwrap_or_default().hash(&mut hasher);
    hasher.finish() as i64
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use petrel_proto::{NewMessage, SendState};

    use super::*;
    use crate::chatdb::fixture::{DM, Fixture, Said, now as millis};

    struct Setup {
        fixture: Fixture,
        journal: Journal,
        watcher: Watcher,
        seen: i64,
    }

    impl Setup {
        fn new() -> Self {
            let fixture = Fixture::new();
            fixture.say(Said { chat: 1, guid: "OLD", text: Some("old"), from: Some(1), date: millis() });
            let journal = Journal::open(Path::new(":memory:")).unwrap();
            let mut watcher = Watcher::new(fixture.open(), &journal).unwrap();
            watcher.tick(&journal, Instant::now()).unwrap();
            assert_eq!(journal.position().unwrap().1, 0, "what was there before is no news");
            Self { fixture, journal, watcher, seen: 0 }
        }

        fn say(&self, guid: &str, text: Option<&str>, from: Option<i64>, date: Millis) -> i64 {
            self.fixture.say(Said { chat: 1, guid, text, from, date })
        }

        /// The events since the last call, without the ones about chats.
        fn tick_at(&mut self, now: Instant) -> Vec<EventBody> {
            self.watcher.tick(&self.journal, now).unwrap();
            let frames = self.journal.after(self.seen, 100).unwrap().unwrap();
            self.seen = frames.last().map_or(self.seen, |frame| frame.seq.unwrap());
            let events = frames.iter().map(|f| serde_json::from_str::<petrel_proto::Event>(&f.json).unwrap().body);
            events.filter(|body| !matches!(body, EventBody::Chat { .. })).collect()
        }

        fn tick(&mut self) -> Vec<EventBody> {
            self.tick_at(Instant::now())
        }
    }

    #[test]
    fn a_message_that_was_held_back_is_announced_as_late() {
        let mut setup = Setup::new();
        setup.say("LATE", Some("sorry"), Some(1), millis() - 188_000);
        let events = setup.tick();
        let [EventBody::Message { message, late_ms: Some(late), send: None }] = &events[..] else {
            panic!("{events:?}")
        };
        assert_eq!(message.guid, "LATE");
        assert!((188_000..200_000).contains(late));
        assert!(setup.tick().is_empty());
    }

    #[test]
    fn nobody_goes_on_after_a_row_that_waits_for_its_chat() {
        let mut setup = Setup::new();
        let start = Instant::now();
        let old = setup.watcher.settled(start);
        let said = Said { chat: 1, guid: "CODE", text: Some("123456"), from: Some(1), date: millis() };
        let row = setup.fixture.row(&said);
        setup.say("NEXT", Some("hi"), Some(1), millis());
        setup.tick_at(start);
        assert_eq!((old, setup.watcher.settled(start)), (row - 1, row - 1));
        assert!(setup.fixture.open().after_row(old, row - 1, 9).unwrap().messages.is_empty());
        assert_eq!(setup.watcher.settled(start + PATIENCE), row + 1);
        setup.fixture.place(row, 1);
        setup.tick_at(start);
        assert_eq!(setup.watcher.settled(start), row + 1);
        let page = setup.fixture.open().after_row(old, row + 1, 9).unwrap();
        assert_eq!(page.messages.iter().map(|m| m.guid.as_str()).collect::<Vec<_>>(), ["CODE", "NEXT"]);
    }

    #[test]
    fn an_incomplete_row_waits_and_does_not_hold_up_the_next() {
        let mut setup = Setup::new();
        let start = Instant::now();
        setup.say("SLOW", None, Some(1), millis());
        setup.say("FAST", Some("hi"), Some(1), millis());
        let guids = |events: Vec<EventBody>| {
            events
                .iter()
                .map(|event| match event {
                    EventBody::Message { message, .. } => format!("new {}", message.guid),
                    EventBody::MessageChanged { message, .. } => format!("changed {}", message.guid),
                    EventBody::MessageRemoved { guid } => format!("removed {guid}"),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(guids(setup.tick_at(start)), ["new FAST"]);
        // A restart in between neither loses the slow one nor repeats the fast one.
        setup.watcher = Watcher::new(setup.fixture.open(), &setup.journal).unwrap();
        assert!(setup.tick_at(start).is_empty());
        assert_eq!(guids(setup.tick_at(start + PATIENCE)), ["new SLOW"]);
        setup.fixture.set(2, "text = 'there'");
        assert_eq!(guids(setup.tick()), ["changed SLOW"]);
        setup.fixture.db.execute("DELETE FROM chat_message_join WHERE message_id = 1", []).unwrap();
        assert_eq!(guids(setup.tick()), ["removed OLD"]);
        assert!(setup.tick().is_empty());
    }

    #[test]
    fn what_happened_while_it_was_off_is_announced_once() {
        let mut setup = Setup::new();
        setup.fixture.set(1, "date_edited = date + 5");
        setup.say("NEW", Some("hi"), Some(1), millis() - 600_000);
        setup.watcher = Watcher::new(setup.fixture.open(), &setup.journal).unwrap();
        let events = setup.tick();
        assert!(matches!(&events[..], [EventBody::Message { late_ms: None, .. }, EventBody::MessageChanged { .. }]));
        assert!(setup.tick().is_empty());
    }

    #[test]
    fn a_reaction_is_a_change_of_its_message() {
        let mut setup = Setup::new();
        setup.fixture.react("p:0/OLD", 2001, None, None, millis());
        let events = setup.tick();
        let [EventBody::MessageChanged { message, reaction: Some(change) }] = &events[..] else { panic!("{events:?}") };
        assert!(change.added && message.reactions == [change.reaction.clone()]);
    }

    #[test]
    fn two_equal_sends_get_a_row_each() {
        let mut setup = Setup::new();
        for id in ["1", "2"] {
            let message = NewMessage { id: id.into(), text: Some("ok".into()), ..NewMessage::default() };
            setup.journal.accept(id, &Order::Chat { chat: DM.into(), message }).unwrap();
            let job = setup.journal.next_queued().unwrap().unwrap();
            setup.journal.hand_over(&job, 1).unwrap();
        }
        setup.say("A", Some("ok"), None, millis());
        let events = setup.tick();
        assert!(events.iter().any(|event| matches!(event, EventBody::Message { send: Some(id), .. } if id == "1")));
        let state = |id| setup.journal.send(id).unwrap().unwrap().state;
        assert!(matches!(state("1"), SendState::Sent { message } if message.guid == "A"));
        assert_eq!(state("2"), SendState::Handed);
        setup.say("B", Some("ok"), None, millis());
        setup.tick();
        let state = |id| setup.journal.send(id).unwrap().unwrap().state;
        assert!(matches!(state("2"), SendState::Sent { message } if message.guid == "B"));
    }

    #[test]
    fn a_chat_is_news_when_it_was_read() {
        let mut setup = Setup::new();
        setup.fixture.db.execute("UPDATE chat SET last_read_message_timestamp = 9e18 WHERE ROWID = 1", []).unwrap();
        setup.tick();
        let frames = setup.journal.after(0, 10).unwrap().unwrap();
        let [frame] = &frames[..] else { panic!("{frames:?}") };
        let EventBody::Chat { chat } = serde_json::from_str::<petrel_proto::Event>(&frame.json).unwrap().body else {
            panic!()
        };
        assert_eq!((chat.guid.as_str(), chat.unread, chat.last_message.unwrap().guid), (DM, 0, "OLD".into()));
    }

    #[test]
    fn a_replaced_database_is_noticed_whether_it_is_larger_or_smaller() {
        let setup = Setup::new();
        let epoch = setup.journal.position().unwrap().0;
        assert!(setup.watcher.is_current());
        let other = Fixture::new();
        for n in 0..5 {
            let guid = format!("OTHER-{n}");
            other.say(Said { chat: 1, guid: &guid, text: Some("x"), from: Some(1), date: millis() });
        }
        Watcher::new(other.open(), &setup.journal).unwrap();
        let larger = setup.journal.position().unwrap().0;
        assert_ne!(larger, epoch);
        // Deleting the newest message is no replacement.
        other.db.execute("DELETE FROM message WHERE ROWID = 5", []).unwrap();
        Watcher::new(other.open(), &setup.journal).unwrap();
        assert_eq!(setup.journal.position().unwrap().0, larger);
        Watcher::new(setup.fixture.open(), &setup.journal).unwrap();
        assert_ne!(setup.journal.position().unwrap().0, larger);
        std::fs::rename(other.path(), setup.fixture.path()).unwrap();
        assert!(!setup.watcher.is_current());
    }

    #[test]
    fn an_event_names_its_send_also_when_the_send_was_confirmed_first() {
        let mut setup = Setup::new();
        let message = NewMessage { id: "1".into(), text: Some("ok".into()), ..NewMessage::default() };
        setup.journal.accept("1", &Order::Chat { chat: DM.into(), message }).unwrap();
        let job = setup.journal.next_queued().unwrap().unwrap();
        setup.journal.hand_over(&job, 1).unwrap();
        setup.say("A", Some("ok"), None, millis());
        setup.watcher.confirm(&setup.journal).unwrap();
        let events = setup.tick();
        assert!(events.iter().any(|event| matches!(event, EventBody::Message { send: Some(id), .. } if id == "1")));
    }

    #[test]
    fn a_send_is_found_whatever_messages_did_to_its_text_and_address() {
        let mut setup = Setup::new();
        let order = Order::New { addresses: vec!["Ben@Example.com".into()], text: "a\0\r\nb ".into() };
        setup.journal.accept("1", &order).unwrap();
        let job = setup.journal.next_queued().unwrap().unwrap();
        setup.journal.hand_over(&job, 1).unwrap();
        let sql = "INSERT INTO chat (ROWID, guid, style, chat_identifier) VALUES (3, 'any;-;ben@example.com', 45, 'b')";
        setup.fixture.db.execute(sql, []).unwrap();
        setup.fixture.say(Said { chat: 3, guid: "A", text: Some("a\nb"), from: None, date: millis() });
        setup.tick();
        assert!(matches!(setup.journal.send("1").unwrap().unwrap().state, SendState::Sent { .. }));
    }

    #[test]
    fn a_file_is_found_when_its_name_is_written_another_way() {
        let mut setup = Setup::new();
        let message = NewMessage { id: "1".into(), name: Some("f\u{fc}r.png".into()), ..NewMessage::default() };
        setup.journal.accept("1", &Order::Chat { chat: DM.into(), message }).unwrap();
        let job = setup.journal.next_queued().unwrap().unwrap();
        setup.journal.hand_over(&job, 1).unwrap();
        let row = setup.say("A", Some("\u{fffc}"), None, millis());
        setup.fixture.attach(row, "F", "fu\u{308}r.png", "image/png", Some(b"x"));
        setup.tick();
        assert!(matches!(setup.journal.send("1").unwrap().unwrap().state, SendState::Sent { .. }));
    }

    #[test]
    fn a_send_is_only_given_up_a_minute_after_messages_was_asked() {
        let mut setup = Setup::new();
        let message = NewMessage { id: "1".into(), text: Some("ok".into()), ..NewMessage::default() };
        setup.journal.accept("1", &Order::Chat { chat: DM.into(), message }).unwrap();
        let job = setup.journal.next_queued().unwrap().unwrap();
        setup.journal.hand_over(&job, 1).unwrap();
        setup.tick();
        assert_eq!(setup.journal.handed().unwrap()[0].handed_at, None);
        setup.journal.handed_over(&job).unwrap();
        assert!(setup.journal.handed().unwrap()[0].handed_at.is_some());
    }

    #[test]
    fn a_row_that_is_no_text_stops_nothing() {
        let mut setup = Setup::new();
        setup.say("BAD", Some("x"), Some(1), millis());
        setup.fixture.set(2, "text = CAST(x'6869ff' AS TEXT)");
        setup.say("WORSE", Some("x"), Some(1), millis());
        setup.fixture.set(3, "date_read = 'soon'");
        setup.say("GOOD", Some("x"), Some(1), millis());
        let guids: Vec<_> = setup
            .tick()
            .into_iter()
            .filter_map(|event| match event {
                EventBody::Message { message, .. } => Some((message.guid.clone(), message.text())),
                _ => None,
            })
            .collect();
        assert_eq!(guids, [("BAD".into(), "hi\u{fffd}".into()), ("GOOD".into(), "x".into())]);
        assert!(setup.tick().is_empty());
        assert_eq!(
            setup
                .fixture
                .open()
                .search(&crate::chatdb::Search { limit: 9, ..Default::default() })
                .unwrap()
                .messages
                .len(),
            3
        );
    }

    #[test]
    fn what_gets_its_chat_late_or_was_sent_later_is_a_new_message() {
        let mut setup = Setup::new();
        let start = Instant::now();
        let said = Said { chat: 1, guid: "LOST", text: Some("x"), from: Some(1), date: millis() };
        let lost = setup.fixture.row(&said);
        let later = setup.say("LATER", Some("y"), None, millis() + 900_000);
        setup.fixture.set(later, "schedule_type = 2, is_sent = 0");
        assert!(setup.tick_at(start).is_empty());
        assert!(setup.tick_at(start + PLACE_PATIENCE).is_empty());
        setup.fixture.place(lost, 1);
        assert!(matches!(&setup.tick()[..], [EventBody::Message { message, .. }] if message.guid == "LOST"));
        setup.fixture.set(later, "is_sent = 1, date = date - 1000000000000");
        assert!(matches!(&setup.tick()[..], [EventBody::Message { message, .. }] if message.guid == "LATER"));
        assert!(setup.tick().is_empty());
    }
}
