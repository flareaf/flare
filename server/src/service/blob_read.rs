//! Downloads (docs/guidelines/delivery.md D11, D12, D13; ARCHITECTURE.md
//! §5): a member of a blob's group reads it whole or by one range, from
//! the backend once the upload is complete and from the staging file while
//! it runs, waiting for pieces as they arrive. A distinct member device's
//! signed read counts only once its last byte is yielded to the connection.

use std::io::{self, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use axum::body::Bytes;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_stream::StreamExt;
use tracing::Instrument;

use super::blob_body::{self, BlobBody, Feed};
use crate::address::{BlobId, DeviceId, GroupId};
use crate::blobs::{self, BACKEND_WITHIN, BlobError, ByteStream, IDLE_LIMIT, Owner};
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::Class;
use crate::refusal;
use crate::service::blob_complete::{request_place, warn};
use crate::service::blobs::{local_blob, staging};
use crate::state::AppState;
use crate::store::blobs::{BlobRow, BlobState};

/// How long a read waits for an upload's offset to move before it ends.
pub const PIECE_WAIT: Duration = Duration::from_secs(60);
/// The most bytes one chunk of a read from the staging file holds.
const CHUNK: u64 = 64 * 1024;

/// Who reads.
pub enum Reader {
    /// A holder of the group's token or an agent's token for it.
    Group(GroupId),
    /// A signed member device: its id is used only to deduplicate reads.
    /// `from` is the cell that stated it, for a device of another cell,
    /// whose member row carries its address.
    Device {
        mailbox_id: i64,
        device_id: DeviceId,
        from: Option<String>,
    },
}

/// What a read answers.
pub enum Download {
    /// The blob of `size` bytes, or bytes `start` to `end` of it, both
    /// included. A HEAD has no body: it starts nothing.
    Served {
        size: u64,
        range: Option<(u64, u64)>,
        body: Option<BlobBody>,
    },
    /// The range starts at or past the end.
    Unsatisfiable(u64),
}

fn missing() -> ApiError {
    ApiError::NotFound(refusal::BLOB)
}

fn gone() -> ApiError {
    ApiError::Gone(refusal::FILE_GONE)
}

/// The one range of `header` against `size`: `None` for the whole blob,
/// which is also what a malformed header or several ranges get, and `Err`
/// for a range that starts at or past the end.
fn range(header: Option<&str>, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = header.and_then(|text| text.trim().strip_prefix("bytes=")) else {
        return Ok(None);
    };
    if spec.contains(',') {
        return Ok(None);
    }
    let Some((first, last)) = spec.split_once('-') else {
        return Ok(None);
    };
    let (first, last) = (first.trim(), last.trim());
    if first.is_empty() {
        return match last.parse::<u64>() {
            Ok(0) => Err(()),
            Ok(suffix) => Ok(Some((size.saturating_sub(suffix), size - 1))),
            Err(_) => Ok(None),
        };
    }
    let Ok(start) = first.parse::<u64>() else {
        return Ok(None);
    };
    let end = if last.is_empty() {
        size.saturating_sub(1)
    } else {
        match last.parse::<u64>() {
            Ok(end) if end >= start => end.min(size.saturating_sub(1)),
            _ => return Ok(None),
        }
    };
    if start >= size {
        return Err(());
    }
    Ok(Some((start, end)))
}

/// The blob's row, if `reader` may read it and it has not ended.
async fn readable(app: &AppState, id: &BlobId, reader: &Reader) -> ApiResult<BlobRow> {
    let row = app.store.blob_get(id.clone()).await?.ok_or_else(missing)?;
    // Tombstones intentionally keep no owner to disclose.
    if row.state == BlobState::Gone {
        return Err(gone());
    }
    let allowed = match reader {
        Reader::Group(group_id) => row.owner == Owner::Group(group_id.clone()).column(),
        Reader::Device {
            mailbox_id,
            device_id,
            from,
        } => match from {
            None => app.store.blob_member(id.clone(), *mailbox_id).await?,
            Some(host) => {
                let member =
                    app.store
                        .blob_member_from(id.clone(), device_id.clone(), host.clone());
                member.await?
            }
        },
    };
    if !allowed {
        return Err(missing());
    }
    let ended = row.expires_at.is_some_and(|end| end <= app.clock.unix());
    if row.state == BlobState::Gone || ended {
        return Err(gone());
    }
    Ok(row)
}

/// Reads `blob_id` for `reader`, charged to `network` with what it will
/// serve. The handler answers as soon as this returns; the body follows.
pub async fn download(
    app: &AppState,
    reader: Reader,
    network: &str,
    blob_id: &str,
    range_header: Option<&str>,
    head: bool,
) -> ApiResult<Download> {
    let id = local_blob(app, blob_id)?;
    let mut row = readable(app, &id, &reader).await?;
    let size = u64::try_from(row.size).map_err(|_| ApiError::Internal("a size is negative"))?;
    let Ok(range) = range(range_header, size) else {
        return Ok(Download::Unsatisfiable(size));
    };
    if head {
        return Ok(Download::Served {
            size,
            range,
            body: None,
        });
    }
    let (start, end) = range.unwrap_or((0, size.saturating_sub(1)));
    let len = end + 1 - start;
    let place = request_place(app, network)?;
    let cost = blob_body::read_cost(len);
    app.limiter
        .check_cost(Class::BlobReadBytes, network, cost, app.clock.now())?;
    let counts = match &reader {
        Reader::Device { device_id, .. } if end + 1 == size => Some(device_id.clone()),
        _ => None,
    };
    let (tx, body) = blob_body::channel(app, network, len, place);
    let body = Some(body);
    // A staging file that is gone means the upload just completed or
    // ended: the row is read once more and says which.
    for _ in 0..2 {
        let file = match (&row.state, &row.upload) {
            (BlobState::Complete, _) => {
                let stream = from_backend(app, &id, start, len).await?;
                let feed = backend_feed(app.clone(), id, stream, len, counts, tx);
                tokio::spawn(feed.in_current_span());
                return Ok(Download::Served { size, range, body });
            }
            (_, Some((upload_id, _))) => match File::open(staging(app, upload_id)).await {
                Ok(file) => Some(file),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(_) => return Err(ApiError::Unavailable(refusal::UPLOAD_UNREADABLE)),
            },
            _ => None,
        };
        if let Some(file) = file {
            let read = Staged {
                start,
                stop: end + 1,
                size,
                counts,
            };
            let feed = staging_feed(app.clone(), id, row, file, read, tx);
            tokio::spawn(feed.in_current_span());
            return Ok(Download::Served { size, range, body });
        }
        row = readable(app, &id, &reader).await?;
    }
    Err(missing())
}

/// The backend's stream of the range, begun within `BACKEND_WITHIN`.
async fn from_backend(app: &AppState, id: &BlobId, start: u64, len: u64) -> ApiResult<ByteStream> {
    let begun = tokio::time::timeout(BACKEND_WITHIN, app.blobs.get_range(id, start, len)).await;
    let unanswered = ApiError::Unavailable(refusal::BLOB_STORE_UNAVAILABLE);
    match begun {
        Err(_) => Err(unanswered),
        Ok(Ok(stream)) => Ok(blobs::idle_limited(stream, IDLE_LIMIT)),
        Ok(Err(BlobError::NotFound)) => {
            // The row says the bytes should be there.
            tracing::warn!(code = "blob_missing", "blob backend");
            Err(missing())
        }
        Ok(Err(error)) => {
            warn("blob_get", &error);
            Err(unanswered)
        }
    }
}

/// Wait until the final chunk has left the body, then count the device.
async fn count(app: &AppState, id: BlobId, device: Option<DeviceId>, feed: &mut Feed) {
    if feed.last_byte_taken().await
        && let Some(device) = device
    {
        let _ = app
            .store
            .blob_read(id, device, app.clock.unix())
            .await
            .map_err(ApiError::from);
    }
}

/// Feeds the backend's stream to the body, and counts `counts` once the
/// connection takes the last byte. A manifest's read uses it too.
pub(crate) async fn backend_feed(
    app: AppState,
    id: BlobId,
    mut stream: ByteStream,
    len: u64,
    counts: Option<DeviceId>,
    mut tx: Feed,
) {
    let mut sent: u64 = 0;
    while let Some(item) = stream.next().await {
        let failed = item.is_err();
        if let Ok(chunk) = &item {
            sent += u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        }
        // A reader that hung up closes the channel: nothing is counted.
        if !tx.send(item).await || failed {
            return;
        }
    }
    if sent != len {
        tx.fail("the blob ended short").await;
        return;
    }
    count(&app, id, counts, &mut tx).await;
}

/// What a read from the staging file serves: `start` up to `stop`,
/// excluded, of a blob of `size`.
struct Staged {
    start: u64,
    stop: u64,
    size: u64,
    counts: Option<DeviceId>,
}

/// How far the bytes of the blob go, by its row: never past the offset.
fn held(row: &BlobRow, size: u64) -> u64 {
    match (&row.state, &row.upload) {
        (_, Some((_, offset))) => u64::try_from(*offset).unwrap_or(0),
        (BlobState::Complete, None) => size,
        _ => 0,
    }
}

async fn staging_feed(
    app: AppState,
    id: BlobId,
    row: BlobRow,
    mut file: File,
    read: Staged,
    mut tx: Feed,
) {
    let key = id.to_string();
    let mut at = read.start;
    let mut offset = held(&row, read.size);
    let mut moved = tokio::time::Instant::now();
    if file.seek(SeekFrom::Start(at)).await.is_err() {
        tx.fail("the upload could not be read").await;
        return;
    }
    loop {
        // What lies below the offset, at once.
        while at < offset.min(read.stop) {
            let want = (offset.min(read.stop) - at).min(CHUNK);
            let mut chunk = Vec::with_capacity(usize::try_from(want).unwrap_or(0));
            let got = (&mut file).take(want).read_to_end(&mut chunk).await;
            if !matches!(got, Ok(n) if n > 0) {
                tx.fail("the upload could not be read").await;
                return;
            }
            at += u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            if !tx.send(Ok(Bytes::from(chunk))).await {
                return;
            }
        }
        if at >= read.stop {
            break;
        }
        // Take the wake-up before fstat. Ordinary pieces cost no SQL per
        // waiting reader; only an unlinked/truncated file needs the row.
        let parked = app.blob_pieces.park(key.clone());
        let woken = parked.woken();
        let metadata = match file.metadata().await {
            Ok(metadata) => metadata,
            Err(_) => {
                tx.fail("the upload could not be read").await;
                return;
            }
        };
        let now_held = if metadata.nlink() == 0 || metadata.len() < offset {
            match app.store.blob_get(id.clone()).await {
                Ok(Some(row)) if row.state == BlobState::Complete => read.size,
                _ => {
                    tx.fail("the upload ended").await;
                    return;
                }
            }
        } else {
            metadata.len().min(read.size)
        };
        if now_held > offset {
            offset = now_held;
            moved = tokio::time::Instant::now();
            continue;
        }
        tokio::select! {
            () = tx.closed() => return,
            () = woken => {}
            () = tokio::time::sleep_until(moved + PIECE_WAIT) => {
                tx.fail("no piece arrived in time").await;
                return;
            }
            () = app.closing.begun() => {
                tx.fail("the server is stopping").await;
                return;
            }
        }
    }
    count(&app, id, read.counts, &mut tx).await;
}
