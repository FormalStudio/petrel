//! Marks the chats read that the Mac was too busy for when a client asked.

use std::sync::Arc;
use std::time::Duration;

use petrel_proto::ErrorCode;

use crate::app::{App, Result};
use crate::driver::Action;

/// How soon a Mac that was busy is asked again.
const AGAIN: Duration = Duration::from_secs(20);

pub async fn run(app: Arc<App>) {
    loop {
        if let Err(error) = go_round(&app).await {
            tracing::error!(%error, "the chats that wait to be marked read could not be gone through");
        }
        tokio::time::sleep(AGAIN).await;
    }
}

pub async fn go_round(app: &Arc<App>) -> Result<()> {
    for (guid, until) in app.journal.wanted_reads()? {
        let sought = guid.clone();
        let chat = app.read(move |db| db.chat(&sought)).await?;
        // What came after the reader looked was not read by anybody.
        let seen = |chat: &petrel_proto::Chat| {
            chat.last_message.as_ref().is_none_or(|last| last.from_me || last.date <= until)
        };
        let Some(chat) = chat.filter(|chat| chat.unread > 0 && seen(chat)) else {
            app.journal.forget_read(&guid, Some(until))?;
            continue;
        };
        match app.hands.perform(Action::MarkRead { chat, read: true }).await {
            // It can be the draft in this one chat, so the others are still tried.
            Err(refusal) if refusal.code == ErrorCode::Busy && !refusal.acted => {}
            Err(refusal) if !refusal.acted => {
                tracing::warn!(reason = refusal.message, "a chat that waited for it could not be marked read");
                app.journal.forget_read(&guid, Some(until))?;
            }
            _ => app.journal.forget_read(&guid, Some(until))?,
        }
    }
    Ok(())
}
