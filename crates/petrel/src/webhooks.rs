//! Posts events to the addresses that asked for them.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use sha2::Sha256;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::app::App;
use crate::journal::{Frame, Hook};

const FIRST_PAUSE: Duration = Duration::from_secs(2);
const LONGEST_PAUSE: Duration = Duration::from_secs(3600);
const GIVE_UP: Duration = Duration::from_secs(24 * 3600);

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
        address.map_or(true, is_outside).then_some(&self.public)
    }

    /// Whether a hook to this URL would be refused now.
    pub async fn refuses(&self, url: &Url) -> bool {
        match (self.client(url), url.host_str(), url.port_or_known_default()) {
            (Some(client), Some(host), Some(port)) if std::ptr::eq(client, &self.public) => {
                // A name that cannot be looked up now may be there later, and is checked again then.
                let found = tokio::net::lookup_host((host.trim_matches(['[', ']']), port)).await;
                found.is_ok_and(|mut found| found.any(|address| !is_outside(address.ip())))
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
            if found.iter().any(|address| !is_outside(address.ip())) {
                return Err("it is in the local network, and webhook_hosts does not name it".into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

/// Neither this Mac nor in its network. Those can have public addresses too, which come and go.
fn is_outside(address: IpAddr) -> bool {
    match own_networks() {
        Ok(own) => is_public(address, &own),
        Err(error) => {
            tracing::warn!(%error, "the networks of this Mac could not be read");
            false
        }
    }
}

/// An address of this Mac, with the mask of its network.
type Network = (IpAddr, IpAddr);

fn own_networks() -> std::io::Result<Vec<Network>> {
    let mut first = std::ptr::null_mut();
    // SAFETY: it makes the list that `freeifaddrs` takes back below.
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut networks = Vec::new();
    let mut next = first;
    // SAFETY: every entry of the list is valid until it is freed.
    while let Some(entry) = unsafe { next.as_ref() } {
        // SAFETY: both are null or socket addresses of the family they name.
        if let Some(address) = unsafe { ip(entry.ifa_addr, None) } {
            let mask = unsafe { ip(entry.ifa_netmask, Some(address)) };
            let whole = if address.is_ipv4() { Ipv4Addr::BROADCAST.into() } else { Ipv6Addr::from(u128::MAX).into() };
            networks.push((address, mask.unwrap_or(whole)));
        }
        next = entry.ifa_next;
    }
    // SAFETY: nothing of the list is used any more.
    unsafe { libc::freeifaddrs(first) };
    Ok(networks)
}

/// macOS leaves the family of a mask empty, so it is read as the one of its address, and cuts the zeros
/// off its end.
///
/// # Safety
/// `socket` is null or points to a socket address that is as long as it says, or else its family.
unsafe fn ip(socket: *const libc::sockaddr, like: Option<IpAddr>) -> Option<IpAddr> {
    // SAFETY: promised by the caller, and the first two bytes are always there.
    let family = unsafe { (&raw const (*std::ptr::NonNull::new(socket.cast_mut())?.as_ptr()).sa_family).read() };
    let family = like.map_or(family.into(), |address| if address.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 });
    match family {
        libc::AF_INET => {
            // SAFETY: promised by the caller, for this family.
            let found = unsafe { whole::<libc::sockaddr_in>(socket) };
            Some(Ipv4Addr::from(found.sin_addr.s_addr.to_ne_bytes()).into())
        }
        libc::AF_INET6 => {
            // SAFETY: as above.
            let found = unsafe { whole::<libc::sockaddr_in6>(socket) };
            Some(Ipv6Addr::from(found.sin6_addr.s6_addr).into())
        }
        _ => None,
    }
}

/// # Safety
/// `socket` is as long as it says, or as `T` where it does not say, and any bytes make a `T`.
unsafe fn whole<T>(socket: *const libc::sockaddr) -> T {
    #[cfg(target_os = "macos")]
    // SAFETY: the length is the first byte.
    let length = usize::from(unsafe { socket.cast::<u8>().read() }).min(size_of::<T>());
    #[cfg(not(target_os = "macos"))]
    let length = size_of::<T>();
    let mut whole = std::mem::MaybeUninit::<T>::zeroed();
    // SAFETY: `length` is within both, and the rest is zero.
    unsafe {
        std::ptr::copy_nonoverlapping(socket.cast::<u8>(), whole.as_mut_ptr().cast(), length);
        whole.assume_init()
    }
}

fn shares_network(address: IpAddr, (own, mask): Network) -> bool {
    match (address, own, mask) {
        (IpAddr::V4(address), IpAddr::V4(own), IpAddr::V4(mask)) => {
            address == own || (!mask.is_unspecified() && address & mask == own & mask)
        }
        // Neighbours are in the same /64 also when the address was given out alone.
        (IpAddr::V6(address), IpAddr::V6(own), IpAddr::V6(mask)) => {
            let mask = mask & Ipv6Addr::from(!0_u128 << 64);
            address == own || (!mask.is_unspecified() && address & mask == own & mask)
        }
        _ => false,
    }
}

fn is_public(address: IpAddr, own: &[Network]) -> bool {
    if own.iter().any(|network| shares_network(address, *network)) {
        return false;
    }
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
                is_public(Ipv4Addr::new(a, b, c, d).into(), own)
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

/// Every webhook has a task of its own, so that a slow one holds up no other.
pub async fn run(app: Arc<App>) {
    let mut frames = app.journal.subscribe();
    let mut tasks: HashMap<String, JoinHandle<()>> = HashMap::new();
    loop {
        match app.journal.webhooks() {
            Ok(hooks) => {
                tasks.retain(|id, task| {
                    let stays = !task.is_finished() && hooks.iter().any(|hook| hook.webhook.id == *id);
                    if !stays {
                        task.abort();
                    }
                    stays
                });
                for Hook { webhook, .. } in hooks {
                    let work = || tokio::spawn(keep_up(app.clone(), webhook.id.clone()));
                    tasks.entry(webhook.id.clone()).or_insert_with(work);
                }
            }
            Err(error) => tracing::error!(%error, "the webhooks could not be read"),
        }
        if let Ok(Err(RecvError::Closed)) = tokio::time::timeout(LONGEST_PAUSE, frames.recv()).await {
            return;
        }
    }
}

/// Lasts as long as the webhook.
async fn keep_up(app: Arc<App>, id: String) {
    let mut frames = app.journal.subscribe();
    let mut trouble: Option<(Instant, Duration)> = None;
    loop {
        let hook = match app.journal.webhooks() {
            Ok(hooks) => hooks.into_iter().find(|hook| hook.webhook.id == id),
            Err(_) => None,
        };
        let Some(hook) = hook else { return };
        let give_up = trouble.is_some_and(|(since, _)| since.elapsed() > GIVE_UP);
        if deliver(&app, &hook, give_up).await {
            trouble = None;
            // One that was missed changes nothing: the journal has them all.
            if let Err(RecvError::Closed) = frames.recv().await {
                return;
            }
        } else {
            let (since, pause) = trouble.unwrap_or((Instant::now(), FIRST_PAUSE));
            tokio::time::sleep(pause).await;
            trouble = Some((since, (pause * 2).min(LONGEST_PAUSE)));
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
    use std::net::IpAddr;

    use super::{Courier, is_public, own_networks};

    #[test]
    fn a_public_address_in_the_own_network_is_not_outside() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        let own = [
            (ip("2001:db8:1:2::10"), ip("ffff:ffff:ffff:ffff::")),
            (ip("203.0.113.9"), ip("255.255.255.0")),
            (ip("2001:db8:9:9::5"), ip("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff")),
            // A tunnel that carries everything.
            (ip("198.51.100.7"), ip("0.0.0.0")),
        ];
        for near in [
            "2001:db8:9:9::6",
            "2001:db8:1:2::10",
            "2001:db8:1:2::99",
            "203.0.113.200",
            "::ffff:203.0.113.9",
            "198.51.100.7",
        ] {
            assert!(!is_public(ip(near), &own), "{near}");
        }
        for far in ["2001:db8:1:3::1", "203.0.114.1", "198.51.100.8"] {
            assert!(is_public(ip(far), &own), "{far}");
        }
    }

    #[test]
    fn the_loopback_network_is_found_with_its_mask() {
        let loopback = ("127.0.0.1".parse().unwrap(), "255.0.0.0".parse().unwrap());
        assert!(own_networks().unwrap().contains(&loopback));
    }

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
