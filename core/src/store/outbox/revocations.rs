//! The cell refused a commit until revoked agents are removed; retain intent
//! without blocking application traffic (docs/guidelines/agents.md A4).

use rusqlite::{Connection, params};

use super::{StoreError, new_id};
use crate::store::sql_uint;
use crate::sync::commit::CommitIntent;

pub(crate) fn continue_commit(
    conn: &Connection,
    seq: i64,
    intent: &CommitIntent,
) -> Result<(), StoreError> {
    let intent = serde_json::to_string(intent).map_err(|_| StoreError::Db)?;
    conn.execute(
        "UPDATE outbox SET key = ?2, intent = ?3, body = NULL, token = NULL, epoch = NULL,
                not_before = 0, retry_delay = 0, parked_epoch = NULL, remade = 0, attempts = 0,
                removal_posted = 0
         WHERE seq = ?1 AND kind = 'commit' AND failed = 0",
        params![seq, new_id(), intent],
    )?;
    Ok(())
}

/// Success of the revocation-only step (or nothing left to remove) makes
/// the original foreground intent eligible again at its original position.
pub(crate) fn finish_intent(
    conn: &Connection,
    seq: i64,
    intent: Option<&CommitIntent>,
) -> Result<bool, StoreError> {
    if let Some(CommitIntent::ClearRevocations { resume, .. }) = intent {
        continue_commit(conn, seq, resume)?;
        return Ok(true);
    }
    super::remove(conn, seq)?;
    Ok(false)
}

pub(crate) fn park(conn: &Connection, seq: i64, epoch: u64, now: u64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE outbox SET body = NULL, token = NULL, epoch = NULL, parked_epoch = ?2,
               not_before = max(?3, created_at + ?4), retry_delay = ?4, removal_posted = 0
         WHERE seq = ?1 AND kind = 'commit' AND failed = 0",
        params![
            seq,
            sql_uint(epoch)?,
            sql_uint(now)?,
            sql_uint(crate::sync::SEND_FOR)?
        ],
    )?;
    Ok(())
}

pub(crate) fn unpark(conn: &Connection, chat_id: &str, epoch: u64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE outbox SET parked_epoch = NULL, not_before = 0, retry_delay = 0
         WHERE chat_id = ?1 AND parked_epoch < ?2 AND failed = 0",
        params![chat_id, sql_uint(epoch)?],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::outbox;

    #[test]
    fn one_day_expiry_makes_the_parked_commit_due_to_fail_without_holding_sends()
    -> Result<(), StoreError> {
        let mut conn = Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut conn)?;
        conn.execute(
            "INSERT INTO chats (id, mls_group_id, created_at, updated_at)
             VALUES ('chat', X'01', 100, 100)",
            [],
        )?;
        outbox::queue_intent(&conn, "chat", &CommitIntent::Update, 100)?;
        let parked = conn.last_insert_rowid();
        park(&conn, parked, 5, 101)?;
        outbox::queue_message(&conn, "chat", Some("message"), b"hello", 102)?;
        let message = conn.last_insert_rowid();
        let expiry = 100 + crate::sync::SEND_FOR;
        unpark(&conn, "chat", 5)?;
        assert!(!outbox::commit_before(&conn, "chat", message)?);
        assert_eq!(outbox::next_wait(&conn)?, Some(expiry));
        assert_eq!(outbox::due(&conn, expiry - 1)?[0].seq, message);
        assert_eq!(outbox::due(&conn, expiry)?[0].seq, parked);
        assert!(outbox::get(&conn, parked)?.is_some_and(|row| row.parked && row.body.is_none()));
        Ok(())
    }
}
