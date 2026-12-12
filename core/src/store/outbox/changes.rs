//! Queue mutations when chat or delivery state changes (delivery.md D16,
//! D17; docs/guidelines/envelopes.md E2).

use rusqlite::{Connection, params};

use super::StoreError;

/// Reopening the add-agents sheet must not claim a second key package while
/// the exact first admission is pending, even during a revocation cleanup.
pub(crate) fn has_pending_agent_add(
    conn: &Connection,
    chat_id: &str,
    agent_id: &str,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM outbox
             WHERE chat_id = ?1 AND kind = 'commit' AND failed = 0 AND (
                 (json_extract(intent, '$.kind') = 'add_agent'
                    AND json_extract(intent, '$.agent_id') = ?2)
                 OR (json_extract(intent, '$.kind') = 'clear_revocations'
                    AND json_extract(intent, '$.resume.kind') = 'add_agent'
                    AND json_extract(intent, '$.resume.agent_id') = ?2)))",
        )?
        .query_row(params![chat_id, agent_id], |row| row.get(0))?)
}

/// Fail every live entry for a chat, returning its visible message IDs.
pub fn fail_chat(conn: &Connection, chat_id: &str) -> Result<Vec<String>, StoreError> {
    conn.execute(
        "DELETE FROM outbox_trees WHERE seq IN (SELECT seq FROM outbox WHERE chat_id = ?1)",
        [chat_id],
    )?;
    failed_ids(conn, chat_id, false)
}

/// The MLS chat still exists, but there is no peer to receive application data.
pub(crate) fn fail_chat_messages(
    conn: &Connection,
    chat_id: &str,
) -> Result<Vec<String>, StoreError> {
    failed_ids(conn, chat_id, true)
}

fn failed_ids(
    conn: &Connection,
    chat_id: &str,
    messages_only: bool,
) -> Result<Vec<String>, StoreError> {
    let mut statement = conn.prepare_cached(
        "UPDATE outbox SET failed = 1 WHERE chat_id = ?1 AND failed = 0
         AND (NOT ?2 OR kind = 'message') RETURNING message_id",
    )?;
    let rows = statement.query_map(params![chat_id, messages_only], |row| {
        row.get::<_, Option<String>>(0)
    })?;
    let mut ids = Vec::new();
    for id in rows {
        ids.extend(id?);
    }
    Ok(ids)
}

/// Record a submission before I/O. A restart or ambiguous reply must not
/// make the next answer evidence that these bytes were never accepted.
pub(crate) fn first_removal_post(conn: &Connection, seq: i64) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE outbox SET removal_posted = 1 WHERE seq = ?1 AND removal_posted = 0
         AND json_extract(intent, '$.kind') = 'maintain_leaves'",
        [seq],
    )? != 0)
}

pub(crate) fn removal_posted(conn: &Connection, seq: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT removal_posted FROM outbox WHERE seq = ?1",
        [seq],
        |row| row.get(0),
    )?)
}

/// This submission definitely never took effect; not an epoch-race remake.
pub(crate) fn discard_unaccepted_removal(conn: &Connection, seq: i64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE outbox SET token = NULL, body = NULL, epoch = NULL, removal_posted = 0 WHERE seq = ?1",
        [seq],
    )?;
    Ok(())
}
