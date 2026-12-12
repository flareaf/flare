//! What a mailbox gives up to stay within its bounds (docs/guidelines/
//! delivery.md D10, D19): its oldest requests beyond the hundred it keeps,
//! and when it is full, requests, then messages, then commits and welcomes.
//! Requests are read through `mailbox_requests`, the index only they pay
//! for, so a full mailbox holding none costs one seek, not a scan.

use rusqlite::{ToSql, Transaction, params};

use super::{ItemKind, StoreResult, kind_text, release_tx};

/// The most requests to connect one mailbox keeps: a flood of strangers'
/// requests costs a device a hundred to open, and the newest stay (D10).
pub const MAX_HELD_REQUESTS: i64 = 100;

/// What `make_room_tx` gives up first: requests, oldest first. The kind is
/// written out so SQLite reads `mailbox_requests`.
pub(super) const OLDEST_REQUESTS: &str = "SELECT seq, length(ciphertext) FROM mailbox_items \
    WHERE mailbox_id = ?1 AND seq < ?2 AND kind = 'request' ORDER BY seq";
/// Then messages, oldest first.
const OLDEST_MESSAGES: &str = "SELECT seq, length(ciphertext) FROM mailbox_items \
    WHERE mailbox_id = ?1 AND seq < ?2 AND kind = 'message' ORDER BY seq";
/// Then commits and welcomes, from the group that holds the most of them
/// in this mailbox first (items or bytes, `?5`, whichever bound is passed),
/// oldest first within a group: whoever floods a mailbox with commits
/// loses its own.
const HEAVIEST_GROUP_FIRST: &str = "SELECT i.seq, length(i.ciphertext) FROM mailbox_items i \
    JOIN (SELECT group_id, CASE WHEN ?5 THEN COUNT(*) ELSE SUM(length(ciphertext)) END \
    AS held FROM mailbox_items \
    WHERE mailbox_id = ?1 AND seq < ?2 AND kind IN (?3, ?4) GROUP BY group_id) g \
    ON g.group_id IS i.group_id \
    WHERE i.mailbox_id = ?1 AND i.seq < ?2 AND i.kind IN (?3, ?4) ORDER BY g.held DESC, i.seq";
/// The requests past the newest hundred.
pub(super) const REQUESTS_OVER: &str = "SELECT seq, length(ciphertext) FROM mailbox_items \
    WHERE mailbox_id = ?1 AND kind = 'request' ORDER BY seq DESC LIMIT -1 OFFSET ?2";

/// Deletes `chosen` items of a mailbox, `gone` (items, bytes) in all, and
/// takes them off what it counts as held.
fn delete_tx(
    tx: &Transaction<'_>,
    mailbox_id: i64,
    chosen: &[i64],
    gone: (i64, i64),
) -> StoreResult<()> {
    if chosen.is_empty() {
        return Ok(());
    }
    let sql = "DELETE FROM mailbox_items WHERE mailbox_id = ?1 AND seq = ?2";
    let mut delete = tx.prepare_cached(sql)?;
    for seq in chosen {
        delete.execute(params![mailbox_id, seq])?;
    }
    release_tx(tx, mailbox_id, gone.0, gone.1)
}

/// Deletes the mailbox's requests beyond the newest `MAX_HELD_REQUESTS`
/// and returns how many went, and their bytes.
pub(crate) fn cap_requests_tx(tx: &Transaction<'_>, mailbox_id: i64) -> StoreResult<(i64, i64)> {
    let (mut chosen, mut gone) = (Vec::new(), (0, 0));
    let mut statement = tx.prepare_cached(REQUESTS_OVER)?;
    let mut rows = statement.query(params![mailbox_id, MAX_HELD_REQUESTS])?;
    while let Some(row) = rows.next()? {
        chosen.push(row.get::<_, i64>(0)?);
        gone = (gone.0 + 1, gone.1 + row.get::<_, i64>(1)?);
    }
    delete_tx(tx, mailbox_id, &chosen, gone)?;
    Ok(gone)
}

/// Deletes items of a mailbox that holds more than `limits` (items, bytes)
/// allow, never `newest`, and returns how many went (D19). Requests go
/// first, a stranger's, then messages, each oldest first; a commit or a
/// welcome goes only when neither is left to give up, from the group that
/// holds the most of them first: a device that loses one of those is out
/// of a group, while a lost message is a line of chat. `held` is what the
/// mailbox counts now. A reader behind what went is told `reset` (D6), as
/// after an expiry.
pub(crate) fn make_room_tx(
    tx: &Transaction<'_>,
    mailbox_id: i64,
    newest: i64,
    held: (i64, i64),
    limits: (i64, i64),
) -> StoreResult<u64> {
    let over = |gone: (i64, i64)| held.0 - gone.0 > limits.0 || held.1 - gone.1 > limits.1;
    if !over((0, 0)) {
        return Ok(0);
    }
    // Chosen by number and deleted by number: the items between two that
    // go may be ones that stay.
    let (mut chosen, mut gone) = (Vec::new(), (0, 0));
    let mut take = |sql: &str, values: &[&dyn ToSql]| -> StoreResult<()> {
        if !over(gone) {
            return Ok(());
        }
        let mut statement = tx.prepare(sql)?;
        let mut rows = statement.query(values)?;
        while over(gone) {
            let Some(row) = rows.next()? else { break };
            chosen.push(row.get::<_, i64>(0)?);
            gone = (gone.0 + 1, gone.1 + row.get::<_, i64>(1)?);
        }
        Ok(())
    };
    take(OLDEST_REQUESTS, params![mailbox_id, newest])?;
    take(OLDEST_MESSAGES, params![mailbox_id, newest])?;
    let (commit, welcome) = (kind_text(ItemKind::Commit), kind_text(ItemKind::Welcome));
    let by_items = held.0 > limits.0;
    take(
        HEAVIEST_GROUP_FIRST,
        params![mailbox_id, newest, commit, welcome, by_items],
    )?;
    delete_tx(tx, mailbox_id, &chosen, gone)?;
    Ok(u64::try_from(gone.0).unwrap_or(0))
}
