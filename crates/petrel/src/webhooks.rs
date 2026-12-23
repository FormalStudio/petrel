//! Posts events to the addresses that asked for them.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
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

/// Reaches the internet, and in the local network and on this Mac only what `webhook_hosts` names. Whoever
/// has the token could otherwise post to the services of everybody who uses this Mac.
pub struct Courier {
    named: Vec<String>,
    public: reqwest::Client,
    local: reqwest::Client,
}

impl Courier {
    pub fn new(named: Vec<String>) -> Result<Self> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        // A proxy would look the name up itself, past `PublicOnly`.
        let builder = || {
            let builder = reqwest::Client::builder().timeout(Duration::from_secs(10)).no_proxy();
            builder.redirect(reqwest::redirect::Policy::none()).user_agent("Petrel")
        };
        let public = builder().dns_resolver(Arc::new(PublicOnly)).build()?;
        Ok(Self { named, public, local: builder().build()? })
    }

    /// The client that may post there.
    fn client(&self, url: &Url) -> Option<&reqwest::Client> {
        let host = url.host_str()?;
        let place = format!("{host}:{}", url.port_or_known_default()?);
        if self.named.iter().any(|named| named.eq_ignore_ascii_case(&place)) {
            return Some(&self.local);
        }
        // An address is not looked up, so the resolver never sees it.
        let address = host.trim_matches(['[', ']']).parse::<IpAddr>();
        address.map_or(true, is_public).then_some(&self.public)
    }

    /// Whether a hook to this URL would be refused now.
    pub async fn refuses(&self, url: &Url) -> bool {
        match (self.client(url), url.host_str(), url.port_or_known_default()) {
            (Some(client), Some(host), Some(port)) if std::ptr::eq(client, &self.public) => {
                // A name that cannot be looked up now may be there later, and is checked again then.
                let found = tokio::net::lookup_host((host.trim_matches(['[', ']']), port)).await;
                found.is_ok_and(|mut found| found.any(|address| !is_public(address.ip())))
            }
            (client, ..) => client.is_none(),
        }
    }
}

struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if found.iter().any(|address| !is_public(address.ip())) {
                return Err("it is in the local network, and webhook_hosts does not name it".into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                // Carrier NAT, which Tailscale uses, protocol assignments and benchmarks.
                || (a == 100 && b & 0xc0 == 64)
                || (a, b, c) == (192, 0, 0)
                || (a == 198 && b & 0xfe == 18))
        }
        IpAddr::V6(v6) => {
            let part = v6.segments();
            let inner = |high: u16, low: u16| {
                let [[a, b], [c, d]] = [high.to_be_bytes(), low.to_be_bytes()];
                is_public(Ipv4Addr::new(a, b, c, d).into())
            };
            match part {
                [0, 0, 0, 0, 0, 0xffff, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => inner(high, low),
                [0x2002, high, low, ..] => inner(high, low),
                // Everything handed out to the internet so far.
                _ => part[0] & 0xe000 == 0x2000,
            }
        }
    }
}

pub async fn run(app: Arc<App>) {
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
                    (hook.webhook.id.clone(), deliver(&app, hook, give_up).await)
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
async fn deliver(app: &App, hook: &Hook, mut give_up: bool) -> bool {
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
            if wanted && !post(&app.courier, hook, frame).await && !std::mem::take(&mut give_up) {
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

async fn post(courier: &Courier, hook: &Hook, frame: &Frame) -> bool {
    let Some(client) = hook.webhook.url.parse().ok().and_then(|url| courier.client(&url)) else {
        tracing::warn!(hook = hook.webhook.id, "webhook_hosts does not name the address of a webhook");
        return false;
    };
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
    use super::Courier;

    #[tokio::test]
    async fn only_named_places_are_reached_in_the_local_network() {
        let courier = Courier::new(vec!["127.0.0.1:5678".into(), "localhost:80".into()]).unwrap();
        for (url, refused) in [
            ("http://127.0.0.1:5678/hook", false),
            ("http://localhost/hook", false),
            ("https://1.1.1.1/", false),
            ("https://[2606:4700:4700::1111]/", false),
            ("http://127.0.0.1:3773/", true),
            ("http://2130706433:3773/", true),
            ("http://localhost:3773/", true),
            ("http://0.0.0.0/", true),
            ("http://192.168.86.1/", true),
            ("http://100.87.8.31/", true),
            ("http://169.254.169.254/", true),
            ("http://[::1]:3773/", true),
            ("http://[::]/", true),
            ("http://[::ffff:127.0.0.1]/", true),
            ("http://[64:ff9b::7f00:1]/", true),
            ("http://[fe80::1]/", true),
            ("http://[fd00::1]/", true),
        ] {
            assert_eq!(courier.refuses(&url.parse().unwrap()).await, refused, "{url}");
        }
    }

    #[tokio::test]
    async fn a_name_is_checked_again_when_it_is_posted_to() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://localhost:{}/", listener.local_addr().unwrap().port());
        let courier = Courier::new(Vec::new()).unwrap();
        let error = courier.client(&url.parse().unwrap()).unwrap().post(url).send().await.unwrap_err();
        assert!(format!("{error:?}").contains("webhook_hosts"), "{error:?}");
    }

    #[test]
    fn a_signature_is_the_one_of_the_standard() {
        let expected = "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8";
        assert_eq!(super::sign("key", b"The quick brown fox jumps over the lazy dog"), expected);
    }
}
