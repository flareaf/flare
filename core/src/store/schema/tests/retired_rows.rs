//! What the removal migrations leave of queued work: a rejoin commit the
//! cell may hold stays to settle by its answer or echo, a group loses only
//! the exact pending commit a never-posted rejoin commit staged, and queued
//! own updates lose the backup settings (docs/guidelines/delivery.md D2,
//! D15–D17; envelopes.md E2, E4).

use rusqlite::{Connection, OptionalExtension, params};

use super::super::migrate;
use super::pre_removal::{Groups, device, frame, old_store};
use crate::content::{Body, Envelope};
use crate::store::{StoreError, mls_rows, outbox};

const RESUMES_REJOIN: &str =
    "{\"kind\":\"clear_revocations\",\"agents\":[],\"resume\":{\"kind\":\"rejoin\"}}";

fn queued(conn: &Connection) -> Result<Vec<String>, StoreError> {
    Ok(conn
        .prepare("SELECT key FROM outbox WHERE chat_id = 'a' ORDER BY seq")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?)
}

/// The frame the ordinary group's pending commit would be sealed in, if
/// it still has one.
fn pending(conn: &Connection, groups: &Groups) -> Result<Option<Vec<u8>>, StoreError> {
    let mls = device(mls_rows::load(conn)?)?;
    let group = mls
        .load_group(&groups.ordinary)
        .map_err(|_| StoreError::Db)?
        .ok_or(StoreError::Db)?;
    if group.pending_commit().is_none() {
        return Ok(None);
    }
    Ok(Some(frame(
        &mls.next_token(&group).map_err(|_| StoreError::Db)?,
    )))
}

#[test]
fn a_rejoin_commit_the_cell_may_hold_stays_queued_with_its_pending_commit() -> Result<(), StoreError>
{
    let (mut conn, groups) = old_store()?;
    // The old client marked the request posted at this epoch before posting.
    conn.execute(
        "INSERT INTO rejoin_requests (target, peer, subject, room, due, expires, posted_epoch)
         VALUES ('a', zeroblob(32), zeroblob(32), 'room', 0, 0, ?1)",
        [groups.epoch],
    )?;
    conn.execute(
        "INSERT INTO outbox (key, chat_id, kind, token, body, epoch, created_at, intent)
         VALUES ('sealed-resume', 'a', 'commit', x'01', x'02', ?1, 0, ?2)",
        params![groups.epoch, RESUMES_REJOIN],
    )?;
    migrate(&mut conn)?;

    assert_eq!(
        queued(&conn)?,
        [
            "sealed-rejoin",
            "update",
            "unreadable",
            "control",
            "sealed-resume"
        ]
    );
    let intent = |key: &str| -> Result<Option<String>, StoreError> {
        Ok(
            conn.query_row("SELECT intent FROM outbox WHERE key = ?1", [key], |row| {
                row.get(0)
            })?,
        )
    };
    // Nothing resumes a rejoin after either settles.
    assert_eq!(intent("sealed-rejoin")?, None);
    assert_eq!(intent("sealed-resume")?, None);
    // It is the commit an echo or a replayed answer settles: the chat's
    // first sealed commit, at the group's epoch, with its pending commit.
    let entry = outbox::prepared_commit(&conn, "a")?.ok_or(StoreError::Db)?;
    assert_eq!(entry.key, "sealed-rejoin");
    assert_eq!(entry.epoch, Some(groups.epoch as u64));
    assert_eq!(entry.body.as_deref(), Some(groups.frame.as_slice()));
    assert_eq!(pending(&conn, &groups)?, Some(groups.frame.clone()));
    Ok(())
}

#[test]
fn a_failed_rejoin_commit_never_clears_a_later_pending_commit() -> Result<(), StoreError> {
    let (mut conn, groups) = old_store()?;
    // Failing cleared each rejoin commit's own pending commit; the one at
    // this epoch now is the ordinary update's. Even a failed frame naming
    // it does not clear it.
    conn.execute(
        "UPDATE outbox SET failed = 1 WHERE key = 'sealed-rejoin'",
        [],
    )?;
    conn.execute(
        "INSERT INTO outbox (key, chat_id, kind, token, body, epoch, created_at, intent, failed)
         VALUES ('failed-resume', 'a', 'commit', x'01', ?1, ?2, 0, ?3, 1)",
        params![groups.frame, groups.epoch, RESUMES_REJOIN],
    )?;
    conn.execute(
        "UPDATE outbox SET token = x'01', body = ?1, epoch = ?2 WHERE key = 'update'",
        params![groups.frame, groups.epoch],
    )?;
    migrate(&mut conn)?;

    assert_eq!(queued(&conn)?, ["update", "unreadable", "control"]);
    assert_eq!(pending(&conn, &groups)?, Some(groups.frame.clone()));
    Ok(())
}

#[test]
fn a_never_posted_rejoin_commit_clears_only_the_commit_it_staged() -> Result<(), StoreError> {
    let (mut conn, groups) = old_store()?;
    conn.execute(
        "UPDATE outbox SET body = ?1 WHERE key = 'sealed-rejoin'",
        [frame(&[0; 32])],
    )?;
    migrate(&mut conn)?;

    assert_eq!(queued(&conn)?, ["update", "unreadable", "control"]);
    assert_eq!(pending(&conn, &groups)?, Some(groups.frame.clone()));
    Ok(())
}

#[test]
fn queued_own_updates_lose_the_backup_settings() -> Result<(), StoreError> {
    let (mut conn, _) = old_store()?;
    let setting = "{\"value\":\"1\",\"at\":1,\"credential\":\"c\",\"signature\":\"s\"}";
    let sync = format!(
        "{{\"v\":1,\"id\":\"AAAAAAAAAAAAAAAAAAAAAA\",\"sent_at\":1,\"kind\":\"sync\",\
         \"settings\":{{\"backup_enabled\":{setting},\"backup_media\":{setting},\
         \"read_receipts\":{setting}}}}}"
    );
    conn.execute(
        "INSERT INTO outbox (key, chat_id, kind, plaintext, created_at)
         VALUES ('own-update', 'a', 'message', CAST(?1 AS BLOB), 0)",
        [&sync],
    )?;
    conn.execute(
        "INSERT INTO own_pending (key, plaintext) VALUES ('parked', CAST(?1 AS BLOB))",
        [&sync],
    )?;
    migrate(&mut conn)?;

    for sql in [
        "SELECT plaintext FROM outbox WHERE key = 'own-update'",
        "SELECT plaintext FROM own_pending WHERE key = 'parked'",
    ] {
        let bytes: Option<Vec<u8>> = conn.query_row(sql, [], |row| row.get(0)).optional()?;
        let envelope =
            Envelope::from_bytes(&bytes.ok_or(StoreError::Db)?).map_err(|_| StoreError::Db)?;
        let Body::Sync(sync) = envelope.body else {
            return Err(StoreError::Db);
        };
        assert_eq!(
            sync.settings.keys().collect::<Vec<_>>(),
            ["read_receipts"],
            "{sql}"
        );
    }
    Ok(())
}
