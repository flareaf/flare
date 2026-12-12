//! Previously admitted devices may send a snapshot for an exact newer leaf
//! (ARCHITECTURE.md D12; delivery.md D2, D16; envelopes.md E2).

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::store::{StoreError, outbox};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Pending,
    Queued,
    Sent,
    Failed,
    Retired,
}

pub(crate) struct Outgoing {
    pub subject: [u8; 32],
    pub due_at: u64,
    pub expedited: bool,
    pub retry_at: u64,
    pub phase: Phase,
}

fn row(row: &Row<'_>) -> rusqlite::Result<Outgoing> {
    let phase = match row.get_ref(4)?.as_str()? {
        "pending" => Phase::Pending,
        "queued" => Phase::Queued,
        "failed" => Phase::Failed,
        "sent" => Phase::Sent,
        "retired" => Phase::Retired,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(Outgoing {
        subject: row.get(0)?,
        due_at: row.get::<_, i64>(1)? as u64,
        expedited: row.get(2)?,
        retry_at: row.get::<_, i64>(3)? as u64,
        phase,
    })
}

pub(crate) fn schedule(
    conn: &Connection,
    subject: &[u8; 32],
    epoch: u64,
    due_at: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO history_out (subject, admitted_epoch, due_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(subject) DO NOTHING",
        params![subject, epoch as i64, due_at as i64],
    )?;
    Ok(())
}

pub(crate) fn get(conn: &Connection, subject: &[u8; 32]) -> Result<Option<Outgoing>, StoreError> {
    Ok(conn.prepare_cached(
        "SELECT subject, due_at, expedited, retry_at, phase FROM history_out WHERE subject = ?1",
    )?.query_row([subject], row).optional()?)
}

/// One page of work is a single target. Keep the 24-hour rule separate from
/// a transport retry; neither clock can skip the other gate.
pub(crate) fn next(
    conn: &Connection,
    now: u64,
    retry_now: u64,
) -> Result<Option<Outgoing>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT subject, due_at, expedited, retry_at, phase FROM history_out
         WHERE phase = 'pending' AND NOT held AND (expedited OR due_at <= ?1) AND retry_at <= ?2
         ORDER BY expedited DESC, due_at, subject LIMIT 1",
        )?
        .query_row(params![now as i64, retry_now as i64], row)
        .optional()?)
}

pub(crate) fn next_deadline(conn: &Connection) -> Result<Option<u64>, StoreError> {
    Ok(conn.query_row(
        "SELECT min(due_at) FROM history_out WHERE phase = 'pending' AND NOT held AND NOT expedited AND retry_at = 0",
        [], |row| row.get::<_, Option<i64>>(0),
    )?.map(|at| at as u64))
}

pub(crate) fn pending(conn: &Connection) -> Result<Vec<Outgoing>, StoreError> {
    let mut rows = conn.prepare_cached(
        "SELECT subject, due_at, expedited, retry_at, phase FROM history_out
         WHERE NOT held AND phase IN ('pending', 'queued', 'failed') ORDER BY due_at, subject",
    )?;
    Ok(rows.query_map([], row)?.collect::<Result<_, _>>()?)
}

pub(crate) fn expedite(conn: &Connection, subject: &[u8; 32]) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE history_out SET expedited = 1, phase = 'pending' WHERE subject = ?1 AND phase IN ('pending', 'failed')",
        [subject],
    )?;
    Ok(())
}

pub(crate) fn backoff(
    conn: &Connection,
    subject: &[u8; 32],
    now: u64,
    wait: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE history_out SET retry_at = ?2, retry_delay = ?3 WHERE subject = ?1 AND phase = 'pending'",
        params![subject, now.saturating_add(wait) as i64, wait as i64],
    )?;
    Ok(())
}

pub(crate) fn restore_waits(conn: &Connection, now: u64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE history_out SET retry_at = ?1 + retry_delay WHERE phase = 'pending'
           AND retry_delay > 0 AND retry_at - ?1 > retry_delay",
        [now as i64],
    )?;
    Ok(())
}

pub(crate) fn fail_target(conn: &Connection, subject: &[u8; 32]) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE history_out SET phase = 'failed' WHERE subject = ?1 AND phase = 'pending'",
        [subject],
    )?;
    Ok(())
}

/// Must accompany the new outbox row in the same encrypted transaction.
pub(crate) fn queued(
    conn: &Connection,
    subject: &[u8; 32],
    id: &str,
    seq: i64,
) -> Result<(), StoreError> {
    if conn.execute(
        "UPDATE history_out SET phase = 'queued', pointer = ?2, outbox_seq = ?3, retry_at = 0, retry_delay = 0
         WHERE subject = ?1 AND phase = 'pending'",
        params![subject, id, seq],
    )? != 1
    {
        return Err(StoreError::Db);
    }
    Ok(())
}

pub(crate) fn settled(conn: &Connection, seq: i64) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE history_out SET phase = 'sent', outbox_seq = NULL WHERE outbox_seq = ?1 AND phase = 'queued'",
        [seq],
    )? != 0)
}

pub(crate) fn failed(conn: &Connection, seq: i64, retry_at: u64) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE history_out SET phase = 'pending', outbox_seq = NULL, pointer = NULL, retry_at = ?2, retry_delay = 5
         WHERE outbox_seq = ?1 AND phase = 'queued'",
        params![seq, retry_at as i64],
    )? != 0)
}

pub(crate) fn restricted_target(
    conn: &Connection,
    seq: i64,
) -> Result<Option<[u8; 32]>, StoreError> {
    let subject: Option<[u8; 32]> = conn
        .prepare_cached(
            "SELECT subject FROM history_out WHERE outbox_seq = ?1 AND phase = 'queued'",
        )?
        .query_row([seq], |row| row.get(0))
        .optional()?;
    if let Some(subject) = subject
        && crate::store::leaves::admission_blocked(conn, &subject)?
    {
        return Ok(Some(subject));
    }
    Ok(None)
}

fn queued_seq(conn: &Connection, subject: &[u8; 32]) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT outbox_seq FROM history_out WHERE subject = ?1 AND phase = 'queued'",
        )?
        .query_row([subject], |row| row.get(0))
        .optional()?
        .flatten())
}

/// An older peer's accepted offer stops an unsent one. Only the actual
/// recipient may choose which offer won after a submission race.
pub(crate) fn observed(
    conn: &Connection,
    target: &[u8; 32],
    sender: &[u8; 32],
    blob: &str,
) -> Result<bool, StoreError> {
    let seq = queued_seq(conn, target)?;
    let changed = conn.execute(
        "UPDATE history_out SET phase = 'sent', pointer = ?3, outbox_seq = NULL
         WHERE subject = ?1 AND phase IN ('pending', 'queued', 'failed')
           AND admitted_epoch > (SELECT first_epoch FROM history_members WHERE leaf_key = ?2)",
        params![target, sender, blob],
    )? != 0;
    if changed && let Some(seq) = seq {
        outbox::remove(conn, seq)?;
    }
    Ok(changed)
}

/// Only the authenticated intended leaf sends a receipt. Its first accepted
/// pointer is authoritative even if more than one device tried to send.
pub(crate) fn received(
    conn: &Connection,
    subject: &[u8; 32],
    pointer: &str,
) -> Result<bool, StoreError> {
    let queued_seq = queued_seq(conn, subject)?;
    let changed = conn.execute(
        "UPDATE history_out SET phase = 'sent', pointer = ?2, outbox_seq = NULL
         WHERE subject = ?1 AND phase != 'retired' AND NOT (phase = 'sent' AND pointer = ?2)",
        params![subject, pointer],
    )? != 0;
    if let Some(seq) = queued_seq {
        outbox::remove(conn, seq)?;
    }
    Ok(changed)
}

/// An expiry receipt can reopen only the exact winning attempt. It adds
/// neither eligibility nor permission to send a new archive early.
pub(crate) fn expired(
    conn: &Connection,
    subject: &[u8; 32],
    pointer: &str,
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE history_out SET phase = 'pending', pointer = NULL, retry_at = 0, retry_delay = 0
         WHERE subject = ?1 AND phase = 'sent' AND pointer = ?2",
        params![subject, pointer],
    )? != 0)
}

pub(crate) fn retire(conn: &Connection, subject: &[u8; 32]) -> Result<(), StoreError> {
    if let Some(seq) = queued_seq(conn, subject)? {
        outbox::remove(conn, seq)?;
    }
    conn.execute(
        "UPDATE history_out SET phase = 'retired', outbox_seq = NULL WHERE subject = ?1",
        [subject],
    )?;
    Ok(())
}

/// Quiet leaves keep eligibility for the original offer after ordered Link
/// back. Preserve its exact blob id so a later expiry receipt can match.
pub(crate) fn hold_or_retire(conn: &Connection, subject: &[u8; 32]) -> Result<(), StoreError> {
    if revoked(conn, subject)? {
        return retire(conn, subject);
    }
    if let Some(seq) = queued_seq(conn, subject)? {
        outbox::remove(conn, seq)?;
    }
    conn.execute(
        "UPDATE history_out SET held = 1, outbox_seq = NULL,
            pointer = CASE WHEN phase = 'queued' THEN NULL ELSE pointer END,
            phase = CASE WHEN phase = 'queued' THEN 'pending' ELSE phase END
         WHERE subject = ?1 AND phase != 'retired'",
        [subject],
    )?;
    Ok(())
}

pub(crate) fn resume(conn: &Connection, subject: &[u8; 32]) -> Result<(), StoreError> {
    if !revoked(conn, subject)? {
        conn.execute(
            "UPDATE history_out SET held = 0 WHERE subject = ?1 AND held AND phase != 'retired'",
            [subject],
        )?;
    }
    Ok(())
}

fn revoked(conn: &Connection, subject: &[u8; 32]) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_device_removals WHERE leaf_key = ?1 AND access_revoked)
          OR EXISTS(SELECT 1 FROM quiet_devices WHERE leaf_key = ?1 AND reason = 'removed')",
        [subject], |row| row.get(0),
    )?)
}

/// Do not park old pointer bytes in own_pending on losing own membership.
/// A replacement Welcome must revalidate membership before the next attempt.
pub(crate) fn pause_queued(conn: &Connection) -> Result<(), StoreError> {
    conn.execute("DELETE FROM outbox WHERE seq IN (SELECT outbox_seq FROM history_out WHERE phase = 'queued')", [])?;
    conn.execute(
        "UPDATE history_out SET phase = 'pending', outbox_seq = NULL, pointer = NULL WHERE phase = 'queued'",
        [],
    )?;
    Ok(())
}
