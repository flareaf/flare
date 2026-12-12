//! The body of a blob read (docs/guidelines/delivery.md D12, D13): what a
//! read task feeds and the connection takes. It holds the read's place
//! among its network's blob requests until it ends, tells the task when
//! the connection has taken the blob's last byte, which is when a member
//! device's read is counted, and gives back the read budget of bytes it
//! never served.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Bytes;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::Stream;

use crate::ratelimit::{self, Class, Limiter};
use crate::state::{AppState, Clock};
use crate::waiters::Place;

/// Chunks that may wait for a slow reader.
const BUFFERED: usize = 4;

/// One chunk of a read, or why it broke.
pub type Chunk = io::Result<Bytes>;

/// The read task's end of a body.
pub struct Feed {
    tx: mpsc::Sender<Chunk>,
    taken: oneshot::Receiver<()>,
}

impl Feed {
    /// Resolves when the connection drops its body.
    pub async fn closed(&self) {
        self.tx.closed().await;
    }
    /// Hands one chunk to the body; `false` once the body is gone.
    pub async fn send(&self, chunk: Chunk) -> bool {
        self.tx.send(chunk).await.is_ok()
    }

    /// Ends the body with an error.
    pub async fn fail(self, why: &'static str) {
        let broken = io::Error::new(io::ErrorKind::UnexpectedEof, why);
        let _ = self.tx.send(Err(broken)).await;
    }

    /// Waits until the connection has taken the last byte: `false` when the
    /// body was dropped first. The body ends only once the feed is dropped,
    /// so what follows this is done before the reader sees the end.
    pub async fn last_byte_taken(&mut self) -> bool {
        (&mut self.taken).await.is_ok()
    }
}

/// What the connection reads.
pub struct BlobBody {
    rx: mpsc::Receiver<Chunk>,
    taken: Option<oneshot::Sender<()>>,
    /// The bytes this read serves, and those the connection has taken.
    len: u64,
    yielded: u64,
    limiter: Arc<Limiter>,
    clock: Clock,
    network: String,
    place: Option<Place<String>>,
}

/// A body for a read of `len` bytes charged to `network`, holding `place`.
pub fn channel(app: &AppState, network: &str, len: u64, place: Place<String>) -> (Feed, BlobBody) {
    let (tx, rx) = mpsc::channel(BUFFERED);
    let (said, taken) = oneshot::channel();
    let body = BlobBody {
        rx,
        taken: Some(said),
        len,
        yielded: 0,
        limiter: app.limiter.clone(),
        clock: app.clock.clone(),
        network: network.to_owned(),
        place: Some(place),
    };
    (Feed { tx, taken }, body)
}

/// What `bytes` cost against `BlobReadBytes`.
pub fn read_cost(bytes: u64) -> u32 {
    ratelimit::kib(usize::try_from(bytes).unwrap_or(usize::MAX))
}

impl Stream for BlobBody {
    type Item = Chunk;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Chunk>> {
        let this = self.get_mut();
        let next = this.rx.poll_recv(cx);
        if matches!(next, Poll::Ready(None)) {
            this.finish();
        }
        if let Poll::Ready(Some(Ok(chunk))) = &next {
            this.yielded += u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            if this.yielded >= this.len
                && let Some(said) = this.taken.take()
            {
                let _ = said.send(());
            }
        }
        next
    }
}

impl BlobBody {
    /// Releases the place and unused budget exactly once, on EOF or drop.
    fn finish(&mut self) {
        if self.place.take().is_none() {
            return;
        }
        let unused = read_cost(self.len).saturating_sub(read_cost(self.yielded));
        if unused > 0 {
            self.limiter.refund(
                Class::BlobReadBytes,
                &self.network,
                unused,
                self.clock.now(),
            );
        }
    }
}

impl Drop for BlobBody {
    fn drop(&mut self) {
        self.finish();
    }
}
