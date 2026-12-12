//! This device's own pin actions while they are being sent, kept apart from
//! the accepted state (docs/guidelines/delivery.md D15–D17;
//! docs/guidelines/envelopes.md E1). The shelf shows the newest one over the
//! accepted pin; accepted by the cell it becomes an accepted action, refused
//! it is dropped. Each row goes with its outbox entry.

use rusqlite::{Connection, OptionalExtension, params};

use super::{Pin, apply_pin};
use crate::codec::sha256;
use crate::store::{StoreError, read_optional_uint, read_uint, sql_uint};

/// Unsent or unsettled actions over the accepted state, newest per message.
/// A failed entry no longer shows.
macro_rules! pending {
    () => {
        "SELECT s.chat_id, s.message_id, s.pinned, s.at, s.event, s.seq FROM pin_sends s
         JOIN outbox o ON o.seq = s.seq AND o.failed = 0"
    };
}
pub(super) use pending;

/// One queued action and whether an attempt may already have reached the cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Send {
    pub chat_id: String,
    pub message_id: String,
    pub pin: Pin,
    pub exposed: bool,
}

pub(crate) fn queue(
    conn: &Connection,
    seq: i64,
    chat_id: &str,
    message_id: &str,
    pin: &Pin,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "INSERT INTO pin_sends (seq, chat_id, message_id, pinned, at, event)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        seq,
        chat_id,
        message_id,
        pin.pinned,
        sql_uint(pin.at)?,
        pin.event
    ])?;
    Ok(())
}

pub(crate) fn get(conn: &Connection, seq: i64, me: &[u8; 32]) -> Result<Option<Send>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT chat_id, message_id, pinned, at, event, exposed FROM pin_sends WHERE seq = ?1",
        )?
        .query_row([seq], |row| {
            Ok(Send {
                chat_id: row.get(0)?,
                message_id: row.get(1)?,
                pin: Pin {
                    pinned: row.get(2)?,
                    at: read_uint(row, 3)?,
                    actor: *me,
                    event: row.get(4)?,
                },
                exposed: row.get(5)?,
            })
        })
        .optional()?)
}

/// What this device shows for one message: its newest pending action, or
/// else the accepted one.
pub(crate) fn shown(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    me: &[u8; 32],
) -> Result<Option<Pin>, StoreError> {
    let pending = conn
        .prepare_cached(concat!(
            pending!(),
            " WHERE s.chat_id = ?1 AND s.message_id = ?2 ORDER BY s.seq DESC LIMIT 1"
        ))?
        .query_row(params![chat_id, message_id], |row| {
            Ok(Pin {
                pinned: row.get(2)?,
                at: read_uint(row, 3)?,
                actor: *me,
                event: row.get(4)?,
            })
        })
        .optional()?;
    match pending {
        Some(pin) => Ok(Some(pin)),
        None => super::pin(conn, chat_id, message_id),
    }
}

/// The pin's bytes are about to go to the cell: from now on they may be
/// there, so they are only replayed and never cancelled. Returns whether
/// they already might have been, or `None` when `seq` is not a pin.
pub(crate) fn begin(conn: &Connection, seq: i64) -> Result<Option<bool>, StoreError> {
    let before = conn
        .prepare_cached("SELECT exposed FROM pin_sends WHERE seq = ?1")?
        .query_row([seq], |row| row.get(0))
        .optional()?;
    if before == Some(false) {
        expose(conn, seq, true)?;
    }
    Ok(before)
}

/// Marks whether an attempt of `seq` may be at the cell: set when one was
/// made, cleared when the cell's definite answer proves none was taken.
pub(crate) fn expose(conn: &Connection, seq: i64, exposed: bool) -> Result<(), StoreError> {
    conn.prepare_cached("UPDATE pin_sends SET exposed = ?2 WHERE seq = ?1")?
        .execute(params![seq, exposed])?;
    Ok(())
}

/// The newest stamp an action of `seq`'s message carries, accepted or still
/// queued ahead of `seq`: what a rebased stamp must follow.
pub(crate) fn before(conn: &Connection, seq: i64) -> Result<Option<u64>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT max(at) FROM (
                 SELECT q.at FROM pin_sends s JOIN pin_sends q
                     ON q.chat_id = s.chat_id AND q.message_id = s.message_id AND q.seq < s.seq
                 WHERE s.seq = ?1
                 UNION ALL
                 SELECT p.at FROM pin_sends s JOIN pins p
                     ON p.chat_id = s.chat_id AND p.message_id = s.message_id
                 WHERE s.seq = ?1
             )",
        )?
        .query_row([seq], |row| read_optional_uint(row, 0))?)
}

/// Restamps an action no attempt has sent yet: its plaintext and its own
/// row, never bytes that may already be at the cell.
pub(crate) fn rebase(
    conn: &Connection,
    seq: i64,
    plaintext: &[u8],
    at: u64,
) -> Result<(), StoreError> {
    conn.prepare_cached("UPDATE outbox SET plaintext = ?2 WHERE seq = ?1 AND body IS NULL")?
        .execute(params![seq, plaintext])?;
    conn.prepare_cached("UPDATE pin_sends SET at = ?2 WHERE seq = ?1 AND exposed = 0")?
        .execute(params![seq, sql_uint(at)?])?;
    Ok(())
}

/// Whether an attempt of `seq` may already be at the cell.
pub(crate) fn exposed(conn: &Connection, seq: i64) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("SELECT exposed FROM pin_sends WHERE seq = ?1")?
        .query_row([seq], |row| row.get(0))
        .optional()?
        .unwrap_or(false))
}

/// Settle `seq`'s action: accepted by the cell it becomes this account's
/// accepted action; otherwise it is dropped. The caller removes the entry.
/// Returns the chat whose shelf this settled, if `seq` was a pin.
pub(crate) fn settle(
    conn: &Connection,
    seq: i64,
    me: &[u8; 32],
    accepted: bool,
) -> Result<Option<String>, StoreError> {
    let Some(send) = get(conn, seq, me)? else {
        return Ok(None);
    };
    if accepted {
        apply_pin(conn, &send.chat_id, &send.message_id, &send.pin)?;
    }
    conn.prepare_cached("DELETE FROM pin_sends WHERE seq = ?1")?
        .execute([seq])?;
    Ok(Some(send.chat_id))
}

/// Stop sending an action that may already be at the cell: it no longer
/// shows, and only the mailbox echo of its exact bytes, `sealed`, can still
/// make it accepted. The caller removes the outbox entry.
pub(crate) fn watch(conn: &Connection, seq: i64, sealed: &[u8]) -> Result<(), StoreError> {
    conn.prepare_cached(
        "INSERT INTO pin_echoes (digest, chat_id, message_id, pinned, at, event)
         SELECT ?2, s.chat_id, s.message_id, s.pinned, s.at, s.event FROM pin_sends s
         JOIN messages m ON m.chat_id = s.chat_id AND m.id = s.message_id
         WHERE s.seq = ?1
         ON CONFLICT DO NOTHING",
    )?
    .execute(params![seq, sha256(sealed)])?;
    Ok(())
}

/// The cell delivered these exact bytes of this device's own in `chat_id`:
/// a pin still queued or watched for them is accepted. Returns whether one
/// was. A queued one leaves the outbox, so it is never posted again.
pub(crate) fn echoed(
    conn: &Connection,
    chat_id: &str,
    sealed: &[u8],
    me: &[u8; 32],
) -> Result<bool, StoreError> {
    let queued: Option<i64> = conn
        .prepare_cached(
            "SELECT o.seq FROM outbox o JOIN pin_sends s ON s.seq = o.seq
             WHERE o.chat_id = ?1 AND o.body = ?2",
        )?
        .query_row(params![chat_id, sealed], |row| row.get(0))
        .optional()?;
    if let Some(seq) = queued {
        settle(conn, seq, me, true)?;
        crate::store::outbox::remove(conn, seq)?;
        return Ok(true);
    }
    let watched = conn
        .prepare_cached(
            "DELETE FROM pin_echoes WHERE digest = ?1 AND chat_id = ?2
             RETURNING message_id, pinned, at, event",
        )?
        .query_row(params![sha256(sealed), chat_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                Pin {
                    pinned: row.get(1)?,
                    at: read_uint(row, 2)?,
                    actor: *me,
                    event: row.get(3)?,
                },
            ))
        })
        .optional()?;
    match watched {
        Some((message_id, pin)) => {
            apply_pin(conn, chat_id, &message_id, &pin)?;
            Ok(true)
        }
        None => Ok(false),
    }
}
