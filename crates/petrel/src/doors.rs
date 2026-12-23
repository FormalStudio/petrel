//! Limits how many connections without the token there are, and how long one may stay. Whoever reaches
//! the port could otherwise use up the files this process may open.

use std::collections::HashMap;
use std::io::{Error, Result};
use std::net::{IpAddr, Ipv6Addr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http::Request;
use axum_server::accept::Accept;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;
use tower_service::Service;

/// How many connections on which nobody has shown the token yet there can be.
const STRANGERS: usize = 128;
/// How long a connection may last on which nobody has shown the token.
const STRANGER: Duration = Duration::from_secs(30);
const NO_TOKEN: &str = "nobody showed the token";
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

/// The connections without the token, the oldest first.
#[derive(Default)]
struct Strangers(Mutex<Vec<Stranger>>);

struct Stranger {
    address: IpAddr,
    out: CancellationToken,
}

impl Strangers {
    /// When there are too many, one of the address with the most makes room: whoever comes with many
    /// keeps out nobody else.
    fn let_in(&self, address: IpAddr) -> CancellationToken {
        let address = match address.to_canonical() {
            // Whoever has one of these has the whole /64, but a local one says nothing of the others.
            IpAddr::V6(v6) if !v6.is_unicast_link_local() => (v6 & Ipv6Addr::from(!0_u128 << 64)).into(),
            address => address,
        };
        let mut strangers = self.lock();
        if strangers.len() >= STRANGERS {
            let mut counts = HashMap::<IpAddr, usize>::new();
            for stranger in &*strangers {
                *counts.entry(stranger.address).or_default() += 1;
            }
            let most = counts.values().max().copied();
            if let Some(at) = strangers.iter().position(|stranger| counts.get(&stranger.address).copied() == most) {
                strangers.remove(at).out.cancel();
            }
        }
        let out = CancellationToken::new();
        strangers.push(Stranger { address, out: out.clone() });
        out
    }

    fn forget(&self, out: &CancellationToken) {
        self.lock().retain(|stranger| stranger.out != *out);
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Stranger>> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Who is on a connection. Every request on it carries this.
#[derive(Clone)]
pub struct Visitor(Arc<Visit>);

struct Visit {
    strangers: Arc<Strangers>,
    out: CancellationToken,
    is_known: AtomicBool,
}

impl Visitor {
    fn new(strangers: Arc<Strangers>, address: IpAddr) -> Self {
        let out = strangers.let_in(address);
        Self(Arc::new(Visit { strangers, out, is_known: AtomicBool::new(false) }))
    }

    /// The token was shown.
    pub fn is_known(&self) {
        if !self.0.is_known.swap(true, Ordering::Relaxed) {
            self.0.strangers.forget(&self.0.out);
        }
    }
}

impl Drop for Visit {
    fn drop(&mut self) {
        self.strangers.forget(&self.out);
    }
}

#[derive(Clone)]
pub struct Doors<A> {
    inner: A,
    strangers: Arc<Strangers>,
}

impl<A> Doors<A> {
    pub fn new(inner: A) -> Self {
        Self { inner, strangers: Arc::default() }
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
        let visitor = match stream.peer_addr() {
            Ok(address) => Visitor::new(self.strangers.clone(), address.ip()),
            Err(error) => return Box::pin(async { Err(error) }),
        };
        let accepted = self.inner.accept(stream, service);
        Box::pin(async move {
            let accepted = visitor.0.out.run_until_cancelled(accepted).await;
            let (stream, service) = accepted.ok_or_else(|| Error::other(NO_TOKEN))??;
            Ok((Guarded::new(stream, visitor.clone()), Introduced { service, visitor }))
        })
    }
}

#[derive(Clone)]
pub struct Introduced<S> {
    service: S,
    visitor: Visitor,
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
        request.extensions_mut().insert(self.visitor.clone());
        self.service.call(request)
    }
}

/// A connection that ends when nobody shows the token on it.
pub struct Guarded<T> {
    stream: T,
    visitor: Visitor,
    /// None once it was reached.
    end: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl<T> Guarded<T> {
    fn new(stream: T, visitor: Visitor) -> Self {
        let out = visitor.0.out.clone();
        let end = async move {
            let _ = tokio::time::timeout(STRANGER, out.cancelled()).await;
        };
        Self { stream, visitor, end: Some(Box::pin(end)) }
    }

    /// Every direction has to ask: a client that never reads its answers leaves the server waiting to write.
    fn may_stay(&mut self, cx: &mut Context<'_>) -> Result<()> {
        if self.visitor.0.is_known.load(Ordering::Relaxed) {
            return Ok(());
        }
        if self.end.as_mut().is_some_and(|end| end.as_mut().poll(cx).is_pending()) {
            return Ok(());
        }
        self.end = None;
        Err(Error::other(NO_TOKEN))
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
    fn whoever_comes_with_many_keeps_out_nobody_else() {
        let strangers = Arc::<Strangers>::default();
        let come = |address: &str| Visitor::new(strangers.clone(), address.parse().unwrap());
        let is_out = |visitor: &Visitor| visitor.0.out.is_cancelled();
        let owner = come("192.0.2.1");
        let mut many: Vec<_> = (0..STRANGERS).map(|n| come(&format!("2001:db8::{n:x}"))).collect();
        many.extend((0..STRANGERS).map(|_| come("::ffff:192.0.2.2")));
        many.extend((0..STRANGERS).map(|_| come("fe80::2")));
        assert!(!is_out(&owner) && many.iter().filter(|visitor| !is_out(visitor)).count() == STRANGERS - 1);
        owner.is_known();
        many.extend((0..STRANGERS).map(|_| come("192.0.2.1")));
        assert!(!is_out(&owner), "who showed the token is no stranger");
        many.clear();
        assert!(strangers.lock().is_empty());
    }

    /// The connection has to end by itself for a stranger, and to stay for who showed the token.
    async fn lasts(known: bool) -> bool {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let (mut stream, service) = Doors::new(DefaultAcceptor::new()).accept(stream, ()).await.unwrap();
        if known {
            service.visitor.is_known();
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
        let visitor = Visitor::new(Arc::default(), [127, 0, 0, 1].into());
        tokio::time::pause();
        let mut stream = Guarded::new(near, visitor);
        let written = tokio::time::timeout(STRANGER * 2, stream.write_all(&[0; 64])).await;
        assert!(written.unwrap().is_err());
        assert!(stream.flush().await.is_err(), "it stays over");
    }

    #[tokio::test]
    async fn who_has_the_token_stays() {
        assert!(lasts(true).await);
    }
}
