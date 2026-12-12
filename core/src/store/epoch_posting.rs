//! Posting authority follows the MLS epoch of the message (docs/guidelines/
//! envelopes.md E2, E4; wireframe 11.6). Keep no more past policies than
//! OpenMLS keeps decryption secrets, in the same SQLCipher transaction.

use rusqlite::{Connection, OptionalExtension, params};

use super::StoreError;
use crate::credential::Kind;
use crate::mls::{GroupState, PAST_EPOCHS, Who, may_post_with};

pub(crate) fn remember(
    conn: &Connection,
    chat_id: &str,
    epoch: u64,
    state: &GroupState,
) -> Result<(), StoreError> {
    let rules =
        serde_json::to_string(&(&state.send_messages, &state.admins, &state.posting_agents))
            .map_err(|_| StoreError::Db)?;
    conn.execute(
        "INSERT INTO epoch_posting (chat_id, epoch, rules) VALUES (?1, ?2, ?3)
         ON CONFLICT (chat_id, epoch) DO UPDATE SET rules = excluded.rules",
        params![chat_id, epoch as i64, rules],
    )?;
    conn.execute(
        "DELETE FROM epoch_posting WHERE chat_id = ?1 AND epoch < ?2",
        params![
            chat_id,
            epoch.saturating_add(1).saturating_sub(PAST_EPOCHS as u64) as i64
        ],
    )?;
    Ok(())
}

pub(crate) fn may_post(
    conn: &Connection,
    chat_id: &str,
    epoch: u64,
    sender: &[u8; 32],
    kind: Kind,
) -> Result<bool, StoreError> {
    let rules: Option<String> = conn
        .prepare_cached("SELECT rules FROM epoch_posting WHERE chat_id = ?1 AND epoch = ?2")?
        .query_row(params![chat_id, epoch as i64], |row| row.get(0))
        .optional()?;
    let Some(rules) = rules else {
        return Ok(false);
    };
    let (who, admins, agents): (Who, Vec<String>, Vec<String>) =
        serde_json::from_str(&rules).map_err(|_| StoreError::Db)?;
    Ok(may_post_with(who, &admins, &agents, sender, kind))
}

pub(crate) fn clear(conn: &Connection, chat_id: &str) -> Result<(), StoreError> {
    conn.execute("DELETE FROM epoch_posting WHERE chat_id = ?1", [chat_id])?;
    Ok(())
}
