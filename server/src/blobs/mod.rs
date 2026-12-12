//! The byte store of blobs (docs/guidelines/delivery.md D11, D12, D13;
//! ARCHITECTURE.md §5, §7): a backend that keeps a blob's bytes under its
//! id and nothing else, a directory or an S3 bucket; the Padmé rule every
//! declared length obeys; the free space an upload must leave; the helpers
//! that bound a stream of bytes in time; and the monitor's probe. It knows
//! ids and bytes, never HTTP or SQL.

pub mod backend;
pub mod probe;
pub mod s3;

use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::time::{Instant, Sleep};
use tokio_stream::Stream;

pub use backend::{BlobBackend, BlobError, ByteStream, FsBackend};
pub use s3::S3Backend;

use crate::address::GroupId;
use crate::config::{BlobLocation, Config};
use crate::state::StartError;

/// The longest a read of a blob may take from its first byte to its last.
pub const STREAM_TOTAL: Duration = Duration::from_secs(24 * 3600);
/// How long the backend may take to begin answering a read.
pub const BACKEND_WITHIN: Duration = Duration::from_secs(20);
/// How long a stream of bytes may send nothing before it is ended.
pub const IDLE_LIMIT: Duration = Duration::from_secs(30);

/// The backend `config` names, its directories made. The upload directory
/// and a blob directory are their owner's alone: a file's name in the one
/// is a secret, and in the other it reads a blob (D12). An S3 backend has
/// an HTTP client of its own.
pub fn open(config: &Config) -> Result<Arc<dyn BlobBackend>, StartError> {
    private_dir(&config.upload_dir, "FLARE_UPLOAD_DIR")?;
    match &config.blobs {
        BlobLocation::File(dir) => {
            private_dir(dir, "FLARE_BLOBS")?;
            Ok(Arc::new(FsBackend::new(dir.clone())))
        }
        BlobLocation::S3 { bucket } => Ok(Arc::new(S3Backend::new(config, bucket)?)),
    }
}

/// The bytes an unprivileged writer may still put on the filesystem `dir`
/// is on.
pub fn free_bytes(dir: &Path) -> io::Result<u64> {
    let found = rustix::fs::statvfs(dir)?;
    Ok(found.f_bavail.saturating_mul(found.f_frsize))
}

/// Whether an upload that still has `to_stage` bytes to write to the upload
/// directory, and `to_keep` to the blob directory, leaves the floor
/// `FLARE_BLOB_MIN_FREE_BYTES` free on each (D12). A directory that cannot
/// be asked has no room. An S3 bucket's room is the provider's.
pub fn has_room(config: &Config, to_stage: u64, to_keep: u64) -> bool {
    let floor = config.blob_min_free_bytes;
    let leaves = |dir: &Path, writes: u64| {
        free_bytes(dir).is_ok_and(|free| free.saturating_sub(writes) >= floor)
    };
    let kept = match &config.blobs {
        BlobLocation::File(dir) => leaves(dir, to_keep),
        BlobLocation::S3 { .. } => true,
    };
    kept && leaves(&config.upload_dir, to_stage)
}

/// Makes `dir` and what it is in, for its owner alone. A directory that is
/// already there keeps the mode it has. The error names the setting.
fn private_dir(dir: &Path, setting: &str) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|error| io::Error::new(error.kind(), format!("{setting}: {error}")))
}

/// Whose a blob is: the group whose token started it, never a member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    Group(GroupId),
}

impl Owner {
    /// The owner as its row keeps it: `group:<id>`.
    pub fn column(&self) -> String {
        match self {
            Owner::Group(group_id) => format!("group:{group_id}"),
        }
    }

    /// The owner a row keeps, if it names one.
    pub fn parse(column: &str) -> Option<Owner> {
        let group = column.strip_prefix("group:")?;
        group.parse().ok().map(Owner::Group)
    }
}

/// The Padmé length of `length` (Nikitin et al., 2019): `length` rounded up
/// so that only its highest bits vary, at most 12.5% more.
pub fn padme(length: u64) -> u64 {
    if length < 2 {
        return length;
    }
    let e = 63 - length.leading_zeros();
    let s = 32 - e.leading_zeros();
    let mask = (1u64 << (e - s)) - 1;
    length.saturating_add(mask) & !mask
}

/// Whether `length` is a Padmé length: the only lengths an upload declares.
pub fn is_padme(length: u64) -> bool {
    padme(length) == length
}

/// `stream`, ended with an error when the wait for its next chunk passes
/// `limit`. The time counts from when the next chunk is asked for, so a
/// reader that takes a while between chunks is not cut.
pub fn idle_limited(stream: ByteStream, limit: Duration) -> ByteStream {
    Box::pin(IdleLimited {
        inner: stream,
        limit,
        sleep: Box::pin(tokio::time::sleep(limit)),
        waiting: false,
        ended: false,
    })
}

struct IdleLimited {
    inner: ByteStream,
    limit: Duration,
    sleep: Pin<Box<Sleep>>,
    /// Whether a chunk has been asked for and not given yet.
    waiting: bool,
    ended: bool,
}

impl Stream for IdleLimited {
    type Item = io::Result<axum::body::Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.ended {
            return Poll::Ready(None);
        }
        if !this.waiting {
            this.waiting = true;
            this.sleep.as_mut().reset(Instant::now() + this.limit);
        }
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(item)) => {
                this.waiting = false;
                Poll::Ready(Some(item))
            }
            Poll::Ready(None) => {
                this.ended = true;
                Poll::Ready(None)
            }
            Poll::Pending => match this.sleep.as_mut().poll(cx) {
                Poll::Ready(()) => {
                    this.ended = true;
                    let stalled = io::Error::new(io::ErrorKind::TimedOut, "no byte in time");
                    Poll::Ready(Some(Err(stalled)))
                }
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Bytes;
    use tokio_stream::StreamExt;

    use super::*;

    #[test]
    fn padme_lengths() {
        let cases = [
            (1, 1),
            (9, 10),
            (100, 104),
            (1_000, 1_024),
            (65_577, 67_584),
            (1_000_000, 1_015_808),
            (104_857_600, 104_857_600),
        ];
        for (length, padded) in cases {
            assert_eq!(padme(length), padded, "{length}");
        }
        assert!(is_padme(67_584));
        assert!(!is_padme(67_583));
        for length in 2..200_000u64 {
            let padded = padme(length);
            assert!(
                padded >= length && (padded - length) * 8 <= length,
                "{length}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_limited_ends_a_stream_that_stops() {
        let first = tokio_stream::iter([Ok(Bytes::from_static(b"one"))]);
        let stops = first.chain(tokio_stream::pending());
        let mut limited = idle_limited(Box::pin(stops), Duration::from_secs(30));
        let started = Instant::now();
        let chunk = limited
            .next()
            .await
            .map(|item| item.map_err(|error| error.kind()));
        assert_eq!(chunk, Some(Ok(Bytes::from_static(b"one"))));
        let ended = limited
            .next()
            .await
            .map(|item| item.map_err(|error| error.kind()));
        assert_eq!(ended, Some(Err(io::ErrorKind::TimedOut)));
        assert_eq!(started.elapsed(), Duration::from_secs(30));
        assert!(limited.next().await.is_none());
    }

    /// A stream that gives one chunk after each gap, in seconds.
    fn paced(gaps: Vec<u64>) -> ByteStream {
        Box::pin(tokio_stream::iter(gaps).then(|gap| async move {
            tokio::time::sleep(Duration::from_secs(gap)).await;
            Ok(Bytes::from_static(b"piece"))
        }))
    }

    /// What a stream gave, each item as its bytes or its error's kind.
    async fn drained(mut stream: ByteStream) -> Vec<Result<Bytes, io::ErrorKind>> {
        let mut items = Vec::new();
        while let Some(item) = stream.next().await {
            items.push(item.map_err(|error| error.kind()));
        }
        items
    }

    #[tokio::test(start_paused = true)]
    async fn a_relayed_body_is_cut_only_when_it_stalls() {
        let limit = Duration::from_secs(65);
        let piece = || Ok(Bytes::from_static(b"piece"));
        let started = Instant::now();
        let steady = drained(idle_limited(paced(vec![60; 5]), limit)).await;
        assert_eq!(steady, vec![piece(); 5]);
        assert_eq!(started.elapsed(), Duration::from_secs(300));
        let stalled = drained(idle_limited(paced(vec![60, 60, 66, 60]), limit)).await;
        let cut = vec![piece(), piece(), Err(io::ErrorKind::TimedOut)];
        assert_eq!(stalled, cut);
    }
}
