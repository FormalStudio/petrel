//! A database like the one of macOS 27, with people and messages that do not exist.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use petrel_proto::Millis;
use rusqlite::{Connection, params};

use super::{ChatDb, to_apple};

pub const ANA: &str = "+15555550100";
pub const BEN: &str = "ben@example.com";
pub const DM: &str = "any;-;+15555550100";
pub const GROUP: &str = "any;+;chat1";

pub fn blob(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/fixtures/{name}.typedstream", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

pub struct Fixture {
    pub db: Connection,
    pub dir: PathBuf,
}

pub struct Said<'a> {
    pub chat: i64,
    pub guid: &'a str,
    pub text: Option<&'a str>,
    /// The row of who said it, None for the owner.
    pub from: Option<i64>,
    pub date: Millis,
}

impl Fixture {
    /// Ana and Ben, a conversation with Ana and a group of both.
    pub fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("petrel-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Connection::open(dir.join("chat.db")).unwrap();
        db.pragma_update(None, "journal_mode", "wal").unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/macos27.sql")).unwrap();
        db.execute_batch(
            "INSERT INTO handle (ROWID, id, service) VALUES (1, '+15555550100', 'iMessage'), (2, 'ben@example.com', 'iMessage');
             INSERT INTO chat (ROWID, guid, style, chat_identifier, service_name, account_login) VALUES
                 (1, 'any;-;+15555550100', 45, '+15555550100', 'iMessage', 'E:me@example.com');
             INSERT INTO chat (ROWID, guid, style, chat_identifier, service_name, display_name, group_id, account_login) VALUES
                 (2, 'any;+;chat1', 43, 'chat1', 'iMessage', 'Friends', 'G-1', 'E:me@example.com');
             INSERT INTO chat_handle_join (chat_id, handle_id) VALUES (1, 1), (2, 1), (2, 2);",
        )
        .unwrap();
        Self { db, dir }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join("chat.db")
    }

    pub fn open(&self) -> ChatDb {
        ChatDb::open(&self.path(), &self.dir).unwrap()
    }

    pub fn say(&self, said: Said) -> i64 {
        let row = self.row(&said);
        self.place(row, said.chat);
        row
    }

    /// Only the row in the message table, the way Messages starts.
    pub fn row(&self, said: &Said) -> i64 {
        self.db
            .execute(
                "INSERT INTO message (guid, text, handle_id, is_from_me, date, service, is_finished, part_count) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 'iMessage', 1, 1)",
                params![said.guid, said.text, said.from.unwrap_or(0), said.from.is_none(), to_apple(said.date)],
            )
            .unwrap();
        self.db.last_insert_rowid()
    }

    pub fn place(&self, row: i64, chat: i64) {
        let sql = "INSERT INTO chat_message_join (chat_id, message_id, message_date) SELECT ?1, ROWID, date FROM message WHERE ROWID = ?2";
        self.db.execute(sql, [chat, row]).unwrap();
    }

    pub fn react(&self, target: &str, kind: i64, from: Option<i64>, emoji: Option<&str>, date: Millis) -> i64 {
        let guid = uuid::Uuid::new_v4().to_string();
        let row = self.say(Said { chat: 1, guid: &guid, text: Some("Loved it"), from, date });
        let sql = "UPDATE message SET associated_message_guid = ?1, associated_message_type = ?2, associated_message_emoji = ?3 WHERE ROWID = ?4";
        self.db.execute(sql, params![target, kind, emoji, row]).unwrap();
        row
    }

    pub fn attach(&self, message: i64, guid: &str, name: &str, mime: &str, contents: Option<&[u8]>) {
        if let Some(contents) = contents {
            std::fs::write(self.dir.join(name), contents).unwrap();
        }
        let bytes = contents.map_or(0, <[u8]>::len) as i64;
        self.db
            .execute(
                "INSERT INTO attachment (guid, original_guid, filename, transfer_name, mime_type, total_bytes, transfer_state) \
                 VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6)",
                params![guid, format!("~/{name}"), name, mime, bytes, if contents.is_some() { 5 } else { 1 }],
            )
            .unwrap();
        self.db
            .execute(
                "INSERT INTO message_attachment_join (message_id, attachment_id) VALUES (?1, last_insert_rowid())",
                [message],
            )
            .unwrap();
        self.db.execute("UPDATE message SET cache_has_attachments = 1 WHERE ROWID = ?1", [message]).unwrap();
    }

    pub fn set(&self, row: i64, assignment: &str) {
        self.db.execute(&format!("UPDATE message SET {assignment} WHERE ROWID = ?1"), [row]).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(Path::new(&self.dir));
    }
}

pub fn now() -> Millis {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as Millis
}
