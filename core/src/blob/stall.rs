//! A transfer ends when it stops moving, never at a fixed length: a whole
//! file may take minutes, a stalled one is resumed later from its offset.
//! Moving is measured from the bytes themselves, apart from the progress a
//! view is shown (docs/guidelines/delivery.md D12).

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::AsyncWrite;

use super::BlobError;

/// The last time a transfer moved, as the progress it reports.
pub(crate) struct Beat {
    start: Instant,
    last: AtomicU64,
}

impl Beat {
    pub(crate) fn new() -> Self {
        Self {
            start: Instant::now(),
            last: AtomicU64::new(0),
        }
    }

    pub(crate) fn tick(&self) {
        let now = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last.store(now, Ordering::Relaxed);
    }

    fn quiet(&self) -> Duration {
        let last = Duration::from_millis(self.last.load(Ordering::Relaxed));
        self.start.elapsed().saturating_sub(last)
    }
}

/// `work` runs while `beat` ticks at least once every `stall`; a quieter
/// transfer is interrupted, its partial state kept for the next attempt.
pub(crate) async fn bounded<T>(
    beat: &Beat,
    stall: Duration,
    work: impl Future<Output = Result<T, BlobError>>,
) -> Result<T, BlobError> {
    tokio::pin!(work);
    loop {
        let wait = stall
            .saturating_sub(beat.quiet())
            .max(Duration::from_millis(100));
        tokio::select! {
            result = &mut work => return result,
            () = tokio::time::sleep(wait) => {
                if beat.quiet() >= stall {
                    return Err(BlobError::Interrupted);
                }
            }
        }
    }
}

/// The file a download writes to: every write that takes a byte is a beat,
/// so a slow but continuous transfer is never taken for a stalled one.
pub(crate) struct Ticking<'a, W> {
    inner: &'a mut W,
    beat: Option<&'a Beat>,
}

impl<'a, W> Ticking<'a, W> {
    pub(crate) fn new(inner: &'a mut W, beat: Option<&'a Beat>) -> Self {
        Self { inner, beat }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for Ticking<'_, W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut *self.inner).poll_write(cx, buf);
        if let (Poll::Ready(Ok(1..)), Some(beat)) = (&written, self.beat) {
            beat.tick();
        }
        written
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;

    const STALL: Duration = Duration::from_millis(300);

    /// Ten small writes, each well inside the stall bound, the whole well
    /// past it; untimed, the beat moves only as a view's progress would.
    async fn trickle(beat: &Beat, ticking: bool) -> Result<Vec<u8>, BlobError> {
        let mut file = Vec::new();
        for _ in 0..10 {
            tokio::time::sleep(STALL / 3).await;
            let mut sink = Ticking::new(&mut file, ticking.then_some(beat));
            sink.write_all(b"x").await.map_err(|_| BlobError::Io)?;
        }
        Ok(file)
    }

    #[tokio::test]
    async fn a_slow_but_continuous_transfer_is_not_a_stall() {
        let beat = Beat::new();
        let moved = bounded(&beat, STALL, trickle(&beat, true)).await;
        assert_eq!(moved.ok().map(|file| file.len()), Some(10));
        // Measured only by progress shown in whole MiB, it would have been.
        let beat = Beat::new();
        let quiet = bounded(&beat, STALL, trickle(&beat, false)).await;
        assert!(matches!(quiet, Err(BlobError::Interrupted)));
    }
}
