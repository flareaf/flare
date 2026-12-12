//! Connections that take too little (docs/guidelines/delivery.md D18): once
//! a write finds no room, the reader has `STALLED_AFTER` to take
//! `MIN_PROGRESS` bytes, or the write fails and the server closes the
//! connection, so a reader that stops reading, or takes a byte now and then,
//! lets go of what is buffered for it. Reads are never timed: a stream its
//! reader takes is open for as long as the reader wants. Nothing is logged:
//! a closed connection is the client's to notice.

use std::future::Future;
use std::io::{self, IoSlice};
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::serve::Listener;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Sleep;

use crate::service::stream::SEND_WITHIN;

/// How long a write may wait for the reader to take `MIN_PROGRESS`: what a
/// stream gives each line.
pub const STALLED_AFTER: Duration = SEND_WITHIN;
/// What a reader must take in `STALLED_AFTER` once the connection is
/// full: a kilobyte a second, which the slowest network a phone still uses
/// carries many times over.
pub const MIN_PROGRESS: usize = 64 << 10;

/// A connection whose writes fail once the reader, with the connection
/// full, takes less than `MIN_PROGRESS` in `after`.
pub struct Stalled<S> {
    inner: S,
    after: Duration,
    /// The deadline, made once and set again each time it is armed.
    deadline: Pin<Box<Sleep>>,
    /// What has been written since a write found no room; `None` while the
    /// deadline is not armed. Cleared once it reaches `MIN_PROGRESS`.
    since: Option<usize>,
}

impl<S> Stalled<S> {
    pub fn new(inner: S, after: Duration) -> Stalled<S> {
        Stalled {
            inner,
            after,
            deadline: Box::pin(tokio::time::sleep(after)),
            since: None,
        }
    }

    /// What a write that found no room answers: wait, until the deadline
    /// passes.
    fn waited<T>(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<T>> {
        if self.since.is_none() {
            let at = tokio::time::Instant::now() + self.after;
            self.deadline.as_mut().reset(at);
            self.since = Some(0);
        }
        match self.deadline.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the reader took too little",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }

    /// A write's answer, with the deadline it leaves.
    fn written(
        &mut self,
        cx: &mut Context<'_>,
        poll: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        match poll {
            Poll::Pending => self.waited(cx),
            Poll::Ready(Ok(wrote)) => {
                if let Some(since) = self.since {
                    let since = since + wrote;
                    self.since = (since < MIN_PROGRESS).then_some(since);
                }
                Poll::Ready(Ok(wrote))
            }
            failed => failed,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Stalled<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Stalled<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let poll = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.written(cx, poll)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let poll = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        this.written(cx, poll)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Pending => this.waited(cx),
            ready => ready,
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A TCP listener whose connections are `Stalled`.
pub struct StalledListener {
    listener: TcpListener,
    after: Duration,
}

impl StalledListener {
    pub fn new(listener: TcpListener, after: Duration) -> StalledListener {
        StalledListener { listener, after }
    }
}

impl Listener for StalledListener {
    type Io = Stalled<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, address) = Listener::accept(&mut self.listener).await;
        (Stalled::new(stream, self.after), address)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};
    use tokio::time::{Instant, sleep};

    use super::*;

    const AFTER: Duration = Duration::from_secs(60);

    /// A connection whose other end takes `piece` bytes every second, or
    /// nothing when `piece` is 0.
    fn connection(piece: usize) -> Stalled<DuplexStream> {
        let (ours, mut theirs) = duplex(4096);
        tokio::spawn(async move {
            let mut taken = vec![0u8; piece.max(1)];
            loop {
                sleep(Duration::from_secs(1)).await;
                if piece > 0 && !matches!(theirs.read(&mut taken).await, Ok(1..)) {
                    return;
                }
            }
        });
        Stalled::new(ours, AFTER)
    }

    /// Writes a kilobyte at a time until a write fails or `within` has
    /// passed, and says how long it went on.
    async fn write_for(mut writer: Stalled<DuplexStream>, within: Duration) -> Duration {
        let began = Instant::now();
        while began.elapsed() < within && writer.write_all(&[7; 1024]).await.is_ok() {}
        began.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_that_takes_nothing_is_let_go() {
        let went_on = write_for(connection(0), 10 * AFTER).await;
        assert!(went_on >= AFTER && went_on < AFTER + Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_that_takes_a_kilobyte_a_second_is_let_go() {
        // Sixty kilobytes a minute is under what it must take.
        let went_on = write_for(connection(1024), 10 * AFTER).await;
        assert!(went_on >= AFTER && went_on < AFTER + Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_that_keeps_up_is_kept() {
        // Four kilobytes a second, for ten minutes.
        let went_on = write_for(connection(4096), 10 * AFTER).await;
        assert!(went_on >= 10 * AFTER);
    }
}
