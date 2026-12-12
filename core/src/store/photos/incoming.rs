//! Bind a delivered photo before fetching it, and settle only the exact pointer
//! still authorized by its conversation (delivery.md D11–D13; envelopes.md E2).

use rusqlite::{Connection, OptionalExtension, params};

use crate::blob::BlobRef;
use crate::media::photos::PhotoStamp;
use crate::store::{StoreError, chats::Chat};

pub(crate) struct Pending {
    pub(crate) chat_id: String,
    pub(crate) owner: String,
    pub(crate) version: PhotoStamp,
    pub(crate) group_id: String,
    pub(crate) mls_group_id: Vec<u8>,
    pub(crate) blob: BlobRef,
    pub(crate) attempts: u32,
}

/// An event cannot change its clock or change between a photo and a removal.
/// The same photo can get a fresh relay after membership changes, but a
/// repeated relay cannot replace it again, even after a prior read went gone.
pub(crate) fn accept(
    conn: &Connection,
    chat: &Chat,
    owner: &str,
    version: &PhotoStamp,
    blob: Option<&BlobRef>,
) -> Result<bool, StoreError> {
    let Some(group_id) = &chat.group_id else {
        return Ok(false);
    };
    let prior = conn
        .query_row(
            "SELECT stamp, event, jpeg IS NOT NULL FROM received_photos
             WHERE chat_id = ?1 AND owner = ?2",
            params![chat.id, owner],
            |row| {
                Ok((
                    PhotoStamp {
                        stamp: row.get(0)?,
                        event: row.get(1)?,
                    },
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?;
    if prior.as_ref().is_some_and(|(current, cached)| {
        version < current || (version == current && (*cached || blob.is_none()))
    }) {
        return Ok(false);
    }
    if !bind(conn, &chat.id, owner, version, blob)? {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO received_photos
            (chat_id, owner, stamp, event, group_id, mls_group_id, blob_id, blob_key, digest, plain_len)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(chat_id, owner) DO UPDATE SET stamp = excluded.stamp, event = excluded.event,
            group_id = excluded.group_id, mls_group_id = excluded.mls_group_id,
            blob_id = excluded.blob_id, blob_key = excluded.blob_key, digest = excluded.digest,
            plain_len = excluded.plain_len, jpeg = NULL, retry_at = 0, attempts = 0",
        params![chat.id, owner, version.stamp, version.event, group_id, chat.mls_group_id,
            blob.map(|b| b.blob_id.as_str()), blob.map(|b| &b.key[..]),
            blob.and_then(|b| b.digest.as_ref()).map(|digest| &digest[..]),
            blob.map(|b| crate::store::sql_uint(b.plain_len)).transpose()?],
    )?;
    Ok(true)
}

fn bind(
    conn: &Connection,
    chat: &str,
    owner: &str,
    version: &PhotoStamp,
    blob: Option<&BlobRef>,
) -> Result<bool, StoreError> {
    let removed = blob.is_none();
    let held: Option<(i64, bool)> = conn
        .query_row(
            "SELECT stamp, removed FROM photo_events WHERE chat_id = ?1 AND owner = ?2 AND event = ?3",
            params![chat, owner, version.event],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match held {
        Some(value) if value != (version.stamp, removed) => return Ok(false),
        Some(_) if removed => return Ok(false),
        None => {
            conn.execute(
                "INSERT INTO photo_events (chat_id, owner, event, stamp, removed) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![chat, owner, version.event, version.stamp, removed],
            )?;
        }
        Some(_) => {}
    }
    let Some(blob) = blob else {
        return Ok(true);
    };
    Ok(conn.execute(
        "INSERT INTO photo_relays(chat_id, owner, event, blob_id) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(chat_id, owner, event, blob_id) DO NOTHING",
        params![chat, owner, version.event, blob.blob_id],
    )? != 0)
}

macro_rules! cached_photo {
    ($fields:literal, $bound:literal) => {
        concat!(
            "SELECT ",
            $fields,
            " FROM received_photos p JOIN chats c ON c.id = p.chat_id
              WHERE p.chat_id = ?1 AND p.owner = ?2 AND p.jpeg IS NOT NULL
                AND c.kind != 'own' AND c.state != 'superseded'
                AND c.group_id = p.group_id AND c.mls_group_id = p.mls_group_id",
            $bound
        )
    };
}

pub(crate) fn cached_stamp(
    conn: &Connection,
    chat_id: &str,
    owner: &str,
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .prepare_cached(cached_photo!("p.event", ""))?
        .query_row(params![chat_id, owner], |row| row.get(0))
        .optional()?)
}

pub(crate) fn photo_bytes(
    conn: &Connection,
    chat_id: &str,
    owner: &str,
    event: &str,
) -> Result<Option<Vec<u8>>, StoreError> {
    Ok(conn
        .prepare_cached(cached_photo!("p.jpeg", " AND p.event = ?3"))?
        .query_row(params![chat_id, owner, event], |row| row.get(0))
        .optional()?)
}

pub(crate) fn photo_len(
    conn: &Connection,
    chat_id: &str,
    owner: &str,
    event: &str,
) -> Result<Option<u64>, StoreError> {
    Ok(conn
        .prepare_cached(cached_photo!("length(p.jpeg)", " AND p.event = ?3"))?
        .query_row(params![chat_id, owner, event], |row| {
            crate::store::read_uint(row, 0)
        })
        .optional()?)
}

pub(crate) fn download(conn: &Connection, now: i64) -> Result<Option<Pending>, StoreError> {
    Ok(conn.prepare_cached(
        "SELECT p.chat_id, p.owner, p.stamp, p.event, p.group_id, p.mls_group_id,
                p.blob_id, p.blob_key, p.digest, p.plain_len, p.attempts
         FROM received_photos p JOIN chats c ON c.id = p.chat_id
         WHERE p.retry_at <= ?1 AND p.blob_id IS NOT NULL AND p.blob_key IS NOT NULL AND p.jpeg IS NULL
            AND c.state = 'active' AND c.group_id = p.group_id AND c.mls_group_id = p.mls_group_id
         ORDER BY p.retry_at, p.chat_id, p.owner LIMIT 1",
    )?.query_row([now], |row| Ok(Pending {
        chat_id: row.get(0)?,
        owner: row.get(1)?,
        version: PhotoStamp { stamp: row.get(2)?, event: row.get(3)? },
        group_id: row.get(4)?,
        mls_group_id: row.get(5)?,
        blob: BlobRef { blob_id: row.get(6)?, key: row.get(7)?, digest: row.get(8)?, plain_len: crate::store::read_uint(row, 9)? },
        attempts: row.get(10)?,
    })).optional()?)
}

pub(crate) fn finish(
    conn: &Connection,
    pending: &Pending,
    jpeg: Option<&[u8]>,
) -> Result<bool, StoreError> {
    let own = pending.owner == "me";
    let updated = conn.execute(
        "UPDATE received_photos SET jpeg = ?8, blob_key = NULL, digest = NULL
         WHERE chat_id = ?1 AND owner = ?2 AND stamp = ?3 AND event = ?4 AND blob_id = ?5
            AND group_id = ?6 AND mls_group_id = ?7 AND blob_key IS NOT NULL",
        params![
            pending.chat_id,
            pending.owner,
            pending.version.stamp,
            pending.version.event,
            pending.blob.blob_id,
            pending.group_id,
            pending.mls_group_id,
            jpeg.filter(|_| !own)
        ],
    )? != 0;
    if updated
        && own
        && let Some(jpeg) = jpeg
    {
        let applied = conn.execute(
            "UPDATE profile_photo SET jpeg = ?3, ready = 1
             WHERE singleton = 1 AND stamp = ?1 AND event = ?2 AND NOT ready",
            params![pending.version.stamp, pending.version.event, jpeg],
        )? != 0;
        if applied {
            super::enqueue_all(conn, false)?;
        }
        return Ok(applied);
    }
    Ok(updated && jpeg.is_some())
}

pub(crate) fn retry_download(
    conn: &Connection,
    pending: &Pending,
    at: i64,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE received_photos SET attempts = ?8, retry_at = ?9
         WHERE chat_id = ?1 AND owner = ?2 AND stamp = ?3 AND event = ?4 AND blob_id = ?5
            AND group_id = ?6 AND mls_group_id = ?7 AND blob_key IS NOT NULL",
        params![
            pending.chat_id,
            pending.owner,
            pending.version.stamp,
            pending.version.event,
            pending.blob.blob_id,
            pending.group_id,
            pending.mls_group_id,
            pending.attempts.saturating_add(1),
            at
        ],
    )?;
    Ok(())
}
