use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::Response;
use futures_util::StreamExt;
use petrel_proto::{Hello, Seq};
use serde::Deserialize;
use tokio::time::{Instant, timeout};

use crate::app::App;
use crate::journal::OVER;

const PING: Duration = Duration::from_secs(20);
/// A client that says nothing for this long, not even to a ping, is gone.
const SILENCE: Duration = Duration::from_secs(50);
/// A client that takes longer for one frame resumes later.
const SLOW: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
pub struct From {
    epoch: Option<String>,
    after: Option<Seq>,
}

pub async fn open(State(app): State<Arc<App>>, Query(from): Query<From>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.max_message_size(64 * 1024).on_upgrade(async move |socket| {
        // An error only means that the client left.
        let _ = serve(&app, from, socket).await;
    })
}

type Ended = Box<dyn std::error::Error + Send + Sync>;

async fn serve(app: &App, from: From, mut socket: WebSocket) -> Result<(), Ended> {
    // Before the journal is read, so that nothing falls in between.
    let mut live = app.journal.subscribe();
    let (epoch, now) = app.journal.position()?;
    let mut last = from.after.filter(|_| from.epoch.as_ref() == Some(&epoch)).unwrap_or(-1);
    let resumed = last >= 0 && app.journal.after(last, 1)?.is_some();
    if !resumed {
        last = now;
    }
    let hello = Hello { epoch, seq: now, resumed, link: app.link() };
    write(&mut socket, serde_json::to_string(&hello)?).await?;
    loop {
        let missed = app.journal.after(last, 200)?.ok_or("the journal moved on")?;
        let Some(newest) = missed.last().and_then(|frame| frame.seq) else { break };
        for frame in missed {
            write(&mut socket, frame.json.to_string()).await?;
        }
        last = newest;
    }
    let mut heard = Instant::now();
    let mut ping = tokio::time::interval_at(heard + PING, PING);
    loop {
        tokio::select! {
            // One that was too slow lost frames: it comes back with its last number.
            frame = live.recv() => {
                let frame = frame?;
                if frame.name == OVER {
                    return Err("the database was replaced".into());
                }
                if frame.seq.is_none_or(|seq| seq > last) {
                    last = frame.seq.unwrap_or(last);
                    write(&mut socket, frame.json.to_string()).await?;
                }
            }
            message = socket.next() => {
                if matches!(message.ok_or("closed")??, Message::Close(_)) {
                    return Ok(());
                }
                heard = Instant::now();
            }
            _ = ping.tick() => {
                if heard.elapsed() > SILENCE {
                    return Err("silent".into());
                }
                timeout(SLOW, socket.send(Message::Ping(Default::default()))).await??;
            }
        }
    }
}

async fn write(socket: &mut WebSocket, json: String) -> Result<(), Ended> {
    Ok(timeout(SLOW, socket.send(Message::Text(json.into()))).await??)
}
