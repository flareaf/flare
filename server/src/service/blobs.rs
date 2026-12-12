//! Uploads (docs/guidelines/delivery.md D11, D12, D13; ARCHITECTURE.md §5,
//! §7): a blob of a declared Padmé length is started by its group's token,
//! filled one piece at a time at the offset the server holds, and handed
//! to the backend when the offset reaches the length (`blob_complete`).
//! A piece keeps what arrived however it ends. The sweeper's `blobs` job
//! deletes what has ended, bytes first and row last.

use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};

use axum::body::Body;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio_stream::StreamExt;

use crate::address::{BlobId, UploadId};
use crate::api::delivery::blobs::Upload;
use crate::api::wire::rfc3339;
use crate::blobs::{self, Owner};
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::{self, Class};
use crate::refusal;
use crate::service::blob_complete::{complete, request_place};
use crate::service::mailbox::uninterrupted;
use crate::stalled::{MIN_PROGRESS, STALLED_AFTER};
use crate::state::AppState;
use crate::store::blobs::UploadRow;

const DAY_SECS: i64 = 86_400;
/// How long an upload may take to finish.
pub const UPLOAD_SECS: i64 = DAY_SECS;
pub(crate) fn no_upload() -> ApiError {
    ApiError::NotFound(refusal::NO_SUCH_UPLOAD)
}

fn mismatch() -> ApiError {
    ApiError::Conflict(refusal::OFFSET_MISMATCH)
}

/// The upload id, if it parses and is this cell's (C2).
fn local_upload(app: &AppState, id: &str) -> ApiResult<UploadId> {
    let id: UploadId = id.parse().map_err(|_| no_upload())?;
    if !id.is_local(&app.config) {
        return Err(no_upload());
    }
    Ok(id)
}

/// The blob id, if it parses and is this cell's (C2).
pub(crate) fn local_blob(app: &AppState, id: &str) -> ApiResult<BlobId> {
    let missing = ApiError::NotFound(refusal::BLOB);
    let id: BlobId = id.parse().map_err(|_| missing)?;
    if !id.is_local(&app.config) {
        return Err(missing);
    }
    Ok(id)
}

/// Where an unfinished upload's bytes are: named by the parsed id's local
/// part, which names nothing outside the directory.
pub(crate) fn staging(app: &AppState, upload_id: &UploadId) -> PathBuf {
    app.config.upload_dir.join(upload_id.address().local())
}

/// Makes a new staging file, for the cell's user alone; one that exists
/// already is an error.
pub(crate) async fn create_staging(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .await
}

fn to_i64(value: u64) -> ApiResult<i64> {
    i64::try_from(value).map_err(|_| ApiError::TooLarge(refusal::OVER_ATTACHMENT_LIMIT))
}

fn to_u64(value: i64) -> ApiResult<u64> {
    u64::try_from(value).map_err(|_| ApiError::Internal("a stored length is negative"))
}

/// Starts an upload, charged by its group and by its network. A group's
/// blobs are bounded by the group's quota, checked in the same write that
/// records the start.
pub async fn start(app: &AppState, owner: Owner, length: u64, network: &str) -> ApiResult<Upload> {
    if length == 0 {
        return Err(ApiError::Unprocessable(refusal::EMPTY_UPLOAD));
    }
    if length > app.config.max_blob_bytes {
        return Err(ApiError::TooLarge(refusal::OVER_ATTACHMENT_LIMIT));
    }
    if !blobs::is_padme(length) {
        return Err(ApiError::Unprocessable(refusal::UPLOAD_LENGTH_NOT_PADME));
    }
    room(app, length, length)?;
    let held_max = to_i64(app.config.group_blob_bytes)?;
    let charged = owner.column();
    let cost = ratelimit::mib(length).max(8);
    let now = app.clock.now();
    app.limiter
        .check_cost(Class::BlobBytesNetwork, network, cost, now)?;
    if let Err(error) = app
        .limiter
        .check_cost(Class::BlobBytes, &charged, cost, now)
    {
        app.limiter
            .refund(Class::BlobBytesNetwork, network, cost, now);
        return Err(error);
    }
    let host = &app.config.cell_host;
    let blob_id = BlobId::new(host).map_err(|_| ApiError::Internal("blob id"))?;
    let upload_id = UploadId::new(host).map_err(|_| ApiError::Internal("upload id"))?;
    let expires_at = app.clock.unix() + UPLOAD_SECS;
    let path = staging(app, &upload_id);
    if create_staging(&path).await.is_err() {
        tracing::warn!(code = "upload_write", "upload");
        return Err(ApiError::Unavailable(refusal::UPLOAD_NOT_STORED));
    }
    let ends = (expires_at, app.clock.unix());
    let ids = (blob_id.clone(), upload_id.clone());
    let stored = app
        .store
        .blob_start(ids, to_i64(length)?, owner.column(), ends, held_max)
        .await;
    let refused = match stored {
        Ok(None) => None,
        // The owner holds what it may. A group's oldest blob ending makes
        // room.
        Ok(Some(oldest_end)) => {
            app.limiter
                .refund(Class::BlobBytesNetwork, network, cost, now);
            app.limiter.refund(Class::BlobBytes, &charged, cost, now);
            let wait = oldest_end.saturating_sub(ends.1).max(1);
            Some(ApiError::RateLimited {
                refusal: refusal::GROUP_BLOB_QUOTA,
                retry_after: u32::try_from(wait).unwrap_or(u32::MAX),
            })
        }
        Err(error) => Some(error.into()),
    };
    if let Some(error) = refused {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(error);
    }
    Ok(Upload {
        upload_id: upload_id.to_string(),
        blob_id: blob_id.to_string(),
        expires_at: rfc3339(expires_at)?,
    })
}

/// How many bytes the upload holds, and whether its blob is whole.
pub async fn offset(app: &AppState, upload_id: &str) -> ApiResult<(u64, bool)> {
    let id = local_upload(app, upload_id)?;
    let row = app.store.upload_get(id).await?.ok_or_else(no_upload)?;
    live(&row, app)?;
    Ok((to_u64(row.offset)?, row.complete))
}

/// Writes `body` at `at` and moves the offset by what arrived, then hands
/// the blob to the backend once the offset is its length. It runs to its
/// end when the request is dropped. Returns the new offset.
pub async fn append(
    app: &AppState,
    upload_id: &str,
    at: u64,
    body: Body,
    network: &str,
) -> ApiResult<u64> {
    let app = app.clone();
    let upload_id = upload_id.to_owned();
    let network = network.to_owned();
    uninterrupted(async move {
        let _request = request_place(&app, &network)?;
        write_piece(&app, &upload_id, at, body).await
    })
    .await
}

async fn write_piece(app: &AppState, upload_id: &str, at: u64, body: Body) -> ApiResult<u64> {
    let id = local_upload(app, upload_id)?;
    // One piece at a time; everything below is read under the place, so
    // the offset is not one a piece just ending is about to move.
    let _place = app
        .upload_locks
        .take(id.to_string(), 1)
        .ok_or_else(mismatch)?;
    let row = app
        .store
        .upload_get(id.clone())
        .await?
        .ok_or_else(no_upload)?;
    live(&row, app)?;
    let offset = to_u64(row.offset)?;
    if at != offset {
        return Err(mismatch());
    }
    app.limiter
        .check(Class::UploadPiece, &row.owner, app.clock.now())?;
    if row.complete {
        return Ok(offset);
    }
    let length = to_u64(row.length)?;
    room(app, length.saturating_sub(offset), length)?;
    let path = staging(app, &id);
    let mut file = match open_at(&path, offset).await.map_err(|_| write_error())? {
        Some(file) => file,
        None => {
            // The file no longer holds what the offset counts: the upload
            // starts again.
            app.store.upload_delete(id).await?;
            let _ = tokio::fs::remove_file(&path).await;
            app.blob_pieces.notify(&row.blob_id.to_string());
            return Err(no_upload());
        }
    };
    let mut written: u64 = 0;
    let mut progress = 0;
    let mut window = tokio::time::Instant::now() + STALLED_AFTER;
    let mut stream = body.into_data_stream();
    let ended: Option<ApiError> = loop {
        let next = tokio::select! {
            biased;
            () = app.closing.begun() => break Some(ApiError::Unavailable(refusal::SERVER_STOPPING)),
            () = tokio::time::sleep_until(window) => {
                if progress < MIN_PROGRESS {
                    break Some(ApiError::Timeout(refusal::PIECE_TOO_SLOW));
                }
                progress = 0;
                window = tokio::time::Instant::now() + STALLED_AFTER;
                continue;
            }
            next = stream.next() => next,
        };
        let chunk = match next {
            None => break None,
            Some(Err(_)) => break Some(ApiError::Unprocessable(refusal::PIECE_ENDED_EARLY)),
            Some(Ok(chunk)) => chunk,
        };
        let size = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        if offset.saturating_add(written).saturating_add(size) > length {
            cut_back(&file, offset).await;
            return Err(ApiError::TooLarge(refusal::PIECE_TOO_LONG));
        }
        if file.write_all(&chunk).await.is_err() {
            return Err(failed_write(&file, offset).await);
        }
        written += size;
        progress += chunk.len();
    };
    // What arrived is saved first, however the body ended.
    let mut now_at = offset;
    if written > 0 {
        let synced = match file.flush().await {
            Ok(()) => file.sync_all().await,
            Err(error) => Err(error),
        };
        if synced.is_err() {
            return Err(failed_write(&file, offset).await);
        }
        let to = offset + written;
        let advanced =
            app.store
                .upload_advance(id.clone(), (to_i64(offset)?, to_i64(to)?), app.clock.unix());
        if !advanced.await? {
            // Cancelled, swept or ended while the piece was written.
            let _ = tokio::fs::remove_file(&path).await;
            return Err(no_upload());
        }
        now_at = to;
        app.blob_pieces.notify(&row.blob_id.to_string());
    }
    drop(file);
    if app.closing.is_begun() {
        return Err(ApiError::Unavailable(refusal::SERVER_STOPPING));
    }
    if now_at == length {
        complete(app, &row.blob_id, &row.owner, &path).await?;
    }
    // Then the answer the read's end gives.
    match ended {
        Some(error) => Err(error),
        None => Ok(now_at),
    }
}

/// The staging file, open for writing at `offset`, a tail past it cut off.
/// `None` when it is gone or shorter than `offset`. Never created, and
/// never made longer: a gap would be filled with zeros.
async fn open_at(path: &Path, offset: u64) -> io::Result<Option<File>> {
    let mut file = match OpenOptions::new().write(true).open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let held = file.metadata().await?.len();
    if held < offset {
        return Ok(None);
    }
    if held > offset {
        file.set_len(offset).await?;
    }
    file.seek(SeekFrom::Start(offset)).await?;
    Ok(Some(file))
}

/// Cuts the staging file back to what the offset counts.
async fn cut_back(file: &File, offset: u64) {
    let _ = file.set_len(offset).await;
}

/// A write or a sync that failed: nothing of the piece is kept.
async fn failed_write(file: &File, offset: u64) -> ApiError {
    cut_back(file, offset).await;
    write_error()
}

/// Discards an unfinished upload and its staging file. An id that names
/// no unfinished upload of this cell is done already; a finished blob
/// stays.
pub async fn cancel(app: &AppState, upload_id: &str) -> ApiResult<()> {
    let Ok(id) = local_upload(app, upload_id) else {
        return Ok(());
    };
    match app.store.upload_get(id.clone()).await? {
        Some(row) if !row.complete => {}
        _ => return Ok(()),
    }
    if let Some(row) = app.store.upload_delete(id.clone()).await? {
        let _ = tokio::fs::remove_file(staging(app, &id)).await;
        app.blob_pieces.notify(&row.blob_id.to_string());
    }
    Ok(())
}

fn room(app: &AppState, stage: u64, keep: u64) -> ApiResult<()> {
    if blobs::has_room(&app.config, stage, keep) {
        Ok(())
    } else {
        Err(ApiError::Unavailable(refusal::NO_ROOM_FOR_BLOBS))
    }
}

fn live(row: &UploadRow, app: &AppState) -> ApiResult<()> {
    if row.expires_at.is_some_and(|end| end <= app.clock.unix()) {
        Err(ApiError::Gone(refusal::FILE_GONE))
    } else {
        Ok(())
    }
}

fn write_error() -> ApiError {
    tracing::warn!(code = "upload_write", "upload");
    ApiError::Unavailable(refusal::UPLOAD_NOT_STORED)
}
