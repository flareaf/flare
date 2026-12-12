//! Observe and schedule genuine cell deliveries (ARCHITECTURE.md D12, §5;
//! docs/guidelines/envelopes.md E1/E2, docs/guidelines/delivery.md D1/D2).

use std::fmt::Write as _;
use std::time::Duration;

use flare_core::secrets::SecretStore;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use zeroize::{Zeroize, Zeroizing};

use super::support::{Cell, Device, eventually};

fn cell_db(cell: &Cell, mode: OpenFlags) -> Connection {
    let conn = Connection::open_with_flags(cell.database(), mode).unwrap();
    conn.busy_timeout(Duration::from_secs(2)).unwrap();
    conn
}

fn client_db(device: &Device) -> Connection {
    let conn = Connection::open_with_flags(
        device.dir.path().join("flare.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let vault = Zeroizing::new(device.secrets.get("account").unwrap().unwrap());
    let mut pragma = Zeroizing::new(String::from("PRAGMA key = \"x'"));
    for byte in &vault[1..33] {
        write!(pragma, "{byte:02x}").unwrap();
    }
    pragma.push_str("'\";");
    conn.execute_batch(&pragma).unwrap();
    pragma.zeroize();
    conn
}

pub(super) fn group_ids(device: &Device, chat: &str) -> (String, String) {
    let conn = client_db(device);
    conn.query_row(
        "SELECT o.group_id, c.group_id FROM own_group o JOIN chats c ON c.id = ?1",
        [chat],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

pub(super) async fn own_outbox_idle(device: &Device, group: &str) {
    eventually(
        "the initial private state and notices are settled",
        || async {
            client_db(device)
                .query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM outbox WHERE chat_id = ?1 AND NOT failed)
             AND NOT EXISTS(SELECT 1 FROM own_seed WHERE chat_id = ?1)",
                    [group],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap()
                .then_some(())
        },
    )
    .await;
}

pub(super) fn next_sequence(cell: &Cell, target: &str) -> i64 {
    cell_db(cell, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .query_row(
            "SELECT next_seq FROM mailboxes WHERE device_id = ?1",
            [target],
            |row| row.get(0),
        )
        .unwrap()
}

pub(super) async fn pending_welcome(cell: &Cell, target: &str, group: &str) {
    eventually("the cell has queued the real group Welcome", || async {
        cell_db(cell, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .query_row(
                "SELECT i.seq FROM mailbox_items i JOIN mailboxes m USING (mailbox_id)
                 WHERE m.device_id = ?1 AND i.group_id = ?2 AND i.kind = 'welcome'",
                params![target, group],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .unwrap()
    })
    .await;
}

pub(super) fn own_messages(cell: &Cell, target: &str, group: &str, from: i64) -> Vec<i64> {
    let conn = cell_db(cell, OpenFlags::SQLITE_OPEN_READ_ONLY);
    conn.prepare(
        "SELECT i.seq FROM mailbox_items i JOIN mailboxes m USING (mailbox_id)
         WHERE m.device_id = ?1 AND i.group_id = ?2 AND i.seq >= ?3 AND i.kind = 'message'
         ORDER BY i.seq",
    )
    .unwrap()
    .query_map(params![target, group, from], |row| row.get(0))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

pub(super) async fn acknowledged(cell: &Cell, target: &str, through: i64) {
    eventually(
        "the real cell no longer holds the acknowledged item",
        || async {
            cell_db(cell, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .query_row(
                    "SELECT NOT EXISTS (
                    SELECT 1 FROM mailbox_items i JOIN mailboxes m USING (mailbox_id)
                    WHERE m.device_id = ?1 AND i.seq <= ?2
                 )",
                    params![target, through],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap()
                .then_some(())
        },
    )
    .await;
}

struct Item {
    seq: i64,
    kind: String,
    ciphertext: Vec<u8>,
    enqueued_at: i64,
}

/// Delay one ordinary group's exact ciphertext, leaving the own-group
/// pointer and all other traffic in place. The reader is stopped while
/// its queue changes. No MLS payload is synthesized or edited.
pub(super) struct DelayedWelcome {
    mailbox: i64,
    group: String,
    items: Vec<Item>,
}

impl DelayedWelcome {
    pub(super) fn hold(cell: &Cell, target: &str, group: String) -> Self {
        let mut conn = cell_db(cell, OpenFlags::SQLITE_OPEN_READ_WRITE);
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let (mailbox, first): (i64, i64) = tx
            .query_row(
                "SELECT m.mailbox_id, min(i.seq) FROM mailboxes m
                 JOIN mailbox_items i USING (mailbox_id) WHERE m.device_id = ?1",
                [target],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let mut items: Vec<Item> = tx
            .prepare(
                "DELETE FROM mailbox_items WHERE mailbox_id = ?1 AND group_id = ?2
                 RETURNING seq, kind, ciphertext, enqueued_at",
            )
            .unwrap()
            .query_map(params![mailbox, group], |row| {
                Ok(Item {
                    seq: row.get(0)?,
                    kind: row.get(1)?,
                    ciphertext: row.get(2)?,
                    enqueued_at: row.get(3)?,
                })
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        items.sort_unstable_by_key(|item| item.seq);
        assert_eq!(
            items.first().map(|item| item.kind.as_str()),
            Some("welcome")
        );
        // This install has never read the mailbox. Close the gap before
        // replay starts; an interior gap would signal an unrelated reset.
        let remaining: Vec<i64> = tx
            .prepare("SELECT seq FROM mailbox_items WHERE mailbox_id = ?1 ORDER BY seq")
            .unwrap()
            .query_map([mailbox], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (offset, seq) in remaining.into_iter().enumerate() {
            let compacted = first + i64::try_from(offset).unwrap();
            if compacted != seq {
                tx.execute(
                    "UPDATE mailbox_items SET seq = ?3 WHERE mailbox_id = ?1 AND seq = ?2",
                    params![mailbox, seq, compacted],
                )
                .unwrap();
            }
        }
        let count = i64::try_from(items.len()).unwrap();
        let bytes: i64 = items
            .iter()
            .map(|item| i64::try_from(item.ciphertext.len()).unwrap())
            .sum();
        tx.execute(
            "UPDATE mailboxes SET next_seq = next_seq - ?2,
                 held_items = held_items - ?2, held_bytes = held_bytes - ?3 WHERE mailbox_id = ?1",
            params![mailbox, count, bytes],
        )
        .unwrap();
        tx.commit().unwrap();
        Self {
            mailbox,
            group,
            items,
        }
    }

    pub(super) fn release(self, cell: &Cell) {
        let mut conn = cell_db(cell, OpenFlags::SQLITE_OPEN_READ_WRITE);
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        for item in self.items {
            let seq: i64 = tx
                .query_row(
                    "UPDATE mailboxes SET next_seq = next_seq + 1, held_items = held_items + 1,
                         held_bytes = held_bytes + ?2 WHERE mailbox_id = ?1 RETURNING next_seq - 1",
                    params![self.mailbox, i64::try_from(item.ciphertext.len()).unwrap()],
                    |row| row.get(0),
                )
                .unwrap();
            tx.execute(
                "INSERT INTO mailbox_items (mailbox_id, seq, kind, group_id, ciphertext, enqueued_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![self.mailbox, seq, item.kind, self.group, item.ciphertext, item.enqueued_at],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
}
