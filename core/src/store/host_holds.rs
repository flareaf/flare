//! Exact staged sends and their sponsor-observed outcome, or the host's own
//! receipt where no sponsor decided (ARCHITECTURE.md §6;
//! docs/guidelines/envelopes.md E2, E4; delivery.md D15–D17).

mod receipts;

pub(super) use receipts::RECEIPTS_MIGRATION;
pub(crate) use receipts::{
    Outcome, Receipt, outcome, position as receipt_position, seen as receipts_seen, set_consumer,
};

use rusqlite::{Connection, OptionalExtension, params, types::ValueRef};

use super::{StoreError, host_activity};

pub(super) const MIGRATION: &str = r#"
CREATE TABLE host_holds (
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    group_key BLOB NOT NULL,
    joined_after INTEGER NOT NULL,
    private_chat TEXT REFERENCES chats(id) ON DELETE CASCADE,
    packet BLOB,
    state TEXT NOT NULL CHECK (state IN ('open', 'approved', 'queued', 'sent', 'declined')),
    outbox_seq INTEGER UNIQUE,
    witness BLOB CHECK (length(witness) = 32),
    event_id TEXT,
    event_at INTEGER CHECK (event_at > 0),
    CHECK ((witness IS NULL) = (event_id IS NULL) AND (event_id IS NULL) = (event_at IS NULL)),
    CHECK ((state = 'queued') = (outbox_seq IS NOT NULL))
) STRICT;
CREATE INDEX host_holds_live_chats ON host_holds (chat_id, private_chat)
    WHERE state IN ('open', 'approved', 'queued');
"#;

/// The sponsor announcement of a text/ask hold, distinct from its target
/// message's `outbox_seq`. Kept until accepted or terminally refused.
pub(super) const ANNOUNCEMENT_MIGRATION: &str =
    "ALTER TABLE host_holds ADD COLUMN announcement_seq INTEGER;
     CREATE UNIQUE INDEX host_hold_announcement ON host_holds(announcement_seq)
         WHERE announcement_seq IS NOT NULL;";

/// Binds the announcement in the same transaction that queues it. Only a
/// control in this open hold's own sponsor room can be its announcement.
pub(crate) fn announced(conn: &Connection, id: &str, seq: i64) -> Result<(), StoreError> {
    let changed = conn.execute(
        "UPDATE host_holds SET announcement_seq = ?2
         WHERE id = ?1 AND state = 'open' AND EXISTS (
             SELECT 1 FROM outbox o WHERE o.seq = ?2 AND o.kind = 'control'
                 AND o.chat_id = host_holds.private_chat)",
        params![id, seq],
    )?;
    if changed != 1 {
        return Err(StoreError::Db);
    }
    Ok(())
}

/// For a terminally refused announcement, the still-open hold in that
/// sponsor room. Successful announcements only clear their correlation:
/// they are not the document's final send receipt.
pub(crate) fn announcement_failed(
    conn: &Connection,
    seq: i64,
    sent: bool,
) -> Result<Option<String>, StoreError> {
    let id = if sent {
        None
    } else {
        conn.query_row(
            "SELECT h.id FROM host_holds h JOIN outbox o ON o.seq = h.announcement_seq
             WHERE o.seq = ?1 AND o.kind = 'control' AND o.chat_id = h.private_chat
                 AND h.state = 'open'",
            [seq],
            |row| row.get(0),
        )
        .optional()?
    };
    conn.execute(
        "UPDATE host_holds SET announcement_seq = NULL WHERE announcement_seq = ?1",
        [seq],
    )?;
    Ok(id)
}

pub(crate) struct New<'a> {
    pub id: &'a str,
    pub chat: &'a str,
    pub group: &'a [u8],
    pub joined_after: i64,
    pub private_chat: Option<&'a str>,
    pub packet: Option<&'a [u8]>,
}

pub(crate) fn insert(conn: &Connection, input: New<'_>) -> Result<(), StoreError> {
    let state = if input.private_chat.is_some() {
        "open"
    } else {
        "approved"
    };
    conn.prepare_cached(
        "INSERT INTO host_holds (id,chat_id,group_key,joined_after,private_chat,packet,state)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
    )?
    .execute(params![
        input.id,
        input.chat,
        input.group,
        input.joined_after,
        input.private_chat,
        input.packet,
        state
    ])?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Open,
    Approved,
    Queued,
    Sent,
    Declined,
}

impl State {
    fn read(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Self> {
        match row.get_ref(index)? {
            ValueRef::Text(b"open") => Ok(Self::Open),
            ValueRef::Text(b"approved") => Ok(Self::Approved),
            ValueRef::Text(b"queued") => Ok(Self::Queued),
            ValueRef::Text(b"sent") => Ok(Self::Sent),
            ValueRef::Text(b"declined") => Ok(Self::Declined),
            value => Err(rusqlite::Error::InvalidColumnType(
                index,
                "state".into(),
                value.data_type(),
            )),
        }
    }
}

pub(crate) struct Hold {
    pub chat: String,
    pub group: Vec<u8>,
    pub joined_after: i64,
    pub state: State,
    pub packet: Option<Vec<u8>>,
    /// The sponsor room of a held send; `None` for a direct file.
    pub private_chat: Option<String>,
}

pub(crate) fn get(conn: &Connection, id: &str) -> Result<Option<Hold>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT chat_id,group_key,joined_after,state,packet,private_chat
             FROM host_holds WHERE id = ?1",
        )?
        .query_row([id], |row| {
            Ok(Hold {
                chat: row.get(0)?,
                group: row.get(1)?,
                joined_after: row.get(2)?,
                state: State::read(row, 3)?,
                packet: row.get(4)?,
                private_chat: row.get(5)?,
            })
        })
        .optional()?)
}

pub(crate) fn state(conn: &Connection, id: &str) -> Result<Option<State>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT state FROM host_holds WHERE id = ?1")?
        .query_row([id], |row| State::read(row, 0))
        .optional()?)
}

/// The verified device witnessed this exact still-open request in its room.
pub(crate) fn witness(
    conn: &Connection,
    input: &host_activity::Verdict<'_>,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "UPDATE host_holds SET state = 'approved', witness = ?3,event_id = ?4,event_at = ?5
         WHERE id = ?1 AND private_chat = ?2 AND state = 'open'",
        )?
        .execute(params![
            input.send_id,
            input.chat_id,
            input.sender,
            input.event_id,
            super::sql_uint(input.at)?
        ])?
        == 1)
}

pub(crate) fn queued(conn: &Connection, id: &str, seq: i64) -> Result<(), StoreError> {
    if conn
        .prepare_cached(
            "UPDATE host_holds SET state = 'queued',packet = NULL,outbox_seq = ?2
         WHERE id = ?1 AND state = 'approved'",
        )?
        .execute(params![id, seq])?
        != 1
    {
        return Err(StoreError::Db);
    }
    Ok(())
}

/// Transactional with the outbox settlement. Declined drafts never retain a
/// packet. The terminal state ignores future replays regardless of witness.
/// A direct file's outcome, and every outcome of a send bound to the
/// consumer that made it, is the host's own receipt for that consumer
/// alone, so a send-only harness hears it and no other family does; only
/// an older, unbound hold's verdict stays the sponsor's room activity.
pub(crate) fn finish(
    conn: &Connection,
    id: &str,
    sent: bool,
) -> Result<Option<String>, StoreError> {
    let record = conn
        .prepare_cached(
            "UPDATE host_holds SET state = CASE WHEN ?2 THEN 'sent' ELSE 'declined' END,
             packet = NULL, outbox_seq = NULL, announcement_seq = NULL
         WHERE id = ?1 AND (state = 'queued' OR (NOT ?2 AND state IN ('open', 'approved')))
         RETURNING chat_id, private_chat, witness, event_id, event_at, consumer IS NOT NULL",
        )?
        .query_row(params![id, sent], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<[u8; 32]>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, bool>(5)?,
            ))
        })
        .optional()?;
    let outcome = if sent { Outcome::Sent } else { Outcome::Failed };
    match record {
        Some((chat, _, _, _, _, true)) | Some((chat, None, ..)) => {
            receipts::record(conn, id, &chat, outcome)?;
            Ok(Some(chat))
        }
        Some((_, Some(chat), Some(sender), Some(event), Some(at), false)) => {
            host_activity::verdict(
                conn,
                host_activity::Verdict {
                    chat_id: &chat,
                    send_id: id,
                    sent,
                    event_id: &event,
                    sender: &sender,
                    at: at as u64,
                },
            )?;
            Ok(Some(chat))
        }
        _ => Ok(None),
    }
}

/// A send the host ends before any sponsor decided, or that a cell refused
/// as too large even after approval: its agent hears how from the host.
/// Before [`finish`], so this outcome is the one kept. The conversation it
/// was for, when there is one.
pub(crate) fn unseen(
    conn: &Connection,
    id: &str,
    outcome: Outcome,
) -> Result<Option<String>, StoreError> {
    let chat: Option<String> = conn
        .prepare_cached(
            "SELECT chat_id FROM host_holds WHERE id = ?1 AND (witness IS NULL OR ?2)
               AND state IN ('open', 'approved', 'queued')",
        )?
        .query_row(
            params![id, matches!(outcome, Outcome::TooLarge(_))],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(chat) = &chat {
        receipts::record(conn, id, chat, outcome)?;
    }
    Ok(chat)
}

/// `consumer`'s receipts after `since`, oldest first.
pub(crate) fn receipts(
    conn: &Connection,
    consumer: &str,
    since: i64,
) -> Result<Vec<Receipt>, StoreError> {
    receipts::since(conn, consumer, since)
}

/// Every send still live: what revocation settles before forgetting.
pub(crate) fn live(conn: &Connection) -> Result<Vec<String>, StoreError> {
    let mut query = conn.prepare_cached(
        "SELECT id FROM host_holds WHERE state IN ('open', 'approved', 'queued')",
    )?;
    let rows = query.query_map([], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn finish_entry(
    conn: &Connection,
    seq: i64,
    sent: bool,
) -> Result<Option<String>, StoreError> {
    let id: Option<String> = conn
        .prepare_cached("SELECT id FROM host_holds WHERE outbox_seq = ?1")?
        .query_row([seq], |row| row.get(0))
        .optional()?;
    id.as_deref().map_or(Ok(None), |id| finish(conn, id, sent))
}

pub(crate) fn affected(conn: &Connection, chat: &str) -> Result<Vec<String>, StoreError> {
    let mut query = conn.prepare_cached(
        "SELECT id FROM host_holds WHERE (chat_id = ?1 OR private_chat = ?1)
          AND state IN ('open', 'approved', 'queued')",
    )?;
    let rows = query.query_map([chat], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn fail_pending_entry(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE outbox SET failed = 1 WHERE seq IN (
             SELECT outbox_seq FROM host_holds WHERE id = ?1
             UNION ALL SELECT announcement_seq FROM host_holds WHERE id = ?1)",
    )?
    .execute([id])?;
    Ok(())
}

pub(crate) fn revoke(conn: &Connection) -> Result<(), StoreError> {
    conn.execute("DELETE FROM host_holds", [])?;
    Ok(())
}
