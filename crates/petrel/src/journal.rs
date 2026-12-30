//! Petrel's own database: what happened, in order, and what it still has to do.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use petrel_proto::{Event, EventBody, Millis, NewMessage, Reached, Scheduled, Send, SendState, Seq, Webhook};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::chatdb::Known;

/// How many events a client can have missed and still catch up.
const KEPT: i64 = 20_000;
/// How long a finished send is remembered, and a repeat of it recognised.
const SENDS_KEPT: Millis = 30 * 24 * 3_600_000;

pub type Result<T> = rusqlite::Result<T>;

/// The name of a frame that is no event: what clients know is not true any more.
pub const OVER: &str = "over";

/// An event as it goes out.
#[derive(Clone, Debug)]
pub struct Frame {
    pub seq: Option<Seq>,
    pub name: &'static str,
    pub json: Arc<str>,
}

/// What a send is to do. It is compared to tell a repeated request from a reused id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    Chat {
        chat: String,
        message: NewMessage,
    },
    /// To one address, or to a new group.
    New {
        addresses: Vec<String>,
        text: String,
    },
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: String,
    pub order: Order,
    /// When Messages had been asked. None while it is being asked.
    pub handed_at: Option<Millis>,
    /// The newest row before it was handed over: its own comes after.
    pub after_row: i64,
}

#[derive(Debug, PartialEq)]
pub enum Accepted {
    New,
    Repeated(Box<Send>),
    Conflict,
}

#[derive(Clone, Debug)]
pub struct Hook {
    pub webhook: Webhook,
    pub secret: String,
    pub done: Seq,
}

/// Where the watcher is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Watched {
    pub last_row: i64,
    /// Rows after `last_row` that were announced while an earlier one was not complete.
    pub ahead: BTreeSet<i64>,
    pub rows: BTreeMap<i64, Known>,
    pub chats: HashMap<String, i64>,
}

#[derive(Debug, Default)]
pub struct WatchedChange {
    pub last_row: i64,
    pub ahead: BTreeSet<i64>,
    pub rows: Vec<(i64, Known)>,
    pub removed_rows: Vec<i64>,
    pub chats: Vec<(String, i64)>,
    pub removed_chats: Vec<String>,
}

pub struct Journal {
    db: Mutex<Connection>,
    frames: broadcast::Sender<Frame>,
}

pub fn now() -> Millis {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as Millis)
}

impl Journal {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.pragma_update(None, "journal_mode", "wal")?;
        // What was sent or told to a client may not be forgotten when the power goes. On a Mac only
        // `fullfsync` gets it past the cache of the disk.
        db.pragma_update(None, "synchronous", "full")?;
        db.pragma_update(None, "fullfsync", true)?;
        db.pragma_update(None, "checkpoint_fullfsync", true)?;
        db.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS events (seq INTEGER PRIMARY KEY, type TEXT NOT NULL, json TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS rows (row INTEGER PRIMARY KEY, guid TEXT NOT NULL, digest INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS chats (guid TEXT PRIMARY KEY, digest INTEGER NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS sends (
                 number INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, job TEXT NOT NULL, send TEXT NOT NULL,
                 state TEXT NOT NULL, created INTEGER NOT NULL, handed_at INTEGER,
                 after_row INTEGER NOT NULL DEFAULT 0, message TEXT UNIQUE);
             CREATE INDEX IF NOT EXISTS open_sends ON sends (state) WHERE state IN ('queued', 'handed');
             CREATE TABLE IF NOT EXISTS scheduled (
                 id TEXT PRIMARY KEY, chat TEXT NOT NULL, text TEXT NOT NULL, at INTEGER NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS reads (chat TEXT PRIMARY KEY, until INTEGER NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS webhooks (
                 id TEXT PRIMARY KEY, url TEXT NOT NULL, events TEXT NOT NULL, secret TEXT NOT NULL,
                 done INTEGER NOT NULL) WITHOUT ROWID;
             COMMIT;",
        )?;
        let journal = Self { db: Mutex::new(db), frames: broadcast::channel(4096).0 };
        let epoch = uuid::Uuid::new_v4().to_string();
        journal.lock().execute("INSERT OR IGNORE INTO meta VALUES ('epoch', ?1)", [epoch])?;
        // Petrel stopped while it handed these over.
        let sql = "UPDATE sends SET handed_at = ?1 WHERE state = 'handed' AND handed_at IS NULL";
        journal.lock().execute(sql, [now()])?;
        Ok(journal)
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // Every write is a transaction, so a panic in another thread left nothing half done.
        self.db.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Frame> {
        self.frames.subscribe()
    }

    // Events

    /// Writes the events together with what `also` writes, and sends them out in order. When `also` says
    /// that it does not apply any more, nothing happens.
    fn record(&self, bodies: Vec<EventBody>, also: impl FnOnce(&Transaction) -> Result<bool>) -> Result<bool> {
        let mut db = self.lock();
        let transaction = db.transaction()?;
        if !also(&transaction)? {
            return Ok(false);
        }
        let mut seq = last_seq(&transaction)?;
        let mut frames = Vec::with_capacity(bodies.len());
        for body in bodies {
            seq += 1;
            let name = body.name();
            let json = to_json(&Event { seq: Some(seq), body });
            transaction
                .prepare_cached("INSERT INTO events (seq, type, json) VALUES (?1, ?2, ?3)")?
                .execute(params![seq, name, json])?;
            frames.push(Frame { seq: Some(seq), name, json: json.into() });
        }
        if !frames.is_empty() {
            transaction.prepare_cached("DELETE FROM events WHERE seq <= ?1")?.execute([seq - KEPT])?;
            // Survives an empty table, so a number is never used twice.
            transaction.prepare_cached("INSERT OR REPLACE INTO meta VALUES ('seq', ?1)")?.execute([seq])?;
        }
        transaction.commit()?;
        // Under the lock, so that two writers cannot send theirs in the other order.
        for frame in frames {
            let _ = self.frames.send(frame);
        }
        Ok(true)
    }

    pub fn publish(&self, body: EventBody) -> Result<()> {
        self.record(vec![body], |_| Ok(true)).map(drop)
    }

    /// Goes to who is connected now and is not kept.
    pub fn announce(&self, body: EventBody) {
        let name = body.name();
        let _ = self.frames.send(Frame { seq: None, name, json: to_json(&Event { seq: None, body }).into() });
    }

    pub fn position(&self) -> Result<(String, Seq)> {
        let db = self.lock();
        Ok((db.query_row("SELECT value FROM meta WHERE key = 'epoch'", [], |row| row.get(0))?, last_seq(&db)?))
    }

    /// The first `limit` events after `seq`, or None when some of them are gone.
    pub fn after(&self, seq: Seq, limit: u32) -> Result<Option<Vec<Frame>>> {
        let db = self.lock();
        let last = last_seq(&db)?;
        let first: Option<Seq> = db.query_row("SELECT min(seq) FROM events", [], |row| row.get(0))?;
        if seq > last || seq + 1 < first.unwrap_or(last + 1) {
            return Ok(None);
        }
        let mut statement =
            db.prepare_cached("SELECT seq, type, json FROM events WHERE seq > ?1 ORDER BY seq LIMIT ?2")?;
        let frames = statement.query_map([seq, limit.into()], |row| {
            let json: String = row.get(2)?;
            Ok(Frame { seq: row.get(0)?, name: name(row.get_ref(1)?.as_str()?), json: json.into() })
        })?;
        frames.collect::<Result<_>>().map(Some)
    }

    // The watcher

    /// None before the first run.
    pub fn watched(&self) -> Result<Option<Watched>> {
        let db = self.lock();
        let sql = "SELECT value FROM meta WHERE key = ?1";
        let Some(last_row) = db.query_row(sql, ["last_row"], |row| row.get(0)).optional()? else { return Ok(None) };
        let ahead: Option<String> = db.query_row(sql, ["ahead"], |row| row.get(0)).optional()?;
        let mut rows = db.prepare("SELECT row, guid, digest FROM rows")?;
        let mut chats = db.prepare("SELECT guid, digest FROM chats")?;
        Ok(Some(Watched {
            last_row,
            ahead: ahead.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default(),
            rows: rows
                .query_map([], |row| Ok((row.get(0)?, Known { guid: row.get(1)?, digest: row.get(2)? })))?
                .collect::<Result<_>>()?,
            chats: chats.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<_>>()?,
        }))
    }

    pub fn watch(&self, change: &WatchedChange, events: Vec<EventBody>) -> Result<()> {
        self.record(events, |db| {
            let mut meta = db.prepare_cached("INSERT OR REPLACE INTO meta VALUES (?1, ?2)")?;
            meta.execute(params!["last_row", change.last_row])?;
            meta.execute(params!["ahead", to_json(&change.ahead)])?;
            let mut row = db.prepare_cached("INSERT OR REPLACE INTO rows VALUES (?1, ?2, ?3)")?;
            for (id, known) in &change.rows {
                row.execute(params![id, known.guid, known.digest])?;
            }
            for id in &change.removed_rows {
                db.prepare_cached("DELETE FROM rows WHERE row = ?1")?.execute([id])?;
            }
            for (guid, digest) in &change.chats {
                db.prepare_cached("INSERT OR REPLACE INTO chats VALUES (?1, ?2)")?.execute(params![guid, digest])?;
            }
            for guid in &change.removed_chats {
                db.prepare_cached("DELETE FROM chats WHERE guid = ?1")?.execute([guid])?;
            }
            Ok(true)
        })
        .map(drop)
    }

    /// Forgets everything about the Messages database, for when it was replaced by another one.
    pub fn start_over(&self) -> Result<()> {
        let mut db = self.lock();
        let transaction = db.transaction()?;
        transaction.execute_batch(
            "DELETE FROM events; DELETE FROM rows; DELETE FROM chats; DELETE FROM meta WHERE key IN ('last_row', 'ahead');",
        )?;
        transaction.execute("UPDATE meta SET value = ?1 WHERE key = 'epoch'", [uuid::Uuid::new_v4().to_string()])?;
        transaction.commit()?;
        let _ = self.frames.send(Frame { seq: None, name: OVER, json: "".into() });
        Ok(())
    }

    // Sends

    pub fn accept(&self, id: &str, order: &Order) -> Result<Accepted> {
        let mut db = self.lock();
        let transaction = db.transaction()?;
        // It is to be sent later, and would then find its id taken.
        let sql = "SELECT EXISTS (SELECT 1 FROM scheduled WHERE id = ?1)";
        if transaction.query_row(sql, [id], |row| row.get(0))? {
            return Ok(Accepted::Conflict);
        }
        let accepted = accept(&transaction, id, order)?;
        transaction.commit()?;
        Ok(accepted)
    }

    pub fn send(&self, id: &str) -> Result<Option<Send>> {
        let sql = "SELECT send FROM sends WHERE id = ?1";
        let json: Option<String> = self.lock().query_row(sql, [id], |row| row.get(0)).optional()?;
        Ok(json.and_then(|json| serde_json::from_str(&json).ok()))
    }

    /// Makes sure that nothing is sent under this id any more. A request that comes later finds it failed.
    pub fn close(&self, id: &str) -> Result<Send> {
        let state = not_sent("it was given up before it was sent");
        let send = Send { id: id.to_owned(), chat: None, state: state.clone() };
        // `null` is no order: whatever comes under this id gets this answer. It takes the id first, so a
        // request that comes now is either known below or too late.
        let sql = "INSERT OR IGNORE INTO sends (id, job, send, state, created) VALUES (?1, 'null', ?2, 'failed', ?3)";
        self.lock().execute(sql, params![id, to_json(&send), now()])?;
        let queued = "SELECT id, job, handed_at, after_row FROM sends WHERE state = 'queued' AND id = ?1";
        let queued = self.lock().query_row(queued, [id], job).optional()?;
        if let Some(job) = queued {
            self.set_state(&job, "queued", state, None)?;
        }
        Ok(self.send(id)?.unwrap_or(send))
    }

    pub fn next_queued(&self) -> Result<Option<Job>> {
        let sql = "SELECT id, job, handed_at, after_row FROM sends WHERE state = 'queued' ORDER BY number LIMIT 1";
        self.lock().query_row(sql, [], job).optional()
    }

    pub fn handed(&self) -> Result<Vec<Job>> {
        let db = self.lock();
        let mut statement = db
            .prepare_cached("SELECT id, job, handed_at, after_row FROM sends WHERE state = 'handed' ORDER BY number")?;
        statement.query_map([], job)?.collect()
    }

    /// Comes before Messages is asked. False when the send was given up meanwhile.
    pub fn hand_over(&self, job: &Job, after_row: i64) -> Result<bool> {
        self.set_state(job, "queued", SendState::Handed, Some(after_row))
    }

    /// Messages was asked, so from now on its row can be expected.
    pub fn handed_over(&self, job: &Job) -> Result<()> {
        self.lock().execute("UPDATE sends SET handed_at = ?2 WHERE id = ?1", params![job.id, now()]).map(drop)
    }

    pub fn finish(&self, job: &Job, state: SendState) -> Result<()> {
        self.set_state(job, "handed", state, None).map(drop)
    }

    /// Does nothing when the send is not in the state `from` any more.
    fn set_state(&self, job: &Job, from: &str, state: SendState, after_row: Option<i64>) -> Result<bool> {
        let chat = match (&state, &job.order) {
            (SendState::Sent { message }, _) => Some(message.chat.clone()),
            (_, Order::Chat { chat, .. }) => Some(chat.clone()),
            _ => None,
        };
        let (name, message) = match &state {
            SendState::Queued => ("queued", None),
            SendState::Handed => ("handed", None),
            SendState::Sent { message } => ("sent", Some(message.guid.clone())),
            SendState::Failed { .. } => ("failed", None),
        };
        let send = Send { id: job.id.clone(), chat, state };
        let json = to_json(&send);
        self.record(vec![EventBody::Send { send }], |db| {
            let changed = db.execute(
                "UPDATE sends SET send = ?2, state = ?3, message = ?4, after_row = ifnull(?5, after_row) \
                 WHERE id = ?1 AND state = ?6",
                params![job.id, json, name, message, after_row, from],
            )?;
            Ok(changed > 0)
        })
    }

    /// Whether another send has this message as its own.
    pub fn is_claimed(&self, message: &str) -> Result<bool> {
        self.lock().query_row("SELECT EXISTS (SELECT 1 FROM sends WHERE message = ?1)", [message], |row| row.get(0))
    }

    /// The send that has this message as its own.
    pub fn sender_of(&self, message: &str) -> Result<Option<String>> {
        self.lock().query_row("SELECT id FROM sends WHERE message = ?1", [message], |row| row.get(0)).optional()
    }

    pub fn forget_old_sends(&self) -> Result<()> {
        let sql = "DELETE FROM sends WHERE created < ?1 AND state IN ('sent', 'failed')";
        self.lock().execute(sql, [now() - SENDS_KEPT]).map(drop)
    }

    // Later

    pub fn schedule(&self, entry: &Scheduled) -> Result<bool> {
        if self.send(&entry.id)?.is_some() {
            return Ok(false);
        }
        let sql = "INSERT INTO scheduled VALUES (?1, ?2, ?3, ?4) ON CONFLICT (id) DO UPDATE SET \
                   chat = excluded.chat, text = excluded.text, at = excluded.at";
        self.record(vec![EventBody::Scheduled], |db| {
            db.execute(sql, params![entry.id, entry.chat, entry.text, entry.at])?;
            Ok(true)
        })?;
        Ok(true)
    }

    pub fn scheduled(&self) -> Result<Vec<Scheduled>> {
        let db = self.lock();
        let mut statement = db.prepare_cached("SELECT id, chat, text, at FROM scheduled ORDER BY at, id")?;
        statement
            .query_map([], |row| {
                Ok(Scheduled { id: row.get(0)?, chat: row.get(1)?, text: row.get(2)?, at: row.get(3)? })
            })?
            .collect()
    }

    pub fn unschedule(&self, id: &str) -> Result<bool> {
        let removed = self.lock().execute("DELETE FROM scheduled WHERE id = ?1", [id])? > 0;
        if removed {
            self.publish(EventBody::Scheduled)?;
        }
        Ok(removed)
    }

    /// Turns what is due into sends, in one step: a crash neither loses one nor sends it twice.
    pub fn send_due(&self, now: Millis) -> Result<usize> {
        let mut db = self.lock();
        let transaction = db.transaction()?;
        let due: Vec<(String, String, String)> = transaction
            .prepare_cached("SELECT id, chat, text FROM scheduled WHERE at <= ?1 ORDER BY at, id")?
            .query_map([now], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<_>>()?;
        for (id, chat, text) in &due {
            let message = NewMessage { id: id.clone(), text: Some(text.clone()), ..NewMessage::default() };
            accept(&transaction, id, &Order::Chat { chat: chat.clone(), message })?;
            transaction.execute("DELETE FROM scheduled WHERE id = ?1", [id])?;
        }
        transaction.commit()?;
        drop(db);
        if !due.is_empty() {
            self.publish(EventBody::Scheduled)?;
        }
        Ok(due.len())
    }

    // Chats that are still to be marked read

    /// `until` is the date of the last message the reader saw.
    pub fn want_read(&self, chat: &str, until: Millis) -> Result<()> {
        self.lock().execute("INSERT OR REPLACE INTO reads VALUES (?1, ?2)", params![chat, until]).map(drop)
    }

    pub fn wanted_reads(&self) -> Result<Vec<(String, Millis)>> {
        let db = self.lock();
        let mut statement = db.prepare_cached("SELECT chat, until FROM reads ORDER BY chat")?;
        statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
    }

    /// Without `until` whatever waits for the chat, with it only what was asked up to then.
    pub fn forget_read(&self, chat: &str, until: Option<Millis>) -> Result<()> {
        let sql = "DELETE FROM reads WHERE chat = ?1 AND (?2 IS NULL OR until = ?2)";
        self.lock().execute(sql, params![chat, until]).map(drop)
    }

    // Webhooks

    pub fn add_webhook(&self, webhook: &Webhook, secret: &str) -> Result<()> {
        let db = self.lock();
        let done = last_seq(&db)?;
        db.execute(
            "INSERT INTO webhooks VALUES (?1, ?2, ?3, ?4, ?5)",
            params![webhook.id, webhook.url, to_json(&webhook.events), secret, done],
        )
        .map(drop)
    }

    pub fn webhooks(&self) -> Result<Vec<Hook>> {
        let db = self.lock();
        let mut statement = db.prepare_cached("SELECT id, url, events, secret, done FROM webhooks ORDER BY id")?;
        statement
            .query_map([], |row| {
                let events = serde_json::from_str(row.get_ref(2)?.as_str()?).unwrap_or_default();
                let webhook = Webhook { id: row.get(0)?, url: row.get(1)?, events };
                Ok(Hook { webhook, secret: row.get(3)?, done: row.get(4)? })
            })?
            .collect()
    }

    pub fn webhook_done(&self, id: &str, seq: Seq) -> Result<()> {
        self.lock().execute("UPDATE webhooks SET done = ?2 WHERE id = ?1", params![id, seq]).map(drop)
    }

    pub fn remove_webhook(&self, id: &str) -> Result<bool> {
        Ok(self.lock().execute("DELETE FROM webhooks WHERE id = ?1", [id])? > 0)
    }
}

fn accept(db: &Transaction, id: &str, order: &Order) -> Result<Accepted> {
    let known: Option<(String, String)> = db
        .query_row("SELECT job, send FROM sends WHERE id = ?1", [id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    if let Some((job, send)) = known {
        return Ok(match (serde_json::from_str::<Option<Order>>(&job), serde_json::from_str(&send)) {
            (Ok(None), Ok(send)) => Accepted::Repeated(Box::new(send)),
            (Ok(Some(known)), Ok(send)) if known == *order => Accepted::Repeated(Box::new(send)),
            _ => Accepted::Conflict,
        });
    }
    let chat = match order {
        Order::Chat { chat, .. } => Some(chat.clone()),
        Order::New { .. } => None,
    };
    let send = Send { id: id.to_owned(), chat, state: SendState::Queued };
    db.execute(
        "INSERT INTO sends (id, job, send, state, created) VALUES (?1, ?2, ?3, 'queued', ?4)",
        params![id, to_json(order), to_json(&send), now()],
    )?;
    Ok(Accepted::New)
}

fn job(row: &Row) -> Result<Job> {
    let order = serde_json::from_str(row.get_ref(1)?.as_str()?)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(error)))?;
    Ok(Job { id: row.get(0)?, order, handed_at: row.get(2)?, after_row: row.get(3)? })
}

fn last_seq(db: &Connection) -> Result<Seq> {
    db.query_row("SELECT ifnull((SELECT value FROM meta WHERE key = 'seq'), 0)", [], |row| row.get(0))
}

fn to_json(value: &impl Serialize) -> String {
    // Only maps with keys that are no strings fail, and there are none in these types.
    serde_json::to_string(value).expect("a wire type is JSON")
}

fn name(stored: &str) -> &'static str {
    ["message", "message_changed", "message_removed", "chat", "chat_removed", "contacts", "scheduled", "send"]
        .into_iter()
        .find(|name| *name == stored)
        .unwrap_or("unknown")
}

pub fn not_sent(reason: impl Into<String>) -> SendState {
    SendState::Failed { reached: Reached::No, reason: reason.into() }
}

pub fn maybe_sent(reason: impl Into<String>) -> SendState {
    SendState::Failed { reached: Reached::Unknown, reason: reason.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(text: &str) -> Order {
        let message = NewMessage { id: "1".into(), text: Some(text.into()), ..NewMessage::default() };
        Order::Chat { chat: "c".into(), message }
    }

    #[test]
    fn a_repeated_send_gets_the_first_one_and_another_text_is_a_conflict() {
        let journal = Journal::open(Path::new(":memory:")).unwrap();
        assert_eq!(journal.accept("1", &order("hi")).unwrap(), Accepted::New);
        assert!(matches!(journal.accept("1", &order("hi")).unwrap(), Accepted::Repeated(_)));
        assert_eq!(journal.accept("1", &order("ho")).unwrap(), Accepted::Conflict);
        let job = journal.next_queued().unwrap().unwrap();
        assert!(journal.hand_over(&job, 7).unwrap());
        assert!(!journal.hand_over(&job, 8).unwrap(), "it is handed over once");
        assert!(journal.next_queued().unwrap().is_none());
        assert_eq!(journal.handed().unwrap()[0].after_row, 7);
        journal.finish(&job, maybe_sent("crash")).unwrap();
        assert!(journal.handed().unwrap().is_empty());
        let Accepted::Repeated(send) = journal.accept("1", &order("hi")).unwrap() else { panic!() };
        assert_eq!(send.state, maybe_sent("crash"));
    }

    #[test]
    fn a_send_that_was_given_up_is_not_sent_when_it_arrives_after_all() {
        let journal = Journal::open(Path::new(":memory:")).unwrap();
        assert!(matches!(journal.close("1").unwrap().state, SendState::Failed { reached: Reached::No, .. }));
        let Accepted::Repeated(send) = journal.accept("1", &order("hi")).unwrap() else { panic!() };
        assert!(matches!(send.state, SendState::Failed { reached: Reached::No, .. }));
        assert!(journal.next_queued().unwrap().is_none());
        journal.accept("2", &order("hi")).unwrap();
        let job = journal.next_queued().unwrap().unwrap();
        assert!(matches!(journal.close("2").unwrap().state, SendState::Failed { reached: Reached::No, .. }));
        assert!(!journal.hand_over(&job, 1).unwrap(), "the outbox had it in its hands already");
        journal.accept("3", &order("hi")).unwrap();
        let job = journal.next_queued().unwrap().unwrap();
        journal.hand_over(&job, 1).unwrap();
        assert_eq!(journal.close("3").unwrap().state, SendState::Handed, "too late");
    }

    #[test]
    fn a_send_that_arrives_while_it_is_given_up_is_not_sent() {
        let journal = Journal::open(Path::new(":memory:")).unwrap();
        std::thread::scope(|scope| {
            for n in 0..500 {
                let id = n.to_string();
                let accepted = scope.spawn({
                    let (journal, id) = (&journal, id.clone());
                    move || journal.accept(&id, &order("hi")).unwrap()
                });
                let closed = journal.close(&id).unwrap().state;
                accepted.join().unwrap();
                assert!(matches!(closed, SendState::Failed { reached: Reached::No, .. }), "{closed:?}");
            }
        });
        assert!(journal.next_queued().unwrap().is_none());
    }

    #[test]
    fn events_are_numbered_and_what_is_gone_is_not_resumed() {
        let journal = Journal::open(Path::new(":memory:")).unwrap();
        let mut live = journal.subscribe();
        for _ in 0..3 {
            journal.publish(EventBody::Contacts).unwrap();
        }
        assert_eq!(&*live.try_recv().unwrap().json, r#"{"seq":1,"type":"contacts"}"#);
        let numbers =
            |seq| journal.after(seq, 10).unwrap().map(|f| f.iter().map(|f| f.seq.unwrap()).collect::<Vec<_>>());
        assert_eq!(numbers(1), Some(vec![2, 3]));
        assert_eq!(numbers(3), Some(vec![]));
        assert_eq!(numbers(4), None, "a number from another journal");
        journal.lock().execute("DELETE FROM events WHERE seq <= 2", []).unwrap();
        assert_eq!((numbers(1), numbers(2)), (None, Some(vec![3])));
        journal.lock().execute("DELETE FROM events", []).unwrap();
        journal.publish(EventBody::Contacts).unwrap();
        assert_eq!(journal.position().unwrap().1, 4);
    }

    #[test]
    fn a_scheduled_message_becomes_one_send() {
        let journal = Journal::open(Path::new(":memory:")).unwrap();
        let entry = Scheduled { id: "s".into(), chat: "c".into(), text: "later".into(), at: 100 };
        assert!(journal.schedule(&entry).unwrap());
        assert_eq!(journal.accept("s", &order("hi")).unwrap(), Accepted::Conflict, "its id is taken");
        assert_eq!(journal.send_due(99).unwrap(), 0);
        assert_eq!((journal.send_due(100).unwrap(), journal.send_due(100).unwrap()), (1, 0));
        assert_eq!(journal.next_queued().unwrap().unwrap().id, "s");
        assert!(!journal.schedule(&entry).unwrap(), "it was sent already");
    }
}
