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
use tokio::time::{Instant, Sleep, sleep};

/// What one server allows its clients.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Connections open at once. The operating system keeps the next ones
    /// waiting.
    pub connections: usize,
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
            idle: Duration::from_secs(30),
            request: Duration::from_secs(60),
            reply: Duration::from_secs(30),
            reply_bytes: 128 * 1024 * 1024,
            caller_reply_bytes: 32 * 1024 * 1024,
        }
    }
}

/// Accepts a limited number of connections, each with time limits.
pub struct LimitedListener<L> {
    inner: L,
    places: Arc<Semaphore>,
    limits: Limits,
}

impl<L> LimitedListener<L> {
    pub fn new(inner: L, limits: Limits) -> Self {
        Self { inner, places: Arc::new(Semaphore::new(limits.connections)), limits }
    }
}

impl<L: Listener<Io = TcpStream>> Listener for LimitedListener<L> {
    type Io = LimitedStream;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        // The semaphore is never closed. If it were, no place would be needed.
        let place = Arc::clone(&self.places).acquire_owned().await.ok();
        let (stream, address) = self.inner.accept().await;
        // Replies are written whole, so waiting to fill a packet only delays them.
        let _ = stream.set_nodelay(true);
        let timer = Box::pin(sleep(self.limits.idle));
        let limits = self.limits;
        (LimitedStream { stream, phase: Phase::Idle, timer, limits, _place: place }, address)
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
    stream: TcpStream,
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
        write: impl FnOnce(Pin<&mut TcpStream>, &mut Context<'_>) -> Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if self.phase != Phase::Reply {
            self.enter(Phase::Reply);
        } else if self.timer.is_elapsed() {
            return Poll::Ready(Err(ErrorKind::TimedOut.into()));
        }
        let result = write(Pin::new(&mut self.stream), context);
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
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}
