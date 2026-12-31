//! Limits on connections, so that slow or idle clients cannot use up the server.

use std::io::{self, ErrorKind, IoSlice};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::serve::Listener;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{Instant, Sleep, sleep, timeout};

use crate::tls::Tls;

/// What one server allows its clients.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Connections open at once. The operating system keeps the next ones
    /// waiting.
    pub connections: usize,
    /// How long a client may take to agree on the encryption, if the server has one.
    pub handshake: Duration,
    /// How long a connection may stay open between requests.
    pub idle: Duration,
    /// From a request's first byte to the start of its reply.
    pub request: Duration,
    /// How long the client may take to read one reply.
    pub reply: Duration,
    /// Memory for replies that clients have not read yet.
    pub reply_bytes: usize,
    /// One caller's share of it.
    pub caller_reply_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 512,
            handshake: Duration::from_secs(10),
            idle: Duration::from_secs(30),
            request: Duration::from_secs(60),
            reply: Duration::from_secs(30),
            reply_bytes: 128 * 1024 * 1024,
            caller_reply_bytes: 32 * 1024 * 1024,
        }
    }
}

/// The bytes of a client, encrypted on their way or not.
trait Wire: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Wire for T {}

/// A client, its place among the connections, and its address.
struct Arrived<A> {
    stream: Box<dyn Wire>,
    place: Option<OwnedSemaphorePermit>,
    address: A,
}

/// Accepts a limited number of connections, each with time limits.
pub struct LimitedListener<L: Listener> {
    inner: L,
    places: Arc<Semaphore>,
    limits: Limits,
    tls: Option<Tls>,
    /// Beside each other, so that a slow client holds up nobody else.
    handshakes: JoinSet<Option<Arrived<L::Addr>>>,
}

impl<L: Listener<Addr: 'static>> LimitedListener<L> {
    pub fn new(inner: L, limits: Limits, tls: Option<Tls>) -> Self {
        let places = Arc::new(Semaphore::new(limits.connections));
        Self { inner, places, limits, tls, handshakes: JoinSet::new() }
    }

    fn admit(&self, arrived: Arrived<L::Addr>) -> (LimitedStream, L::Addr) {
        let Arrived { stream, place, address } = arrived;
        let (timer, limits) = (Box::pin(sleep(self.limits.idle)), self.limits);
        (LimitedStream { stream, phase: Phase::Idle, timer, limits, _place: place }, address)
    }
}

/// The next connection. A place is taken first, so handshakes are among the counted connections.
async fn arrive<L: Listener<Io = TcpStream>>(
    inner: &mut L, places: Arc<Semaphore>,
) -> (TcpStream, Option<OwnedSemaphorePermit>, L::Addr) {
    // The semaphore is never closed. If it were, no place would be needed.
    let place = places.acquire_owned().await.ok();
    let (stream, address) = inner.accept().await;
    // Replies are written whole, so waiting to fill a packet only delays them.
    let _ = stream.set_nodelay(true);
    (stream, place, address)
}

impl<L: Listener<Io = TcpStream, Addr: 'static>> Listener for LimitedListener<L> {
    type Io = LimitedStream;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, place, address) = tokio::select! {
                Some(done) = self.handshakes.join_next() => match done {
                    Ok(Some(arrived)) => return self.admit(arrived),
                    // This client failed. Its place is free again.
                    _ => continue,
                },
                arrived = arrive(&mut self.inner, Arc::clone(&self.places)) => arrived,
            };
            let Some(tls) = self.tls.clone() else {
                return self.admit(Arrived { stream: Box::new(stream), place, address });
            };
            let limit = self.limits.handshake;
            self.handshakes.spawn(async move {
                let stream = timeout(limit, tls.accept(stream)).await.ok()?.ok()?;
                Some(Arrived { stream: Box::new(stream), place, address })
            });
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Request,
    Reply,
}

/// A connection that fails once its present phase has taken too long.
pub struct LimitedStream {
    stream: Box<dyn Wire>,
    phase: Phase,
    timer: Pin<Box<Sleep>>,
    limits: Limits,
    _place: Option<OwnedSemaphorePermit>,
}

impl LimitedStream {
    fn enter(&mut self, phase: Phase) {
        self.phase = phase;
        let limit = match phase {
            Phase::Idle => self.limits.idle,
            Phase::Request => self.limits.request,
            Phase::Reply => self.limits.reply,
        };
        self.timer.as_mut().reset(Instant::now() + limit);
    }

    fn in_time<T>(
        &mut self, context: &mut Context<'_>, result: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if result.is_pending() {
            ready!(self.timer.as_mut().poll(context));
            return Poll::Ready(Err(ErrorKind::TimedOut.into()));
        }
        result
    }

    /// Time counts from a reply's first byte until all of it is sent, so a
    /// client that reads a little at a time gains nothing.
    fn write(
        &mut self, context: &mut Context<'_>,
        write: impl FnOnce(Pin<&mut dyn Wire>, &mut Context<'_>) -> Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if self.phase != Phase::Reply {
            self.enter(Phase::Reply);
        } else if self.timer.is_elapsed() {
            return Poll::Ready(Err(ErrorKind::TimedOut.into()));
        }
        let result = write(Pin::new(&mut *self.stream), context);
        self.in_time(context, result)
    }
}

impl AsyncRead for LimitedStream {
    fn poll_read(
        mut self: Pin<&mut Self>, context: &mut Context<'_>, buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buffer.filled().len();
        let result = Pin::new(&mut self.stream).poll_read(context, buffer);
        if self.phase == Phase::Idle && buffer.filled().len() > before {
            self.enter(Phase::Request);
        }
        self.in_time(context, result)
    }
}

impl AsyncWrite for LimitedStream {
    fn poll_write(
        mut self: Pin<&mut Self>, context: &mut Context<'_>, bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.write(context, |stream, context| stream.poll_write(context, bytes))
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>, context: &mut Context<'_>, parts: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.write(context, |stream, context| stream.poll_write_vectored(context, parts))
    }

    /// Without this, large replies would be copied to memory that is not counted.
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    /// The HTTP library flushes once it has written everything it holds.
    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_flush(context);
        if self.phase == Phase::Reply && matches!(result, Poll::Ready(Ok(()))) {
            self.enter(Phase::Idle);
        }
        self.in_time(context, result)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        // With encryption this says goodbye, which a client that reads nothing could hold up.
        let result = Pin::new(&mut self.stream).poll_shutdown(context);
        self.in_time(context, result)
    }
}
