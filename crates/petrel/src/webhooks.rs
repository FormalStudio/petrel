//! Posts events to the addresses that asked for them.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;

use crate::app::App;
use crate::journal::{Frame, Hook};

const FIRST_PAUSE: Duration = Duration::from_secs(2);
const LONGEST_PAUSE: Duration = Duration::from_secs(3600);
const GIVE_UP: Duration = Duration::from_secs(24 * 3600);

struct Trouble {
    since: Instant,
    pause: Duration,
    next: Instant,
}

pub async fn run(app: Arc<App>, client: reqwest::Client) {
    let mut frames = app.journal.subscribe();
    let mut troubles: HashMap<String, Trouble> = HashMap::new();
    loop {
        match app.journal.webhooks() {
            Ok(hooks) => {
                troubles.retain(|id, _| hooks.iter().any(|hook| hook.webhook.id == *id));
                let now = Instant::now();
                let due = hooks.iter().filter(|hook| troubles.get(&hook.webhook.id).is_none_or(|t| t.next <= now));
                let results = futures_util::future::join_all(due.map(|hook| async {
                    let give_up = troubles.get(&hook.webhook.id).is_some_and(|t| t.since.elapsed() > GIVE_UP);
                    (hook.webhook.id.clone(), deliver(&app, &client, hook, give_up).await)
                }));
                for (id, delivered) in results.await {
                    if delivered {
                        troubles.remove(&id);
                        continue;
                    }
                    let now = Instant::now();
                    let trouble = troubles.entry(id).or_insert(Trouble { since: now, pause: FIRST_PAUSE, next: now });
                    trouble.next = now + trouble.pause;
                    trouble.pause = (trouble.pause * 2).min(LONGEST_PAUSE);
                }
            }
            Err(error) => tracing::error!(%error, "the webhooks could not be read"),
        }
        let wait = troubles.values().map(|trouble| trouble.next).min().map_or(Duration::from_secs(3600), |next| {
            next.saturating_duration_since(Instant::now()).max(Duration::from_millis(100))
        });
        if let Ok(Err(RecvError::Closed)) = tokio::time::timeout(wait, frames.recv()).await {
            return;
        }
    }
}

/// Posts what the hook has not had yet, in order, and says whether it all arrived.
async fn deliver(app: &App, client: &reqwest::Client, hook: &Hook, mut give_up: bool) -> bool {
    let mut done = hook.done;
    loop {
        let frames = match app.journal.after(done, 100) {
            Ok(Some(frames)) => frames,
            // They are gone from the journal, so go on with what comes now.
            Ok(None) => match app.journal.position() {
                Ok((_, seq)) => return app.journal.webhook_done(&hook.webhook.id, seq).is_ok(),
                Err(_) => return false,
            },
            Err(_) => return false,
        };
        let Some(last) = frames.last().and_then(|frame| frame.seq) else { return true };
        for frame in &frames {
            let wanted = hook.webhook.events.is_empty() || hook.webhook.events.iter().any(|name| name == frame.name);
            if wanted && !post(client, hook, frame).await && !std::mem::take(&mut give_up) {
                return false;
            }
            if wanted && app.journal.webhook_done(&hook.webhook.id, frame.seq.unwrap_or(done)).is_err() {
                return false;
            }
        }
        if app.journal.webhook_done(&hook.webhook.id, last).is_err() {
            return false;
        }
        done = last;
    }
}

async fn post(client: &reqwest::Client, hook: &Hook, frame: &Frame) -> bool {
    let request = client
        .post(&hook.webhook.url)
        .header("Content-Type", "application/json")
        .header("Petrel-Signature", format!("sha256={}", sign(&hook.secret, frame.json.as_bytes())))
        .body(frame.json.to_string());
    match request.send().await {
        Ok(answer) if answer.status().is_success() => true,
        Ok(answer) => {
            tracing::warn!(hook = hook.webhook.id, status = answer.status().as_u16(), "a webhook was refused");
            false
        }
        Err(error) => {
            tracing::warn!(hook = hook.webhook.id, error = %error.without_url(), "a webhook did not arrive");
            false
        }
    }
}

pub fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(body);
    mac.finalize().into_bytes().iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_signature_is_the_one_of_the_standard() {
        let expected = "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8";
        assert_eq!(super::sign("key", b"The quick brown fox jumps over the lazy dog"), expected);
    }
}
