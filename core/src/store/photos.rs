//! Profile photo masters, desired deliveries and authenticated relay pointers
//! (ARCHITECTURE.md §7; docs/guidelines/envelopes.md E1–E2, delivery.md D11–D13).

mod incoming;
mod outgoing;

pub(crate) use incoming::{
    Pending, accept, cached_stamp, download, finish, photo_bytes, photo_len, retry_download,
};
pub(crate) use outgoing::{Job, complete, enqueue, enqueue_all, job, job_is_current, retry_job};

use rusqlite::{Connection, OptionalExtension, params};

use crate::codec::new_id;
use crate::media::photos::PhotoStamp;

use super::StoreError;

pub(crate) const MIGRATION: &str = "
    CREATE TABLE profile_photo (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        stamp INTEGER NOT NULL,
        event TEXT NOT NULL,
        jpeg BLOB,
        ready INTEGER NOT NULL
    );
    CREATE TABLE profile_photo_events (
        event TEXT PRIMARY KEY,
        stamp INTEGER NOT NULL
    );
    CREATE TABLE photo_jobs (
        chat_id TEXT PRIMARY KEY REFERENCES chats(id) ON DELETE CASCADE,
        generation TEXT NOT NULL,
        attempts INTEGER NOT NULL DEFAULT 0,
        retry_at INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE received_photos (
        chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
        owner TEXT NOT NULL,
        stamp INTEGER NOT NULL,
        event TEXT NOT NULL,
        group_id TEXT NOT NULL,
        mls_group_id BLOB NOT NULL,
        blob_id TEXT,
        blob_key BLOB,
        digest BLOB,
        plain_len INTEGER,
        jpeg BLOB,
        retry_at INTEGER NOT NULL DEFAULT 0,
        attempts INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (chat_id, owner)
    );
    CREATE TABLE photo_events (
        chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
        owner TEXT NOT NULL,
        event TEXT NOT NULL,
        stamp INTEGER NOT NULL,
        removed INTEGER NOT NULL,
        PRIMARY KEY (chat_id, owner, event)
    );
    CREATE TABLE photo_relays (
        chat_id TEXT NOT NULL,
        owner TEXT NOT NULL,
        event TEXT NOT NULL,
        blob_id TEXT NOT NULL,
        PRIMARY KEY (chat_id, owner, event, blob_id),
        FOREIGN KEY (chat_id, owner, event) REFERENCES photo_events(chat_id, owner, event)
            ON DELETE CASCADE
    );
    CREATE INDEX photo_jobs_due ON photo_jobs(retry_at, chat_id);
    CREATE INDEX received_photos_due ON received_photos(retry_at, chat_id, owner)
        WHERE blob_id IS NOT NULL AND blob_key IS NOT NULL AND jpeg IS NULL;
";

pub(crate) fn local_stamp(conn: &Connection) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT event FROM profile_photo WHERE singleton = 1 AND jpeg IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn local_version(conn: &Connection) -> Result<Option<PhotoStamp>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT stamp, event FROM profile_photo WHERE singleton = 1",
            [],
            |row| {
                Ok(PhotoStamp {
                    stamp: row.get(0)?,
                    event: row.get(1)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn next_version(conn: &Connection, now: u64) -> Result<PhotoStamp, StoreError> {
    let now = super::sql_uint(now)?;
    let stamp = match local_version(conn)? {
        Some(prior) => now.max(prior.stamp.checked_add(1).ok_or(StoreError::Db)?),
        None => now,
    };
    Ok(PhotoStamp {
        stamp,
        event: new_id(),
    })
}

pub(crate) fn may_receive_local(
    conn: &Connection,
    version: &PhotoStamp,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM profile_photo_events WHERE event = ?1 AND stamp != ?2)
         AND NOT EXISTS(SELECT 1 FROM profile_photo WHERE ready AND stamp = ?2 AND event = ?1)",
        params![version.event, version.stamp],
        |row| row.get(0),
    )?)
}

pub(crate) fn local_bytes(conn: &Connection, event: &str) -> Result<Option<Vec<u8>>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT jpeg FROM profile_photo WHERE singleton = 1 AND event = ?1 AND jpeg IS NOT NULL",
            [event],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn local_len(conn: &Connection, event: &str) -> Result<Option<u64>, StoreError> {
    Ok(conn.prepare_cached(
        "SELECT length(jpeg) FROM profile_photo WHERE singleton = 1 AND event = ?1 AND jpeg IS NOT NULL",
    )?.query_row([event], |row| super::read_uint(row, 0)).optional()?)
}

pub(crate) fn set_local(
    conn: &Connection,
    version: &PhotoStamp,
    jpeg: Option<&[u8]>,
    ready: bool,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO profile_photo_events (event, stamp) VALUES (?1, ?2) ON CONFLICT(event) DO NOTHING",
        params![version.event, version.stamp],
    )?;
    conn.execute(
        "INSERT INTO profile_photo (singleton, stamp, event, jpeg, ready) VALUES (1, ?1, ?2, ?3, ?4)
         ON CONFLICT(singleton) DO UPDATE SET stamp = excluded.stamp, event = excluded.event,
            jpeg = excluded.jpeg, ready = excluded.ready",
        params![version.stamp, version.event, jpeg, ready],
    )?;
    conn.execute(
        "DELETE FROM received_photos WHERE owner = 'me' AND (stamp != ?1 OR event != ?2)",
        params![version.stamp, version.event],
    )?;
    conn.execute("DELETE FROM photo_jobs", [])?;
    Ok(())
}

pub(crate) fn next_due(conn: &Connection) -> Result<Option<i64>, StoreError> {
    Ok(conn.query_row(
        "SELECT min(due) FROM (
            SELECT min(p.retry_at) AS due FROM photo_jobs p JOIN chats c ON c.id = p.chat_id
            WHERE c.state = 'active' AND c.group_id IS NOT NULL AND (c.kind != 'own' OR c.can_post)
            UNION ALL
            SELECT min(p.retry_at) FROM received_photos p JOIN chats c ON c.id = p.chat_id
            WHERE c.state = 'active' AND c.group_id = p.group_id AND c.mls_group_id = p.mls_group_id
                AND p.blob_id IS NOT NULL AND p.blob_key IS NOT NULL AND p.jpeg IS NULL
        )",
        [],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests;
