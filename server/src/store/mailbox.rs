//! Mailbox items (docs/guidelines/delivery.md D1, D2, D3, D4, D6, D10,
//! D19; ARCHITECTURE.md §5): the only writer and reader of
//! `mailbox_items`. An item takes the next number of its mailbox in the
//! transaction that inserts it, so the numbers have no gap and none is used
//! twice. The bytes are kept as they came and never read. A mailbox counts
//! what it holds; `room` decides what it gives up to stay within bounds.

use std::collections::HashMap;

use async_trait::async_trait;
use rusqlite::{OptionalExtension, Row, Transaction, params};

use super::{SqliteStore, StoreError, StoreResult};
use crate::api::delivery::mailbox::ItemKind;
use crate::delivery_metrics::DeliveryCount;

mod room;
mod seat;

pub use room::MAX_HELD_REQUESTS;
use room::{cap_requests_tx, make_room_tx};
pub(crate) use seat::{SeatState, seat_tx};

/// The most ciphertext one mailbox holds unacknowledged (D19): a week
/// offline in busy groups is a few megabytes; files travel as blobs.
pub const MAX_HELD_BYTES: i64 = 64 << 20;
/// The most items one mailbox holds unacknowledged (D19).
pub const MAX_HELD_ITEMS: i64 = 50_000;

/// One item waiting in a mailbox.
pub struct MailboxItem {
    pub seq: u64,
    /// What the sender said it is.
    pub kind: ItemKind,
    /// The group it came through, as its address; none for a request.
    pub group_id: Option<String>,
    pub ciphertext: Vec<u8>,
}

/// Where a mailbox's numbers stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    /// The lowest number still held, if the mailbox holds anything.
    pub oldest: Option<u64>,
    /// The number the next item takes: one above the highest ever given.
    pub next: u64,
}

/// How much one read takes: at most `items` items, and no further item once
/// it holds `bytes` of ciphertext. It always takes one item if there is one,
/// so what a read holds in memory is `bytes` and one item at most.
#[derive(Debug, Clone, Copy)]
pub struct Page {
    pub items: u32,
    pub bytes: usize,
}

/// One read of a mailbox.
pub struct Batch {
    pub items: Vec<MailboxItem>,
    /// The read stopped because the page was full: more may be waiting.
    pub more: bool,
}

#[async_trait]
pub trait MailboxStore: Send + Sync {
    /// Queues one item and returns its sequence number. `NotFound` when
    /// there is no such mailbox.
    async fn enqueue(
        &self,
        mailbox_id: i64,
        kind: ItemKind,
        group_id: Option<String>,
        ciphertext: Vec<u8>,
        now: i64,
    ) -> StoreResult<u64>;

    /// The items numbered above `seq`, lowest first, one page of them.
    /// `NotFound` when the mailbox's device was removed, when its
    /// credential has ended by `now`, when its account is suspended, or
    /// when there is no such mailbox: a
    /// device that may no longer sign reads nothing more, whatever senders
    /// still queue for it.
    async fn read_after(
        &self,
        mailbox_id: i64,
        seq: u64,
        page: Page,
        now: i64,
    ) -> StoreResult<Batch>;

    /// Deletes every item numbered `through` or lower. Returns how many.
    async fn ack(&self, mailbox_id: i64, through: u64) -> StoreResult<u64>;

    /// Where the mailbox's numbers stand. `NotFound` when there is no such
    /// mailbox.
    async fn held(&self, mailbox_id: i64) -> StoreResult<Held>;

    /// Deletes the items queued before `before`, in every mailbox. Returns
    /// how many.
    async fn expire(&self, before: i64) -> StoreResult<u64>;
}

fn kind_text(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Message => "message",
        ItemKind::Commit => "commit",
        ItemKind::Welcome => "welcome",
        ItemKind::Request => "request",
        ItemKind::Seat => "seat",
    }
}

fn kind_from(text: &str) -> Option<ItemKind> {
    match text {
        "message" => Some(ItemKind::Message),
        "commit" => Some(ItemKind::Commit),
        "welcome" => Some(ItemKind::Welcome),
        "request" => Some(ItemKind::Request),
        "seat" => Some(ItemKind::Seat),
        _ => None,
    }
}

/// A sequence number as SQL holds it. A client may name any `u64`; one past
/// the end of `i64` is above every item, and so is the largest `i64`.
fn to_sql(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

/// A sequence number read from a row. This program never writes a negative
/// one.
fn from_sql(seq: i64) -> rusqlite::Result<u64> {
    u64::try_from(seq).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn deleted(rows: usize) -> u64 {
    u64::try_from(rows).unwrap_or(u64::MAX)
}

/// Takes `items` and `bytes` off what the mailbox counts as held.
fn release_tx(tx: &Transaction<'_>, mailbox_id: i64, items: i64, bytes: i64) -> StoreResult<()> {
    let sql = "UPDATE mailboxes SET held_items = held_items - ?2, \
               held_bytes = held_bytes - ?3 WHERE mailbox_id = ?1";
    tx.execute(sql, params![mailbox_id, items, bytes])?;
    Ok(())
}

fn item_row(row: &Row<'_>) -> rusqlite::Result<MailboxItem> {
    let kind: String = row.get(1)?;
    Ok(MailboxItem {
        seq: from_sql(row.get(0)?)?,
        kind: kind_from(&kind).ok_or(rusqlite::Error::InvalidQuery)?,
        group_id: row.get(2)?,
        ciphertext: row.get(3)?,
    })
}

/// Queues one item in the caller's transaction and returns its sequence
/// number (D1). A send to many mailboxes calls this once for each, so they
/// are all queued or none is. A request beyond the hundred a mailbox keeps
/// pushes out the oldest (D10); a mailbox that is then over its bounds
/// gives up its oldest requests and messages, and then the rest (D19).
pub(crate) fn enqueue_tx(
    tx: &Transaction<'_>,
    mailbox_id: i64,
    kind: ItemKind,
    group_id: Option<&str>,
    ciphertext: &[u8],
    now: i64,
) -> StoreResult<u64> {
    // The counter, not the highest number held: a mailbox that was emptied
    // by an acknowledgement must not hand a number out again.
    let size = i64::try_from(ciphertext.len()).unwrap_or(i64::MAX);
    let sql = "UPDATE mailboxes SET next_seq = next_seq + 1, held_items = held_items + 1, \
               held_bytes = held_bytes + ?2 WHERE mailbox_id = ?1 \
               RETURNING next_seq - 1, held_items, held_bytes";
    let row = tx.query_row(sql, params![mailbox_id, size], |row| {
        Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?))
    });
    let (seq, items, bytes) = row.optional()?.ok_or(StoreError::NotFound)?;
    let sql = "INSERT INTO mailbox_items \
               (mailbox_id, seq, kind, group_id, ciphertext, enqueued_at) \
               VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
    tx.execute(
        sql,
        params![mailbox_id, seq, kind_text(kind), group_id, ciphertext, now],
    )?;
    let (mut items, mut bytes) = (items, bytes);
    if matches!(kind, ItemKind::Request) {
        let gone = cap_requests_tx(tx, mailbox_id)?;
        (items, bytes) = (items - gone.0, bytes - gone.1);
    }
    let limits = (MAX_HELD_ITEMS, MAX_HELD_BYTES);
    make_room_tx(tx, mailbox_id, seq, (items, bytes), limits)?;
    Ok(from_sql(seq)?)
}

#[async_trait]
impl MailboxStore for SqliteStore {
    async fn enqueue(
        &self,
        mailbox_id: i64,
        kind: ItemKind,
        group_id: Option<String>,
        ciphertext: Vec<u8>,
        now: i64,
    ) -> StoreResult<u64> {
        self.write_delivery(
            DeliveryCount::Queued,
            |_| 1,
            move |tx| enqueue_tx(tx, mailbox_id, kind, group_id.as_deref(), &ciphertext, now),
        )
        .await
    }

    async fn read_after(
        &self,
        mailbox_id: i64,
        seq: u64,
        page: Page,
        now: i64,
    ) -> StoreResult<Batch> {
        self.read(move |conn| {
            // The things the signature check refuses a device for, asked
            // again at every read: a stream outlives the request that opened
            // it. A suspended account's device reads nothing more either.
            let sql = "SELECT d.removed_at, d.not_after FROM mailboxes m \
                       JOIN devices d ON d.device_id = m.device_id WHERE m.mailbox_id = ?1 \
                       AND NOT EXISTS (SELECT 1 FROM suspensions s \
                       WHERE s.identity_key = d.identity_key)";
            let reader: Option<(Option<i64>, Option<i64>)> = conn
                .query_row(sql, [mailbox_id], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            let may_read = matches!(reader, Some((None, not_after))
                if not_after.is_none_or(|end| end > now));
            if !may_read {
                return Err(StoreError::NotFound);
            }
            let sql = "SELECT seq, kind, group_id, ciphertext FROM mailbox_items \
                       WHERE mailbox_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3";
            let mut statement = conn.prepare(sql)?;
            let after = params![mailbox_id, to_sql(seq), i64::from(page.items)];
            let mut rows = statement.query(after)?;
            let (mut items, mut bytes) = (Vec::new(), 0usize);
            while bytes < page.bytes || items.is_empty() {
                let Some(row) = rows.next()? else { break };
                let item = item_row(row)?;
                bytes = bytes.saturating_add(item.ciphertext.len());
                items.push(item);
            }
            let more = bytes >= page.bytes || u32::try_from(items.len()) == Ok(page.items);
            Ok(Batch { items, more })
        })
        .await
    }

    async fn ack(&self, mailbox_id: i64, through: u64) -> StoreResult<u64> {
        self.write(move |tx| {
            let sql = "DELETE FROM mailbox_items WHERE mailbox_id = ?1 AND seq <= ?2 \
                       RETURNING length(ciphertext)";
            let sizes: Vec<i64> = {
                let mut statement = tx.prepare(sql)?;
                let rows =
                    statement.query_map(params![mailbox_id, to_sql(through)], |row| row.get(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            let count = i64::try_from(sizes.len()).unwrap_or(i64::MAX);
            release_tx(tx, mailbox_id, count, sizes.iter().sum())?;
            Ok(deleted(sizes.len()))
        })
        .await
    }

    async fn held(&self, mailbox_id: i64) -> StoreResult<Held> {
        self.read(move |conn| {
            let sql = "SELECT (SELECT MIN(seq) FROM mailbox_items WHERE mailbox_id = m.mailbox_id), \
                       m.next_seq FROM mailboxes m WHERE m.mailbox_id = ?1";
            let held: Option<(Option<i64>, i64)> = conn
                .query_row(sql, [mailbox_id], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            let (oldest, next) = held.ok_or(StoreError::NotFound)?;
            Ok(Held {
                oldest: oldest.map(from_sql).transpose()?,
                next: from_sql(next)?,
            })
        })
        .await
    }

    async fn expire(&self, before: i64) -> StoreResult<u64> {
        self.write_delivery(
            DeliveryCount::Expired,
            |deleted| *deleted,
            move |tx| {
                let sql = "DELETE FROM mailbox_items WHERE enqueued_at < ?1 \
                           RETURNING mailbox_id, length(ciphertext)";
                // What each mailbox gave up, to take off what it counts.
                let mut given: HashMap<i64, (i64, i64)> = HashMap::new();
                {
                    let mut statement = tx.prepare(sql)?;
                    let mut rows = statement.query([before])?;
                    while let Some(row) = rows.next()? {
                        let entry = given.entry(row.get(0)?).or_default();
                        *entry = (entry.0 + 1, entry.1 + row.get::<_, i64>(1)?);
                    }
                }
                for (mailbox_id, (items, bytes)) in &given {
                    release_tx(tx, *mailbox_id, *items, *bytes)?;
                }
                let total: i64 = given.values().map(|(items, _)| items).sum();
                Ok(u64::try_from(total).unwrap_or(0))
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests;
