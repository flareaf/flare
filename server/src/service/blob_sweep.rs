//! Blob expiry and recovery (docs/guidelines/delivery.md D11 to D13):
//! bounded pages, bytes before tombstones, a startup scan before any
//! request is accepted that removes local files no row names, and the
//! operator's end of a group's blobs.

use std::path::Path;
use std::time::Duration;

use time::OffsetDateTime;

use super::blob_complete::warn;
use super::blobs::staging;
use crate::address::{BlobId, GroupId, UploadId};
use crate::blobs::Owner;
use crate::config::{BlobLocation, Config, ConfigError};
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::state::AppState;
use crate::state::StartError;
use crate::store::SqliteStore;

pub const GONE_KEPT_SECS: i64 = 30 * 86_400;
const PAGE: u32 = 100;
const SWEEP_WITHIN: Duration = Duration::from_secs(300);
const FAILED_IN_A_ROW: u32 = 3;

/// Deletes expired bytes, keeping failed backend deletions named for retry.
/// A live piece owns its upload until it finishes, even past its deadline.
pub async fn sweep(app: &AppState, now: OffsetDateTime) -> ApiResult<u64> {
    let started = tokio::time::Instant::now();
    let now = now.unix_timestamp();
    let (mut changed, mut failed, mut after) = (0, 0, None);
    loop {
        let page = app.store.blobs_expired(now, after.take(), PAGE).await?;
        if page.is_empty() {
            break;
        }
        for expired in page {
            if failed >= FAILED_IN_A_ROW || started.elapsed() >= SWEEP_WITHIN {
                return Ok(changed);
            }
            after = Some((expired.expires_at, expired.blob_id.clone()));
            if expired.gone {
                app.store.blob_delete(expired.blob_id).await?;
                changed += 1;
                continue;
            }
            let _place = if let Some(id) = &expired.upload_id {
                let Some(place) = app.upload_locks.take(id.to_string(), 1) else {
                    continue;
                };
                // Recheck under the lock: the page may predate completion.
                let row = app.store.blob_get(expired.blob_id.clone()).await?;
                if row.is_none_or(|row| row.expires_at.is_none_or(|end| end > now)) {
                    continue;
                }
                remove(&staging(app, id)).await?;
                Some(place)
            } else {
                None
            };
            app.blob_pieces.notify(&expired.blob_id.to_string());
            if let Err(error) = app.blobs.delete(&expired.blob_id).await {
                warn("blob_delete", &error);
                failed += 1;
                continue;
            }
            failed = 0;
            app.store
                .blob_gone(expired.blob_id, now + GONE_KEPT_SECS)
                .await?;
            changed += 1;
        }
    }
    Ok(changed)
}

async fn remove(path: &Path) -> ApiResult<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(ApiError::Unavailable(refusal::BLOB_FILES_NOT_REMOVED)),
    }
}

/// Run before accepting requests: no file can be between creation and its
/// row while this scans. It never follows directories or symbolic links.
pub async fn orphans(app: &AppState) -> ApiResult<u64> {
    let mut removed = scan(app, &app.config.upload_dir, true).await?;
    if let BlobLocation::File(dir) = &app.config.blobs {
        removed += scan(app, dir, false).await?;
    }
    Ok(removed)
}

async fn scan(app: &AppState, dir: &Path, uploads: bool) -> ApiResult<u64> {
    let unavailable = || ApiError::Unavailable(refusal::BLOB_DIRECTORY_UNSCANNED);
    let mut entries = tokio::fs::read_dir(dir).await.map_err(|_| unavailable())?;
    let mut removed = 0;
    while let Some(entry) = entries.next_entry().await.map_err(|_| unavailable())? {
        if !entry
            .file_type()
            .await
            .map_err(|_| unavailable())?
            .is_file()
        {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let local = if uploads {
            name
        } else {
            name.strip_suffix(".part").unwrap_or(name)
        };
        let address = format!("{local}@{}", app.config.cell_host);
        let named = if uploads {
            match address.parse::<UploadId>() {
                Ok(id) => app.store.upload_get(id).await?.is_some(),
                Err(_) => continue,
            }
        } else {
            match address.parse::<BlobId>() {
                Ok(id) => app.store.blob_get(id).await?.is_some(),
                Err(_) => continue,
            }
        };
        if !named {
            remove(&entry.path()).await?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// The operator's `flare-server blobs end <group_id>`: ends every blob of
/// the group not ended yet, on the database the settings name, with no
/// server running; the sweeper deletes their bytes on its next pass.
/// Returns how many it ended. A group id that does not parse, or a
/// database that is not there, is refused as a setting is: nothing is made.
pub fn end_group(config: &Config, group_id: &str, now: i64) -> Result<usize, StartError> {
    let group: GroupId = group_id.parse().map_err(|_| ConfigError::Invalid {
        name: "<group_id>",
        reason: "must be a group id, local@host",
    })?;
    if !config.db.exists() {
        return Err(ConfigError::Invalid {
            name: "FLARE_DB",
            reason: "names no database",
        }
        .into());
    }
    let store = SqliteStore::open(&config.db)?;
    Ok(store.blobs_end(&Owner::Group(group).column(), now)?)
}
