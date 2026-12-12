//! Whether a person's queued text may already be at the cell
//! (docs/guidelines/delivery.md D15–D17; envelopes.md E1; text.md T2). A
//! failed state is not that evidence. A text starts never dispatched; right
//! before a post may leave, in the step that checked its bytes, it is marked
//! posting; only the cell's own refusal of an attempt that began with nothing
//! possibly there settles it refused. A lost or unreadable answer, a crash
//! mid-post, a post after either, and every entry queued before this record
//! leave it possibly submitted for good. Only never-dispatched or refused
//! text may be replaced, and then only under a new key for the new bytes.

use rusqlite::{Connection, OptionalExtension, params};

use crate::codec::new_id;
use crate::store::{StoreError, sql_uint};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dispatch {
    /// No post of these bytes was ever allowed to leave.
    Never,
    /// A post from a clean state may be on its way; not yet answered.
    Posting,
    /// Every post so far was refused by the cell itself.
    Refused,
    /// The cell may have it.
    Possibly,
}

impl Dispatch {
    fn code(self) -> i64 {
        match self {
            Self::Never => 0,
            Self::Posting => 1,
            Self::Refused => 2,
            Self::Possibly => 3,
        }
    }

    fn read(code: i64) -> Self {
        match code {
            0 => Self::Never,
            1 => Self::Posting,
            2 => Self::Refused,
            _ => Self::Possibly,
        }
    }
}

/// A person's new text entry starts never dispatched, in the transaction
/// that queued it.
pub(crate) fn track(conn: &Connection, chat_id: &str, message_id: &str) -> Result<(), StoreError> {
    let tracked = conn
        .prepare_cached(
            "INSERT INTO text_sends (seq, dispatch)
             SELECT seq, 0 FROM outbox
             WHERE chat_id = ?1 AND message_id = ?2 AND kind = 'message'",
        )?
        .execute([chat_id, message_id])?;
    if tracked != 1 {
        return Err(StoreError::Db);
    }
    Ok(())
}

/// `None` for an entry with no record: anything but a person's text, or
/// one queued before this record existed, which counts as possibly submitted.
pub(crate) fn state(conn: &Connection, seq: i64) -> Result<Option<Dispatch>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT dispatch FROM text_sends WHERE seq = ?1")?
        .query_row([seq], |row| row.get(0))
        .optional()?
        .map(Dispatch::read))
}

/// A post of the checked live bytes is about to leave: from a clean state
/// it is posting; after an unanswered post it is possibly submitted.
pub(crate) fn begin(conn: &Connection, seq: i64) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE text_sends SET dispatch = CASE WHEN dispatch IN (0, 2) THEN 1 ELSE 3 END
         WHERE seq = ?1 AND EXISTS (SELECT 1 FROM outbox WHERE seq = ?1 AND failed = 0)",
    )?
    .execute([seq])?;
    Ok(())
}

/// The answer to a post that began clean: `refused` only for the cell's own
/// refusal of it. Any other state is left as it is.
pub(crate) fn answered(conn: &Connection, seq: i64, refused: bool) -> Result<(), StoreError> {
    let next = if refused {
        Dispatch::Refused
    } else {
        Dispatch::Possibly
    };
    conn.prepare_cached("UPDATE text_sends SET dispatch = ?2 WHERE seq = ?1 AND dispatch = 1")?
        .execute(params![seq, next.code()])?;
    Ok(())
}

/// Whether a retry must replay the entry's sealed bytes as they are: a
/// post of them may be at the cell, so new bytes under a new key could
/// deliver it twice (D17).
pub(crate) fn replays(conn: &Connection, seq: i64) -> Result<bool, StoreError> {
    Ok(matches!(
        state(conn, seq)?,
        Some(Dispatch::Posting | Dispatch::Possibly)
    ))
}

/// The version of the failed text `message_id` that the cell provably never
/// took (its queue entry), or `None` when none is.
pub(crate) fn revisable(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<Option<u64>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT o.seq FROM outbox o JOIN text_sends t ON t.seq = o.seq
             WHERE o.chat_id = ?1 AND o.message_id = ?2 AND o.kind = 'message'
               AND o.failed = 1 AND t.dispatch IN (0, 2)",
        )?
        .query_row([chat_id, message_id], |row| row.get::<_, i64>(0))
        .optional()?
        .and_then(|seq| u64::try_from(seq).ok()))
}

/// New words for a failed text the cell provably never took.
pub(crate) struct Replacement<'a> {
    pub chat_id: &'a str,
    pub message_id: &'a str,
    /// The version the person saw (`revisable`).
    pub version: u64,
    pub plaintext: &'a [u8],
    pub text: &'a str,
    pub text_format: Option<u8>,
    pub reply_to: Option<&'a str>,
    /// Unix seconds, the queue's own clock.
    pub now: u64,
}

/// Compares and replaces in the caller's transaction: the entry must still
/// be that version, failed and provably unaccepted. The new bytes take a
/// new place at the end of the chat's queue, behind every change queued
/// since (a member's removal too), under a new key and never dispatched;
/// the timeline row keeps its id, place and expiry and is sending again.
/// The new version, or `None` with nothing changed.
pub(crate) fn replace(conn: &Connection, new: &Replacement<'_>) -> Result<Option<u64>, StoreError> {
    let old = sql_uint(new.version)?;
    let current: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM outbox o JOIN text_sends t ON t.seq = o.seq
             WHERE o.seq = ?1 AND o.chat_id = ?2 AND o.message_id = ?3 AND o.kind = 'message'
               AND o.failed = 1 AND t.dispatch IN (0, 2))",
        )?
        .query_row(params![old, new.chat_id, new.message_id], |row| row.get(0))?;
    if !current {
        return Ok(None);
    }
    conn.prepare_cached(
        "INSERT INTO outbox (key, chat_id, kind, message_id, plaintext, created_at)
         VALUES (?1, ?2, 'message', ?3, ?4, ?5)",
    )?
    .execute(params![
        new_id(),
        new.chat_id,
        new.message_id,
        new.plaintext,
        sql_uint(new.now)?
    ])?;
    let seq = conn.last_insert_rowid();
    // Posting rules travel with the words; the old entry and its record go.
    conn.prepare_cached("UPDATE outbox_without_agents SET seq = ?2 WHERE seq = ?1")?
        .execute([old, seq])?;
    conn.prepare_cached("INSERT INTO text_sends (seq, dispatch) VALUES (?1, 0)")?
        .execute([seq])?;
    conn.prepare_cached("DELETE FROM outbox WHERE seq = ?1")?
        .execute([old])?;
    let rewritten = conn
        .prepare_cached(
            // New words never keep the earlier words' preview (E11).
            "UPDATE messages SET text = ?3, text_format = ?4, format_event = NULL,
                 reply_to = ?5, state = 'sending', text_version = text_version + 1,
                 link_preview = NULL
             WHERE chat_id = ?1 AND id = ?2 AND mine = 1 AND state = 'failed'
               AND system IS NULL AND retracted = 0 AND edit_event IS NULL",
        )?
        .execute(params![
            new.chat_id,
            new.message_id,
            new.text,
            new.text_format,
            new.reply_to
        ])?;
    // The caller read this row in the same transaction; anything else
    // rolls the whole replacement back.
    if rewritten != 1 {
        return Err(StoreError::Db);
    }
    // New words never keep a choice made for the earlier words' card.
    crate::store::card_display::clear(conn, new.chat_id, new.message_id)?;
    u64::try_from(seq).map(Some).map_err(|_| StoreError::Db)
}

#[cfg(test)]
mod tests;
