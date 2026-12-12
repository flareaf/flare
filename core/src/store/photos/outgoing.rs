//! One current profile announcement per delivery target (delivery.md D11–D13, D17).

use rusqlite::{Connection, OptionalExtension, params};
use zeroize::Zeroizing;

use crate::codec::new_id;
use crate::media::photos::PhotoStamp;
use crate::store::StoreError;

pub(crate) struct Job {
    pub(crate) chat_id: String,
    pub(crate) generation: String,
    pub(crate) version: PhotoStamp,
    pub(crate) jpeg: Option<Zeroizing<Vec<u8>>>,
    pub(crate) attempts: u32,
}

pub(crate) fn enqueue(conn: &Connection, chat_id: &str) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO photo_jobs(chat_id, generation)
         SELECT c.id, ?2 FROM chats c, profile_photo p
         WHERE c.id = ?1 AND c.state = 'active' AND c.group_id IS NOT NULL AND p.ready = 1
         ON CONFLICT(chat_id) DO UPDATE SET generation = excluded.generation,
            attempts = 0, retry_at = 0",
        params![chat_id, new_id()],
    )?;
    Ok(())
}

pub(crate) fn enqueue_all(conn: &Connection, include_own: bool) -> Result<(), StoreError> {
    // Generation is matched together with the target; one random ID names
    // this batch, and a membership replay replaces just its target's ID.
    conn.execute(
        "INSERT INTO photo_jobs(chat_id, generation)
         SELECT id, ?1 FROM chats WHERE group_id IS NOT NULL AND state = 'active'
            AND (?2 OR kind != 'own')
         ON CONFLICT(chat_id) DO UPDATE SET generation = excluded.generation,
            attempts = 0, retry_at = 0",
        params![new_id(), include_own],
    )?;
    Ok(())
}

pub(crate) fn job(conn: &Connection, now: i64) -> Result<Option<Job>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT p.chat_id, p.generation, m.stamp, m.event, m.jpeg, p.attempts
             FROM photo_jobs p JOIN chats c ON c.id = p.chat_id, profile_photo m
             WHERE p.retry_at <= ?1 AND m.ready = 1 AND c.group_id IS NOT NULL AND c.state = 'active'
                AND (c.kind != 'own' OR c.can_post)
             ORDER BY p.retry_at, p.chat_id LIMIT 1",
        )?
        .query_row([now], |row| {
            Ok(Job {
                chat_id: row.get(0)?,
                generation: row.get(1)?,
                version: PhotoStamp { stamp: row.get(2)?, event: row.get(3)? },
                jpeg: row.get::<_, Option<Vec<u8>>>(4)?.map(Zeroizing::new),
                attempts: row.get(5)?,
            })
        })
        .optional()?)
}

pub(crate) fn job_is_current(conn: &Connection, job: &Job) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM photo_jobs p, profile_photo m
          WHERE p.chat_id = ?1 AND p.generation = ?2 AND m.stamp = ?3 AND m.event = ?4 AND m.ready)",
        params![job.chat_id, job.generation, job.version.stamp, job.version.event],
        |row| row.get(0),
    )?)
}

pub(crate) fn complete(conn: &Connection, job: &Job) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM photo_jobs WHERE chat_id = ?1 AND generation = ?2",
        params![job.chat_id, job.generation],
    )?;
    Ok(())
}

pub(crate) fn retry_job(conn: &Connection, job: &Job, at: i64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE photo_jobs SET attempts = ?3, retry_at = ?4 WHERE chat_id = ?1 AND generation = ?2",
        params![
            job.chat_id,
            job.generation,
            job.attempts.saturating_add(1),
            at
        ],
    )?;
    Ok(())
}
