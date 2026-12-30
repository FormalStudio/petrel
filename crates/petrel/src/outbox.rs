//! Hands the queued messages to Messages, one after the other.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use petrel_proto::NewMessage;

use crate::app::{App, Result};
use crate::config::{OUTGOING, private_folder};
use crate::driver::{Action, Refusal};
use crate::journal::{Job, Order, not_sent, now};
use crate::script::{self, Content, ScriptError, Target};

/// Finished files stay a day, so that a slow upload to Apple still finds them.
const FILES_KEPT: Duration = Duration::from_secs(24 * 3600);

pub async fn run(app: Arc<App>) {
    let mut cleaned = None;
    loop {
        if let Err(error) = empty(&app).await {
            tracing::error!(%error, "the outbox stopped");
        }
        if cleaned.is_none_or(|at: tokio::time::Instant| at.elapsed() > Duration::from_secs(3600)) {
            cleaned = Some(tokio::time::Instant::now());
            remove_old(&app.paths.uploads(), &HashSet::new());
            // Whether Messages makes a copy of its own is up to Messages.
            match app.read(|db| db.names_in(OUTGOING)).await {
                Ok(used) => remove_old(&app.paths.outgoing(), &used),
                Err(error) => tracing::warn!(%error, "files that were sent could not be cleaned up"),
            }
            if let Err(error) = app.journal.forget_old_sends() {
                tracing::error!(%error, "old sends could not be removed");
            }
        }
        // The second is what a scheduled message can be late.
        let _ = tokio::time::timeout(Duration::from_secs(1), app.outbox.notified()).await;
    }
}

async fn empty(app: &Arc<App>) -> Result<()> {
    app.journal.send_due(now())?;
    while let Some(job) = app.journal.next_queued()? {
        // Its own row can only come after the ones there are now.
        let row = app.read(|db| db.last_row()).await?;
        if !app.journal.hand_over(&job, row)? {
            continue;
        }
        let handed = hand(app, &job).await;
        app.journal.handed_over(&job)?;
        match handed {
            Ok(()) => {}
            Err(Handing::Refused(reason)) => app.journal.finish(&job, not_sent(reason))?,
            // Its row may still come. The watcher looks for it, and gives up after a minute.
            Err(Handing::Unclear(reason)) => tracing::warn!(id = job.id, reason, "a send has no clear answer"),
        }
    }
    Ok(())
}

enum Handing {
    Refused(String),
    Unclear(String),
}

impl From<ScriptError> for Handing {
    fn from(error: ScriptError) -> Self {
        match error {
            ScriptError::NoChat => Self::Refused(error.to_string()),
            ScriptError::Refused(reason) => Self::Refused(reason),
            ScriptError::Unclear(reason) => Self::Unclear(reason),
        }
    }
}

impl From<Refusal> for Handing {
    fn from(refusal: Refusal) -> Self {
        if refusal.acted { Self::Unclear(refusal.message) } else { Self::Refused(refusal.message) }
    }
}

async fn hand(app: &Arc<App>, job: &Job) -> std::result::Result<(), Handing> {
    match &job.order {
        Order::Chat { chat, message: NewMessage { reply_to: Some(target), text: Some(text), .. } } => {
            let guid = target.message.clone();
            let found = app.read(move |db| db.message(&guid)).await?;
            let message = found
                .filter(|message| message.chat == *chat)
                .ok_or_else(|| Handing::Refused("the message to reply to is not in this chat".to_owned()))?;
            Ok(app.hands.perform(Action::Reply { message, part: target.part, text: text.clone() }).await?)
        }
        Order::Chat { chat, message } => {
            let guid = chat.clone();
            let address = app.read(move |db| db.misfiled(&guid)).await?;
            let content = match &message.upload {
                Some(upload) => {
                    let name = message.name.as_deref().unwrap_or("file");
                    let file = place(app, upload, &job.id, name)
                        .map_err(|error| Handing::Refused(format!("the file cannot be given to Messages: {error}")))?;
                    Sent::File(file)
                }
                None => Sent::Text(message.text.as_deref().unwrap_or_default()),
            };
            let Some(address) = address else {
                return match script::send(Target::Chat(chat), content.as_content()).await {
                    // Scripts do not get every chat that is in the database under the id it has there.
                    Err(ScriptError::NoChat) => {
                        let guid = chat.clone();
                        let address = app.read(move |db| db.direct_over_imessage(&guid)).await?;
                        let address = address.ok_or(ScriptError::NoChat)?;
                        tracing::warn!(id = job.id, "Messages does not have the chat, and its person gets it instead");
                        Ok(script::send(Target::Address(&address), content.as_content()).await?)
                    }
                    answer => Ok(answer?),
                };
            };
            Ok(script::send(Target::Address(&address), content.as_content()).await?)
        }
        Order::New { addresses, text } => match &addresses[..] {
            [address] => Ok(script::send(Target::Address(address), Content::Text(text)).await?),
            _ => {
                let action = Action::Compose { addresses: addresses.clone(), text: text.clone() };
                Ok(app.hands.perform(action).await?)
            }
        },
    }
}

enum Sent<'a> {
    Text(&'a str),
    File(PathBuf),
}

impl Sent<'_> {
    fn as_content(&self) -> Content<'_> {
        match self {
            Self::Text(text) => Content::Text(text),
            Self::File(file) => Content::File(file),
        }
    }
}

/// Puts an upload under its own name where Messages can read it.
fn place(app: &App, upload: &str, id: &str, name: &str) -> anyhow::Result<PathBuf> {
    // They become paths here.
    anyhow::ensure!(is_id(upload) && is_id(id) && is_file_name(name), "its name cannot be used");
    private_folder(&app.paths.outgoing())?;
    let folder = app.paths.outgoing().join(id);
    private_folder(&folder)?;
    let file = folder.join(name);
    std::fs::copy(app.paths.uploads().join(upload), &file)?;
    Ok(file)
}

fn remove_old(folder: &Path, used: &HashSet<String>) {
    let old = SystemTime::now() - FILES_KEPT;
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.file_name().to_str().is_none_or(|name| used.contains(name)) {
            continue;
        }
        let Ok(data) = entry.metadata() else { continue };
        if data.modified().is_ok_and(|modified| modified < old) {
            let path = entry.path();
            let removed = if data.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
            if let Err(error) = removed {
                tracing::warn!(%error, "an old file could not be removed");
            }
        }
    }
}

/// An id is part of a path, so it may not say where else to go.
pub fn is_id(id: &str) -> bool {
    (1..=100).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

pub fn is_file_name(name: &str) -> bool {
    (1..=200).contains(&name.len())
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':'])
        && !name.contains(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_names_stay_in_their_folder() {
        assert!(is_id("4F0C-1_a") && !is_id("..") && !is_id("a/b") && !is_id(""));
        assert!(
            is_file_name("Foto 1 (a).png") && !is_file_name("../a") && !is_file_name(".a") && !is_file_name("a\nb")
        );
    }
}
