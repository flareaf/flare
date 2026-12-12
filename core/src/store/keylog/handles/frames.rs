//! Ordered account acts for the encrypted own-group seed (K6, D12, E2).

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::content::{HandleActFrame, HandleActKind};
use crate::net::handles::valid_handle;

use super::{
    ActKind, StoreError, Watch, active_handle, append, insert_watch, read_uint, set_active,
    sql_uint,
};

pub(crate) fn act_page(
    conn: &Connection,
    after: u64,
    count: u32,
) -> Result<Vec<HandleActFrame>, StoreError> {
    let mut query = conn.prepare_cached(
        "SELECT a.seq, a.handle, a.kind, a.at, w.slot, w.baseline
         FROM handle_acts a JOIN handle_watches w USING (handle)
         WHERE a.seq > ?1 ORDER BY a.seq LIMIT ?2",
    )?;
    Ok(query
        .query_map(params![sql_uint(after)?, count], |row| {
            let kind = match row.get::<_, i64>(2)? {
                1 => HandleActKind::Take,
                2 => HandleActKind::Free,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            Ok(HandleActFrame {
                seq: read_uint(row, 0)?,
                handle: row.get(1)?,
                kind,
                at: read_uint(row, 3)?,
                slot: row.get(4)?,
                from: read_uint(row, 5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// A live own-group delta can arrive before an admission seed parent. Store
/// a bounded gap; a later cursor page from the sender covers older acts.
pub(crate) fn ingest_acts(
    tx: &Transaction<'_>,
    frames: Vec<HandleActFrame>,
) -> Result<bool, StoreError> {
    let mut cursor = tx.query_row("SELECT coalesce(max(seq), 0) FROM handle_acts", [], |row| {
        read_uint(row, 0)
    })?;
    for frame in frames {
        if !valid_handle(&frame.handle)
            || frame.from == 0
            || frame.at == 0
            || sql_uint(frame.from).is_err()
            || sql_uint(frame.at).is_err()
            || frame.seq <= cursor
            || frame.seq - cursor > 1024
        {
            continue;
        }
        let Ok(seq) = sql_uint(frame.seq) else {
            continue;
        };
        let body = serde_json::to_string(&frame).map_err(|_| StoreError::Db)?;
        tx.execute(
            "INSERT INTO handle_acts_pending(seq, body) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
            params![seq, body],
        )?;
    }
    let mut advanced = false;
    let mut active = active_handle(tx)?;
    loop {
        let next = cursor.checked_add(1).ok_or(StoreError::Db)?;
        let body: Option<String> = tx
            .query_row(
                "SELECT body FROM handle_acts_pending WHERE seq = ?1",
                [sql_uint(next)?],
                |row| row.get(0),
            )
            .optional()?;
        let Some(body) = body else { break };
        let frame: HandleActFrame = serde_json::from_str(&body).map_err(|_| StoreError::Db)?;
        if !apply(tx, &mut active, &frame)? {
            // A competing own sender does not get to rewrite the exact
            // seen history, nor to poison all the unrelated own messages.
            tx.execute(
                "DELETE FROM handle_acts_pending WHERE seq = ?1",
                [sql_uint(next)?],
            )?;
            break;
        }
        tx.execute(
            "DELETE FROM handle_acts_pending WHERE seq = ?1",
            [sql_uint(next)?],
        )?;
        cursor = next;
        advanced = true;
    }
    Ok(advanced)
}

fn apply(
    tx: &Transaction<'_>,
    active: &mut Option<String>,
    frame: &HandleActFrame,
) -> Result<bool, StoreError> {
    let watch = tx
        .query_row(
            "SELECT slot, baseline FROM handle_watches WHERE handle = ?1",
            [&frame.handle],
            |row| Ok((row.get::<_, [u8; 32]>(0)?, read_uint(row, 1)?)),
        )
        .optional()?;
    if watch.is_some_and(|bound| bound != (frame.slot, frame.from)) {
        return Ok(false);
    }
    let kind = match frame.kind {
        HandleActKind::Take if active.is_none() => {
            if watch.is_none() {
                if tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM handle_watches WHERE slot = ?1)",
                    [frame.slot],
                    |row| row.get::<_, bool>(0),
                )? {
                    return Ok(false);
                }
                insert_watch(
                    tx,
                    &Watch {
                        handle: frame.handle.clone(),
                        slot: frame.slot,
                        from: frame.from,
                    },
                )?;
            }
            *active = Some(frame.handle.clone());
            ActKind::Take
        }
        HandleActKind::Free
            if watch.is_some() && active.as_deref() == Some(frame.handle.as_str()) =>
        {
            *active = None;
            ActKind::Free
        }
        _ => return Ok(false),
    };
    append(tx, &frame.handle, kind, frame.at)?;
    tx.execute(
        "UPDATE handle_watches SET replay = 1 WHERE handle = ?1 AND observed_to > baseline",
        [&frame.handle],
    )?;
    set_active(tx, active.as_deref())?;
    Ok(true)
}
