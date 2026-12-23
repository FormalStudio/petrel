//! Limits how many connections there are at once, and how long one without the token may stay.
//! Whoever reaches the port could otherwise use up the files this process may open.

use std::collections::HashMap;
use std::io::{Error, Result};
use std::net::{IpAddr, Ipv6Addr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http::Request;
use axum_server::accept::Accept;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::Sleep;
use tower_service::Service;

/// More than the devices of one person need.
const CONNECTIONS: usize = 256;
/// From one address, so that nobody can take all of them. A proxy such as Tailscale's brings every
/// device in under its own.
const FROM_ONE: usize = 128;
/// How long a connection may last on which nobody has shown the token.
const STRANGER: Duration = Duration::from_secs(30);
/// What the connections, databases, scripts and converters need together.
const FILES: libc::rlim_t = 2048;

/// macOS gives a program 256 files unless it asks for more.
pub fn allow_files() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: both calls get a valid place for the limit.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < FILES {
            limit.rlim_cur = FILES.min(limit.rlim_max);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

#[derive(Default)]
struct Places(Mutex<HashMap<IpAddr, usize>>);

struct Place {
    places: Arc<Places>,
    address: IpAddr,
}

impl Places {
    fn take(self: &Arc<Self>, address: IpAddr) -> Option<Place> {
        let address = match address.to_canonical() {
            // Whoever has one of these has the whole /64.
            IpAddr::V6(v6) => (v6 & Ipv6Addr::from(!0_u128 << 64)).into(),
            v4 => v4,
        };
        let mut taken = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if taken.values().sum::<usize>() >= CONNECTIONS {
            return None;
        }
        let here = taken.entry(address).or_default();
        if *here >= FROM_ONE {
            return None;
        }
        *here += 1;
        Some(Place { places: self.clone(), address })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut taken = self.places.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(here) = taken.get_mut(&self.address) {
            *here -= 1;
            if *here == 0 {
                taken.remove(&self.address);
            }
        }
    }
}

/// Whether the token was shown on a connection. Every request on it carries this.
#[derive(Clone, Default)]
pub struct Known(Arc<AtomicBool>);

impl Known {
    pub fn set(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
pub struct Doors<A> {
    inner: A,
    places: Arc<Places>,
}

impl<A> Doors<A> {
    pub fn new(inner: A) -> Self {
        Self { inner, places: Arc::default() }
    }
}

impl<A, S> Accept<TcpStream, S> for Doors<A>
where
    A: Accept<TcpStream, S, Future: Send + 'static>,
{
    type Stream = Guarded<A::Stream>;
    type Service = Introduced<A::Service>;
    type Future = Pin<Box<dyn Future<Output = Result<(Self::Stream, Self::Service)>> + Send>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let place = match stream.peer_addr() {
            Ok(address) => self.places.take(address.ip()),
            Err(error) => return Box::pin(async { Err(error) }),
        };
        let Some(place) = place else {
            return Box::pin(async { Err(Error::other("there are too many connections")) });
        };
        let accepted = self.inner.accept(stream, service);
        Box::pin(async move {
            let (stream, service) = accepted.await?;
            let known = Known::default();
            let end = Some(Box::pin(tokio::time::sleep(STRANGER)));
            Ok((Guarded { stream, known: known.clone(), end, _place: place }, Introduced { service, known }))
        })
    }
}

#[derive(Clone)]
pub struct Introduced<S> {
    service: S,
    known: Known,
}

impl<S, B> Service<Request<B>> for Introduced<S>
where
    S: Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), S::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<B>) -> S::Future {
        request.extensions_mut().insert(self.known.clone());
        self.service.call(request)
    }
}

/// A connection that gives its place back when it is over.
pub struct Guarded<T> {
    stream: T,
    known: Known,
    end: Option<Pin<Box<Sleep>>>,
    _place: Place,
}

impl<T> Guarded<T> {
    /// Every direction has to ask: a client that never reads its answers leaves the server waiting to write.
    fn may_stay(&mut self, cx: &mut Context<'_>) -> Result<()> {
        if self.known.get() {
            self.end = None;
        }
        if let Some(end) = &mut self.end
            && (end.is_elapsed() || end.as_mut().poll(cx).is_ready())
        {
            return Err(Error::other("nobody showed the token"));
        }
        Ok(())
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Guarded<T> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, into: &mut ReadBuf<'_>) -> Poll<Result<()>> {
        self.may_stay(cx)?;
        Pin::new(&mut self.stream).poll_read(cx, into)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Guarded<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, from: &[u8]) -> Poll<Result<usize>> {
        self.may_stay(cx)?;
        Pin::new(&mut self.stream).poll_write(cx, from)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        from: &[std::io::IoSlice<'_>],
    ) -> Poll<Result<usize>> {
        self.may_stay(cx)?;
        Pin::new(&mut self.stream).poll_write_vectored(cx, from)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.may_stay(cx)?;
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.may_stay(cx)?;
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use axum_server::accept::DefaultAcceptor;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn one_address_cannot_take_all_places_and_gives_its_own_back() {
        let places = Arc::<Places>::default();
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        let mut taken: Vec<_> = (0..FROM_ONE).map(|n| places.take(ip(&format!("2001:db8::{n:x}"))).unwrap()).collect();
        assert!(places.take(ip("2001:db8::ffff")).is_none(), "the same /64");
        taken.extend((0..FROM_ONE).map(|_| places.take(ip("::ffff:192.0.2.1")).unwrap()));
        assert!(places.take(ip("192.0.2.1")).is_none());
        assert!(places.take(ip("192.0.2.2")).is_none(), "all are taken");
        taken.clear();
        assert!(places.0.lock().unwrap().is_empty());
    }

    /// The connection has to end by itself for a stranger, and to stay for who showed the token.
    async fn lasts(known: bool) -> bool {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let (mut stream, service) = Doors::new(DefaultAcceptor::new()).accept(stream, ()).await.unwrap();
        if known {
            service.known.set();
        }
        tokio::time::pause();
        tokio::time::timeout(STRANGER * 2, stream.read_u8()).await.is_err()
    }

    #[tokio::test]
    async fn a_stranger_is_shown_out() {
        assert!(!lasts(false).await);
    }

    #[tokio::test]
    async fn a_stranger_who_reads_no_answers_is_shown_out_too() {
        let (near, _far) = tokio::io::duplex(16);
        let place = Arc::<Places>::default().take([127, 0, 0, 1].into()).unwrap();
        tokio::time::pause();
        let end = Some(Box::pin(tokio::time::sleep(STRANGER)));
        let mut stream = Guarded { stream: near, known: Known::default(), end, _place: place };
        let written = tokio::time::timeout(STRANGER * 2, stream.write_all(&[0; 64])).await;
        assert!(written.unwrap().is_err());
        assert!(stream.flush().await.is_err(), "it stays over");
    }

    #[tokio::test]
    async fn who_has_the_token_stays() {
        assert!(lasts(true).await);
    }
}
