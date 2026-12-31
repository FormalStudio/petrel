//! Reads the database of Messages. It is opened read-only and never written.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use petrel_proto::{
    Attachment, Chat, GroupEvent, Message, Millis, Page, PartRef, Position, Reaction, ReactionKind, Service,
};
use rusqlite::types::Value as Sql;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Error, OpenFlags, OptionalExtension, Params, Row, RowIndex, params, vtab};

mod decode;
#[cfg(test)]
pub mod fixture;
mod typedstream;

/// 2001-01-01, which the dates in the database count from.
const APPLE_EPOCH: Millis = 978_307_200_000;
/// More messages than there are in the window on either side.
const NEAR: u32 = 30;
/// The most messages one page holds.
pub const PAGE: u32 = 500;

type Result<T> = rusqlite::Result<T>;

pub fn from_apple(date: i64) -> Option<Millis> {
    // Rows from before macOS 10.13 count in seconds.
    let millis = if date.abs() < 100_000_000_000 { date * 1000 } else { date.div_euclid(1_000_000) };
    (date != 0).then_some(millis + APPLE_EPOCH)
}

fn to_apple(date: Millis) -> i64 {
    (date - APPLE_EPOCH).saturating_mul(1_000_000)
}

fn service(name: Option<&str>) -> Service {
    match name {
        Some("SMS") => Service::Sms,
        Some("RCS") => Service::Rcs,
        _ => Service::IMessage,
    }
}

pub struct ChatDb {
    db: Connection,
    home: PathBuf,
    path: PathBuf,
    /// Which file this is, whatever is at its path later.
    file: Option<(u64, u64)>,
}

fn file_at(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().map(|data| (data.dev(), data.ino()))
}

/// Text as it is, with a sign for each byte that is none. An error here would hide the whole message.
fn lossy(row: &Row, column: impl RowIndex) -> Result<Option<String>> {
    Ok(match row.get_ref(column)? {
        ValueRef::Text(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Integer(number) => Some(number.to_string()),
        ValueRef::Real(number) => Some(number.to_string()),
        ValueRef::Null | ValueRef::Blob(_) => None,
    })
}

/// Leaves out a row that holds something else than it should. It would otherwise stop everything
/// after it, now and after every start.
fn readable<T>(row: Result<T>) -> Option<Result<T>> {
    match row {
        Err(
            error @ (Error::FromSqlConversionFailure(..)
            | Error::InvalidColumnType(..)
            | Error::IntegralValueOutOfRange(..)),
        ) => {
            tracing::warn!(%error, "a row of the Messages database cannot be read");
            None
        }
        row => Some(row),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Known {
    pub guid: String,
    /// The columns that change after a message arrived, as one number.
    pub digest: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Search {
    pub text: String,
    /// Any of these. Empty means all.
    pub chats: Vec<String>,
    pub from: Vec<String>,
    /// The owner's too.
    pub from_me: bool,
    /// `image`, `video`, `audio`, `file` or `link`.
    pub has: Option<String>,
    pub since: Option<Millis>,
    pub until: Option<Millis>,
    pub before: Option<Position>,
    pub limit: u32,
}

pub struct AttachmentFile {
    pub path: PathBuf,
    pub mime: Option<String>,
    /// It is not on its way any more.
    pub whole: bool,
}

/// What one reaction row does.
#[derive(Clone, Debug)]
pub struct ReactionRow {
    pub target: String,
    pub reaction: Reaction,
    pub added: bool,
}

const COLUMNS: &str = "m.ROWID, m.guid, m.text, m.attributedBody, m.message_summary_info, m.subject, m.service, m.date, \
    m.date_delivered, m.date_read, m.date_edited, m.date_retracted, m.is_from_me, m.error, m.item_type, \
    m.group_action_type, m.group_title, m.associated_message_guid, m.associated_message_type, m.balloon_bundle_id, \
    m.payload_data, m.expressive_send_style_id, m.is_audio_message, m.thread_originator_guid, m.thread_originator_part, \
    m.was_delivered_quietly, m.did_notify_recipient, m.cache_has_attachments, h.id AS sender, o.id AS other, \
    c.guid AS chat, m.part_count";

const FROM: &str = "message m JOIN chat_message_join j ON j.message_id = m.ROWID JOIN chat c ON c.ROWID = j.chat_id \
    LEFT JOIN handle h ON h.ROWID = m.handle_id LEFT JOIN handle o ON o.ROWID = m.other_handle";

/// Reactions are rows too, and are shown on the message they are for. A sticker (1000) that was
/// put on a message stays a message of its own. Scheduled ones were not sent yet.
const SHOWN: &str = "(m.associated_message_type IS NULL OR m.associated_message_type NOT BETWEEN 2000 AND 3999) \
    AND (m.schedule_type IS NOT 2 OR m.is_sent = 1 \
    AND m.date <= (CAST(strftime('%s', 'now') AS INTEGER) - 978307200) * 1000000000)";
/// The rows Messages will send at a later time.
const LATER: &str = "(m.schedule_type = 2 AND (m.is_sent IS NOT 1 \
    OR m.date > (CAST(strftime('%s', 'now') AS INTEGER) - 978307200) * 1000000000))";

struct Raw {
    message: Message,
    files: bool,
    text: Option<String>,
    attributed: Option<Vec<u8>>,
    summary: Option<Vec<u8>>,
    balloon: Option<String>,
    payload: Option<Vec<u8>>,
    parts: u32,
}

/// For who looks now and then, and wants what the database has at that moment.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn near(messages: PathBuf, home: PathBuf) -> impl Fn(&Message) -> Option<Vec<Message>> + Clone {
    move |message| ChatDb::open(&messages, &home).ok()?.snapshot(|db| db.near(message)).ok()
}

impl ChatDb {
    /// `home` is the owner's home directory, which attachment paths start from.
    pub fn open(path: &Path, home: &Path) -> Result<Self> {
        let file = file_at(path);
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.set_prepared_statement_cache_capacity(64);
        db.pragma_update(None, "mmap_size", 256 << 20)?;
        vtab::array::load_module(&db)?;
        // Opening does not read. This finds out now whether macOS lets us.
        db.query_row("SELECT count(*) FROM chat", [], |_| Ok(()))?;
        Ok(Self { db, home: home.to_owned(), path: path.to_owned(), file })
    }

    /// Whether the file at the path is still the one that is open.
    pub fn is_current(&self) -> bool {
        self.file.is_some() && file_at(&self.path) == self.file
    }

    /// Changes when another connection wrote to the database.
    pub fn version(&self) -> Result<i64> {
        self.db.pragma_query_value(None, "data_version", |row| row.get(0))
    }

    /// Runs `read` on one state of the database, whatever is written meanwhile.
    pub fn snapshot<T>(&self, read: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let transaction = self.db.unchecked_transaction()?;
        let result = read(self)?;
        transaction.finish()?;
        Ok(result)
    }

    pub fn last_row(&self) -> Result<i64> {
        self.db.query_row("SELECT ifnull(max(ROWID), 0) FROM message", [], |row| row.get(0))
    }

    /// The highest number a row ever had. Deleting messages does not bring it down.
    pub fn highest_row(&self) -> Result<i64> {
        let sql = "SELECT max(ifnull((SELECT seq FROM sqlite_sequence WHERE name = 'message'), 0), \
                   (SELECT ifnull(max(ROWID), 0) FROM message))";
        self.db.query_row(sql, [], |row| row.get(0))
    }

    pub fn guids(&self, rows: impl IntoIterator<Item = i64>) -> Result<HashMap<i64, String>> {
        let mut statement = self.db.prepare_cached("SELECT ROWID, guid FROM message WHERE ROWID IN rarray(?1)")?;
        statement.query_map([list(rows)], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
    }

    /// What is in the folder `~/<folder>` that an attachment has as its file.
    pub fn names_in(&self, folder: &str) -> Result<HashSet<String>> {
        let part = format!("/{folder}/");
        let mut statement = self.db.prepare_cached("SELECT filename FROM attachment WHERE instr(filename, ?1)")?;
        let rows = statement.query_map([&part], |row| lossy(row, 0))?;
        let name = |path: String| Some(path.split_once(&part)?.1.split('/').next()?.to_owned());
        rows.filter_map(|path| path.map(|path| path.and_then(name)).transpose()).collect()
    }

    /// The login of the account that iMessages are sent from.
    pub fn account(&self) -> Result<Option<String>> {
        let sql = "SELECT account_login FROM chat WHERE service_name = 'iMessage' AND account_login != '' \
                   ORDER BY ROWID DESC LIMIT 1";
        let login: Option<String> = self.db.query_row(sql, [], |row| row.get(0)).optional()?;
        // The letter says what kind it is: `E:ana@example.com`.
        Ok(login
            .map(|login| login.split_once(':').map_or(login.clone(), |(_, id)| id.to_owned()))
            .filter(|id| !id.is_empty()))
    }

    // Messages

    fn raw(row: &Row) -> Result<Raw> {
        let text = |name: &str| lossy(row, name).map(|text| text.filter(|text| !text.is_empty()));
        let date = |name: &str| row.get::<_, Option<i64>>(name).map(|date| date.and_then(from_apple));
        let flag = |name: &str| row.get::<_, Option<i64>>(name).map(|flag| flag.is_some_and(|flag| flag != 0));
        let from_me = flag("is_from_me")?;
        let associated: i64 = row.get::<_, Option<i64>>("associated_message_type")?.unwrap_or(0);
        let target = text("associated_message_guid")?.map(|guid| part_ref(&guid));
        let reply = text("thread_originator_guid")?.map(|message| {
            let part = lossy(row, "thread_originator_part").ok().flatten();
            PartRef { message, part: part.and_then(|part| part.split(':').next()?.parse().ok()).unwrap_or(0) }
        });
        let message = Message {
            guid: row.get("guid")?,
            row: row.get("ROWID")?,
            chat: row.get("chat")?,
            from: if from_me { None } else { text("sender")? },
            from_me,
            service: service(text("service")?.as_deref()),
            date: date("date")?.unwrap_or(0),
            delivered_at: date("date_delivered")?,
            read_at: date("date_read")?,
            edited_at: date("date_edited")?,
            unsent_at: date("date_retracted")?,
            delivered_quietly: flag("was_delivered_quietly")?,
            notified: flag("did_notify_recipient")?,
            subject: text("subject")?,
            reply_to: reply,
            sticker_on: target.filter(|_| associated == 1000),
            effect: text("expressive_send_style_id")?,
            error: row.get::<_, Option<i64>>("error")?.filter(|error| *error != 0),
            audio: flag("is_audio_message")?,
            event: group_event(row)?,
            ..Message::default()
        };
        Ok(Raw {
            message,
            files: flag("cache_has_attachments")?,
            text: lossy(row, "text")?,
            attributed: row.get("attributedBody")?,
            summary: row.get("message_summary_info")?,
            balloon: text("balloon_bundle_id")?,
            payload: row.get("payload_data")?,
            parts: row.get::<_, Option<u32>>("part_count")?.unwrap_or(1).clamp(1, 500),
        })
    }

    /// `rest` continues the `WHERE`. The shown rows only.
    fn messages(&self, rest: &str, parameters: impl Params) -> Result<Vec<Message>> {
        let sql = format!("SELECT {COLUMNS} FROM {FROM} WHERE {SHOWN} AND {rest}");
        let mut statement = self.db.prepare_cached(&sql)?;
        let raws: Vec<Raw> = statement.query_map(parameters, Self::raw)?.filter_map(readable).collect::<Result<_>>()?;
        // One message can be in two chats, so what belongs to it is not taken out.
        let files = self.attachments(raws.iter().filter(|raw| raw.files).map(|raw| raw.message.row))?;
        let reactions = self.reactions(&raws)?;
        Ok(raws
            .into_iter()
            .map(|raw| {
                let mut message = raw.message;
                let attachments = files.get(&message.row).cloned().unwrap_or_default();
                if let Some(bundle) = &raw.balloon {
                    let guids: Vec<String> = attachments.iter().map(|file| file.guid.clone()).collect();
                    (message.link, message.app) = decode::balloon(bundle, raw.payload.as_deref(), &guids);
                }
                // The files of a preview or an app card are its own, and not something that was sent.
                let own = |file: &Attachment| raw.balloon.is_some() && file.name.ends_with(".pluginPayloadAttachment");
                message.parts = decode::parts(decode::Body {
                    text: raw.text.as_deref(),
                    attributed: raw.attributed.as_deref(),
                    summary: raw.summary.as_deref(),
                    attachments: attachments.into_iter().filter(|file| !own(file)).collect(),
                });
                message.reactions = reactions.get(&message.guid).cloned().unwrap_or_default();
                message
            })
            .collect())
    }

    pub fn message(&self, guid: &str) -> Result<Option<Message>> {
        Ok(self.messages("m.guid = ?1", [guid])?.pop())
    }

    pub fn messages_by_guid(&self, guids: &[String]) -> Result<Vec<Message>> {
        self.messages("m.guid IN rarray(?1)", [list(guids.iter().cloned())])
    }

    /// In row order, without the ones that are not shown.
    pub fn messages_by_row(&self, rows: impl IntoIterator<Item = i64>) -> Result<Vec<Message>> {
        self.messages("m.ROWID IN rarray(?1) ORDER BY m.ROWID", [list(rows)])
    }

    fn attachments(&self, rows: impl IntoIterator<Item = i64>) -> Result<HashMap<i64, Vec<Attachment>>> {
        let rows = list(rows);
        let mut found: HashMap<i64, Vec<Attachment>> = HashMap::new();
        if rows.is_empty() {
            return Ok(found);
        }
        let mut statement = self.db.prepare_cached(
            "SELECT j.message_id, a.guid, a.transfer_name, a.filename, a.mime_type, a.total_bytes, a.is_sticker, \
             a.transfer_state FROM message_attachment_join j JOIN attachment a ON a.ROWID = j.attachment_id \
             WHERE j.message_id IN rarray(?1) ORDER BY j.message_id, j.ROWID",
        )?;
        let mut rows = statement.query([rows])?;
        while let Some(row) = rows.next()? {
            let path = lossy(row, 3)?;
            let name = lossy(row, 2)?
                .filter(|name| !name.is_empty())
                .or_else(|| Some(Path::new(path.as_ref()?).file_name()?.to_string_lossy().into_owned()));
            let moving = (1..=4).contains(&row.get::<_, Option<i64>>(7)?.unwrap_or(0));
            let mime = lossy(row, 4)?.filter(|mime| !mime.is_empty());
            found.entry(row.get(0)?).or_default().push(Attachment {
                guid: row.get(1)?,
                name: name.unwrap_or_else(|| "file".to_owned()),
                mime: mime.unwrap_or_else(|| "application/octet-stream".to_owned()),
                bytes: row.get::<_, Option<i64>>(5)?.and_then(|bytes| bytes.try_into().ok()).unwrap_or(0),
                width: None,
                height: None,
                sticker: row.get::<_, Option<bool>>(6)?.unwrap_or(false),
                ready: !moving && path.is_some_and(|path| self.on_disk(&path).is_file()),
            });
        }
        Ok(found)
    }

    fn on_disk(&self, path: &str) -> PathBuf {
        path.strip_prefix("~/").map_or_else(|| PathBuf::from(path), |rest| self.home.join(rest))
    }

    pub fn attachment_file(&self, guid: &str) -> Result<Option<AttachmentFile>> {
        let sql = "SELECT filename, mime_type, transfer_state FROM attachment WHERE guid = ?1";
        let read = |row: &Row| {
            let moving = (1..=4).contains(&row.get::<_, Option<i64>>(2)?.unwrap_or(0));
            let path = lossy(row, 0)?.map(|path| self.on_disk(&path));
            let mime = lossy(row, 1)?;
            Ok(path.map(|path| AttachmentFile { path, mime, whole: !moving }))
        };
        Ok(self.db.query_row(sql, [guid], read).optional()?.flatten())
    }

    // Reactions

    fn reactions(&self, raws: &[Raw]) -> Result<HashMap<String, Vec<Reaction>>> {
        let names = raws.iter().flat_map(|raw| {
            let guid = &raw.message.guid;
            (0..raw.parts).map(move |part| format!("p:{part}/{guid}")).chain([format!("bp:{guid}"), guid.clone()])
        });
        let mut found: HashMap<String, Vec<Reaction>> = HashMap::new();
        for ReactionRow { target, reaction, added } in
            self.reaction_rows("m.associated_message_guid IN rarray(?1) ORDER BY m.date, m.ROWID", [list(names)])?
        {
            let on = found.entry(target).or_default();
            let same = |old: &Reaction| {
                old.from == reaction.from && old.from_me == reaction.from_me && old.part == reaction.part
            };
            // A person has one reaction on a part, and any number of stickers.
            on.retain(|old| {
                let replaced = if added {
                    old.kind != ReactionKind::Sticker && reaction.kind != ReactionKind::Sticker
                } else {
                    old.kind == reaction.kind && (old.kind != ReactionKind::Emoji || old.emoji == reaction.emoji)
                };
                !(same(old) && replaced)
            });
            if added {
                on.push(reaction);
            }
        }
        Ok(found)
    }

    fn reaction_rows(&self, rest: &str, parameters: impl Params) -> Result<Vec<ReactionRow>> {
        let sql = format!(
            "SELECT m.guid, m.associated_message_guid, m.associated_message_type, m.associated_message_emoji, \
             m.is_from_me, m.date, h.id FROM message m LEFT JOIN handle h ON h.ROWID = m.handle_id \
             WHERE m.associated_message_type BETWEEN 2000 AND 3999 AND {rest}"
        );
        let mut statement = self.db.prepare_cached(&sql)?;
        let rows = statement.query_map(parameters, |row| {
            let kind: i64 = row.get(2)?;
            let target = part_ref(&lossy(row, 1)?.unwrap_or_default());
            let from_me = row.get(4)?;
            Ok(ReactionRow {
                target: target.message,
                added: kind < 3000,
                reaction: Reaction {
                    guid: row.get(0)?,
                    kind: match kind % 1000 {
                        0 => ReactionKind::Love,
                        1 => ReactionKind::Like,
                        2 => ReactionKind::Dislike,
                        3 => ReactionKind::Laugh,
                        4 => ReactionKind::Emphasize,
                        5 => ReactionKind::Question,
                        6 => ReactionKind::Emoji,
                        _ => ReactionKind::Sticker,
                    },
                    emoji: lossy(row, 3)?,
                    part: target.part,
                    from: if from_me { None } else { row.get(6)? },
                    from_me,
                    date: from_apple(row.get(5)?).unwrap_or(0),
                },
            })
        })?;
        rows.filter_map(readable).collect()
    }

    // Chats

    /// Without the deleted ones, which keep their row while their messages are in Recently Deleted.
    pub fn chats(&self) -> Result<Vec<Chat>> {
        self.load_chats(None, true)
    }

    /// Without their last messages.
    pub fn bare_chats(&self) -> Result<Vec<Chat>> {
        self.load_chats(None, false)
    }

    pub fn chat(&self, guid: &str) -> Result<Option<Chat>> {
        Ok(self.load_chats(Some(guid), true)?.pop())
    }

    /// The address of the other person in `chat`, when they write over iMessage and Messages has the chat
    /// down as RCS or SMS. A script that sends to such a chat sends over that service, which is right
    /// once an iMessage failed: they can have left iMessage without having written since.
    pub fn misfiled(&self, chat: &str) -> Result<Option<String>> {
        let sql = "SELECT c.chat_identifier FROM chat c WHERE c.guid = ?1 AND c.style = 45 AND c.service_name != 'iMessage' \
             AND 'iMessage' = (SELECT m.service FROM message m JOIN chat_message_join j ON j.message_id = m.ROWID \
             WHERE j.chat_id = c.ROWID AND m.is_from_me = 0 AND m.item_type = 0 ORDER BY j.message_date DESC LIMIT 1) \
             AND 0 = (SELECT m.error FROM message m JOIN chat_message_join j ON j.message_id = m.ROWID \
             WHERE j.chat_id = c.ROWID AND m.service = 'iMessage' AND m.item_type = 0 ORDER BY j.message_date DESC LIMIT 1)";
        self.db.prepare_cached(sql)?.query_row([chat], |row| row.get(0)).optional()
    }

    /// The address of the other person, for a chat of two over iMessage.
    pub fn direct_over_imessage(&self, chat: &str) -> Result<Option<String>> {
        let sql = "SELECT chat_identifier FROM chat WHERE guid = ?1 AND style = 45 AND service_name = 'iMessage'";
        self.db.prepare_cached(sql)?.query_row([chat], |row| row.get(0)).optional()
    }

    #[cfg(target_os = "macos")]
    pub fn pending_notify(&self, guid: &str) -> Result<bool> {
        let last =
            self.messages("c.guid = ?1 AND m.is_from_me = 1 ORDER BY m.date DESC, m.ROWID DESC LIMIT 1", [guid])?;
        Ok(last.first().is_some_and(|message| message.delivered_quietly && !message.notified))
    }

    #[cfg(target_os = "macos")]
    pub fn link_chat(&self, identifier: &str) -> Result<Option<Chat>> {
        // A groupid link carries no service, so it must name only one conversation.
        let sql = "SELECT min(guid) FROM chat WHERE chat_identifier = ?1 COLLATE NOCASE HAVING count(*) = 1";
        let guid = self.db.query_row(sql, [identifier], |row| row.get::<_, String>(0)).optional()?;
        match guid {
            Some(guid) => self.chat(&guid),
            None => Ok(None),
        }
    }

    fn load_chats(&self, only: Option<&str>, with_last: bool) -> Result<Vec<Chat>> {
        let mut unread = HashMap::new();
        // A message that arrived on another device after the chat was read there is read as well.
        let mut statement = self.db.prepare_cached(
            "SELECT j.chat_id, count(*) FROM message m JOIN chat_message_join j ON j.message_id = m.ROWID \
             JOIN chat c ON c.ROWID = j.chat_id WHERE m.is_read = 0 AND m.is_from_me = 0 AND m.item_type = 0 \
             AND m.is_finished = 1 AND m.is_system_message = 0 AND m.date > c.last_read_message_timestamp \
             AND (m.associated_message_type IS NULL OR m.associated_message_type NOT BETWEEN 2000 AND 3999) \
             AND (?1 IS NULL OR c.guid = ?1) GROUP BY j.chat_id",
        )?;
        for row in statement.query_map([only], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, u32>(1)?)))? {
            let (chat, count) = row?;
            unread.insert(chat, count);
        }
        let mut members: HashMap<i64, Vec<String>> = HashMap::new();
        let mut statement = self.db.prepare_cached(
            "SELECT j.chat_id, h.id FROM chat_handle_join j JOIN handle h ON h.ROWID = j.handle_id \
             JOIN chat c ON c.ROWID = j.chat_id WHERE ?1 IS NULL OR c.guid = ?1 ORDER BY j.chat_id, h.ROWID",
        )?;
        for row in statement.query_map([only], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))? {
            let (chat, address) = row?;
            let members = members.entry(chat).or_default();
            // One person can be there once per service.
            if !members.contains(&address) {
                members.push(address);
            }
        }
        let last = format!(
            "SELECT m.ROWID FROM chat_message_join j JOIN message m ON m.ROWID = j.message_id \
             WHERE j.chat_id = ?1 AND {SHOWN} ORDER BY j.message_date DESC, j.message_id DESC LIMIT 1"
        );
        let mut last = self.db.prepare_cached(&last)?;
        let mut statement = self.db.prepare_cached(
            "SELECT ROWID, guid, chat_identifier, group_id, service_name, style, display_name, is_archived, properties \
             FROM chat c WHERE guid = ?1 OR ?1 IS NULL \
             AND (EXISTS (SELECT 1 FROM chat_message_join j WHERE j.chat_id = c.ROWID) \
             OR NOT EXISTS (SELECT 1 FROM chat_recoverable_message_join j WHERE j.chat_id = c.ROWID)) ORDER BY ROWID",
        )?;
        let pins = self.pins();
        let mut chats: Vec<(Option<i64>, Chat)> = Vec::new();
        let mut rows = statement.query([only])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let is_group = row.get::<_, Option<i64>>(5)? == Some(43);
            let properties: Option<Vec<u8>> = row.get(8)?;
            let newest = if with_last { last.query_row([id], |row| row.get(0)).optional()? } else { None };
            let identifier = lossy(row, 2)?.unwrap_or_default();
            let group_id = row.get::<_, Option<String>>(3)?.filter(|_| is_group);
            let (muted, photo) = decode::properties(properties.as_deref());
            let pinned = pins.contains(&identifier) || group_id.as_ref().is_some_and(|id| pins.contains(id));
            chats.push((
                newest,
                Chat {
                    guid: row.get(1)?,
                    identifier,
                    group_id,
                    service: service(row.get::<_, Option<String>>(4)?.as_deref()),
                    is_group,
                    name: lossy(row, 6)?.filter(|name| !name.is_empty()),
                    members: members.remove(&id).unwrap_or_default(),
                    archived: row.get::<_, Option<bool>>(7)?.unwrap_or(false),
                    pinned,
                    muted,
                    photo,
                    unread: unread.remove(&id).unwrap_or(0),
                    last_message: None,
                },
            ));
        }
        let mut newest: HashMap<i64, Message> =
            self.messages_by_row(chats.iter().filter_map(|(row, _)| *row))?.into_iter().map(|m| (m.row, m)).collect();
        Ok(chats
            .into_iter()
            .map(|(row, mut chat)| {
                chat.last_message = row.and_then(|row| newest.remove(&row)).map(Box::new);
                chat
            })
            .collect())
    }

    /// The pinned chats: addresses, and group ids. Messages keeps them outside the database.
    fn pins(&self) -> HashSet<String> {
        let path = self.home.join("Library/Preferences/com.apple.messages.pinning.plist");
        let list = plist::Value::from_file(path).ok();
        let list =
            list.as_ref().and_then(|value| value.as_dictionary()?.get("pD")?.as_dictionary()?.get("pP")?.as_array());
        list.into_iter().flatten().filter_map(|pin| Some(pin.as_string()?.to_owned())).collect()
    }

    // Reading a conversation

    /// The date of `at` as the database has it. A `Position` is in whole milliseconds, and the
    /// database is finer than that.
    fn exact(&self, at: Position, upwards: bool) -> Result<i64> {
        let sql = "SELECT message_date FROM chat_message_join WHERE message_id = ?1";
        let known: Option<i64> = self.db.query_row(sql, [at.row], |row| row.get(0)).optional()?;
        Ok(known
            .filter(|date| from_apple(*date) == Some(at.date))
            .unwrap_or_else(|| if upwards { to_apple(at.date) } else { to_apple(at.date + 1) - 1 }))
    }

    pub fn before(&self, chat: &str, at: Option<Position>, limit: u32) -> Result<Page> {
        let (date, row) = match at {
            Some(at) => (self.exact(at, false)?, at.row),
            None => (i64::MAX, i64::MAX),
        };
        let rest = "j.chat_id = (SELECT ROWID FROM chat WHERE guid = ?1) \
                    AND (j.message_date, j.message_id) < (?2, ?3) \
                    ORDER BY j.message_date DESC, j.message_id DESC LIMIT ?4";
        let mut messages = self.messages(rest, params![chat, date, row, limit + 1])?;
        let more = messages.len() > limit as usize;
        messages.truncate(limit as usize);
        Ok(Page { messages, more })
    }

    /// The oldest ones after `at`, newest first like every page.
    pub fn after(&self, chat: &str, at: Position, limit: u32) -> Result<Page> {
        let rest = "j.chat_id = (SELECT ROWID FROM chat WHERE guid = ?1) \
                    AND (j.message_date, j.message_id) > (?2, ?3) \
                    ORDER BY j.message_date, j.message_id LIMIT ?4";
        let date = self.exact(at, true)?;
        let mut messages = self.messages(rest, params![chat, date, at.row, limit + 1])?;
        let more = messages.len() > limit as usize;
        messages.truncate(limit as usize);
        messages.reverse();
        Ok(Page { messages, more })
    }

    /// The conversation around a message, itself included, oldest first.
    pub fn near(&self, message: &Message) -> Result<Vec<Message>> {
        let mut near = self.after(&message.chat, message.position(), NEAR)?.messages;
        near.push(message.clone());
        near.extend(self.before(&message.chat, Some(message.position()), NEAR)?.messages);
        near.reverse();
        Ok(near)
    }

    /// Newest first. The text is compared without regard to case, in the rich copy where there is no plain one.
    pub fn search(&self, search: &Search) -> Result<Page> {
        let has = match search.has.as_deref() {
            Some(kind @ ("image" | "video" | "audio")) => format!("AND {ATTACHED} AND a.mime_type LIKE '{kind}/%')"),
            Some("file") => format!(
                "AND {ATTACHED} AND ifnull(a.mime_type, '') NOT LIKE 'image/%' AND ifnull(a.mime_type, '') NOT LIKE \
                 'video/%' AND ifnull(a.transfer_name, '') NOT LIKE '%.pluginPayloadAttachment')"
            ),
            Some("link") => "AND m.balloon_bundle_id = 'com.apple.messages.URLBalloonProvider'".to_owned(),
            _ => String::new(),
        };
        let chats = if search.chats.is_empty() { "" } else { "AND c.guid IN rarray(?1)" };
        let from = if search.from.is_empty() && !search.from_me {
            ""
        } else {
            "AND (m.is_from_me = 0 AND h.id IN rarray(?2) OR m.is_from_me = 1 AND ?3)"
        };
        // What is not limited is named all the same, or the numbers of the parameters would not fit.
        let sql = format!(
            "SELECT m.ROWID, m.text, m.attributedBody FROM {FROM} WHERE {SHOWN} AND m.item_type = 0 {chats} {from} \
             AND m.date > ?4 AND m.date <= ?5 AND (m.date, m.ROWID) < (?6, ?7) {has} \
             AND (?1 IS NULL OR 1) AND (?2 IS NULL OR 1) AND (?3 IS NULL OR 1) ORDER BY m.date DESC, m.ROWID DESC"
        );
        let wanted = search.text.to_lowercase();
        let (date, row) = match search.before {
            Some(at) => (self.exact(at, false)?, at.row),
            None => (i64::MAX, i64::MAX),
        };
        let mut statement = self.db.prepare_cached(&sql)?;
        let mut rows = statement.query((
            list(search.chats.iter().cloned()),
            list(search.from.iter().cloned()),
            search.from_me,
            search.since.map_or(i64::MIN, to_apple),
            search.until.map_or(i64::MAX, to_apple),
            date,
            row,
        ))?;
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            if found.len() > search.limit as usize {
                break;
            }
            let matches = wanted.is_empty()
                || match lossy(row, 1)? {
                    Some(text) => text.to_lowercase().contains(&wanted),
                    None => row.get_ref(2)?.as_blob_or_null()?.is_some_and(|blob| {
                        let runs = typedstream::attributed_string(blob).unwrap_or_default();
                        runs.iter().map(|run| run.text.as_str()).collect::<String>().to_lowercase().contains(&wanted)
                    }),
                };
            if matches {
                found.push(row.get::<_, i64>(0)?);
            }
        }
        let more = found.len() > search.limit as usize;
        found.truncate(search.limit as usize);
        let mut messages: HashMap<i64, Message> =
            self.messages_by_row(found.iter().copied())?.into_iter().map(|m| (m.row, m)).collect();
        Ok(Page { messages: found.iter().filter_map(|row| messages.remove(row)).collect(), more })
    }

    /// In the order they arrived on the Mac, oldest first, up to the row `last`.
    pub fn after_row(&self, row: i64, last: i64, limit: u32) -> Result<Page> {
        let range = "m.ROWID > ?1 AND m.ROWID <= ?2 ORDER BY m.ROWID LIMIT ?3";
        let mut messages = self.messages(range, [row, last, i64::from(limit) + 1])?;
        let more = messages.len() > limit as usize;
        messages.truncate(limit as usize);
        Ok(Page { messages, more })
    }

    // What the watcher asks

    /// The rows after `row`, in the order they arrived.
    pub fn arrivals(&self, row: i64) -> Result<Vec<Arrival>> {
        let mut statement = self.db.prepare_cached(
            "SELECT m.ROWID, m.date, m.associated_message_type, \
             EXISTS (SELECT 1 FROM chat_message_join j WHERE j.message_id = m.ROWID), \
             m.item_type != 0 OR m.balloon_bundle_id IS NOT NULL OR ifnull(m.text, '') != '' \
             OR m.attributedBody IS NOT NULL, \
             m.cache_has_attachments = 0 OR EXISTS (SELECT 1 FROM message_attachment_join a WHERE a.message_id = m.ROWID), \
             m.schedule_type FROM message m WHERE m.ROWID > ?1 ORDER BY m.ROWID",
        )?;
        let rows = statement.query_map([row], |row| {
            // Whatever is in it, the row has arrived.
            let number = |column: usize| row.get::<_, Option<i64>>(column).unwrap_or(None);
            let kind = number(2);
            let reaction = kind.is_some_and(|kind| (2000..4000).contains(&kind));
            let (placed, body, files): (bool, bool, bool) = (row.get(3)?, row.get(4)?, row.get(5)?);
            Ok(Arrival {
                row: row.get(0)?,
                date: from_apple(number(1).unwrap_or(0)).unwrap_or(0),
                reaction,
                complete: placed && (reaction || (body && files)),
                scheduled: number(6) == Some(2),
            })
        })?;
        rows.collect()
    }

    pub fn reaction_at(&self, row: i64) -> Result<Option<ReactionRow>> {
        Ok(self.reaction_rows("m.ROWID = ?1", [row])?.pop())
    }

    /// The newest `limit` rows that are in a chat and not to be sent later, with a digest of what can change in each.
    pub fn digests(&self, limit: u32) -> Result<BTreeMap<i64, Known>> {
        let sql = format!(
            "SELECT m.ROWID, m.guid, m.date_delivered, m.date_read, m.date_edited, m.date_retracted, m.error, m.is_sent, \
             m.was_delivered_quietly, m.did_notify_recipient, m.schedule_type, length(m.text), length(m.attributedBody), \
             length(m.payload_data), length(m.message_summary_info), CASE WHEN m.cache_has_attachments THEN \
             (SELECT group_concat(a.guid || a.transfer_state || a.total_bytes) FROM message_attachment_join j \
             JOIN attachment a ON a.ROWID = j.attachment_id WHERE j.message_id = m.ROWID) END \
             FROM message m WHERE EXISTS (SELECT 1 FROM chat_message_join j WHERE j.message_id = m.ROWID) \
             AND {LATER} IS NOT 1 ORDER BY m.ROWID DESC LIMIT ?1"
        );
        let mut statement = self.db.prepare_cached(&sql)?;
        let mut rows = statement.query([limit])?;
        let mut digests = BTreeMap::new();
        while let Some(row) = rows.next()? {
            // Stored between runs, so it may not depend on the run: `DefaultHasher::new` has fixed keys.
            let mut hasher = DefaultHasher::new();
            for column in 2..15 {
                row.get::<_, Option<i64>>(column).unwrap_or(None).hash(&mut hasher);
            }
            lossy(row, 15)?.hash(&mut hasher);
            digests.insert(
                row.get(0)?,
                Known { guid: lossy(row, 1)?.unwrap_or_default(), digest: hasher.finish() as i64 },
            );
        }
        Ok(digests)
    }

    /// How many messages are in a chat, without the ones to be sent later. A deleted one keeps its row for a month and leaves its chat.
    pub fn placed_count(&self) -> Result<u32> {
        let sql = format!(
            "SELECT (SELECT count(DISTINCT message_id) FROM chat_message_join) - (SELECT count(*) FROM message m \
             WHERE {LATER} AND EXISTS (SELECT 1 FROM chat_message_join j WHERE j.message_id = m.ROWID))"
        );
        self.db.prepare_cached(&sql)?.query_row([], |row| row.get(0))
    }

    pub fn placed(&self) -> Result<HashSet<i64>> {
        let mut statement = self.db.prepare_cached("SELECT message_id FROM chat_message_join")?;
        statement.query_map([], |row| row.get(0))?.collect()
    }

    /// Every address Messages has seen.
    pub fn addresses(&self) -> Result<HashSet<String>> {
        let mut statement = self.db.prepare_cached("SELECT DISTINCT id FROM handle")?;
        statement.query_map([], |row| row.get(0))?.collect()
    }

    /// The owner's messages in `chat` after `row`, oldest first.
    pub fn sent_after(&self, chat: Option<&str>, row: i64) -> Result<Vec<Message>> {
        self.messages(
            "m.ROWID > ?1 AND m.is_from_me = 1 AND m.item_type = 0 AND (?2 IS NULL OR c.guid = ?2) ORDER BY m.ROWID",
            params![row, chat],
        )
    }
}

const ATTACHED: &str = "EXISTS (SELECT 1 FROM message_attachment_join mj JOIN attachment a ON a.ROWID = mj.attachment_id \
    WHERE mj.message_id = m.ROWID";

#[derive(Clone, Debug, PartialEq)]
pub struct Arrival {
    pub row: i64,
    pub date: Millis,
    pub reaction: bool,
    /// Its chat, body and attachments are there. Messages writes them one after the other.
    pub complete: bool,
    /// Waits in Messages for its time, and is not sent.
    pub scheduled: bool,
}

fn list<T: Into<Sql>>(values: impl IntoIterator<Item = T>) -> Rc<Vec<Sql>> {
    Rc::new(values.into_iter().map(Into::into).collect())
}

fn part_ref(guid: &str) -> PartRef {
    match guid.strip_prefix("p:").and_then(|rest| rest.split_once('/')) {
        Some((part, message)) => PartRef { message: message.to_owned(), part: part.parse().unwrap_or(0) },
        None => PartRef { message: guid.strip_prefix("bp:").unwrap_or(guid).to_owned(), part: 0 },
    }
}

fn group_event(row: &Row) -> Result<Option<GroupEvent>> {
    let who = || lossy(row, "other");
    let action = row.get::<_, Option<i64>>("group_action_type")?.unwrap_or(0);
    Ok(match (row.get::<_, Option<i64>>("item_type")?.unwrap_or(0), action) {
        (0, _) => None,
        (1, 0) => Some(GroupEvent::Added { who: who()? }),
        (1, 1) => Some(GroupEvent::Removed { who: who()? }),
        (2, _) => Some(GroupEvent::Renamed { name: lossy(row, "group_title")?.filter(|name| !name.is_empty()) }),
        (3, 0) => Some(GroupEvent::Left),
        (3, 1) => Some(GroupEvent::PhotoChanged),
        (3, 2) => Some(GroupEvent::PhotoRemoved),
        _ => Some(GroupEvent::Other),
    })
}

#[cfg(test)]
mod tests;
