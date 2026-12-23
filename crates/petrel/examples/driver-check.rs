//! Tries every action of the driver in Messages on this Mac, and looks for its result in chat.db.
//!
//!     cargo run -p petrel --example driver-check -- <address> [<address> <address>] [step…]
//!
//! It only works in the owner's conversation with himself: each address has to be one that Messages
//! has as his own. The steps for groups take three of them, for a group of nobody else, which they
//! make and delete. Without steps it takes all of them in order. `in-group` before other steps takes
//! those for messages in that group.

#[allow(dead_code)]
#[path = "../src/chatdb/mod.rs"]
mod chatdb;
#[allow(dead_code)]
#[path = "../src/driver/mod.rs"]
mod driver;

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use chatdb::ChatDb;
use driver::{Action, Driver};
use petrel_proto::{Chat, ErrorCode, Message, Part, ReactionKind};

const MARK: &str = "petrel driver check";
const NAME: &str = "Petrel driver check";
/// How long chat.db may take to have the result.
const RESULT: Duration = Duration::from_secs(10);

const STEPS: [&str; 23] = [
    "refusals",
    "compose",
    "react",
    "unreact",
    "emoji",
    "unemoji",
    "tone",
    "untone",
    "reply",
    "edit",
    "unsend",
    "unread",
    "read",
    "typing",
    "group",
    "group-reply",
    "rename",
    "add",
    "remove",
    "add-again",
    "leave",
    "group-again",
    "delete",
];

fn main() -> Result<()> {
    let (own, mut steps): (Vec<_>, Vec<_>) =
        std::env::args().skip(1).partition(|word| word.contains('@') || word.starts_with('+'));
    ensure!(!own.is_empty(), "driver-check <address> [<address> <address>] [step…]");
    let home = PathBuf::from(std::env::var_os("HOME").context("there is no home")?);
    let aliases = aliases(&home)?;
    ensure!(
        own.iter().all(|address| aliases.contains(address)),
        "Messages does not have those addresses as its owner's"
    );
    if steps.is_empty() {
        steps = STEPS[..if own.len() < 3 { 14 } else { STEPS.len() }].iter().map(ToString::to_string).collect();
    }
    let db = ChatDb::open(&home.join("Library/Messages/chat.db"), &home)?;
    let in_group = steps.first().is_some_and(|step| step == "in-group");
    if in_group {
        steps.remove(0);
    }
    let mut check = Check { driver: Box::new(driver::open()), db, own, in_group };
    for state in check.driver.features() {
        println!("{:?}: {}", state.feature, state.reason.as_deref().unwrap_or("available"));
    }
    let mut failed = 0;
    for step in &steps {
        let start = Instant::now();
        let done = check.step(step);
        println!(
            "{step}: {} ({:.1} s)",
            done.as_ref().map_or_else(|why| format!("FAILED, {why:#}"), String::clone),
            start.elapsed().as_secs_f32()
        );
        failed += u32::from(done.is_err());
    }
    ensure!(failed == 0, "{failed} of {} steps failed", steps.len());
    Ok(())
}

/// The addresses Messages has in its settings to be reached at.
fn aliases(home: &Path) -> Result<Vec<String>> {
    fn look(value: &plist::Value, found: &mut Vec<String>) {
        let Some(dictionary) = value.as_dictionary() else { return };
        for (key, value) in dictionary {
            if key == "selectedAliases" {
                let texts = value.as_array().into_iter().flatten().filter_map(|alias| alias.as_string());
                found.extend(texts.map(|alias| alias.split_once(':').map_or(alias, |(_, rest)| rest).to_owned()));
            }
            look(value, found);
        }
    }
    let mut found = Vec::new();
    look(&plist::Value::from_file(home.join("Library/Preferences/com.apple.madrid.plist"))?, &mut found);
    Ok(found)
}

struct Check {
    driver: Box<dyn Driver>,
    db: ChatDb,
    own: Vec<String>,
    in_group: bool,
}

impl Check {
    fn step(&mut self, step: &str) -> Result<String> {
        let react = |message, kind, emoji: Option<&str>, on| Action::React {
            message,
            part: 0,
            kind,
            emoji: emoji.map(str::to_owned),
            on,
        };
        let has = |check: &Self, guid: &str, emoji: Option<&str>| -> Result<bool> {
            let message = check.db.message(guid)?.context("the message is gone")?;
            Ok(message.reactions.iter().any(|reaction| match emoji {
                Some(emoji) => reaction.emoji.as_deref() == Some(emoji),
                None => reaction.kind == ReactionKind::Love,
            }))
        };
        match step {
            "refusals" => {
                let message = self.message()?;
                let other = Message { date: message.date + 7_200_000, ..message.clone() };
                self.refused(&react(other, ReactionKind::Love, None, true), ErrorCode::Ambiguous)?;
                self.refused(&Action::Notify { message: message.clone() }, ErrorCode::Failed)?;
                let theirs = Message { from_me: false, ..message };
                self.refused(&Action::Unsend { message: theirs, part: 0 }, ErrorCode::Invalid)
            }
            "compose" => {
                let before = self.db.last_row()?;
                ensure!(!self.in_group, "this writes to one address");
                let chat = self.own_chat()?.guid;
                self.perform(&Action::Compose { addresses: vec![self.own[0].clone()], text: text() })?;
                self.result(|check| Ok(!check.db.sent_after(Some(&chat), before)?.is_empty()))
            }
            "react" | "unreact" => {
                let (message, on) = (self.message()?, step == "react");
                self.perform(&react(message.clone(), ReactionKind::Love, None, on))?;
                self.result(|check| Ok(has(check, &message.guid, None)? == on))
            }
            "emoji" | "unemoji" | "tone" | "untone" => {
                let (message, on) = (self.message()?, !step.starts_with("un"));
                let emoji = if step.ends_with("emoji") { "🪁" } else { "👋🏽" };
                self.perform(&react(message.clone(), ReactionKind::Emoji, Some(emoji), on))?;
                self.result(|check| Ok(has(check, &message.guid, Some(emoji))? == on))
            }
            "reply" => {
                let (message, before) = (self.message()?, self.db.last_row()?);
                self.perform(&Action::Reply { message: message.clone(), part: 0, text: text() })?;
                self.replied(&message, before)
            }
            "edit" => {
                let message = self.message()?;
                self.perform(&Action::Edit { message: message.clone(), part: 0, text: text() + " edited" })?;
                self.result(|check| Ok(check.db.message(&message.guid)?.is_some_and(|now| now.edited_at.is_some())))
            }
            "unsend" => {
                let message = self.message()?;
                self.perform(&Action::Unsend { message: message.clone(), part: 0 })?;
                self.result(|check| {
                    let now = check.db.message(&message.guid)?;
                    Ok(now.is_none_or(|now| now.parts.iter().any(|part| matches!(part, Part::Unsent { .. }))))
                })
            }
            "read" | "unread" => {
                let chat = self.own_chat()?;
                self.perform(&Action::MarkRead { chat: chat.clone(), read: step == "read" })?;
                // Messages passes over a chat in which nobody else wrote anything.
                self.result(|check| {
                    Ok(check.db.chat(&chat.guid)?.is_some_and(|chat| (chat.unread == 0) == (step == "read")))
                })
            }
            "typing" => {
                let chat = self.own_chat()?;
                self.perform(&Action::Typing { chat: chat.clone(), typing: true })?;
                thread::sleep(Duration::from_secs(2));
                self.perform(&Action::Typing { chat, typing: false })?;
                Ok("done, and only the other side shows it".into())
            }
            "group" | "group-again" => {
                let [_, second, third] = self.own.as_slice() else { bail!("this takes three addresses") };
                let addresses = vec![second.clone(), third.clone()];
                self.perform(&Action::Compose { addresses, text: text() })?;
                self.result(|check| Ok(check.group().is_ok()))
            }
            "group-reply" => {
                let (message, before) = (self.message_in(&self.group()?)?, self.db.last_row()?);
                self.perform(&Action::Reply { message: message.clone(), part: 0, text: text() })?;
                self.replied(&message, before)
            }
            "rename" => {
                let chat = self.group()?;
                self.perform(&Action::Rename { chat: chat.clone(), name: NAME.into() })?;
                self.result(|check| {
                    Ok(check.db.chat(&chat.guid)?.is_some_and(|chat| chat.name.as_deref() == Some(NAME)))
                })
            }
            "add" | "add-again" | "remove" => {
                let (chat, address) = (self.group()?, self.own[0].clone());
                let is_added = step != "remove";
                self.perform(&match is_added {
                    true => Action::AddMember { chat: chat.clone(), address: address.clone() },
                    false => Action::RemoveMember { chat: chat.clone(), address: address.clone() },
                })?;
                self.result(|check| {
                    let chat = check.db.chat(&chat.guid)?.context("the group is gone")?;
                    Ok(chat.members.contains(&address) == is_added)
                })
            }
            "leave" => {
                let chat = self.group()?;
                let events =
                    |check: &Self| Ok::<_, anyhow::Error>(check.db.before(&chat.guid, None, 500)?.messages.len());
                let before = events(self)?;
                self.perform(&Action::Leave { chat: chat.clone() })?;
                self.result(|check| Ok(events(check)? > before))
            }
            "delete" => {
                let chat = self.group()?;
                self.perform(&Action::Delete { chat: chat.clone() })?;
                self.result(|check| Ok(check.db.chat(&chat.guid)?.is_none_or(|chat| chat.last_message.is_none())))
            }
            _ => bail!("there is no such step"),
        }
    }

    fn perform(&mut self, action: &Action) -> Result<()> {
        self.driver.perform(action).map_err(|refusal| {
            anyhow::anyhow!("{:?}: {}{}", refusal.code, refusal.message, if refusal.acted { " (acted)" } else { "" })
        })
    }

    fn refused(&mut self, action: &Action, code: ErrorCode) -> Result<String> {
        match self.driver.perform(action) {
            Err(refusal) if refusal.code == code && !refusal.acted => Ok("refused as it should".into()),
            Err(refusal) => bail!("{:?}: {}", refusal.code, refusal.message),
            Ok(()) => bail!("it was done"),
        }
    }

    fn result(&self, is_there: impl Fn(&Self) -> Result<bool>) -> Result<String> {
        let start = Instant::now();
        while start.elapsed() < RESULT {
            if is_there(self)? {
                return Ok(format!("done, in chat.db after {:.1} s", start.elapsed().as_secs_f32()));
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("chat.db does not have the result")
    }

    fn replied(&self, message: &Message, before: i64) -> Result<String> {
        self.result(|check| {
            let sent = check.db.sent_after(Some(&message.chat), before)?;
            Ok(sent.iter().any(|sent| sent.reply_to.as_ref().is_some_and(|to| to.message == message.guid)))
        })
    }

    fn own_chat(&self) -> Result<Chat> {
        if self.in_group {
            return self.group();
        }
        let chat = self.db.chats()?.into_iter().find(|chat| !chat.is_group && chat.identifier == self.own[0]);
        chat.context("there is no conversation of the owner with himself")
    }

    /// The group that was made here, which has nobody in it but the owner.
    fn group(&self) -> Result<Chat> {
        let own = |member: &String| self.own.contains(member);
        let mut groups = self.db.chats()?.into_iter().filter(|chat| {
            let last = chat.last_message.is_some();
            chat.is_group && last && !chat.members.is_empty() && chat.members.iter().all(own)
        });
        let group = groups.next().context("there is no group of the owner with himself")?;
        ensure!(groups.next().is_none(), "there is more than one group of the owner with himself");
        self.message_in(&group)?;
        Ok(group)
    }

    fn message(&self) -> Result<Message> {
        self.message_in(&self.own_chat()?)
    }

    /// The newest message of these checks.
    fn message_in(&self, chat: &Chat) -> Result<Message> {
        let messages = self.db.before(&chat.guid, None, 100)?.messages;
        let marked =
            |part: &Part| matches!(part, Part::Text { runs, .. } if runs.iter().any(|run| run.text.starts_with(MARK)));
        let found = messages.into_iter().filter(|message| message.from_me && message.parts.iter().any(marked));
        found.max_by_key(|message| message.date).context("no message of these checks is there")
    }
}

fn text() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    format!("{MARK} {}", now.as_millis() % 100_000_000)
}
