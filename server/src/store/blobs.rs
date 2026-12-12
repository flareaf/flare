//! Blobs and uploads (docs/guidelines/delivery.md D11 to D13): a blob's
//! row is its id, declared size, state, owner, end and two counts; an
//! upload's row is how far its bytes have come; `blob_reads` is which
//! member devices read a blob to its last byte. Completion, a counted read
//! and the end they bring are each decided in one transaction. A gone row
//! keeps its id and its end alone. No row holds a file name or a key.

pub(super) mod quota;

use async_trait::async_trait;
use rusqlite::{OptionalExtension, Row, params};

use super::{SqliteStore, StoreResult};
use crate::address::{BlobId, DeviceId, GroupId, UploadId};

/// Where a blob is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobState {
    Uploading,
    Complete,
    /// Its bytes are deleted; the row says so to a late reader.
    Gone,
}

impl BlobState {
    fn parse(text: &str) -> Option<BlobState> {
        match text {
            "uploading" => Some(BlobState::Uploading),
            "complete" => Some(BlobState::Complete),
            "gone" => Some(BlobState::Gone),
            _ => None,
        }
    }
}

/// An upload with what its blob's row says of it.
#[derive(Debug)]
pub struct UploadRow {
    pub blob_id: BlobId,
    pub length: i64,
    pub offset: i64,
    pub complete: bool,
    pub owner: String,
    /// The upload's end while it runs, the blob's once it is complete.
    pub expires_at: Option<i64>,
}

/// A blob, and its upload's id and offset while it has one. A gone row's
/// size is 0 and its owner empty: neither is kept.
#[derive(Debug)]
pub struct BlobRow {
    pub size: i64,
    pub state: BlobState,
    pub owner: String,
    pub expires_at: Option<i64>,
    pub upload: Option<(UploadId, i64)>,
}

/// A blob whose end has come: a gone row past its keeping, or a blob or an
/// upload whose bytes are to be deleted.
#[derive(Debug)]
pub struct Expired {
    pub blob_id: BlobId,
    pub upload_id: Option<UploadId>,
    pub gone: bool,
    /// Where the next page of `blobs_expired` starts after this row.
    pub expires_at: i64,
}

#[async_trait]
pub trait BlobStore: Send + Sync {
    /// Records a blob `uploading` and its upload at offset 0, unless its
    /// owner's blobs not ended at `now` (uploading or complete), with this
    /// one, would hold more than `held_max` bytes by their declared sizes:
    /// then nothing is written and the answer is when the owner's oldest
    /// one ends.
    async fn blob_start(
        &self,
        (blob_id, upload_id): (BlobId, UploadId),
        size: i64,
        owner: String,
        (expires_at, now): (i64, i64),
        held_max: i64,
    ) -> StoreResult<Option<i64>>;

    async fn upload_get(&self, upload_id: UploadId) -> StoreResult<Option<UploadRow>>;

    /// Moves the offset from `from` to `to`; `false` when the upload is not
    /// there at `from`, or its blob has ended at `now`.
    async fn upload_advance(
        &self,
        upload_id: UploadId,
        (from, to): (i64, i64),
        now: i64,
    ) -> StoreResult<bool>;

    /// Marks a group's blob `complete`, to end at `expires_at`. With
    /// `readers_of`, its readers are that group's members less the
    /// uploader, and a blob already read by all of them ends at `now`.
    /// `false` when the blob is not there uploading, or has ended at `now`
    /// (`flare-server blobs end` is not undone by a finishing piece).
    async fn blob_complete(
        &self,
        blob_id: BlobId,
        expires_at: i64,
        readers_of: Option<GroupId>,
        now: i64,
    ) -> StoreResult<bool>;

    /// Counts `device`'s read of the blob's last byte, once for each
    /// device; the read that makes the count reach the readers ends the
    /// blob at `now`.
    async fn blob_read(&self, blob_id: BlobId, device: DeviceId, now: i64) -> StoreResult<()>;

    /// Whether the device of `mailbox_id` is a member of the group that owns
    /// the blob.
    async fn blob_member(&self, blob_id: BlobId, mailbox_id: i64) -> StoreResult<bool>;

    /// Whether the group that owns the blob has a member row of `cell_host`
    /// whose cell reported `device_id` for it and not that it left.
    async fn blob_member_from(
        &self,
        blob_id: BlobId,
        device_id: DeviceId,
        cell_host: String,
    ) -> StoreResult<bool>;

    /// Deletes the upload, and its blob while that is still uploading.
    /// Returns the upload as it was.
    async fn upload_delete(&self, upload_id: UploadId) -> StoreResult<Option<UploadRow>>;

    async fn blob_get(&self, blob_id: BlobId) -> StoreResult<Option<BlobRow>>;

    /// Up to `limit` blobs whose `expires_at` is at or before `now`, oldest
    /// first, after the row `after` names.
    async fn blobs_expired(
        &self,
        now: i64,
        after: Option<(i64, BlobId)>,
        limit: u32,
    ) -> StoreResult<Vec<Expired>>;

    /// Deletes the upload and the counted reads, and marks the blob `gone`
    /// until `until`, keeping nothing of it but its id and that end.
    async fn blob_gone(&self, blob_id: BlobId, until: i64) -> StoreResult<()>;

    async fn blob_delete(&self, blob_id: BlobId) -> StoreResult<()>;
}

/// A row this program wrote always parses; one that does not was edited.
fn unreadable() -> rusqlite::Error {
    rusqlite::Error::InvalidQuery
}

fn parsed<T: std::str::FromStr>(text: Option<String>) -> rusqlite::Result<Option<T>> {
    text.map(|text| text.parse().map_err(|_| unreadable()))
        .transpose()
}

const UPLOAD: &str = "SELECT u.blob_id, u.length, u.offset, b.state, coalesce(b.owner, ''), \
     b.expires_at FROM uploads u JOIN blobs b ON b.blob_id = u.blob_id WHERE u.upload_id = ?1";

fn upload_row(row: &Row<'_>) -> rusqlite::Result<UploadRow> {
    let blob_id: String = row.get(0)?;
    let state: String = row.get(3)?;
    Ok(UploadRow {
        blob_id: blob_id.parse().map_err(|_| unreadable())?,
        length: row.get(1)?,
        offset: row.get(2)?,
        complete: state == "complete",
        owner: row.get(4)?,
        expires_at: row.get(5)?,
    })
}

#[async_trait]
impl BlobStore for SqliteStore {
    async fn blob_start(
        &self,
        (blob_id, upload_id): (BlobId, UploadId),
        size: i64,
        owner: String,
        (expires_at, now): (i64, i64),
        held_max: i64,
    ) -> StoreResult<Option<i64>> {
        self.write(move |tx| {
            let (held, oldest_end) = quota::held_tx(tx, &owner, now)?;
            if held.saturating_add(size) > held_max {
                return Ok(Some(oldest_end.unwrap_or(now)));
            }
            let blob_id = blob_id.to_string();
            let sql = "INSERT INTO blobs (blob_id, size, state, owner, expires_at) \
                       VALUES (?1, ?2, 'uploading', ?3, ?4)";
            tx.execute(sql, params![blob_id, size, owner, expires_at])?;
            let sql = "INSERT INTO uploads (upload_id, blob_id, length, offset) \
                       VALUES (?1, ?2, ?3, 0)";
            tx.execute(sql, params![upload_id.to_string(), blob_id, size])?;
            Ok(None)
        })
        .await
    }

    async fn upload_get(&self, upload_id: UploadId) -> StoreResult<Option<UploadRow>> {
        self.read(move |conn| {
            let row = conn.query_row(UPLOAD, [upload_id.to_string()], upload_row);
            Ok(row.optional()?)
        })
        .await
    }

    async fn upload_advance(
        &self,
        upload_id: UploadId,
        (from, to): (i64, i64),
        now: i64,
    ) -> StoreResult<bool> {
        self.write(move |tx| {
            let sql = "UPDATE uploads SET offset = ?3 WHERE upload_id = ?1 AND offset = ?2 \
                       AND EXISTS (SELECT 1 FROM blobs WHERE blob_id = uploads.blob_id \
                       AND expires_at > ?4)";
            Ok(tx.execute(sql, params![upload_id.to_string(), from, to, now])? == 1)
        })
        .await
    }

    async fn blob_complete(
        &self,
        blob_id: BlobId,
        expires_at: i64,
        readers_of: Option<GroupId>,
        now: i64,
    ) -> StoreResult<bool> {
        self.write(move |tx| {
            let readers: Option<i64> = match readers_of {
                Some(group_id) => {
                    let sql = "SELECT max(0, count(*) - 1) FROM group_members WHERE group_id = ?1";
                    Some(tx.query_row(sql, [group_id.to_string()], |row| row.get(0))?)
                }
                None => None,
            };
            // A pipelined read may have served the last byte before the row
            // was marked: the count it left decides here. A blob nobody
            // else is to read (no readers) lives its time.
            let sql = "UPDATE blobs SET state = 'complete', readers = ?2, \
                       expires_at = CASE WHEN ?2 >= 1 AND reads >= ?2 \
                       THEN ?4 ELSE ?3 END \
                       WHERE blob_id = ?1 AND state = 'uploading' AND expires_at > ?4";
            let changed =
                tx.execute(sql, params![blob_id.to_string(), readers, expires_at, now])?;
            Ok(changed == 1)
        })
        .await
    }

    async fn blob_read(&self, blob_id: BlobId, device: DeviceId, now: i64) -> StoreResult<()> {
        self.write(move |tx| {
            let id = blob_id.to_string();
            // Only a blob that is still served is counted, and a device once.
            let sql = "INSERT OR IGNORE INTO blob_reads (blob_id, device_id) \
                       SELECT blob_id, ?2 FROM blobs WHERE blob_id = ?1 AND state <> 'gone'";
            if tx.execute(sql, params![id, device.to_string()])? == 0 {
                return Ok(());
            }
            let sql = "UPDATE blobs SET reads = reads + 1, \
                       expires_at = CASE WHEN state = 'complete' AND readers >= 1 \
                       AND reads + 1 >= readers THEN min(expires_at, ?2) ELSE expires_at END \
                       WHERE blob_id = ?1";
            tx.execute(sql, params![id, now])?;
            Ok(())
        })
        .await
    }

    async fn blob_member(&self, blob_id: BlobId, mailbox_id: i64) -> StoreResult<bool> {
        self.read(move |conn| {
            let sql = "SELECT EXISTS (SELECT 1 FROM blobs b JOIN group_members m \
                       ON m.group_id = substr(b.owner, 7) AND b.owner LIKE 'group:%' \
                       WHERE b.blob_id = ?1 AND m.mailbox_id = ?2)";
            let found = conn.query_row(sql, params![blob_id.to_string(), mailbox_id], |row| {
                row.get(0)
            });
            Ok(found?)
        })
        .await
    }

    async fn blob_member_from(
        &self,
        blob_id: BlobId,
        device_id: DeviceId,
        cell_host: String,
    ) -> StoreResult<bool> {
        self.read(move |conn| {
            let sql = "SELECT EXISTS (SELECT 1 FROM blobs b JOIN group_members m \
                       ON m.group_id = substr(b.owner, 7) AND b.owner LIKE 'group:%' \
                       WHERE b.blob_id = ?1 AND m.device_id = ?2 AND m.cell_host = ?3 \
                       AND m.left_at IS NULL)";
            let (blob, device) = (blob_id.to_string(), device_id.to_string());
            let found = conn.query_row(sql, params![blob, device, cell_host], |row| row.get(0));
            Ok(found?)
        })
        .await
    }

    async fn upload_delete(&self, upload_id: UploadId) -> StoreResult<Option<UploadRow>> {
        self.write(move |tx| {
            let id = upload_id.to_string();
            let Some(row) = tx.query_row(UPLOAD, [&id], upload_row).optional()? else {
                return Ok(None);
            };
            tx.execute("DELETE FROM uploads WHERE upload_id = ?1", [&id])?;
            let sql = "DELETE FROM blobs WHERE blob_id = ?1 AND state = 'uploading'";
            tx.execute(sql, [row.blob_id.to_string()])?;
            Ok(Some(row))
        })
        .await
    }

    async fn blob_get(&self, blob_id: BlobId) -> StoreResult<Option<BlobRow>> {
        self.read(move |conn| {
            let sql = "SELECT coalesce(b.size, 0), b.state, coalesce(b.owner, ''), b.expires_at, \
                       u.upload_id, u.offset \
                       FROM blobs b LEFT JOIN uploads u ON u.blob_id = b.blob_id \
                       WHERE b.blob_id = ?1";
            let row = conn.query_row(sql, [blob_id.to_string()], |row| {
                let state: String = row.get(1)?;
                let upload_id: Option<UploadId> = parsed(row.get(4)?)?;
                let upload = match upload_id {
                    Some(id) => Some((id, row.get(5)?)),
                    None => None,
                };
                Ok(BlobRow {
                    size: row.get(0)?,
                    state: BlobState::parse(&state).ok_or_else(unreadable)?,
                    owner: row.get(2)?,
                    expires_at: row.get(3)?,
                    upload,
                })
            });
            Ok(row.optional()?)
        })
        .await
    }

    async fn blobs_expired(
        &self,
        now: i64,
        after: Option<(i64, BlobId)>,
        limit: u32,
    ) -> StoreResult<Vec<Expired>> {
        self.read(move |conn| {
            let (at, id) = after.map_or((i64::MIN, String::new()), |(at, id)| (at, id.to_string()));
            let sql = "SELECT b.blob_id, u.upload_id, b.state = 'gone', b.expires_at \
                       FROM blobs b LEFT JOIN uploads u ON u.blob_id = b.blob_id \
                       WHERE b.expires_at <= ?1 AND (b.expires_at, b.blob_id) > (?2, ?3) \
                       ORDER BY b.expires_at, b.blob_id LIMIT ?4";
            let mut statement = conn.prepare(sql)?;
            let rows = statement.query_map(params![now, at, id, limit], |row| {
                let blob_id: String = row.get(0)?;
                Ok(Expired {
                    blob_id: blob_id.parse().map_err(|_| unreadable())?,
                    upload_id: parsed(row.get(1)?)?,
                    gone: row.get(2)?,
                    expires_at: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
    }

    async fn blob_gone(&self, blob_id: BlobId, until: i64) -> StoreResult<()> {
        self.write(move |tx| {
            let id = blob_id.to_string();
            tx.execute("DELETE FROM uploads WHERE blob_id = ?1", [&id])?;
            tx.execute("DELETE FROM blob_reads WHERE blob_id = ?1", [&id])?;
            let sql = "UPDATE blobs SET state = 'gone', expires_at = ?2, size = NULL, \
                       owner = NULL, readers = NULL, reads = NULL WHERE blob_id = ?1";
            tx.execute(sql, params![id, until])?;
            Ok(())
        })
        .await
    }

    async fn blob_delete(&self, blob_id: BlobId) -> StoreResult<()> {
        self.write(move |tx| {
            let sql = "DELETE FROM blobs WHERE blob_id = ?1";
            tx.execute(sql, [blob_id.to_string()])?;
            Ok(())
        })
        .await
    }
}
